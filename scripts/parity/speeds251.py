"""opencode 2.5.1's opt-in `model_speeds` and `model_promotions` flags (batch S12 of the 2.5.1 catch-up): the catalog
view the flags pick (with `model_speeds`, each service tier is a model of its own marked as a speed of its model, with
its price and the tier asked for in the request; with `model_promotions`, what models.dev charges a model at for a
while), on the bundled catalog and on one from a mock models.dev; `all` turning on promotions and not speeds (opt-in
only); a flag change while running re-applying the catalog; and a request to a speed model through the mock provider.

Every fetch goes to the harness's mock: `OPENCODE_MODELS_URL` names it, and the dead proxy stays in front of
everything else. `all` always comes with `-machines`, and the harness refuses `machines`."""
import json
import os
import time
import urllib.parse

from parity.catalog251 import CATALOG_PATH, KEYS, _catalog, _models, _wait_models
from parity.registry import scenario

SETTINGS = [("off", None), ("promotions", "model_promotions"), ("speeds", "model_speeds"),
            ("all", "all,-machines"), ("all-speeds", "all,model_speeds,-machines")]


def _mock_catalog(ctx):
    """catalog251's catalog with `speedy`, served by the mock provider: a Chat Completions model with the `priority`
    and `flex` tiers and an Anthropic-compatible Messages model with the `fast` one."""
    out = _catalog()
    base = f"http://127.0.0.1:{ctx.mock.port}/v1"
    common = {"type": "chat", "release_date": "2026-01-01", "modalities": {"input": ["text"], "output": ["text"]},
              "limit": {"context": 128000, "output": 8192}}
    caps = {"tools": {"supported": True}, "reasoning": {"supported": False}, "temperature": True}
    out["speedy"] = {"id": "speedy", "name": "Speedy", "env": ["SPEEDY_API_KEY"], "models": {
        "chat-1": {**common, "id": "chat-1", "name": "Chat One",
                   "capabilities": {**caps, "service_tier": ["priority", "flex"]},
                   "cost": {"text": {"input": {"price": 1}, "output": {"price": 2}},
                            "multipliers": [{"when": {"service_tier": {"equals": "priority"}}, "factor": 2},
                                            {"when": {"service_tier": {"equals": "flex"}}, "factor": 0.5}]},
                   "api": {"chat-completions": {"base_url": base,
                                                "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible"}}}},
        "msg-1": {**common, "id": "msg-1", "name": "Messages One",
                  "capabilities": {**caps, "service_tier": ["fast"]},
                  "cost": {"text": {"input": {"price": 3}, "output": {"price": 15}},
                           "multipliers": [{"when": {"service_tier": {"equals": "fast"}}, "factor": 6}]},
                  "api": {"messages": {"base_url": base,
                                       "sdk": {"opencodeai": "@opencode/ai/providers/anthropic-compatible"}}}},
    }}
    return out


def _serve_catalog(ctx):
    ctx.mock.routes[CATALOG_PATH] = (200, json.dumps(_mock_catalog(ctx)), {"etag": 'W/"speeds"'})
    ctx.env_extra["OPENCODE_DISABLE_MODELS_FETCH"] = "0"
    ctx.env_extra["OPENCODE_MODELS_URL"] = f"http://127.0.0.1:{ctx.mock.port}"
    ctx.env_extra["SPEEDY_API_KEY"] = "test"


def _flags(ctx, flags):
    if flags is None:
        ctx.env_extra.pop("OPENCODE_FLAGS", None)
    else:
        ctx.env_extra["OPENCODE_FLAGS"] = flags


def _marked(models):
    """The models that carry `experimental`, with it."""
    return sorted([[m.get("providerID"), m.get("id"), m["experimental"]] for m in models if "experimental" in m])


@scenario("speeds251", timeout=420)
def speeds251_bundled_views(ctx):
    """The bundled catalog (the compiled one the 2.5.1 binary embeds) with keys for six providers, under each setting:
    both flags off, `model_promotions`, `model_speeds` named, `all` (promotions, not speeds), and `all` with
    `model_speeds` named. `/api/model` in full, and the models that carry `experimental`."""
    ctx.set_script([])
    ctx.make_project()
    ctx.env_extra.update(KEYS)
    for name, flags in SETTINGS:
        _flags(ctx, flags)
        ctx.start()
        ctx.booted()
        _wait_models(ctx, lambda models: len({m.get("providerID") for m in models}) >= 5)
        models = _models(ctx, f"{name}.model")
        ctx.rec(f"{name}.marked", _marked(models))
        ctx.stop()


@scenario("speeds251", timeout=420)
def speeds251_fetched_views(ctx):
    """A catalog from a mock models.dev (catalog251's, with `speedy`'s Chat Completions and Messages tiers) under each
    setting: `/api/model` and `/api/provider` once the fetched catalog is in, and the models that carry
    `experimental`."""
    ctx.set_script([])
    ctx.make_project()
    ctx.env_extra.update(KEYS)
    _serve_catalog(ctx)
    q = urllib.parse.quote(ctx.project)
    for name, flags in SETTINGS:
        _flags(ctx, flags)
        ctx.start()
        ctx.booted()
        _wait_models(ctx, lambda models: any(m.get("providerID") == "speedy" for m in models))
        models = _models(ctx, f"{name}.model")
        ctx.rec(f"{name}.marked", _marked(models))
        status, body = ctx.call(f"{name}.provider", "GET", f"/api/provider?directory={q}", record=False)
        data = body.get("data", body) if isinstance(body, dict) else body
        ctx.rec(f"{name}.provider", {"status": status, "data": sorted(data, key=lambda p: p.get("id", ""))
                                     if isinstance(data, list) else data})
        ctx.stop()


def _updates(ctx, start):
    kinds = ("models-dev.refreshed", "integration.updated", "provider.updated", "model.updated")
    evs = [e.get("type") for e in ctx.server.events[start:] if e.get("type") in kinds]
    return {k: evs.count(k) for k in kinds}


@scenario("speeds251", timeout=360)
def speeds251_flag_change(ctx):
    """A flag change while running (the project's `opencode.json` edited, the file watcher on): `model_speeds` turned
    on lists the tiers as speeds, then `model_promotions` instead shows the promotions and drops the speeds, then both
    off again. After each change: `config.updated`, the list once it changed, and the `*.updated` events since."""
    ctx.env_extra["OPENCODE_DISABLE_FILEWATCHER"] = "0"
    ctx.set_script([])
    ctx.make_project()
    ctx.env_extra.update(KEYS)
    _serve_catalog(ctx)
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: any(m.get("providerID") == "speedy" for m in models))
    ctx.rec("start.marked", _marked(_models(ctx, "start.model", record=False)))
    path = os.path.join(ctx.project, "opencode.json")
    steps = [
        ("speeds", {"model_speeds": True}, lambda ms: any(m.get("id") == "chat-1-fast" for m in ms)),
        ("promotions", {"model_promotions": True},
         lambda ms: not any(m.get("id") == "chat-1-fast" for m in ms)
         and any("promotion" in (m.get("experimental") or {}) for m in ms)),
        ("off", None, lambda ms: not any("experimental" in m for m in ms)),
    ]
    for name, experimental, done in steps:
        time.sleep(1.5)
        cfg = json.load(open(path))
        cfg.pop("experimental", None)
        if experimental:
            cfg["experimental"] = experimental
        mark = len(ctx.server.events)
        with open(path, "w") as f:
            f.write(json.dumps(cfg, indent=2))
        ctx.rec(f"{name}.config.updated", ctx.wait_for("config.updated", start=mark, timeout=15) is not None)
        ctx.rec(f"{name}.changed", _wait_models(ctx, done, timeout=30))
        models = _models(ctx, f"{name}.model")
        ctx.rec(f"{name}.marked", _marked(models))
        time.sleep(1.5)
        ctx.rec(f"{name}.updates", _updates(ctx, mark))


@scenario("speeds251", timeout=300, hold_for_title=0)
def speeds251_speed_request(ctx):
    """With `model_speeds` named, a session on `speedy`'s Chat Completions speed `chat-1-fast` (the `priority` tier),
    then on its Messages speed `msg-1-fast`: what each request asks the mock for (`service_tier`, `speed`), the
    messages with their cost (the tier's price), and the session."""
    ctx.set_script([{"text": "Quick.", "usage": {"prompt_tokens": 1000, "completion_tokens": 100}},
                    {"text": "Quicker.", "usage": {"prompt_tokens": 1000, "completion_tokens": 100}}])
    ctx.make_project()
    ctx.env_extra.update(KEYS)
    _serve_catalog(ctx)
    _flags(ctx, "model_speeds")
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: any(m.get("id") == "msg-1-fast" for m in models))
    sid = ctx.create_session()
    for model, text in (("chat-1-fast", "hello"), ("msg-1-fast", "again")):
        ctx.call(f"model.{model}", "POST", f"/api/session/{sid}/model",
                 {"model": {"providerID": "speedy", "id": model}})
        ctx.prompt(sid, text, label=f"prompt.{model}")
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.call("session.get", "GET", f"/api/session/{sid}")
    ctx.rec("requests", [{"path": r["path"], **{k: r["body"][k] for k in ("model", "service_tier", "speed")
                                                 if isinstance(r["body"], dict) and k in r["body"]}}
                         for r in ctx.mock.main_requests()])
    ctx.record_llm(full=True)
