"""opencode 2.6.4's server, PTY and plugin changes (batch S15 of the 2.6.4 catch-up): weak ETags with `no-cache`, the
merged `Vary` and 304s on the eight catalog reads (`HEAD` too), CORS exposing `etag` and `vary`, `Connection:
keep-alive` with `Keep-Alive: timeout=60` (HTTP/1.0 closed), the event stream gzipped only when gzip is asked for by
name, `job.cancel` with `quiet`, OAuth and command status without the integration lookup first (#70997),
`session.generate` with files and skills, and `plugin.gui` serving a local plugin's Psychoscript `plugin.toml`.

Compared against the official 2.6.4 binary. ETags are compared by whether they are the weak digest of the bytes sent
(the catalogs' contents are compared in their own groups); `Date` is never recorded. No scenario turns on
`machines`."""
import base64
import hashlib
import http.client
import json
import socket
import time
import urllib.parse
import zlib

from parity.plugins import BUN
from parity.registry import scenario

CATALOG = ["/api/config", "/api/config/shell", "/api/model", "/api/provider", "/api/agent", "/api/skill",
           "/api/project", "/api/location"]
HEADERS = ("content-type", "content-encoding", "cache-control", "vary", "access-control-allow-origin",
           "access-control-expose-headers", "access-control-allow-headers", "connection", "keep-alive",
           "transfer-encoding", "x-accel-buffering")


def _request(ctx, method, path, headers=None, auth=True):
    u = urllib.parse.urlparse(ctx.server_url)
    conn = http.client.HTTPConnection(u.hostname, u.port, timeout=60)
    sent = {"x-opencode-directory": ctx.project, **(headers or {})}
    if auth:
        sent["authorization"] = ctx.server.auth
    conn.request(method, path, headers=sent)
    resp = conn.getresponse()
    body = resp.read()
    out = {"status": resp.status, "headers": {k: resp.getheader(k) for k in HEADERS if resp.getheader(k) is not None},
           "etag": resp.getheader("etag"), "content-length": resp.getheader("content-length")}
    conn.close()
    return out, body


def _weak(data):
    return 'W/"' + base64.urlsafe_b64encode(hashlib.sha256(data).digest()).decode().rstrip("=") + '"'


def _record(ctx, label, out, body):
    encoding = out["headers"].get("content-encoding")
    decoded = zlib.decompress(body, 16 + zlib.MAX_WBITS) if encoding == "gzip" and body else body
    etag = out["etag"]
    if etag is None:
        etag_of = None
    elif decoded and etag == _weak(decoded):
        etag_of = "weak digest of the decoded bytes"
    elif not body:
        etag_of = "weak digest" if etag.startswith('W/"') and len(etag) == 47 else etag
    else:
        etag_of = "other"
    # Lengths are not compared: the catalogs' contents are another group's.
    ctx.rec(label, {"status": out["status"], "headers": out["headers"], "etag": etag_of,
                    "content-length": out["content-length"] is not None, "body": bool(body)})


def _boot(ctx, **kw):
    ctx.set_script(kw.pop("script", []))
    ctx.make_project(**kw)
    ctx.start()
    ctx.booted()


@scenario("server264")
def server264_catalog_etags(ctx):
    """The eight catalog reads: a weak ETag of the bytes sent (before compression), `no-cache`, `Vary: Accept-Encoding,
    Authorization, X-OpenCode-Directory, Origin`, CORS's exposed headers and the keep-alive headers; plain, gzip and
    cross-origin; `HEAD`; reads that get none (other routes, failures, no password) and a preflight asking for
    `If-None-Match`."""
    _boot(ctx)
    for path in CATALOG:
        for encoding in [None, "gzip"]:
            out, body = _request(ctx, "GET", path, {"accept-encoding": encoding} if encoding else {})
            _record(ctx, f"GET {path} [{encoding}]", out, body)
        out, body = _request(ctx, "HEAD", path)
        _record(ctx, f"HEAD {path}", out, body)
    out, body = _request(ctx, "GET", "/api/config", {"origin": "http://localhost:3001"})
    _record(ctx, "GET /api/config [origin]", out, body)
    for path in ["/api/session", "/api/agent/build", "/api/agent/missing", "/api/plugin",
                 "/api/command", "/api/model?directory=/nonexistent-parity"]:
        out, body = _request(ctx, "GET", path)
        _record(ctx, f"GET {path}", out, body)
    out, body = _request(ctx, "GET", "/api/config", auth=False)
    _record(ctx, "GET /api/config [no password]", out, body)
    out, body = _request(ctx, "OPTIONS", "/api/config", {"origin": "http://localhost:3001",
                                                         "access-control-request-method": "GET",
                                                         "access-control-request-headers": "if-none-match"}, auth=False)
    _record(ctx, "OPTIONS /api/config", out, body)


@scenario("server264")
def server264_revalidate(ctx):
    """`If-None-Match` on catalog reads: the tag as sent, without `W/`, lowercase `w/`, in a list, `*` and with gzip
    asked for get a bodiless 304 with the validators; another tag, a 200. `HEAD` revalidates too; a non-catalog
    route ignores the header."""
    _boot(ctx)
    for path in ["/api/config", "/api/project", "/api/agent"]:
        first, _ = _request(ctx, "GET", path)
        tag = first["etag"] or 'W/""'
        strong = tag[2:]
        for kind, value, extra in [("same", tag, {}), ("strong", strong, {}), ("lower", "w/" + strong, {}),
                                   ("list", f'"nope", {tag}', {}), ("star", "*", {}),
                                   ("gzip", tag, {"accept-encoding": "gzip"}), ("other", 'W/"nope"', {}),
                                   ("empty", "", {})]:
            out, body = _request(ctx, "GET", path, {"if-none-match": value, **extra})
            _record(ctx, f"{path} if-none-match {kind}", out, body)
        out, body = _request(ctx, "HEAD", path, {"if-none-match": tag})
        _record(ctx, f"HEAD {path} if-none-match same", out, body)
    out, body = _request(ctx, "GET", "/api/session", {"if-none-match": "*"})
    _record(ctx, "/api/session if-none-match star", out, body)


def _event_stream(ctx, encoding):
    u = urllib.parse.urlparse(ctx.server_url)
    conn = http.client.HTTPConnection(u.hostname, u.port, timeout=10)
    headers = {"authorization": ctx.server.auth}
    if encoding is not None:
        headers["accept-encoding"] = encoding
    conn.request("GET", "/api/event", headers=headers)
    resp = conn.getresponse()
    out = {"status": resp.status, "headers": {k: resp.getheader(k) for k in HEADERS if resp.getheader(k) is not None},
           "content-length": resp.getheader("content-length")}
    gz = out["headers"].get("content-encoding") == "gzip"
    inflate = zlib.decompressobj(16 + zlib.MAX_WBITS) if gz else None
    text = ""
    deadline = time.time() + 10
    # The first event arrives whole as soon as it is written: the gzip stream is flushed per chunk.
    while "\n\n" not in text and time.time() < deadline:
        chunk = resp.read1(65536) if hasattr(resp, "read1") else resp.read(1)
        if not chunk:
            break
        text += (inflate.decompress(chunk) if gz else chunk).decode(errors="replace")
    conn.close()
    first = text.split("\n\n", 1)[0]
    try:
        kind = json.loads(first.removeprefix("data: "))["type"]
    except (ValueError, KeyError, TypeError):
        kind = first[:80]
    return {**out, "first": kind}


@scenario("server264")
def server264_event_stream(ctx):
    """`GET /api/event`: gzip only when `Accept-Encoding` names it with a non-zero weight (any case), never for `*`,
    `x-gzip`, `br` or `gzip;q=0`; `Vary: Accept-Encoding` either way; no content length; the first event readable at
    once."""
    _boot(ctx)
    for encoding in [None, "br", "gzip", "GZIP;q=0.5", "br, gzip", "gzip;q=0", "*", "x-gzip", "gzip;level=1",
                     "deflate"]:
        ctx.rec(f"event [{encoding}]", _event_stream(ctx, encoding))


def _raw(ctx, requests, linger=1.0):
    """Sends each request on one connection in turn and answers the status line and connection headers of each
    response, then whether the server closed the connection."""
    u = urllib.parse.urlparse(ctx.server_url)
    sock = socket.create_connection((u.hostname, u.port), timeout=10)
    out = []
    buf = b""
    closed = False
    for request in requests:
        try:
            sock.sendall(request.encode())
        except OSError:
            out.append("send failed")
            closed = True
            break
        deadline = time.time() + 10
        while time.time() < deadline:
            head, sep, rest = buf.partition(b"\r\n\r\n")
            if sep:
                lines = head.decode(errors="replace").split("\r\n")
                fields = {k.strip().lower(): v.strip() for k, _, v in (line.partition(":") for line in lines[1:])}
                length = int(fields.get("content-length", "0"))
                if len(rest) >= length:
                    # Without the protocol: Bun answers an HTTP/1.0 request with an HTTP/1.1 status line, hyper (ocd)
                    # with an HTTP/1.0 one, which an HTTP/1.0 client reads the same.
                    out.append({"status": lines[0].split(" ", 1)[-1], "connection": fields.get("connection"),
                                "keep-alive": fields.get("keep-alive")})
                    buf = rest[length:]
                    break
            try:
                chunk = sock.recv(65536)
            except socket.timeout:
                chunk = b""
            if not chunk:
                closed = True
                break
            buf += chunk
        if closed:
            break
    if not closed:
        sock.settimeout(linger)
        try:
            closed = sock.recv(1) == b""
        except socket.timeout:
            closed = False
        except OSError:
            closed = True
    sock.close()
    return {"responses": out, "closed": closed}


@scenario("server264")
def server264_keep_alive(ctx):
    """Connections: two HTTP/1.1 requests on one connection, each told `keep-alive` with `timeout=60`, the connection
    left open; `Connection: close` honoured; HTTP/1.0 answered `close` and closed, keep-alive asked or not."""
    _boot(ctx)
    auth = ctx.server.auth
    get = lambda version, extra="": (f"GET /api/project HTTP/{version}\r\nHost: localhost\r\n"  # noqa: E731
                                     f"Authorization: {auth}\r\n{extra}\r\n")
    ctx.rec("http/1.1 twice", _raw(ctx, [get("1.1"), get("1.1")]))
    ctx.rec("http/1.1 close", _raw(ctx, [get("1.1", "Connection: close\r\n")]))
    ctx.rec("http/1.0", _raw(ctx, [get("1.0")]))
    ctx.rec("http/1.0 keep-alive", _raw(ctx, [get("1.0", "Connection: keep-alive\r\n")]))
    ctx.rec("http/1.1 unauthorized", _raw(ctx, ["GET /api/project HTTP/1.1\r\nHost: localhost\r\n\r\n"]))


def _call(name, args, id):
    return {"name": name, "args": args, "id": id}


@scenario("server264", timeout=180)
def server264_job_cancel_quiet(ctx):
    """`POST /api/experimental/job/{id}/cancel`: `?quiet=true` cancels a running background shell without its notice
    (the job is gone from the list and no notice wakes the session); `quiet=false` and no `quiet` cancel with one."""
    ctx.set_script([
        {"tools": [_call("shell", {"command": "sleep 60; echo quiet", "background": True}, "call_quiet"),
                   _call("shell", {"command": "sleep 60; echo loud", "background": True}, "call_loud"),
                   _call("shell", {"command": "sleep 60; echo off", "background": True}, "call_off")]},
        {"text": "Started."},
        {"text": "Noted."},
        {"text": "Noted again."},
    ])
    ctx.make_project(config_extra={"permission": {"shell": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "start them")
    jobs = ctx.data("job.list", "GET", "/api/experimental/job", record=False) or []
    by_command = {}
    for job in jobs:
        text = json.dumps(job)
        for name in ("quiet", "loud", "off"):
            if f"echo {name}" in text:
                by_command[name] = job.get("id")
    ctx.rec("jobs", sorted(by_command))
    # One notice at a time, so each wakes its own turn.
    for name, query, requests in [("quiet", "?quiet=true", None), ("loud", "", 3), ("off", "?quiet=false", 4)]:
        mark = len(ctx.server.events)
        if by_command.get(name):
            ctx.call(f"cancel.{name}", "POST", f"/api/experimental/job/{by_command[name]}/cancel{query}")
        if requests is None:
            listed = ctx.data("job.list.quiet", "GET", "/api/experimental/job", record=False) or []
            ctx.rec("job.list.after-quiet", sorted(n for job in listed for n in ("quiet", "loud", "off")
                                                   if f"echo {n}" in json.dumps(job)))
            continue
        deadline = time.time() + 30
        while time.time() < deadline and len(ctx.mock.main_requests()) < requests:
            time.sleep(0.2)
        ctx.wait_idle(sid, start=mark, timeout=30, settle=2.0)
    ctx.call("cancel.unknown.quiet", "POST", "/api/experimental/job/job_missing/cancel?quiet=true")
    ctx.call("cancel.invalid", "POST", "/api/experimental/job/job_missing/cancel?quiet=maybe")
    after = ctx.data("job.list.after", "GET", "/api/experimental/job", record=False) or []
    ctx.rec("job.list.after", sorted((name, job.get("status")) for job in after for name in ("quiet", "loud", "off")
                                     if f"echo {name}" in json.dumps(job)))
    messages = ctx.data("messages", "GET", f"/api/session/{sid}/message", record=False) or []
    ctx.rec("notices", [m.get("text") for m in messages if m.get("type") == "synthetic"])
    ctx.rec("model requests", len(ctx.mock.main_requests()))


@scenario("server264")
def server264_integration_status(ctx):
    """OAuth and command status, and OAuth completion, for an integration nobody registered answer the attempt's own
    not-found (#70997), as for a registered one."""
    _boot(ctx)
    for integration in ["nope", "openai"]:
        base = f"/api/integration/{integration}/connect"
        ctx.call(f"{integration}.oauth.status", "GET", f"{base}/oauth/missing")
        ctx.call(f"{integration}.command.status", "GET", f"{base}/command/missing")
        ctx.call(f"{integration}.oauth.complete", "POST", f"{base}/oauth/missing", {"code": "x"})


@scenario("server264", hold_for_title=0)
def server264_session_generate_files(ctx):
    """`session.generate` with files and skills: the skill's text, the prompt and the attachment go to the model as
    one user message without touching the history; an unknown skill and an attachment that cannot be inlined are 400s
    naming their field."""
    skill = "---\nname: review\ndescription: Review carefully\n---\nCheck every line twice.\n"
    ctx.set_script([{"text": "One-shot answer."}])
    ctx.make_project(files={".opencode/skills/review/SKILL.md": skill})
    ctx.start()
    sid = ctx.create_session(title="Generate")
    note = "data:text/plain;base64," + base64.b64encode(b"remember the milk\n").decode()
    ctx.call("generate", "POST", f"/api/session/{sid}/generate",
             {"prompt": "Summarize privately", "files": [{"uri": note, "name": "note.txt"}], "skills": ["review"]})
    ctx.call("generate.unknown-skill", "POST", f"/api/session/{sid}/generate",
             {"prompt": "x", "skills": ["missing"]})
    archive = "data:application/zip;base64," + base64.b64encode(b"PK\x05\x06" + b"\x00" * 18).decode()
    ctx.call("generate.archive", "POST", f"/api/session/{sid}/generate",
             {"prompt": "x", "files": [{"uri": archive, "name": "archive.zip"}]})
    ctx.call("generate.archive.unnamed", "POST", f"/api/session/{sid}/generate",
             {"prompt": "x", "files": [{"uri": archive}]})
    ctx.record_llm()
    ctx.call("messages", "GET", f"/api/session/{sid}/message")


PLUGIN_TOML = 'id = "fixture-gui"\nname = "Fixture GUI"\nversion = "0.1.0"\ncontract = "1.19"\n'


@scenario("server264", timeout=120)
def server264_plugin_gui(ctx):
    """`plugin.gui`: a local plugin with a server entry and a Psychoscript `plugin.toml` lists the `gui` feature and
    serves its directory, manifest and options with an opaque revision; a legacy `gui-experimental.cjs` beside a server
    entry is no GUI; unknown ids, and plugins without a manifest, are not found."""
    ctx.env_extra["OCD_BUN_PATH"] = BUN
    files = {
        "plugins/gui/index.ts": 'export default { id: "fixture.gui", setup() {} }\n',
        "plugins/gui/plugin.toml": PLUGIN_TOML,
        "plugins/legacy/index.ts": 'export default { id: "fixture.legacy", setup() {} }\n',
        "plugins/legacy/gui-experimental.cjs": "module.exports = {}\n",
    }
    _boot(ctx, files=files, config_extra={"plugins": [
        {"package": "./plugins/gui", "options": {"token": "secret"}}, "./plugins/legacy"]})
    ctx.settle(f"/api/plugin?directory={ctx.project}", timeout=10)
    plugins = ctx.data("plugin.list", "GET", "/api/plugin", record=False) or []
    ctx.rec("plugin.list", sorted([p.get("id"), p.get("features"), p.get("state")] for p in plugins
                                  if str(p.get("id", "")).startswith("fixture.")))
    _, served = ctx.call("plugin.gui", "GET", "/api/plugin/gui?id=fixture.gui", record=False)
    bundle = served.get("data", served) if isinstance(served, dict) else served
    if isinstance(bundle, dict) and isinstance(bundle.get("revision"), str):
        revision = bundle["revision"]
        bundle = {**bundle, "revision": "sha256 hex" if len(revision) == 64 and all(
            c in "0123456789abcdef" for c in revision) else revision}
    ctx.rec("plugin.gui", bundle)
    ctx.call("plugin.gui.legacy", "GET", "/api/plugin/gui?id=fixture.legacy")
    ctx.call("plugin.gui.missing", "GET", "/api/plugin/gui?id=missing")
