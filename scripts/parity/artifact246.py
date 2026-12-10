"""Artifacts as 2.4.6 has them (#66227, the `artifacts` flag): providers with audiences and pinned destinations,
receipts passed back, live reads and saved copies, `artifact.json` bundles, folders published through the tools, the
`artifact_publish` permission a blanket allow doesn't grant, and the `console` provider against a local mock Console.

Plugin providers come from the `artifact-effect-plugin` fixture (Effect) and the `artifact-plugin` fixture (Promise).
ocd's committed plugin helper is built at the pinned 2.4.5 commit, whose Promise adapter drops a definition's
destination; run with `OCD_PLUGIN_HOST_JS` set to a helper built against 2.4.6 for the Promise scenario to compare."""
import glob
import hashlib
import json
import os
import re
import sqlite3
import time

from parity.harness import TERMINAL
from parity.console231 import ConsoleMock, boot as console_boot, masked
from parity.plugins import BUN, plugin_files
from parity.registry import scenario

ON = {"experimental": {"artifacts": True}}
PNG = bytes([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D])
ART_ID = re.compile(r"art_[0-9a-zA-Z]{26}")


def database(ctx):
    for db in sorted(glob.glob(os.path.join(ctx.state, "data", "opencode", "opencode*.db"))):
        con = sqlite3.connect(db)
        try:
            if con.execute("SELECT 1 FROM sqlite_master WHERE name = 'artifact'").fetchone():
                return db
        finally:
            con.close()
    return None


def sql(ctx, statement, args=()):
    con = sqlite3.connect(database(ctx))
    try:
        rows = con.execute(statement, args).fetchall()
        con.commit()
        return rows
    finally:
        con.close()


def rows(ctx, label, host=None):
    """The `artifact` rows, by creation: what the service pinned for each (`host`, a mock's address, masked)."""
    out = []
    for r in sql(ctx, "SELECT id, provider, title, entry, visibility, destination, manifest, receipt FROM artifact "
                      "ORDER BY time_created, id"):
        out.append({"id": r[0], "provider": r[1], "title": r[2], "entry": r[3], "visibility": r[4],
                    "destination": r[5], "manifest": json.loads(r[6]) if r[6] else None,
                    "receipt": json.loads(r[7]) if r[7] else None})
    if host:
        out = json.loads(json.dumps(out).replace(host, "<host>"))
    ctx.rec(label, masked(out))


def artifact_id(data):
    return ((data or {}).get("data") or {}).get("id") if isinstance(data, dict) else None


def write(ctx, rel, content):
    path = os.path.join(ctx.project, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(content if isinstance(content, bytes) else content.encode())


def plugin_project(ctx, plugins, names, script=None, config_extra=None, files=None):
    ctx.env_extra["OCD_BUN_PATH"] = BUN
    cfg = {"experimental": {"artifacts": True}, "plugins": plugins}
    cfg.update(config_extra or {})
    ctx.set_script(script or [])
    ctx.make_project(config_extra=cfg, files=dict(plugin_files(*names), **(files or {})))


def answer_permissions(ctx, sid, mark, decide, label="asked"):
    """Answers each permission the turn asks with `decide(request)` until the turn ends, recording what was asked."""
    answered, asked = set(), []

    def wanted(e):
        if e.get("type") == "permission.asked":
            return e["data"]["id"] not in answered
        return e.get("type") in TERMINAL and (e.get("data") or {}).get("sessionID") == sid

    while True:
        ev = ctx.server.wait_event(wanted, timeout=120, start=mark)
        if ev is None or ev.get("type") != "permission.asked":
            break
        data = ev["data"]
        answered.add(data["id"])
        request = {k: data.get(k) for k in ("action", "resources", "save", "metadata")}
        asked.append(request)
        ctx.call("permission.reply", "POST", f"/api/session/{sid}/permission/{data['id']}/reply",
                 {"decision": decide(request)}, record=False)
    ctx.rec(label, asked)
    ctx.wait_idle(sid, start=mark)


def tool_results(ctx, sid):
    _, page = ctx.call("messages", "GET", f"/api/session/{sid}/message?order=asc", record=False)
    out = []
    for message in (page or {}).get("data", []):
        for part in message.get("content") or []:
            if part.get("type") != "tool":
                continue
            state = part.get("state") or {}
            texts = [c.get("text") for c in state.get("content") or [] if c.get("type") == "text"]
            error = state.get("error")
            out.append({"tool": part.get("name") or part.get("tool"), "status": state.get("status"), "texts": texts,
                        "error": error.get("message") if isinstance(error, dict) else error,
                        "type": error.get("type") if isinstance(error, dict) else None})
    return out


def create_description(ctx):
    for request in ctx.mock.main_requests()[:1]:
        for tool in (request.get("body") or {}).get("tools") or []:
            fn = tool.get("function") or {}
            if fn.get("name") == "opencode_artifact_create":
                return fn.get("description")
    return None


@scenario("artifact246", hold_for_title=0, timeout=180)
def a246_effect_providers_http(ctx):
    """Effect plugin providers over HTTP: audiences and default audiences listed (a plugin's `local` ignored),
    `artifact.json` bundles (assets, spa, the manifest and server files sent, the Effect Schema and path errors,
    overlaps, missing folders, bindings without a server, capabilities and audiences no provider has), a wildcard
    destination refused, receipts passed back on update, read and delete, a write-only provider read from the
    saved copy, a pinned destination that moved, and a provider no longer offered (ProviderNotFoundError)."""
    plugin_project(ctx, [{"package": "./plugins/artifact-effect-plugin", "options": {"default": "cloud"}}],
                   ["artifact-effect-plugin"])
    ctx.start()
    ctx.create_session()
    ctx.settle(f"/api/experimental/artifacts/providers?directory={ctx.project}", timeout=10)
    ctx.call("providers", "GET", "/api/experimental/artifacts/providers")
    spa = {"artifact.json": json.dumps({"assets": "public", "spa": True}), "public/index.html": "<div id=app></div>",
           "public/app.js": "console.log(1)", "src/main.ts": "export {}"}
    _, created = ctx.call("create.spa.private", "POST", "/api/experimental/artifacts",
                          {"title": "App", "files": spa, "visibility": "private"})
    art = artifact_id(created)
    for label, files, extra in [
        ("manifest.invalid.json", {"artifact.json": "{nope", "index.html": ""}, {}),
        ("manifest.not.object", {"artifact.json": "[]", "index.html": ""}, {}),
        ("manifest.assets.type", {"artifact.json": json.dumps({"assets": 1}), "index.html": ""}, {}),
        ("manifest.binding.kind", {"artifact.json": json.dumps({"server": "s.js", "bindings": [{"name": "DB", "kind": "pg"}]}),
                                   "s.js": ""}, {}),
        ("manifest.binding.missing.name", {"artifact.json": json.dumps({"server": "s.js", "bindings": [{"kind": "kv"}]}),
                                           "s.js": ""}, {}),
        ("manifest.cron.item", {"artifact.json": json.dumps({"server": "s.js", "crons": ["hourly"]}), "s.js": ""}, {}),
        ("manifest.bad.path", {"artifact.json": json.dumps({"assets": "../out"}), "index.html": ""}, {}),
        ("manifest.assets.root", {"artifact.json": json.dumps({"assets": "."}), "index.html": ""}, {}),
        ("manifest.spa.no.assets", {"artifact.json": json.dumps({"spa": True}), "index.html": ""}, {}),
        ("manifest.overlap", {"artifact.json": json.dumps({"assets": "dist", "server": "dist/server.js"}),
                              "dist/index.html": "", "dist/server.js": ""}, {}),
        ("manifest.missing.assets", {"artifact.json": json.dumps({"assets": "dist"}), "index.html": ""}, {}),
        ("manifest.missing.server", {"artifact.json": json.dumps({"server": "server.js"}), "index.html": ""}, {}),
        ("manifest.bindings.no.server", {"artifact.json": json.dumps({"assets": "p", "bindings": [{"name": "K", "kind": "kv"}]}),
                                         "p/index.html": ""}, {}),
        ("manifest.migrations.empty", {"artifact.json": json.dumps({"server": "s.js", "bindings": [
            {"name": "DB", "kind": "sqlite", "migrations": ["migrations"]}]}), "s.js": ""}, {}),
        ("manifest.kv.unsupported", {"artifact.json": json.dumps({"server": "s.js", "bindings": [{"name": "K", "kind": "kv"}]}),
                                     "s.js": ""}, {}),
        ("manifest.spa.local", {"artifact.json": json.dumps({"assets": "dist", "spa": True}), "dist/index.html": ""},
         {"provider": "local"}),
        ("visibility.unsupported", {"index.html": ""}, {"provider": "bucket", "visibility": "public"}),
        ("visibility.local.on.cloud", {"index.html": ""}, {"visibility": "local"}),
        ("destination.wildcard", {"index.html": ""}, {"provider": "wild"}),
    ]:
        ctx.call(f"create.{label}", "POST", "/api/experimental/artifacts", dict({"title": label, "files": files}, **extra))
    _, server = ctx.call("create.server.sqlite", "POST", "/api/experimental/artifacts", {"title": "Server", "files": {
        "artifact.json": json.dumps({"assets": "public", "server": "worker.js",
                                     "bindings": [{"name": "DB", "kind": "sqlite", "migrations": ["migrations"]}],
                                     "crons": [{"schedule": "0 * * * *", "path": "/tasks/hourly"}]}),
        "public/index.html": "<h1>s</h1>", "worker.js": "export default {}",
        "migrations/0001_init.sql": "CREATE TABLE note (id integer);"}})
    ctx.call("get.live", "GET", f"/api/experimental/artifacts/{art}")
    ctx.call("update.receipt", "PATCH", f"/api/experimental/artifacts/{art}",
             {"files": {"artifact.json": json.dumps({"assets": "public", "spa": True}), "public/index.html": "v2"}})
    ctx.call("update.flat", "PATCH", f"/api/experimental/artifacts/{art}", {"files": {"index.html": "flat"}})
    _, doc = ctx.call("create.bucket", "POST", "/api/experimental/artifacts",
                      {"title": "Doc", "provider": "bucket", "files": {"index.html": "<h1>Doc</h1>", "big.txt": "x" * 70000}})
    bucket = artifact_id(doc)
    ctx.call("get.snapshot", "GET", f"/api/experimental/artifacts/{bucket}")
    ctx.call("update.keeps.omitted", "PATCH", f"/api/experimental/artifacts/{bucket}", {"files": {"index.html": "<h1>v2</h1>"}})
    ctx.call("get.snapshot.after", "GET", f"/api/experimental/artifacts/{bucket}")
    _, lan = ctx.call("create.lan", "POST", "/api/experimental/artifacts",
                      {"title": "Lan", "provider": "lan", "files": {"index.html": "lan"}})
    _, local = ctx.call("create.local", "POST", "/api/experimental/artifacts",
                        {"title": "Local", "provider": "local", "files": {"index.html": "local"}})
    rows(ctx, "rows.created")
    # A destination that moved refuses changes; one never pinned is adopted only once the provider reads it there.
    sql(ctx, "UPDATE artifact SET destination = 'cloud:acct_2' WHERE id = ?", (art,))
    ctx.call("update.moved", "PATCH", f"/api/experimental/artifacts/{art}", {"files": {"index.html": "x"}})
    ctx.call("delete.moved", "DELETE", f"/api/experimental/artifacts/{art}")
    sql(ctx, "UPDATE artifact SET destination = NULL WHERE id = ?", (art,))
    ctx.call("update.adopted", "PATCH", f"/api/experimental/artifacts/{art}", {"files": {"index.html": "adopted"}})
    sql(ctx, "UPDATE artifact SET destination = NULL WHERE id = ?", (bucket,))
    ctx.call("update.unconfirmed", "PATCH", f"/api/experimental/artifacts/{bucket}", {"files": {"index.html": "x"}})
    rows(ctx, "rows.pinned")
    # A provider no longer offered.
    sql(ctx, "UPDATE artifact SET provider = 'gone' WHERE id = ?", (artifact_id(server),))
    ctx.call("get.provider.gone", "GET", f"/api/experimental/artifacts/{artifact_id(server)}")
    ctx.call("update.provider.gone", "PATCH", f"/api/experimental/artifacts/{artifact_id(server)}",
             {"files": {"index.html": "x"}})
    ctx.call("delete.provider.gone", "DELETE", f"/api/experimental/artifacts/{artifact_id(server)}")
    ctx.call("delete.receipt", "DELETE", f"/api/experimental/artifacts/{art}")
    ctx.call("delete.lan", "DELETE", f"/api/experimental/artifacts/{artifact_id(lan)}")
    ctx.call("list.after", "GET", "/api/experimental/artifacts")
    ctx.record_events(filt=lambda e: e.get("type", "").startswith("artifact"))


def folder_project(ctx, permission, script):
    plugin_project(ctx, [{"package": "./plugins/artifact-effect-plugin", "options": {}}], ["artifact-effect-plugin"],
                   script=script, config_extra={"permission": permission})
    write(ctx, "site/index.html", "<h1>Folder</h1>")
    write(ctx, "site/logo.png", PNG)
    write(ctx, "site/sub/app.js", "console.log(1)")
    write(ctx, "site/.env", "SECRET=1")
    write(ctx, "site/node_modules/lib/index.js", "")
    write(ctx, "secret.txt", "secret")
    write(ctx, "keys/index.html", "<h1>Keys</h1>")
    write(ctx, "keys/credentials.json", "{}")
    write(ctx, "app/artifact.json", json.dumps({"assets": "dist"}))
    write(ctx, "app/dist/index.html", "<h1>App</h1>")
    write(ctx, "app/src/main.ts", "")
    os.symlink(os.path.join(ctx.project, "secret.txt"), os.path.join(ctx.project, "app/src/secret.txt"))
    write(ctx, "linkfolder/index.html", "<h1>L</h1>")
    os.symlink(os.path.join(ctx.project, "secret.txt"), os.path.join(ctx.project, "linkfolder/link.txt"))
    write(ctx, "bigfolder/index.html", "")
    write(ctx, "bigfolder/big.bin", b"\0" * (25 * 1024 * 1024 + 1))
    write(ctx, "manifestdir/artifact.json", "{nope")
    outside = os.path.join(ctx.work, "elsewhere-246")
    os.makedirs(os.path.join(outside, "site"), exist_ok=True)
    with open(os.path.join(outside, "site", "index.html"), "w") as f:
        f.write("<h1>Elsewhere</h1>")
    link = os.path.join(ctx.project, "linked")
    if not os.path.lexists(link):
        os.symlink(os.path.join(outside, "site"), link)


def tool(name, call_id, args):
    return {"tools": [{"name": f"opencode_artifact_{name}", "id": call_id, "args": args}]}


@scenario("artifact246", hold_for_title=0, timeout=240)
def a246_tools_directory(ctx):
    """`artifact_create`/`artifact_update` with a `directory`: dotfiles and node_modules skipped, an artifact.json
    reading only what it declares, a symlink refused, a file over 25 MiB refused, a missing folder, a file given as
    one, files and a directory together, neither, a read rule that refuses one file, a folder reached through a
    symlink elsewhere; `artifact_publish` asked on `<destination>:<visibility>` despite `"*": "allow"` (once,
    always, then saved, and a rejection last, which ends the turn), local publishing without asking; the read text
    with omitted files."""
    folder_project(ctx, {"*": "allow", "read": {"*": "allow", "*credentials.json": "deny"}}, [
        tool("create", "call_site", {"title": "Folder", "directory": "site", "provider": "cloud"}),
        tool("create", "call_site_again", {"title": "Folder again", "directory": "site", "provider": "cloud"}),
        tool("create", "call_local", {"title": "Local", "directory": "site", "provider": "local"}),
        tool("create", "call_app", {"title": "App", "directory": "app", "provider": "cloud"}),
        tool("create", "call_both", {"title": "Both", "directory": "site", "files": {"index.html": ""}}),
        tool("create", "call_neither", {"title": "Neither"}),
        tool("create", "call_link", {"title": "Link", "directory": "linkfolder", "provider": "local"}),
        tool("create", "call_big", {"title": "Big", "directory": "bigfolder", "provider": "local"}),
        tool("create", "call_missing", {"title": "Missing", "directory": "nowhere", "provider": "local"}),
        tool("create", "call_file", {"title": "File", "directory": "secret.txt", "provider": "local"}),
        tool("create", "call_keys", {"title": "Keys", "directory": "keys", "provider": "local"}),
        tool("create", "call_manifest", {"title": "Manifest", "directory": "manifestdir", "provider": "local"}),
        tool("create", "call_linked", {"title": "Linked", "directory": "linked", "provider": "local"}),
        # Rejecting a prompt ends the turn, so this comes last.
        tool("create", "call_private", {"title": "Private", "directory": "site", "provider": "cloud",
                                        "visibility": "private"}),
        {"text": "Created."},
    ])
    ctx.start()
    sid = ctx.create_session()
    ctx.settle(f"/api/experimental/artifacts/providers?directory={ctx.project}", timeout=10)
    mark = len(ctx.server.events)
    ctx.prompt(sid, "publish", wait=False)
    decisions = iter(["once", "always", "reject"])

    def decide(request):
        if request["action"] == "artifact_publish":
            return next(decisions, "once")
        return "once"

    answer_permissions(ctx, sid, mark, decide)
    results = tool_results(ctx, sid)
    ctx.rec("results", json.loads(ART_ID.sub("art_<id>", json.dumps(results))))
    _, listed = ctx.call("list", "GET", "/api/experimental/artifacts", record=False)
    items = sorted(((listed or {}).get("data") or []), key=lambda i: i["title"])
    for item in items:
        _, content = ctx.call("get", "GET", f"/api/experimental/artifacts/{item['id']}", record=False)
        data = (content or {}).get("data") or {}
        ctx.rec(f"content.{item['title']}", {"files": sorted((data.get("files") or {}).keys()),
                                             "omitted": data.get("omitted"), "source": data.get("source")})
    ctx.rec("description", create_description(ctx))
    ctx.call("permission.saved", "GET", "/api/permission/saved")

    # The tools read and update: the read text names omitted files, a folder is the whole artifact.
    cloud = next((i for i in items if i["title"] == "Folder"), {"id": "art_missing"})
    os.remove(os.path.join(ctx.project, "site", "logo.png"))
    ctx.set_script([
        tool("read", "call_read", {"id": cloud["id"]}),
        tool("update", "call_update", {"id": cloud["id"], "directory": "site"}),
        tool("read", "call_read_after", {"id": cloud["id"]}),
        {"text": "Updated."},
    ])
    mark = len(ctx.server.events)
    ctx.prompt(sid, "update", wait=False)
    answer_permissions(ctx, sid, mark, lambda r: "once", label="asked.update")
    ctx.rec("results.update", json.loads(ART_ID.sub("art_<id>", json.dumps(tool_results(ctx, sid)[-3:]))))


@scenario("artifact246", hold_for_title=0, timeout=180)
def a246_publish_permission_rules(ctx):
    """`artifact_publish` rules: a pattern naming it allows without asking, a deny refuses before anything is sent,
    and a blanket `"*": "allow"` alone asks (the tools only: the HTTP routes never ask)."""
    plugin_project(ctx, [{"package": "./plugins/artifact-effect-plugin", "options": {"default": "cloud"}}],
                   ["artifact-effect-plugin"], script=[
        tool("create", "call_allowed", {"title": "Allowed", "files": {"index.html": "a"}}),
        tool("create", "call_denied", {"title": "Denied", "files": {"index.html": "d"}, "visibility": "private"}),
        tool("create", "call_bucket", {"title": "Bucket", "files": {"index.html": "b"}, "provider": "bucket"}),
        {"text": "Done."},
    ], config_extra={"permission": {"*": "allow", "artifact_publish": {"*": "ask", "cloud:acct_1:public": "allow",
                                                                     "cloud:acct_1:private": "deny"}}})
    ctx.start()
    sid = ctx.create_session()
    ctx.settle(f"/api/experimental/artifacts/providers?directory={ctx.project}", timeout=10)
    mark = len(ctx.server.events)
    ctx.prompt(sid, "publish", wait=False)
    answer_permissions(ctx, sid, mark, lambda r: "reject")
    ctx.rec("results", json.loads(ART_ID.sub("art_<id>", json.dumps(tool_results(ctx, sid)))))
    ctx.call("create.http.no.ask", "POST", "/api/experimental/artifacts",
             {"title": "HTTP", "files": {"index.html": "h"}, "visibility": "private"})
    _, listed = ctx.call("list", "GET", "/api/experimental/artifacts", record=False)
    ctx.rec("titles", sorted(i["title"] for i in (listed or {}).get("data") or []))


@scenario("artifact246", hold_for_title=0, timeout=180)
def a246_promise_provider(ctx):
    """a Promise plugin provider with 2.4.6's definition (`destination`, a receipt, `read(id, receipt)`): listed,
    create/read/update/delete over HTTP with the receipt passed back, and the failures of `broken`."""
    plugin_project(ctx, [{"package": "./plugins/artifact-plugin", "options": {"default": "pages"}}], ["artifact-plugin"])
    ctx.start()
    ctx.create_session()
    ctx.settle(f"/api/experimental/artifacts/providers?directory={ctx.project}", timeout=10)
    ctx.call("providers", "GET", "/api/experimental/artifacts/providers")
    _, created = ctx.call("create", "POST", "/api/experimental/artifacts",
                          {"title": "Pages", "files": {"index.html": "<b>v1</b>", "assets/app.js": "1"}})
    art = artifact_id(created)
    ctx.call("get.live", "GET", f"/api/experimental/artifacts/{art}")
    ctx.call("update", "PATCH", f"/api/experimental/artifacts/{art}", {"files": {"index.html": "v2"}})
    ctx.call("update.keep.url", "PATCH", f"/api/experimental/artifacts/{art}", {"title": "keep url", "files": {"index.html": "v3"}})
    ctx.call("create.broken", "POST", "/api/experimental/artifacts",
             {"title": "B", "files": {"index.html": "b"}, "provider": "broken"})
    rows(ctx, "rows")
    ctx.call("delete", "DELETE", f"/api/experimental/artifacts/{art}")
    ctx.call("get.deleted", "GET", f"/api/experimental/artifacts/{art}")


class ReadingConsole(ConsoleMock):
    """The Console mock, also listing a published artifact's files (index.html and index.md inlined) and serving
    its blobs, as 2.4.6's live reads need."""

    def __init__(self, **kw):
        super().__init__(**kw)
        self.bytes = {}
        self.published = {}
        self.deleted = set()
        self.gone = False

    def _route(self, h, method, url, body):
        path = url.path
        if path.startswith("/api/artifacts/blobs/") and method == "PUT" and self.artifacts:
            with self.lock:
                self.bytes[path.rsplit("/", 1)[1]] = body
        if path.startswith("/api/artifacts/") and method == "PUT" and not path.startswith("/api/artifacts/blobs/") \
                and self.artifacts and not self.refuse:
            slug = path.rsplit("/", 1)[1]
            with self.lock:
                self.published.setdefault(slug, []).append(body)
                self.deleted.discard(slug)
        if path.startswith("/api/artifacts/") and method == "DELETE" and self.artifacts:
            with self.lock:
                self.deleted.add(path.rsplit("/", 1)[1])
        if method == "GET" and path.endswith("/files") and self.artifacts:
            slug = path.split("/")[3]
            with self.lock:
                revisions = self.published.get(slug)
                if self.gone or not revisions or slug in self.deleted:
                    return h._send(404, {"message": "Not found"})
                files = []
                for f in revisions[-1]["files"]:
                    item = {"path": f["path"], "sha256": f["sha256"]}
                    if f["path"] in ("index.html", "index.md"):
                        item["text"] = self.bytes.get(f["sha256"], b"").decode("utf-8", "replace")
                    files.append(item)
            return h._send(200, {"revision": len(revisions), "files": files})
        if method == "GET" and "/blobs/" in path and self.artifacts:
            sha = path.rsplit("/", 1)[1]
            with self.lock:
                data = self.bytes.get(sha)
            if data is None:
                return h._send(404, {"message": "Not found"})
            h.send_response(200)
            h.send_header("content-type", "application/octet-stream")
            h.send_header("content-length", str(len(data)))
            h.end_headers()
            h.wfile.write(data)
            return None
        return super()._route(h, method, url, body)


def ccall(ctx, console, label, method, path, body=None):
    """A call recorded with the slug suffixes and the mock Console's address masked."""
    status, data = ctx.call(label, method, path, body, record=False)
    value = json.loads(json.dumps({"status": status, "body": data}).replace(f"127.0.0.1:{console.port}", "<host>"))
    ctx.rec(label, masked(value))
    return status, data


def console_reqs(console):
    """The artifact requests Console had, and apart from them its blob uploads and downloads: those run
    concurrently, so their order is a race."""
    with console.lock:
        reqs = [r for r in console.requests if r["path"].startswith("/api/artifacts")]
    main = [r for r in reqs if "/blobs/" not in r["path"]]
    blobs = sorted((r for r in reqs if "/blobs/" in r["path"]), key=json.dumps)
    return masked(main), masked(blobs)


@scenario("artifact246", hold_for_title=0, timeout=240)
def a246_console(ctx):
    """the `console` provider: private audience, the destination pinned to the signed-in workspace (orgID, then a
    key's fingerprint), only index.html or index.md entries, a binary file read live as an omitted blob, an
    artifact.json whose assets folder is all Console gets while the saved copy keeps the rest, an update and delete,
    and an artifact never pinned adopting the destination only once Console has it."""
    console = ReadingConsole(watches=False, artifacts=True)
    try:
        console_boot(ctx, console, flags=["artifacts"])
        ctx.create_session(title="Artifacts")
        ctx.settle("/api/experimental/artifacts/providers")
        ccall(ctx, console, "providers", "GET", "/api/experimental/artifacts/providers")
        _, md = ccall(ctx, console, "create.md", "POST", "/api/experimental/artifacts",
                         {"title": "Report", "files": {"index.md": "# Report\n\nAll good."}})
        ccall(ctx, console, "create.nested", "POST", "/api/experimental/artifacts",
                 {"title": "Guide", "files": {"docs/guide.html": "<h1>Guide</h1>"}, "entry": "docs/guide.html"})
        ccall(ctx, console, "create.public", "POST", "/api/experimental/artifacts",
                 {"title": "Public", "files": {"index.html": "x"}, "visibility": "public"})
        _, site = ccall(ctx, console, "create.bundle", "POST", "/api/experimental/artifacts", {"title": "Site", "files": {
            "artifact.json": json.dumps({"assets": "public"}), "public/index.html": "<h1>Hi</h1>",
            "public/data.txt": "data", "notes.md": "kept here"}})
        ccall(ctx, console, "get.bundle.live", "GET", f"/api/experimental/artifacts/{artifact_id(site)}")
        ccall(ctx, console, "update.md", "PATCH", f"/api/experimental/artifacts/{artifact_id(md)}",
                 {"title": "Report v2", "files": {"index.md": "# v2"}})
        ccall(ctx, console, "get.md.live", "GET", f"/api/experimental/artifacts/{artifact_id(md)}")
        sql(ctx, "UPDATE artifact SET destination = NULL WHERE id = ?", (artifact_id(md),))
        console.gone = True
        ccall(ctx, console, "update.unpinned.gone", "PATCH", f"/api/experimental/artifacts/{artifact_id(md)}",
                 {"files": {"index.md": "# gone"}})
        ccall(ctx, console, "delete.unpinned.gone", "DELETE", f"/api/experimental/artifacts/{artifact_id(md)}")
        console.gone = False
        ccall(ctx, console, "update.adopted", "PATCH", f"/api/experimental/artifacts/{artifact_id(md)}", {"files": {"index.md": "# back"}})
        sql(ctx, "UPDATE artifact SET destination = 'console:elsewhere' WHERE id = ?", (artifact_id(site),))
        ccall(ctx, console, "update.moved", "PATCH", f"/api/experimental/artifacts/{artifact_id(site)}",
                 {"files": {"artifact.json": json.dumps({"assets": "public"}), "public/index.html": "x"}})
        rows(ctx, "rows", host=f"127.0.0.1:{console.port}")
        ccall(ctx, console, "delete.md", "DELETE", f"/api/experimental/artifacts/{artifact_id(md)}")
        main, blobs = console_reqs(console)
        ctx.rec("console.requests", main)
        ctx.rec("console.blobs", blobs)
    finally:
        ctx.stop()
        console.close()
    # A key whose sign-in names no workspace pins its fingerprint, never the key.
    console = ReadingConsole(watches=False, artifacts=True)
    try:
        ctx.set_script([])
        ctx.make_project(config_extra={"permission": {"*": "allow"}, "experimental": {"artifacts": True}})
        ctx.start()
        ctx.call("credential.create", "POST", "/api/credential",
                 {"integrationID": "opencode", "id": "crd_console_mock",
                  "value": {"type": "key", "key": "sk-console-mock", "metadata": {"server": console.url}}}, record=False)
        ctx.create_session(title="Key")
        ctx.settle("/api/experimental/artifacts/providers")
        deadline = time.time() + 30
        while time.time() < deadline:
            _, listed = ctx.call("providers.poll", "GET", "/api/experimental/artifacts/providers", record=False)
            if any(p.get("id") == "console" for p in (listed or {}).get("data") or []):
                break
            time.sleep(0.5)
        ccall(ctx, console, "providers.key", "GET", "/api/experimental/artifacts/providers")
        ccall(ctx, console, "create.key", "POST", "/api/experimental/artifacts", {"title": "Keyed", "files": {"index.html": "k"}})
        fingerprint = hashlib.sha256(b"sk-console-mock").hexdigest()[:12]
        destinations = [r[0] for r in sql(ctx, "SELECT destination FROM artifact")]
        ctx.rec("destination.key", [d.replace(f"127.0.0.1:{console.port}", "<host>") if d else d for d in destinations])
        ctx.rec("fingerprint.matches", [d.endswith(f":key-{fingerprint}") for d in destinations if d])
    finally:
        ctx.stop()
        console.close()
