"""2.6.4's changes to the local agent CLI provider (`opencode.provider.claude-agent`), on the `claude` group's
stand-in (see `claude.py`, whose setup these reuse): model names and families as other providers write them, a chat
measuring its model's context window when it starts and when it switches models (the saved catalog updated when the
window differs), a spent plan's rejected window carried as the session error's response body, and tool descriptions
sent whole."""
import json
import os
import time

from parity import claude
from parity.registry import scenario


def _windows(ctx, windows):
    """Point the stand-in's `get_context_usage` at new windows (each spawn reads the scenario again)."""
    spec = os.path.join(ctx.state, "claude-scenario.json")
    with open(spec) as f:
        body = json.load(f)
    body["contextWindows"] = windows
    with open(spec, "w") as f:
        json.dump(body, f)


def _models(ctx, label):
    """The local agent CLI's models with their names, families and limits."""
    models = ctx.data(f"model.list{label}", "GET", f"/api/model?directory={ctx.project}", record=False)
    rows = []
    for m in models if isinstance(models, list) else []:
        if m.get("providerID") != "claude-agent":
            continue
        rows.append({k: m.get(k) for k in ("id", "name", "family", "limit", "cost")})
    ctx.rec(f"models{label}", rows)


def _settled(ctx, check, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        models = ctx.data("model.poll", "GET", f"/api/model?directory={ctx.project}", record=False)
        if isinstance(models, list) and check({m["id"]: m for m in models if m.get("providerID") == "claude-agent"}):
            return
        time.sleep(0.3)


@scenario("agentcli264")
def agentcli264_windows(ctx):
    """The login check measures opus at 1,000,000 and haiku at 200,000 tokens; the models' names and families as
    listed. A chat on haiku then finds 180,000 when it starts, and switching the session to opus finds 900,000: each
    measured window reaches the saved catalog and the model list. The stand-in's wire shows where the measurements
    were asked and the tools the chat offered (descriptions whole)."""
    log = claude._setup(ctx, {"contextWindows": {"opus": 1000000, "haiku": 200000},
                              "turns": [[{"text": "FIRST"}], [{"text": "SECOND"}]]})
    ctx.start()
    ctx.booted()
    claude._connect(ctx)
    _models(ctx, ".connected")
    _windows(ctx, {"opus": 900000, "haiku": 180000})
    sid = claude._session(ctx)
    ctx.prompt(sid, "Reply with a marker")
    _settled(ctx, lambda ms: (ms.get("haiku", {}).get("limit") or {}).get("context") == 180000)
    _models(ctx, ".haiku")
    ctx.call("session.switch", "POST", f"/api/session/{sid}/model", {"model": {"providerID": "claude-agent", "id": "opus"}})
    ctx.prompt(sid, "Another marker")
    _settled(ctx, lambda ms: (ms.get("opus", {}).get("limit") or {}).get("context") == 900000)
    _models(ctx, ".opus")
    claude._record(ctx, sid, log)


@scenario("agentcli264")
def agentcli264_quota_body(ctx):
    """A spent plan whose rejected window has already reset: the session error is a quota error whose response body
    is the rejected window as the stand-in reported it; Claude Code's own limit error without a window carries
    none."""
    log = claude._setup(ctx, {"turns": [
        [{"limit": {"rateLimitType": "five_hour", "resetsAt": 1700000000}}],
        [{"assistant_error": "rate_limit", "text": "Weekly limit reached."},
         {"result": {"is_error": True, "result": "Weekly limit reached."}}],
    ]})
    ctx.start()
    ctx.booted()
    claude._connect(ctx)
    sid = claude._session(ctx)
    ctx.prompt(sid, "first")
    ctx.prompt(sid, "second")
    time.sleep(0.5)
    claude._record(ctx, sid, log)
