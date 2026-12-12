"""opencode 2.4.6 `full_codemode` resume after a restart (opt-in; on here through `experimental.full_codemode`, and
`experimental.codemode_repl` for the REPL cell). A planned handoff (`POST /api/experimental/persistent-pty/handoff`)
saves each running full script, and the next server (the managed service started with the handoff's ticket) resumes
it: 2.4.6 from an interpreter snapshot, the port by replaying the script from the start with its journaled calls
answered from the journal. Either way the side effects it already had are not repeated, an idempotent call that was
in flight (a GET) runs again, the call is settled as still running, and the result arrives as a
`<background-result kind="codemode">` notice that wakes the session. A script holding a live fetch body can't be
saved: it is reported interrupted. The requests the mock saw show which calls ran twice."""
import json
import time

from parity.codemode230 import _chunked, _wait_closed, execute
from parity.fullcodemode246 import _jobs, _replace
from parity.registry import scenario

FLAG = {"experimental": {"full_codemode": True}}
REPL = {"experimental": {"full_codemode": True, "codemode_repl": True}}


def _routes(ctx):
    """`POST /effect` counts its calls (a side effect a resumed script must not repeat); `GET /slow` keeps its first
    caller waiting with no answer until it goes away (in flight at the handoff), then answers `ok` after 4 s."""
    seen = {"effect": 0, "slow": 0}

    def effect(body):
        seen["effect"] += 1
        return 200, {"n": seen["effect"], "got": body}

    def slow(handler):
        seen["slow"] += 1
        if seen["slow"] == 1:
            _wait_closed(handler, [], "slow")
            return
        # Sent again by the resumed script: answered once the restart's own turn is done, so the result's notice
        # wakes the session for a turn of its own in either binary.
        time.sleep(4)
        handler.send_response(200)
        handler.send_header("content-type", "text/plain")
        handler.send_header("content-length", "2")
        handler.end_headers()
        handler.wfile.write(b"ok")

    ctx.mock.post_routes["/effect"] = effect
    ctx.mock.routes["/slow"] = slow
    base = f"http://127.0.0.1:{ctx.mock.port}"
    return json.dumps(base + "/effect"), json.dumps(base + "/slow")


def _script(ctx):
    effect, slow = _routes(ctx)
    return "\n".join([
        f"const a = await (await fetch({effect}, {{ method: \"POST\", body: JSON.stringify({{ step: 1 }}) }})).json()",
        f"const b = await (await fetch({slow})).text()",
        "return JSON.stringify({ a, b })",
    ])


def _waiting(ctx, path, count=1, timeout=30):
    """Waits until the mock has seen `count` requests to `path`."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        if sum(1 for r in ctx.mock.requests if r["kind"] in ("GET", "POST") and r["path"] == path) >= count:
            return
        time.sleep(0.1)


def _requests(ctx, label):
    """The script's own requests the mock saw, in order."""
    ctx.rec(label, [f"{r['kind']} {r['path']}" for r in ctx.mock.requests if r["kind"] in ("GET", "POST")])


def _calls(ctx, sid, label):
    """The session's execute calls (status and text) and its synthetic messages, in order."""
    messages = ctx.data(label, "GET", f"/api/session/{sid}/message?order=asc", record=False) or []
    if not isinstance(messages, list):
        ctx.rec(label, messages)
        return
    tools = []
    for m in messages:
        for part in m.get("content", []) if m.get("type") == "assistant" else []:
            if part.get("type") == "tool":
                state = part.get("state", {})
                tools.append({"id": part.get("id"), "status": state.get("status"), "content": state.get("content"),
                              "error": state.get("error"), "metadata": state.get("metadata")})
    ctx.rec(label + ".tools", tools)
    ctx.rec(label + ".synthetic", [{k: m.get(k) for k in ("text", "description", "metadata")}
                                   for m in messages if m.get("type") == "synthetic"])


def _after(ctx):
    ctx.record_events("after", filt=lambda e: e.get("type", "").startswith(("session.tool.success", "session.tool.failed",
                                                                          "session.synthetic", "session.inbox")))


@scenario("resume246", hold_for_title=0, timeout=300)
def resume246_foreground_script(ctx):
    """A foreground script that made its side effect and is waiting on a GET when the service is replaced: the next
    service resumes it, settles the call as still running, runs the GET again (not the POST), and the result arrives
    as a notice after the turn went on."""
    code = _script(ctx)
    ctx.set_script([
        {"tools": [execute(code, "call_fg")]},
        {"text": "Waiting for the script."},
        {"text": "Got the result."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Resume")
    ctx.call("prompt", "POST", f"/api/session/{sid}/prompt", {"text": "run it"})
    _waiting(ctx, "/slow")
    time.sleep(1)
    _replace(ctx, 3)
    _calls(ctx, sid, "messages")
    _requests(ctx, "requests")
    ctx.rec("jobs.after", [j.get("status") for j in _jobs(ctx, "job.list.after")])
    _after(ctx)
    ctx.record_llm()


@scenario("resume246", hold_for_title=0, timeout=300)
def resume246_background_script(ctx):
    """A background script in the same place when the service is replaced: the next service resumes its job, and the
    result's notice wakes the idle session."""
    code = _script(ctx)
    ctx.set_script([
        {"tools": [{"name": "execute", "args": {"code": code, "background": True}, "id": "call_bg"}]},
        {"text": "Started."},
        {"text": "Got the result."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Resume")
    ctx.prompt(sid, "start it", timeout=60)
    _waiting(ctx, "/slow")
    time.sleep(1)
    ctx.rec("jobs.before", [j.get("status") for j in _jobs(ctx, "job.list")])
    _replace(ctx, 3)
    _calls(ctx, sid, "messages")
    _requests(ctx, "requests")
    ctx.rec("jobs.after", [j.get("status") for j in _jobs(ctx, "job.list.after")])
    _after(ctx)
    ctx.record_llm()


@scenario("resume246", hold_for_title=0, timeout=300)
def resume246_repl_cell(ctx):
    """A REPL cell waiting on a GET when the service is replaced, after an earlier cell declared a binding: the next
    service resumes the cell on the saved REPL state, and its result (which reads the binding) arrives as a notice."""
    _, slow = _routes(ctx)
    ctx.set_script([
        {"tools": [execute("let base = 40\nreturn base", "call_first")]},
        {"tools": [execute(f"const b = await (await fetch({slow})).text()\nreturn base + b.length", "call_cell")]},
        {"text": "Waiting for the cell."},
        {"text": "Got the result."},
    ])
    ctx.make_project(config_extra=REPL)
    ctx.start()
    sid = ctx.create_session(title="Resume")
    ctx.call("prompt", "POST", f"/api/session/{sid}/prompt", {"text": "run them"})
    _waiting(ctx, "/slow")
    time.sleep(1)
    _replace(ctx, 4)
    _calls(ctx, sid, "messages")
    _requests(ctx, "requests")
    _after(ctx)
    ctx.record_llm()


@scenario("resume246", hold_for_title=0, timeout=300)
def resume246_refused_live_body(ctx):
    """A script that made its side effect and holds a live fetch body when the service is replaced: the handoff can't
    save it (#68386, #68959), so it is not resumed; the next service reports it interrupted, fails its call and goes
    on with the turn. Its side effect ran once."""
    effect, _ = _routes(ctx)
    ctx.mock.routes["/open"] = _chunked([b"*"], [], "open")
    url = json.dumps(f"http://127.0.0.1:{ctx.mock.port}/open")
    code = "\n".join([
        f"await (await fetch({effect}, {{ method: \"POST\", body: \"{{}}\" }})).json()",
        f"const r = await fetch({url})",
        "const reader = r.body.getReader()",
        "await reader.read()",
        "const next = await reader.read()",
        "return next.done ? \"closed\" : \"more\"",
    ])
    ctx.set_script([
        {"tools": [execute(code, "call_fg")]},
        {"text": "Resumed after the restart."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Resume")
    ctx.call("prompt", "POST", f"/api/session/{sid}/prompt", {"text": "run it"})
    _waiting(ctx, "/open")
    time.sleep(1)
    _replace(ctx, 2)
    _calls(ctx, sid, "messages")
    _requests(ctx, "requests")
    _after(ctx)
    ctx.record_llm()
