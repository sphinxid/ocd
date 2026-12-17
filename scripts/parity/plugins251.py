"""opencode 2.5.1's GitHub Copilot and local agent CLI changes (batch S4 of the 2.5.1 catch-up), against the mock as a
Copilot API (see `copilot.py`, whose credential and request recording these reuse) and the stand-in `claude` (see
`claude.py`):

- Copilot Auto tiers (#63093): `GET <base>/meta` lists the account's enabled Auto tiers, which become the `auto`
  model's variants (the standard three when the endpoint is missing or the read fails); a model marked `auto` joins
  the pool; the session's variant goes to `/auto` as `tier`, a tier the account lacks fails, a pick is kept per tier,
  and after a compaction a failed route keeps the last pick.
- No PDF input on Copilot's `/chat/completions` (#69148): neither for synced models nor for models.dev models routed
  there.
- The local agent CLI's spent plan is a quota error with the wait until its window resets (#69369).

A `COPILOT_GITHUB_TOKEN` connection (#69152) is not compared here: its account lookup goes to api.github.com, which
the dead proxy keeps unreachable in both binaries, so they fall back to the public Copilot host and sync nothing.
The unit and integration tests cover it with a local GitHub API."""
import time

from parity import claude, copilot
from parity.registry import scenario

_remote = copilot._remote


def _tiers(*entries):
    return {"auto": {"tiers": [{"id": i, "type": t, "status": s} for i, t, s in entries]}}


TIERED_MODELS = {"object": "list", "data": [
    dict(_remote("routed", "Routed", "routed", ["/chat/completions"], picker=False, efforts=["low", "high"]),
         auto=True, billing={"restricted_to": ["free"]}),
    _remote("claude-haiku-4.5", "Claude Haiku 4.5", "claude-haiku-4.5", ["/v1/messages"], picker=False, auto=0.1),
    _remote("gpt-4o-mini", "GPT-4o mini", "gpt-4o-mini", ["/chat/completions"], picker=False),
]}

PICK = {"session_token": "tier-token", "expires_at": 4000000000, "selected_model": {"id": "routed"}}


def _auto(ctx, sid, variant, label):
    model = {"providerID": "github-copilot", "id": "auto"}
    if variant:
        model["variant"] = variant
    ctx.call(f"session.model.{label}", "POST", f"/api/session/{sid}/model", {"model": model})


def _auto_models(ctx):
    rows = copilot.copilot_models(ctx, lambda rows: any(m["id"] == "auto" for m in rows))
    ctx.rec("models", rows)


@scenario("copilot251", hold_for_title=0, timeout=300)
def copilot251_auto_tiers(ctx):
    """An account whose `/meta` enables `efficiency` and `intelligence` (a disabled `balance`, a `manual` tier and an
    unreadable entry left out) and whose pool has an `auto: true` model: the Auto variants; prompts on `efficiency`
    (routed with `tier`), again (the pick kept), `intelligence` (routed again), no variant and `default` (one untiered
    route), and `balance` (fails: not enabled for this account); then a compaction whose next route fails (the pick
    kept and routing tried again), and a second session whose tiered and untiered routes fail with nothing to keep."""
    picks = {"available": True}
    ctx.mock.post_routes["/auto"] = lambda body: (200, PICK) if picks["available"] else (503, {"error": "unavailable"})
    copilot.setup(ctx, "github-copilot/auto", synced=True, models=TIERED_MODELS)
    ctx.mock.routes["/meta"] = (200, _tiers(("efficiency", "auto", {"enabled": True}),
                                            ("balance", "auto", {"enabled": False}),
                                            ("intelligence", "auto", {"enabled": True}),
                                            ("manual", "manual", {"enabled": True}),
                                            ("broken", "auto", "enabled")))
    ctx.set_script([{"text": f"Answer {i}."} for i in range(1, 12)])
    copilot.connect(ctx)
    _auto_models(ctx)
    sid = ctx.create_session()
    for i, (variant, label) in enumerate([("efficiency", "efficiency"), ("efficiency", "efficiency.again"),
                                          ("intelligence", "intelligence"), (None, "untiered"),
                                          ("default", "default"), ("balance", "balance")]):
        _auto(ctx, sid, variant, label)
        ctx.prompt(sid, f"prompt {i + 1}", label=f"session.prompt.{label}", timeout=90)
    _auto(ctx, sid, "intelligence", "intelligence.compacted")
    mark = len(ctx.server.events)
    ctx.call("compact", "POST", f"/api/session/{sid}/compact", {})
    ctx.wait_idle(sid, start=mark, timeout=90)
    picks["available"] = False
    ctx.prompt(sid, "after compaction", label="session.prompt.after_compaction", timeout=90)
    ctx.prompt(sid, "again", label="session.prompt.after_compaction.again", timeout=90)
    other = ctx.create_session(label="session.other")
    _auto(ctx, other, "intelligence", "other.intelligence")
    ctx.prompt(other, "other tiered", label="session.prompt.other.tiered", timeout=90)
    _auto(ctx, other, None, "other.untiered")
    ctx.prompt(other, "other untiered", label="session.prompt.other.untiered", timeout=90)
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.call("messages.other", "GET", f"/api/session/{other}/message")
    copilot.record_requests(ctx)


@scenario("copilot251", hold_for_title=0, timeout=300)
def copilot251_auto_standard_tiers(ctx):
    """An account whose `/meta` read fails (403): the standard tiers are offered and any tier is left to the router
    (`balance`, then one the standard list lacks). The `/auto` calls carry them as `tier`."""
    ctx.mock.post_routes["/auto"] = lambda body: (200, PICK)
    copilot.setup(ctx, "github-copilot/auto", synced=True, models=TIERED_MODELS)
    ctx.mock.routes["/meta"] = (403, {"message": "forbidden"})
    ctx.set_script([{"text": "First."}, {"text": "Second."}])
    copilot.connect(ctx)
    _auto_models(ctx)
    sid = ctx.create_session()
    _auto(ctx, sid, "balance", "balance")
    ctx.prompt(sid, "prompt 1", label="session.prompt.balance", timeout=90)
    _auto(ctx, sid, "turbo", "turbo")
    ctx.prompt(sid, "prompt 2", label="session.prompt.turbo", timeout=90)
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    copilot.record_requests(ctx)


PDF = ["image/png", "application/pdf"]

PDF_MODELS = {"object": "list", "data": [
    _remote("gemini-3.5-pro", "Gemini 3.5 Pro", "gemini-3.5-pro", ["/chat/completions"], vision=True, media=PDF),
    _remote("claude-sonnet-4.6", "Claude Sonnet 4.6", "claude-sonnet-4.6", ["/v1/messages", "/chat/completions"],
            vision=True, media=PDF),
    _remote("gpt-5.4", "GPT-5.4", "gpt-5.4", ["/responses", "/chat/completions"], vision=True, media=PDF),
    _remote("oswe-4.6", "OSWE 4.6", "oswe", vision=True, media=PDF),
]}


def _inputs(rows):
    return [{"id": m["id"], "package": m.get("package"), "input": (m.get("capabilities") or {}).get("input")}
            for m in rows]


@scenario("copilot251", hold_for_title=0, timeout=300)
def copilot251_pdf_synced(ctx):
    """A synced list whose models all list `application/pdf`: PDF input only for the models served on Messages or
    Responses, not for those on `/chat/completions` (advertised, or by model ID)."""
    copilot.setup(ctx, "github-copilot/gpt-5.4", synced=True, models=PDF_MODELS)
    copilot.connect(ctx)
    rows = copilot.copilot_models(ctx, lambda rows: any(m["id"] == "oswe-4.6" for m in rows))
    ctx.rec("models", _inputs(rows))


@scenario("copilot251", hold_for_title=0, timeout=300)
def copilot251_pdf_unsynced(ctx):
    """A failing sync (404): models.dev's PDF input survives only on the models routed to Messages or Responses; the
    ones routed to `/chat/completions` (Gemini among them) lose it."""
    copilot.setup(ctx, "github-copilot/gpt-5.4", synced=False)
    copilot.connect(ctx)
    base = f"http://127.0.0.1:{ctx.mock.port}"
    rows = copilot.copilot_models(
        ctx, lambda rows: rows and all((m.get("settings") or {}).get("baseURL") in (base, f"{base}/v1") for m in rows))
    ctx.rec("models", _inputs(rows))


@scenario("claude251")
def claude251_quota(ctx):
    """The local agent CLI's spent plan: a rejected window that has already reset (a quota error with nothing to
    wait for), and Claude Code's own limit error without a window (a quota error without a wait); then a plain
    error stays an unknown one. None is retried."""
    log = claude._setup(ctx, {"turns": [
        [{"limit": {"rateLimitType": "five_hour", "resetsAt": 1700000000}}],
        [{"assistant_error": "rate_limit", "text": "Weekly limit reached."},
         {"result": {"is_error": True, "result": "Weekly limit reached."}}],
        [{"result": {"is_error": True, "result": "Something else went wrong."}}],
    ]})
    ctx.start()
    ctx.booted()
    claude._connect(ctx)
    sid = claude._session(ctx)
    ctx.prompt(sid, "first")
    ctx.prompt(sid, "second")
    ctx.prompt(sid, "third")
    time.sleep(0.5)
    claude._record(ctx, sid, log)
