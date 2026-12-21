"""opencode 2.6.4's session asset index (batch S21 of the 2.6.4 catch-up, #69730, `experimental.session_asset`):
`experimental.session.asset` lists the images, videos, audio files and documents a session shows (sent files, path
attachments, tool output, files written, files replies name, generated media), filtered by type, source and message,
distinct, paged both ways, with counts and before a staged revert; the index follows a listed session's events
(`session.asset.added/updated/removed`, a committed revert). With the flag off in the server's base configuration (a
project's own config doesn't turn it on) the route is a 503 once its query decodes.

Compared against the official 2.6.4 binary. Environments other than the server's own (workspaces) are covered by
ocd's own tests only."""
import base64
import json
import os
import pathlib
import time

from parity.registry import scenario

PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
GIF = "R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw=="
PDF = base64.b64encode(b"%PDF-1.7").decode()
DOCX = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
SID = "ses_000000000000assetassetasse"


def base_config(ctx, experimental):
    """The server's base configuration (`<XDG_CONFIG_HOME>/opencode/opencode.json`)."""
    folder = os.path.join(ctx.state, "config", "opencode")
    os.makedirs(folder, exist_ok=True)
    with open(os.path.join(folder, "opencode.json"), "w") as f:
        json.dump({"experimental": experimental}, f)


def write(ctx, rel, text):
    path = os.path.join(ctx.project, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    return path


def url(path):
    return pathlib.Path(path).as_uri()


def tool(call, name, input, content, status="completed"):
    state = {"status": status, "input": input, "content": content}
    if status == "error":
        state["error"] = {"type": "unknown", "message": "nope"}
    return {"type": "tool", "id": call, "name": name, "executed": True, "state": state,
            "time": {"created": 110, "ran": 111, "completed": 112}}


def assistant(mid, content, completed=True):
    message = {"id": mid, "type": "assistant", "agent": "build", "model": {"providerID": "test", "id": "test"},
               "content": content, "time": {"created": 110}}
    if completed:
        message["finish"] = "stop"
        message["time"]["completed"] = 120
    return message


def messages(ctx):
    """One session's worth of media, in every place 2.6.4 finds it."""
    inline = {"type": "inline"}
    p = ctx.project
    generated = os.path.join(ctx.work, "generated", "cat.png")
    os.makedirs(os.path.dirname(generated), exist_ok=True)
    with open(generated, "w") as f:
        f.write("image")
    for rel, text in [("clip.mp4", "video"), ("out/still.png", "image"), ("out/render.png", "image"),
                      ("out/extra.wav", "audio"), ("plan.docx", "doc"), ("paper.pdf", "pdf"), ("letter.rtf", "rtf"),
                      ("notes.md", "md"), ("take.mov", "video"), ("slides.pptx", "pptx")]:
        write(ctx, rel, text)
    return [
        {"id": "msg_a", "type": "user", "text": "Look",
         "files": [
             {"data": PNG, "mime": "image/png", "source": inline, "name": "shot.png"},
             {"data": PNG, "mime": "image/png", "source": inline, "name": "copy.png"},
             {"data": GIF, "mime": "video/mp4", "source": inline, "name": "demo.mp4"},
             {"data": GIF, "mime": "text/plain", "source": inline, "name": "notes.txt"},
             {"data": GIF, "mime": "image/gif", "source": {"type": "uri", "uri": url(os.path.join(p, "out", "still.png"))}},
             {"data": PDF, "mime": "application/pdf", "source": inline, "name": "brief.pdf"},
         ],
         "metadata": {"attachments": [
             {"name": "plan.docx", "mime": DOCX, "path": os.path.join(p, "plan.docx")},
             {"name": "notes.md", "mime": "text/plain", "path": os.path.join(p, "notes.md")},
             "broken",
             {"name": "take.mov", "mime": "video/quicktime", "path": os.path.join(p, "take.mov")},
         ]},
         "time": {"created": 100}},
        assistant("msg_b", [
            tool("call_read", "read", {}, [{"type": "text", "text": "Read it"},
                                           {"type": "file", "uri": f"data:image/gif;base64,{GIF}", "mime": "image/gif"}]),
            tool("call_write", "write", {"path": "out/render.png", "content": ""}, [{"type": "text", "text": "Wrote it"}]),
            tool("call_pdf", "read", {"path": os.path.join(p, "paper.pdf")},
                 [{"type": "text", "text": "PDF read successfully"},
                  {"type": "file", "uri": f"data:application/pdf;base64,{PDF}", "mime": "application/pdf",
                   "name": os.path.join(p, "paper.pdf")}]),
            tool("call_rtf", "read", {"path": os.path.join(p, "letter.rtf")}, [{"type": "text", "text": "{\\rtf1 Hi}"}]),
            tool("call_failed", "read", {"path": os.path.join(p, "clip.mp4")},
                 [{"type": "file", "uri": f"data:image/gif;base64,{GIF}", "mime": "image/gif"}], status="error"),
            {"type": "text", "text": "Rendered `clip.mp4` and `/out/still.png` (also `project/out/still.png`), "
                                     "not missing.mp4 or @shot.png. See `slides.pptx`."},
            {"type": "text", "text": f"Again: clip.mp4, in `{os.path.join(p, 'out')}{os.sep}`"},
            {"type": "text", "text": "Then `extra.wav`\n```sh\nopen take.mov\n```"},
        ]),
        {"id": "msg_c", "type": "synthetic",
         "text": f"Image request finished. Saved image: {generated} (test/image).",
         "metadata": {"source": "generate_image", "state": "completed"}, "time": {"created": 100}},
        # Not finished, so what it names isn't read yet.
        assistant("msg_d", [{"type": "text", "text": "Rendering `clip.mp4`"}], completed=False),
        {"id": "msg_e", "type": "user", "text": "Later",
         "files": [{"data": GIF, "mime": "image/gif", "source": {"type": "uri", "uri": url(os.path.join(p, "gone.gif"))}}],
         "time": {"created": 100}},
    ]


def imported(ctx):
    template = ctx.data("template", "POST", "/api/session", {"location": {"directory": ctx.project}, "title": "Media"})
    ctx.booted()
    ctx.call("import", "POST", "/api/experimental/session/import",
             {"info": {**template, "id": SID}, "location": {"directory": ctx.project}, "messages": messages(ctx)})
    return SID


def asset(ctx, label, query=""):
    status, data = ctx.call(label, "GET", f"/api/experimental/session/{SID}/asset{query}")
    return data if status == 200 else {}


def asset_events(ctx, label, start):
    ctx.rec(label, [e for e in ctx.server.events[start:] if e.get("type", "").startswith("session.asset.")])


@scenario("asset264")
def asset264_off(ctx):
    """session_asset off in the base configuration: the query decodes first (a positive integer `limit`, a
    `<seq>.<position>` cursor, the order, the types), then a 503; a project's own config doesn't turn it on."""
    ctx.make_project(config_extra={"experimental": {"session_asset": True}})
    ctx.start()
    sid = ctx.create_session()
    for query in ["", "?limit=0", "?limit=-1", "?limit=", "?limit=abc", "?limit=1.5", "?limit=1e2", "?cursor=abc",
                  "?cursor=1.", "?cursor=1.2", "?limit=0&cursor=x", "?order=bad&limit=0", "?type=bad", "?source=bad",
                  "?distinct=maybe", "?counts=1", "?limit=3&cursor=10.2&order=desc&type=image&counts=true"]:
        ctx.call(f"asset{query}", "GET", f"/api/experimental/session/{sid}/asset{query}")
    ctx.call("asset.missing", "GET", "/api/experimental/session/ses_000000000000missingmissing/asset?limit=2")


@scenario("asset264")
def asset264_list(ctx):
    """session_asset on: an imported session's media listed whole, distinct, by type, by source and message, paged
    both ways, with counts, again unchanged, and before a staged revert; a missing session's 404."""
    ctx.make_project()
    # After the project: making it clears the state folder.
    base_config(ctx, {"session_asset": True, "media_blob": True})
    ctx.start()
    imported(ctx)
    start = len(ctx.server.events)
    all_ = asset(ctx, "all")
    # The first list publishes what it indexed, in order.
    time.sleep(0.5)
    asset_events(ctx, "events.indexed", start)
    asset(ctx, "again")
    asset(ctx, "distinct", "?distinct=true")
    asset(ctx, "videos", "?type=video")
    asset(ctx, "documents", "?type=document&counts=true")
    asset(ctx, "replies", "?source=reply&messageID=msg_b")
    asset(ctx, "attachments", "?source=user&distinct=true&type=video&type=document")
    first = asset(ctx, "first", "?limit=3")
    nxt = (first.get("cursor") or {}).get("next")
    if nxt:
        asset(ctx, "second", f"?limit=3&cursor={nxt}")
    newest = asset(ctx, "newest", "?order=desc&limit=5")
    nxt = (newest.get("cursor") or {}).get("next")
    if nxt:
        asset(ctx, "older", f"?order=desc&limit=5&cursor={nxt}")
    asset(ctx, "visual", "?type=image&type=video&distinct=true&counts=true")
    asset(ctx, "far", "?cursor=999999.0")
    ctx.call("revert.stage", "POST", f"/api/session/{SID}/revert/stage", {"messageID": "msg_c", "files": False})
    asset(ctx, "reverted")
    ctx.call("asset.missing", "GET", "/api/experimental/session/ses_000000000000missingmissing/asset")
    ctx.rec("listed", len(all_.get("data", [])))


@scenario("asset264")
def asset264_events(ctx):
    """A listed session's index follows its events: a committed revert removes the rows of the messages it deleted
    (`session.asset.removed`), and a file that appears is added when the session next changes."""
    ctx.make_project()
    # After the project: making it clears the state folder.
    base_config(ctx, {"session_asset": True})
    ctx.start()
    inline = {"type": "inline"}
    template = ctx.data("template", "POST", "/api/session", {"location": {"directory": ctx.project}, "title": "Media"})
    ctx.booted()
    ctx.call("import", "POST", "/api/experimental/session/import", {
        "info": {**template, "id": SID}, "location": {"directory": ctx.project},
        "messages": [
            {"id": "msg_a", "type": "user", "text": "Look", "files": [{"data": PNG, "mime": "image/png", "source": inline}],
             "time": {"created": 100}},
            assistant("msg_b", [{"type": "text", "text": "Rendered `clip.mp4`"}]),
            {"id": "msg_c", "type": "user", "text": "One more", "files": [{"data": GIF, "mime": "image/gif", "source": inline}],
             "time": {"created": 130}},
        ]})
    start = len(ctx.server.events)
    asset(ctx, "before")
    # What the first list indexed reaches the event stream a little after its answer in 2.6.4.
    time.sleep(1.0)
    asset_events(ctx, "events.indexed", start)
    start = len(ctx.server.events)
    ctx.call("revert.stage", "POST", f"/api/session/{SID}/revert/stage", {"messageID": "msg_c", "files": False})
    ctx.call("revert.commit", "POST", f"/api/session/{SID}/revert/commit", {})
    ctx.wait_for("session.asset.removed", timeout=10, start=start)
    asset_events(ctx, "events.reverted", start)
    asset(ctx, "after")
    write(ctx, "clip.mp4", "video")
    start = len(ctx.server.events)
    ctx.call("rename", "PATCH", f"/api/session/{SID}", {"title": "Renamed"})
    # The file was checked when the session was first listed, so nothing names it again until the reply changes.
    time.sleep(1.0)
    asset_events(ctx, "events.renamed", start)
    asset(ctx, "renamed")
