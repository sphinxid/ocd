"""opencode 2.6.4's `subagent_join` in Code Mode (batch S19 of the 2.6.4 catch-up; opt-in in a release, so every
scenario names it, with `codemode_agents`, in the project's config): an `agent()` wait and a worker's `ask()` join
the work their child owns before reading anything and answer with the final text of every turn since the task or the
ask; the task no longer tells the child to wait for its background work; a persistent shell is not waited for and is
stopped when the child closes (#71470).

Each session's requests are recorded on their own, in order, since the parent's and the child's race each other."""
from parity.codemodeagents245 import children, record_child
from parity.codemodeagents246 import _run
from parity.registry import scenario
from parity.subagent230 import quiet

JOIN = {"experimental": {"codemode_agents": True, "subagent_join": True}, "permission": {"subagent": "allow"}}

AGENT = "\n".join([
    "const r = await agent(\"CHILD-TASK: run the tests\", { label: \"Tester\" })",
    "return JSON.stringify([\"SCRIPT-DONE\", r])",
])

WORKER = "\n".join([
    "const w = await agent.start({ label: \"Worker\" })",
    "const first = await w.ask(\"ASK-1: run the tests\")",
    "const second = await w.ask(\"ASK-2: summarize\")",
    "await w.close()",
    "return JSON.stringify([\"SCRIPT-DONE\", first, second])",
])

PERSISTENT = "\n".join([
    "const r = await agent(\"CHILD-SERVE: start the server\", { label: \"Server\" })",
    "return JSON.stringify([\"SCRIPT-DONE\", r])",
])

# A background command whose output only its notice carries (the command itself says `$((1+1))`).
SHELL = {"name": "shell", "id": "call_shell", "args": {
    "command": "sleep 3; echo SHELL-DONE-$((1+1))", "background": True, "description": "Run tests"}}


def _jobs(ctx, label):
    jobs = ctx.data(label, "GET", "/api/experimental/job", record=False)
    items = jobs if isinstance(jobs, list) else (jobs or {}).get("data", (jobs or {}).get("items", []))
    ctx.rec(label, sorted((j.get("kind"), j.get("status"), j.get("persistent")) for j in items or [] if isinstance(j, dict)))


def _children(ctx, sid):
    kids = children(ctx, sid)
    ctx.rec("children", len(kids))
    if kids:
        record_child(ctx, "child", kids[0])


@scenario("cmjoin264", timeout=240)
def cmjoin264_agent_joins_shell(ctx):
    """An `agent()` child starts a background shell and ends its turn: the wait takes the shell's notice as the
    child's next turn and returns both turns' final texts; the child's task has no "wait for it" line."""
    sid = _run(ctx, JOIN, AGENT, [
        {"match": "SHELL-DONE-2", "text": "Tests passed."},
        {"match": "call_shell", "text": "Tests started."},
        {"match": "CHILD-TASK: run the tests", "tools": [SHELL]},
    ])
    _children(ctx, sid)
    _jobs(ctx, "jobs")


@scenario("cmjoin264", timeout=240)
def cmjoin264_worker_joins_shell(ctx):
    """A worker's first ask starts a background shell: its notice doesn't wake the worker, the ask takes it as the
    worker's next turn and answers with both turns' texts; the second ask answers with its own turn only."""
    sid = _run(ctx, JOIN, WORKER, [
        {"match": "ASK-2: summarize", "text": "Summary."},
        {"match": "SHELL-DONE-2", "text": "Tests passed."},
        {"match": "call_shell", "text": "Tests started."},
        {"match": "ASK-1: run the tests", "tools": [SHELL]},
    ])
    _children(ctx, sid)
    _jobs(ctx, "jobs")


@scenario("cmjoin264", timeout=240)
def cmjoin264_agent_persistent_shell(ctx):
    """An `agent()` child starts a persistent shell: the wait doesn't hold for it, the child's answer comes back at
    once, and closing the child stops the shell."""
    sid = _run(ctx, JOIN, PERSISTENT, [
        {"match": "call_serve", "text": "Server started."},
        {"match": "CHILD-SERVE: start the server", "tools": [{"name": "shell", "id": "call_serve", "args": {
            "command": "sleep 600", "persistent": True, "description": "Serve"}}]},
    ])
    quiet(ctx, gap=1.0, timeout=10)
    _children(ctx, sid)
    _jobs(ctx, "jobs")

