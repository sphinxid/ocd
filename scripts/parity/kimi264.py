"""opencode 2.6.4's Kimi prompt (`opencode.prompt.kimi`, #70123; batch S29 of the 2.6.4 catch-up): Kimi's short note
is appended to the system prompt of a model whose catalog family starts with `kimi`, or, without a family, whose
"<id> <name>" contains `kimi`.

Compared against the official 2.6.4 binary, on the mock provider only. Only whether each request's system text carries
the note (and where) is recorded: the rest of the system prompt is other batches' text."""
from parity.ai251 import _model, _provider
from parity.registry import scenario

KIMI = ("Handle known lookups and brief checks yourself unless asked to use a subagent. Once you start a subagent, wait "
        "for its result instead of repeating the same work yourself. When unsure whether to delegate, do the work "
        "directly.")
MODELS = ["kimi-k2", "k3.1-pro", "nw-large", "qwen-kimiko", "custom-deployment", "k3-edit"]


def _system(body):
    out = []
    for m in body.get("messages", []) or []:
        if m.get("role") == "system":
            content = m.get("content")
            out.append(content if isinstance(content, str) else "".join(p.get("text", "") for p in content or []))
    return out


@scenario("kimi264", hold_for_title=0)
def kimi264_prompt(ctx):
    """One prompt on each model: `kimi-k2` (no family, the id says Kimi), `k3.1-pro` and `nw-large` (family `kimi-pro`),
    `qwen-kimiko` (family `qwen`, though the id says kimi), `custom-deployment` named "Kimi Latest" (no family) and
    `k3-edit` (neither)."""
    models = {
        "kimi-k2": _model(),
        "k3.1-pro": _model(family="kimi-pro"),
        "nw-large": _model(family="kimi-pro"),
        "qwen-kimiko": _model(family="qwen"),
        "custom-deployment": _model(name="Kimi Latest"),
        "k3-edit": _model(),
    }
    ctx.set_script([{"text": "Ok."} for _ in MODELS])
    ctx.make_project(config_extra={"model": "mock/kimi-k2", "providers": _provider(ctx, "mock", "openai-compatible", models)})
    ctx.start()
    sid = ctx.create_session()
    for model in MODELS:
        ctx.call(f"model.{model}", "POST", f"/api/session/{sid}/model", {"model": {"providerID": "mock", "id": model}})
        ctx.prompt(sid, f"hello {model}", label=f"session.prompt.{model}")
    out = []
    for r in ctx.mock.main_requests():
        body = r["body"] if isinstance(r["body"], dict) else {}
        system = _system(body)
        out.append({"model": body.get("model"),
                    "kimi": [s.count(KIMI) for s in system],
                    # Where the note sits: what comes right before and after it.
                    "around": [[t.split(KIMI)[0][-2:], t.split(KIMI)[1][:30]] for t in system if KIMI in t]})
    ctx.rec("requests", out)
