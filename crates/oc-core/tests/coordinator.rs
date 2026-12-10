use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use oc_core::coordinator::*;
use oc_core::inbox::Scope;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct D {
    drains: AtomicUsize,
    log: Mutex<Vec<String>>,
}

#[async_trait]
impl Driver for D {
    async fn started(&self, key: &str) {
        self.log.lock().push(format!("started {key}"));
    }
    async fn drain(&self, _key: &str, _force: bool, _scope: Scope, _continued: bool, cancel: CancellationToken) -> Result<(), DrainError> {
        self.drains.fetch_add(1, Ordering::SeqCst);
        tokio::select! {
            _ = cancel.cancelled() => Err(DrainError::Interrupted),
            _ = tokio::time::sleep(Duration::from_millis(50)) => Ok(()),
        }
    }
    async fn settled(&self, key: &str, exit: &Exit, reason: Option<Reason>) {
        self.log.lock().push(format!("settled {key} {:?} {:?}", matches!(exit, Exit::Success), reason));
    }
}

#[tokio::test]
async fn wake_coalesces_into_second_drain() {
    let d = Arc::new(D::default());
    let c = Coordinator::new(d.clone());
    c.wake("s", Scope::Input);
    tokio::time::sleep(Duration::from_millis(10)).await;
    c.wake("s", Scope::Steer);
    c.wake("s", Scope::Steer);
    c.await_idle("s").await;
    assert_eq!(d.drains.load(Ordering::SeqCst), 2);
    assert_eq!(d.log.lock().clone(), vec!["started s", "settled s true None"]);
}

#[tokio::test]
async fn interrupt_settles_with_reason() {
    let d = Arc::new(D::default());
    let c = Coordinator::new(d.clone());
    c.wake("s", Scope::Input);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(c.interrupt("s", Some(Reason::User), true).await);
    assert!(!c.is_active("s"));
    assert_eq!(d.log.lock().last().unwrap(), "settled s false Some(User)");
    assert!(matches!(c.run("s").await, Exit::Success));
}

/// A drain that panics settles as a failed execution (upstream: a dying drain fiber) instead of leaving the
/// session active forever without a terminal event.
#[tokio::test]
async fn panicking_drain_settles_as_failure() {
    struct Panics(Mutex<Vec<String>>);
    #[async_trait]
    impl Driver for Panics {
        async fn started(&self, _key: &str) {}
        async fn drain(&self, _key: &str, _force: bool, _scope: Scope, _continued: bool, _cancel: CancellationToken) -> Result<(), DrainError> {
            tokio::task::yield_now().await;
            panic!("index out of bounds");
        }
        async fn settled(&self, key: &str, exit: &Exit, _reason: Option<Reason>) {
            let what = match exit {
                Exit::Failure(e) => format!("failed: {e}"),
                other => format!("{other:?}"),
            };
            self.0.lock().push(format!("settled {key} {what}"));
        }
    }
    let d = Arc::new(Panics(Mutex::new(vec![])));
    let c = Coordinator::new(d.clone());
    let exit = tokio::time::timeout(Duration::from_secs(5), c.run("s")).await.expect("execution settles");
    assert!(matches!(exit, Exit::Failure(_)));
    assert!(!c.is_active("s"));
    assert_eq!(d.0.lock().clone(), vec!["settled s failed: index out of bounds"]);
}

/// 2.4.6 (#68568): a resume during terminal settlement runs fresh instead of joining the settled execution.
#[tokio::test]
async fn resume_during_settlement_runs_fresh() {
    struct Settling {
        forces: Mutex<Vec<bool>>,
        settled: AtomicUsize,
        settling: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait]
    impl Driver for Settling {
        async fn started(&self, _key: &str) {}
        async fn drain(&self, _key: &str, force: bool, _scope: Scope, _continued: bool, _cancel: CancellationToken) -> Result<(), DrainError> {
            self.forces.lock().push(force);
            Ok(())
        }
        async fn settled(&self, _key: &str, _exit: &Exit, _reason: Option<Reason>) {
            if self.settled.fetch_add(1, Ordering::SeqCst) == 0 {
                self.settling.notify_one();
                self.release.notified().await;
            }
        }
    }
    let d = Arc::new(Settling {
        forces: Mutex::new(vec![]),
        settled: AtomicUsize::new(0),
        settling: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let c = Coordinator::new(d.clone());
    c.wake("session", Scope::Input);
    d.settling.notified().await;
    let resumed = tokio::spawn({
        let c = c.clone();
        async move { c.run("session").await }
    });
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    d.release.notify_one();
    assert!(matches!(resumed.await.unwrap(), Exit::Success));
    assert_eq!(d.forces.lock().clone(), vec![false, true]);
    assert_eq!(d.settled.load(Ordering::SeqCst), 2);
}
