"""opencode 2.5.1's opt-in LiteLLM provider (batch S15 of the 2.5.1 catch-up; #68347), with `OPENCODE_FLAGS=litellm`
unless a scenario says otherwise: `/connect` by key or by the proxy's browser sign-in, the models a proxy allows from
`/v1/model/info` (or `/v1/models`), and a hand-written `litellm` provider with the flag off.

The proxy is `Proxy`, a stand-in on 127.0.0.1 on a port chosen once per suite run, so both binaries see the same URLs.
It serves the model routes captured from LiteLLM 1.112.1 (crates/oc-core/tests/fixtures/litellm.json), refuses them
without a key it issued, publishes `/.well-known/litellm-cli-auth`, registers clients, sends the "browser" straight
back to the sign-in's loopback listener with a code, and issues `sk-cli-<n>` keys. Chat requests it forwards to the
suite's mock model. The "browser" is urllib following that redirect; nothing opens a browser."""
import json
import os
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.local import port
from parity.mcp227 import _attempt_status
from parity.registry import scenario

FLAGS = "litellm"
FIXTURE = os.path.join(os.path.dirname(__file__), "..", "..", "crates", "oc-core", "tests", "fixtures", "litellm.json")
# LiteLLM's env variables, cleared unless a scenario sets them, so the calling shell's never leak in.
UNSET = {"LITELLM_API_KEY": "", "LITELLM_PROXY_API_KEY": "", "LITELLM_BASE_URL": "", "LITELLM_PROXY_URL": ""}


def _captured():
    with open(FIXTURE) as f:
        return json.load(f)


def _send(handler, status, body=None, headers=None, raw=None, ctype="application/json"):
    data = raw if raw is not None else (b"" if body is None else json.dumps(body).encode())
    handler.send_response(status)
    if body is not None or raw is not None:
        handler.send_header("content-type", ctype)
    for k, v in (headers or {}).items():
        handler.send_header(k, v)
    handler.send_header("content-length", str(len(data)))
    handler.end_headers()
    handler.wfile.write(data)


class Proxy:
    """A LiteLLM proxy with a master key. `requests` keeps each request's method, path and the headers that tell keys
    apart; `registrations`, `tokens` and `revoked` what the sign-in posted (random parts reduced to their shapes)."""

    def __init__(self, mock_port, info=None):
        proxy = self
        self.lock = threading.Lock()
        self.requests = []
        self.registrations = []
        self.tokens = []
        self.revoked = []
        self.generation = 0
        self.live = ("", "")
        self.challenge = ""
        self.redirect = ""
        captured = _captured()
        self.info = captured["model_info"] if info is None else info
        self.models = captured["models"]
        self.base = f"http://127.0.0.1:{port('litellm251')}"

        def issue():
            proxy.generation += 1
            proxy.live = (f"sk-cli-{proxy.generation}", f"llm_srefresh_{proxy.generation}")
            return {"access_token": proxy.live[0], "token_type": "Bearer", "expires_in": 86400,
                    "refresh_token": proxy.live[1], "user_id": "alice@company.example", "team_id": "team-payments"}

        def shape(url):
            target = urllib.parse.urlparse(url)
            return f"{target.scheme}://{target.hostname}:<port>{target.path}"

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _note(self, method, path):
                with proxy.lock:
                    proxy.requests.append({"method": method, "path": path,
                                           "authorization": self.headers.get("authorization"),
                                           "x-tenant": self.headers.get("x-tenant")})

            def _authorized(self):
                return self.headers.get("authorization") in ("Bearer sk-key", "Bearer corp-token", f"Bearer {proxy.live[0]}")

            def do_GET(self):
                url = urllib.parse.urlparse(self.path)
                self._note("GET", url.path)
                origin = proxy.base
                if url.path == "/.well-known/litellm-cli-auth":
                    return _send(self, 200, {
                        "contract_version": 1, "issuer": origin,
                        "authorization_endpoint": f"{origin}/authorize", "token_endpoint": f"{origin}/token",
                        "registration_endpoint": f"{origin}/register", "revocation_endpoint": f"{origin}/revoke",
                        "resource": origin, "code_challenge_methods_supported": ["S256"]})
                if url.path == "/authorize":
                    query = dict(urllib.parse.parse_qsl(url.query))
                    proxy.challenge = query.get("code_challenge", "")
                    proxy.redirect = query.get("redirect_uri", "")
                    back = proxy.redirect + "?" + urllib.parse.urlencode({"code": "llm_gcode_test", "state": query.get("state", "")})
                    return _send(self, 303, headers={"location": back})
                if not self._authorized():
                    return _send(self, 401, {"error": {"message": "No api key passed in."}})
                if url.path == "/team/info":
                    return _send(self, 200, {"team_info": {"team_alias": "Payments"}})
                if url.path == "/v1/model/info":
                    return _send(self, 200, proxy.info)
                if url.path == "/v1/models":
                    return _send(self, 200, proxy.models)
                return _send(self, 404, {"detail": "Not Found"})

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("content-length") or 0))
                path = urllib.parse.urlparse(self.path).path
                self._note("POST", path)
                if path == "/register":
                    body = json.loads(raw or b"{}")
                    shown = dict(body)
                    shown["redirect_uris"] = [shape(u) for u in body.get("redirect_uris") or []]
                    with proxy.lock:
                        proxy.registrations.append(shown)
                    return _send(self, 201, {"client_id": "llm_dcrc_test", "token_endpoint_auth_method": "none"})
                if path == "/token":
                    form = dict(urllib.parse.parse_qsl(raw.decode()))
                    shown = dict(form)
                    if "code_verifier" in shown:
                        shown["code_verifier"] = f"<{len(shown['code_verifier'])} chars>"
                    if "redirect_uri" in shown:
                        shown["redirect_uri"] = shape(shown["redirect_uri"])
                    with proxy.lock:
                        proxy.tokens.append(dict(sorted(shown.items())))
                    if form.get("grant_type") == "refresh_token" and form.get("refresh_token") != proxy.live[1]:
                        return _send(self, 400, {"error": "invalid_grant", "error_description": "the refresh token was already used"})
                    return _send(self, 200, issue())
                if path == "/revoke":
                    with proxy.lock:
                        proxy.revoked.append(dict(sorted(urllib.parse.parse_qsl(raw.decode()))))
                    return _send(self, 200, {})
                if path in ("/v1/chat/completions", "/chat/completions") and self._authorized():
                    # Forwarded to the suite's mock model, as a proxy would to its deployment. LiteLLM serves the
                    # OpenAI routes with and without `/v1`.
                    headers = {"content-type": "application/json", "authorization": "Bearer test"}
                    request = urllib.request.Request(f"http://127.0.0.1:{mock_port}/v1/chat/completions", data=raw,
                                                     headers=headers, method="POST")
                    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                    with opener.open(request, timeout=60) as response:
                        return _send(self, response.status, raw=response.read(),
                                     ctype=response.headers.get("content-type") or "text/event-stream")
                return _send(self, 401, {"error": {"message": "No api key passed in."}})

        ThreadingHTTPServer.allow_reuse_address = True
        self.httpd = ThreadingHTTPServer(("127.0.0.1", port("litellm251")), Handler)
        self.httpd.daemon_threads = True
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()

    def record(self, ctx, label):
        with self.lock:
            ctx.rec(label, list(self.requests))


def _q(ctx):
    return urllib.parse.quote(ctx.project)


def _integration(ctx, label):
    _, body = ctx.call(label, "GET", f"/api/integration?directory={_q(ctx)}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    ctx.rec(label, [row for row in data or [] if isinstance(row, dict) and row.get("id") == "litellm"])


def _catalog(ctx, label):
    """The `litellm` provider and its models, in ID order."""
    _, body = ctx.call(label, "GET", f"/api/provider?directory={_q(ctx)}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    ctx.rec(f"{label}.provider", [row for row in data or [] if isinstance(row, dict) and row.get("id") == "litellm"])
    _, body = ctx.call(label, "GET", f"/api/model?directory={_q(ctx)}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    rows = [row for row in data or [] if isinstance(row, dict) and row.get("providerID") == "litellm"]
    ctx.rec(f"{label}.models", sorted(rows, key=lambda row: row.get("id")))


def _until_models(ctx, count, timeout=30):
    """Waits (unrecorded) until the catalog lists `count` LiteLLM models: discovery runs in the background."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        _, body = ctx.call("until", "GET", f"/api/model?directory={_q(ctx)}", record=False)
        data = body.get("data", body) if isinstance(body, dict) else body
        if len([row for row in data or [] if isinstance(row, dict) and row.get("providerID") == "litellm"]) >= count:
            return
        time.sleep(0.2)


def _prompt(ctx, label, model):
    sid = ctx.create_session(label=f"{label}.session", title=label, model={"providerID": "litellm", "id": model})
    ctx.prompt(sid, "hi", label=f"{label}.prompt")
    _, data = ctx.call(label, "GET", f"/api/session/{sid}/message", record=False)
    messages = (data or {}).get("data", []) if isinstance(data, dict) else []
    ctx.rec(f"{label}.messages", [{"type": m.get("type"), "error": m.get("error"),
                                   "text": "".join(p.get("text", "") for p in m.get("content") or [] if p.get("type") == "text")}
                                  for m in messages if m.get("type") != "user"])


@scenario("litellm251", timeout=120)
def litellm251_flag_off(ctx):
    """Without the flag: a hand-written `litellm` provider stays as written (config's own key method, its one model,
    no request to the proxy), and LiteLLM's env variables offer nothing."""
    proxy = Proxy(ctx.mock.port)
    try:
        ctx.set_script([])
        ctx.env_extra.update({**UNSET, "LITELLM_API_KEY": "sk-key", "LITELLM_BASE_URL": f"{proxy.base}/v1"})
        ctx.make_project(config_extra={"providers": {
            "mock": {"name": "Mock", "package": "@opencode/ai/providers/openai-compatible",
                     "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test"},
                     "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}},
            "litellm": {"package": "@opencode/ai/providers/openai-compatible",
                        "settings": {"baseURL": proxy.base, "apiKey": "sk-key"}, "models": {"hand-listed": {}}}}})
        ctx.start()
        ctx.create_session()
        ctx.settle(f"/api/provider?directory={_q(ctx)}")
        _integration(ctx, "integration")
        _catalog(ctx, "catalog")
        # Since 2.6.4 (no flag) this starts a sign-in: its URL's state, challenge and callback port are random.
        status, data = ctx.call("connect.oauth", "POST", f"/api/integration/litellm/connect/oauth",
                                {"methodID": "browser"}, record=False)
        body = json.loads(json.dumps(data))
        attempt = body.get("data") if isinstance(body, dict) else None
        if isinstance(attempt, dict) and isinstance(attempt.get("url"), str):
            url = urllib.parse.urlparse(attempt["url"])
            attempt["url"] = f"{url.scheme}://{url.hostname}:<proxy>{url.path}?{sorted(dict(urllib.parse.parse_qsl(url.query)))}"
        ctx.rec("connect.oauth", {"status": status, "body": body})
        proxy.record(ctx, "proxy.requests")
    finally:
        proxy.close()


@scenario("litellm251", timeout=120)
def litellm251_env_key(ctx):
    """LiteLLM's env variables: `LITELLM_PROXY_API_KEY` and `LITELLM_BASE_URL` (with `/v1`). The integration (no proxy
    URL field: the environment names it) and its env connection, the discovered provider and models (limits, tools,
    images and PDFs, prices, variants, the Claude cache format), what the proxy got, and a prompt through it."""
    proxy = Proxy(ctx.mock.port)
    try:
        ctx.set_script([{"text": "from the proxy"}])
        ctx.env_extra.update({"OPENCODE_FLAGS": FLAGS, **UNSET, "LITELLM_PROXY_API_KEY": "sk-key",
                              "LITELLM_BASE_URL": f"{proxy.base}/v1"})
        ctx.make_project()
        ctx.start()
        ctx.create_session()
        _until_models(ctx, 3)
        ctx.settle(f"/api/model?directory={_q(ctx)}")
        _integration(ctx, "integration")
        _catalog(ctx, "catalog")
        proxy.record(ctx, "proxy.requests")
        _prompt(ctx, "stub", "stub-chat")
        ctx.record_llm("llm")
    finally:
        proxy.close()


@scenario("litellm251", timeout=120)
def litellm251_connect_key(ctx):
    """Nothing names the proxy: both methods ask for its URL. A key connected through `/connect` with the URL as
    written in LiteLLM's docs (`/v1/`), then the discovered catalog. A gateway in front of the proxy answers model info
    with a plain list, so the models come from `/v1/models`."""
    proxy = Proxy(ctx.mock.port, info=_captured()["models"])
    try:
        ctx.set_script([])
        ctx.env_extra.update({"OPENCODE_FLAGS": FLAGS, **UNSET})
        ctx.make_project()
        ctx.start()
        ctx.create_session()
        ctx.settle(f"/api/integration?directory={_q(ctx)}")
        _integration(ctx, "integration.before")
        ctx.call("connect.key", "POST", f"/api/integration/litellm/connect/key",
                 {"key": "sk-key", "answer": {"baseURL": f"{proxy.base}/v1/"}})
        _until_models(ctx, 2)
        ctx.settle(f"/api/model?directory={_q(ctx)}")
        _integration(ctx, "integration.after")
        _catalog(ctx, "catalog")
        proxy.record(ctx, "proxy.requests")
    finally:
        proxy.close()


@scenario("litellm251", timeout=180)
def litellm251_sign_in(ctx):
    """The proxy's browser sign-in with the configured `baseURL` and headers: the methods (no form), the attempt's URL
    by shape, the listener's page and the attempt; the client registration and code exchange the proxy got; the
    connection labelled with the user and team; the catalog it discovers and a prompt with the issued key; then
    removing the connection, which revokes its refresh token."""
    proxy = Proxy(ctx.mock.port)
    try:
        ctx.set_script([{"text": "signed in"}])
        ctx.env_extra.update({"OPENCODE_FLAGS": FLAGS, **UNSET})
        ctx.make_project(config_extra={"providers": {
            "mock": {"name": "Mock", "package": "@opencode/ai/providers/openai-compatible",
                     "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test"},
                     "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}},
            "litellm": {"settings": {"baseURL": proxy.base}, "headers": {"X-Tenant": "engineering"}}}})
        ctx.start()
        ctx.create_session()
        ctx.settle(f"/api/integration?directory={_q(ctx)}")
        _integration(ctx, "integration.before")
        status, data = ctx.call("connect", "POST", "/api/integration/litellm/connect/oauth", {"methodID": "browser"},
                                record=False)
        attempt = (data or {}).get("data", data) if isinstance(data, dict) else {}
        if not isinstance(attempt, dict) or "url" not in attempt:
            ctx.rec("connect", {"status": status, "body": data})
            return
        url = urllib.parse.urlparse(attempt["url"])
        query = dict(urllib.parse.parse_qsl(url.query))
        redirect = urllib.parse.urlparse(query.get("redirect_uri", ""))
        shown = dict(attempt)
        shown["url"] = {
            "endpoint": f"{url.scheme}://{url.hostname}:<proxy>{url.path}",
            "params": list(query),
            "fixed": {k: query[k] for k in ("response_type", "client_id", "code_challenge_method") if k in query},
            "resource": query.get("resource") == proxy.base,
            "redirect": f"{redirect.scheme}://{redirect.hostname}:<port>{redirect.path}",
        }
        ctx.rec("connect", {"status": status, "body": shown})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(attempt["url"], timeout=20) as response:
                page_status, page = response.status, response.read().decode()
        except urllib.error.HTTPError as e:
            page_status, page = e.code, e.read().decode()
        marks = [m for m in ("LiteLLM", "Authorization successful", "Authorization failed", "close this window") if m in page]
        ctx.rec("browser", {"status": page_status, "marks": marks})
        _attempt_status(ctx, "attempt", "litellm", attempt)
        with proxy.lock:
            ctx.rec("proxy.registrations", list(proxy.registrations))
            ctx.rec("proxy.tokens", list(proxy.tokens))
        _until_models(ctx, 3)
        ctx.settle(f"/api/model?directory={_q(ctx)}")
        _integration(ctx, "integration.after")
        _catalog(ctx, "catalog")
        _prompt(ctx, "stub", "stub-chat")
        proxy.record(ctx, "proxy.requests")
        _, body = ctx.call("integration", "GET", f"/api/integration/litellm?directory={_q(ctx)}", record=False)
        connections = ((body or {}).get("data") or {}).get("connections") or [] if isinstance(body, dict) else []
        credential = next((c for c in connections if c.get("type") == "credential"), None)
        # Credentials are removed through the global config location's registry, and a sign-in method revokes only
        # once that location's plugins have registered it: boot it first.
        glob = os.path.join(ctx.state, "config", "opencode")
        for _ in range(2):
            ctx.call("global", "GET", f"/api/integration?directory={urllib.parse.quote(glob)}", record=False,
                     headers={"x-opencode-directory": glob})
            time.sleep(1)
        if credential:
            ctx.call("remove", "DELETE", f"/api/credential/{credential['id']}")
        with proxy.lock:
            ctx.rec("proxy.revoked", list(proxy.revoked))
        _integration(ctx, "integration.removed")
    finally:
        proxy.close()
