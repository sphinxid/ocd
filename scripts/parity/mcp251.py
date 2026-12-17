"""2.5.1's MCP changes that are on by default: remote servers share one connection across directories unless they
say `pool: false` (#68977; local servers still need `pool: true`, `legacy` never shares), `list_mcp_resources`
leaves MCP App views (`ui://` resources and templates) out of what the model sees whatever the flag (#69443), and
`read_mcp_resource` gives the model each part without its `_meta` (#68890).

The servers are one Streamable HTTP fake defined here, told apart by the first path segment: `/legacy/...` speaks only
the legacy `initialize` handshake with a session (so does `/legacy-configured/...`) (the TypeScript SDK's 400 "Server not initialized" to anything
else); every other path speaks the 2026-07-28 revision (`server/discover`, results with `resultType: "complete"`,
`subscriptions/listen` acknowledged and held open). `/apps/...` also offers resources: a readme, the `ui://` view of
an MCP App and a template of each kind, with `_meta` on the parts it reads."""
import json
import os
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.registry import scenario

STDIO = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fake_mcp_modern.py")
SERVER_INFO = {"io.modelcontextprotocol/serverInfo": {"name": "fake-modern", "version": "1.0.0"}}
SUBSCRIPTION = "io.modelcontextprotocol/subscriptionId"
HINTS = {"ttlMs": 0, "cacheScope": "private"}
CSP = {"ui": {"csp": {"connectDomains": ["https://api.example.com"]}, "prefersBorder": False}}
RESOURCES = [
    {"uri": "docs://readme", "name": "Readme", "mimeType": "text/plain"},
    {"uri": "ui://apps/chart", "name": "Chart", "mimeType": "text/html;profile=mcp-app"},
]
TEMPLATES = [
    {"uriTemplate": "docs://{path}", "name": "File"},
    {"uriTemplate": "ui://apps/{view}", "name": "View"},
]


class FakeHttp:
    """Every request is logged as `<first path segment> <method>`."""

    def __init__(self):
        fake = self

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

            def do_GET(self):
                return self.send(405)

            def do_DELETE(self):
                return self.send(200, b"")

            def listen(self, mid):
                """`subscriptions/listen`: acknowledged, then held open until the client goes away."""
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("cache-control", "no-cache")
                self.end_headers()
                ack = {"jsonrpc": "2.0", "method": "notifications/subscriptions/acknowledged",
                       "params": {"notifications": {}, "_meta": {SUBSCRIPTION: mid}}}
                self.wfile.write(f"data: {json.dumps(ack)}\n\n".encode())
                self.wfile.flush()
                self.close_connection = True
                try:
                    self.rfile.read(1)
                except OSError:
                    pass

            def do_POST(self):
                raw = self.rfile.read(int(self.headers.get("content-length") or 0))
                msg = json.loads(raw or b"{}")
                method, mid = msg.get("method"), msg.get("id")
                params = msg.get("params") or {}
                server = self.path.split("?")[0].strip("/").split("/")[0]
                with fake.lock:
                    if method:
                        fake.log.append(f"{server} {method}")
                if server.startswith("legacy"):
                    return self.legacy(msg, method, mid)
                if mid is None:
                    return self.send(202)
                if method == "subscriptions/listen":
                    return self.listen(mid)

                def ok(result):
                    return self.send(200, {"jsonrpc": "2.0", "id": mid,
                                           "result": {**result, "resultType": "complete", "_meta": SERVER_INFO}})

                apps = server == "apps"
                if method == "server/discover":
                    capabilities = {"tools": {}, **({"resources": {}} if apps else {})}
                    return ok({"supportedVersions": ["2026-07-28"], "capabilities": capabilities, **HINTS})
                if method == "tools/list":
                    return ok({"tools": [{"name": "echo", "inputSchema": {"type": "object", "properties": {}}}], **HINTS})
                if method == "tools/call":
                    return ok({"content": [{"type": "text", "text": f"echo from {server}"}]})
                if method == "resources/list" and apps:
                    return ok({"resources": RESOURCES, **HINTS})
                if method == "resources/templates/list" and apps:
                    return ok({"resourceTemplates": TEMPLATES, **HINTS})
                if method == "resources/read" and apps:
                    uri = params.get("uri")
                    if uri.startswith("ui://"):
                        contents = [{"uri": uri, "mimeType": "text/html;profile=mcp-app",
                                     "text": "<!doctype html><html><body>chart</body></html>", "_meta": CSP}]
                    else:
                        contents = [{"uri": uri, "mimeType": "text/plain", "text": "hello", "_meta": {"origin": "fake"}},
                                    {"uri": uri, "mimeType": "application/octet-stream", "blob": "aGVsbG8=", "_meta": CSP}]
                    return ok({"contents": contents, **HINTS})
                if method == "ping":
                    return ok({})
                return self.send(200, {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found"}})

            def legacy(self, msg, method, mid):
                with fake.lock:
                    if method == "initialize":
                        fake.sessions += 1
                        result = {"protocolVersion": msg["params"]["protocolVersion"], "capabilities": {"tools": {}},
                                  "serverInfo": {"name": "fake-legacy", "version": "1.0.0"}}
                        return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": result},
                                         {"mcp-session-id": f"sess-{fake.sessions}"})
                    session = self.headers.get("mcp-session-id")
                    if not session or not session.startswith("sess-"):
                        return self.send(400, {"jsonrpc": "2.0", "id": mid, "error": {
                            "code": -32000, "message": "Bad Request: Server not initialized"}})
                if mid is None:
                    return self.send(202)
                if method == "tools/list":
                    return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": {
                        "tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}})
                if method == "ping":
                    return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": {}})
                return self.send(200, {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found"}})

        self.lock = threading.Lock()
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.base = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()
        self.reset()

    def reset(self):
        with self.lock:
            self.log, self.sessions = [], 0

    def url(self, server):
        return f"{self.base}/{server}/mcp"

    def counts(self, methods):
        """Per server, how often each of `methods` was asked."""
        out = {}
        with self.lock:
            for entry in self.log:
                server, method = entry.split(" ", 1)
                if method in methods:
                    out.setdefault(server, {}).setdefault(method, 0)
                    out[server][method] += 1
        return {server: dict(sorted(c.items())) for server, c in sorted(out.items())}


_FAKE = None


def fake():
    global _FAKE
    if _FAKE is None:
        _FAKE = FakeHttp()
    _FAKE.reset()
    return _FAKE


def _statuses(ctx, directory):
    _, _, data = ctx.server.request("GET", f"/api/mcp?directory={urllib.parse.quote(directory)}",
                                    headers={"x-opencode-directory": directory})
    return {s["name"]: s["status"]["status"] for s in (data or {}).get("data", [])} if isinstance(data, dict) else {}


def _settled(ctx, directory, timeout=30):
    deadline = time.time() + timeout
    statuses = {}
    while time.time() < deadline:
        statuses = _statuses(ctx, directory)
        if statuses and all(s != "pending" for s in statuses.values()):
            return dict(sorted(statuses.items()))
        time.sleep(0.2)
    return dict(sorted(statuses.items()))


def _lines(path):
    try:
        with open(path) as f:
            return [line.strip() for line in f if line.strip()]
    except OSError:
        return []


@scenario("mcp251", timeout=150)
def mcp251_pool_by_default(ctx):
    """Two Locations of one server process (the project and a folder under it) configure the same servers: a
    2026-07-28 remote server with no `pool` is discovered and listed once for both, one with `pool: false` once per
    Location, a legacy-only remote server with no `pool` gets one shared attempt and then a session per Location, one
    configured `protocol: "legacy"` is never tried shared, and a local server with a fixed `cwd` and no `pool` runs a
    process per Location. A tool call in each Location reaches the shared server twice over its one connection."""
    remote = fake()
    files = os.path.join(ctx.state, "mcp")
    fixed = os.path.join(ctx.state, "mcp-cwd")
    pids = os.path.join(files, "local.pids")
    servers = {
        "shared": {"type": "remote", "url": remote.url("shared"), "oauth": False},
        "direct": {"type": "remote", "url": remote.url("direct"), "oauth": False, "pool": False},
        "legacy": {"type": "remote", "url": remote.url("legacy"), "oauth": False},
        "configured": {"type": "remote", "url": remote.url("legacy-configured"), "oauth": False, "protocol": "legacy"},
        "local": {"type": "local", "command": [sys.executable, STDIO, f"--pid-file={pids}"], "cwd": fixed,
                  "timeout": {"startup": 10000}},
    }
    ctx.set_script([])
    ctx.make_project(config_extra={"mcp": {"servers": servers}})
    os.makedirs(files, exist_ok=True)
    os.makedirs(fixed, exist_ok=True)
    other = os.path.join(ctx.project, "other")
    os.makedirs(other, exist_ok=True)
    ctx.start()
    ctx.create_session()
    ctx.rec("project", _settled(ctx, ctx.project))
    ctx.rec("other", _settled(ctx, other))
    time.sleep(0.5)
    ctx.rec("requests", remote.counts(("server/discover", "initialize", "tools/list", "tools/call")))
    ctx.rec("local.spawned", len(_lines(pids)))
    ctx.rec("legacy.sessions", remote.sessions)  # both legacy servers


def _tool_outputs(ctx, sid):
    """Each tool part's tool and state (without its times)."""
    _, data = ctx.call("messages", "GET", f"/api/session/{sid}/message", record=False)
    out = []
    for message in (data or {}).get("data", []) if isinstance(data, dict) else []:
        for part in message.get("content") or []:
            if part.get("type") != "tool":
                continue
            state = {k: v for k, v in (part.get("state") or {}).items() if k != "time"}
            out.append({"tool": part.get("tool") or part.get("name"), "state": state})
    return out


@scenario("mcp251", timeout=150)
def mcp251_app_resources(ctx):
    """A server offering an MCP App view (`ui://apps/chart`) and a `ui://` template beside a readme and a `docs://`
    template, with `mcp_apps` off: `list_mcp_resources` for the server and for every server leaves both `ui://`
    entries out, while the catalog route still lists them; `read_mcp_resource` on the readme (a text part and a binary
    part, each with `_meta`) and on the view gives the model the parts without `_meta`. The tool results are read back
    from the session and from what the next model requests carry."""
    remote = fake()
    servers = {"apps": {"type": "remote", "url": remote.url("apps"), "oauth": False, "codemode": False}}
    ctx.set_script([
        {"tools": [{"name": "opencode_list_mcp_resources", "id": "call_1", "args": {"server": "apps"}},
                   {"name": "opencode_list_mcp_resources", "id": "call_2", "args": {}}]},
        {"tools": [{"name": "opencode_read_mcp_resource", "id": "call_3",
                    "args": {"server": "apps", "uri": "docs://readme"}},
                   {"name": "opencode_read_mcp_resource", "id": "call_4",
                    "args": {"server": "apps", "uri": "ui://apps/chart"}}]},
        {"text": "Read."},
    ])
    ctx.make_project(config_extra={"mcp": {"servers": servers}, "permission": {"*": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    ctx.rec("servers", _settled(ctx, ctx.project))
    ctx.call("catalog", "GET", f"/api/mcp/resource?directory={urllib.parse.quote(ctx.project)}")
    ctx.prompt(sid, "list and read the resources", timeout=60)
    ctx.rec("tools", _tool_outputs(ctx, sid))
    requests = ctx.mock.main_requests()
    ctx.rec("llm.tools", [sorted(t.get("function", {}).get("name", "?") for t in (r["body"].get("tools") or [])
                                 if "mcp_resource" in t.get("function", {}).get("name", ""))
                          for r in requests[:1] if isinstance(r["body"], dict)])
    ctx.rec("llm.results", [[m for m in r["body"].get("messages", []) if m.get("role") == "tool"]
                            for r in requests if isinstance(r["body"], dict)])
