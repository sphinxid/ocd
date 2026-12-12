//! One execution's job queue. Port of `interpreter/runner.ts`.
//!
//! Program code runs only inside a job, one job at a time and each to completion, as in a JavaScript engine:
//! promise reactions and resumed awaits queue in order, host work runs concurrently and settles its promise as a
//! later job, and the program is stuck exactly when no job is queued and no host work is running.
//!
//! Upstream keeps program activations on an explicit stack and splits it at the innermost async boundary when a body
//! awaits. Here a *task* is a Rust future: an async body (the program, an async function, an async generator body, a
//! tool call's argument crossing) owns one, and every synchronous activation it calls runs nested inside that future.
//! An `await` parks the innermost running task (its future returns `Pending` up to the task boundary) and attaches a
//! reaction that polls it again as a job. Calling an async function polls its new task at once, nested in the caller,
//! so its body runs synchronously until it first awaits, exactly like upstream's `Call` with an `AsyncBoundary`.
//!
//! Host work (tool calls, async extension globals, `fetch`) runs as host futures polled on the interpreter thread and
//! woken through a thread-safe queue; a finished one pushes its settlement into an inbox that is drained only when
//! the job queue is empty. A blocking host call (`search`, synchronous extension globals) holds the current job: the
//! interpreter thread waits for it, polling other host work meanwhile.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use futures::future::LocalBoxFuture;
use indexmap::IndexMap;

use super::errors::{locate, range_error, type_error, Diagnostic, DiagnosticKind, ErrorType, JsResult, PendingThrow, Thrown};
use super::globals::normalize_error;
use super::limits::MAX_PENDING_PROMISES;
use super::Rt;
use crate::ast::Loc;
use crate::object::{get, Obj, ObjKind};
use crate::value::{PropKey, Value};

pub type Exit = Result<Value, Thrown>;
pub type TaskId = usize;
pub type Job = Box<dyn FnOnce()>;

thread_local! {
    /// The session cell the running job belongs to (0 outside sessions): jobs, reactions, host calls and promises
    /// carry the tag active when they were made.
    static TAG: Cell<u32> = const { Cell::new(0) };
}

pub fn tag() -> u32 {
    TAG.with(|t| t.get())
}

pub fn set_tag(tag: u32) {
    TAG.with(|t| t.set(tag))
}

/// What cancels a host call whose cell ended before it settled.
pub type Cancel = Box<dyn FnOnce()>;

/// [[PromiseState]].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PState {
    Pending,
    Fulfilled,
    Rejected,
}

/// A promise's internal slots. The result is kept as thrown, so a handler receives it materialized.
pub struct PromiseState {
    /// Creation order, for reporting unhandled rejections in the order their promises were made.
    pub id: u64,
    /// The session cell that made it.
    pub tag: u32,
    state: Cell<PState>,
    result: RefCell<Option<Exit>>,
    reactions: RefCell<Vec<Rc<Reaction>>>,
    /// [[PromiseIsHandled]]: a reaction was attached, so a rejection is not reported as unhandled.
    handled: Cell<bool>,
}

impl PromiseState {
    pub fn state(&self) -> PState {
        self.state.get()
    }
    pub fn teardown(&self) -> Box<dyn std::any::Any> {
        Box::new((std::mem::take(&mut *self.reactions.borrow_mut()), self.result.borrow_mut().take()))
    }
}

type ReactionFn = Box<dyn FnOnce(Exit)>;

/// A settled promise's reaction, run as a job.
pub struct Reaction(RefCell<Option<ReactionFn>>, u32);

impl Reaction {
    pub fn new(f: impl FnOnce(Exit) + 'static) -> Rc<Reaction> {
        Rc::new(Reaction(RefCell::new(Some(Box::new(f))), tag()))
    }
    fn run(&self, exit: Exit) {
        let f = self.0.borrow_mut().take();
        if let Some(f) = f {
            f(exit)
        }
    }
}

/// A fulfilled promise's value; `None` while it is pending or once it rejected.
pub fn fulfilled_value(promise: &Obj) -> Option<Value> {
    let state = promise_state(promise)?;
    if state.state() != PState::Fulfilled {
        return None;
    }
    match &*state.result.borrow() {
        Some(Ok(v)) => Some(v.clone()),
        _ => None,
    }
}

/// How a settled promise settled (session snapshots).
pub fn settled_result(p: &PromiseState) -> Option<Exit> {
    p.result.borrow().clone()
}

/// Whether a handler was ever attached (session snapshots).
pub fn promise_handled(p: &PromiseState) -> bool {
    p.handled.get()
}

/// Marks a promise handled, so its rejection is not reported (a restored session's).
pub fn mark_handled(promise: &Obj) {
    if let Some(p) = promise_state(promise) {
        p.handled.set(true);
    }
}

pub fn promise_state(promise: &Obj) -> Option<&Rc<PromiseState>> {
    match promise.kind() {
        ObjKind::Promise(p) => Some(p),
        _ => None,
    }
}

/// The functions that settle one promise, at most once between them (CreateResolvingFunctions, for host callers).
/// A failure without a location is located at `site`, the call that created the promise.
#[derive(Clone)]
pub struct Resolving {
    pub promise: Obj,
    done: Rc<Cell<bool>>,
    site: Option<Loc>,
}

impl Resolving {
    pub fn resolve(&self, rt: &Rt, resolution: Value) {
        if self.done.replace(true) {
            return;
        }
        rt.runner.resolve_with(rt, &self.promise, resolution, self.site);
    }
    pub fn reject(&self, rt: &Rt, reason: Thrown) {
        if self.done.replace(true) {
            return;
        }
        rt.runner.settle(rt, &self.promise, Err(locate(reason, self.site)));
    }
    /// Rejects with how host work ended, delivered while the program is elsewhere: the failure is located at the call
    /// and given the stack of the frame awaiting it (upstream `deliver`).
    pub fn reject_delivered(&self, rt: &Rt, reason: Thrown) {
        if self.done.get() {
            return;
        }
        let reason = locate(reason, self.site);
        super::stack::trace_failure(&reason, |top| rt.runner.settled_trace(top, &self.promise));
        self.reject(rt, reason);
    }
    /// Settles with a completion: a fulfillment value is resolved, so a thenable is adopted.
    pub fn settle_with(&self, rt: &Rt, completion: Exit) {
        match completion {
            Ok(v) => self.resolve(rt, v),
            Err(e) => self.reject(rt, e),
        }
    }
}

/// Wakes the interpreter thread from any thread (host futures).
#[derive(Default)]
pub struct External {
    queue: Mutex<Vec<usize>>,
    cond: Condvar,
}

/// The id a blocking host call's waker reports.
const BLOCKING: usize = usize::MAX;

impl External {
    /// Wakes the interpreter thread without settling anything (a session's commands).
    pub fn wake(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.push(usize::MAX - 1);
        self.cond.notify_all();
    }
}

struct HostWaker {
    id: usize,
    external: Arc<External>,
}

impl Wake for HostWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref()
    }
    fn wake_by_ref(self: &Arc<Self>) {
        let mut queue = self.external.queue.lock().unwrap();
        queue.push(self.id);
        self.external.cond.notify_all();
    }
}

struct Parked {
    tag: u32,
    promise: Obj,
    node: Option<Loc>,
    /// The awaited expression, so a host failure can tell whether this `await` waits on its call directly.
    argument: Option<Loc>,
}

/// How a run ended.
pub enum Outcome {
    /// The program's body completed (its copied-out value, or how it failed).
    Done(Exit),
    /// The deadline passed or the caller cancelled.
    Stopped,
}

pub struct Runner {
    tasks: RefCell<Vec<Option<LocalBoxFuture<'static, ()>>>>,
    running: RefCell<Vec<TaskId>>,
    /// The promise an async task's body settles (its AsyncBoundary result).
    task_results: RefCell<HashMap<TaskId, Obj>>,
    queue: RefCell<VecDeque<(u32, Job)>>,
    /// Settlements of finished host work, each with its cell, cancellation and its place among the cell's host work.
    inbox: RefCell<VecDeque<(u32, Job, Option<Cancel>, u64)>>,
    hosts: RefCell<Vec<Option<LocalBoxFuture<'static, Job>>>>,
    /// The cell, cancellation and place (among its cell's host work) of each live host call, by host id.
    host_cells: RefCell<HashMap<usize, (u32, Option<Cancel>, u64)>>,
    /// How much host work each cell started, which numbers its settlements for resume by replay.
    host_counts: RefCell<HashMap<u32, u64>>,
    host_live: Cell<usize>,
    pub external: Arc<External>,
    pending: Cell<usize>,
    next_id: Cell<u64>,
    /// Rejections nothing handled yet, described when they happened so reporting them at the end is cheap.
    unhandled: RefCell<BTreeMap<u64, (u32, Diagnostic)>>,
    /// Bodies suspended at an `await` and the promise each waits on, so a stall can point at the one that is stuck.
    parked: RefCell<IndexMap<TaskId, Parked>>,
    /// The call-stack entries of suspended tasks (`interp::stack`).
    stacks: RefCell<HashMap<TaskId, Vec<super::stack::Entry>>>,
    /// The intrinsic `Promise.prototype.then`, so adopting a native promise skips exposing its rejection first.
    pub intrinsic_then: RefCell<Option<Obj>>,
    stopping: Cell<bool>,
}

impl Default for Runner {
    fn default() -> Self {
        Runner {
            tasks: RefCell::new(Vec::new()),
            running: RefCell::new(Vec::new()),
            task_results: RefCell::new(HashMap::new()),
            queue: RefCell::new(VecDeque::new()),
            inbox: RefCell::new(VecDeque::new()),
            hosts: RefCell::new(Vec::new()),
            host_cells: RefCell::new(HashMap::new()),
            host_counts: RefCell::new(HashMap::new()),
            host_live: Cell::new(0),
            external: Arc::new(External::default()),
            pending: Cell::new(0),
            next_id: Cell::new(0),
            unhandled: RefCell::new(BTreeMap::new()),
            parked: RefCell::new(IndexMap::new()),
            stacks: RefCell::new(HashMap::new()),
            intrinsic_then: RefCell::new(None),
            stopping: Cell::new(false),
        }
    }
}

/// Suspends the running task until `slot` is filled by the job that resumes it.
pub struct Suspend<T> {
    slot: Rc<RefCell<Option<T>>>,
}

impl<T> Future for Suspend<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<T> {
        match self.slot.borrow_mut().take() {
            Some(v) => Poll::Ready(v),
            None => Poll::Pending,
        }
    }
}

pub fn suspend<T>(slot: Rc<RefCell<Option<T>>>) -> Suspend<T> {
    Suspend { slot }
}

impl Runner {
    // --- Tasks ---

    /// The task being polled, innermost first.
    pub fn current(&self) -> Option<TaskId> {
        self.running.borrow().last().copied()
    }

    /// Registers a task without running it.
    pub fn create_task(&self, future: LocalBoxFuture<'static, ()>) -> TaskId {
        let mut tasks = self.tasks.borrow_mut();
        tasks.push(Some(future));
        tasks.len() - 1
    }

    /// Starts a task now: it runs, nested in whatever is running, until it first suspends or ends.
    pub fn spawn(&self, future: LocalBoxFuture<'static, ()>) -> TaskId {
        let id = self.create_task(future);
        self.poll_task(id);
        id
    }

    /// Starts an async body whose completion settles `result` (an AsyncBoundary).
    pub fn spawn_async(&self, future: LocalBoxFuture<'static, ()>, result: &Obj) -> TaskId {
        let id = self.create_task(future);
        self.task_results.borrow_mut().insert(id, result.clone());
        self.poll_task(id);
        id
    }

    /// Continues a task until it suspends again or ends; returns whether it ended.
    pub fn poll_task(&self, id: TaskId) -> bool {
        let future = self.tasks.borrow_mut().get_mut(id).and_then(|slot| slot.take());
        let Some(mut future) = future else { return true };
        self.running.borrow_mut().push(id);
        // The task's own frames go back on top of whatever resumes it, and come off again when it suspends.
        let base = super::stack::depth();
        if let Some(saved) = self.stacks.borrow_mut().remove(&id) {
            super::stack::restore(saved);
        }
        let waker = futures::task::noop_waker();
        let poll = future.as_mut().poll(&mut Context::from_waker(&waker));
        let own = super::stack::split_off(base);
        self.running.borrow_mut().pop();
        if poll.is_pending() && !own.is_empty() {
            self.stacks.borrow_mut().insert(id, own);
        }
        match poll {
            Poll::Ready(()) => {
                self.task_results.borrow_mut().remove(&id);
                drop(future);
                true
            }
            Poll::Pending => {
                if let Some(slot) = self.tasks.borrow_mut().get_mut(id) {
                    *slot = Some(future);
                }
                false
            }
        }
    }

    pub fn enqueue(&self, job: impl FnOnce() + 'static) {
        self.queue.borrow_mut().push_back((tag(), Box::new(job)));
    }

    fn enqueue_reaction(&self, reaction: Rc<Reaction>, settled: Exit) {
        let tag = reaction.1;
        self.queue.borrow_mut().push_back((tag, Box::new(move || reaction.run(settled))));
    }

    /// The next queued job and its cell.
    pub fn next_job(&self) -> Option<(u32, Job)> {
        self.queue.borrow_mut().pop_front()
    }

    /// Whether a job of cell `tag` is queued.
    pub fn has_job(&self, tag: u32) -> bool {
        self.queue.borrow().iter().any(|(t, _)| *t == tag)
    }

    /// The next host settlement and its cell. A cell that replays its recording (resume by replay) takes its
    /// settlements only in the recorded order; each settlement taken is recorded.
    pub fn next_settlement(&self, rt: &super::Interp) -> Option<(u32, Job)> {
        let recorders = rt.recorders.borrow();
        let position = {
            let inbox = self.inbox.borrow();
            inbox.iter().position(|(tag, _, _, index)| recorders.get(tag).is_none_or(|r| r.may_settle(*index)))
        }?;
        let (tag, job, _, index) = self.inbox.borrow_mut().remove(position)?;
        if let Some(recorder) = recorders.get(&tag) {
            recorder.settled(index);
        }
        Some((tag, job))
    }

    /// The cells whose replay waits for a settlement nothing can deliver any more: no host work of theirs is running,
    /// and the one their recording takes next is not among the finished ones. Their replay diverged.
    pub fn stuck_replays(&self, rt: &super::Interp) -> Vec<u32> {
        let recorders = rt.recorders.borrow();
        recorders
            .iter()
            .filter(|(tag, recorder)| {
                recorder.awaits_settlement()
                    && !self.host_cells.borrow().values().any(|(t, _, _)| t == *tag)
                    && !self.inbox.borrow().iter().any(|(t, _, _, index)| t == *tag && recorder.may_settle(*index))
            })
            .map(|(tag, _)| *tag)
            .collect()
    }

    /// Whether host work is still running.
    pub fn host_busy(&self) -> bool {
        self.host_live.get() > 0
    }

    /// Whether host work of cell `tag` is still running or waiting to settle.
    pub fn host_busy_for(&self, tag: u32) -> bool {
        self.host_cells.borrow().values().any(|(t, _, _)| *t == tag) || self.inbox.borrow().iter().any(|(t, _, _, _)| *t == tag)
    }

    /// Waits for host work (or a wake-up) until `limit`.
    pub fn wait(&self, limit: Option<Instant>) {
        self.wait_host(limit);
    }

    /// Sleeps until something wakes the thread (a session with nothing to do).
    pub fn sleep(&self) {
        {
            let mut queue = self.external.queue.lock().unwrap();
            while queue.is_empty() {
                queue = self.external.cond.wait(queue).unwrap();
            }
        }
        self.wait_host(None);
    }

    /// Drops the queued jobs of cell `tag` (it was interrupted).
    pub fn drop_jobs(&self, tag: u32) {
        let dropped: Vec<(u32, Job)> = {
            let mut queue = self.queue.borrow_mut();
            let (dropped, kept): (VecDeque<_>, VecDeque<_>) = queue.drain(..).partition(|(t, _)| *t == tag);
            *queue = kept;
            dropped.into_iter().collect()
        };
        drop(dropped);
    }

    /// A runner whose host work wakes through `external` (a session's, which its commands also wake).
    pub fn with_external(external: Arc<External>) -> Runner {
        Runner { external, ..Default::default() }
    }

    /// Cancels the host calls of cell `tag` (all cells when `None`) that have not settled in the program yet: each
    /// settles with its cancellation instead.
    pub fn cancel_hosts(&self, tag: Option<u32>) {
        let matches = |t: u32| tag.is_none_or(|tag| tag == t);
        let ids: Vec<usize> = self.host_cells.borrow().iter().filter(|(_, (t, _, _))| matches(*t)).map(|(id, _)| *id).collect();
        let mut cancels = Vec::new();
        for id in ids {
            let (_, cancel, _) = self.host_cells.borrow_mut().remove(&id).unwrap();
            let future = self.hosts.borrow_mut().get_mut(id).and_then(|slot| slot.take());
            if future.is_some() {
                self.host_live.set(self.host_live.get() - 1);
            }
            drop(future);
            cancels.extend(cancel);
        }
        let kept: VecDeque<(u32, Job, Option<Cancel>, u64)> = {
            let mut inbox = self.inbox.borrow_mut();
            let mut kept = VecDeque::new();
            for (t, job, cancel, index) in inbox.drain(..) {
                match cancel {
                    Some(cancel) if matches(t) => {
                        drop(job);
                        cancels.push(cancel);
                    }
                    cancel => kept.push_back((t, job, cancel, index)),
                }
            }
            kept
        };
        *self.inbox.borrow_mut() = kept;
        for cancel in cancels {
            cancel();
        }
    }

    /// The rejections of cell `tag` no handler observed, in creation order; they are reported once.
    pub fn take_unhandled(&self, tag: u32) -> Vec<Diagnostic> {
        let mut unhandled = self.unhandled.borrow_mut();
        let ids: Vec<u64> = unhandled.iter().filter(|(_, (t, _))| *t == tag).map(|(id, _)| *id).collect();
        ids.into_iter().filter_map(|id| unhandled.remove(&id)).map(|(_, d)| d).collect()
    }

    // --- Host work ---

    /// Starts host work now (so admission and hooks happen at the call site); its completion settles through the
    /// returned job in a later turn, in completion order.
    pub fn host(&self, work: LocalBoxFuture<'static, Job>) {
        self.host_call(work, None)
    }

    /// `host` for a call a session cancels when its cell ends (`cancel` settles it instead).
    pub fn host_call(&self, work: LocalBoxFuture<'static, Job>, cancel: Option<Cancel>) {
        let id = {
            let mut hosts = self.hosts.borrow_mut();
            hosts.push(Some(work));
            hosts.len() - 1
        };
        let tag = tag();
        let index = {
            let mut counts = self.host_counts.borrow_mut();
            let count = counts.entry(tag).or_insert(0);
            *count += 1;
            *count - 1
        };
        self.host_cells.borrow_mut().insert(id, (tag, cancel, index));
        self.host_live.set(self.host_live.get() + 1);
        self.poll_host(id);
    }

    fn poll_host(&self, id: usize) {
        let future = self.hosts.borrow_mut().get_mut(id).and_then(|slot| slot.take());
        let Some(mut future) = future else { return };
        let waker = Waker::from(Arc::new(HostWaker { id, external: self.external.clone() }));
        match future.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(settle) => {
                self.host_live.set(self.host_live.get() - 1);
                drop(future);
                let (tag, cancel, index) = self.host_cells.borrow_mut().remove(&id).unwrap_or((0, None, 0));
                // Interrupted by the program ending: nothing is left to settle.
                if !self.stopping.get() {
                    self.inbox.borrow_mut().push_back((tag, settle, cancel, index));
                }
            }
            Poll::Pending => {
                if let Some(slot) = self.hosts.borrow_mut().get_mut(id) {
                    *slot = Some(future);
                }
            }
        }
    }

    /// Waits until a host future is woken (or `limit` passes), then polls the woken ones. Returns whether the
    /// blocking call's future was among them.
    fn wait_host(&self, limit: Option<Instant>) -> bool {
        let woken: Vec<usize> = {
            let mut queue = self.external.queue.lock().unwrap();
            if queue.is_empty() {
                let wait = match limit {
                    Some(d) => d.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)),
                    None => Duration::from_millis(50),
                };
                queue = self.external.cond.wait_timeout(queue, wait).unwrap().0;
            }
            std::mem::take(&mut *queue)
        };
        let mut blocking = false;
        let mut seen = HashSet::new();
        for id in woken {
            if id == BLOCKING {
                blocking = true;
            } else if seen.insert(id) {
                self.poll_host(id);
            }
        }
        blocking
    }

    /// A blocking host call: no other job runs until it ends, as with a synchronous host call. The deadline and
    /// cancellation still interrupt it.
    pub fn block_on<T>(&self, rt: &Rt, work: impl Future<Output = T>) -> JsResult<T> {
        let mut work = std::pin::pin!(work);
        let waker = Waker::from(Arc::new(HostWaker { id: BLOCKING, external: self.external.clone() }));
        loop {
            if let Poll::Ready(v) = work.as_mut().poll(&mut Context::from_waker(&waker)) {
                return Ok(v);
            }
            loop {
                if rt.interrupt.fired.get() || stop_requested(rt) {
                    rt.interrupt.fired.set(true);
                    return Err(Thrown::Interrupt);
                }
                if self.wait_host(rt.interrupt.deadline.get()) {
                    break;
                }
            }
        }
    }

    /// Wakes the main loop without resuming anything (cancellation).
    pub fn notify(&self) {
        let _guard = self.external.queue.lock().unwrap();
        self.external.cond.notify_all();
    }

    // --- Promise abstract operations ---

    /// A new pending promise; every pending promise counts toward the limit until it settles.
    pub fn new_promise(&self, rt: &Rt) -> JsResult<Obj> {
        if self.pending.get() >= MAX_PENDING_PROMISES {
            return Err(range_error(format!(
                "Too many pending promises (limit {MAX_PENDING_PROMISES}); await promises before creating more."
            )));
        }
        self.pending.set(self.pending.get() + 1);
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let state = Rc::new(PromiseState {
            id,
            tag: tag(),
            state: Cell::new(PState::Pending),
            result: RefCell::new(None),
            reactions: RefCell::new(Vec::new()),
            handled: Cell::new(false),
        });
        Ok(Obj::new(Some(rt.builtins.promise.clone()), ObjKind::Promise(state)))
    }

    pub fn resolving(&self, promise: &Obj, site: Option<Loc>) -> Resolving {
        Resolving { promise: promise.clone(), done: Rc::new(Cell::new(false)), site }
    }

    /// PerformPromiseThen with one reaction for either outcome; marks the promise handled.
    pub fn then(&self, promise: &Obj, reaction: Rc<Reaction>) {
        let Some(p) = promise_state(promise) else { return };
        if p.state.get() == PState::Pending {
            p.reactions.borrow_mut().push(reaction);
        } else {
            if p.state.get() == PState::Rejected {
                self.unhandled.borrow_mut().remove(&p.id);
            }
            let settled = p.result.borrow().clone().unwrap_or(Ok(Value::Undefined));
            self.enqueue_reaction(reaction, settled);
        }
        p.handled.set(true);
    }

    /// Removes a reaction an internal consumer no longer needs, so a long-pending promise does not keep it.
    pub fn detach(&self, promise: &Obj, reaction: &Rc<Reaction>) {
        if let Some(p) = promise_state(promise) {
            let mut reactions = p.reactions.borrow_mut();
            if let Some(index) = reactions.iter().position(|r| Rc::ptr_eq(r, reaction)) {
                reactions.remove(index);
            }
        }
    }

    /// PromiseResolve(%Promise%, value).
    pub fn promise_resolve(&self, rt: &Rt, value: Value) -> JsResult<Obj> {
        if let Value::Object(o) = &value
            && o.is_promise()
        {
            return Ok(o.clone());
        }
        let promise = self.new_promise(rt)?;
        self.resolve_with(rt, &promise, value, None);
        Ok(promise)
    }

    pub fn settle(&self, rt: &Rt, promise: &Obj, completion: Exit) {
        let Some(p) = promise_state(promise) else { return };
        if p.state.get() != PState::Pending {
            return;
        }
        self.pending.set(self.pending.get().saturating_sub(1));
        p.state.set(if completion.is_ok() { PState::Fulfilled } else { PState::Rejected });
        *p.result.borrow_mut() = Some(completion.clone());
        let reactions = std::mem::take(&mut *p.reactions.borrow_mut());
        if let Err(error) = &completion
            && !p.handled.get()
            && !matches!(error, Thrown::Interrupt)
        {
            let failure = normalize_error(error);
            self.unhandled.borrow_mut().insert(
                p.id,
                (p.tag, Diagnostic { message: format!("Unhandled rejection from an un-awaited promise: {}", failure.message), ..failure }),
            );
        }
        let _ = rt;
        for reaction in reactions {
            self.enqueue_reaction(reaction, completion.clone());
        }
    }

    pub fn resolve_with(&self, rt: &Rt, promise: &Obj, resolution: Value, site: Option<Loc>) {
        if let Value::Object(o) = &resolution
            && Obj::ptr_eq(o, promise)
        {
            let cycle = locate(type_error("Chaining cycle detected: a promise cannot resolve with itself."), site);
            return self.settle(rt, promise, Err(cycle));
        }
        let Value::Object(thenable) = &resolution else { return self.settle(rt, promise, Ok(resolution)) };
        // A program accessor `then` is read in a job of its own, one microtask after JS reads it (psychoscript), and
        // the thenable is then adopted in that job.
        if crate::object::lookup(thenable, &PropKey::str("then")).is_some_and(|slot| slot.is_program_accessor()) {
            let (promise, thenable) = (promise.clone(), thenable.clone());
            self.enqueue(move || {
                let rt = super::rt();
                match get(&thenable, &PropKey::str("then")) {
                    Err(e) => rt.runner.settle(&rt, &promise, Err(e)),
                    Ok(then) if then.js_typeof() != "function" => {
                        rt.runner.settle(&rt, &promise, Ok(Value::Object(thenable)))
                    }
                    Ok(then) => thenable_job(promise, thenable, then),
                }
            });
            return;
        }
        let then = match get(thenable, &PropKey::str("then")) {
            Ok(t) => t,
            Err(e) => return self.settle(rt, promise, Err(e)),
        };
        if then.js_typeof() != "function" {
            return self.settle(rt, promise, Ok(resolution));
        }
        let (promise, thenable) = (promise.clone(), thenable.clone());
        self.enqueue(move || thenable_job(promise, thenable, then));
    }

    /// Rejections no handler observed, in the order their promises were created. Host work that finished before the
    /// program did settles first, so its failures count even though no later job ran.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        loop {
            let settle = self.inbox.borrow_mut().pop_front();
            match settle {
                Some((_, settle, _, _)) => settle(),
                None => break,
            }
        }
        self.unhandled.borrow().values().map(|(_, d)| d.clone()).collect()
    }

    /// Stops host work still running: later completions settle nothing.
    pub fn interrupt(&self) {
        self.stopping.set(true);
        let hosts = std::mem::take(&mut *self.hosts.borrow_mut());
        self.host_live.set(0);
        drop(hosts);
        let cells = std::mem::take(&mut *self.host_cells.borrow_mut());
        drop(cells);
    }

    /// Drops every task and job so the run's objects can be released.
    pub fn teardown(&self) {
        self.interrupt();
        let tasks = std::mem::take(&mut *self.tasks.borrow_mut());
        drop(tasks);
        let queue = std::mem::take(&mut *self.queue.borrow_mut());
        drop(queue);
        let inbox = std::mem::take(&mut *self.inbox.borrow_mut());
        drop(inbox);
        self.parked.borrow_mut().clear();
        self.task_results.borrow_mut().clear();
        self.stacks.borrow_mut().clear();
        super::stack::clear();
        self.intrinsic_then.borrow_mut().take();
    }

    // --- Await ---

    fn park(&self, task: TaskId, promise: &Obj, node: Option<Loc>, argument: Option<Loc>) {
        let mut parked = self.parked.borrow_mut();
        parked.shift_remove(&task);
        parked.insert(task, Parked { tag: tag(), promise: promise.clone(), node, argument });
    }

    /// The task whose frames the current stack starts with (upstream's bottom frame).
    pub fn root_task(&self) -> Option<TaskId> {
        self.running.borrow().first().copied()
    }

    /// The task awaiting `promise` (the first to), with its `await` and the awaited expression.
    fn awaiter(&self, promise: &Obj) -> Option<(TaskId, Option<Loc>, Option<Loc>)> {
        self.parked
            .borrow()
            .iter()
            .find(|(_, p)| Obj::ptr_eq(&p.promise, promise))
            .map(|(task, p)| (*task, p.node, p.argument))
    }

    /// The name of a suspended task's frame (see `stack::task_frame_name`).
    fn task_frame_name(&self, task: TaskId) -> Option<Option<String>> {
        self.stacks.borrow().get(&task).and_then(|entries| super::stack::task_frame_name(entries))
    }

    /// The `at async` lines after a stack that started in `root`: for each async body awaiting the one before it
    /// (starting with `root`'s), its frame at its `await`, as V8's async stack traces (psychoscript 0.6.0).
    pub fn async_trace(&self, root: Option<TaskId>, out: &mut String, shown: &mut usize) {
        let mut root = root;
        let mut hops = 0;
        while *shown < 10 && hops < 100 {
            hops += 1;
            let Some(task) = root else { break };
            let Some(promise) = self.task_results.borrow().get(&task).cloned() else { break };
            let Some((awaiting, node, _)) = self.awaiter(&promise) else { break };
            if let (Some(node), Some(name)) = (node, self.task_frame_name(awaiting)) {
                out.push_str(&super::stack::async_frame_line(node, name.as_deref(), true));
                *shown += 1;
            }
            root = Some(awaiting);
        }
    }

    /// The stack of a failure at `top` that settles `promise` while the program is elsewhere (host work finishing):
    /// it starts at the frame awaiting the promise, when that frame awaits the call at `top` directly, and is
    /// otherwise only its own line.
    pub fn settled_trace(&self, top: Loc, promise: &Obj) -> String {
        let mut out = String::new();
        let mut shown = 0;
        if let Some((awaiting, _, argument)) = self.awaiter(promise)
            && argument == Some(top)
        {
            if let Some(name) = self.task_frame_name(awaiting) {
                out.push_str(&super::stack::frame_line(top, name.as_deref()));
                shown += 1;
            }
            self.async_trace(Some(awaiting), &mut out, &mut shown);
        }
        if shown == 0 { super::stack::frame_line(top, None) } else { out }
    }

    // The innermost stuck `await`: an outer one waits on the result of a parked async body, so prefer one that does
    // not. Bodies that wait on each other in a cycle leave no such await; any located one is then as good as another.
    fn stuck_await(&self, tag: Option<u32>) -> Option<Loc> {
        let parked = self.parked.borrow();
        let results = self.task_results.borrow();
        let waited: Vec<&Obj> = parked.keys().filter_map(|task| results.get(task)).collect();
        let located: Vec<&Parked> =
            parked.values().filter(|p| p.node.is_some() && tag.is_none_or(|t| t == p.tag)).collect();
        located
            .iter()
            .find(|p| !waited.iter().any(|r| Obj::ptr_eq(r, &p.promise)))
            .or(located.first())
            .and_then(|p| p.node)
    }

    // --- Driver ---

    /// Runs the program's body as the first job until it completes, then returns how it ended. Host work it started
    /// may still be running; `interrupt` stops it.
    pub fn run(&self, rt: &Rt, main: LocalBoxFuture<'static, Exit>) -> Outcome {
        let outcome: Rc<RefCell<Option<Exit>>> = Rc::new(RefCell::new(None));
        let slot = outcome.clone();
        self.spawn(Box::pin(async move {
            let exit = main.await;
            *slot.borrow_mut() = Some(exit);
        }));
        let mut steps: u32 = 0;
        loop {
            if let Some(exit) = outcome.borrow_mut().take() {
                return Outcome::Done(exit);
            }
            if rt.interrupt.fired.get() {
                return Outcome::Stopped;
            }
            steps = steps.wrapping_add(1);
            if steps.is_multiple_of(64) && stop_requested(rt) {
                return Outcome::Stopped;
            }
            let job = self.queue.borrow_mut().pop_front();
            if let Some((_, job)) = job {
                job();
                continue;
            }
            if let Some((_, settle)) = self.next_settlement(rt) {
                settle();
                continue;
            }
            if self.host_live.get() > 0 {
                if stop_requested(rt) {
                    return Outcome::Stopped;
                }
                self.wait_host(rt.interrupt.deadline.get());
                continue;
            }
            // A replay that can't take the settlement its recording names next, or that stalls before its recording
            // is used up, went another way than the run it replays.
            if let Some(recorder) = rt.recorders.borrow().get(&0).filter(|r| r.replaying_now()) {
                recorder.diverge("it stopped where the recorded run went on");
                return Outcome::Done(Err(super::errors::tool_runtime_error(
                    DiagnosticKind::ExecutionFailure,
                    crate::replay::diverged_message(&recorder.diverged().unwrap_or_default()),
                    Vec::new(),
                )));
            }
            return Outcome::Done(Err(self.stalled(None)));
        }
    }
}

impl Runner {
    /// The failure of a program (of cell `tag`'s awaits, in a session) waiting on what can never settle.
    pub fn stalled(&self, tag: Option<u32>) -> Thrown {
        let node = self.stuck_await(tag);
        Thrown::Pending(Rc::new(PendingThrow {
            error_type: ErrorType::Error,
            message: "The program is waiting on a promise that can never settle: nothing else is running, so nothing can resolve it. There are no timers or sleep, so don't wait or poll inside a program.".into(),
            node: RefCell::new(node),
            kind: DiagnosticKind::ExecutionFailure,
            suggestions: None,
            value: RefCell::new(None),
            unlocated: false,
            trace: RefCell::new(None),
        }))
    }
}

fn stop_requested(rt: &Rt) -> bool {
    rt.interrupt.cancelled.borrow().load(Ordering::Relaxed) || rt.interrupt.deadline.get().is_some_and(|d| Instant::now() >= d)
}

// NewPromiseResolveThenableJob. Adopting a native promise through the intrinsic `then` takes the same jobs as calling
// it, and keeps the rejection as thrown so its diagnostic survives.
fn thenable_job(promise: Obj, thenable: Obj, then: Value) {
    let rt = super::rt();
    let resolving = rt.runner.resolving(&promise, None);
    let intrinsic = matches!((&then, &*rt.runner.intrinsic_then.borrow()), (Value::Object(t), Some(i)) if Obj::ptr_eq(t, i));
    if intrinsic && thenable.is_promise() {
        let r = resolving.clone();
        rt.runner.then(
            &thenable,
            Reaction::new(move |settled| {
                let rt = super::rt();
                r.settle_with(&rt, settled);
            }),
        );
        return;
    }
    let function = &rt.builtins.function;
    let (r1, r2) = (resolving.clone(), resolving.clone());
    let resolve = super::function::fn_(function, "", 1, move |rt, _, _, args| {
        r1.resolve(rt, super::function::arg(&args, 0));
        super::function::NResult::ok(Value::Undefined)
    });
    let reject = super::function::fn_(function, "", 1, move |rt, _, _, args| {
        r2.reject(rt, Thrown::value(super::function::arg(&args, 0)));
        super::function::NResult::ok(Value::Undefined)
    });
    let rt2 = rt.clone();
    rt.runner.spawn(Box::pin(async move {
        let called = super::eval::call_value(
            &rt2,
            &then,
            Value::Object(thenable),
            vec![Value::Object(resolve), Value::Object(reject)],
            super::Site::default(),
        )
        .await;
        if let Err(error) = called {
            resolving.reject(&rt2, error);
        }
    }));
}

/// Await: suspends the innermost async body until `value` settles; a stall while it waits is reported at `node`.
pub async fn await_value(rt: &Rt, value: Value, node: Option<Loc>) -> JsResult<Value> {
    await_expression(rt, value, node, None).await
}

/// `await_value` for an `await` expression whose operand is at `argument`.
pub async fn await_expression(rt: &Rt, value: Value, node: Option<Loc>, argument: Option<Loc>) -> JsResult<Value> {
    let runner = &rt.runner;
    let promise = runner.promise_resolve(rt, value)?;
    let Some(task) = runner.current() else {
        return Err(type_error("await is only valid in async functions."));
    };
    let slot: Rc<RefCell<Option<Exit>>> = Rc::new(RefCell::new(None));
    runner.park(task, &promise, node, argument);
    let filled = slot.clone();
    runner.then(
        &promise,
        Reaction::new(move |settled| {
            let rt = super::rt();
            rt.runner.parked.borrow_mut().shift_remove(&task);
            *filled.borrow_mut() = Some(settled);
            rt.runner.poll_task(task);
        }),
    );
    suspend(slot).await
}
