"""opencode 2.4.6 Code Mode REPL (`experimental.codemode_repl`, opt-in, with `full_codemode`): top-level bindings
persist across `execute` calls and can be redeclared, the execute description says so, the REPL state is saved in
SQLite (`codemode_repl_session`) and survives a server restart, a fork carries it, a revert past it and a removal drop
it, and once the REPL is empty after a compaction or an execute call the next step gets the "Code Mode REPL reset"
notice, once. The saved state's bytes differ by design (2.4.6 saves its own interpreter's snapshot, the port its own),
so only what the model and the API see is compared, plus which rows exist."""
import json
import sqlite3
import time

from parity.artifact import database
from parity.codemode230 import execute
from parity.registry import scenario

FLAG = {"experimental": {"full_codemode": True, "codemode_repl": True}}

REPL_LINE = "Persistent REPL: "  # "This is a persistent JavaScript REPL" before 2.5.1
NOTICE = "The Code Mode REPL is empty"


def _messages(ctx, sid, label):
    """The session's execute results (in order) and its synthetic messages."""
    messages = ctx.data(label, "GET", f"/api/session/{sid}/message?order=asc", record=False) or []
    if not isinstance(messages, list):
        ctx.rec(label, messages)
        return
    tools = []
    for m in messages:
        for part in m.get("content", []) if m.get("type") == "assistant" else []:
            if part.get("type") == "tool":
                state = part.get("state", {})
                tools.append({"id": part.get("id"), "status": state.get("status"),
                              "content": state.get("content"), "error": state.get("error")})
    ctx.rec(label + ".tools", tools)
    ctx.rec(label + ".synthetic", [{k: m.get(k) for k in ("text", "description", "metadata")}
                                   for m in messages if m.get("type") == "synthetic"])


def _saved(ctx, label, *sessions):
    """Whether each session has a saved REPL state, and its mode."""
    path = database(ctx)
    out = {}
    con = sqlite3.connect(path) if path else None
    try:
        for i, sid in enumerate(sessions):
            row = con.execute("SELECT metadata FROM codemode_repl_session WHERE session_id = ?", (sid,)).fetchone() if con else None
            out[f"s{i}"] = None if row is None else (json.loads(row[0] or "{}") or {}).get("mode")
    finally:
        if con:
            con.close()
    ctx.rec(label, out)


def _description(ctx):
    """Whether the execute description the model got carried the REPL line."""
    out = []
    for request in ctx.mock.main_requests():
        body = request.get("body", request) if isinstance(request, dict) else {}
        for tool in body.get("tools", []) or []:
            fn = tool.get("function", {})
            if fn.get("name") == "execute":
                text = fn.get("description", "")
                out.append({"repl": REPL_LINE in text, "fresh": "Each call is a fresh program" in text})
    ctx.rec("execute.description", out[:1])


def _notices(ctx):
    """For each main request, whether it carried the empty-REPL notice."""
    ctx.rec("llm.notice", [NOTICE in json.dumps(r) for r in ctx.mock.main_requests()])


def _users(ctx, sid):
    messages = ctx.data("find", "GET", f"/api/session/{sid}/message?order=asc", record=False) or []
    return [m["id"] for m in messages if isinstance(m, dict) and m.get("type") == "user"]


def _compact(ctx, sid):
    mark = len(ctx.server.events)
    ctx.call("compact", "POST", f"/api/session/{sid}/compact", {})
    ctx.wait_idle(sid, start=mark, timeout=60)


@scenario("repl246", hold_for_title=0, timeout=240)
def repl246_bindings(ctx):
    """Bindings persist across execute calls (in later steps and later prompts), `const` and `let` are redeclared, a
    cell's errors leave earlier bindings in place, and a call without declarations still runs in the REPL."""
    ctx.set_script([
        {"tools": [execute("const x = 41\nlet note = \"kept\"\nfunction twice(n) { return n * 2 }\nreturn x", "call_1")]},
        {"tools": [execute("return [x + 1, note, twice(x)]", "call_2")]},
        {"text": "Defined."},
        {"tools": [execute("const x = 1\nlet note = \"again\"\nreturn [x, note]", "call_3")]},
        {"tools": [execute("const broken = 1\nthrow new Error(\"boom\")", "call_4")]},
        {"tools": [execute("return [x, note, typeof twice]", "call_5")]},
        {"text": "Redeclared."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="REPL")
    ctx.prompt(sid, "declare", timeout=90)
    ctx.prompt(sid, "redeclare", timeout=90)
    _messages(ctx, sid, "messages")
    _saved(ctx, "saved", sid)
    _description(ctx)
    _notices(ctx)
    ctx.record_llm()


@scenario("repl246", hold_for_title=0, timeout=300)
def repl246_compaction_restart(ctx):
    """A REPL with state: a compaction keeps it (no notice), and so does a server restart. A session that never
    declared anything: after a compaction the next step gets the notice, once."""
    ctx.set_script([
        {"tools": [execute("const kept = 5\nreturn kept", "call_kept")]},
        {"text": "Kept."},
        {"text": "## Objective\n- Keep a value in the REPL"},
        {"text": "Still here."},
        {"tools": [execute("return kept * 2", "call_restart")]},
        {"text": "After the restart."},
        {"text": "Hello."},
        {"text": "## Objective\n- Say hello"},
        {"text": "After the compaction."},
        {"text": "Again."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Kept")
    ctx.prompt(sid, "keep it", timeout=90)
    _compact(ctx, sid)
    ctx.prompt(sid, "after compacting", timeout=60)
    _messages(ctx, sid, "kept.compacted")
    ctx.stop()
    ctx.start()
    ctx._booted = False
    ctx.booted()
    ctx.prompt(sid, "after the restart", timeout=90)
    _messages(ctx, sid, "kept.restarted")
    empty = ctx.create_session(title="Empty")
    ctx.prompt(empty, "hello", timeout=60)
    _compact(ctx, empty)
    ctx.prompt(empty, "after compacting", timeout=60)
    ctx.prompt(empty, "again", timeout=60)
    _messages(ctx, empty, "empty")
    _saved(ctx, "saved", sid, empty)
    _notices(ctx)
    ctx.record_llm()


@scenario("repl246", hold_for_title=0, timeout=300)
def repl246_fork_revert_remove(ctx):
    """Two prompts each declare a binding. A fork through the latest message carries the REPL; a fork before the
    second prompt starts empty (the state is newer than its boundary) and its next step gets the notice; a revert
    staged at the second prompt drops only the warm interpreter, committing it deletes the whole saved state (the
    first prompt's binding too) and the next step gets the notice; removing the session deletes its state and leaves
    its fork's."""
    ctx.set_script([
        {"tools": [execute("const first = 1\nreturn first", "call_first")]},
        {"text": "First."},
        {"tools": [execute("const base = 10\nreturn base + first", "call_base")]},
        {"text": "Base."},
        {"tools": [execute("return [first, base + 1]", "call_fork")]},
        {"text": "Forked."},
        {"tools": [execute("return [typeof first, typeof base]", "call_early")]},
        {"text": "Early fork."},
        {"tools": [execute("return [typeof first, typeof base]", "call_reverted")]},
        {"text": "Reverted."},
    ])
    ctx.make_project(config_extra=FLAG, git_repo=True)
    ctx.start()
    sid = ctx.create_session(title="Parent")
    ctx.prompt(sid, "first", timeout=90)
    ctx.prompt(sid, "base", timeout=90)
    users = _users(ctx, sid)
    fork = ctx.data("fork.all", "POST", f"/api/session/{sid}/fork", {})["id"]
    early = ctx.data("fork.before", "POST", f"/api/session/{sid}/fork", {"before": users[1]})["id"]
    _saved(ctx, "saved.forked", sid, fork, early)
    ctx.prompt(fork, "use it", timeout=90)
    ctx.prompt(early, "use it", timeout=90)
    ctx.call("revert.stage", "POST", f"/api/session/{sid}/revert/stage", {"messageID": users[1]})
    _saved(ctx, "saved.staged", sid)
    ctx.call("revert.commit", "POST", f"/api/session/{sid}/revert/commit")
    _saved(ctx, "saved.committed", sid)
    ctx.prompt(sid, "after the revert", timeout=90)
    _messages(ctx, fork, "fork")
    _messages(ctx, early, "early")
    _messages(ctx, sid, "reverted")
    ctx.call("delete", "DELETE", f"/api/session/{sid}")
    time.sleep(1)
    _saved(ctx, "saved.deleted", sid, fork)
    _notices(ctx)
    ctx.record_llm()
