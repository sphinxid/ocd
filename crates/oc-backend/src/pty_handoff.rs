//! The persistent PTY handoff endpoint's work (`persistent-pty-handoff.ts` and `codemode/handoff-signal.ts`, 2.4.6,
//! #68168, #68400): mark a Code Mode handoff in flight whether or not a daemon exists, run Code Mode's prepare hook
//! (`suspendAll`), prepare the daemon's ticket, and answer. Concurrent requests share one run, cached for the ticket's
//! lifetime, so a client retry does not prepare a second ticket or save the scripts twice. When the hook reports
//! scripts to save, the daemon gets 1 s of the client's request budget; otherwise it is not capped. A failure, or the
//! client's fallback (`shutdown`), clears the signal and then discards the scripts the handoff saved.
//!
//! Only `full_codemode` reads the signal; with the flag off there are no full runs, so nothing is saved or capped.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;

pub use oc_core::handoff::{ServerHandoff, TTL};

/// Code Mode script saving takes part of the client's request budget, leaving the daemon one second (`PTY_TIMEOUT`).
pub const PTY_TIMEOUT: Duration = Duration::from_secs(1);

/// What the daemon's prepare fails with when it outlives its share of the budget.
pub const TIMED_OUT: &str = "process daemon handoff preparation timed out";

/// Code Mode's part of a handoff.
pub struct Hooks {
    /// Runs before the daemon ticket is prepared and even when there is no daemon, so Code Mode can save its scripts.
    /// Returns whether it had scripts to save, which leaves the save part of the client's request budget.
    pub prepare: Box<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    /// Runs when the handoff fails after `prepare` may have saved scripts, cancelling those runs since no next server
    /// is coming.
    pub discard: Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>,
    /// The daemon handoff's share of the budget: by default 1 s when `prepare` reports scripts to save, no cap
    /// otherwise. `Some(None)` disables the cap.
    pub timeout: Option<Option<Duration>>,
}

impl Default for Hooks {
    /// Code Mode's own: `suspendAll` and `discardSaved`.
    fn default() -> Self {
        Hooks {
            prepare: Box::new(|| Box::pin(oc_core::codemode_runs::suspend_all())),
            discard: Box::new(|| Box::pin(oc_core::codemode_runs::discard_saved())),
            timeout: None,
        }
    }
}

/// The endpoint: one shared run, cached for [`TTL`].
pub struct Endpoint<T> {
    /// The server's Code Mode handoff signal, shared with the session runner (the App's).
    pub signal: Arc<ServerHandoff>,
    ttl: Duration,
    cache: tokio::sync::Mutex<Option<(Instant, T)>>,
    hooks: Hooks,
}

impl<T: Clone> Default for Endpoint<T> {
    fn default() -> Self {
        Endpoint::new(TTL)
    }
}

impl<T: Clone> Endpoint<T> {
    pub fn new(ttl: Duration) -> Self {
        Endpoint::with_signal(Arc::new(ServerHandoff::new(ttl)), ttl)
    }

    /// An endpoint that raises `signal`, the one the session runner reads.
    pub fn with_signal(signal: Arc<ServerHandoff>, ttl: Duration) -> Self {
        Endpoint::with_hooks(signal, ttl, Hooks::default())
    }

    /// An endpoint with its own Code Mode hooks.
    pub fn with_hooks(signal: Arc<ServerHandoff>, ttl: Duration, hooks: Hooks) -> Self {
        Endpoint { signal, ttl, cache: tokio::sync::Mutex::new(None), hooks }
    }

    /// `persistentPty.handoff`: the cached answer while it is fresh, otherwise a new run: the signal raised, Code
    /// Mode's prepare hook, then `prepare` (the daemon's ticket) within its share of the budget, failing with
    /// `timed_out()` past it. A request arriving while a run is in flight waits for it and shares its answer.
    pub async fn handoff<E, F, Fut>(&self, prepare: F, timed_out: impl FnOnce() -> E) -> Result<T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let mut cache = self.cache.lock().await;
        if let Some((at, value)) = cache.as_ref()
            && at.elapsed() < self.ttl
        {
            return Ok(value.clone());
        }
        *cache = None;
        // Whatever the PTY state, this server is handing its Code Mode scripts to the next one.
        self.signal.begin();
        let prepared_scripts = (self.hooks.prepare)().await;
        // Saving Code Mode scripts is what makes the client's budget tight; without that work the daemon may take as
        // long as it did before this signal existed.
        let timeout = self.hooks.timeout.unwrap_or(prepared_scripts.then_some(PTY_TIMEOUT));
        let outcome = match timeout {
            None => prepare().await,
            Some(limit) => tokio::time::timeout(limit, prepare()).await.unwrap_or_else(|_| Err(timed_out())),
        };
        match outcome {
            Ok(value) => {
                *cache = Some((Instant::now(), value.clone()));
                Ok(value)
            }
            Err(error) => {
                // A failed handoff must not leave scripts thinking the next server will take them.
                self.reset().await;
                Err(error)
            }
        }
    }

    /// A failed or abandoned handoff leaves no signal and no saved scripts behind, so a retry starts from nothing.
    /// The signal goes first: a run released by the discard settles as failed work instead of treating the handoff as
    /// one the next server will take over.
    async fn reset(&self) {
        self.signal.clear();
        (self.hooks.discard)().await;
    }

    /// The client's fallback after a failed handoff (`persistentPty.shutdown`): no ticket, no signal, no saved
    /// scripts, and a later request starts over.
    pub async fn shutdown(&self) {
        let mut cache = self.cache.lock().await;
        self.reset().await;
        *cache = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // persistent-pty-handoff.test.ts (2.4.6)

    fn timed_out() -> &'static str {
        TIMED_OUT
    }

    /// Hooks that record their order and whether the signal was active while discarding.
    fn hooks(
        signal: &Arc<ServerHandoff>,
        scripts: bool,
        order: &Arc<parking_lot::Mutex<Vec<(&'static str, bool)>>>,
    ) -> Hooks {
        let (prepare, discard) = (order.clone(), order.clone());
        let (seen, discarding) = (signal.clone(), signal.clone());
        Hooks {
            prepare: Box::new(move || {
                prepare.lock().push(("prepare", seen.active()));
                Box::pin(async move { scripts })
            }),
            discard: Box::new(move || {
                discard.lock().push(("discard", discarding.active()));
                Box::pin(async {})
            }),
            timeout: None,
        }
    }

    #[tokio::test]
    async fn marks_a_handoff_in_flight_even_when_no_daemon_answers() {
        let endpoint: Endpoint<Option<&str>> = Endpoint::new(Duration::from_secs(10));
        let seen = endpoint
            .handoff(
                || async {
                    assert!(endpoint.signal.active());
                    Ok(None)
                },
                timed_out,
            )
            .await;
        assert_eq!(seen, Ok(None));
        assert!(endpoint.signal.active());
    }

    #[tokio::test]
    async fn clears_the_signal_and_allows_a_retry_when_the_daemon_handoff_fails() {
        let endpoint: Endpoint<&str> = Endpoint::new(Duration::from_secs(10));
        let calls = AtomicUsize::new(0);
        let run = || async {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 { Err("daemon gone") } else { Ok("next") }
        };
        assert_eq!(endpoint.handoff(run, timed_out).await, Err("daemon gone"));
        assert!(!endpoint.signal.active());
        assert_eq!(endpoint.handoff(run, timed_out).await, Ok("next"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(endpoint.signal.active());
    }

    #[tokio::test]
    async fn clears_the_signal_before_it_discards_the_scripts_a_failed_handoff_saved() {
        let signal = Arc::new(ServerHandoff::new(Duration::from_secs(10)));
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let endpoint: Endpoint<&str> = Endpoint::with_hooks(signal.clone(), Duration::from_secs(10), hooks(&signal, false, &order));
        assert_eq!(endpoint.handoff(|| async { Err("daemon gone") }, timed_out).await, Err("daemon gone"));
        // The signal is cleared first, so a run released by the discard settles as failed work rather than staying
        // unsettled as if the next server were still taking it over.
        assert_eq!(*order.lock(), [("prepare", true), ("discard", false)]);
        assert!(!signal.active());
    }

    #[tokio::test]
    async fn keeps_the_scripts_a_successful_handoff_saved() {
        let signal = Arc::new(ServerHandoff::new(Duration::from_secs(10)));
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let endpoint: Endpoint<&str> = Endpoint::with_hooks(signal.clone(), Duration::from_secs(10), hooks(&signal, false, &order));
        assert_eq!(endpoint.handoff(|| async { Ok("next") }, timed_out).await, Ok("next"));
        assert_eq!(*order.lock(), [("prepare", true)]);
        assert!(signal.active());
    }

    #[tokio::test]
    async fn caps_the_daemon_handoff_and_clears_the_signal_when_it_takes_too_long() {
        let signal = Arc::new(ServerHandoff::new(Duration::from_secs(10)));
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut hooks = hooks(&signal, false, &order);
        hooks.timeout = Some(Some(Duration::from_millis(10)));
        let endpoint: Endpoint<&str> = Endpoint::with_hooks(signal.clone(), Duration::from_secs(10), hooks);
        let slow = || async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok("next")
        };
        assert_eq!(endpoint.handoff(slow, timed_out).await, Err(TIMED_OUT));
        assert!(!signal.active());
    }

    #[tokio::test]
    async fn leaves_a_slow_daemon_handoff_uncapped_when_code_mode_prepared_no_scripts() {
        let signal = Arc::new(ServerHandoff::new(Duration::from_secs(10)));
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let endpoint: Endpoint<&str> = Endpoint::with_hooks(signal.clone(), Duration::from_secs(10), hooks(&signal, false, &order));
        let slow = || async {
            tokio::time::sleep(PTY_TIMEOUT + Duration::from_millis(200)).await;
            Ok("next")
        };
        assert_eq!(endpoint.handoff(slow, timed_out).await, Ok("next"));
        assert!(signal.active());
    }

    #[tokio::test]
    async fn caps_the_daemon_handoff_by_default_when_code_mode_prepared_scripts() {
        let signal = Arc::new(ServerHandoff::new(Duration::from_secs(10)));
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let endpoint: Endpoint<&str> = Endpoint::with_hooks(signal.clone(), Duration::from_secs(10), hooks(&signal, true, &order));
        let started = tokio::time::Instant::now();
        let never = || std::future::pending::<Result<&str, &str>>();
        assert_eq!(endpoint.handoff(never, timed_out).await, Err(TIMED_OUT));
        assert!(started.elapsed() >= PTY_TIMEOUT, "{:?}", started.elapsed());
        assert!(!signal.active());
        assert_eq!(*order.lock(), [("prepare", true), ("discard", false)]);
    }

    #[tokio::test]
    async fn single_flights_concurrent_requests() {
        let endpoint: Arc<Endpoint<&str>> = Arc::new(Endpoint::new(Duration::from_secs(10)));
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let first = tokio::spawn({
            let (endpoint, calls) = (endpoint.clone(), calls.clone());
            async move {
                endpoint
                    .handoff(
                        || async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            let _ = started_tx.send(());
                            let _ = release_rx.await;
                            Ok("next")
                        },
                        timed_out,
                    )
                    .await
            }
        });
        started_rx.await.unwrap();
        let second = tokio::spawn({
            let (endpoint, calls) = (endpoint.clone(), calls.clone());
            async move {
                endpoint
                    .handoff(
                        || async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            Ok("other")
                        },
                        timed_out,
                    )
                    .await
            }
        });
        release_tx.send(()).unwrap();
        assert_eq!(first.await.unwrap(), Ok("next"));
        assert_eq!(second.await.unwrap(), Ok("next"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(endpoint.signal.active());
    }

    #[tokio::test]
    async fn shutdown_clears_the_signal_before_cancelling_the_scripts_a_handoff_saved() {
        let signal = Arc::new(ServerHandoff::new(Duration::from_secs(10)));
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let endpoint: Endpoint<&str> = Endpoint::with_hooks(signal.clone(), Duration::from_secs(10), hooks(&signal, false, &order));
        assert_eq!(endpoint.handoff(|| async { Ok("next") }, timed_out).await, Ok("next"));
        endpoint.shutdown().await;
        assert_eq!(*order.lock(), [("prepare", true), ("discard", false)]);
        assert!(!signal.active());
    }

    #[tokio::test]
    async fn shutdown_clears_the_signal_and_a_later_request_prepares_a_new_handoff() {
        let endpoint: Endpoint<&str> = Endpoint::new(Duration::from_secs(10));
        let calls = AtomicUsize::new(0);
        let run = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("next")
        };
        assert_eq!(endpoint.handoff(run, timed_out).await, Ok("next"));
        assert_eq!(endpoint.handoff(run, timed_out).await, Ok("next"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(endpoint.signal.active());
        endpoint.shutdown().await;
        assert!(!endpoint.signal.active());
        assert_eq!(endpoint.handoff(run, timed_out).await, Ok("next"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(endpoint.signal.active());
    }

    #[tokio::test]
    async fn the_answer_expires_with_the_ticket() {
        let endpoint: Endpoint<&str> = Endpoint::new(Duration::from_millis(30));
        let calls = AtomicUsize::new(0);
        let run = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok("next")
        };
        endpoint.handoff(run, timed_out).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!endpoint.signal.active());
        endpoint.handoff(run, timed_out).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Code Mode's own hook reports the live full runs of this process, and its discard has nothing saved to cancel.
    #[tokio::test]
    async fn the_default_hooks_report_live_runs() {
        let token = tokio_util::sync::CancellationToken::new();
        let registered = oc_core::codemode_runs::register("cmr_handoff_hook", "ses_hook", token.clone());
        assert!(oc_core::codemode_runs::suspend_all().await);
        oc_core::codemode_runs::discard_saved().await;
        // Nothing is saved, so the run keeps going: the next server reports it interrupted.
        assert!(!token.is_cancelled());
        assert!(!oc_core::codemode_runs::saved_run("cmr_handoff_hook"));
        drop(registered);
    }
}
