"""opencode 2.6.4 Code Mode REPL (`experimental.codemode_repl`, with `full_codemode`): each session's REPL has a
`globalThis` of its own whose properties bare names reach in later cells (#69834, #70002, #70294), cells are
TypeScript, the execute description's REPL line names both (#69821, #71719), a warm REPL whose cells declared nothing
no longer reads as empty after a compaction (#69721), and a saved blob that is corrupt fails the cell that loads it
and keeps the rest of the saved state (#70217). The saved bytes differ by design (each saves its own interpreter's
snapshot), so only what the model and the API see is compared, plus which rows exist; a blob's hash is masked."""
import json
import re
import sqlite3

from parity.artifact import database
from parity.codemode230 import execute
from parity.registry import scenario
from parity.repl246 import FLAG, _compact, _messages, _notices, _saved

BIG = 100_000
HASH = re.compile(r"\b[0-9a-f]{64}\b")


def _masked(ctx, sid, label):
    """`_messages`, with blob hashes masked (each binary hashes its own snapshot bytes)."""
    messages = ctx.data(label, "GET", f"/api/session/{sid}/message?order=asc", record=False) or []
    tools = []
    for m in messages if isinstance(messages, list) else []:
        for part in m.get("content", []) if m.get("type") == "assistant" else []:
            if part.get("type") == "tool":
                state = part.get("state", {})
                tools.append({"id": part.get("id"), "status": state.get("status"),
                              "content": HASH.sub("<hash>", str(state.get("content"))),
                              "error": HASH.sub("<hash>", str(state.get("error")))})
    ctx.rec(label + ".tools", tools)


def _masked_llm(ctx):
    """`record_llm`, with blob hashes masked."""
    out = []
    for r in ctx.mock.main_requests():
        body = r["body"] if isinstance(r["body"], dict) else {}
        msgs = [m for m in body.get("messages", []) if m.get("role") != "system"]
        out.append({"messages": json.loads(HASH.sub("<hash>", json.dumps(msgs))),
                    "tools": sorted(t.get("function", {}).get("name", "?") for t in body.get("tools", []) or [])})
    ctx.rec("llm", out)


def _repl_lines(ctx):
    """The execute description's REPL lines (the rest of the description is other batches')."""
    for request in ctx.mock.main_requests():
        body = request.get("body", request) if isinstance(request, dict) else {}
        for tool in body.get("tools", []) or []:
            fn = tool.get("function", {})
            if fn.get("name") == "execute":
                lines = fn.get("description", "").split("\n")
                at = next((i for i, line in enumerate(lines) if line.startswith("Persistent REPL")), None)
                ctx.rec("execute.repl", None if at is None else lines[at:at + 2])
                return
    ctx.rec("execute.repl", None)


@scenario("repl264", hold_for_title=0, timeout=300)
def repl264_global_this(ctx):
    """A cell writes `globalThis` properties (a value and a closure) and declares nothing; later cells read and write
    them by bare name, `typeof` a missing name is "undefined", a bare write to a missing name fails, `globalThis`
    can't be declared or reassigned, and the properties survive a server restart. A second session's `globalThis` is
    its own. The execute description's REPL line says no `globalThis` is needed."""
    ctx.set_script([
        {"tools": [execute("globalThis.x = 42\nglobalThis.twice = (n) => n * 2\nreturn globalThis.x", "call_set")]},
        {"tools": [execute("x += 1\nreturn [x, twice(x), typeof missing, Object.keys(globalThis)]", "call_bare")]},
        {"tools": [execute("missing = 1", "call_missing")]},
        {"tools": [execute("const globalThis = {}", "call_declare")]},
        {"tools": [execute("globalThis = {}", "call_assign")]},
        {"text": "Set."},
        {"tools": [execute("return [x, twice(4), Object.keys(globalThis)]", "call_restart")]},
        {"text": "After the restart."},
        {"tools": [execute("return [typeof x, Object.keys(globalThis)]", "call_other")]},
        {"text": "Other session."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Global")
    ctx.prompt(sid, "set", timeout=120)
    _saved(ctx, "saved", sid)
    ctx.stop()
    ctx.start()
    ctx._booted = False
    ctx.booted()
    ctx.prompt(sid, "after the restart", timeout=90)
    other = ctx.create_session(title="Other")
    ctx.prompt(other, "other", timeout=90)
    _messages(ctx, sid, "global")
    _messages(ctx, other, "other")
    _repl_lines(ctx)
    _notices(ctx)
    ctx.record_llm()


@scenario("repl264", hold_for_title=0, timeout=240)
def repl264_typescript(ctx):
    """REPL cells are TypeScript: annotations, interfaces, generics, `as` and `!` are erased, the declarations persist
    into later cells, and TypeScript with runtime meaning (`enum`) fails before the cell runs."""
    ctx.set_script([
        {"tools": [execute("interface Point { x: number }\nconst origin: Point = { x: 1 }\n"
                           "function wrap<T>(value: T): T[] { return [value] }\nlet maybe: number | undefined = 2\n"
                           "return wrap<number>(origin.x)", "call_ts")]},
        {"tools": [execute("return [maybe! + 1, (origin as Point).x, wrap.toString(), typeof Point]", "call_later")]},
        {"tools": [execute("enum Color { Red }", "call_enum")]},
        {"text": "Typed."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="TypeScript")
    ctx.prompt(sid, "types", timeout=120)
    _messages(ctx, sid, "messages")
    _notices(ctx)
    ctx.record_llm()


@scenario("repl264", hold_for_title=0, timeout=300)
def repl264_warm_not_empty(ctx):
    """A session whose execute calls declared nothing keeps its warm REPL: after a compaction its next step gets no
    "Code Mode REPL reset" notice (2.5.1 read such a REPL as empty and sent one). A session that never ran a cell
    still gets the notice after its compaction, once."""
    ctx.set_script([
        {"tools": [execute("return 1 + 1", "call_nothing")]},
        {"text": "Nothing declared."},
        {"text": "## Objective\n- Add numbers"},
        {"text": "After the compaction."},
        {"text": "Hello."},
        {"text": "## Objective\n- Say hello"},
        {"text": "Cold after the compaction."},
        {"text": "Again."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    warm = ctx.create_session(title="Warm")
    ctx.prompt(warm, "add", timeout=90)
    _compact(ctx, warm)
    ctx.prompt(warm, "after compacting", timeout=60)
    cold = ctx.create_session(title="Cold")
    ctx.prompt(cold, "hello", timeout=60)
    _compact(ctx, cold)
    ctx.prompt(cold, "after compacting", timeout=60)
    ctx.prompt(cold, "again", timeout=60)
    _messages(ctx, warm, "warm")
    _messages(ctx, cold, "cold")
    _saved(ctx, "saved", warm, cold)
    _notices(ctx)
    ctx.record_llm()


@scenario("repl264", hold_for_title=0, timeout=300)
def repl264_bad_blob(ctx):
    """A 100 KB binding idle for a cell is unloaded to a blob; with the server stopped the blob is overwritten with
    bytes that aren't zstd. After a restart, the cell that reads the binding fails ("Unreadable REPL blob <hash>: a
    saved variable can't be loaded anymore. Store what you need under a new name ..."), the saved row stays, and the
    next cell still reads the other binding."""
    ctx.set_script([
        {"tools": [execute(f"const big = \"x\".repeat({BIG})\nconst keep = 99\nreturn keep", "call_seed")]},
        {"tools": [execute("return keep", "call_idle")]},
        {"text": "Seeded."},
        {"tools": [execute("return big.length", "call_fault")]},
        {"tools": [execute("return keep", "call_after")]},
        {"text": "After."},
    ])
    ctx.make_project(config_extra=FLAG)
    ctx.start()
    sid = ctx.create_session(title="Blob")
    ctx.prompt(sid, "seed", timeout=120)
    ctx.stop()
    path = database(ctx)
    blobs = 0
    if path:
        con = sqlite3.connect(path)
        try:
            blobs = con.execute("UPDATE codemode_repl_blob SET data = ?", (b"not zstd",)).rowcount
            con.commit()
        finally:
            con.close()
    ctx.rec("corrupted", blobs)
    ctx.start()
    ctx._booted = False
    ctx.booted()
    ctx.prompt(sid, "read it", timeout=120)
    _masked(ctx, sid, "messages")
    _saved(ctx, "saved", sid)
    _notices(ctx)
    _masked_llm(ctx)
