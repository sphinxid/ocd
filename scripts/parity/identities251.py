"""opencode 2.5.1's opt-in `identities` (batch S14 of the 2.5.1 catch-up; #68709, #69406), with
`OPENCODE_FLAGS=identities` unless a scenario says otherwise: OpenID Connect and command identities that providers
and remote MCP servers name in `identity`, `{identity:<id>}` in header values, the one sign-in an identity offers under
every provider and server that uses it, and the same configuration with the flag off.

Every identity provider here is `Issuer`, a stand-in on 127.0.0.1 (discovery, an authorize endpoint that sends the
browser straight back with a code, a token endpoint that issues `access-<n>` with an ID token for alice@acme.test), and
every MCP server is `Gate`, a 2026-07-28 Streamable HTTP fake that refuses a request without the token it wants. The
"browser" is urllib following the authorize redirect to the sign-in's loopback listener; nothing opens a browser. A
command identity runs `token.py`, written into the scenario's state, which prints a token and counts its runs."""
import base64
import json
import os
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.harness import TERMINAL
from parity.mcp227 import _attempt_status
from parity.registry import scenario

FLAGS = "identities"
SERVER_INFO = {"io.modelcontextprotocol/serverInfo": {"name": "gate", "version": "1.0.0"}}
HINTS = {"ttlMs": 0, "cacheScope": "private"}


def _b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


class _Server:
    def __init__(self, handler):
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.httpd.daemon_threads = True
        self.base = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


def _send(handler, status, body=None, headers=None):
    data = b"" if body is None else json.dumps(body).encode()
    handler.send_response(status)
    if body is not None:
        handler.send_header("content-type", "application/json")
    for k, v in (headers or {}).items():
        handler.send_header(k, v)
    handler.send_header("content-length", str(len(data)))
    handler.end_headers()
    handler.wfile.write(data)


class Issuer(_Server):
    """An OpenID Connect provider. Each token request is kept (its form, with the code verifier and redirect URI
    reduced to their shapes)."""

    def __init__(self):
        issuer = self
        self.lock = threading.Lock()
        self.tokens = []

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def do_GET(self):
                url = urllib.parse.urlparse(self.path)
                if url.path == "/.well-known/openid-configuration":
                    return _send(self, 200, {
                        "issuer": issuer.base,
                        "authorization_endpoint": f"{issuer.base}/authorize",
                        "token_endpoint": f"{issuer.base}/token",
                        "jwks_uri": f"{issuer.base}/jwks",
                        "response_types_supported": ["code"],
                        "subject_types_supported": ["public"],
                        "id_token_signing_alg_values_supported": ["RS256"],
                        "code_challenge_methods_supported": ["S256"],
                    })
                if url.path == "/authorize":
                    query = dict(urllib.parse.parse_qsl(url.query))
                    back = query.get("redirect_uri", "") + "?" + urllib.parse.urlencode(
                        {"code": "code-1", "state": query.get("state", "")})
                    return _send(self, 302, headers={"location": back})
                return _send(self, 404, {"error": "not_found"})

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("content-length") or 0)).decode()
                if urllib.parse.urlparse(self.path).path != "/token":
                    return _send(self, 404, {"error": "not_found"})
                form = dict(urllib.parse.parse_qsl(raw))
                shown = dict(form)
                if "code_verifier" in shown:
                    shown["code_verifier"] = f"<{len(shown['code_verifier'])} chars>"
                if "redirect_uri" in shown:
                    target = urllib.parse.urlparse(shown["redirect_uri"])
                    shown["redirect_uri"] = f"{target.scheme}://{target.hostname}:<port>{target.path}"
                with issuer.lock:
                    issuer.tokens.append(dict(sorted(shown.items())))
                    n = len(issuer.tokens)
                claims = {"sub": "user", "email": "alice@acme.test", "n": n, "exp": int(time.time()) + 3600}
                id_token = ".".join([_b64(b"{}"), _b64(json.dumps(claims).encode()), _b64(b"sig")])
                return _send(self, 200, {"access_token": f"access-{n}", "id_token": id_token,
                                         "refresh_token": f"refresh-{n}", "token_type": "Bearer", "expires_in": 3600})

        super().__init__(Handler)


class Gate(_Server):
    """MCP servers told apart by their first path segment; each lets through only requests whose authorization is in
    `allow[server]` (any request when the server has no entry), and keeps the authorization of each request."""

    def __init__(self, allow):
        gate = self
        self.lock = threading.Lock()
        self.seen = {}

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def do_GET(self):
                return _send(self, 404 if "/.well-known/" in self.path else 405)

            def do_DELETE(self):
                return _send(self, 200)

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("content-length") or 0))
                server = self.path.split("?")[0].strip("/").split("/")[0]
                authorization = self.headers.get("authorization")
                with gate.lock:
                    seen = gate.seen.setdefault(server, [])
                    if authorization not in seen:
                        seen.append(authorization)
                if server in allow and authorization not in allow[server]:
                    return _send(self, 401, {"error": "unauthorized"})
                msg = json.loads(raw or b"{}")
                method, mid = msg.get("method"), msg.get("id")
                if mid is None:
                    return _send(self, 202)

                def ok(result):
                    return _send(self, 200, {"jsonrpc": "2.0", "id": mid,
                                             "result": {**result, "resultType": "complete", "_meta": SERVER_INFO}})

                if method == "server/discover":
                    return ok({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}, **HINTS})
                if method == "tools/list":
                    return ok({"tools": [{"name": "search", "inputSchema": {"type": "object", "properties": {}}}], **HINTS})
                if method == "ping":
                    return ok({})
                return _send(self, 200, {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found"}})

        super().__init__(Handler)

    def url(self, server):
        return f"{self.base}/{server}/mcp"


def _token_command(ctx, token):
    """A command identity's program: prints `token` and appends a line to `runs` each time it runs. Its path is
    in the scenario's state, which `make_project` empties, so `write` puts it there after that."""
    path = os.path.join(ctx.state, "token.py")
    runs = os.path.join(ctx.state, "runs")

    def write():
        with open(path, "w") as f:
            f.write(f"import sys\nopen({runs!r}, 'a').write('x\\n')\nsys.stdout.write({token!r} + '\\n')\n")

    return [sys.executable, path], runs, write


def _runs(path):
    try:
        with open(path) as f:
            return len(f.read().splitlines())
    except OSError:
        return 0


def _provider(port, **fields):
    return {"package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": f"http://127.0.0.1:{port}/v1"},
            "models": {"m1": {"name": "M1", "limit": {"context": 100000, "output": 4096}}}, **fields}


def _list(ctx, label, path, keep):
    q = urllib.parse.quote(ctx.project)
    _, body = ctx.call(label, "GET", f"{path}?directory={q}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    if not isinstance(data, list):
        return ctx.rec(label, body)
    rows = [row for row in data if keep(row)]
    # An MCP integration's ID hashes the server's name and URL, and each binary gets a gate on its own port.
    text = json.dumps(rows)
    for row in rows:
        if (row.get("metadata") or {}).get("source") == "mcp":
            text = text.replace(row["id"], f"mcp_<{row.get('name')}>")
    ctx.rec(label, sorted(json.loads(text), key=lambda row: row.get("id") or row.get("name")))


def _integrations(ctx, label, ids):
    """The integrations of `ids`, and every MCP one (`mcp_<hash>`, by server name)."""
    _list(ctx, label, "/api/integration",
          lambda row: row.get("id") in ids or (row.get("metadata") or {}).get("source") == "mcp")


def _providers(ctx, label, ids):
    _list(ctx, label, "/api/provider", lambda row: row.get("id") in ids)


def _headers(ctx, label, names):
    """Per request the mock got, its path and the headers in `names`."""
    out = []
    for r in ctx.mock.main_requests():
        headers = {k.lower(): v for k, v in r["headers"].items()}
        out.append({"model": (r["body"] or {}).get("model") if isinstance(r["body"], dict) else None,
                    **{name: headers.get(name) for name in names}})
    ctx.rec(label, out)


def _errors(ctx, label, sid):
    """Each assistant message's error, and its text."""
    _, data = ctx.call(label, "GET", f"/api/session/{sid}/message", record=False)
    out = []
    for message in (data or {}).get("data", []) if isinstance(data, dict) else []:
        if message.get("type") not in ("assistant", None) or message.get("role") == "user":
            continue
        text = "".join(p.get("text", "") for p in message.get("content") or [] if p.get("type") == "text")
        out.append({"error": message.get("error"), "text": text})
    ctx.rec(label, out)
    # A refused resolve leaves no assistant message: the execution fails with the reason.
    ctx.rec(f"{label}.ended", [{"type": e.get("type"), "data": e.get("data")} for e in ctx.events()
                               if (e.get("data") or {}).get("sessionID") == sid
                               and (e.get("type") in TERMINAL or "error" in (e.get("type") or ""))])


def _mcp(ctx, label, timeout=30):
    """Every server's status once none is pending."""
    deadline = time.time() + timeout
    rows = []
    while time.time() < deadline:
        _, body = ctx.call(label, "GET", f"/api/mcp?directory={urllib.parse.quote(ctx.project)}", record=False)
        rows = body.get("data", []) if isinstance(body, dict) else []
        if rows and all(r.get("status", {}).get("status") != "pending" for r in rows):
            break
        time.sleep(0.2)
    ctx.rec(label, sorted(({"name": r.get("name"), "status": r.get("status"), "integrationID": bool(r.get("integrationID"))}
                           for r in rows), key=lambda r: r["name"]))
    return {r.get("name"): r for r in rows}


def _until_status(ctx, label, server, status, timeout=30):
    deadline = time.time() + timeout
    while time.time() < deadline:
        _, body = ctx.call(label, "GET", f"/api/mcp?directory={urllib.parse.quote(ctx.project)}", record=False)
        rows = body.get("data", []) if isinstance(body, dict) else []
        if any(r.get("name") == server and r.get("status", {}).get("status") == status for r in rows):
            break
        time.sleep(0.2)
    _mcp(ctx, label)


def _sign_in(ctx, label, iid, method="identity:acme"):
    """Starts the sign-in through integration `iid`, follows the authorize redirect to its listener, and waits for the
    attempt to end. The attempt's URL and the listener's page are recorded by shape."""
    status, data = ctx.call(f"{label}.connect", "POST", f"/api/integration/{iid}/connect/oauth", {"methodID": method},
                            record=False)
    attempt = (data or {}).get("data", data) if isinstance(data, dict) else {}
    if not isinstance(attempt, dict) or "url" not in attempt:
        ctx.rec(f"{label}.connect", {"status": status, "body": data})
        return
    url = urllib.parse.urlparse(attempt["url"])
    query = dict(urllib.parse.parse_qsl(url.query))
    redirect = urllib.parse.urlparse(query.get("redirect_uri", ""))
    shown = dict(attempt)
    # The port, PKCE challenge and state are random per attempt: their shapes are recorded.
    shown["url"] = {
        "endpoint": f"{url.scheme}://127.0.0.1:<issuer>{url.path}",
        "params": sorted(query),
        "fixed": {k: query[k] for k in ("client_id", "response_type", "scope", "code_challenge_method") if k in query},
        "redirect": f"{redirect.scheme}://{redirect.hostname}:<port>{redirect.path}",
    }
    ctx.rec(f"{label}.connect", {"status": status, "body": shown})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(attempt["url"], timeout=20) as response:
            page_status, page = response.status, response.read().decode()
    except urllib.error.HTTPError as e:
        page_status, page = e.code, e.read().decode()
    marks = [m for m in ("Acme SSO", "Authorization complete", "Authorization failed", "close this window") if m in page]
    ctx.rec(f"{label}.browser", {"status": page_status, "marks": marks})
    _attempt_status(ctx, f"{label}.attempt", iid, attempt)


def _oidc(issuer):
    return {"type": "oidc", "name": "Acme SSO", "issuer": issuer.base, "client_id": "opencode",
            "scope": "openid offline_access"}


@scenario("identities251", timeout=180)
def identities251_command_provider(ctx):
    """A command identity `vault`: `gw` names it and puts it in a header (`x-gateway-key: {identity:vault}`, the token
    only there), `acme` names it with a configured key and a stale `authorization` header (the token as its bearer),
    and `mock` names no identity but references it in a header (the header filled in, its own key kept). The
    providers' `experimental.identity`, the integrations (no key method, and no entry, for a provider that names an
    identity), one prompt on each, the headers the mock got and how often the command ran."""
    command, runs, write = _token_command(ctx, "vault-token")
    port = ctx.mock.port
    ctx.set_script([{"text": "gw"}, {"text": "acme"}, {"text": "mock"}])
    ctx.env_extra["OPENCODE_FLAGS"] = FLAGS
    ctx.make_project(config={
        "model": "mock/m1",
        "identities": {"vault": {"type": "command", "name": "Vault", "command": command}},
        "providers": {
            "gw": _provider(port, name="Gateway", identity="vault", headers={"x-gateway-key": "{identity:vault}"}),
            "acme": _provider(port, name="Acme", identity="vault",
                              settings={"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "configured-key"},
                              headers={"authorization": "Bearer stale", "x-extra": "kept"}),
            "mock": _provider(port, name="Mock", settings={"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "test"},
                              headers={"x-gateway-key": "{identity:vault}"}),
        },
    })
    write()
    ctx.start()
    ctx.create_session()
    ctx.settle(f"/api/provider?directory={urllib.parse.quote(ctx.project)}")
    _providers(ctx, "providers", ("gw", "acme", "mock"))
    _integrations(ctx, "integrations", ("gw", "acme", "mock"))
    for provider in ("gw", "acme", "mock"):
        sid = ctx.create_session(label=f"session.create.{provider}", title=provider,
                                 model={"providerID": provider, "id": "m1"})
        ctx.prompt(sid, f"hi {provider}", label=f"session.prompt.{provider}")
        _errors(ctx, f"messages.{provider}", sid)
    _headers(ctx, "llm.headers", ("authorization", "x-gateway-key", "x-extra", "x-api-key"))
    ctx.rec("command.runs", _runs(runs))


@scenario("identities251", timeout=180)
def identities251_oidc_provider(ctx):
    """An OpenID Connect identity `acme` against the stand-in issuer and a provider `acme-ai` that names it: the
    provider and its integration (the identity's sign-in as its only method); a prompt before signing in (refused with
    the identity's message); the sign-in through `acme-ai` (the authorize URL's shape, the listener's page, the
    attempt); the shared connection and its label; a prompt (the access token as the bearer); the token requests the
    issuer got; then signing out through the connection and a prompt that asks to sign in again."""
    issuer = Issuer()
    try:
        port = ctx.mock.port
        ctx.set_script([{"text": "signed in"}])
        ctx.env_extra["OPENCODE_FLAGS"] = FLAGS
        ctx.make_project(config={
            "model": "acme-ai/m1",
            "identities": {"acme": _oidc(issuer)},
            "providers": {"acme-ai": _provider(port, name="Acme AI", identity="acme")},
        })
        ctx.start()
        ctx.create_session()
        ctx.settle(f"/api/provider?directory={urllib.parse.quote(ctx.project)}")
        _providers(ctx, "providers", ("acme-ai",))
        _integrations(ctx, "integrations", ("acme-ai", "identity:acme", "acme"))
        sid = ctx.create_session(label="session.create.before", title="before")
        ctx.prompt(sid, "before", label="session.prompt.before")
        _errors(ctx, "messages.before", sid)

        _sign_in(ctx, "sign_in", "acme-ai")
        _integrations(ctx, "integrations.signed_in", ("acme-ai", "identity:acme", "acme"))
        sid = ctx.create_session(label="session.create.after", title="after")
        ctx.prompt(sid, "after", label="session.prompt.after")
        _errors(ctx, "messages.after", sid)
        _headers(ctx, "llm.headers", ("authorization", "x-api-key"))
        ctx.rec("issuer.tokens", issuer.tokens)

        q = urllib.parse.quote(ctx.project)
        _, body = ctx.call("integration", "GET", f"/api/integration/acme-ai?directory={q}", record=False)
        connections = ((body or {}).get("data") or {}).get("connections") or [] if isinstance(body, dict) else []
        credential = next((c for c in connections if c.get("type") == "credential"), None)
        if credential:
            ctx.call("sign_out", "DELETE", f"/api/credential/{credential['id']}")
        _integrations(ctx, "integrations.signed_out", ("acme-ai", "identity:acme", "acme"))
        sid = ctx.create_session(label="session.create.signed_out", title="signed out")
        ctx.prompt(sid, "signed out", label="session.prompt.signed_out")
        _errors(ctx, "messages.signed_out", sid)
    finally:
        issuer.close()


@scenario("identities251", timeout=180)
def identities251_mcp(ctx):
    """Remote MCP servers that name an identity: `jira` a command identity (its token as the bearer; no integration),
    `wiki` an OpenID Connect one nobody signed in to (needs a sign-in, with the identity's message, and offers the
    identity's sign-in as its integration's method; it gets no request until then), and `plain` none. Then the sign-in
    through `wiki`'s integration, after which `wiki` connects with the access token; what each server saw."""
    issuer = Issuer()
    gate = Gate({"jira": ["Bearer vault-token"], "wiki": ["Bearer access-1"]})
    try:
        command, runs, write = _token_command(ctx, "vault-token")
        ctx.set_script([])
        ctx.env_extra["OPENCODE_FLAGS"] = FLAGS
        servers = {
            "jira": {"type": "remote", "url": gate.url("jira"), "identity": "vault"},
            "wiki": {"type": "remote", "url": gate.url("wiki"), "identity": "acme"},
            "plain": {"type": "remote", "url": gate.url("plain"), "oauth": False},
        }
        ctx.make_project(config_extra={
            "identities": {"vault": {"type": "command", "name": "Vault", "command": command}, "acme": _oidc(issuer)},
            "mcp": {"servers": servers},
        })
        write()
        ctx.start()
        ctx.create_session()
        rows = _mcp(ctx, "mcp")
        _integrations(ctx, "integrations", ())
        wiki = (rows.get("wiki") or {}).get("integrationID")
        if wiki:
            _sign_in(ctx, "sign_in", wiki)
            _until_status(ctx, "mcp.signed_in", "wiki", "connected")
            _integrations(ctx, "integrations.signed_in", ())
        with gate.lock:
            ctx.rec("gate.seen", dict(sorted(gate.seen.items())))
        ctx.rec("issuer.tokens", issuer.tokens)
        ctx.rec("command.runs.positive", _runs(runs) > 0)
    finally:
        gate.close()
        issuer.close()


@scenario("identities251", timeout=180)
def identities251_flag_off(ctx):
    """The same configuration with the flag off: the providers keep a key method and carry no
    `experimental.identity`, a header's `{identity:vault}` is sent as written, the command never runs, and the MCP
    servers sign in themselves (`jira` and `wiki` refused by the gate, each with its own OAuth integration)."""
    gate = Gate({"jira": ["Bearer vault-token"], "wiki": ["Bearer access-1"]})
    try:
        command, runs, write = _token_command(ctx, "vault-token")
        port = ctx.mock.port
        ctx.set_script([{"text": "gw"}])
        servers = {
            "jira": {"type": "remote", "url": gate.url("jira"), "identity": "vault"},
            "wiki": {"type": "remote", "url": gate.url("wiki"), "identity": "acme"},
        }
        ctx.make_project(config={
            "model": "gw/m1",
            "identities": {"vault": {"type": "command", "name": "Vault", "command": command},
                           "acme": {"type": "oidc", "name": "Acme SSO", "issuer": "http://127.0.0.1:9",
                                    "client_id": "opencode"}},
            "providers": {
                "gw": _provider(port, name="Gateway", identity="vault",
                                settings={"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "gw-key"},
                                headers={"x-gateway-key": "{identity:vault}"}),
                "acme-ai": _provider(port, name="Acme AI", identity="acme"),
            },
            "mcp": {"servers": servers},
        })
        write()
        ctx.start()
        sid = ctx.create_session()
        ctx.settle(f"/api/provider?directory={urllib.parse.quote(ctx.project)}")
        _providers(ctx, "providers", ("gw", "acme-ai"))
        _mcp(ctx, "mcp")
        _integrations(ctx, "integrations", ("gw", "acme-ai", "identity:acme"))
        ctx.prompt(sid, "hi", label="session.prompt")
        _errors(ctx, "messages", sid)
        _headers(ctx, "llm.headers", ("authorization", "x-gateway-key"))
        ctx.rec("command.runs", _runs(runs))
        with gate.lock:
            ctx.rec("gate.seen", dict(sorted(gate.seen.items())))
    finally:
        gate.close()
