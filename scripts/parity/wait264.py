"""opencode 2.6.4's `wait` tool (batch S24 of the 2.6.4 catch-up; `codemode_wait` is opt-in only, even `all` leaves it
off, and it is offered only with `full_codemode` and without `subagent_join`, so every scenario names both flags in
the project's config): the top-level `wait` tool and the texts that point at it; a wait that
holds a background script returns its result inline, and the script then sends no `<background-result>` of its own
(`Job.collect`, `Job.deliver`); a wait with nothing running returns at once; a subagent's launch text points at `wait`,
and its result still arrives as its own report.

Compared against the official 2.6.4 binary."""
import re
import time

from parity.codemode264 import _surface
from parity.registry import scenario
from parity.loop import run_prompt
from parity.subagent230 import child_of, launch, no_deltas, quiet, record_llm, wait_reports

WAIT = {"experimental": {"full_codemode": True, "codemode_wait": True}}


def _events(event):
    """`_surface`, without `session.usage.updated`, which races a script's `experimental.job.updated` in both
    binaries."""
    return _surface(event) and event.get("type") != "session.usage.updated"


def _tools(ctx, names):
    """The named tools as the model saw them in the first request, and every tool offered."""
    body = next(r["body"] for r in ctx.mock.main_requests() if isinstance(r["body"], dict))
    tools = body.get("tools", []) or []
    ctx.rec("first-request.tools", sorted(t.get("function", {}).get("name", "?") for t in tools))
    ctx.rec("first-request.definitions", [t for t in tools if t.get("function", {}).get("name") in names])


def _elapsed(ctx):
    """Mask the seconds in `took Ns` and `running for Ns`: how long a script ran depends on the binary and the
    machine's load (ocd's debug build on a loaded machine takes a second longer); the rest of the text is compared."""
    pattern = re.compile(r"(took|running for) \d+(m \d+)?[ms]")

    def walk(v):
        if isinstance(v, str):
            return pattern.sub(lambda m: m.group(1) + " <elapsed>", v)
        if isinstance(v, list):
            return [walk(x) for x in v]
        if isinstance(v, dict):
            return {k: walk(x) for k, x in v.items()}
        return v

    ctx.log = [(label, walk(value)) for label, value in ctx.log]


def _no_notice(ctx, sid, gap=3.0):
    """Gives a skipped notice time to show up, then records the session's inbox and the jobs left."""
    time.sleep(gap)
    ctx.call("inbox", "GET", f"/api/session/{sid}/inbox")
    ctx.call("jobs", "GET", "/api/experimental/job")


@scenario("wait264")
def wait264_catalog(ctx):
    """A session's first request with `wait` offered: the `wait` tool (no input, its description), the execute
    description's background line pointing at it, and the subagent tool's line about what to do meanwhile."""
    run_prompt(ctx, [{"text": "Hi."}], config_extra=WAIT, events=_surface,
               after=lambda ctx, sid: _tools(ctx, ["wait", "execute", "subagent"]))


@scenario("wait264")
def wait264_nothing_running(ctx):
    """`wait` with no background work returns at once."""
    run_prompt(ctx, [
        {"tools": [{"name": "wait", "id": "call_wait", "args": {}}]},
        {"text": "Nothing to wait for."},
    ], text="wait for it", config_extra=WAIT, events=_events)


@scenario("wait264", timeout=180)
def wait264_script(ctx):
    """A `background: true` script's receipt says to call `wait` when there is nothing else to do; `wait` holds the
    script until it ends and returns its result inline, and the script sends no `<background-result>` after it."""
    code = "const r = await tools.shell({ command: \"sleep 2; echo late\" })\nreturn \"result: \" + r.output.trim()"
    ctx.set_script([
        {"tools": [{"name": "execute", "id": "call_bg", "args": {"code": code, "background": True}}]},
        {"tools": [{"name": "wait", "id": "call_wait", "args": {}}]},
        {"text": "Got the result."},
    ])
    ctx.make_project(config_extra=WAIT)
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "run it in the background and wait", timeout=60)
    _no_notice(ctx, sid)
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.record_events(filt=_events)
    ctx.record_llm()
    _elapsed(ctx)


@scenario("wait264", timeout=180)
def wait264_subagent(ctx):
    """A subagent's launch text says to keep working or call `wait` when there is nothing else to do; its result
    still arrives as its report. (A `wait` on the child and the report race each other, so it is left out.)"""
    ctx.set_script([
        launch("delegate it", "CHILD-W: look around", description="Look around"),
        {"match": "working in the background", "text": "Launched."},
        {"match": "CHILD-W: look around", "text": "Looked around."},
        {"match": "Looked around.", "text": "Noted the report."},
    ])
    ctx.make_project(config_extra=WAIT)
    ctx.start()
    sid = ctx.create_session(title="Wait for a subagent")
    ctx.prompt(sid, "delegate it", timeout=60)
    wait_reports(ctx, sid, 1, timeout=60)
    child = child_of(ctx, sid)
    quiet(ctx)
    ctx.call("parent.messages", "GET", f"/api/session/{sid}/message")
    ctx.call("child.messages", "GET", f"/api/session/{child}/message")
    ctx.record_events(filt=lambda e: no_deltas(e) and _events(e))
    record_llm(ctx)
