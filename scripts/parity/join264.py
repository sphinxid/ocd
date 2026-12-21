"""opencode 2.6.4's `subagent_join` core (batch S18 of the 2.6.4 catch-up; opt-in in a release, so every scenario
names it in the project's config): a succeeded subagent turn whose child still owns background work is held, and one
report carrying the final text of each of its turns goes out once that work is done, never tagged `state="running"`
or listing running work (#71464); a shell marked `persistent: true` runs in the background with no timeout, is listed
with `persistent`, never holds a report and can be cancelled quietly (#71445); and `run` neither waits on this
prompt's persistent shells nor leaves them running: it cancels them quietly as it exits (#71528).

Compared against the official 2.6.4 binary. The parent's and the child's requests race each other, so the requests
are recorded per session, as the `subagent` group does."""
import time

from parity.registry import scenario
from parity.subagent230 import child_of, launch, no_deltas, quiet, record_llm, reports, wait_reports

ON = {"experimental": {"subagent_join": True}}


def record(ctx, parent, child):
    """The `subagent` group's record, without `session.created` (it carries the binary's version)."""
    ctx.call("parent.messages", "GET", f"/api/session/{parent}/message")
    ctx.call("child.messages", "GET", f"/api/session/{child}/message")
    ctx.call("jobs", "GET", "/api/experimental/job")
    ctx.record_events(filt=lambda e: no_deltas(e) and e.get("type") != "session.created")
    record_llm(ctx)


def tools(ctx, label, names):
    """The named tools as the model saw them in the first request."""
    first = ctx.mock.main_requests()[0]["body"]
    ctx.rec(label, [t for t in first.get("tools", []) if t.get("function", {}).get("name") in names])


@scenario("join264")
def join264_held_report(ctx):
    """the child starts a background shell and ends its turn: nothing reaches the parent while the shell runs; its
    notice wakes the child, and the one report then holds both turns' final texts, tagged `completed`."""
    ctx.set_script([
        launch("start the tests", "CHILD-J: run the tests", description="Run tests"),
        {"match": "working in the background", "text": "Launched the tests."},
        {"match": "CHILD-J: run the tests", "tools": [{"name": "shell", "id": "call_shell", "args": {
            "command": "sleep 4; echo shell-done", "background": True, "description": "Run tests"}}]},
        {"match": "CHILD-J", "text": "Tests started."},
        {"match": "shell-done", "text": "Tests passed."},
        {"match": "Tests passed.", "text": "Noted the tests."},
    ])
    ctx.make_project(config_extra=ON)
    ctx.start()
    sid = ctx.create_session(title="Held report")
    ctx.prompt(sid, "start the tests")
    deadline = time.time() + 30
    while len(ctx.mock.main_requests()) < 4 and time.time() < deadline:
        time.sleep(0.05)
    quiet(ctx, gap=1.0, timeout=3)
    ctx.rec("reports.while_running", len(reports(ctx, sid)))
    child = child_of(ctx, sid)
    ctx.call("jobs.while_running", "GET", "/api/experimental/job")
    wait_reports(ctx, sid, 1, timeout=30)
    record(ctx, sid, child)
    tools(ctx, "llm.tools", ["subagent", "shell"])


@scenario("join264")
def join264_persistent_shell(ctx):
    """the child starts a persistent shell (no `background` given, an explicit timeout ignored): it is listed with
    `persistent: true`, the child's report goes out at once without it, and a quiet cancel stops it with no notice."""
    ctx.set_script([
        launch("start the server", "CHILD-P: start the server", description="Serve"),
        {"match": "working in the background", "text": "Launched the server."},
        {"match": "CHILD-P: start the server", "tools": [{"name": "shell", "id": "call_serve", "args": {
            "command": "sleep 600", "persistent": True, "timeout": 500, "description": "Serve"}}]},
        {"match": "CHILD-P", "text": "Server started."},
        {"match": "Server started.", "text": "Noted the server."},
    ])
    ctx.make_project(config_extra=ON)
    ctx.start()
    sid = ctx.create_session(title="Persistent shell")
    ctx.prompt(sid, "start the server")
    wait_reports(ctx, sid, 1, timeout=30)
    child = child_of(ctx, sid)
    _, listed = ctx.call("jobs.running", "GET", "/api/experimental/job")
    shells = [j["id"] for j in (listed or {}).get("data", []) if j.get("kind") == "shell"]
    for i in shells:
        ctx.call("cancel.quiet", "POST", f"/api/experimental/job/{i}/cancel?quiet=true")
    # The report wakes the parent; its answer can come after a quiet second, so wait for it.
    deadline = time.time() + 30
    while time.time() < deadline and not any(
            e.get("type") == "session.execution.succeeded" and (e.get("data") or {}).get("sessionID") == sid
            and (e.get("durable") or {}).get("seq", 0) > 20 for e in ctx.events()):
        time.sleep(0.1)
    quiet(ctx, gap=1.0, timeout=10)
    record(ctx, sid, child)


@scenario("join264", hold_for_title=0)
def join264_run_persistent(ctx):
    """`run` whose prompt starts a persistent shell exits once the turn settles, without waiting for it, and cancels
    it quietly: no notice starts another turn."""
    ctx.set_script([
        {"tools": [{"name": "shell", "id": "call_serve", "args": {
            "command": "sleep 600", "persistent": True, "description": "Serve"}}]},
        {"text": "The server is running."},
        {"text": "UNEXPECTED second turn."},
    ])
    ctx.make_project(files={"hello.txt": "hi\n"}, config_extra=ON)
    ctx.cli("run", ["run", "--standalone", "-m", "mock/m1", "start the server"], timeout=90)
    ctx.record_llm("run.llm")
