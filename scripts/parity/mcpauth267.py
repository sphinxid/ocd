"""2.6.7 MCP OAuth refresh (batch S13 of the 2.6.7 catch-up): a remote server's configured headers go only with the
OAuth requests to its own origin, never to an authorization server elsewhere (2.6.5 #72662); a refresh refused after a
401 leaves the login invalidated in place (no tokens, `metadata.rejected`) instead of removing it, also when the token
endpoint names the error in `code` instead of `error` (#73776, #71723); and a refresh refused with `invalid_scope` is
tried once more without `scope` (#69605).

The MCP server and its authorization server are two local fakes on 127.0.0.1, on different ports (so different
origins), kept for the whole run so both binaries see the same URLs and the same MCP integration ID."""
import hashlib
import json
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.registry import scenario

NAME = "secure"
GATEWAY = "CF-Access-Client-Secret"


def _server(handle):
    """A threaded HTTP server on a free loopback port whose requests `handle(handler, method, path, body)` answers."""

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def send(self, status, body=None, headers=None):
            data = b"" if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
            self.send_response(status)
            if body is not None and not isinstance(body, bytes):
                self.send_header("content-type", "application/json")
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            self.send_header("content-length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def _run(self, method):
            n = int(self.headers.get("content-length") or 0)
            body = self.rfile.read(n) if n else b""
            handle(self, method, self.path.split("?")[0], body)

        def do_GET(self):
            self._run("GET")

        def do_POST(self):
            self._run("POST")

        def do_DELETE(self):
            self._run("DELETE")

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    return httpd, f"http://127.0.0.1:{httpd.server_address[1]}"


class Fakes:
    """A legacy Streamable HTTP MCP server that wants a bearer token, and an authorization server on another port."""

    def __init__(self):
        self.lock = threading.Lock()
        self.mcp_httpd, self.mcp_base = _server(self._mcp)
        self.auth_httpd, self.auth_base = _server(self._auth)
        self.reset()

    def reset(self):
        with self.lock:
            self.valid = set()
            self.token_mode = None
            self.seen = {"mcp": [], "auth": []}
            self.token_requests = []

    @property
    def url(self):
        return f"{self.mcp_base}/mcp"

    def _log(self, side, handler, method, path):
        with self.lock:
            self.seen[side].append((method, path, handler.headers.get(GATEWAY) is not None))

    def _mcp(self, handler, method, path, body):
        self._log("mcp", handler, method, path)
        if path in ("/.well-known/oauth-protected-resource/mcp", "/.well-known/oauth-protected-resource"):
            return handler.send(200, {"resource": self.url, "authorization_servers": [self.auth_base]})
        if path != "/mcp":
            return handler.send(404, b"not found")
        if method != "POST":
            return handler.send(405 if method == "GET" else 200, b"")
        auth = (handler.headers.get("authorization") or "").removeprefix("Bearer ")
        with self.lock:
            ok = auth in self.valid
        if not ok:
            return handler.send(401, b"unauthorized", {
                "www-authenticate": f'Bearer resource_metadata="{self.mcp_base}/.well-known/oauth-protected-resource/mcp"'})
        msg = json.loads(body)
        if "id" not in msg:
            return handler.send(202)
        if msg.get("method") == "initialize":
            result = {"protocolVersion": msg["params"]["protocolVersion"], "capabilities": {"tools": {}},
                      "serverInfo": {"name": "fake-remote", "version": "1.0.0"}}
        elif msg.get("method") == "tools/list":
            result = {"tools": [{"name": "hello", "description": "Says hello.", "inputSchema": {"type": "object"}}]}
        else:
            return handler.send(200, {"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32601, "message": "Method not found"}})
        return handler.send(200, {"jsonrpc": "2.0", "id": msg["id"], "result": result})

    def _auth(self, handler, method, path, body):
        self._log("auth", handler, method, path)
        base = self.auth_base
        if path == "/.well-known/oauth-authorization-server":
            return handler.send(200, {
                "issuer": base, "authorization_endpoint": f"{base}/authorize", "token_endpoint": f"{base}/token",
                "response_types_supported": ["code"], "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"], "grant_types_supported": ["authorization_code", "refresh_token"]})
        if path != "/token" or method != "POST":
            return handler.send(404, b"not found")
        form = dict(urllib.parse.parse_qsl(body.decode()))
        with self.lock:
            self.token_requests.append({k: form.get(k) for k in ("grant_type", "refresh_token", "scope") if k in form})
            mode = self.token_mode
        if mode == "invalid_grant":
            return handler.send(400, {"error": "invalid_grant", "error_description": "Refresh token revoked"})
        if mode == "invalid_grant_as_code":
            return handler.send(400, {"code": "invalid_grant", "description": "The specified refresh token is no longer valid."})
        if mode == "scope_refused" and "scope" in form:
            return handler.send(400, {"error": "invalid_scope", "error_description": "scope must be omitted"})
        with self.lock:
            self.valid.add("tok-2")
        return handler.send(200, {"access_token": "tok-2", "token_type": "Bearer", "expires_in": 3600, "refresh_token": "ref-2"})


_FAKES = None


def fakes():
    global _FAKES
    if _FAKES is None:
        _FAKES = Fakes()
    _FAKES.reset()
    return _FAKES


def integration_id(url):
    return "mcp_" + hashlib.sha1(f"{NAME}\0{url}".encode()).hexdigest()[:16]


def _start(ctx, remote, headers=None):
    server = {"type": "remote", "url": remote.url}
    if headers:
        server["headers"] = headers
    ctx.set_script([])
    ctx.make_project(config_extra={"mcp": {"servers": {NAME: server}}})
    ctx.start()
    ctx.create_session()


def _statuses(ctx):
    directory = ctx.project
    _, _, data = ctx.server.request("GET", f"/api/mcp?directory={urllib.parse.quote(directory)}",
                                    headers={"x-opencode-directory": directory})
    return {s["name"]: s["status"] for s in (data or {}).get("data", [])} if isinstance(data, dict) else {}


def _wait_status(ctx, want, timeout=20):
    deadline = time.time() + timeout
    status = None
    while time.time() < deadline:
        status = _statuses(ctx).get(NAME)
        if status and status.get("status") == want:
            return status
        time.sleep(0.2)
    return status


def _seed(ctx, remote, metadata=None):
    """Stores a login whose access token the server doesn't accept, saved without discovery, so a refresh discovers
    through the server first."""
    iid = integration_id(remote.url)
    meta = {"serverUrl": remote.url, "tokenType": "Bearer", "issuer": remote.auth_base,
            "client": {"client_id": "dyn-client", "issuer": remote.auth_base}}
    meta.update(metadata or {})
    value = {"type": "oauth", "methodID": iid, "access": "old", "refresh": "ref-1", "expires": 1, "metadata": meta}
    status, data = ctx.call("credential.create", "POST", "/api/credential",
                            {"integrationID": iid, "label": NAME, "value": value}, record=False)
    row = (data or {}).get("data", {}) if isinstance(data, dict) else {}
    ctx.rec("credential.create", {"status": status, "data": {k: row.get(k) for k in ("id", "integrationID", "label")}})


def _credentials(ctx, label, remote):
    iid = integration_id(remote.url)
    _, data = ctx.call(label, "GET", "/api/credential", record=False)
    rows = [c for c in (data or {}).get("data", []) if c.get("integrationID") == iid]
    ctx.rec(label, rows)


def _seen(remote):
    """Each origin's distinct requests as [method, path, carried the gateway header], sorted."""
    with remote.lock:
        return {side: [list(item) for item in sorted(set(items))] for side, items in remote.seen.items()}


@scenario("mcpauth267", timeout=120)
def mcpauth267_headers_same_origin(ctx):
    """A server configured with a gateway header and an expired login: the refresh discovers through the server (its
    origin: the header goes along) and refreshes at an authorization server on another port, which never gets it."""
    remote = fakes()
    _start(ctx, remote, headers={GATEWAY: "gateway-secret"})
    _wait_status(ctx, "needs_auth")
    _seed(ctx, remote)
    ctx.rec("connected", _wait_status(ctx, "connected"))
    time.sleep(1)
    ctx.rec("seen", _seen(remote))
    with remote.lock:
        ctx.rec("token.requests", list(remote.token_requests))


def _revoked(ctx, mode):
    remote = fakes()
    remote.token_mode = mode
    _start(ctx, remote)
    _wait_status(ctx, "needs_auth")
    _seed(ctx, remote)
    # The refused refresh leaves the login in place without tokens; the server ends in needs_auth.
    time.sleep(2)
    ctx.rec("status", _wait_status(ctx, "needs_auth"))
    _credentials(ctx, "credentials", remote)
    # Signed out, a new connect sends no refresh.
    ctx.call("connect.again", "POST", f"/api/experimental/mcp/{NAME}/connect?directory={ctx.project}")
    _wait_status(ctx, "needs_auth")
    time.sleep(1)
    ctx.rec("status.again", _statuses(ctx).get(NAME))
    with remote.lock:
        ctx.rec("token.requests", list(remote.token_requests))


@scenario("mcpauth267", timeout=120)
def mcpauth267_revoked_in_place(ctx):
    """The token endpoint answers `invalid_grant`: the login stays, invalidated (no tokens, `metadata.rejected`)."""
    _revoked(ctx, "invalid_grant")


@scenario("mcpauth267", timeout=120)
def mcpauth267_revoked_named_in_code(ctx):
    """The token endpoint names `invalid_grant` in `code` instead of `error` (awork): read as the same rejection."""
    _revoked(ctx, "invalid_grant_as_code")


@scenario("mcpauth267", timeout=120)
def mcpauth267_scope_retry(ctx):
    """A login saved with a scope whose authorization server refuses any scope on refresh: the refresh is tried once
    more without it and connects."""
    remote = fakes()
    remote.token_mode = "scope_refused"
    _start(ctx, remote)
    _wait_status(ctx, "needs_auth")
    _seed(ctx, remote, {"scope": "mcp.read"})
    ctx.rec("connected", _wait_status(ctx, "connected"))
    time.sleep(1)
    with remote.lock:
        ctx.rec("token.requests", list(remote.token_requests))
    _credentials(ctx, "credentials", remote)
