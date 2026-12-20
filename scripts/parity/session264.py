"""opencode 2.6.4's session and runner (batch S3 of the 2.6.4 catch-up): the cross-session tools
`opencode.session.create` and `opencode.session.prompt` with the origin notice before a prompt from another session
(#71503), a child refused once its parent's folder is gone (#70244), and the built-in agents at depth 2 (general
without its `subagent` deny, explore's new description, #70264, #69570).

Compared against the official 2.6.4 binary. No scenario turns on `all` or `machines`."""
import shutil
import time

from parity.codemode230 import execute
from parity.registry import scenario


def _quiet(event):
    """Events without `session.created` and the instruction hashes, which carry the binary's version and the prompt
    texts other batches of the catch-up port."""
    return event.get("type") not in ("session.created", "session.instructions.updated")


def _user_messages(ctx, sid):
    """The session's user messages: text and metadata."""
    data = ctx.data("messages.raw", "GET", f"/api/session/{sid}/message", record=False)
    items = data.get("items", data) if isinstance(data, dict) else data
    return [{"text": m.get("text"), "metadata": m.get("metadata")} for m in items or [] if m.get("type") == "user"]


@scenario("session264", hold_for_title=0)
def session264_cross_session(ctx):
    """A Code Mode script creates a session in a subdirectory, is refused a missing directory and a subagent, fails
    to prompt an unknown session, and queues a prompt to itself. The queued prompt names its origin, and the next
    request has "[From session … — respond normally here, do not reply back unless asked]" before it."""
    code = "\n".join([
        "const made = await tools.opencode.session.create({ title: \"side\", directory: \"sub\" })",
        "const missing = await tools.opencode.session.create({ directory: \"nowhere\" }).then(() => \"made\", (e) => e.message)",
        "const explore = await tools.opencode.session.create({ agent: \"explore\" }).then(() => \"made\", (e) => e.message)",
        "const unknown = await tools.opencode.session.prompt({ sessionID: \"ses_missing\", text: \"hi\" }).then(() => \"sent\", (e) => e.message)",
        "const queued = await tools.opencode.session.prompt({ sessionID, text: \"note to self\", queue: true })",
        "return [made.sessionID.startsWith(\"ses_\"), made.directory.endsWith(\"/sub\"), missing, explore, unknown, queued]",
    ])
    ctx.set_script([
        {"tools": [execute(code, "call_cross")]},
        {"text": "Done."},
        {"text": "Noted."},
    ])
    ctx.make_project(files={"sub/keep.txt": "x\n"}, config_extra={"permission": {"*": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, "make a session", wait=False)
    deadline = time.time() + 60
    while len(ctx.mock.main_requests()) < 3 and time.time() < deadline:
        time.sleep(0.2)
    if len(ctx.mock.main_requests()) < 3:
        ctx.wait_idle(sid, start=mark)
    time.sleep(2.0)  # the queued turn's answer settles
    ctx.rec("requests", len(ctx.mock.main_requests()))
    ctx.rec("user-messages", _user_messages(ctx, sid))
    sessions = ctx.data("sessions.raw", "GET", "/api/session", record=False)
    items = sessions.get("items", sessions) if isinstance(sessions, dict) else sessions
    ctx.rec("sessions", sorted(((s.get("title") or "")[:4] == "side", (s.get("location") or {}).get("directory"),
                                s.get("agent"), s.get("parentID")) for s in items or []))
    ctx.record_llm()


@scenario("session264", hold_for_title=0)
def session264_folder_gone(ctx):
    """A child of a session whose folder was removed outside opencode is refused with a 400 naming the folder."""
    ctx.set_script([{"text": "Hi."}])
    ctx.make_project(files={"wt/keep.txt": "x\n"})
    ctx.start()
    parent = ctx.create_session("parent.create", location={"directory": f"{ctx.project}/wt"})
    ctx.call("child.create", "POST", "/api/session", {"parentID": parent, "title": "child"})
    shutil.rmtree(f"{ctx.project}/wt")
    ctx.call("orphan.create", "POST", "/api/session", {"parentID": parent, "title": "orphan"})


@scenario("session264", hold_for_title=0)
def session264_agents(ctx):
    """The built-in agents: general may delegate (two levels deep by default), and explore has its 2.6.4
    description."""
    ctx.set_script([{"text": "Hi."}])
    ctx.make_project()
    ctx.start()
    ctx.create_session()
    for name in ("general", "explore"):
        ctx.call(f"agent.{name}", "GET", f"/api/agent/{name}")
