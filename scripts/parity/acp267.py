"""`opencode acp` over stdio, 2.6.7: an exhausted provider quota answers the prompt with JSON-RPC `-32003` and the bare
message (#73743), and the session's subscription outlives the prompt, so the turns that wake an idle session after
`end_turn` reach the client without a tracked child or shell (#74441): here the rounds of a `/goal` started by a slash
command, then the next prompt."""
import json

from parity.acp227 import Acp, CHILD_UPDATES
from parity.acp243 import config, update_kind
from parity.acp246 import goal_updates
from parity.goal import review, work
from parity.registry import scenario

QUOTA = {"error": {"message": "You exceeded your current quota, please check your plan and billing details.",
                   "type": "insufficient_quota", "code": "insufficient_quota"}}


def start(ctx):
    ctx.make_project(files={"opencode.json": json.dumps(config(ctx), indent=2)}, git_repo=False)
    acp = Acp(ctx)
    acp.request("initialize", {"protocolVersion": 1, "clientCapabilities": CHILD_UPDATES})
    return acp, acp.request("session/new", {"cwd": ctx.project, "mcpServers": []})["result"]["sessionId"]


def chunks(acp, after=0):
    return [m["params"]["update"]["content"].get("text") for m in acp.messages[after:]
            if update_kind("agent_message_chunk")(m)]


@scenario("acp")
def acp_267_quota(ctx):
    """a provider answering 429 `insufficient_quota`: the prompt's error is `-32003` with the provider's message and
    the session failure's data; a later prompt that succeeds still answers `end_turn`."""
    ctx.set_script([{"status": 429, "body": QUOTA}, {"text": "Back again."}])
    acp, sid = start(ctx)
    ctx.rec("quota.response", acp.request("session/prompt", {
        "sessionId": sid, "prompt": [{"type": "text", "text": "hello"}]}))
    ctx.rec("next.response", acp.request("session/prompt", {
        "sessionId": sid, "prompt": [{"type": "text", "text": "again"}]}).get("result"))
    acp.quiet(gap=1.0)
    ctx.rec("chunks", chunks(acp))
    ctx.rec("acp.exit", acp.close())


@scenario("acp")
def acp_267_wakes_after_end_turn(ctx):
    """`/goal` answers `end_turn` once the command is submitted; the goal's work and review rounds that follow wake
    the session, and their text is streamed as session updates after the response (2.6.4 dropped it). The next prompt
    then takes the subscription over."""
    ctx.set_script([work("Checked the pool."), review('{"verdict":"done","reason":"The pool is healthy."}'),
                    {"match": "anything else", "text": "Nothing else."}])
    acp, sid = start(ctx)
    response = acp.request("session/prompt", {"sessionId": sid, "prompt": [{"type": "text", "text": "/goal keep the pool healthy"}]})
    ctx.rec("goal.response", response.get("result"))
    after = acp.messages.index(response) + 1
    acp.wait(lambda m: update_kind("agent_message_chunk")(m) and "Checked the pool." in json.dumps(m), timeout=60)
    acp.wait(lambda m: any((p["update"]["_meta"]["opencode/goal"] or {}).get("status") == "complete"
                           for p in goal_updates(acp)), timeout=60)
    acp.quiet(gap=1.5)
    ctx.rec("wake.chunks", chunks(acp, after))
    mark = len(acp.messages)
    ctx.rec("next.response", acp.request("session/prompt", {
        "sessionId": sid, "prompt": [{"type": "text", "text": "anything else?"}]}).get("result"))
    ctx.rec("next.chunks", chunks(acp, mark))
    ctx.rec("acp.exit", acp.close())
