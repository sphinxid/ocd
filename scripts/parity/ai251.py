"""opencode 2.5.1's AI wire and video jobs (batch S3 of the 2.5.1 catch-up) seen at the mock: structured refusals
finish as `content-filter` on Chat and Responses (#69281), Workers AI replays a tool-call-only message with `""`
content (#69017), sampling options a model's catalog entry rejects are dropped (#69016), Copilot's 408
`user_request_timeout` compacts like a payload too large while a plain 408 is retried (#69149), a string `provider`
setting is no request option (#69248), video jobs with an unknown, failed, expired or cancelled status (#69276), and
the `openai/decisions` entry point (#69211)."""
import json
import time

from parity.image import boot_global
from parity.loop import run_prompt
from parity.registry import scenario
from parity.video import config as video_config

TOOL_REPLY = {"tools": [{"name": "read", "args": {"path": "$PROJECT/hello.txt"}, "id": "call_1"}]}


def _provider(ctx, pid, package, models, **settings):
    return {pid: {"name": pid.title(), "package": f"@opencode/ai/providers/{package}",
                  "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test", **settings},
                  "models": models}}


def _model(**extra):
    return {"name": "Model", "limit": {"context": 100000, "output": 4096}, **extra}


def _chunks(*deltas, finish="stop"):
    out = [{"id": "chatcmpl-r", "choices": [{"index": 0, "delta": d}]} for d in deltas]
    out.append({"id": "chatcmpl-r", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}})
    return out + ["[DONE]"]


def _switch(ctx, sid, provider, model, text, label):
    """Switch the session to `provider/model`, then prompt."""
    ctx.call(f"model.{provider}.{model}", "POST", f"/api/session/{sid}/model",
             {"model": {"providerID": provider, "id": model}})
    ctx.prompt(sid, text, label=label)


def _bodies(ctx, keys):
    """The named top-level keys of each model request's body (absent ones left out)."""
    return [{k: r["body"][k] for k in keys if isinstance(r["body"], dict) and k in r["body"]}
            for r in ctx.mock.main_requests()]


@scenario("ai251", hold_for_title=0)
def ai251_chat_refusal(ctx):
    """Chat Completions streams a structured refusal (`delta.refusal`) and finishes with `stop`: the text is kept and
    the step fails as `content-filter` (raw `refusal`), so the next request leaves it out. A refusal cut at the output
    limit keeps `length`: it is replayed as assistant content with the output-limit notice."""
    run_prompt(ctx, [
        {"raw": _chunks({"role": "assistant", "refusal": "I can't"}, {"refusal": " help with that."})},
        {"raw": _chunks({"role": "assistant", "refusal": "No."}, finish="length")},
        {"text": "Fine."},
    ], after=lambda ctx, sid: (ctx.prompt(sid, "please?", label="session.prompt.second"),
                               ctx.prompt(sid, "ok", label="session.prompt.third")))


@scenario("ai251")
def ai251_responses_refusal(ctx):
    """The OpenAI Responses API streams a refusal content part (`response.refusal.delta`/`.done`, a `refusal` part in
    the finished item): the text is kept and the step fails as `content-filter` (raw `refusal`); the next request's
    `input` leaves it out."""
    cfg = {"model": "mockr/m1", "providers": _provider(ctx, "mockr", "openai", {"m1": _model()})}
    run_prompt(ctx, [{"refusal": ["I can't", " help with that."]}, {"text": "Fine."}], config_extra=cfg,
               after=lambda ctx, sid: ctx.prompt(sid, "please?", label="session.prompt.second"))
    ctx.rec("llm.input", _bodies(ctx, ("input",)))


@scenario("ai251", hold_for_title=0)
def ai251_workers_tool_replay(ctx):
    """A Cloudflare Workers AI model calls the read tool with no text: the next request replays the tool-call-only
    assistant message with `content: ""` (Workers AI rejects `null`); an OpenAI-compatible model keeps `null`."""
    cfg = {"model": "workers/@cf/meta/model", "providers": {
        **_provider(ctx, "workers", "cloudflare-workers-ai", {"@cf/meta/model": _model()}),
        **_provider(ctx, "plain", "openai-compatible", {"m1": _model()}),
    }}
    run_prompt(ctx, [TOOL_REPLY, {"text": "It says hi."}, dict(TOOL_REPLY, tools=[dict(TOOL_REPLY["tools"][0], id="call_2")]),
                     {"text": "Still hi."}],
               text="what is in hello.txt?", files={"hello.txt": "hi there\n"}, config_extra=cfg,
               after=lambda ctx, sid: _switch(ctx, sid, "plain", "m1", "again", "session.prompt.plain"))


SAMPLING_PLUGIN = """import { Plugin } from "@opencode/plugin"

export default Plugin.define({
  id: "fixture.sampling",
  setup: async (ctx) => {
    await ctx.session.hook("context", (event) => {
      event.options.temperature = 0.3
      event.options.topP = 0.9
      event.options.topK = 5
    })
  },
})
"""


@scenario("ai251", hold_for_title=0)
def ai251_temperature_dropped(ctx):
    """A plugin sets `temperature`, `topP` and `topK` on every request. A model whose config says
    `capabilities.temperature: false` gets no `temperature` (the rest stay); a model that doesn't say keeps it."""
    from parity.plugins import BUN
    ctx.env_extra["OCD_BUN_PATH"] = BUN
    cfg = {"model": "mock/cold", "plugins": ["./plugins/sampling"], "providers": _provider(ctx, "mock", "openai-compatible", {
        "cold": _model(capabilities={"temperature": False}),
        "warm": _model(),
    })}
    ctx.set_script([{"text": "Cold."}, {"text": "Warm."}])
    ctx.make_project(files={"plugins/sampling/index.ts": SAMPLING_PLUGIN}, config_extra=cfg)
    ctx.start()
    ctx.call("plugins", "GET", f"/api/plugin?directory={ctx.project}", record=False)
    time.sleep(3)
    sid = ctx.create_session()
    ctx.prompt(sid, "hello")
    _switch(ctx, sid, "mock", "warm", "again", "session.prompt.warm")
    ctx.rec("llm.sampling", _bodies(ctx, ("model", "temperature", "top_p", "top_k", "max_tokens")))


@scenario("ai251", hold_for_title=0, timeout=240)
def ai251_copilot_request_timeout(ctx):
    """A 408 with Copilot's `user_request_timeout` code ("use a smaller request size") before any output: the
    session compacts as for a payload too large and the turn continues; a plain 408 `Request Timeout` is retried
    as is."""
    timeout = "Timed out reading request body. Try again, or use a smaller request size."
    run_prompt(ctx, [
        {"text": "First."},
        {"status": 408, "body": {"error": {"message": timeout, "code": "user_request_timeout"}}},
        {"text": "## Objective\n- Earlier work."},
        {"text": "After compaction."},
        {"status": 408, "body": {"error": {"message": "Request Timeout"}}},
        {"text": "After the retry."},
    ], before=lambda ctx, sid: ctx.prompt(sid, "warm up", label="session.prompt.first"),
        after=lambda ctx, sid: ctx.prompt(sid, "and now", label="session.prompt.third", timeout=90))


@scenario("ai251", hold_for_title=0)
def ai251_provider_setting(ctx):
    """A provider's string `provider` setting names the OpenAI-compatible host and never reaches the request body;
    an object value, OpenRouter's routing preferences, still goes out as `provider`."""
    cfg = {"model": "named/m1", "providers": {
        **_provider(ctx, "named", "openai-compatible", {"m1": _model()}, provider="console-local"),
        **_provider(ctx, "routed", "openrouter", {"m1": _model()}, provider={"order": ["fast"]}),
    }}
    run_prompt(ctx, [{"text": "Named."}, {"text": "Routed."}], config_extra=cfg,
               after=lambda ctx, sid: _switch(ctx, sid, "routed", "m1", "again", "session.prompt.routed"))
    ctx.rec("llm.provider", _bodies(ctx, ("model", "provider")))


def _video_jobs(ctx, statuses):
    """Each submission gets `req_<n>`, whose status read answers `statuses[n - 1]`."""
    count = {"n": 0}

    def submit(body):
        count["n"] += 1
        n = count["n"]
        ctx.mock.routes[f"/v1/videos/req_{n}"] = (200, statuses[n - 1])
        return 200, {"request_id": f"req_{n}"}

    ctx.mock.post_routes["/v1/videos/generations"] = submit


@scenario("ai251", hold_for_title=0, timeout=240)
def ai251_video_job_outcomes(ctx):
    """POST /generate/video, then the job as the server's poll leaves it, for an xAI job that reports an unknown
    status (fails at once with the provider package's message), a failure with and without a code, and an expired
    job."""
    statuses = [
        {"status": "warming_up"},
        {"status": "failed", "error": {"code": "invalid_argument", "message": "Prompt cannot be empty."}},
        {"status": "failed"},
        {"status": "expired"},
    ]
    _video_jobs(ctx, statuses)
    boot_global(ctx, video_config(ctx.mock.port))
    url = "/api/experimental/generate/video"
    ids = []
    for i, status in enumerate(statuses):
        _, created = ctx.call(f"video.create.{i}", "POST", url,
                              {"model": {"providerID": "vids", "id": "director"}, "prompt": f"clip {i}"})
        ids.append(created.get("data", {}).get("id") if isinstance(created, dict) else None)
    for i, vid in enumerate(ids):
        if not vid:
            continue
        deadline = time.time() + 60
        while time.time() < deadline:
            _, _, data = ctx.server.request("GET", f"{url}/{vid}", headers={"x-opencode-directory": ctx.project})
            if isinstance(data, dict) and data.get("data", {}).get("status") != "running":
                break
            time.sleep(0.5)
        ctx.call(f"video.get.{statuses[i].get('status')}.{i}", "GET", f"{url}/{vid}")
    # The server polls each job on its own clock, between and after the submissions: the distinct requests, sorted.
    wire = {json.dumps({"method": r["kind"], "path": r["path"], "body": r["body"]}, sort_keys=True)
            for r in ctx.mock.requests if "/videos" in r["path"]}
    ctx.rec("video.wire", [json.loads(w) for w in sorted(wire)])


@scenario("ai251", hold_for_title=0)
def ai251_openai_decisions(ctx):
    """POST /generate/decisions with a model of the new `openai/decisions` entry point: OpenAI's `/decisions` with
    the provider's key, organization and query parameters (2.4.6 couldn't load the package)."""
    port = ctx.mock.port
    cfg = {"model": "oai/luna", "providers": {"oai": {
        "name": "OAI", "package": "@opencode/ai/providers/openai/decisions",
        "settings": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "test", "organization": "org-1",
                     "queryParams": {"v": "2"}},
        "models": {"luna": {"name": "Luna", "type": "decision"}}}}}
    ctx.mock.media = [{"json": {"model": "luna-1", "answers": [
        {"type": "choice", "name": "department", "choice": "technical",
         "probabilities": [{"value": "billing", "probability": 0.3}, {"value": "technical", "probability": 0.7}],
         "confidence": 0.7}], "usage": {"input_tokens": 10, "output_tokens": 1, "total_tokens": 11}}}]
    boot_global(ctx, cfg)
    department = {"name": "department", "type": "choice", "instructions": "Which team?",
                  "choices": [{"value": "billing", "description": "Payments"}, {"value": "technical"}]}
    ctx.call("decisions.openai", "POST", "/api/experimental/generate/decisions",
             {"model": {"providerID": "oai", "id": "luna"}, "input": [{"type": "text", "text": "The app crashes."}],
              "questions": [department]})
    out = []
    for r in ctx.mock.media_requests():
        hdr = {k.lower(): v for k, v in r["headers"].items()
               if k.lower() in ("content-type", "authorization", "openai-organization")}
        body = r["body"]
        try:
            body = json.loads(body)
        except (TypeError, ValueError):
            pass
        out.append({"path": r["path"], "headers": hdr, "body": body})
    ctx.rec("media", out)
