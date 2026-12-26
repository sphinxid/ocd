"""opencode 2.6.7's models.dev catalog and Persistent mode (batch S10 of the 2.6.7 catch-up; #74258, #73058): the
compiled catalog the 2.6.7 binary embeds, whose Responses routes that declare `disabled` effort offer the Persistent
variant (OpenCode's, Azure's and OpenAI's `gpt-6.3-astra` and `gpt-6.3-astra-healthcare`) and whose Chat Completions
routes list their own efforts; each API's own `capabilities.reasoning` in a catalog from a mock models.dev (also the
default variant it declares), and older catalogs keeping OpenAI's original Persistent picker except on a Chat
Completions package; Persistent mode reaching the model on a provider other than `openai`.

Every fetch goes to the harness's mock: `OPENCODE_MODELS_URL` names it, and the dead proxy stays in front of
everything else. No scenario turns on `machines`."""
import json

from parity.catalog251 import KEYS, _models, _wait_models
from parity.catalog264 import CATALOG_PATH
from parity.persistent264 import _messages, _quiet, _requests
from parity.registry import scenario


def _variants(models):
    """Each model's variant IDs, and the settings of a Persistent variant, for the models with a `persistent` variant
    or the given IDs."""
    out = []
    for m in models:
        variants = m.get("variants") or []
        ids = [v.get("id") for v in variants]
        persistent = next((v for v in variants if v.get("id") == "persistent"), None)
        out.append({"providerID": m.get("providerID"), "id": m.get("id"), "variants": ids,
                    "persistent": persistent and persistent.get("settings"),
                    "defaultVariant": (m.get("experimental") or {}).get("defaultVariant")})
    return out


@scenario("catalog267", timeout=240)
def catalog267_bundled_persistent(ctx):
    """The bundled catalog with keys for OpenAI, Azure and OpenCode: every model offering the Persistent variant (its
    variants and the variant's settings), and the variants of OpenAI's and Azure's GPT models whose Chat Completions
    routes list fewer efforts than the model."""
    ctx.set_script([])
    ctx.make_project()
    ctx.env_extra.update({**KEYS, "AZURE_API_KEY": "test", "AZURE_RESOURCE_NAME": "parity", "OPENCODE_API_KEY": "test"})
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: any(m.get("providerID") == "azure" for m in models))
    models = _models(ctx, "bundled.model", record=False)
    ctx.rec("bundled.persistent", _variants([m for m in models
                                              if any(v.get("id") == "persistent" for v in m.get("variants") or [])]))
    picked = {("openai", "gpt-6.2-sol"), ("openai", "gpt-6-luna"), ("openai", "gpt-5.6"), ("azure", "gpt-6.2-astra"),
              ("opencode", "gpt-6.2-sol")}
    ctx.rec("bundled.efforts", _variants([m for m in models if (m.get("providerID"), m.get("id")) in picked]))


def _catalog267():
    """A small catalog: `acme`'s models with each API's own reasoning (a Responses route with `disabled` and a default,
    the OpenAI-compatible Responses package, a Chat Completions route listing fewer efforts, a route turning reasoning
    off, a route whose reasoning doesn't decode beside a good one, a route without its own), and OpenAI's
    `gpt-6.3-astra` as older catalogs list it (no per-API efforts) beside a copy on the Chat Completions package."""
    effort = ["low", "medium", "high", "max"]
    caps = {"tools": {"supported": True},
            "reasoning": {"supported": True, "effort": effort, "default": {"type": "effort", "value": "max"}}}
    base = {"type": "chat", "release_date": "2026-01-01", "modalities": {"input": ["text"], "output": ["text"]},
            "limit": {"context": 128000, "output": 8192}, "capabilities": caps}

    def api(protocol, package, reasoning=None):
        entry = {"base_url": "https://api.acme.test/v1", "sdk": {"opencodeai": package}}
        if reasoning is not None:
            entry["capabilities"] = {"reasoning": reasoning}
        return {protocol: entry}

    responses = "@opencode/ai/providers/openai/responses"
    disabled = {"supported": True, "effort": ["low", "high", "disabled"], "default": {"type": "effort", "value": "high"}}
    acme = {
        "acme-persistent": api("responses", responses, disabled),
        "acme-open": api("responses", "@opencode/ai/providers/openai-compatible/responses", disabled),
        "acme-chat": {**api("chat-completions", "@opencode/ai/providers/openai/chat",
                            {"supported": True, "effort": ["low", "high"]}),
                      **api("responses", responses, {"supported": True, "effort": ["max", "disabled"]})},
        "acme-off": api("responses", responses, {"supported": False}),
        "acme-broken": {**api("responses", responses, {"supported": "yes"}),
                        **api("chat-completions", "@opencode/ai/providers/openai/chat",
                              {"supported": True, "effort": ["medium"]})},
        "acme-model": api("responses", responses),
    }
    astra = {**base, "name": "GPT-6.3 Astra", "family": "gpt-astra",
             "capabilities": {"tools": {"supported": True},
                              "reasoning": {"supported": True, "effort": ["low", "medium", "high", "xhigh", "max"]}}}
    openai_api = {"base_url": "https://api.openai.com/v1"}
    return {
        "acme": {"id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "models": {
            mid: {**base, "id": mid, "name": mid, "api": apis} for mid, apis in acme.items()}},
        "openai": {"id": "openai", "name": "OpenAI", "env": ["OPENAI_API_KEY"], "models": {
            "gpt-6.3-astra": {**astra, "id": "gpt-6.3-astra", "api": {"responses": {
                **openai_api, "sdk": {"opencodeai": "@opencode/ai/providers/openai/responses"}}}},
            "gpt-6.3-astra-chat": {**astra, "id": "gpt-6.3-astra-chat", "api": {"chat-completions": {
                **openai_api, "sdk": {"opencodeai": "@opencode/ai/providers/openai/chat"}}}},
        }},
    }


@scenario("catalog267", timeout=240)
def catalog267_fetched_reasoning(ctx):
    """A catalog from a mock models.dev: each model's variants, Persistent settings and default variant, as each API's
    own reasoning decides them; OpenAI's `gpt-6.3-astra` from a catalog without per-API efforts gets the Persistent
    variant from the plugin, and a copy on the Chat Completions package doesn't. Then the same with the plugin
    (`opencode.provider.openai.persistent-reminders`) disabled."""
    ctx.set_script([])
    ctx.make_project()
    ctx.mock.routes[CATALOG_PATH] = (200, json.dumps(_catalog267()), {"etag": 'W/"cat267"'})
    ctx.env_extra.update(KEYS)
    ctx.env_extra["OPENCODE_DISABLE_MODELS_FETCH"] = "0"
    ctx.env_extra["OPENCODE_MODELS_URL"] = f"http://127.0.0.1:{ctx.mock.port}"
    ctx.start()
    ctx.booted()
    ctx.rec("fetched", _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models)))
    models = _models(ctx, "fetched.model", record=False)
    ctx.rec("fetched.variants", _variants([m for m in models if m.get("providerID") in ("acme", "openai")]))
    ctx.stop()

    ctx.make_project(config_extra={"plugins": ["-opencode.provider.openai.persistent-reminders"]})
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models))
    models = _models(ctx, "disabled.model", record=False)
    ctx.rec("disabled.variants", _variants([m for m in models if m.get("providerID") == "openai"
                                            and m.get("id", "").startswith("gpt-6.3-astra")]))


def _select(ctx, sid, variant, label):
    model = {"providerID": "opencode", "id": "gpt-6.3-astra"}
    if variant:
        model["variant"] = variant
    ctx.call(label, "POST", f"/api/session/{sid}/model", {"model": model})


@scenario("catalog267")
def catalog267_persistent_gateway(ctx):
    """Persistent mode on OpenCode's `gpt-6.3-astra` (its Responses route declares `disabled` effort; the provider's
    base URL points at the mock): the `<persistent_mode>` instruction, the deadline and time reminders as developer
    messages and the effort turned off, then on `high` the instruction's removal and the notice that the budget no
    longer applies; the session's instruction entries after each, and its messages."""
    ctx.set_script([{"text": "On it."}, {"text": "Done."}])
    ctx.make_project(config_extra={"model": "opencode/gpt-6.3-astra", "providers": {"opencode": {
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test", "transport": "http"}}}})
    ctx.start()
    sid = ctx.create_session()
    _select(ctx, sid, "persistent", "model.persistent")
    ctx.prompt(sid, "Start the task.", label="session.prompt.on")
    ctx.call("entries.on", "GET", f"/api/experimental/session/{sid}/instructions/entries")
    _select(ctx, sid, "high", "model.high")
    ctx.prompt(sid, "Keep going.", label="session.prompt.off")
    ctx.call("entries.off", "GET", f"/api/experimental/session/{sid}/instructions/entries")
    _messages(ctx, sid, "messages")
    ctx.rec("requests", _requests(ctx))
    ctx.record_events(filt=_quiet)
