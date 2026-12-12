"""opencode 2.4.6 `full_codemode` handoff and restart (opt-in; on here through `experimental.full_codemode`), without
the interpreter snapshots: while a planned handoff (`POST /api/experimental/persistent-pty/handoff`) is in flight a new
full script is refused on its call, by `execute` or by a Code Mode tool called at the top level, until the handoff is
dropped (`POST /api/experimental/persistent-pty/shutdown`); a script a handoff can't save (it holds a live fetch body,
which 2.4.6 refuses to snapshot) is reported interrupted by the next server; a caller's cancel of a script job is
reported; and a direct durable shell call no longer saves its data on its running part."""
import base64
import json
import os
import threading
import time

from parity.codemode230 import _chunked, execute
from parity.registry import scenario

FLAG = {"experimental": {"full_codemode": True}}

# Progress rows (throttled) and parallel calls' events race the clock.
RACY = ("session.tool.progress", "shell.created", "shell.exited")

REFUSED = "The server is restarting, so this Code Mode script was not started. Run it again after the restart."


def QUIET(event):
    kind = event.get("type", "")
    return kind not in RACY and not kind.endswith(".delta")


def _parts(ctx, sid, label):
    """The session's tool parts and synthetic messages."""
    messages = ctx.data(label, "GET", f"/api/session/{sid}/message", record=False) or []
    if not isinstance(messages, list):
        ctx.rec(label, messages)
        return
    ctx.rec(label + ".tools", [part for m in messages if m.get("type") == "assistant"
                               for part in m.get("content", []) if part.get("type") == "tool"])
    ctx.rec(label + ".synthetic", [m for m in messages if m.get("type") == "synthetic"])


def _handoff(ctx, label="handoff"):
    """Prepares a handoff; records whether it answered with a daemon ticket."""
    status, prepared = ctx.call(label, "POST", "/api/experimental/persistent-pty/handoff", record=False)
    body = prepared.get("data", prepared) if isinstance(prepared, dict) else None
    handoff = body.get("handoff") if isinstance(body, dict) else None
    ctx.rec(label + ".status", status)
    return handoff


def _jobs(ctx, label):
    jobs = ctx.data(label, "GET", "/api/experimental/job", record=False)
    items = jobs if isinstance(jobs, list) else (jobs or {}).get("data", (jobs or {}).get("items", []))
    return [j for j in items or [] if isinstance(j, dict) and j.get("kind") == "codemode"]


def _hold(ctx):
    """A route that sends one byte and keeps the body open until the client goes away (at most 20 s), and a script
    that holds a reader on it: 2.4.6 refuses to snapshot a run holding a live body."""
    ctx.mock.routes["/open"] = _chunked([b"*"], [], "open")
    url = f"http://127.0.0.1:{ctx.mock.port}/open"
    return "\n".join([
        f"const r = await fetch({json.dumps(url)})",
        "const reader = r.body.getReader()",
        "await reader.read()",
        "const next = await reader.read()",
        "return next.done ? \"closed\" : \"more\"",
    ])


def _sign_in(ctx):
    """Signs in to the managed service with the password it generated (the harness's service files carry none), and
    follows its events from here."""
    with open(os.path.join(ctx.state, "config", "opencode", "service.json")) as f:
        password = json.load(f).get("password", "")
    ctx.server.auth = "Basic " + base64.b64encode(f"opencode:{password}".encode()).decode()
    ctx.server.sse_ready.clear()
    threading.Thread(target=ctx.server._sse, daemon=True).start()
    ctx.server.sse_ready.wait(10)


def _replace(ctx, turns, record=False):
    """Prepares a handoff on the running server, stops it and starts the managed service with the ticket, then waits
    until the mock has served `turns` main requests. With `record`, the durable events the old server published from
    the handoff on (its shutdown included) are recorded as `stopping`."""
    old, mark = ctx.server, len(ctx.server.events)
    handoff = _handoff(ctx)
    ctx.stop()
    if record:
        ctx.rec("stopping", [{"type": e.get("type"), "seq": e["durable"].get("seq"), "data": e.get("data")}
                             for e in old.events[mark:] if (e.get("durable") or {}).get("aggregateID")])
    ctx.env_extra = dict(ctx.env_extra or {}, OPENCODE_PTY_HANDOFF=json.dumps(handoff) if handoff else "")
    port = 47100 + (os.getpid() % 800)
    ctx.start(["--service", "--port", str(port), "--hostname", "127.0.0.1"])
    _sign_in(ctx)
    deadline = time.time() + 30
    while time.time() < deadline and len(ctx.mock.main_requests()) < turns:
        time.sleep(0.2)
    time.sleep(2)


@scenario("fcm246", timeout=240)
def fcm246_handoff_refuses_scripts(ctx):
    """During a handoff, `execute` (foreground and `background: true`) and a Code Mode tool the model called at the top
    level fail on their calls with the restart message and start no job; once the client falls back
    (`persistentPty.shutdown`), a script runs again."""
    ctx.set_script([
        {"tools": [
            execute("return 1", "call_foreground"),
            {"name": "execute", "args": {"code": "return 2", "background": True}, "id": "call_background"},
            {"name": "read", "args": {"path": "$PROJECT/hello.txt"}, "id": "call_read"},
        ]},
        {"text": "Refused."},
        {"tools": [execute("return 3", "call_after")]},
        {"text": "Ran."},
    ])
    ctx.make_project(files={"hello.txt": "hi there\n"}, config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session()
    _handoff(ctx)
    ctx.prompt(sid, "run them", timeout=60)
    ctx.rec("jobs.during", _jobs(ctx, "job.list"))
    ctx.call("shutdown", "POST", "/api/experimental/persistent-pty/shutdown")
    mark = len(ctx.server.events)
    ctx.prompt(sid, "run it again", timeout=60)
    ctx.wait_idle(sid, start=mark, timeout=30)
    _parts(ctx, sid, "messages")
    ctx.record_events(filt=QUIET, race_sort=("session.tool.success", "session.tool.failed"))
    ctx.record_llm()


@scenario("fcm246", hold_for_title=0, timeout=240)
def fcm246_restart_background_script(ctx):
    """A background script holding a live fetch body when the service is replaced through the handoff: the handoff
    can't save it, so the next service reports it interrupted and the notice wakes the idle session."""
    code = _hold(ctx)
    ctx.set_script([
        {"tools": [{"name": "execute", "args": {"code": code, "background": True}, "id": "call_bg"}]},
        {"text": "Started."},
        {"text": "Noted the restart."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Restart")
    ctx.prompt(sid, "start it", timeout=60)
    time.sleep(1)
    ctx.rec("jobs.before", [j.get("status") for j in _jobs(ctx, "job.list")])
    _replace(ctx, 3)
    _parts(ctx, sid, "messages")
    ctx.rec("jobs.after", [j.get("status") for j in _jobs(ctx, "job.list.after")])
    ctx.record_events("after", filt=lambda e: e.get("type", "").startswith(("session.tool.", "session.synthetic",
                                                                          "session.inbox", "session.execution")))
    ctx.record_llm()


@scenario("fcm246", hold_for_title=0, timeout=240)
def fcm246_restart_foreground_script(ctx):
    """A foreground script holding a live fetch body when the service is replaced: the next service fails the call,
    reports the script interrupted and resumes the turn."""
    code = _hold(ctx)
    ctx.set_script([
        {"tools": [execute(code, "call_fg")]},
        {"text": "Resumed after the restart."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Restart")
    ctx.call("prompt", "POST", f"/api/session/{sid}/prompt", {"text": "run it"})
    ctx.wait_for("session.tool.progress", timeout=30)
    time.sleep(1)
    ctx.record_events(label="before", filt=QUIET)
    _replace(ctx, 2, record=True)
    _parts(ctx, sid, "messages")
    ctx.record_events("after", filt=lambda e: e.get("type", "").startswith(("session.tool.", "session.synthetic",
                                                                          "session.inbox", "session.execution")))
    ctx.record_llm()


@scenario("fcm246", timeout=240)
def fcm246_cancel_background_script(ctx):
    """A caller's cancel of a background script (`POST /api/experimental/job/{id}/cancel`) is reported: its
    `<background-result state="cancelled">` notice wakes the session."""
    ctx.set_script([
        {"tools": [{"name": "execute", "args": {"code": "await tools.shell({ command: \"sleep 30\" })\nreturn 1",
                                                "background": True}, "id": "call_bg"}]},
        {"text": "Started."},
        {"text": "Noted the cancel."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "start it", timeout=60)
    jobs = _jobs(ctx, "job.list")
    job = jobs[0]["id"] if jobs else "cm_unknown"
    mark = len(ctx.server.events)
    ctx.call("job.cancel", "POST", f"/api/experimental/job/{job}/cancel")
    deadline = time.time() + 30
    while time.time() < deadline and len(ctx.mock.main_requests()) < 3:
        time.sleep(0.2)
    ctx.wait_idle(sid, start=mark, timeout=30, settle=2.0)
    _parts(ctx, sid, "messages")
    ctx.rec("jobs.after", [j.get("status") for j in _jobs(ctx, "job.list.after")])
    ctx.record_llm()


@scenario("fcm246", timeout=240)
def fcm246_cancel_foreground_script(ctx):
    """A caller's cancel of a foreground script's job while its call waits on it: the call ends interrupted, and a
    later service replacement finds nothing to resume."""
    ctx.set_script([
        {"tools": [execute("await tools.shell({ command: \"sleep 60\" })\nreturn 1", "call_fg")]},
        {"text": "After the cancel."},
        {"text": "Resumed."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.call("prompt", "POST", f"/api/session/{sid}/prompt", {"text": "run it"})
    # A foreground script's run is its job, named by the data its call saves.
    saved = ctx.wait_for("session.tool.durable", start=mark, timeout=30) or {}
    job = ((saved.get("data") or {}).get("data") or {}).get("runID", "cm_unknown")
    ctx.wait_for("session.tool.progress", start=mark, timeout=30)
    time.sleep(1)
    ctx.call("job.cancel", "POST", f"/api/experimental/job/{job}/cancel")
    ctx.wait_idle(sid, start=mark, timeout=20, settle=2.0)
    _parts(ctx, sid, "messages")
    ctx.rec("jobs.after", [j.get("status") for j in _jobs(ctx, "job.list.after")])
    ctx.record_events(filt=QUIET)
    ctx.record_llm()
    _replace(ctx, 3)
    ctx.rec("after.requests", len(ctx.mock.main_requests()))
    _parts(ctx, sid, "after.messages")


@scenario("fcm246")
def fcm246_direct_shell(ctx):
    """With `full_codemode` on and Code Mode off for the agent (`execute` denied), a direct shell call no longer saves
    its data on its running part (`session.tool.durable`, #68371)."""
    ctx.set_script([
        {"tools": [{"name": "shell", "args": {"command": "echo hi"}, "id": "call_shell"}]},
        {"text": "Done."},
    ])
    ctx.make_project(config_extra={**FLAG, "permission": {"execute": "deny", "shell": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "run it", timeout=60)
    ctx.rec("durable", [e for e in ctx.events() if e.get("type") == "session.tool.durable"])
    _parts(ctx, sid, "messages")
    ctx.record_events(filt=QUIET)
