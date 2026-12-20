"""opencode 2.6.4's web UI and pairing (batch S14 of the 2.6.4 catch-up): `/` serves Rune Web, every asset
`no-cache` with a strong ETag of the bytes sent and a 304 on a matching `If-None-Match`, a missing static asset (Rune
Web's folders, files and split chunks) a `no-store` 404, Rune Web's own content types; pairing is cookie-free (a
browser's `/auth/connect/<code>` redirects to `/#pair=<code>`, the app redeems the code as JSON, a session cookie
never signs in).

Compared against the official 2.6.4 binary, with ocd serving the same release's Rune Web (built from the pinned tag,
or the 2.6.4 release's archive given as `OCD_WEB_UI_ARCHIVE` when building ocd). Bodies are compared by the digest of
their decoded bytes, ETags by whether they are the digest of the bytes sent, so two builds of the same tag compare
alike. No scenario turns on `machines`."""
import base64
import gzip
import hashlib
import http.client
import json
import re
import urllib.parse

from parity.registry import scenario

try:
    import brotli
except ImportError:  # the scenarios record `undecoded` instead
    brotli = None

PASSWORD_USER = "opencode"
HEADERS = ("content-type", "cache-control", "vary", "content-encoding", "content-security-policy",
           "x-content-type-options", "transfer-encoding", "location", "set-cookie", "www-authenticate")
ASSETS = ["/", "/index.html", "/deep/route", "/settings.js", "/boot.js", "/app.js", "/app_bg.wasm", "/sw.js",
          "/warm.js", "/chunk-loader.js", "/themes.json", "/split-manifest.json", "/manifest.webmanifest", "/LICENSE",
          "/THIRD_PARTY_NOTICES.md", "/highlights.wasm", "/assets/anomaly-brush.svg.body", "/spell/en-US.dic",
          "/spell/en-US.aff", "/plugins/context.psbcpack", "/fonts/InterVariable.woff2", "/icons/favicon-32.png",
          "/math/ratex-math.wasm.deflate", "/i18n/de.json"]
MISSING = ["/_assets/old.js", "/assets/missing.js", "/fonts/missing.woff2", "/i18n/zz.json", "/icons/missing.png",
           "/math/missing.deflate", "/plugins/missing.psbcpack", "/spell/en_GB.dic", "/sounds/missing.wav",
           "/snippets/missing.js", "/settings.a1b2c3d4e5f6.wasm", "/settings.webgl.deadbeefcafe.wasm"]
ENCODINGS = [None, "br", "gzip", "gzip, deflate, br"]


def _get(ctx, method, path, headers=None):
    u = urllib.parse.urlparse(ctx.server_url)
    conn = http.client.HTTPConnection(u.hostname, u.port, timeout=60)
    conn.request(method, path, headers=headers or {})
    resp = conn.getresponse()
    body = resp.read()
    out = {"status": resp.status, "headers": {k: resp.getheader(k) for k in HEADERS if resp.getheader(k) is not None},
           "etag": resp.getheader("etag"), "content-length": resp.getheader("content-length") is not None}
    conn.close()
    return out, body


def _tag(data):
    return base64.urlsafe_b64encode(hashlib.sha256(data).digest()).decode().rstrip("=")[:16]


def _decode(body, encoding):
    if encoding == "gzip":
        return gzip.decompress(body)
    if encoding == "br":
        return brotli.decompress(body) if brotli else None
    return body


def _mask_csp(value):
    return re.sub(r"'sha256-[^']+'", "'sha256-<hash>'", value) if value else value


def _record(ctx, label, out, body):
    headers = dict(out["headers"])
    if "content-security-policy" in headers:
        headers["content-security-policy"] = _mask_csp(headers["content-security-policy"])
    encoding = headers.get("content-encoding")
    decoded = _decode(body, encoding) if body else body
    etag = out["etag"]
    if etag is None:
        etag_of = None
    elif decoded is not None and etag == f'"{_tag(decoded)}"':
        etag_of = "decoded bytes"
    elif encoding == "br" and etag == f'"{_tag(body)}-br"':
        etag_of = "brotli bytes"
    elif not body:
        etag_of = "strong" if re.fullmatch(r'"[A-Za-z0-9_-]{16}(-br)?"', etag) else etag
    else:
        etag_of = "other"
    ctx.rec(label, {"status": out["status"], "headers": headers, "etag": etag_of,
                    "etag.br": bool(etag and etag.endswith('-br"')), "content-length": out["content-length"],
                    "body.bytes": len(decoded) if decoded is not None else "undecoded",
                    "body.sha256": hashlib.sha256(decoded).hexdigest()[:16] if decoded else None})


@scenario("web264")
def web264_assets(ctx):
    """Rune Web's shell and assets, each with no `Accept-Encoding`, `br`, `gzip` and all three: status, headers, what
    the ETag is the digest of, and the decoded body's digest; the first split chunk the manifest names; HEAD; missing
    static assets."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    _, manifest = _get(ctx, "GET", "/split-manifest.json")
    try:
        chunks = [c["file"] for c in json.loads(manifest)["chunks"]]
    except (ValueError, KeyError, TypeError):
        chunks = []
    ctx.rec("split.chunks", len(chunks))
    for path in ASSETS + [f"/{c}" for c in chunks[:1]]:
        name = "/<chunk>" if chunks and path == f"/{chunks[0]}" else path
        for encoding in ENCODINGS:
            out, body = _get(ctx, "GET", path, {"accept-encoding": encoding} if encoding else {})
            _record(ctx, f"GET {name} [{encoding}]", out, body)
    for path in ["/", "/app_bg.wasm", "/boot.js"]:
        out, body = _get(ctx, "HEAD", path, {"accept-encoding": "br"})
        _record(ctx, f"HEAD {path} [br]", out, body)
    for path in MISSING:
        out, body = _get(ctx, "GET", path)
        _record(ctx, f"GET {path} (missing)", out, body)
    out, body = _get(ctx, "POST", "/deep/route")
    _record(ctx, "POST /deep/route", out, body)


@scenario("web264")
def web264_revalidate(ctx):
    """`If-None-Match`: the ETag as sent, weak, in a list and `*` get a 304 with the same headers; another tag, or the
    plain tag when brotli is sent (and the reverse), a 200."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    for path in ["/", "/boot.js", "/app_bg.wasm", "/spell/en-US.dic"]:
        for encoding in [None, "br"]:
            accept = {"accept-encoding": encoding} if encoding else {}
            first, _ = _get(ctx, "GET", path, accept)
            tag = first["etag"] or '""'
            plain = tag.replace('-br"', '"')
            for kind, value in [("same", tag), ("weak", f"W/{tag}"), ("list", f'"nope", {tag}'), ("star", "*"),
                                ("other", '"nope"'), ("plain", plain), ("brotli", plain[:-1] + '-br"')]:
                out, body = _get(ctx, "GET", path, {**accept, "if-none-match": value})
                _record(ctx, f"{path} [{encoding}] if-none-match {kind}", out, body)


def _connect(ctx, code, accept, extra=None):
    out, body = _get(ctx, "GET", f"/auth/connect/{code}", {"accept": accept, **(extra or {})} if accept else extra)
    try:
        parsed = json.loads(body) if body else None
    except ValueError:
        parsed = body.decode(errors="replace")[:200]
    return out, parsed


@scenario("web264")
def web264_pairing(ctx):
    """Cookie-free pairing: a browser's link redirects to `/#pair=<code>` (`no-store`, no cookie, the code kept, any
    code, encoded like `encodeURIComponent`), the app redeems it as JSON once, the token signs in with Basic, and a
    session cookie (with or without the port in its name, alone or beside the password) never does."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.booted()
    status, pair = ctx.call("pair", "POST", "/api/pair", record=False)
    code = pair["code"]
    html = "text/html,application/xhtml+xml"
    out, body = _connect(ctx, code, html, {"host": "127.0.0.1:4096"})
    out["headers"]["location"] = (out["headers"].get("location") or "").replace(code, "<code>")
    ctx.rec("connect.browser", {**out, "body": body})
    out, body = _connect(ctx, code, html)
    ctx.rec("connect.browser.again", {"status": out["status"], "same location": out["headers"].get("location") ==
                                      f"/#pair={code}"})
    out, body = _connect(ctx, code, "application/json")
    token = (body or {}).get("token", "") if isinstance(body, dict) else ""
    ctx.rec("connect.json", {"status": out["status"], "headers": out["headers"], "token.parts": len(token.split("."))})
    out, body = _connect(ctx, code, "application/json")
    ctx.rec("connect.json.again", {"status": out["status"], "body": body})
    out, body = _connect(ctx, code, None)
    ctx.rec("connect.no-accept.used", {"status": out["status"], "body": body})
    for label, code in [("unknown", "unknown"), ("encoded", "a%20b%26c%2Bd!~*'()"), ("unicode", "%C3%A9t%C3%A9")]:
        out, body = _connect(ctx, code, "text/html")
        ctx.rec(f"connect.browser.{label}", {"status": out["status"], "headers": out["headers"], "body": body})
        out, body = _connect(ctx, code, "application/json")
        ctx.rec(f"connect.json.{label}", {"status": out["status"], "body": body})

    basic = lambda secret: "Basic " + base64.b64encode(f"{PASSWORD_USER}:{secret}".encode()).decode()  # noqa: E731
    port = urllib.parse.urlparse(ctx.server_url).port
    cases = [
        ("basic.token", {"authorization": basic(token)}),
        ("cookie.port", {"cookie": f"opencode_session_{port}={token}"}),
        ("cookie.4096", {"host": "127.0.0.1:4096", "cookie": f"opencode_session_4096={token}"}),
        ("cookie.plain", {"cookie": f"opencode_session={token}"}),
        ("cookie.same-origin", {"cookie": f"opencode_session_{port}={token}", "origin": ctx.server_url}),
        ("cookie.with-password", {"cookie": f"opencode_session_{port}={token}",
                                  "authorization": ctx.server.auth}),
    ]
    for label, headers in cases:
        out, body = _get(ctx, "GET", "/api/project", headers)
        ctx.rec(label, {"status": out["status"], "www-authenticate": out["headers"].get("www-authenticate"),
                        "set-cookie": out["headers"].get("set-cookie")})
