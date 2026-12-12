"""opencode 2.4.6 `codemode_agents` (opt-in only, by `experimental.codemode_agents` or `OPENCODE_FLAGS`): the guide
says what went when it drops from the full text to the `llm()`-only one (#68998), and with `full_codemode` too an
`agent()` wait lets its child take its own background scripts' notices before reading the reply (#68385, #68401).

Each session's requests are recorded on their own, in order, since the parent's and the child's race each other."""
import json

from parity.codemode230 import execute
from parity.codemodeagents245 import children, record_child, requests_of
from parity.registry import scenario

AGENTS = {"experimental": {"codemode_agents": True}, "permission": {"subagent": "allow"}}
FULL = {"experimental": {"codemode_agents": True, "full_codemode": True}, "permission": {"subagent": "allow"}}

# The main session's last turn, answered once the script returned (its output carries the marker).
DONE = {"match": "SCRIPT-DONE", "text": "Done."}

WAIT = "\n".join([
    "const r = await agent(\"CHILD-TASK: check the draft\", { label: \"Checker\" })",
    "return JSON.stringify([\"SCRIPT-DONE\", r])",
])

# The child's script outlives its turn: it runs in the background for 3 seconds and prints SLEPT-2 (the command
# itself only says `$((1+1))`, so the notice is the only request that holds the output).
CHILD_SCRIPT = "\n".join([
    "const r = await tools.shell({ command: \"sleep 3; echo SLEPT-$((1+1))\" })",
    "return r.output",
])


def _run(ctx, config, code, turns, call="call_script"):
    ctx.set_script([DONE, *turns, {"match": "run the script", "tools": [execute(code, call)]}])
    ctx.make_project(config_extra=config)
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "run the script", timeout=120)
    messages = ctx.data("messages", "GET", f"/api/session/{sid}/message", record=False)
    ctx.rec("execute", [part.get("state", {}).get("content") for m in messages or [] if m.get("type") == "assistant"
                        for part in m.get("content", []) if part.get("type") == "tool" and part.get("id") == call])
    return sid


@scenario("cma246", timeout=240)
def cma246_agent_waits_for_child_script(ctx):
    """With `full_codemode` on, an `agent()` child starts a background script and ends its turn while the script still
    runs; the wait takes the script's notice as the child's next turn and returns that turn's text, not the interim
    one, and the script is not cancelled."""
    sid = _run(ctx, FULL, WAIT, [
        {"match": "SLEPT-2", "text": "child-final"},
        {"match": "call_child_bg", "text": "Still running"},
        {"match": "CHILD-TASK: check the draft",
         "tools": [{"name": "execute", "args": {"code": CHILD_SCRIPT, "background": True}, "id": "call_child_bg"}]},
    ])
    kids = children(ctx, sid)
    ctx.rec("children", len(kids))
    if kids:
        record_child(ctx, "child", kids[0])
        messages = ctx.data("child.synthetic", "GET", f"/api/session/{kids[0]}/message", record=False) or []
        ctx.rec("child.synthetic", [{"text": m.get("text"), "metadata": m.get("metadata")}
                                    for m in messages if m.get("type") == "synthetic"])
    jobs = ctx.data("job.list", "GET", "/api/experimental/job", record=False)
    items = jobs if isinstance(jobs, list) else (jobs or {}).get("data", (jobs or {}).get("items", []))
    ctx.rec("jobs", sorted(j.get("status") for j in items or [] if isinstance(j, dict) and j.get("kind") == "codemode"))


@scenario("cma246", timeout=240)
def cma246_agent_without_full_codemode(ctx):
    """Without `full_codemode` there is no background script to wait for: an `agent()` child that runs a script and
    answers returns its answer as before."""
    sid = _run(ctx, AGENTS, WAIT, [
        {"match": "call_child_fg", "text": "child-answer"},
        {"match": "CHILD-TASK: check the draft",
         "tools": [execute("return 40 + 2", "call_child_fg")]},
    ])
    kids = children(ctx, sid)
    ctx.rec("children", len(kids))
    if kids:
        record_child(ctx, "child", kids[0])


def _guides(ctx, sid):
    """The Code Mode agents guide texts each of the session's requests carries, wherever they sit."""
    out = []
    for request in requests_of(ctx, sid):
        texts = []
        for m in request["messages"]:
            content = m.get("content")
            parts = [content] if isinstance(content, str) else [p.get("text", "") for p in content or [] if isinstance(p, dict)]
            for text in parts:
                for marker in ("agent() and agent.start() are no longer available", "## agent(), agent.start() and llm()",
                               "## llm() in Code Mode", "agent(), agent.start() and llm() are no longer available"):
                    at = text.find(marker)
                    while at >= 0:
                        texts.append(text[at:at + len(marker)])
                        at = text.find(marker, at + 1)
        out.append(texts)
    return out


@scenario("cma246", timeout=180)
def cma246_guide_drops_to_llm(ctx):
    """The guide follows the session's agent: the full guide first; switched to a primary agent that denies
    `subagent`, the update says agent() and agent.start() went before the `llm()`-only guide; switched back, the full
    guide again; then to an agent that can't run `execute`, the removal notice."""
    ctx.set_script([
        {"match": "TURN-1", "text": "One."},
        {"match": "TURN-2", "text": "Two."},
        {"match": "TURN-3", "text": "Three."},
        {"match": "TURN-4", "text": "Four."},
    ])
    config = dict(AGENTS)
    config["agent"] = {
        "solo": {"mode": "primary", "description": "No subagents", "permission": {"subagent": "deny"}},
        "plain": {"mode": "primary", "description": "No scripts", "permission": {"execute": "deny"}},
    }
    ctx.make_project(config_extra=config)
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "TURN-1", timeout=60)
    ctx.call("agent.solo", "POST", f"/api/session/{sid}/agent", {"agent": "solo"})
    ctx.prompt(sid, "TURN-2", timeout=60)
    ctx.call("agent.build", "POST", f"/api/session/{sid}/agent", {"agent": "build"})
    ctx.prompt(sid, "TURN-3", timeout=60)
    ctx.call("agent.plain", "POST", f"/api/session/{sid}/agent", {"agent": "plain"})
    ctx.prompt(sid, "TURN-4", timeout=60)
    ctx.rec("guides", _guides(ctx, sid))
    # The full text of the update that dropped to llm() only.
    for request in requests_of(ctx, sid):
        blob = json.dumps(request["messages"])
        if "no longer available in Code Mode scripts; llm() still is" in blob:
            for m in request["messages"]:
                content = m.get("content")
                parts = [content] if isinstance(content, str) else [p.get("text", "") for p in content or [] if isinstance(p, dict)]
                for text in parts:
                    at = text.find("agent() and agent.start() are no longer available")
                    if at >= 0:
                        ctx.rec("dropped", text[at:])
            break
