"""opencode 2.6.4's media (batch S6 of the 2.6.4 catch-up) seen at the mock: Google image models on the Interactions
API (a background interaction polled to its result, #69944), DeepInfra's image edits (#69444), Meta Muse Video 2
(#71956) and audio read by the read tool on an OpenAI Responses route (#70157).

Compared against the official 2.6.4 binary, on the mock provider only."""
import base64

from parity.image import boot_global, config as image_config
from parity.loop import run_prompt
from parity.mock import PIXEL
from parity.registry import scenario
from parity.video import MP4, wait_job

IMAGE = "/api/experimental/generate/image"
VIDEO = "/api/experimental/generate/video"
MP3 = b"ID3\x04\x00\x00\x00\x00\x00\x00" + bytes([0xFF, 0xFB, 0x90, 0x64]) + bytes(64)


def _record(ctx, label, marker):
    """The requests whose path holds `marker`, in order, each once (polls repeat on the server's clock)."""
    out = []
    for r in ctx.mock.requests:
        if marker not in r["path"]:
            continue
        hdr = {k.lower(): v for k, v in r["headers"].items()
               if k.lower() in ("content-type", "authorization", "x-goog-api-key")}
        item = {"path": r["path"], "headers": hdr, "body": r["body"]}
        if item not in out:
            out.append(item)
    ctx.rec(label, out)


def _interactions(ctx):
    """`POST /v1beta/interactions` answers a job per prompt; each job's `GET` answers its finished interaction."""
    jobs = {"a red square": "int_ok", "a blocked thing": "int_blocked", "a failed thing": "int_failed",
            "a quiet thing": "int_text"}

    def submit(body):
        text = next((i.get("text") for i in body.get("input", []) if i.get("type") == "text"), "")
        return 200, {"id": jobs.get(text, "int_other"), "status": "in_progress", "object": "interaction"}

    ctx.mock.post_routes["/v1beta/interactions"] = submit
    usage = {"total_input_tokens": 14, "total_cached_tokens": 2, "total_output_tokens": 1120,
             "total_thought_tokens": 154, "total_tokens": 1288}
    ctx.mock.routes["/v1beta/interactions/int_ok"] = (200, {
        "id": "int_ok", "status": "completed", "model": "paper-volcano-eap", "usage": usage,
        "steps": [{"type": "thought", "content": [{"type": "image", "mime_type": "image/png", "data": PIXEL}]},
                  {"type": "model_output", "content": [{"type": "text", "text": "Two layers."},
                                                       {"type": "image", "mime_type": "image/png", "data": PIXEL},
                                                       {"type": "image", "mime_type": "image/png", "data": PIXEL}]}]})
    ctx.mock.routes["/v1beta/interactions/int_blocked"] = (200, {
        "id": "int_blocked", "status": "completed", "steps": [],
        "errors": [{"code": "PROHIBITED_CONTENT", "message": "No."}]})
    ctx.mock.routes["/v1beta/interactions/int_failed"] = (200, {
        "id": "int_failed", "status": "failed", "errors": [{"code": "type.googleapis.com/INVALID_ARGUMENT",
                                                            "message": "transparent requires image/png."}]})
    ctx.mock.routes["/v1beta/interactions/int_text"] = (200, {
        "id": "int_text", "status": "completed",
        "steps": [{"type": "model_output", "content": [{"type": "text", "text": "I cannot draw that."}]}]})


@scenario("media264", hold_for_title=0, timeout=240)
def media264_interactions_images(ctx):
    """`POST /generate/image` on a Google image model of the `interactions-images` package: the background
    interaction's body (`background`, `store`, `response_format` with `0.5K` as `512`), its polls, the images of
    `model_output` steps only, usage with thinking in the output, and the interaction's metadata; a withheld result,
    a failed interaction, a text-only answer, and `n: 2` refused before sending."""
    _interactions(ctx)
    cfg = image_config(ctx.mock.port)
    cfg["providers"]["gimg"] = {
        "name": "Google Images", "package": "@opencode/ai/providers/google/interactions-images",
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1beta", "apiKey": "test"},
        "models": {"paper-volcano-eap": {"name": "Paper Volcano", "type": "image"}}}
    boot_global(ctx, cfg)
    model = {"providerID": "gimg", "id": "paper-volcano-eap"}
    ctx.call("image.interactions", "POST", IMAGE, {"model": model, "prompt": "a red square", "aspect": "16:9",
                                                   "resolution": "0.5K"})
    ctx.call("image.blocked", "POST", IMAGE, {"model": model, "prompt": "a blocked thing"})
    ctx.call("image.failed", "POST", IMAGE, {"model": model, "prompt": "a failed thing"})
    ctx.call("image.text", "POST", IMAGE, {"model": model, "prompt": "a quiet thing"})
    ctx.call("image.n", "POST", IMAGE, {"model": model, "prompt": "a red square", "n": 2})
    _record(ctx, "interactions.wire", "/interactions")


@scenario("media264", hold_for_title=0)
def media264_deepinfra_images(ctx):
    """`POST /generate/image` on DeepInfra's images entrypoint: a generation, an edit uploading its one image in an
    `image` field under the `/openai` base path, and two images refused before sending."""
    cfg = image_config(ctx.mock.port)
    cfg["providers"]["dinfra"] = {
        "name": "DeepInfra", "package": "@opencode/ai/providers/deepinfra/images",
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test"},
        "models": {"PrunaAI/p-image-Edit": {"name": "P Image Edit", "type": "image"}}}
    boot_global(ctx, cfg)
    model = {"providerID": "dinfra", "id": "PrunaAI/p-image-Edit"}
    png = {"data": PIXEL, "mime": "image/png", "name": "in.png"}
    ctx.call("image.generate", "POST", IMAGE, {"model": model, "prompt": "An astronaut", "aspect": "1:1"})
    ctx.call("image.edit", "POST", IMAGE, {"model": model, "prompt": "Add a hat", "images": [png]})
    ctx.call("image.edit.two", "POST", IMAGE, {"model": model, "prompt": "Add a hat", "images": [png, png]})
    _record(ctx, "deepinfra.wire", "/images/")


def _meta_videos(ctx):
    ctx.mock.post_routes["/v1/videos"] = lambda body: (200, {"type": "video", "id": "video_abc", "object": "video",
                                                             "status": "queued"})
    ctx.mock.routes["/v1/videos/video_abc"] = (200, {
        "id": "video_abc", "model": "muse-video-2.0", "status": "completed", "size": "720x1280", "seconds": "2",
        "completed_at": 1797478488, "usage": {"output_video_seconds": 2, "input_video_seconds": 0, "input_images": 0}})
    ctx.mock.routes["/v1/videos/video_abc/content"] = (200, MP4, {"content-type": "video/mp4"})


@scenario("media264", hold_for_title=0, timeout=240)
def media264_meta_video(ctx):
    """`POST /generate/video` on Meta's videos entrypoint (Muse Video 2): the submit body (the start frame first among
    the reference images, `ratio`), the finished job read and its video downloaded from the `/content` path with the
    API key; an end frame and a silent video refused before sending."""
    _meta_videos(ctx)
    cfg = image_config(ctx.mock.port)
    cfg["providers"]["mvid"] = {
        "name": "Meta Video", "package": "@opencode/ai/providers/meta/videos",
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test"},
        "models": {"muse-video-2.0": {"name": "Muse Video 2", "type": "video"}}}
    boot_global(ctx, cfg)
    model = {"providerID": "mvid", "id": "muse-video-2.0"}
    frame = {"data": PIXEL, "mime": "image/png", "name": "start.png"}
    _, created = ctx.call("video.create", "POST", VIDEO, {"model": model, "prompt": "@Image1 waves", "start": frame,
                                                          "duration": 2, "aspect": "9:16", "resolution": "720p"})
    ctx.call("video.end", "POST", VIDEO, {"model": model, "prompt": "x", "end": frame})
    ctx.call("video.silent", "POST", VIDEO, {"model": model, "prompt": "x", "sound": False})
    vid = created.get("data", {}).get("id") if isinstance(created, dict) else None
    if vid:
        wait_job(ctx, vid)
        _, job = ctx.call("video.get", "GET", f"{VIDEO}/{vid}")
        for blob in (job.get("data", {}).get("blobs", []) if isinstance(job, dict) else []):
            status, ctype, data = ctx.server.request("GET", f"/api/experimental/blob/{blob['id']}/content")
            ctx.rec("blob.content", {"status": status, "content-type": ctype,
                                     "body": base64.b64encode(data if isinstance(data, bytes) else str(data).encode()).decode()})
    _record(ctx, "meta.wire", "/videos")


def _wire(event):
    """`session.created` carries the binary's version; the instructions' hashes follow 2.6.4 prompt texts other
    batches port."""
    return event.get("type") not in ("session.created", "session.instructions.updated")


@scenario("media264")
def media264_responses_audio(ctx):
    """The read tool on an MP3 on an OpenAI Responses model that takes audio: 2.6.4 sends it on as `input_audio`
    (Responses carries audio, not video); the next request's `input` is recorded."""
    cfg = {"model": "oai/gpt-5", "providers": {"oai": {
        "name": "OpenAI", "package": "@opencode/ai/providers/openai",
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test"},
        "models": {"gpt-5": {"name": "GPT-5", "limit": {"context": 100000, "output": 4096},
                             "capabilities": {"input": ["text", "image", "audio", "video"]}}}}}}

    def write(ctx, sid):
        with open(f"{ctx.project}/clip.mp3", "wb") as f:
            f.write(MP3)

    run_prompt(ctx, [{"tools": [{"name": "read", "id": "call_0", "args": {"path": "$PROJECT/clip.mp3"}}]},
                     {"text": "Heard it."}], config_extra=cfg, before=write, events=_wire)
    requests = [r["body"] for r in ctx.mock.main_requests() if isinstance(r["body"], dict)]
    ctx.rec("llm.input", [[i for i in body.get("input", []) if i.get("role") != "developer"
                           and i.get("role") != "system"] for body in requests[1:]])

