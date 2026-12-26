"""opencode 2.6.4's core opt-ins (batch S20 of the 2.6.4 catch-up): `media_blob` on the blob store (#67909: session
media as read-only files under `<data>/blobs` with a `blob_v2` row per session linked through `blob_ref_v2`, text kept
inline, the request naming each pasted attachment's stored file, and a referenced blob refusing deletion with 409), and
`no_project`'s scratch folders (#71430: `experimental.location.scratch` makes `<data>/scratch/<uuid>`, which is its
own hidden project, and a session there moves into a listed project).

Compared against the official 2.6.4 binary. `idle_compaction` was never compared here (it needs an hour of cache
lifetime to pass) and is gone as in 2.6.7; `console_watches` would need the Console; and the `machines` home key check
is never run here: no scenario turns `machines` on."""
import base64
import os
import re
import sqlite3
import time

from parity.artifact import database
from parity.media import PNG, PNG_URI, REFS, first_user, reads, rows
from parity.registry import scenario

ON = {"experimental": {"media_blob": True}}
TEXT_URI = "data:text/plain;base64," + base64.b64encode(b"workspace notes\n").decode()
# The blob store removes released files every 5 seconds.
RECLAIM = 6.5
UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}")


def blob_folder(ctx):
    return os.path.join(ctx.state, "data", "opencode", "blobs")


def blobs(ctx, label):
    """`blob_v2` rows (without their random IDs and times), session refs with their row's hash, how many rows the
    legacy `blob` table has, and the files in the blob folder with their permission bits."""
    con = sqlite3.connect(database(ctx))
    try:
        b = con.execute("SELECT session_id, hash, mime, bytes, name, width, height FROM blob_v2 "
                        "ORDER BY session_id, hash, name").fetchall()
        r = con.execute("SELECT r.session_id, r.message_id, b.hash, r.seq FROM blob_ref_v2 r "
                        "JOIN blob_v2 b ON b.id = r.blob_id ORDER BY r.session_id, r.seq, r.message_id").fetchall()
        legacy = con.execute("SELECT count(*) FROM blob").fetchone()[0]
    finally:
        con.close()
    folder = blob_folder(ctx)
    files = []
    if os.path.isdir(folder):
        files = sorted([name, oct(os.stat(os.path.join(folder, name)).st_mode & 0o777)] for name in os.listdir(folder))
    ctx.rec(label, {"blob_v2": [list(x) for x in b], "blob_ref_v2": [list(x) for x in r], "blob": legacy,
                    "files": files})


def setup(ctx, config=ON):
    ctx.set_script([
        {"tools": [{"name": "read", "id": "call_read", "args": {"path": "$PROJECT/shot.png"}}]},
        {"text": "A pixel."},
        {"text": "Again."},
    ])
    ctx.make_project(config_extra=config)
    with open(os.path.join(ctx.project, "shot.png"), "wb") as f:
        f.write(PNG)
    ctx.start()


@scenario("optin264")
def optin264_media_blob_store(ctx):
    """media_blob on: a pasted image and a read tool's image share one read-only file and one `blob_v2` row for the
    session; a text attachment stays inline; reads hydrate or keep refs as before; the request names the image's
    stored file ("The attached file ... is also saved, read-only, at ..."), and again on the next turn."""
    setup(ctx)
    sid = ctx.create_session()
    ctx.prompt(sid, "What is in [Image 1]", files=[
        {"uri": PNG_URI, "name": "shot.png", "mention": {"start": 11, "end": 20, "text": "[Image 1]"}},
        {"uri": TEXT_URI, "name": "notes.txt"},
    ])
    blobs(ctx, "blobs")
    rows(ctx, "rows", sid)
    reads(ctx, "read", sid, first_user(ctx, sid))
    ctx.prompt(sid, "And now?")
    ctx.record_llm()


@scenario("optin264")
def optin264_media_blob_in_use(ctx):
    """A blob a pending prompt references answers `409 ConflictError` on delete; once the prompt is cancelled its row
    is gone (404) and the file is removed when the store next reclaims released bytes."""
    setup(ctx)
    sid = ctx.create_session()
    ctx.call("pending", "POST", f"/api/session/{sid}/prompt",
             {"text": "later", "files": [{"uri": PNG_URI, "name": "later.png"}], "resume": False})
    blobs(ctx, "blobs.pending")
    _, listed = ctx.call("list", "GET", f"/api/experimental/blob?sessionID={sid}", record=False)
    ids = [b["id"] for b in (listed or {}).get("data", [])]
    ctx.rec("listed", len(ids))
    for i in ids:
        status, body = ctx.call("remove", "DELETE", f"/api/experimental/blob/{i}", record=False)
        if isinstance(body, dict) and body.get("data", {}).get("resource") == i:
            body["data"]["resource"] = "<blob>"
        if isinstance(body, dict) and isinstance(body.get("data", {}).get("message"), str):
            body["data"]["message"] = body["data"]["message"].replace(i, "<blob>")
        ctx.rec("remove", {"status": status, "body": body})
    _, inbox = ctx.call("inbox", "GET", f"/api/session/{sid}/inbox", record=False)
    for item in (inbox or {}).get("data", []):
        ctx.call("cancel", "DELETE", f"/api/session/{sid}/inbox/{item['id']}")
    for i in ids:
        status, _ = ctx.call("get", "GET", f"/api/experimental/blob/{i}", record=False)
        ctx.rec("get.cancelled", status)
    time.sleep(RECLAIM)
    blobs(ctx, "blobs.cancelled")


def scratch(ctx, label, headers):
    """POST experimental.location.scratch, the folder recorded relative to `<data>/scratch` with its UUID replaced,
    plus its permission bits."""
    status, _, body = ctx.server.request("POST", "/api/experimental/location/scratch", headers=headers)
    directory = (body or {}).get("directory") if isinstance(body, dict) else None
    shown = body
    if directory:
        root = os.path.join(ctx.state, "data", "opencode", "scratch")
        rel = os.path.relpath(directory, os.path.realpath(root))
        shown = {**body, "directory": UUID.sub("<uuid>", rel)}
        shown["mode"] = oct(os.stat(directory).st_mode & 0o777)
    ctx.rec(label, {"status": status, "body": shown})
    return directory


@scenario("optin264")
def optin264_no_project_scratch(ctx):
    """no_project on: each scratch location is a new private folder under `<data>/scratch` whose session belongs to its
    own `scratch-<uuid>` project, never listed or editable as a project; a session there moves into a listed folder."""
    ctx.set_script([])
    ctx.make_project(config_extra={"experimental": {"no_project": True}})
    target = os.path.join(ctx.work, "target")
    os.makedirs(target, exist_ok=True)
    target = os.path.realpath(target)
    ctx.start()
    ctx.booted()
    headers = {"x-opencode-directory": ctx.project}
    first = scratch(ctx, "scratch.first", headers)
    second = scratch(ctx, "scratch.second", headers)
    ctx.rec("scratch.distinct", first != second)
    sessions = []
    for directory in (first, second):
        if not directory:
            continue
        status, _, body = ctx.server.request("POST", "/api/session", {"location": {"directory": directory}}, headers=headers)
        info = (body or {}).get("data", {}) if isinstance(body, dict) else {}
        project = info.get("projectID", "")
        ctx.rec("session.create", {"status": status, "scratch": project.startswith("scratch-"),
                                   "project-matches-folder": project == "scratch-" + os.path.basename(directory),
                                   "location": info.get("location", {}).get("directory") == directory})
        sessions.append(info)
    _, _, projects = ctx.server.request("GET", "/api/project?archived=true", headers=headers)
    ctx.rec("project.list.scratch", [p.get("id", "").startswith("scratch-") for p in projects or [] if isinstance(p, dict)])
    if sessions:
        pid = sessions[0].get("projectID")
        status, _, body = ctx.server.request("PATCH", f"/api/project/{pid}", {"name": "x"}, headers=headers)
        if isinstance(body, dict) and isinstance(body.get("data"), dict):
            body["data"] = {k: (v.replace(pid, "<project>") if isinstance(v, str) else v) for k, v in body["data"].items()}
        ctx.rec("project.update", {"status": status, "body": body})
        sid = sessions[0].get("id")
        status, _, _ = ctx.server.request("POST", f"/api/session/{sid}/move", {"directory": target}, headers=headers)
        ctx.rec("move", status)
        moved = {}
        for _ in range(100):
            _, _, got = ctx.server.request("GET", f"/api/session/{sid}", headers=headers)
            moved = (got or {}).get("data", {}) if isinstance(got, dict) else {}
            if moved.get("location", {}).get("directory") == target:
                break
            time.sleep(0.1)
        ctx.rec("moved", {"location": moved.get("location", {}).get("directory") == target,
                          "scratch": str(moved.get("projectID", "")).startswith("scratch-")})
        _, _, projects = ctx.server.request("GET", "/api/project", headers=headers)
        ctx.rec("project.list.target", any(isinstance(p, dict) and target in (p.get("worktree"), p.get("canonical"))
                                           for p in projects or []))
