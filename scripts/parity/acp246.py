"""`opencode acp` over stdio, 2.4.6 (#68394): a session's goal changes reach the client as `session_info_update` with
the goal under `_meta["opencode/goal"]`, `null` once it is cleared; a goal on another session is not forwarded."""
import json

from parity.acp227 import Acp, CHILD_UPDATES
from parity.acp243 import config, update_kind
from parity.goal import review, work
from parity.registry import scenario


def goal_updates(acp):
    return [m["params"] for m in acp.messages
            if update_kind("session_info_update")(m) and "opencode/goal" in (m["params"]["update"].get("_meta") or {})]


@scenario("acp")
def acp_246_goal_updates(ctx):
    """`/goal` on an ACP session: the goal going active, its rounds, `complete` after the reviewer's `done`, and
    `null` after `/goal clear`, each as `session_info_update` metadata."""
    ctx.set_script([work("Checked the pool."), review('{"verdict":"done","reason":"The pool is healthy."}')])
    ctx.make_project(files={"opencode.json": json.dumps(config(ctx), indent=2)}, git_repo=False)
    acp = Acp(ctx)
    acp.request("initialize", {"protocolVersion": 1, "clientCapabilities": CHILD_UPDATES})
    sid = acp.request("session/new", {"cwd": ctx.project, "mcpServers": []})["result"]["sessionId"]
    ctx.rec("goal.response", acp.request("session/prompt", {
        "sessionId": sid, "prompt": [{"type": "text", "text": "/goal keep the pool healthy"}]}).get("result"))
    acp.wait(lambda m: any((p["update"]["_meta"]["opencode/goal"] or {}).get("status") == "complete"
                           for p in goal_updates(acp)), timeout=60)
    ctx.rec("clear.response", acp.request("session/prompt", {
        "sessionId": sid, "prompt": [{"type": "text", "text": "/goal clear"}]}).get("result"))
    acp.wait(lambda m: any(p["update"]["_meta"]["opencode/goal"] is None for p in goal_updates(acp)), timeout=30)
    acp.quiet(gap=1.5)
    ctx.rec("goal.updates", goal_updates(acp))
    ctx.rec("llm", [[m for m in r["body"].get("messages", []) if m.get("role") != "system"]
                    for r in ctx.mock.main_requests()])
    ctx.rec("acp.exit", acp.close())
