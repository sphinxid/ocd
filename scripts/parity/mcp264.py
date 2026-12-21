"""2.6.4's MCP changes: a tool's `inputSchema` reaches the model in schema order (`type`, `properties`, `required`,
then the rest as sent, #69692), `read_mcp_resource` gives the model each text part as `[Resource <uri>]` and its text,
media parts as a `[Resource <uri> (<mime>)]` line beside the file, and no files at all for a text-only resource
(#69561), and a resource read is retried after a transient HTTP failure (#71473).

The server is one Streamable HTTP fake defined here that speaks the 2026-07-28 revision (`server/discover`, results
with `resultType: "complete"`, `subscriptions/listen` acknowledged and held open), offering an `echo` tool whose
schema's keys come out of order and three resources: `docs://notes` (text only), `docs://mixed` (a text part and a PNG
blob) and `docs://flaky` (answered 503 the first time it is read)."""
import json
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.registry import scenario

SERVER_INFO = {"io.modelcontextprotocol/serverInfo": {"name": "fake-modern", "version": "1.0.0"}}
SUBSCRIPTION = "io.modelcontextprotocol/subscriptionId"
HINTS = {"ttlMs": 0, "cacheScope": "private"}
# Keys out of schema order on purpose, nested ones included.
SCHEMA = {
    "required": ["text"],
    "additionalProperties": False,
    "properties": {"text": {"description": "What to echo", "type": "string"},
                   "times": {"minimum": 1, "type": "integer"}},
    "$schema": "http://json-schema.org/draft-07/schema#",
    "type": "object",
}
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
RESOURCES = [
    {"uri": "docs://notes", "name": "Notes", "mimeType": "text/plain"},
    {"uri": "docs://mixed", "name": "Mixed", "mimeType": "text/plain"},
    {"uri": "docs://flaky", "name": "Flaky", "mimeType": "text/plain"},
]


class FakeHttp:
    """Every request is logged as its JSON-RPC method (and the resource URI of a read)."""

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
                if mid is None:
                    return self.send(202)
                if method == "subscriptions/listen":
                    return self.listen(mid)
                uri = params.get("uri")
                with fake.lock:
                    fake.log.append(f"{method} {uri}" if method == "resources/read" else method)
                    flaky = method == "resources/read" and uri == "docs://flaky" and not fake.refused
                    if flaky:
                        fake.refused = True
                if flaky:
                    return self.send(503, b"")

                def ok(result):
                    return self.send(200, {"jsonrpc": "2.0", "id": mid,
                                           "result": {**result, "resultType": "complete", "_meta": SERVER_INFO}})

                if method == "server/discover":
                    return ok({"supportedVersions": ["2026-07-28"],
                               "capabilities": {"tools": {}, "resources": {}}, **HINTS})
                if method == "tools/list":
                    return ok({"tools": [{"name": "echo", "description": "Echo the text", "inputSchema": SCHEMA}],
                               **HINTS})
                if method == "tools/call":
                    return ok({"content": [{"type": "text", "text": "echoed"}]})
                if method == "resources/list":
                    return ok({"resources": RESOURCES, **HINTS})
                if method == "resources/templates/list":
                    return ok({"resourceTemplates": [], **HINTS})
                if method == "resources/read":
                    if uri == "docs://mixed":
                        contents = [{"uri": uri, "mimeType": "text/plain", "text": "A caption."},
                                    {"uri": uri, "mimeType": "image/png", "blob": PNG}]
                    else:
                        contents = [{"uri": uri, "mimeType": "text/plain", "text": f"Text of {uri}."}]
                    return ok({"contents": contents, **HINTS})
                if method == "ping":
                    return ok({})
                return self.send(200, {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found"}})

        self.lock = threading.Lock()
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.base = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()
        self.reset()

    def reset(self):
        with self.lock:
            self.log, self.refused = [], False

    def url(self):
        return f"{self.base}/docs/mcp"

    def reads(self):
        with self.lock:
            return [entry for entry in self.log if entry.startswith("resources/read")]


_FAKE = None


def fake():
    global _FAKE
    if _FAKE is None:
        _FAKE = FakeHttp()
    _FAKE.reset()
    return _FAKE


def _settled(ctx, directory, timeout=30):
    deadline = time.time() + timeout
    statuses = {}
    while time.time() < deadline:
        _, _, data = ctx.server.request("GET", f"/api/mcp?directory={urllib.parse.quote(directory)}",
                                        headers={"x-opencode-directory": directory})
        statuses = {s["name"]: s["status"]["status"] for s in (data or {}).get("data", [])} \
            if isinstance(data, dict) else {}
        if statuses and all(s != "pending" for s in statuses.values()):
            break
        time.sleep(0.2)
    return dict(sorted(statuses.items()))


def _key_order(value):
    """The keys of every object in `value`, in order, by path."""
    out = {}

    def walk(node, path):
        if isinstance(node, dict):
            out[path or "."] = list(node.keys())
            for k, v in node.items():
                walk(v, f"{path}.{k}")
        elif isinstance(node, list):
            for i, v in enumerate(node):
                walk(v, f"{path}[{i}]")

    walk(value, "")
    return out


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


@scenario("mcp264", timeout=150)
def mcp264_tool_schema_order(ctx):
    """A remote server's `echo` tool whose `inputSchema` lists `required`, `additionalProperties`, `properties`,
    `$schema` and `type` in that order: the tool the model is offered carries the schema with `type`, `properties` and
    `required` first and the rest after them, in the order sent; the key order of every object in it is recorded.
    The tool is then called once."""
    remote = fake()
    servers = {"docs": {"type": "remote", "url": remote.url(), "oauth": False, "codemode": False}}
    ctx.set_script([
        {"tools": [{"name": "docs_echo", "id": "call_1", "args": {"text": "hi"}}]},
        {"text": "Done."},
    ])
    ctx.make_project(config_extra={"mcp": {"servers": servers}, "permission": {"*": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    ctx.rec("servers", _settled(ctx, ctx.project))
    ctx.prompt(sid, "echo hi", timeout=60)
    requests = [r for r in ctx.mock.main_requests() if isinstance(r["body"], dict)]
    offered = [t.get("function", {}) for t in (requests[0]["body"].get("tools") or [])] if requests else []
    echo = next((t for t in offered if t.get("name") == "docs_echo"), {})
    ctx.rec("echo.parameters", echo.get("parameters"))
    ctx.rec("echo.parameters.order", _key_order(echo.get("parameters")))
    ctx.rec("echo.description", echo.get("description"))
    ctx.rec("tools", _tool_outputs(ctx, sid))


@scenario("mcp264", timeout=150)
def mcp264_resource_reads(ctx):
    """`read_mcp_resource` on a text-only resource, on one with a text part and a PNG blob, and on one the server
    answers 503 the first time: the tool results in the session, what the next model request carries for each, and
    the reads the server saw (the flaky one twice). The tool is a Code Mode tool, so each direct call is repaired into
    `execute`: a text-only result keeps no content and reads as its structured JSON."""
    remote = fake()
    servers = {"docs": {"type": "remote", "url": remote.url(), "oauth": False, "codemode": False}}
    ctx.set_script([
        {"tools": [{"name": "opencode_read_mcp_resource", "id": "call_1",
                    "args": {"server": "docs", "uri": "docs://notes"}}]},
        {"tools": [{"name": "opencode_read_mcp_resource", "id": "call_2",
                    "args": {"server": "docs", "uri": "docs://mixed"}}]},
        {"tools": [{"name": "opencode_read_mcp_resource", "id": "call_3",
                    "args": {"server": "docs", "uri": "docs://flaky"}}]},
        {"text": "Read."},
    ])
    ctx.make_project(config_extra={"mcp": {"servers": servers}, "permission": {"*": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    ctx.rec("servers", _settled(ctx, ctx.project))
    ctx.prompt(sid, "read the resources", timeout=90)
    ctx.rec("tools", _tool_outputs(ctx, sid))
    requests = [r for r in ctx.mock.main_requests() if isinstance(r["body"], dict)]
    ctx.rec("llm.results", [[m for m in r["body"].get("messages", []) if m.get("role") in ("tool", "user")][1:]
                            for r in requests[1:]])
    ctx.rec("server.reads", remote.reads())
