//! Durable `execute` runs (`codemode/tool.ts` `runs`, `suspend`, `suspendAll`, `parkSaved`, `discardSaved`, 2.4.6).
//! With `full_codemode` on, a direct execute call saves `{runID}` on its running part (`session.tool.durable`) once its
//! program starts, so a restarted server can tell which run the call was waiting on. Inside a Code Mode job the run is
//! the job (`cm_<id>`); otherwise it gets a fresh `cmr_<id>`. Only `execute` saves durable data (2.4.6, #68371).
//!
//! Resume by replay (S16): ocd has no interpreter snapshots, so a planned handoff saves a run as what a re-run needs
//! to reach the same state: its input, the journal of its host calls and the interpreter's recording of its draws and
//! settlement order ([`crate::codemode_journal`]), and for a REPL cell the saved REPL state it started from. The file
//! goes in 2.4.5's snapshot store under the run's ID, with a fingerprint of its own ([`fingerprint`]), so 2.4.6's
//! snapshots and ocd's are never taken for each other. Since 2.6.4 the fingerprint names the run state's format
//! rather than the version that saved it, so a run saved before an update resumes after it (#71308). A saved run is stopped here; its job waits ([`park_saved`])
//! until this process exits or a failed handoff releases it ([`discard_saved`]). The next server re-runs it from the
//! start (`restart.rs`), answering each journaled call from the journal, and it goes on live from the first call the
//! journal doesn't hold.
//!
//! A run is saved only where 2.4.6 suspends one (see [`crate::codemode_journal`] for the refusals); one that can't be
//! saved keeps going until this process exits, and the next server reports it interrupted. A call that ends without a
//! result is cancelled here, and its saved run removed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::codemode_journal::Journal;

struct Live {
    session_id: String,
    cancel: CancellationToken,
    /// Tells this registration apart from a later one under the same run ID.
    token: u64,
    full: Option<Full>,
}

/// What a full run saves at a handoff.
#[derive(Clone)]
pub struct Full {
    pub journal: Arc<Journal>,
    /// The execute call's input, which a re-run starts from.
    pub input: Value,
    /// Where the snapshot store lives (the global cache).
    pub cache: PathBuf,
    /// Whether it runs as a REPL cell.
    pub repl: bool,
}

/// A run saved for the next server, kept so a failed handoff can still cancel it.
struct Saved {
    session_id: String,
    cache: PathBuf,
    released: tokio::sync::watch::Sender<bool>,
}

static RUNS: LazyLock<Mutex<HashMap<String, Live>>> = LazyLock::new(Default::default);
static SAVED: LazyLock<Mutex<HashMap<String, Saved>>> = LazyLock::new(Default::default);
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// What a saved run's header says it is (`header.state`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The execute call's input.
    pub input: Value,
    pub journal: crate::codemode_journal::Saved,
    /// A REPL cell's: the digest of the saved REPL state it started from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repl: Option<String>,
}

/// The format of what a saved run holds (`RUN_STATE_FORMAT`, 2.6.4 #71308, in spirit): [`State`], the journal's
/// entries and draws ([`crate::codemode_journal::Saved`]) and the host values they carry. Bump it on any change to
/// them. The ocd version is not part of the fingerprint, so a run saved before an update resumes after it; the replay
/// itself refuses a build that behaves differently (the journal's divergence check), and a REPL cell's interpreter
/// state is pinned by the snapshot build ([`oc_codemode::snapshot::build_id`]).
pub const RUN_STATE_FORMAT: &str = "run-state/1";

/// The fingerprint of the runs this build saves: ocd's replay format, the run state format and the snapshot build,
/// so 2.6.4's snapshots (whose fingerprint is the bare format) and ocd's are never taken for each other.
pub fn fingerprint() -> String {
    format!("ocd-replay/{RUN_STATE_FORMAT}/{}", oc_codemode::snapshot::build_id())
}

/// `lost`: what a run that can't be resumed fails with.
pub fn lost(run_id: &str) -> String {
    format!("Script {run_id} was lost: its saved state is gone or can't be resumed by this OpenCode build.")
}

/// The run ID of an execute call: its job's ID inside a Code Mode job, else a fresh `cmr_<ascending>`.
pub fn run_id(job: Option<&str>) -> String {
    job.map(str::to_string).unwrap_or_else(|| oc_schema::id::ascending("cmr"))
}

/// A run registered in this process; dropping it forgets the run.
pub struct Registered {
    run_id: String,
    token: u64,
}

impl Drop for Registered {
    fn drop(&mut self) {
        let mut runs = RUNS.lock();
        if runs.get(&self.run_id).is_some_and(|live| live.token == self.token) {
            runs.remove(&self.run_id);
        }
    }
}

/// Registers a run whose program stops when `cancel` fires.
pub fn register(run_id: &str, session_id: &str, cancel: CancellationToken) -> Registered {
    register_with(run_id, session_id, cancel, None)
}

/// Registers a full run, which a planned handoff saves for the next server.
pub fn register_full(run_id: &str, session_id: &str, cancel: CancellationToken, full: Full) -> Registered {
    register_with(run_id, session_id, cancel, Some(full))
}

fn register_with(run_id: &str, session_id: &str, cancel: CancellationToken, full: Option<Full>) -> Registered {
    let token = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    RUNS.lock().insert(run_id.to_string(), Live { session_id: session_id.to_string(), cancel, token, full });
    Registered { run_id: run_id.to_string(), token }
}

/// The journal of a full run registered in this process.
pub fn journal(run_id: &str) -> Option<Arc<Journal>> {
    RUNS.lock().get(run_id).and_then(|live| live.full.as_ref().map(|full| full.journal.clone()))
}

/// `cancelLive`: interrupts a run still registered in this process, when it belongs to `session_id`.
pub fn cancel_live(run_id: &str, session_id: &str) {
    let live = {
        let mut runs = RUNS.lock();
        if runs.get(run_id).is_none_or(|live| live.session_id != session_id) {
            return;
        }
        runs.remove(run_id)
    };
    if let Some(live) = live {
        live.cancel.cancel();
    }
}

/// What a direct execute call needs to run durably (`full_codemode` on).
#[derive(Clone)]
pub struct Durable {
    pub app: std::sync::Arc<crate::app::App>,
    /// The Code Mode job the call runs in, whose ID is the run's.
    pub job: Option<String>,
}

/// `suspend`: saves a live full run for the next server and stops it here, without cancelling its job. False, leaving
/// the run running, when it can't be saved now (see [`crate::codemode_journal`]); false too when its file can't be
/// written, which stops the run like any other unsaved one (as 2.4.6 does).
pub fn suspend(run_id: &str) -> bool {
    let Some((session_id, cancel, full)) =
        RUNS.lock().get(run_id).and_then(|live| Some((live.session_id.clone(), live.cancel.clone(), live.full.clone()?)))
    else {
        return false;
    };
    let base = full.journal.base.lock().clone();
    // A REPL cell is saved alone, from the saved state it started on: one sharing its interpreter with another cell
    // can't be re-run by itself.
    if full.repl
        && (base.is_none() || crate::codemode_repl::global().active_runs(&session_id, Some(run_id)).iter().any(|id| id != run_id))
    {
        tracing::debug!(runID = run_id, "Code Mode cell can't be suspended: it shares its REPL state with another cell");
        return false;
    }
    let journal = match full.journal.freeze() {
        Ok(journal) => journal,
        Err(reason) => {
            tracing::debug!(runID = run_id, reason = %reason, "Code Mode run can't be suspended");
            return false;
        }
    };
    let state = State { input: full.input.clone(), journal, repl: base.filter(|_| full.repl) };
    let header = crate::codemode_snapshots::Header {
        fingerprint: fingerprint(),
        run_id: run_id.to_string(),
        session_id: session_id.clone(),
        state: serde_json::to_value(&state).unwrap_or(Value::Null),
    };
    let store = crate::codemode_snapshots::Store::new(&full.cache);
    if let Err(error) = store.write(run_id, &header, &[]) {
        tracing::warn!(runID = run_id, error = %error, "failed to save a Code Mode run for the next server");
        RUNS.lock().remove(run_id);
        cancel.cancel();
        return false;
    }
    // A saved cell's interpreter is left behind, as upstream detaches a suspended one: what the stopped cell did here
    // is never saved over the REPL state the next server re-runs it on.
    if full.repl {
        crate::codemode_repl::global().forget(&session_id);
    }
    let (released, _) = tokio::sync::watch::channel(false);
    SAVED.lock().insert(run_id.to_string(), Saved { session_id, cache: full.cache.clone(), released });
    RUNS.lock().remove(run_id);
    // Saved: the run stops here, and its job waits for the next server (or a failed handoff).
    cancel.cancel();
    true
}

/// The handoff's save pass gets one attempt per run and stays inside the client's request budget.
const SUSPEND_BUDGET: std::time::Duration = std::time::Duration::from_millis(1_500);

/// `suspendAll`: saves every live full run for a planned handoff, one attempt each, and says whether there were runs
/// to save, which caps the daemon's share of the client's request budget. Every run registered here is a full one
/// (only `full_codemode` registers runs).
pub async fn suspend_all() -> bool {
    let candidates: Vec<String> = {
        let runs = RUNS.lock();
        if runs.is_empty() {
            return false;
        }
        runs.iter().filter(|(_, live)| live.full.is_some()).map(|(id, _)| id.clone()).collect()
    };
    let pass = async {
        for run_id in candidates {
            suspend(&run_id);
            tokio::task::yield_now().await;
        }
    };
    let _ = tokio::time::timeout(SUSPEND_BUDGET, pass).await;
    true
}

/// `savedRun`: whether the run with this ID was saved for the next server.
pub fn saved_run(run_id: &str) -> bool {
    SAVED.lock().contains_key(run_id)
}

/// `parkSaved`: holds a saved script's job until a failed handoff releases it to settle. Returns at once for a run
/// that wasn't saved.
pub async fn park_saved(run_id: &str) {
    let Some(mut released) = SAVED.lock().get(run_id).map(|saved| saved.released.subscribe()) else { return };
    let _ = released.wait_for(|released| *released).await;
}

/// Whether a saved run's job is parked, waiting for the handoff's outcome: for tests that play both servers in one
/// process and must let the first finish stopping.
#[doc(hidden)]
pub fn parked(run_id: &str) -> bool {
    SAVED.lock().get(run_id).is_some_and(|saved| saved.released.receiver_count() > 0)
}

/// `discardSaved`: cancels the runs a failed or abandoned handoff saved, removing their saved files so they end
/// interrupted instead of resuming.
pub async fn discard_saved() {
    let saved: Vec<(String, Saved)> = SAVED.lock().drain().collect();
    for (run_id, saved) in saved {
        remove_saved(&saved.cache, &run_id, &saved.session_id);
        saved.released.send_replace(true);
    }
}

/// Removes a saved run's file when its header names this run and session.
fn remove_saved(cache: &std::path::Path, run_id: &str, session_id: &str) {
    let store = crate::codemode_snapshots::Store::new(cache);
    if let Some(saved) = store.read(run_id)
        && (saved.header.run_id != run_id || saved.header.session_id != session_id)
    {
        return;
    }
    store.remove(run_id);
}

/// Whether a run is registered in this process.
pub fn is_live(run_id: &str) -> bool {
    RUNS.lock().contains_key(run_id)
}

/// Reads the run `run_id` saved for this server: its state, when the file is this build's and names this run and
/// session. A file this build can't resume is removed; another session's is left alone.
pub fn read_saved(cache: &std::path::Path, run_id: &str, session_id: &str) -> Option<State> {
    let store = crate::codemode_snapshots::Store::new(cache);
    let saved = store.read(run_id)?;
    if saved.header.run_id != run_id || saved.header.session_id != session_id {
        return None;
    }
    let state = (saved.header.fingerprint == fingerprint()).then(|| serde_json::from_value::<State>(saved.header.state).ok()).flatten();
    if state.is_none() {
        tracing::debug!(runID = run_id, fingerprint = %saved.header.fingerprint, "Code Mode run cannot be resumed by this server");
        store.remove(run_id);
    }
    state
}

/// The execute call's cancel phase: stops the run here and removes the saved run a later wait would have resumed,
/// when it belongs to this run and session.
pub fn cancel(cache: &std::path::Path, run_id: &str, session_id: &str) {
    cancel_live(run_id, session_id);
    let saved = {
        let mut saved = SAVED.lock();
        if saved.get(run_id).is_some_and(|s| s.session_id == session_id) { saved.remove(run_id) } else { None }
    };
    if let Some(saved) = saved {
        saved.released.send_replace(true);
    }
    remove_saved(cache, run_id, session_id);
}

/// Forgets the runs this process saved without releasing their jobs, as this process's exit does: for tests that
/// restart a server in the same process.
#[doc(hidden)]
pub fn forget_saved() {
    for (_, saved) in SAVED.lock().drain() {
        // The parked jobs stay parked, as they would until the process ended.
        std::mem::forget(saved.released);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_cancel() {
        assert_eq!(run_id(Some("cm_1")), "cm_1");
        assert!(run_id(None).starts_with("cmr_"));
        let token = CancellationToken::new();
        let registered = register("cmr_test_live", "ses_a", token.clone());
        assert!(is_live("cmr_test_live"));
        // Another session's cancel leaves the run alone.
        cancel_live("cmr_test_live", "ses_b");
        assert!(!token.is_cancelled());
        cancel_live("cmr_test_live", "ses_a");
        assert!(token.is_cancelled());
        assert!(!is_live("cmr_test_live"));
        drop(registered);
        let later = register("cmr_test_live", "ses_a", CancellationToken::new());
        drop(later);
        assert!(!is_live("cmr_test_live"));
    }

    /// execute-durable.test.ts (2.6.4): the fingerprint names the run state's format, not the version, so a run saved
    /// by one version resumes in the next; a file in another format (a build before 2.6.4's catch-up saved its version
    /// there) is lost and removed.
    #[test]
    fn the_fingerprint_is_the_run_state_format() {
        assert_eq!(fingerprint(), format!("ocd-replay/run-state/1/{}", oc_codemode::snapshot::build_id()));
        assert!(!fingerprint().contains(env!("CARGO_PKG_VERSION")));
        assert_eq!(lost("cm_1"), "Script cm_1 was lost: its saved state is gone or can't be resumed by this OpenCode build.");
        let cache = tempfile::tempdir().unwrap();
        let store = crate::codemode_snapshots::Store::new(cache.path());
        let state = State { input: serde_json::json!({ "code": "1" }), journal: Default::default(), repl: None };
        let header = |fingerprint: String| crate::codemode_snapshots::Header {
            fingerprint,
            run_id: "cm_format".into(),
            session_id: "ses_a".into(),
            state: serde_json::to_value(&state).unwrap(),
        };
        store.write("cm_format", &header(fingerprint()), &[]).unwrap();
        assert_eq!(read_saved(cache.path(), "cm_format", "ses_a"), Some(state.clone()));
        for older in [format!("ocd-replay/0.5.8/{}", oc_codemode::snapshot::build_id()), "run-state/1".to_string()] {
            store.write("cm_format", &header(older), &[]).unwrap();
            assert_eq!(read_saved(cache.path(), "cm_format", "ses_a"), None);
            assert!(store.read("cm_format").is_none());
        }
    }

    #[tokio::test]
    async fn saves_a_run_parks_its_job_and_discards_it_on_a_failed_handoff() {
        let cache = tempfile::tempdir().unwrap();
        let token = CancellationToken::new();
        let journal = Journal::new();
        let full = Full { journal: journal.clone(), input: serde_json::json!({ "code": "1" }), cache: cache.path().into(), repl: false };
        let _registered = register_full("cm_test_save", "ses_a", token.clone(), full);
        // A call that isn't safe to repeat refuses the save, and the run keeps going.
        let crate::codemode_journal::Begin::Live(call) = journal.begin("tool", "edit", "x", false) else { panic!() };
        assert!(!suspend("cm_test_save"));
        assert!(!token.is_cancelled() && is_live("cm_test_save"));
        call.finish(serde_json::json!({ "ok": true }));
        assert!(suspend("cm_test_save"));
        assert!(token.is_cancelled() && saved_run("cm_test_save") && !is_live("cm_test_save"));
        let state = read_saved(cache.path(), "cm_test_save", "ses_a").unwrap();
        assert_eq!(state.input, serde_json::json!({ "code": "1" }));
        assert_eq!(state.journal.entries.len(), 1);
        // Another session's read leaves it alone.
        assert!(read_saved(cache.path(), "cm_test_save", "ses_b").is_none());
        // The job waits until a failed handoff releases it, and the file goes.
        let parked = tokio::spawn(park_saved("cm_test_save"));
        tokio::task::yield_now().await;
        assert!(!parked.is_finished());
        discard_saved().await;
        tokio::time::timeout(std::time::Duration::from_secs(30), parked).await.unwrap().unwrap();
        assert!(!saved_run("cm_test_save"));
        assert!(read_saved(cache.path(), "cm_test_save", "ses_a").is_none());
    }
}
