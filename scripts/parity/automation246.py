"""2.4.6 automations: a subagent target's `model` (#68503: pattern-checked, resolved at creation and on each run, the
child starts on it), `Automation.Info.running` while a shell command runs (#68521), and a code action whose return
value exceeds Code Mode's output limit (#68973)."""
import time

from parity.automation import boot, create, created_id, wait_status
from parity.registry import scenario

HOURLY = {"type": "every", "every": "1 hour"}


def providers(ctx):
    """The default mock provider plus a model with variants and an image model."""
    return {"mock": {
        "name": "Mock", "package": "@opencode/ai/providers/openai-compatible",
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test"},
        "models": {
            "m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}},
            "sub": {"name": "Mock Sub", "limit": {"context": 100000, "output": 4096}, "variants": [{"id": "low"}, {"id": "high"}]},
            "painter": {"name": "Mock Painter", "type": "image"},
        }}}


@scenario("automation246", hold_for_title=0, timeout=240)
def automation246_target_model(ctx):
    """create/list/get automations whose subagent target names a model: valid, a bad pattern, a session target with a
    model, models that don't resolve (missing, unknown variant, variant on a model without, an image model), a code
    action; then running one starts its child on the model."""
    boot(ctx, script=[{"text": "Triaged."}], extra={"providers": providers(ctx), "model": "mock/m1"})
    sid = ctx.create_session(title="Automations")

    def body(to, name="triage"):
        return {"sessionID": sid, "name": name, "trigger": HOURLY, "action": {"type": "prompt", "prompt": "triage the inbox", "to": to}}

    _, created = create(ctx, "variant", body({"subagent": "general", "model": "mock/sub#low"}))
    aid = created_id(created)
    create(ctx, "plain", body({"subagent": "general", "model": "mock/m1"}, name="plain"))
    create(ctx, "none", body({"subagent": "general"}, name="none"))
    for label, to in [
        ("pattern.bare", {"subagent": "general", "model": "not-a-ref"}),
        ("pattern.empty", {"subagent": "general", "model": ""}),
        ("pattern.two-variants", {"subagent": "general", "model": "mock/sub#x#y"}),
        ("pattern.number", {"subagent": "general", "model": 5}),
        ("session.model", {"session": sid, "model": "mock/m1"}),
        ("missing", {"subagent": "general", "model": "missing/model"}),
        ("variant.unknown", {"subagent": "general", "model": "mock/sub#max"}),
        ("variant.none", {"subagent": "general", "model": "mock/m1#high"}),
        ("image", {"subagent": "general", "model": "mock/painter"}),
    ]:
        create(ctx, label, body(to, name=label))
    create(ctx, "code", {"sessionID": sid, "name": "code", "trigger": {"type": "every", "every": "1 hour"},
                         "action": {"type": "code", "code": 'return { send: { prompt: "x", to: { subagent: "general", model: "mock/sub" } } }'}})
    ctx.call("list", "GET", "/api/experimental/automation")
    if aid:
        ctx.call("get", "GET", f"/api/experimental/automation/{aid}")
        ctx.call("run", "POST", f"/api/experimental/automation/{aid}/run")
        child = f"ses_{aid}_1"
        ctx.wait_idle(child, timeout=60)
        ctx.call("child", "GET", f"/api/session/{child}")
        ctx.call("get.after", "GET", f"/api/experimental/automation/{aid}")
    ctx.record_llm()


@scenario("automation246", hold_for_title=0, timeout=240)
def automation246_running(ctx):
    """`running: true` from Run now until a slow shell command exits, in run, get and list; absent afterwards and for
    a prompt run."""
    boot(ctx, script=[{"text": "ok"}])
    sid = ctx.create_session(title="Automations")
    _, created = create(ctx, "slow", {"sessionID": sid, "name": "slow", "trigger": HOURLY,
                                      "action": {"type": "shell", "command": "sleep 3; echo slow-done"}})
    _, prompt = create(ctx, "prompt", {"sessionID": sid, "name": "ping", "trigger": HOURLY, "action": {"type": "prompt", "prompt": "ping"}})
    aid = created_id(created)
    if aid:
        ctx.call("run", "POST", f"/api/experimental/automation/{aid}/run")
        ctx.call("get.running", "GET", f"/api/experimental/automation/{aid}")
        ctx.call("list.running", "GET", "/api/experimental/automation")
        info = wait_status(ctx, aid, lambda i: "running" not in i and i.get("lastOutcome") is not None)
        ctx.rec("finished", info)
    pid = created_id(prompt)
    if pid:
        ctx.call("run.prompt", "POST", f"/api/experimental/automation/{pid}/run")
        ctx.wait_idle(sid, timeout=60)


@scenario("automation246", hold_for_title=0, timeout=240)
def automation246_oversized(ctx):
    """A code action returning more than the 32768-byte output limit fails with a reason and keeps its logs; one just
    under it runs."""
    boot(ctx)
    sid = ctx.create_session(title="Automations")
    every = {"type": "every", "every": "1 hour"}
    _, big = create(ctx, "big", {"sessionID": sid, "name": "big", "trigger": every,
                                 "action": {"type": "code", "code": 'console.log("kept"); return { state: "x".repeat(40000) }'}})
    _, small = create(ctx, "small", {"sessionID": sid, "name": "small", "trigger": every,
                                     "action": {"type": "code", "code": 'return { state: "x".repeat(100) }'}})
    for label, created in [("big", big), ("small", small)]:
        aid = created_id(created)
        if aid:
            ctx.call(f"run.{label}", "POST", f"/api/experimental/automation/{aid}/run")
            time.sleep(0.5)
            ctx.call(f"get.{label}", "GET", f"/api/experimental/automation/{aid}")
