"""opencode 2.4.6's context usage routes (#68429): `GET /api/experimental/session/{id}/context/usage` (per-step
provider-delta occupancy of the active epoch, buckets, top items, cache, window) and `.../context/raw` (the request's
parts in wire order), each with and without `topItems`/`includeText`/`includePrompt`, while the session's location
is live (the session's own prompt and tools) and after a restart (rebuilt from the stored instruction values)."""
import base64
import json
import os
import sys

from parity.registry import scenario

HERE = os.path.dirname(os.path.abspath(__file__))
PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
PNG_URI = "data:image/png;base64," + base64.b64encode(PNG).decode()


def usage(prompt, completion=5, cached=0):
    u = {"prompt_tokens": prompt, "completion_tokens": completion}
    if cached:
        u["prompt_tokens_details"] = {"cached_tokens": cached}
    return u


def routes(ctx, sid, label="", headers=True):
    """Both routes in every shape. `headers=False` sends no directory header, so nothing boots the location."""
    kw = {} if headers else {"headers": {}}
    base = f"/api/experimental/session/{sid}/context"
    ctx.call(f"{label}usage", "GET", f"{base}/usage", **kw)
    ctx.call(f"{label}usage.top1", "GET", f"{base}/usage?topItems=1", **kw)
    ctx.call(f"{label}usage.text", "GET", f"{base}/usage?topItems=50&includeText=true", **kw)
    ctx.call(f"{label}raw", "GET", f"{base}/raw", **kw)
    ctx.call(f"{label}raw.prompt", "GET", f"{base}/raw?includePrompt=true", **kw)


def restart(ctx, sid):
    """The same state served again: the location isn't live until something boots it."""
    ctx.stop()
    ctx.start()
    routes(ctx, sid, "restarted.", headers=False)


# Code Mode off (`execute` denied) except where a scenario is about it, and the tools whose definitions 2.4.6 changes
# in other batches left out (`classify` and `opencode_session_interrupt` are new, `opencode_models` and
# `automation_create` reworded): the Code Mode catalog and `execute`'s description change on their own too.
OTHER_BATCHES = {"classify": "deny", "opencode_session_interrupt": "deny", "opencode_models": "deny",
                 "automation_create": "deny"}
NO_CODEMODE = {"permission": {"execute": "deny", **OTHER_BATCHES}}


def setup(ctx, script, files=None, config_extra=None, codemode=False):
    ctx.set_script(script)
    extra = dict(config_extra or {})
    extra["permission"] = {**extra.get("permission", {}), **(OTHER_BATCHES if codemode else NO_CODEMODE["permission"])}
    ctx.make_project(files=files, config_extra=extra)
    ctx.start()
    # A fixed title: no title request racing the first step for the session's seqs (a step's `seq`).
    return ctx.create_session(title="Fixed")


@scenario("context246", hold_for_title=0)
def context246_text_and_errors(ctx):
    """Two plain text turns with cached prompt tokens; then a 404 for an unknown session, the query checks
    (`topItems` 1-50 and an integer, the booleans) and the estimated view after a restart."""
    sid = setup(ctx, [
        {"text": "First answer.", "usage": usage(1200, 7)},
        {"text": "Second answer, a little longer than the first one.", "usage": usage(1500, 12, cached=1100)},
    ])
    ctx.call("before.usage", "GET", f"/api/experimental/session/{sid}/context/usage")
    ctx.call("before.raw", "GET", f"/api/experimental/session/{sid}/context/raw")
    ctx.prompt(sid, "Say something.")
    ctx.prompt(sid, "Say something else, please.")
    routes(ctx, sid)
    base = f"/api/experimental/session/{sid}/context"
    for label, path in [
        ("missing.usage", "/api/experimental/session/ses_0000000000000000000000000/context/usage"),
        ("missing.raw", "/api/experimental/session/ses_0000000000000000000000000/context/raw"),
        ("bad.id", "/api/experimental/session/nope/context/usage"),
        ("top.zero", f"{base}/usage?topItems=0"),
        ("top.big", f"{base}/usage?topItems=51"),
        ("top.float", f"{base}/usage?topItems=2.5"),
        ("top.word", f"{base}/usage?topItems=many"),
        ("text.yes", f"{base}/usage?includeText=yes"),
        ("prompt.yes", f"{base}/raw?includePrompt=1"),
        ("text.false", f"{base}/usage?includeText=false&topItems=2"),
    ]:
        ctx.call(label, "GET", path)
    restart(ctx, sid)


@scenario("context246", hold_for_title=0)
def context246_tools_and_media(ctx):
    """A prompt with an inline image, then shell, a read of a text file and a read of an image in one step, and a
    reply: the shell, files and media buckets, the merged call and result items, the media count and sizes."""
    files = {"notes.txt": "line one\nline two\nline three\n" * 20}
    sid = setup(ctx, [
        {"tools": [
            {"name": "shell", "id": "call_shell", "args": {"command": "echo hello from the shell", "description": "Echo"}},
            {"name": "read", "id": "call_notes", "args": {"path": "$PROJECT/notes.txt"}},
            {"name": "read", "id": "call_image", "args": {"path": "$PROJECT/shot.png"}},
        ], "usage": usage(3000, 40)},
        {"text": "All three done.", "usage": usage(5200, 9, cached=2900)},
    ], files=files)
    with open(os.path.join(ctx.project, "shot.png"), "wb") as f:
        f.write(PNG)
    ctx.prompt(sid, "Look at [Image 1] and run things.",
               files=[{"uri": PNG_URI, "name": "pasted.png", "mention": {"start": 8, "end": 17, "text": "[Image 1]"}}])
    routes(ctx, sid)
    restart(ctx, sid)


@scenario("context246", hold_for_title=0)
def context246_media_blobs(ctx):
    """`experimental.media_blob` on: the prompt image and the read image are stored as blobs and sized from their
    rows (bytes and dimensions), never loaded."""
    sid = setup(ctx, [
        {"tools": [{"name": "read", "id": "call_image", "args": {"path": "$PROJECT/shot.png"}}], "usage": usage(2000, 20)},
        {"text": "An image.", "usage": usage(3700, 4)},
    ], config_extra={"experimental": {"media_blob": True}})
    with open(os.path.join(ctx.project, "shot.png"), "wb") as f:
        f.write(PNG)
    ctx.prompt(sid, "What is in @shot.png",
               files=[{"uri": PNG_URI, "name": "shot.png", "mention": {"start": 11, "end": 20, "text": "@shot.png"}}])
    routes(ctx, sid)
    restart(ctx, sid)


def _echo_mcp(codemode):
    server = os.path.join(HERE, "fake_mcp.py")
    entry = {"type": "local", "command": [sys.executable, server, "--echo"], "timeout": {"startup": 10000}}
    if not codemode:
        entry["codemode"] = False
    return {"mcp": {"servers": {"fake": entry}}, "permission": {"*": "allow"}}


def _mcp_connected(ctx, timeout=15):
    import time
    deadline = time.time() + timeout
    while time.time() < deadline:
        _, _, data = ctx.server.request("GET", f"/api/mcp?directory={ctx.project}",
                                        headers={"x-opencode-directory": ctx.project})
        if "connected" in json.dumps(data):
            return
        time.sleep(0.2)


@scenario("context246", hold_for_title=0)
def context246_mcp_direct(ctx):
    """An MCP server whose tools are direct (`codemode: false`): its tools are listed with the definitions and a
    direct call counts as tool work."""
    sid = setup(ctx, [
        {"tools": [{"name": "fake_typed", "id": "call_typed", "args": {"count": 3, "tags": ["a", "b"]}}],
         "usage": usage(2500, 15)},
        {"text": "Echoed.", "usage": usage(2700, 3, cached=2400)},
    ], config_extra=_echo_mcp(False))
    _mcp_connected(ctx)
    ctx.prompt(sid, "Call the MCP tool.")
    routes(ctx, sid)
    restart(ctx, sid)


@scenario("context246", hold_for_title=0)
def context246_codemode(ctx):
    """Code Mode: an execute program that only reads (files), one that only runs the shell (shell), and one that calls
    an MCP tool and reads (codemode, with in and out tokens). Until S6 brings 2.4.6's `execute` description, the
    tool definitions' size (and what follows from it) differs by that text alone."""
    with_files = {"a.txt": "alpha\n" * 30, "b.txt": "beta\n" * 10}
    reads = "const a = await tools.read({ path: 'a.txt' })\nconst b = await tools.read({ path: 'b.txt' })\nreturn [a, b]"
    shells = "return await tools.shell({ command: 'echo from code mode', description: 'Echo' })"
    mixed = "const r = await tools.fake.open({ count: 2 })\nconst a = await tools.read({ path: 'a.txt' })\nreturn [r, a]"
    sid = setup(ctx, [
        {"tools": [{"name": "execute", "id": "call_reads", "args": {"code": reads}}], "usage": usage(4000, 30)},
        {"tools": [{"name": "execute", "id": "call_shells", "args": {"code": shells}}], "usage": usage(4600, 25, cached=3900)},
        {"tools": [{"name": "execute", "id": "call_mixed", "args": {"code": mixed}}], "usage": usage(5000, 28, cached=4500)},
        {"text": "Programs ran.", "usage": usage(5600, 6, cached=4900)},
    ], files=with_files, config_extra=_echo_mcp(True), codemode=True)
    _mcp_connected(ctx)
    ctx.prompt(sid, "Run the programs.")
    routes(ctx, sid)
    restart(ctx, sid)


@scenario("context246", hold_for_title=0)
def context246_skill(ctx):
    """A project skill loaded with the skill tool: the skill guidance in the prompt and the loaded skill both count as
    skills."""
    skill = "---\nname: demo\ndescription: A demo skill.\n---\n\n# Demo\n\n" + "Follow these steps carefully.\n" * 15
    sid = setup(ctx, [
        {"tools": [{"name": "skill", "id": "call_skill", "args": {"id": "demo"}}], "usage": usage(2200, 10)},
        {"text": "Skill loaded.", "usage": usage(2900, 4, cached=2100)},
    ], files={".opencode/skill/demo/SKILL.md": skill})
    ctx.prompt(sid, "Load the demo skill.")
    routes(ctx, sid)
    restart(ctx, sid)


@scenario("context246", hold_for_title=0)
def context246_compaction(ctx):
    """Two turns, a manual compaction (a new epoch: only the checkpoint and what follows count), then another
    turn."""
    sid = setup(ctx, [
        {"text": "First.", "usage": usage(1800, 6)},
        {"text": "Second, after a read.", "usage": usage(2600, 8, cached=1700)},
        {"text": "Compacted summary of the work so far.", "usage": usage(2700, 20)},
        {"text": "Third, after compaction.", "usage": usage(1300, 7)},
    ])
    ctx.prompt(sid, "one")
    ctx.prompt(sid, "two")
    routes(ctx, sid, "before.")
    mark = len(ctx.server.events)
    ctx.call("compact", "POST", f"/api/session/{sid}/compact", {})
    ctx.wait_idle(sid, start=mark)
    routes(ctx, sid, "compacted.")
    ctx.prompt(sid, "three")
    routes(ctx, sid)
    restart(ctx, sid)
