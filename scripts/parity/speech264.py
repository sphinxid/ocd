"""opencode 2.6.4's speech and transcription routes (batch S7 of the 2.6.4 catch-up) seen at the mock:
`POST /generate/speech` streaming a speech model's audio back with the format's media type, and
`POST /generate/transcription` on a dedicated transcription model (a catalog protocol package, Deepgram) or an
audio-capable chat model, with the requests each refuses before sending.

Compared against the official 2.6.4 binary, on the mock provider only."""
import base64
import json
import urllib.error
import urllib.request

from parity.image import boot_global, config as image_config
from parity.registry import scenario

SPEECH = "/api/experimental/generate/speech"
TRANSCRIPTION = "/api/experimental/generate/transcription"
WAV = base64.b64encode(bytes([0x52, 0x49, 0x46, 0x46, 0x24, 0, 0, 0, 0x57, 0x41, 0x56, 0x45])).decode()
MP3 = base64.b64encode(b"ID3\x04\x00\x00\x00\x00\x00\x00\xff\xfb\x90\x64" + bytes(16)).decode()


def _sse(events):
    return base64.b64encode("".join(f"data: {json.dumps(e)}\n\n" for e in events).encode()).decode()


def _form(text):
    """A multipart body as its parts in order (name, file name and type, value; a file's bytes as their length), so
    each side's own boundary drops out."""
    first = text.split("\r\n", 1)[0]
    if not first.startswith("--"):
        return text
    parts = []
    for part in text.split(first)[1:]:
        if part.startswith("--"):
            break
        head, _, value = part.strip("\r\n").partition("\r\n\r\n")
        item = {}
        for line in head.split("\r\n"):
            key, _, rest = line.partition(":")
            if key.lower() == "content-disposition":
                for attr in rest.split(";")[1:]:
                    k, _, v = attr.strip().partition("=")
                    item[k] = v.strip('"')
            elif key.lower() == "content-type":
                item["type"] = rest.strip()
        item["value"] = f"<{len(value.encode('utf-8', 'replace'))} bytes>" if "filename" in item else value
        parts.append(item)
    return parts


def _record(ctx, label, markers):
    out = []
    for r in ctx.mock.media_requests():
        if not any(m in r["path"] for m in markers):
            continue
        hdr = {k.lower(): v for k, v in r["headers"].items() if k.lower() in ("authorization", "xi-api-key")}
        ctype = next((v for k, v in r["headers"].items() if k.lower() == "content-type"), "")
        body = r["body"]
        if ctype.startswith("multipart/form-data"):
            body, ctype = _form(body), "multipart/form-data"
        else:
            try:
                body = json.loads(body)
            except Exception:
                pass
        out.append({"path": r["path"], "content-type": ctype, "headers": hdr, "body": body})
    ctx.rec(label, out)


def _speak(ctx, label, body):
    """`POST /generate/speech` read whole: status, media type, `cache-control` and the audio (an error as JSON)."""
    req = urllib.request.Request(ctx.server.url + SPEECH, data=json.dumps(body).encode(), method="POST")
    req.add_header("authorization", ctx.server.auth)
    req.add_header("content-type", "application/json")
    req.add_header("x-opencode-directory", ctx.project)
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            status, headers, data = resp.status, resp.headers, resp.read()
    except urllib.error.HTTPError as e:
        status, headers, data = e.code, e.headers, e.read()
    out = {"status": status, "content-type": (headers.get("content-type") or "").split(";")[0],
           "cache-control": headers.get("cache-control")}
    if status == 200:
        out["audio"] = base64.b64encode(data).decode()
    else:
        out["body"] = json.loads(data) if data else None
    ctx.rec(label, out)


def _config(ctx):
    base = f"http://127.0.0.1:{ctx.mock.port}"
    cfg = image_config(ctx.mock.port)
    cfg["providers"].update({
        "speak": {"name": "Speak", "package": "@opencode/ai/providers/openai/speech",
                  "settings": {"baseURL": f"{base}/v1", "apiKey": "test"},
                  "models": {"gpt-4o-mini-tts": {"name": "Mini TTS", "type": "speech"},
                             "tts-1": {"name": "TTS 1", "type": "speech"}}},
        "xspeak": {"name": "xAI Speak", "package": "@opencode/ai/providers/xai/speech",
                   "settings": {"baseURL": f"{base}/v1", "apiKey": "test"},
                   "models": {"grok-tts": {"name": "Grok TTS", "type": "speech"}}},
        "listen": {"name": "Listen", "settings": {"apiKey": "test"},
                   "models": {
                       # A catalog names the transcription protocol and the host's URL rather than a package.
                       "jeff-asr": {"name": "Jeff", "type": "transcription",
                                    "package": "@opencode/ai/protocols/openai-transcription",
                                    "settings": {"baseURL": f"{base}/v1"}},
                       "green-s": {"name": "Green", "type": "transcription",
                                   "package": "@opencode/ai/protocols/deepgram-transcription",
                                   "settings": {"baseURL": f"{base}/green"}}}},
        "dgram": {"name": "Deepgram", "package": "@opencode/ai/providers/deepgram/transcriptions",
                  "settings": {"baseURL": base, "apiKey": "test"},
                  "models": {"nova-3": {"name": "Nova 3", "type": "transcription"}}},
        "lalm": {"name": "LALM", "package": "@opencode/ai/providers/openai-compatible",
                 "settings": {"baseURL": f"{base}/v1", "apiKey": "test"},
                 "models": {"chat-audio": {"name": "Chat Audio", "limit": {"context": 100000, "output": 4096},
                                           "capabilities": {"input": ["text", "audio"], "output": ["text"]}}}},
    })
    return cfg


@scenario("speech264", hold_for_title=0)
def speech264_speech(ctx):
    """`POST /generate/speech`: an OpenAI speech model streamed over SSE (mp3 and pcm, the bodies sent), a model
    without streaming answering its bytes, xAI's `/tts`, a voice the provider refuses (before any audio), `language`
    on OpenAI refused before sending, an unknown model and a chat model."""
    ctx.mock.media = [
        {"match": '"voice":"missing"', "status": 404,
         "json": {"error": {"code": "voice_not_found", "message": "Voice not found"}}},
        {"match": '"response_format":"pcm"', "content_type": "text/event-stream", "bytes": _sse([
            {"type": "speech.audio.delta", "audio": "AQI="}, {"type": "speech.audio.done",
                                                             "usage": {"input_tokens": 5, "output_tokens": 8}}])},
        {"match": '"stream_format":"sse"', "content_type": "text/event-stream", "bytes": _sse([
            {"type": "speech.audio.delta", "audio": "SUQz"}, {"type": "speech.audio.delta", "audio": "BAU="},
            {"type": "speech.audio.done", "usage": {"characters": 13}}])},
        {"match": '"tts-1"', "content_type": "audio/mpeg", "bytes": MP3},
        {"match": '"voice_id"', "content_type": "audio/wav", "bytes": base64.b64encode(b"RIFF").decode()},
    ]
    boot_global(ctx, _config(ctx))
    mini = {"providerID": "speak", "id": "gpt-4o-mini-tts"}
    _speak(ctx, "speech.sse", {"model": mini, "text": "Hola [laughs]", "voice": "coral", "speed": 1.1,
                               "instructions": "Warm."})
    _speak(ctx, "speech.pcm", {"model": mini, "text": "Hi", "voice": "coral", "format": "pcm"})
    _speak(ctx, "speech.bytes", {"model": {"providerID": "speak", "id": "tts-1"}, "text": "Hi", "voice": "alloy"})
    _speak(ctx, "speech.xai", {"model": {"providerID": "xspeak", "id": "grok-tts"}, "text": "Hi", "voice": "rex",
                               "format": "wav", "speed": 1.2})
    _speak(ctx, "speech.refused", {"model": mini, "text": "Hi", "voice": "missing"})
    _speak(ctx, "speech.language", {"model": mini, "text": "Hi", "language": "en"})
    _speak(ctx, "speech.unknown", {"model": {"providerID": "speak", "id": "nope"}, "text": "Hi"})
    _speak(ctx, "speech.chat", {"model": {"providerID": "lalm", "id": "chat-audio"}, "text": "Hi"})
    _speak(ctx, "speech.empty", {"model": mini, "text": ""})
    _record(ctx, "speech.wire", ["/audio/speech", "/tts"])


@scenario("speech264", hold_for_title=0)
def speech264_transcription(ctx):
    """`POST /generate/transcription` on a model whose catalog package names the OpenAI transcription protocol
    (language and prompt; word and segment times only when asked), Deepgram's `/v1/listen` with word times, a
    protocol without an entrypoint refused, and audio checks before any request."""
    ctx.mock.media = [
        {"match": "verbose_json", "json": {
            "task": "transcribe", "text": "Spin the wheel.", "language": "en", "duration": 1.2,
            "words": [{"word": "Spin", "start": 0.1, "end": 0.35}, {"word": "the", "start": 0.35, "end": 0.5},
                      {"word": "wheel.", "start": 0.5, "end": 0.9}],
            "segments": [{"id": 0, "seek": 0, "text": " Spin the wheel.", "start": 0.1, "end": 0.9}]}},
        {"match": "verbose_json", "json": {
            "task": "transcribe", "text": "Spin the wheel.", "language": "en", "duration": 1.2,
            "segments": [{"id": 0, "seek": 0, "text": " Spin the wheel.", "start": 0.1, "end": 0.9}]}},
        {"match": 'name="model"', "json": {
            "text": "Spin the wheel.", "language": "EN", "duration": 1.2,
            "usage": {"type": "tokens", "input_tokens": 14, "output_tokens": 5, "total_tokens": 19}}},
        {"match": "RIFF", "json": {
            "metadata": {"request_id": "dg_1", "duration": 1.5},
            "results": {"channels": [{"detected_language": "en", "alternatives": [{
                "transcript": "Spin the wheel.", "confidence": 0.98,
                "words": [{"word": "spin", "punctuated_word": "Spin", "start": 0.1, "end": 0.3, "confidence": 0.9},
                          {"word": "the", "punctuated_word": "the", "start": 0.3, "end": 0.45, "confidence": 0.9},
                          {"word": "wheel", "punctuated_word": "wheel.", "start": 0.45, "end": 0.9,
                           "confidence": 0.9}]}]}]}}},
    ]
    boot_global(ctx, _config(ctx))
    audio = {"data": WAV, "mime": "audio/wav"}
    jeff = {"providerID": "listen", "id": "jeff-asr"}
    ctx.call("transcription.plain", "POST", TRANSCRIPTION, {"model": jeff, "audio": audio, "language": "en",
                                                            "prompt": "OpenCode"})
    ctx.call("transcription.words", "POST", TRANSCRIPTION, {"model": jeff, "audio": audio, "timestamps": "word"})
    ctx.call("transcription.segments", "POST", TRANSCRIPTION, {"model": jeff, "audio": audio,
                                                               "timestamps": "segment"})
    ctx.call("transcription.deepgram", "POST", TRANSCRIPTION, {"model": {"providerID": "dgram", "id": "nova-3"},
                                                               "audio": audio, "timestamps": "word"})
    ctx.call("transcription.protocol", "POST", TRANSCRIPTION, {"model": {"providerID": "listen", "id": "green-s"},
                                                               "audio": audio})
    ctx.call("transcription.images", "POST", TRANSCRIPTION, {"model": jeff, "audio": audio,
                                                             "images": [{"data": WAV, "mime": "image/png"}]})
    ctx.call("transcription.empty", "POST", TRANSCRIPTION, {"model": jeff, "audio": {"data": "", "mime": "audio/wav"}})
    ctx.call("transcription.mime", "POST", TRANSCRIPTION, {"model": jeff, "audio": {"data": WAV, "mime": "text/plain"}})
    ctx.call("transcription.unknown", "POST", TRANSCRIPTION, {"model": {"providerID": "listen", "id": "nope"},
                                                              "audio": audio})
    ctx.call("transcription.speech", "POST", TRANSCRIPTION, {"model": {"providerID": "speak", "id": "tts-1"},
                                                             "audio": audio})
    _record(ctx, "transcription.wire", ["/audio/transcriptions", "/listen", "/green"])


@scenario("speech264", hold_for_title=0)
def speech264_chat_transcription(ctx):
    """`POST /generate/transcription` on an audio-capable chat model: the verbatim-transcription system prompt with
    the language, the context and the audio between its markers, the answer's text and tokens; timestamps refused
    before any request."""
    boot_global(ctx, _config(ctx))
    ctx.set_script([{"text": "Spin the wheel."}])
    model = {"providerID": "lalm", "id": "chat-audio"}
    audio = {"data": WAV, "mime": "audio/wav"}
    ctx.call("chat.transcription", "POST", TRANSCRIPTION, {"model": model, "audio": audio, "language": " en ",
                                                           "prompt": " Names: OpenCode "})
    ctx.call("chat.timestamps", "POST", TRANSCRIPTION, {"model": model, "audio": audio, "timestamps": "word"})
    ctx.rec("chat.messages", [r["body"].get("messages") for r in ctx.mock.main_requests()
                              if isinstance(r["body"], dict)])
