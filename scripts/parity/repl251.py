"""opencode 2.5.1 Code Mode REPL persistence (`experimental.codemode_repl`, with `full_codemode`): after each cell the
REPL unloads what it hasn't used lately with the interpreter's `trim()` (a large binding idle for a cell goes to the
blob store and comes back when used; a redeclared one replaces its blob), and a cell that fails to parse leaves the
saved state as it was. The saved bytes differ by design (each saves its own interpreter's snapshot), so only what the
model and the API see is compared, plus whether the session's saved state refers to blobs and whether a row changed."""
import sqlite3

from parity.artifact import database
from parity.codemode230 import execute
from parity.registry import scenario
from parity.repl246 import FLAG, _messages, _notices

BIG = 100_000


def _row(ctx, sid):
    """The session's saved row (visible_seq, time_updated, bytes) and how many blobs it refers to."""
    path = database(ctx)
    if not path:
        return None, 0
    con = sqlite3.connect(path)
    try:
        row = con.execute("SELECT visible_seq, time_updated, bytes FROM codemode_repl_session WHERE session_id = ?",
                          (sid,)).fetchone()
        refs = con.execute("SELECT COUNT(*) FROM codemode_repl_blob_ref WHERE session_id = ?", (sid,)).fetchone()[0]
        return row, refs
    finally:
        con.close()


@scenario("repl251", hold_for_title=0, timeout=300)
def repl251_trim_unload(ctx):
    """A large binding used in the latest cell stays in memory; once a cell passes without it, it is unloaded to the
    blob store, and the next cell that reads it gets it back. Redeclared while unloaded and unloaded again, it reads as
    the new value."""
    ctx.set_script([
        {"tools": [execute(f"const big = \"a\".repeat({BIG})\nconst small = 1\nreturn big.length", "call_big")]},
        {"text": "Declared."},
        {"tools": [execute("return small + 1", "call_idle")]},
        {"text": "Idle."},
        {"tools": [execute("return [big.length, big[0], small]", "call_back")]},
        {"text": "Back."},
        {"tools": [execute(f"const big = \"b\".repeat({BIG})\nreturn big.length", "call_redeclare")]},
        {"text": "Redeclared."},
        {"tools": [execute("return small", "call_idle2")]},
        {"text": "Idle again."},
        {"tools": [execute("return [big.length, big[0]]", "call_new")]},
        {"text": "New."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Trim")
    refs = {}
    for label in ("declared", "idle", "back", "redeclared", "idle2", "new"):
        ctx.prompt(sid, label, timeout=90)
        refs[label] = _row(ctx, sid)[1] > 0
    ctx.rec("unloaded", refs)
    _messages(ctx, sid, "messages")
    _notices(ctx)
    ctx.record_llm()


@scenario("repl251", hold_for_title=0, timeout=300)
def repl251_parse_error_keeps_state(ctx):
    """A cell that doesn't parse leaves the saved row as it was and the bindings in place; a SyntaxError the program
    raises as it runs is an ordinary failed cell, and what it declared before is kept."""
    ctx.set_script([
        {"tools": [execute("const kept = 3\nreturn kept", "call_kept")]},
        {"text": "Kept."},
        {"tools": [execute("const = ;", "call_parse")]},
        {"text": "Did not parse."},
        {"tools": [execute("const before = 7\nJSON.parse(\"{\")", "call_runtime")]},
        {"text": "Threw."},
        {"tools": [execute("return [kept, typeof before]", "call_after")]},
        {"text": "After."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Parse")
    ctx.prompt(sid, "keep", timeout=90)
    kept, _ = _row(ctx, sid)
    ctx.prompt(sid, "parse error", timeout=90)
    parsed, _ = _row(ctx, sid)
    ctx.prompt(sid, "runtime error", timeout=90)
    thrown, _ = _row(ctx, sid)
    ctx.prompt(sid, "after", timeout=90)
    ctx.rec("row", {"saved": kept is not None, "unchanged_after_parse_error": kept == parsed,
                    "saved_after_runtime_error": thrown is not None and thrown != parsed})
    _messages(ctx, sid, "messages")
    _notices(ctx)
    ctx.record_llm()
