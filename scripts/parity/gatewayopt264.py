"""opencode 2.6.4's opt-in gateways and identity status (batch S25 of the 2.6.4 catch-up): the Portkey (#69096,
#70161, #71237) and Bifrost (#70178, #71229) providers behind their `portkey` and `bifrost` flags, and
`identity_status` (#71027), a provider reporting the identity sign-in nobody has made yet.

Both gateways are stand-ins on 127.0.0.1 on a port chosen once per suite run, so both binaries see the same URLs; each
forwards chat to the suite's mock model. Nothing reaches Portkey, Bifrost, a real provider or a local model server."""
import json
import threading
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.gateway264 import _catalog, _data, _integrations, _prompt, _q, _send, _until_models
from parity.local import port
from parity.registry import scenario

# Gateway env variables, cleared so the calling shell's never leak in.
UNSET = {"PORTKEY_API_KEY": "", "PORTKEY_BASE_URL": "", "BIFROST_API_KEY": "", "BIFROST_BASE_URL": ""}

# A Portkey Model Catalog, two to a page.
PORTKEY_MODELS = [
    {"id": "@openai-prod/chat-latest", "slug": "chat-latest", "canonical_slug": "chat-latest", "object": "model"},
    {"id": "@vllm-local/qwen-coder", "slug": "qwen-coder", "object": "model"},
    {"id": "@openai-prod/text-embedding-3-small", "slug": "text-embedding-3-small", "object": "model"},
]

# A Bifrost virtual key's models, two to a page, with Bifrost's limits and per-token prices.
BIFROST_MODELS = [
    {"id": "vllm/qwen-coder", "context_length": 32000, "max_output_tokens": 4000,
     "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
     "pricing": {"prompt": "0.0000010000", "completion": "0.0000020000"}},
    {"id": "openai/denied", "context_length": 8000},
    {"id": "vllm/bge-embed"},
]


class Gateways:
    """Portkey under `/pk` and Bifrost under `/bf`, on one port. Portkey wants its key in `x-portkey-api-key` or a
    bearer token; Bifrost wants the virtual key `sk-bf-team` in `x-bf-vk` and refuses the model `openai/denied` as an
    allow-list would. Chat goes on to the mock. `requests` keeps each request's method, path and the headers that carry
    keys."""

    def __init__(self, mock_port):
        gateways = self
        self.lock = threading.Lock()
        self.requests = []
        self.base = f"http://127.0.0.1:{port('gatewayopt264')}"

        def forward(handler, raw):
            headers = {"content-type": "application/json", "authorization": "Bearer test"}
            request = urllib.request.Request(f"http://127.0.0.1:{mock_port}/v1/chat/completions", data=raw,
                                             headers=headers, method="POST")
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with opener.open(request, timeout=60) as response:
                return _send(handler, response.status, raw=response.read(),
                             ctype=response.headers.get("content-type") or "text/event-stream")

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _note(self, method, path):
                with gateways.lock:
                    gateways.requests.append({"method": method, "path": path,
                                              "authorization": self.headers.get("authorization"),
                                              "x-portkey-api-key": self.headers.get("x-portkey-api-key"),
                                              "x-bf-vk": self.headers.get("x-bf-vk")})

            def do_GET(self):
                url = urllib.parse.urlparse(self.path)
                query = dict(urllib.parse.parse_qsl(url.query))
                self._note("GET", self.path)
                if url.path == "/pk/v1/models":
                    if not (self.headers.get("x-portkey-api-key") or self.headers.get("authorization")):
                        return _send(self, 401, {"status": "failure", "message": "Portkey API Key Not Found"})
                    offset = int(query.get("offset") or 0)
                    return _send(self, 200, {"object": "list", "total": len(PORTKEY_MODELS),
                                             "data": PORTKEY_MODELS[offset:offset + 2]})
                if url.path == "/bf/v1/models":
                    if self.headers.get("x-bf-vk") != "sk-bf-team":
                        return _send(self, 401, {"type": "virtual_key_required", "is_bifrost_error": False,
                                                 "error": {"message": "virtual key is required."}})
                    offset = int(query.get("page_token") or 0)
                    body = {"data": BIFROST_MODELS[offset:offset + 2]}
                    if offset + 2 < len(BIFROST_MODELS):
                        body["next_page_token"] = str(offset + 2)
                    return _send(self, 200, body)
                return _send(self, 404, {"message": "not found"})

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("content-length") or 0))
                path = urllib.parse.urlparse(self.path).path
                self._note("POST", path)
                if path == "/pk/v1/chat/completions":
                    return forward(self, raw)
                if path == "/bf/v1/chat/completions":
                    if self.headers.get("x-bf-vk") != "sk-bf-team":
                        return _send(self, 401, {"type": "virtual_key_required", "is_bifrost_error": False,
                                                 "error": {"message": "virtual key is required."}})
                    if json.loads(raw or b"{}").get("model") == "openai/denied":
                        return _send(self, 403, {"type": "model_blocked", "is_bifrost_error": False,
                                                 "error": {"message": "Model 'denied' is not allowed for virtual key 'team'."}})
                    return forward(self, raw)
                return _send(self, 404, {"message": "not found"})

        ThreadingHTTPServer.allow_reuse_address = True
        self.httpd = ThreadingHTTPServer(("127.0.0.1", port("gatewayopt264")), Handler)
        self.httpd.daemon_threads = True
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()

    def record(self, ctx, label):
        with self.lock:
            ctx.rec(label, sorted(self.requests, key=lambda r: (r["method"], r["path"])))


def _gateway(ctx, flag, provider, gateways, root, key, script):
    """Starts a binary with `provider` at `root`, its flag on, connects `key` in `/connect`, and waits for its
    models."""
    ctx.set_script(script)
    ctx.env_extra.update(UNSET)
    ctx.make_project(config_extra={"experimental": {flag: True},
                                   "providers": {provider: {"settings": {"baseURL": root}}}})
    ctx.start()
    ctx.create_session()
    ctx.settle(f"/api/integration?directory={_q(ctx)}")
    _integrations(ctx, "integration.before", (provider,))
    ctx.call("connect.key", "POST", f"/api/integration/{provider}/connect/key", {"key": key})
    _until_models(ctx, provider, 2)
    ctx.settle(f"/api/model?directory={_q(ctx)}")
    _integrations(ctx, "integration.after", (provider,))
    _catalog(ctx, "catalog", (provider,))


@scenario("gatewayopt264", timeout=180)
def gatewayopt264_portkey(ctx):
    """Portkey with a gateway config names: the integration asking only for the key, a key connected in `/connect`,
    the Model Catalog discovered over its pages (the key in `x-portkey-api-key` and as a bearer token, an embedding
    model left out, a model models.dev knows filled from it), and a prompt with the key in both headers."""
    gateways = Gateways(ctx.mock.port)
    try:
        _gateway(ctx, "portkey", "portkey", gateways, f"{gateways.base}/pk/v1", "pk-workspace", [{"text": "through portkey"}])
        _prompt(ctx, "prompt", "portkey", "@vllm-local/qwen-coder")
        ctx.record_llm("llm")
        gateways.record(ctx, "gateway.requests")
    finally:
        gateways.close()


@scenario("gatewayopt264", timeout=180)
def gatewayopt264_bifrost(ctx):
    """Bifrost with a gateway config names: the integration asking only for the virtual key, a key connected in
    `/connect`, the models discovered over their pages (the key in `x-bf-vk`, Bifrost's limits and prices, an
    embedding model left out), a prompt with the bearer token moved to `x-bf-vk`, and a prompt on a model the key may
    not use (Bifrost's 403 rewritten)."""
    gateways = Gateways(ctx.mock.port)
    try:
        _gateway(ctx, "bifrost", "bifrost", gateways, f"{gateways.base}/bf/v1", "sk-bf-team", [{"text": "through bifrost"}])
        _prompt(ctx, "prompt", "bifrost", "vllm/qwen-coder")
        ctx.record_llm("llm")
        _prompt(ctx, "denied", "bifrost", "openai/denied")
        gateways.record(ctx, "gateway.requests")
    finally:
        gateways.close()


@scenario("gatewayopt264", timeout=120)
def gatewayopt264_identity_status(ctx):
    """`identity_status`: a provider that signs in through an OpenID Connect identity nobody has signed in to reports
    "Sign in with <identity>" on its integration; another under a command identity, which needs no sign-in, reports
    nothing. With the flag off, neither does (2.6.4); 2.6.7 graduates the flag, so the off arm asks too. The identity
    provider is never asked: nobody signs in."""
    dead = f"http://127.0.0.1:{port('gatewayopt264-dead')}"
    identities = {"acme": {"type": "oidc", "name": "Acme SSO", "issuer": dead, "client_id": "opencode"},
                  "corp": {"type": "command", "name": "Corp SSO", "command": ["sh", "-c", "printf corp-token"]}}
    providers = {"acme-ai": {"name": "Acme AI", "package": "@opencode/ai/providers/openai-compatible",
                             "identity": "acme", "settings": {"baseURL": dead}},
                 "corp-ai": {"name": "Corp AI", "package": "@opencode/ai/providers/openai-compatible",
                             "identity": "corp", "settings": {"baseURL": dead}}}
    ctx.set_script([])
    for flag in (True, False):
        ctx.make_project(config_extra={"experimental": {"identity_status": flag}, "identities": identities,
                                       "providers": providers})
        ctx.start()
        ctx.create_session()
        ctx.settle(f"/api/integration?directory={_q(ctx)}")
        _integrations(ctx, f"integrations.{'on' if flag else 'off'}", ("acme-ai", "corp-ai"))
        _, body = ctx.call("one", "GET", f"/api/integration/acme-ai?directory={_q(ctx)}", record=False)
        info = _data(body)
        ctx.rec(f"integration.{'on' if flag else 'off'}", info.get("experimental") if isinstance(info, dict) else info)
        ctx.stop()
