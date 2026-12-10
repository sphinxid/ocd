"""opencode 2.4.6 media changes seen at the mock: the read tool returning audio and video (#68388) and sniffing
their containers (#68384), password-protected PDFs replaced by a notice (#68911, #69022), image checks on tool
outputs (#69008), a provider's media-count rejection learned and older media trimmed before a retry, and a 413
compacting like a context overflow (#68824)."""
import base64
import os
import shutil

from parity.loop import run_prompt
from parity.registry import scenario

HERE = os.path.dirname(os.path.abspath(__file__))
PDF_FIXTURES = os.path.join(HERE, "..", "..", "crates", "oc-util", "tests", "fixtures", "pdf")

PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
# A JPEG (SOI, JFIF APP0, EOI); named `.png` its declared type is wrong.
JPEG = bytes([0xFF, 0xD8, 0xFF, 0xE0, 0, 16]) + b"JFIF\x00" + bytes([1, 1, 0, 0, 1, 0, 1, 0, 0, 0xFF, 0xD9])
MP3 = b"ID3\x04\x00\x00\x00\x00\x00\x00" + bytes([0xFF, 0xFB, 0x90, 0x64]) + bytes(64)
WAV = b"RIFF" + bytes([36, 0, 0, 0]) + b"WAVEfmt " + bytes(48)
MP4 = bytes([0, 0, 0, 0x14]) + b"ftypmp42" + bytes([0, 0, 0, 0, 1, 2, 3, 4]) + bytes(32)
WEBM = bytes([0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81, 0x01, 0x42, 0x82, 0x84]) + b"webm" + bytes(32)
MKV = bytes([0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81, 0x01, 0x42, 0x82, 0x88]) + b"matroska" + bytes(32)
AVI = b"RIFF" + bytes([36, 0, 0, 0]) + b"AVI LIST" + bytes(32)


def write(ctx, files):
    for name, data in files.items():
        with open(os.path.join(ctx.project, name), "wb") as f:
            f.write(data)


def google(port):
    """A Gemini model on the generate-content route, served by the mock, taking audio, video and PDFs."""
    return {"model": "gmock/gemini-test", "providers": {"gmock": {
        "name": "Google Mock", "package": "@opencode/ai/providers/google",
        "settings": {"baseURL": f"http://127.0.0.1:{port}/v1beta", "apiKey": "test"},
        "models": {"gemini-test": {"name": "Gemini Test", "limit": {"context": 1000000, "output": 8192},
                                   "capabilities": {"input": ["text", "image", "pdf", "audio", "video"]}}}}}}


def gemini_call(name, args, call_id):
    return {"candidates": [{"content": {"role": "model", "parts": [
        {"functionCall": {"id": call_id, "name": name, "args": args}}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 3, "totalTokenCount": 13}}


def gemini_text(text):
    return {"candidates": [{"content": {"role": "model", "parts": [{"text": text}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 3, "totalTokenCount": 13}}


def reads(names):
    return [{"name": "read", "id": f"call_{i}", "args": {"path": f"$PROJECT/{n}"}} for i, n in enumerate(names)]


MEDIA = {"clip.mp3": MP3, "clip.wav": WAV, "clip.mp4": MP4, "clip.webm": WEBM, "clip.mkv": MKV, "clip.avi": AVI,
         "photo.png": JPEG, "broken.png": b"\x89PNG\r\n\x1a\n" + bytes(range(64)), "shot.png": PNG}


def pdfs(ctx):
    for src, dst in (("user-rc4.pdf", "locked.pdf"), ("owner-aes256.pdf", "owner.pdf"), ("plain.pdf", "plain.pdf")):
        shutil.copyfile(os.path.join(PDF_FIXTURES, src), os.path.join(ctx.project, dst))


@scenario("media246", hold_for_title=0)
def media246_read_audio_video_openai_compatible(ctx):
    """The read tool on audio and video containers, a mislabelled JPEG and a broken PNG, answered on the
    OpenAI-compatible chat route: audio and video (AVI included) read as media and are refused on this route with a
    notice; Matroska (no Gemini type) stays binary; the broken PNG and the truncated JPEG are omitted."""
    names = list(MEDIA)
    run_prompt(ctx, [{"tools": reads(names)}, {"text": "Done."}],
               before=lambda ctx, sid: write(ctx, MEDIA), race_sort=("session.tool.success", "session.tool.failed"))


@scenario("media246", hold_for_title=0)
def media246_read_media_generate_content(ctx):
    """The same reads plus password-protected and plain PDFs on Gemini's generate-content route, where audio, video
    and PDFs are supported: a/v goes out as media, a PDF needing a password becomes upstream's notice."""
    names = list(MEDIA) + ["locked.pdf", "owner.pdf", "plain.pdf"]
    calls = [gemini_call("read", {"path": f"$PROJECT/{n}"}, f"call_{i}") for i, n in enumerate(names)]
    merged = {"candidates": [{"content": {"role": "model", "parts": [
        p for c in calls for p in c["candidates"][0]["content"]["parts"]]}, "finishReason": "STOP"}],
              "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 3, "totalTokenCount": 13}}

    def before(ctx, sid):
        write(ctx, MEDIA)
        pdfs(ctx)

    ctx.set_script([{"match": "contents", "raw": [merged]}, {"match": "contents", "raw": [gemini_text("Done.")]}])
    ctx.make_project(config_extra=google(ctx.mock.port))
    ctx.start()
    sid = ctx.create_session()
    before(ctx, sid)
    ctx.prompt(sid, "hello")
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.record_events(race_sort=("session.tool.success", "session.tool.failed"))
    ctx.record_llm(full=True)


@scenario("media246", hold_for_title=0)
def media246_media_count_limit_then_success(ctx):
    """Three images read; the provider rejects the next request with a media-count 400 ("at most 2 images"). The
    request is resent once with the older images trimmed to the learned window (1) and upstream's removal notice,
    then succeeds."""
    images = {f"shot{i}.png": PNG for i in range(3)}
    run_prompt(ctx, [
        {"tools": reads(list(images))},
        {"status": 400, "body": {"error": {"message": "Invalid request: at most 2 images are allowed per request",
                                           "type": "invalid_request_error"}}},
        {"text": "Seen."},
    ], before=lambda ctx, sid: write(ctx, images), race_sort=("session.tool.success", "session.tool.failed"))


@scenario("media246", hold_for_title=0)
def media246_payload_too_large_compacts(ctx):
    """A 413 "Request Entity Too Large" before any output: the session compacts as for a context overflow and the
    turn continues after the summary; the 413 is not retried as is."""
    run_prompt(ctx, [
        {"text": "First."},
        {"status": 413, "body": {"error": {"message": "Request Entity Too Large", "type": "invalid_request_error"}}},
        {"text": "<summary>Earlier work.</summary>"},
        {"text": "After compaction."},
    ], before=lambda ctx, sid: ctx.prompt(sid, "warm up", label="session.prompt.first"))
