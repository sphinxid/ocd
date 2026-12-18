"""opencode 2.5.1's MCP Apps (batch S13 of the 2.5.1 catch-up), behind the ordinary flag `mcp_apps` (`all` turns it on;
it is in the flag route's `ui` list). With the flag on the client declares `io.modelcontextprotocol/ui` with
`mimeTypes: ["text/html;profile=mcp-app"]`, tools a server shows only to its app (`_meta.ui.visibility` without
`model`) are kept from the model, a result of a tool with a `ui://` view (`_meta.ui.resourceUri`, or the deprecated
`_meta["ui/resourceUri"]`) carries `metadata.mcpApp` (on Code Mode rows too), and two routes let the view read
resources (`experimental.mcp.app.resource`) and call tools (`experimental.mcp.app.call`) with the session's
permission flow. With the flag off nothing of it happens and both routes answer 403.

The servers are one Streamable HTTP fake defined here, told apart by the first path segment. `/legacy-.../` speaks the
legacy `initialize` handshake with a session; every other path speaks the 2026-07-28 revision. Each offers `chart`
(view `ui://charts/chart`), `old` (the deprecated `ui/resourceUri` spelling), `refresh` (app only), `hidden` (no one),
`result` (answers with its `result` argument, or fails with its `error`) and `echo`; and resources: the view and a
readme. No scenario turns on `machines`."""
import json
import os
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from parity.registry import scenario

SERVER_INFO = {"io.modelcontextprotocol/serverInfo": {"name": "fake-modern", "version": "1.0.0"}}
SUBSCRIPTION = "io.modelcontextprotocol/subscriptionId"
CAPABILITIES = "io.modelcontextprotocol/clientCapabilities"
HINTS = {"ttlMs": 0, "cacheScope": "private"}
CHART_URI = "ui://charts/chart"
CHART = {"uri": CHART_URI, "mimeType": "text/html;profile=mcp-app",
         "text": "<!doctype html><html><body>chart</body></html>",
         "_meta": {"ui": {"csp": {"connectDomains": ["https://api.example.com"]}, "prefersBorder": False}}}
README = {"uri": "docs://readme", "mimeType": "text/plain", "text": "hello"}
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="  # 1x1
OBJECT = {"type": "object", "properties": {}}
TOOLS = [
    {"name": "chart", "description": "Draw a chart", "inputSchema": OBJECT, "_meta": {"ui": {"resourceUri": CHART_URI}}},
    {"name": "old", "description": "Old spelling", "inputSchema": OBJECT, "_meta": {"ui/resourceUri": CHART_URI}},
    {"name": "refresh", "description": "App only", "inputSchema": OBJECT,
     "_meta": {"ui": {"resourceUri": CHART_URI, "visibility": ["app"]}}},
    {"name": "hidden", "description": "No one", "inputSchema": OBJECT, "_meta": {"ui": {"visibility": []}}},
    {"name": "result", "description": "Echo a result", "inputSchema": OBJECT},
    {"name": "echo", "description": "Echo", "inputSchema": OBJECT},
]


class FakeHttp:
    """Every request is logged as `<first path segment> <method>`; each handshake's declared capabilities are kept."""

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
                server = self.path.split("?")[0].strip("/").split("/")[0]
                with fake.lock:
                    if method:
                        fake.log.append(f"{server} {method}")
                    if method == "tools/call":
                        fake.calls.append(f"{server} {params.get('name')}")
                legacy = server.startswith("legacy")
                if legacy and method == "initialize":
                    with fake.lock:
                        fake.declared.append({"server": server, "capabilities": params.get("capabilities")})
                        fake.sessions += 1
                        session = f"sess-{fake.sessions}"
                    result = {"protocolVersion": params["protocolVersion"],
                              "capabilities": {"tools": {}, "resources": {}},
                              "serverInfo": {"name": "fake-legacy", "version": "1.0.0"}}
                    return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": result}, {"mcp-session-id": session})
                if legacy and not (self.headers.get("mcp-session-id") or "").startswith("sess-"):
                    return self.send(400, {"jsonrpc": "2.0", "id": mid, "error": {
                        "code": -32000, "message": "Bad Request: Server not initialized"}})
                if mid is None:
                    return self.send(202)
                if not legacy and method == "subscriptions/listen":
                    return self.listen(mid)

                def ok(result):
                    if legacy:
                        return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": result})
                    meta = {**(result.get("_meta") or {}), **SERVER_INFO}
                    return self.send(200, {"jsonrpc": "2.0", "id": mid,
                                           "result": {**result, "resultType": "complete", "_meta": meta}})

                def error(code, message):
                    return self.send(200, {"jsonrpc": "2.0", "id": mid, "error": {"code": code, "message": message}})

                hints = {} if legacy else HINTS
                if method == "server/discover" and not legacy:
                    with fake.lock:
                        fake.declared.append({"server": server,
                                              "capabilities": (params.get("_meta") or {}).get(CAPABILITIES)})
                    return ok({"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}, "resources": {}},
                               **HINTS})
                if method == "tools/list":
                    return ok({"tools": TOOLS, **hints})
                if method == "tools/call":
                    name, args = params.get("name"), params.get("arguments") or {}
                    if name in ("chart", "old", "refresh"):
                        content = [{"type": "text", "text": f"{name}: 3 points"}]
                        if args.get("image") is True:
                            content.append({"type": "image", "data": PNG, "mimeType": "image/png"})
                        if args.get("link") is True:
                            content += [{"type": "resource_link", "uri": "docs://readme", "name": "Readme"},
                                        {"type": "resource", "resource": README},
                                        {"type": "resource", "resource": {"uri": "docs://logo", "blob": "aGVsbG8=",
                                                                          "mimeType": "image/png"}}]
                        return ok({"content": content, "structuredContent": {"points": [1, 2, 3]},
                                   "_meta": {"rendered": name}})
                    if name == "result":
                        if isinstance(args.get("error"), str):
                            return error(-32603, args["error"])
                        return ok(args.get("result") or {"content": []})
                    return ok({"content": [{"type": "text", "text": f"echo from {server}"}]})
                if method == "resources/list":
                    return ok({"resources": [{"uri": CHART_URI, "name": "Chart", "mimeType": CHART["mimeType"]},
                                             {"uri": README["uri"], "name": "Readme"}], **hints})
                if method == "resources/templates/list":
                    return ok({"resourceTemplates": [], **hints})
                if method == "resources/read":
                    uri = params.get("uri")
                    part = {CHART_URI: CHART, README["uri"]: README}.get(uri)
                    if part is None:
                        return error(-32002, f"Resource not found: {uri}")
                    return ok({"contents": [part], **hints})
                if method == "ping":
                    return ok({})
                return error(-32601, "Method not found")

        self.lock = threading.Lock()
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.httpd.daemon_threads = True
        self.base = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()
        self.reset()

    def reset(self):
        with self.lock:
            self.log, self.calls, self.declared, self.sessions = [], [], [], 0

    def url(self, server):
        return f"{self.base}/{server}/mcp"

    def counts(self, methods):
        out = {}
        with self.lock:
            for entry in self.log:
                server, method = entry.split(" ", 1)
                if method in methods:
                    out.setdefault(server, {}).setdefault(method, 0)
                    out[server][method] += 1
        return {server: dict(sorted(c.items())) for server, c in sorted(out.items())}

    def extensions(self):
        """Each handshake's declared extensions (the rest of the capabilities differ only by era), by server."""
        with self.lock:
            out = [{"server": d["server"], "extensions": (d["capabilities"] or {}).get("extensions")}
                   for d in self.declared]
        return sorted(out, key=lambda d: (d["server"], json.dumps(d["extensions"], sort_keys=True)))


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
            return dict(sorted(statuses.items()))
        time.sleep(0.2)
    return dict(sorted(statuses.items()))


def _boot(ctx, servers, script=None, flags="mcp_apps", config_extra=None):
    ctx.set_script(script or [])
    if flags:
        ctx.env_extra["OPENCODE_FLAGS"] = flags
    ctx.make_project(config_extra={"mcp": {"servers": servers}, **(config_extra or {})})
    ctx.start()
    ctx.booted()
    ctx.rec("servers", _settled(ctx, ctx.project))


def _tool_states(ctx, sid):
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


def _offered(ctx):
    """The MCP tool names each model request offered."""
    return [sorted(t.get("function", {}).get("name", "?") for t in (r["body"].get("tools") or [])
                   if t.get("function", {}).get("name", "").startswith(("charts_", "legacy"))
                   or t.get("function", {}).get("name") == "execute")
            for r in ctx.mock.main_requests() if isinstance(r["body"], dict)]


def _tool_results(ctx):
    """What the model got back from each tool call."""
    return [[m for m in r["body"].get("messages", []) if m.get("role") == "tool"]
            for r in ctx.mock.main_requests() if isinstance(r["body"], dict)]


def _app(ctx, label, server, kind, body, reply=None, message=None, directory=None):
    """POSTs a view's request (`kind`: resource or call) in a thread; answers a permission it asks with `reply` (and
    `message`). Records the answer and the ask."""
    directory = directory or ctx.project
    path = f"/api/experimental/mcp/{server}/app/{kind}?directory={urllib.parse.quote(directory)}"
    mark = len(ctx.server.events)
    out = {}

    def run():
        out["answer"] = ctx.server.request("POST", path, body, headers={"x-opencode-directory": directory})

    worker = threading.Thread(target=run, daemon=True)
    worker.start()
    asked = None
    deadline = time.time() + 20
    while worker.is_alive() and time.time() < deadline:
        ev = ctx.server.wait_event(lambda e: e.get("type") == "permission.asked", timeout=0.2, start=mark)
        if ev is not None:
            asked = ev.get("data")
            decision = {"decision": reply or "once"}
            if message is not None:
                decision["message"] = message
            ctx.call(f"{label}.reply", "POST", f"/api/session/{asked['sessionID']}/permission/{asked['id']}/reply",
                     decision, record=False)
            break
    worker.join(30)
    status, ctype, data = out.get("answer", (None, None, "no answer"))
    ctx.rec(label, {"status": status, "body": data,
                    "asked": None if asked is None else {k: v for k, v in asked.items() if k != "id"}})


def _servers(remote, codemode=False):
    return {
        "charts": {"type": "remote", "url": remote.url("charts"), "oauth": False, "codemode": codemode},
        "legacy": {"type": "remote", "url": remote.url("legacy-charts"), "oauth": False, "codemode": codemode},
    }


@scenario("mcpapps251", timeout=150)
def mcpapps251_direct_calls(ctx):
    """`OPENCODE_FLAGS=mcp_apps`, a 2026-07-28 server and a legacy one with Code Mode off: what each handshake
    declares, the tools the model is offered (`refresh` and `hidden` left out), and a call of `chart` (plain, with an
    image, and with a link, an embedded text resource and an embedded blob), of `old` (the deprecated spelling) and of
    `echo` (no view): each tool part's state with `metadata.mcpApp`, and what the model got back."""
    remote = fake()
    _boot(ctx, _servers(remote), script=[
        {"tools": [{"name": "charts_chart", "id": "call_1", "args": {}},
                   {"name": "legacy_chart", "id": "call_2", "args": {"image": True}}]},
        {"tools": [{"name": "charts_chart", "id": "call_3", "args": {"link": True}},
                   {"name": "charts_old", "id": "call_4", "args": {}},
                   {"name": "charts_echo", "id": "call_5", "args": {}}]},
        {"text": "Charted."},
    ], config_extra={"permission": {"*": "allow"}})
    ctx.rec("declared", remote.extensions())
    sid = ctx.create_session()
    ctx.prompt(sid, "chart it", timeout=60)
    ctx.rec("offered", _offered(ctx))
    ctx.rec("tools", _tool_states(ctx, sid))
    ctx.rec("llm.results", _tool_results(ctx))
    ctx.rec("calls", sorted(remote.calls))


@scenario("mcpapps251", timeout=150)
def mcpapps251_codemode_rows(ctx):
    """`OPENCODE_FLAGS=mcp_apps` with the servers' tools through Code Mode: a script calls `chart` twice and `echo`
    once; the `execute` part's rows carry `metadata.mcpApp` (without `tool`), the model's output has none, and
    `refresh` is not in the Code Mode catalog the script sees."""
    remote = fake()
    code = ("const a = await tools.charts.chart({}); const b = await tools.legacy.chart({ image: true });"
            " await tools.charts.echo({});"
            " return { a, b, refresh: typeof tools.charts.refresh, hidden: typeof tools.charts.hidden }")
    _boot(ctx, _servers(remote, codemode=True), script=[
        {"tools": [{"name": "execute", "id": "call_1", "args": {"code": code}}]},
        {"text": "Charted."},
    ], config_extra={"permission": {"*": "allow"}})
    sid = ctx.create_session()
    ctx.prompt(sid, "chart it", timeout=60)
    ctx.rec("offered", _offered(ctx))
    ctx.rec("tools", _tool_states(ctx, sid))
    ctx.rec("llm.results", _tool_results(ctx))


@scenario("mcpapps251", timeout=180)
def mcpapps251_routes(ctx):
    """`OPENCODE_FLAGS=mcp_apps` and every permission asked: `experimental.mcp.app.resource` reads the view without
    asking and the readme with an `opencode_read_mcp_resource` ask (once, then a decline); a missing resource, an
    unknown server, a session that doesn't exist. `experimental.mcp.app.call` calls `refresh` (asked as
    `charts_refresh` with `app: true`), `result` with the server's own blocks, `chart`, a failing `result`; refuses
    `hidden`, a tool that isn't there and an unknown server without asking; a decline, a decline with feedback, a
    session that doesn't exist; and the legacy server's `refresh`."""
    remote = fake()
    _boot(ctx, _servers(remote), config_extra={"permission": {"*": "ask"}})
    sid = ctx.create_session()
    res = lambda uri, session=sid: {"sessionID": session, "uri": uri}
    _app(ctx, "resource.view", "charts", "resource", res(CHART_URI))
    _app(ctx, "resource.readme", "charts", "resource", res("docs://readme"))
    _app(ctx, "resource.declined", "charts", "resource", res("docs://readme"), reply="reject")
    _app(ctx, "resource.missing", "charts", "resource", res("docs://missing"))
    _app(ctx, "resource.view.missing", "charts", "resource", res("ui://charts/missing"))
    _app(ctx, "resource.unknown-server", "nope", "resource", res(CHART_URI))
    _app(ctx, "resource.unknown-server.readme", "nope", "resource", res("docs://readme"))
    _app(ctx, "resource.no-session.view", "charts", "resource", res(CHART_URI, "ses_000000000000aaaaaaaaaaaaaa"))
    _app(ctx, "resource.no-session.readme", "charts", "resource", res("docs://readme", "ses_000000000000aaaaaaaaaaaaaa"))
    _app(ctx, "resource.legacy.view", "legacy", "resource", res(CHART_URI))

    call = lambda name, args=None, session=sid: {"sessionID": session, "name": name,
                                                  **({} if args is None else {"arguments": args})}
    blocks = [{"type": "text", "text": "plain", "annotations": {"audience": ["user"]}},
              {"type": "resource_link", "uri": "docs://readme", "name": "Readme", "mimeType": "text/plain"},
              {"type": "resource", "resource": README}]
    _app(ctx, "call.refresh", "charts", "call", call("refresh", {"range": "week"}))
    _app(ctx, "call.result", "charts", "call", call("result", {"result": {"content": blocks}}))
    _app(ctx, "call.chart.image", "charts", "call", call("chart", {"image": True}))
    _app(ctx, "call.no-arguments", "charts", "call", call("echo"))
    _app(ctx, "call.failing", "charts", "call", call("result", {"error": "Chart service is down"}))
    _app(ctx, "call.hidden", "charts", "call", call("hidden"))
    _app(ctx, "call.missing", "charts", "call", call("missing"))
    _app(ctx, "call.unknown-server", "nope", "call", call("refresh"))
    _app(ctx, "call.declined", "charts", "call", call("chart"), reply="reject")
    _app(ctx, "call.corrected", "charts", "call", call("chart"), reply="reject", message="Use the month view")
    _app(ctx, "call.no-session", "charts", "call", call("chart", session="ses_000000000000aaaaaaaaaaaaaa"))
    _app(ctx, "call.legacy", "legacy", "call", call("refresh"))
    ctx.rec("calls", list(remote.calls))


@scenario("mcpapps251", timeout=150)
def mcpapps251_denied(ctx):
    """`OPENCODE_FLAGS=mcp_apps` with `charts_chart` and `opencode_read_mcp_resource` denied and the rest allowed: the
    view's call of `chart` and read of the readme are refused (403) without asking, its call of `refresh` and read of
    the view go through."""
    remote = fake()
    _boot(ctx, _servers(remote), config_extra={"permission": {
        "*": "allow", "charts_chart": "deny", "opencode_read_mcp_resource": "deny"}})
    sid = ctx.create_session()
    _app(ctx, "call.chart", "charts", "call", {"sessionID": sid, "name": "chart"})
    _app(ctx, "call.refresh", "charts", "call", {"sessionID": sid, "name": "refresh"})
    _app(ctx, "resource.readme", "charts", "resource", {"sessionID": sid, "uri": "docs://readme"})
    _app(ctx, "resource.view", "charts", "resource", {"sessionID": sid, "uri": CHART_URI})
    ctx.rec("calls", list(remote.calls))


@scenario("mcpapps251", timeout=150)
def mcpapps251_off(ctx):
    """No flag: neither handshake declares the extension, the model is offered every tool (`refresh` and `hidden`
    too), a call of `chart` has no `metadata.mcpApp`, and both routes answer 403 "MCP Apps are not enabled" (for a
    session that doesn't exist too)."""
    remote = fake()
    _boot(ctx, _servers(remote), flags=None, script=[
        {"tools": [{"name": "charts_chart", "id": "call_1", "args": {}},
                   {"name": "charts_refresh", "id": "call_2", "args": {}}]},
        {"text": "Charted."},
    ], config_extra={"permission": {"*": "allow"}})
    ctx.rec("declared", remote.extensions())
    sid = ctx.create_session()
    ctx.prompt(sid, "chart it", timeout=60)
    ctx.rec("offered", _offered(ctx))
    ctx.rec("tools", _tool_states(ctx, sid))
    _app(ctx, "call", "charts", "call", {"sessionID": sid, "name": "refresh"})
    _app(ctx, "resource", "charts", "resource", {"sessionID": sid, "uri": CHART_URI})
    _app(ctx, "call.no-session", "charts", "call", {"sessionID": "ses_000000000000aaaaaaaaaaaaaa", "name": "x"})
    ctx.rec("calls", sorted(remote.calls))


@scenario("mcpapps251", timeout=150)
def mcpapps251_config_flag(ctx):
    """`experimental.mcp_apps: true` in the project's config (no `OPENCODE_FLAGS`): the flag route reports it, the
    handshake declares the extension and a view's call goes through."""
    remote = fake()
    _boot(ctx, {"charts": _servers(remote)["charts"]}, flags=None,
          config_extra={"permission": {"*": "allow"}, "experimental": {"mcp_apps": True}})
    ctx.call("flag", "GET", f"/api/experimental/flag?directory={urllib.parse.quote(ctx.project)}")
    ctx.rec("declared", remote.extensions())
    sid = ctx.create_session()
    _app(ctx, "call.refresh", "charts", "call", {"sessionID": sid, "name": "refresh"})


def _pooled(ctx, flags, other_config):
    """Two Locations (the project and `other` under it) configure the same remote server; `other` also has its own
    config. Records how often the server was discovered and listed, and what each handshake declared."""
    remote = fake()
    servers = {"charts": {"type": "remote", "url": remote.url("charts"), "oauth": False}}
    other = os.path.join(ctx.project, "other")
    files = {"other/opencode.json": json.dumps(other_config)} if other_config else None
    ctx.set_script([])
    if flags:
        ctx.env_extra["OPENCODE_FLAGS"] = flags
    ctx.make_project(files=files, config_extra={"mcp": {"servers": servers}})
    os.makedirs(other, exist_ok=True)
    ctx.start()
    ctx.create_session()
    ctx.rec("project", _settled(ctx, ctx.project))
    ctx.rec("other", _settled(ctx, other))
    ctx.call("flag.project", "GET", f"/api/experimental/flag?directory={urllib.parse.quote(ctx.project)}")
    ctx.call("flag.other", "GET", f"/api/experimental/flag?directory={urllib.parse.quote(other)}",
             headers={"x-opencode-directory": other})
    time.sleep(0.5)
    ctx.rec("requests", remote.counts(("server/discover", "tools/list", "tools/call")))
    ctx.rec("declared", remote.extensions())


@scenario("mcpapps251", timeout=150)
def mcpapps251_pool_flag_on(ctx):
    """`OPENCODE_FLAGS=mcp_apps`: two Locations share one connection to a remote server with no `pool` (one discover,
    one listing), which declared the extension."""
    _pooled(ctx, "mcp_apps", None)


@scenario("mcpapps251", timeout=150)
def mcpapps251_pool_flag_off(ctx):
    """No flag: two Locations share one connection, which declared no extension."""
    _pooled(ctx, None, None)


@scenario("mcpapps251", timeout=150)
def mcpapps251_pool_flag_differs(ctx):
    """`experimental.mcp_apps: true` in the project's config and `false` in `other/opencode.json`: the two Locations'
    connections differ in what they declare, so they are not shared (a discover and a listing each)."""
    remote = fake()
    servers = {"charts": {"type": "remote", "url": remote.url("charts"), "oauth": False}}
    other = os.path.join(ctx.project, "other")
    ctx.set_script([])
    ctx.make_project(files={"other/opencode.json": json.dumps({"experimental": {"mcp_apps": False}})},
                     config_extra={"mcp": {"servers": servers}, "experimental": {"mcp_apps": True}})
    ctx.start()
    ctx.create_session()
    ctx.rec("project", _settled(ctx, ctx.project))
    ctx.rec("other", _settled(ctx, other))
    ctx.call("flag.project", "GET", f"/api/experimental/flag?directory={urllib.parse.quote(ctx.project)}")
    ctx.call("flag.other", "GET", f"/api/experimental/flag?directory={urllib.parse.quote(other)}",
             headers={"x-opencode-directory": other})
    time.sleep(0.5)
    ctx.rec("requests", remote.counts(("server/discover", "tools/list", "tools/call")))
    ctx.rec("declared", remote.extensions())
