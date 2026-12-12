//! Resume by replay (ocd's stand-in for upstream's interpreter snapshots, 2.4.6): what a run must record so a later
//! process can re-run its program to the point where it stopped and go on from there.
//!
//! A program is deterministic given what it reads from outside: the outcomes of its host calls (which the embedding
//! application journals itself), the values it draws from the clock and random sources, and the order it takes host
//! settlements in, which decides how its jobs interleave. A [`Recorder`] keeps the last two for one run (or one
//! session cell). Replaying, it answers each draw from the recorded values and lets host settlements through only in
//! the recorded order; once the recording is used up the run carries on live, recording again from there.
//!
//! A replay that cannot follow its recording (a draw of another kind, a settlement it can never reach) has diverged:
//! the recorder keeps the reason and the run ends.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// A value the program drew from a nondeterministic source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Draw {
    /// `Date.now()`, `new Date()`, `Date()` (and the console's timers).
    Clock { value: f64 },
    /// `Math.random()`.
    Random { value: f64 },
    /// `crypto.getRandomValues` and `crypto.randomUUID`'s bytes.
    Bytes { value: Vec<u8> },
}

impl Draw {
    fn kind(&self) -> &'static str {
        match self {
            Draw::Clock { .. } => "clock",
            Draw::Random { .. } => "random",
            Draw::Bytes { .. } => "bytes",
        }
    }
}

/// What one run recorded: its draws and the order it took host settlements in, each named by its host work's place
/// among the run's host work (0 for the first call that went to the host asynchronously).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    pub draws: Vec<Draw>,
    pub order: Vec<u64>,
}

impl Trace {
    pub fn is_empty(&self) -> bool {
        self.draws.is_empty() && self.order.is_empty()
    }
}

#[derive(Default)]
struct Replay {
    trace: Trace,
    draw: usize,
    order: usize,
}

impl Replay {
    fn done(&self) -> bool {
        self.draw >= self.trace.draws.len() && self.order >= self.trace.order.len()
    }
}

#[derive(Default)]
struct State {
    /// Everything this run drew and settled, replayed parts included, so a later save holds the whole history.
    recorded: Trace,
    replay: Option<Replay>,
    /// Set when the run was saved: nothing after that point is recorded.
    frozen: bool,
    diverged: Option<String>,
}

/// One run's recording (and, resumed, its replay). Shared between the interpreter thread and the host.
#[derive(Default)]
pub struct Recorder {
    state: Mutex<State>,
}

impl Recorder {
    /// A recorder for a fresh run.
    pub fn new() -> Arc<Recorder> {
        Arc::new(Recorder::default())
    }

    /// A recorder that replays `trace` first.
    pub fn replaying(trace: Trace) -> Arc<Recorder> {
        let replay = (!trace.is_empty()).then_some(Replay { trace, draw: 0, order: 0 });
        Arc::new(Recorder { state: Mutex::new(State { replay, ..Default::default() }) })
    }

    /// Whether the run still replays recorded draws or settlements.
    pub fn replaying_now(&self) -> bool {
        self.state.lock().unwrap().replay.as_ref().is_some_and(|r| !r.done())
    }

    /// A draw: the recorded one while replaying, else `live()` (recorded unless the run was saved).
    pub fn draw(&self, live: impl FnOnce() -> Draw) -> Draw {
        let mut state = self.state.lock().unwrap();
        if let Some(replay) = state.replay.as_mut()
            && replay.draw < replay.trace.draws.len()
        {
            let recorded = replay.trace.draws[replay.draw].clone();
            let wanted = live();
            if recorded.kind() != wanted.kind() || matches!((&recorded, &wanted), (Draw::Bytes { value: a }, Draw::Bytes { value: b }) if a.len() != b.len())
            {
                let reason = format!("the program drew {} where its recording has {}", wanted.kind(), recorded.kind());
                state.diverged.get_or_insert(reason);
                return wanted;
            }
            replay.draw += 1;
            if !state.frozen {
                state.recorded.draws.push(recorded.clone());
            }
            return recorded;
        }
        let value = live();
        if !state.frozen {
            state.recorded.draws.push(value.clone());
        }
        value
    }

    /// Whether the settlement of host work `index` may be taken now: while replaying, only the next recorded one;
    /// host work the recording never settled waits until the replay is over.
    pub fn may_settle(&self, index: u64) -> bool {
        let state = self.state.lock().unwrap();
        match state.replay.as_ref() {
            Some(replay) if replay.order < replay.trace.order.len() => replay.trace.order[replay.order] == index,
            _ => true,
        }
    }

    /// The program took the settlement of host work `index`.
    pub fn settled(&self, index: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(replay) = state.replay.as_mut()
            && replay.order < replay.trace.order.len()
            && replay.trace.order[replay.order] == index
        {
            replay.order += 1;
        }
        if !state.frozen {
            state.recorded.order.push(index);
        }
    }

    /// Whether replay still waits for recorded settlements.
    pub fn awaits_settlement(&self) -> bool {
        self.state.lock().unwrap().replay.as_ref().is_some_and(|r| r.order < r.trace.order.len())
    }

    /// Stops recording and gives what was recorded (the run is being saved).
    pub fn freeze(&self) -> Trace {
        let mut state = self.state.lock().unwrap();
        state.frozen = true;
        state.recorded.clone()
    }

    /// Records again after a save that did not go through.
    pub fn thaw(&self) {
        self.state.lock().unwrap().frozen = false;
    }

    /// What was recorded so far.
    pub fn trace(&self) -> Trace {
        self.state.lock().unwrap().recorded.clone()
    }

    /// The replay went another way than its recording: the run can't be continued.
    pub fn diverge(&self, reason: impl Into<String>) {
        self.state.lock().unwrap().diverged.get_or_insert(reason.into());
    }

    pub fn diverged(&self) -> Option<String> {
        self.state.lock().unwrap().diverged.clone()
    }
}

/// The diagnostic a run ends with when its replay diverged.
pub fn diverged_message(reason: &str) -> String {
    format!("The resumed script went another way than before the restart: {reason}.")
}

/// The recorder of the run (or session cell) whose job is running on this thread, if it records.
pub(crate) fn current() -> Option<Arc<Recorder>> {
    let rt = crate::interp::current_rt()?;
    let tag = crate::interp::runner::tag();
    rt.recorders.borrow().get(&tag).cloned()
}

/// `Date.now()` and the other clock reads.
pub(crate) fn clock(live: impl FnOnce() -> f64) -> f64 {
    match current() {
        None => live(),
        Some(recorder) => match recorder.draw(|| Draw::Clock { value: live() }) {
            Draw::Clock { value } => value,
            _ => f64::NAN,
        },
    }
}

/// `Math.random()`.
pub(crate) fn random(live: impl FnOnce() -> f64) -> f64 {
    match current() {
        None => live(),
        Some(recorder) => match recorder.draw(|| Draw::Random { value: live() }) {
            Draw::Random { value } => value,
            _ => 0.0,
        },
    }
}

/// Random bytes (`crypto`).
pub(crate) fn bytes(live: impl FnOnce() -> Vec<u8>) -> Vec<u8> {
    match current() {
        None => live(),
        Some(recorder) => match recorder.draw(|| Draw::Bytes { value: live() }) {
            Draw::Bytes { value } => value,
            _ => Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_then_replays_draws_and_order() {
        let recorder = Recorder::new();
        assert_eq!(recorder.draw(|| Draw::Clock { value: 5.0 }), Draw::Clock { value: 5.0 });
        assert!(recorder.may_settle(3));
        recorder.settled(3);
        recorder.settled(1);
        let trace = recorder.freeze();
        assert_eq!(trace, Trace { draws: vec![Draw::Clock { value: 5.0 }], order: vec![3, 1] });
        // Nothing after the save is recorded.
        recorder.draw(|| Draw::Random { value: 0.5 });
        assert_eq!(recorder.trace(), trace);

        let replay = Recorder::replaying(trace.clone());
        assert!(replay.replaying_now());
        assert_eq!(replay.draw(|| Draw::Clock { value: 99.0 }), Draw::Clock { value: 5.0 });
        assert!(!replay.may_settle(1));
        assert!(replay.may_settle(3));
        replay.settled(3);
        assert!(replay.may_settle(1));
        replay.settled(1);
        assert!(!replay.replaying_now());
        // Live again, and the history holds both parts.
        assert_eq!(replay.draw(|| Draw::Random { value: 0.25 }), Draw::Random { value: 0.25 });
        assert_eq!(replay.trace().draws.len(), 2);
        assert_eq!(replay.trace().order, vec![3, 1]);
        assert!(replay.diverged().is_none());

        let other = Recorder::replaying(trace);
        other.draw(|| Draw::Random { value: 1.0 });
        assert_eq!(other.diverged().as_deref(), Some("the program drew random where its recording has clock"));
    }
}
