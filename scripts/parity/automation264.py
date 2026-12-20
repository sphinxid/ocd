"""2.6.4 automations: `PATCH /api/experimental/automation/{id}` (#69833: in place, keeping the id, run count and the
fields left out; `false` removes an expiry or timeout; `state` replaces the saved state; the errors), `timeout` on
code and shell actions (#69595: validated at creation, a shell command stopped at its limit), the synthetic notice a
run admits (#71388: `description`, `metadata.source`, the trigger kind) and the notice an automatic pause sends the
owning session (#70144)."""
import time

from parity.automation import MISSING_AUTOMATION, boot, create, created_id, wait_fired, wait_status
from parity.registry import scenario

HOURLY = {"type": "every", "every": "1 hour"}


def wait_llm(ctx, count, timeout=60):
    deadline = time.time() + timeout
    while time.time() < deadline and len(ctx.mock.main_requests()) < count:
        time.sleep(0.2)


def patch(ctx, label, aid, body):
    return ctx.call(f"update.{label}", "PATCH", f"/api/experimental/automation/{aid}", body)


@scenario("automation264", hold_for_title=0)
def automation264_update(ctx):
    """create with `timeout` and `state`, the timeout errors, then PATCH: a new trigger and state, `expires: false`, a
    rename, `state: null`, a code action's timeout and its removal when switching to a prompt, and the errors (bad
    trigger, a prompt timeout, an unknown id, a malformed body)."""
    boot(ctx)
    sid = ctx.create_session(title="Automations")
    _, created = create(ctx, "prompt", {"sessionID": sid, "name": "build", "trigger": HOURLY, "expires": "in 8 hours",
                                        "action": {"type": "prompt", "prompt": "check the build"}})
    _, coded = create(ctx, "code", {"sessionID": sid, "name": "count", "trigger": HOURLY, "timeout": "10 minutes",
                                    "state": {"seen": 0}, "action": {"type": "code", "code": "return { state: input.state }"}})
    for label, extra in [
        ("timeout.prompt", {"action": {"type": "prompt", "prompt": "x"}, "timeout": "5 minutes"}),
        ("timeout.bad", {"action": {"type": "code", "code": "return"}, "timeout": "soon"}),
        ("timeout.false", {"action": {"type": "code", "code": "return"}, "timeout": False}),
    ]:
        create(ctx, label, {"sessionID": sid, "name": label, "trigger": HOURLY, **extra})
    aid = created_id(created)
    if aid:
        patch(ctx, "trigger", aid, {"trigger": {"type": "every", "every": "2 hours"}, "state": {"seen": 1}})
        patch(ctx, "expires.false", aid, {"expires": False})
        patch(ctx, "name", aid, {"name": "build again"})
        patch(ctx, "state.null", aid, {"state": None})
        patch(ctx, "bad.trigger", aid, {"trigger": {"type": "every", "every": "soon"}})
        patch(ctx, "prompt.timeout", aid, {"timeout": "5 minutes"})
        patch(ctx, "malformed", aid, {"trigger": {"every": "1 hour"}})
        ctx.call("get", "GET", f"/api/experimental/automation/{aid}")
    cid = created_id(coded)
    if cid:
        patch(ctx, "code.timeout", cid, {"timeout": "1 minute"})
        patch(ctx, "code.to.prompt", cid, {"action": {"type": "prompt", "prompt": "check"}})
        patch(ctx, "code.to.prompt.false", cid, {"action": {"type": "prompt", "prompt": "check"}, "timeout": False})
    patch(ctx, "missing", MISSING_AUTOMATION, {"name": "x"})
    ctx.call("list", "GET", "/api/experimental/automation")


@scenario("automation264", hold_for_title=0, timeout=240)
def automation264_shell_timeout(ctx):
    """a shell action with `timeout: "1 second"` run now: running until the command is stopped, then failed with
    "Timed out after 1 second"."""
    boot(ctx)
    sid = ctx.create_session(title="Automations")
    _, created = create(ctx, "limited", {"sessionID": sid, "name": "limited", "trigger": HOURLY, "timeout": "1 second",
                                         "action": {"type": "shell", "command": "sleep 30; echo late"}})
    aid = created_id(created)
    if aid:
        ctx.call("run", "POST", f"/api/experimental/automation/{aid}/run")
        info = wait_status(ctx, aid, lambda i: "running" not in i and i.get("lastOutcome") is not None, timeout=60)
        ctx.rec("stopped", info)


@scenario("automation264", hold_for_title=0, timeout=240)
def automation264_notices(ctx):
    """Run now admits the prompt as a synthetic steer (description, `source: "automation"`, `trigger: "manual"`) that
    the model answers; a target session that is gone pauses another automation, which tells its owning session."""
    boot(ctx, script=[{"text": "Build checked."}, {"text": "Noted."}])
    sid = ctx.create_session(title="Automations")
    other = ctx.create_session(title="Target")
    _, created = create(ctx, "prompt", {"sessionID": sid, "name": "build", "trigger": HOURLY,
                                        "action": {"type": "prompt", "prompt": "check the build"}})
    aid = created_id(created)
    if aid:
        ctx.call("run", "POST", f"/api/experimental/automation/{aid}/run")
        wait_fired(ctx, sids=[sid])
        ctx.call("messages", "GET", f"/api/session/{sid}/message")
        ctx.call("delete.build", "DELETE", f"/api/experimental/automation/{aid}")
    _, targeted = create(ctx, "targeted", {"sessionID": sid, "name": "nudge", "trigger": HOURLY,
                                           "action": {"type": "prompt", "prompt": "nudge", "to": {"session": other}}})
    ctx.call("delete.target", "DELETE", f"/api/session/{other}")
    tid = created_id(targeted)
    if tid:
        ctx.call("run.targeted", "POST", f"/api/experimental/automation/{tid}/run")
        # The notice wakes the session, which answers it.
        wait_llm(ctx, 2)
        ctx.wait_idle(sid, timeout=60)
        ctx.call("get.targeted", "GET", f"/api/experimental/automation/{tid}")
        ctx.call("messages.after", "GET", f"/api/session/{sid}/message")
        ctx.call("inbox.after", "GET", f"/api/session/{sid}/inbox")
    # The admissions themselves (a run's in the target's location, the pause notice outside any); session.created's
    # version and the instructions' hashes are other batches'.
    ctx.record_events(filt=lambda e: e.get("type") == "session.inbox.enqueued")
    ctx.record_llm()
