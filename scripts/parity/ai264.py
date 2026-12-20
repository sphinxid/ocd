"""opencode 2.6.4's AI wire (batch S5 of the 2.6.4 catch-up) seen at the mock: GPT-5's default reasoning options,
and none for a model whose catalog marks reasoning unsupported (#70203); provider options sent as
written next to the AI SDK settings native packages take (`extraBody`, `includeUsage: false`) or drop (#68623,
#69839); and a reasoning-only assistant reply left out of the next Chat Completions request (#68985).

Compared against the official 2.6.4 binary, on the mock provider only."""
from parity.ai251 import _bodies, _model, _provider, _switch
from parity.loop import run_prompt
from parity.registry import scenario


def _wire(event):
    """The events this batch decides. Left out: `session.created` (it carries the binary's version) and the
    instructions' hashes, whose 2.6.4 prompt texts other batches of the catch-up port."""
    return event.get("type") not in ("session.created", "session.instructions.updated")


def _messages(ctx):
    """Each request's conversation messages, without the system prompt (other batches port its 2.6.4 text)."""
    return [[m for m in body.get("messages", []) if m.get("role") != "system"]
            for body in (r["body"] for r in ctx.mock.main_requests()) if isinstance(body, dict)]


@scenario("ai264")
def ai264_gpt5_defaults(ctx):
    """An OpenAI Responses model `gpt-5` sends the default `reasoning` (medium effort, auto summary) next to the
    route's stateless `store: false` and `include`; `gpt-5-search-api`, which the bundled catalog marks as not
    reasoning, sends no `reasoning` at all."""
    cfg = {"model": "oai/gpt-5", "providers": _provider(ctx, "oai", "openai", {
        "gpt-5": _model(),
        "gpt-5-search-api": _model(),
    })}
    run_prompt(ctx, [{"text": "Five."}, {"text": "Search."}], config_extra=cfg,
               after=lambda ctx, sid: _switch(ctx, sid, "oai", "gpt-5-search-api", "again", "session.prompt.search"),
               events=_wire)
    ctx.rec("llm.defaults", _bodies(ctx, ("model", "reasoning", "include", "store")))


@scenario("ai264")
def ai264_provider_options(ctx):
    """An OpenAI-compatible provider's settings: an option no API types (`future`) and a wire field (`top_logprobs`)
    are sent as written, `reasoningEffort` keeps its mapping, `extraBody` merges into the body (over a `body` setting),
    `includeUsage: false` turns `stream_options` off, and AI SDK-only settings (`logitBias`, `name`,
    `structuredOutputs`) never reach the request."""
    cfg = {"model": "compat/m1", "providers": _provider(ctx, "compat", "openai-compatible", {"m1": _model()},
                                                        future={"nested": 1}, top_logprobs=2, reasoningEffort="low",
                                                        extraBody={"extra": True, "shared": "extra"},
                                                        body={"shared": "body"}, includeUsage=False,
                                                        logitBias={"1": 2}, name="compat",
                                                        structuredOutputs=True)}
    run_prompt(ctx, [{"text": "Options."}], config_extra=cfg, events=_wire)
    ctx.rec("llm.options", _bodies(ctx, ("future", "top_logprobs", "reasoning_effort", "extra", "shared",
                                         "stream_options", "logitBias", "logit_bias", "name", "structuredOutputs",
                                         "includeUsage", "extraBody")))


@scenario("ai264")
def ai264_reasoning_only_reply(ctx):
    """A Chat Completions model answers the first prompt with reasoning and no text: the next request leaves that
    reasoning-only assistant message out."""
    cfg = {"model": "think/m1", "providers": _provider(ctx, "think", "openai-compatible", {"m1": _model()})}
    run_prompt(ctx, [{"reasoning": ["Just ", "thinking."]}, {"text": "Answered."}], config_extra=cfg,
               after=lambda ctx, sid: ctx.prompt(sid, "and now?", label="session.prompt.second"), events=_wire)
    ctx.rec("llm.messages", _messages(ctx))
