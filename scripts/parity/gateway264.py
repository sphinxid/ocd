"""opencode 2.6.4's gateways (batch S9 of the 2.6.4 catch-up): model discovery for any provider that declares
`discovery` (#70061), the built-in Kong AI Gateway provider (#69097, #70099), and the names a provider takes from its
integration before discovery answers (#71024), with a command identity's LiteLLM offering no way to connect (#71246).

Every gateway is a stand-in on 127.0.0.1 on a port chosen once per suite run, so both binaries see the same URLs; a
Kong route forwards chat to the suite's mock model. Nothing reaches a real provider or a local model server."""
import json
import threading
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.local import port
from parity.registry import scenario

# Gateway env variables, cleared so the calling shell's never leak in.
UNSET = {"LITELLM_API_KEY": "", "LITELLM_PROXY_API_KEY": "", "LITELLM_BASE_URL": "", "LITELLM_PROXY_URL": "",
         "KONG_API_KEY": "", "KONG_BASE_URL": ""}


def _send(handler, status, body=None, raw=None, ctype="application/json"):
    data = raw if raw is not None else (b"" if body is None else json.dumps(body).encode())
    handler.send_response(status)
    if body is not None or raw is not None:
        handler.send_header("content-type", ctype)
    handler.send_header("content-length", str(len(data)))
    handler.end_headers()
    handler.wfile.write(data)


class Gateway:
    """An in-house gateway and a Kong route on one port. `/v1/models` lists OpenAI-style models (paged by `after`),
    `/router/v1/models` OpenRouter-style ones; `/openai/...` is a Kong route with key-auth on `apikey` that lists its
    models and forwards chat to the mock, refusing the model `denied` as an ACL on it would. `requests` keeps each
    request's method, path and the headers that carry keys."""

    def __init__(self, mock_port):
        gateway = self
        self.lock = threading.Lock()
        self.requests = []
        self.base = f"http://127.0.0.1:{port('gateway264')}"

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _note(self, method, path):
                with gateway.lock:
                    gateway.requests.append({"method": method, "path": path,
                                             "authorization": self.headers.get("authorization"),
                                             "apikey": self.headers.get("apikey"),
                                             "x-team": self.headers.get("x-team")})

            def do_GET(self):
                url = urllib.parse.urlparse(self.path)
                query = dict(urllib.parse.parse_qsl(url.query))
                self._note("GET", self.path)
                if url.path == "/v1/models":
                    if self.headers.get("authorization") != "Bearer gw-key":
                        return _send(self, 401, {"error": {"message": "bad key"}})
                    if query.get("after") == "house-b":
                        return _send(self, 200, {"object": "list", "data": [{"id": "house-c", "object": "model"}],
                                                 "has_more": False})
                    return _send(self, 200, {"object": "list", "has_more": True, "last_id": "house-b", "data": [
                        {"id": "house-a", "object": "model", "owned_by": "acme"},
                        {"id": "house-b", "object": "model", "owned_by": "acme"}]})
                if url.path == "/router/v1/models":
                    return _send(self, 200, {"data": [
                        {"id": "acme/router-one", "name": "Router One", "context_length": 64000,
                         "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
                         "top_provider": {"max_completion_tokens": 8000},
                         "supported_parameters": ["tools", "reasoning"],
                         "pricing": {"prompt": "0.000001", "completion": "0.000002"}},
                        {"id": "acme/router-two", "name": "Router Two", "context_length": 32000}]})
                if url.path.startswith("/openai"):
                    if self.headers.get("apikey") != "kong-key":
                        return _send(self, 401, {"message": "Invalid authentication credentials"})
                    if url.path == "/openai/models":
                        return _send(self, 200, {"object": "list", "data": [
                            {"id": "house-model", "object": "model"}, {"id": "denied", "object": "model"}]})
                return _send(self, 404, {"message": "no Route matched with those values"})

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("content-length") or 0))
                path = urllib.parse.urlparse(self.path).path
                self._note("POST", path)
                if path == "/openai/chat/completions":
                    if self.headers.get("apikey") != "kong-key":
                        return _send(self, 401, {"message": "Unauthorized", "request_id": "abc"})
                    if json.loads(raw or b"{}").get("model") == "denied":
                        return _send(self, 403, {"message": "You cannot consume this service", "request_id": "abc"})
                    headers = {"content-type": "application/json", "authorization": "Bearer test"}
                    request = urllib.request.Request(f"http://127.0.0.1:{mock_port}/v1/chat/completions", data=raw,
                                                     headers=headers, method="POST")
                    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                    with opener.open(request, timeout=60) as response:
                        return _send(self, response.status, raw=response.read(),
                                     ctype=response.headers.get("content-type") or "text/event-stream")
                return _send(self, 404, {"message": "no Route matched with those values"})

        ThreadingHTTPServer.allow_reuse_address = True
        self.httpd = ThreadingHTTPServer(("127.0.0.1", port("gateway264")), Handler)
        self.httpd.daemon_threads = True
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()

    def record(self, ctx, label):
        with self.lock:
            ctx.rec(label, sorted(self.requests, key=lambda r: (r["method"], r["path"])))


def _q(ctx):
    return urllib.parse.quote(ctx.project)


def _data(body):
    return body.get("data", body) if isinstance(body, dict) else body


def _integrations(ctx, label, ids):
    _, body = ctx.call(label, "GET", f"/api/integration?directory={_q(ctx)}", record=False)
    ctx.rec(label, [row for row in _data(body) or [] if isinstance(row, dict) and row.get("id") in ids])


def _catalog(ctx, label, ids):
    """The providers named and their models, in ID order."""
    _, body = ctx.call(label, "GET", f"/api/provider?directory={_q(ctx)}", record=False)
    ctx.rec(f"{label}.provider", [row for row in _data(body) or [] if isinstance(row, dict) and row.get("id") in ids])
    _, body = ctx.call(label, "GET", f"/api/model?directory={_q(ctx)}", record=False)
    rows = [row for row in _data(body) or [] if isinstance(row, dict) and row.get("providerID") in ids]
    ctx.rec(f"{label}.models", sorted(rows, key=lambda row: (row.get("providerID"), row.get("id"))))


def _until_models(ctx, provider, count, timeout=30):
    """Waits (unrecorded) until the catalog lists `count` models of `provider`: discovery runs in the background."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        _, body = ctx.call("until", "GET", f"/api/model?directory={_q(ctx)}", record=False)
        rows = [row for row in _data(body) or [] if isinstance(row, dict) and row.get("providerID") == provider]
        if len(rows) >= count:
            return
        time.sleep(0.2)


def _prompt(ctx, label, provider, model):
    sid = ctx.create_session(label=f"{label}.session", title=label, model={"providerID": provider, "id": model})
    ctx.prompt(sid, "hi", label=f"{label}.prompt")
    _, data = ctx.call(label, "GET", f"/api/session/{sid}/message", record=False)
    messages = (data or {}).get("data", []) if isinstance(data, dict) else []
    ctx.rec(f"{label}.messages", [{"type": m.get("type"), "error": m.get("error"),
                                   "text": "".join(p.get("text", "") for p in m.get("content") or [] if p.get("type") == "text")}
                                  for m in messages if m.get("type") != "user"])


@scenario("gateway264", timeout=120)
def gateway264_discovery(ctx):
    """Two providers config writes with `discovery`: `acme` on an OpenAI-style list (paged, a configured key, a
    configured model kept as written) and `router` on an OpenRouter-style one (names, limits, modalities, tools and
    reasoning, prices). The providers, their models, and what the gateway got."""
    gateway = Gateway(ctx.mock.port)
    try:
        ctx.set_script([])
        ctx.env_extra.update(UNSET)
        ctx.make_project(config_extra={"providers": {
            "acme": {"name": "Acme Gateway", "package": "@opencode/ai/providers/openai-compatible",
                     "discovery": {"format": "openai"},
                     "settings": {"baseURL": f"{gateway.base}/v1", "apiKey": "gw-key"},
                     "headers": {"X-Team": "payments"},
                     "models": {"house-a": {"name": "Pinned A", "limit": {"context": 1000, "output": 100}}}},
            "router": {"name": "Router", "package": "@opencode/ai/providers/openai-compatible",
                       "discovery": {"format": "openrouter"},
                       "settings": {"baseURL": f"{gateway.base}/router/v1", "apiKey": "gw-key"}}}})
        ctx.start()
        ctx.create_session()
        _until_models(ctx, "acme", 3)
        _until_models(ctx, "router", 2)
        ctx.settle(f"/api/model?directory={_q(ctx)}")
        _catalog(ctx, "catalog", ("acme", "router"))
        gateway.record(ctx, "gateway.requests")
    finally:
        gateway.close()


@scenario("gateway264", timeout=180)
def gateway264_kong(ctx):
    """Kong with a route config names: the integration asking only for the key, a key connected in `/connect`, the
    discovered catalog (the key in Kong's `apikey` header), a prompt through the route (the request hook moving the
    bearer token to `apikey`), and a prompt on a model Kong denies (its refusal rewritten)."""
    gateway = Gateway(ctx.mock.port)
    try:
        ctx.set_script([{"text": "through kong"}])
        ctx.env_extra.update(UNSET)
        ctx.make_project(config_extra={"providers": {"kong": {"settings": {"baseURL": f"{gateway.base}/openai"}}}})
        ctx.start()
        ctx.create_session()
        ctx.settle(f"/api/integration?directory={_q(ctx)}")
        _integrations(ctx, "integration.before", ("kong",))
        ctx.call("connect.key", "POST", "/api/integration/kong/connect/key", {"key": "kong-key"})
        _until_models(ctx, "kong", 2)
        ctx.settle(f"/api/model?directory={_q(ctx)}")
        _integrations(ctx, "integration.after", ("kong",))
        _catalog(ctx, "catalog", ("kong",))
        _prompt(ctx, "house", "kong", "house-model")
        ctx.record_llm("llm")
        _prompt(ctx, "denied", "kong", "denied")
        gateway.record(ctx, "gateway.requests")
    finally:
        gateway.close()


@scenario("gateway264", timeout=120)
def gateway264_names(ctx):
    """LiteLLM and Kong providers config lists at a URL nothing answers: their names (from the integrations, before
    any discovery), and LiteLLM's integration offering nothing while a command identity supplies its token."""
    ctx.set_script([])
    ctx.env_extra.update(UNSET)
    dead = f"http://127.0.0.1:{port('gateway264-dead')}"
    ctx.make_project(config_extra={
        "identities": {"corp": {"type": "command", "name": "Corp SSO", "command": ["sh", "-c", "printf corp-token"]}},
        "providers": {"litellm": {"identity": "corp", "settings": {"baseURL": dead}},
                      "kong": {"settings": {"baseURL": f"{dead}/openai"}}}})
    ctx.start()
    ctx.create_session()
    ctx.settle(f"/api/provider?directory={_q(ctx)}")
    _, body = ctx.call("providers", "GET", f"/api/provider?directory={_q(ctx)}", record=False)
    ctx.rec("providers", sorted(({"id": row.get("id"), "name": row.get("name")} for row in _data(body) or []
                                 if isinstance(row, dict) and row.get("id") in ("litellm", "kong")),
                                key=lambda row: row["id"]))
    _integrations(ctx, "integrations", ("litellm", "kong"))
