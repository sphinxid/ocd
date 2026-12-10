"""opencode 2.4.6's fixes to two core opt-ins (batch S10), each turned on in config as a release build needs:
`home_memory`'s maintenance run (#67230: a fresh session per run tagged `metadata.homeMemoryMaintenance`, archived in
the home directory, left out of later transcripts by its tag, long messages cut to their first 1,500 and last 2,500
characters around `\\n[cut]\\n`) and `sqlite_fts`'s search (#68632: snippet terms parsed once, the ASCII fast path of
the snippet offsets), compared through `opencode.session.search` snippets for several queries.

The maintenance run starts a day after the last one, so the scenario stops the server, moves the plugin's stored
watermark (`state/global` in the plugin's KV storage) two days back, and starts it again: loading the project runs
the tick."""
import json
import os
import re
import shutil
import sqlite3
import time

from parity.artifact import database
from parity.console231 import execute
from parity.opt245 import _tool_messages
from parity.registry import scenario

DAY = 24 * 60 * 60 * 1000
# `PluginHost.storage(kv, "opencode.home-memory")`: `plugin:<each UTF-16 unit as 4 hex digits>:<key>`.
STATE_KEY = "plugin:" + "".join(f"{ord(c):04x}" for c in "opencode.home-memory") + ":state/global"


def _state(ctx):
    db = database(ctx)
    if not db:
        return None
    con = sqlite3.connect(db, timeout=10)
    try:
        row = con.execute("SELECT value FROM kv WHERE key = ?", (STATE_KEY,)).fetchone()
    finally:
        con.close()
    return json.loads(row[0]) if row else None


def _set_state(ctx, value):
    con = sqlite3.connect(database(ctx), timeout=10)
    try:
        now = int(time.time() * 1000)
        con.execute("INSERT INTO kv (key, value, time_created, time_updated) VALUES (?, ?, ?, ?) "
                    "ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = excluded.time_updated",
                    (STATE_KEY, json.dumps(value), now, now))
        con.commit()
    finally:
        con.close()


def _run(ctx, label, seeded, previous):
    """Starts the server with the watermark moved back, loads the project, and waits for the run to commit (a
    `session` other than `previous` and a newer `last`) and its session to finish."""
    ctx.start()
    ctx._booted = False
    ctx.booted()
    deadline = time.time() + 90
    state = None
    while time.time() < deadline:
        state = _state(ctx)
        if state and state.get("session") not in (None, previous) and state.get("last", 0) > seeded:
            break
        time.sleep(0.2)
    else:
        ctx.rec(f"TIMEOUT waiting for {label}", state)
        return None
    sid = state["session"]
    # The session runs in the home location, whose events the project's stream doesn't carry: wait for its answer.
    deadline = time.time() + 60
    messages = []
    while time.time() < deadline:
        _, data = ctx.call(f"{label}.messages", "GET", f"/api/session/{sid}/message", record=False)
        messages = (data or {}).get("data", []) if isinstance(data, dict) else []
        if any(m.get("type") == "assistant" and (m.get("time") or {}).get("completed") for m in messages):
            break
        time.sleep(0.3)
    else:
        ctx.rec(f"TIMEOUT waiting for {label} to finish", sid)
    time.sleep(1)
    ctx.rec(f"{label}.state", state)
    ctx.call(f"{label}.session", "GET", f"/api/session/{sid}")
    _, data = ctx.call(f"{label}.messages", "GET", f"/api/session/{sid}/message", record=False)
    messages = (data or {}).get("data", []) if isinstance(data, dict) else []
    ctx.rec(f"{label}.prompt", [m.get("text") for m in messages if m.get("type") == "user"])
    ctx.rec(f"{label}.answers", [[c.get("text") for c in m.get("content") or [] if c.get("type") == "text"]
                                 for m in messages if m.get("type") == "assistant"])
    return sid


@scenario("opt246", hold_for_title=0, timeout=360)
def opt246_home_memory_maintenance(ctx):
    """`home_memory`: a maintenance run a day on prompts a new archived session in the home directory tagged
    `homeMemoryMaintenance` with the conversations since (a long user message and a long answer cut to head and
    tail); the session lists with and without `archived`; a second run gets a fresh session and leaves the first one
    out by its tag alone (the stored `session` names another)."""
    long_user = "The login button is misaligned on mobile. OPENING_SENTENCE_" + "x" * 5000 + "_FINAL_CONCLUSION"
    long_answer = "ASSIST_HEAD_" + "y" * 4100 + "_ASSIST_TAIL"
    ctx.set_script([
        {"match": "OPENING_SENTENCE_", "text": long_answer},
        {"match": "Daily maintenance of your personal workspace", "text": "Workspace tidied."},
        {"match": "Daily maintenance of your personal workspace", "text": "Tidied again."},
    ])
    ctx.make_project(config_extra={"experimental": {"home_memory": True}})
    # The maintenance session runs in the home directory, outside the project: the global config names the mock too.
    os.makedirs(os.path.join(ctx.state, "config", "opencode"), exist_ok=True)
    shutil.copy(os.path.join(ctx.project, "opencode.json"), os.path.join(ctx.state, "config", "opencode", "opencode.json"))
    ctx.start()
    sid = ctx.create_session(title="Login fixes")
    ctx.prompt(sid, long_user)
    ctx.rec("state.first-start", _state(ctx))
    ctx.stop()

    seeded = int(time.time() * 1000) - 2 * DAY
    _set_state(ctx, {"last": seeded})
    first = _run(ctx, "run1", seeded, None)
    for label, query in (("sessions", ""), ("sessions.unarchived", "?archived=false"),
                         ("sessions.archived", "?archived=true")):
        _, data = ctx.call(label, "GET", f"/api/session{query}", record=False)
        items = (data or {}).get("data", []) if isinstance(data, dict) else []
        ctx.rec(label, [{"id": s.get("id"), "title": s.get("title"), "metadata": s.get("metadata"),
                         "archived": bool((s.get("time") or {}).get("archived"))} for s in items])
    ctx.stop()

    seeded = int(time.time() * 1000) - 2 * DAY
    _set_state(ctx, {"session": "ses_unrelated_old", "last": seeded})
    _run(ctx, "run2", seeded, first)


@scenario("opt246", hold_for_title=0, timeout=180)
def opt246_sqlite_fts_snippets(ctx):
    """`sqlite_fts`: `opencode.session.search` through Code Mode for several queries over titles, user text and
    finished answers holding accents, `ß`, ligatures, emoji, backticks and carets: the ranking, the matches kept per
    session and each snippet's window and ellipses."""
    padding = "filler word " * 60
    mixed = "log `code` ^2 😀 ß æ œ " * 25
    queries = ["walrus migration", "hoa don", "strasse", "running", "targetneedle", "zeppelin", '"blue green"',
               "migrat*", 'GLM-5.3 OR "rows" NEAR(', "Walrus AND notes", "łódź", "^2 code", "  --  "]
    code = ("const out = {};\n"
            f"for (const query of {json.dumps(queries, ensure_ascii=False)}) {{\n"
            "  const found = await tools.opencode.session.search({ query, scope: \"all\" });\n"
            "  out[query] = (found.results || []).map((r) => ({ title: r.title, matches: r.matches }));\n"
            "}\n"
            "return out")
    ctx.set_script([
        {"text": "Noted the walrus notes."},
        {"text": "The worker runs every evening automatically."},
        {"text": "Mixed."},
        {"text": "mentions GLM-5.3 and decodeMessageRow rows once, blue green too"},
        execute(code, "call_search"),
        {"text": "Found them."},
    ])
    ctx.make_project(config_extra={"permission": {"*": "allow"}, "experimental": {"sqlite_fts": True}})
    ctx.start()
    walrus = ctx.create_session(title="Walrus migration plan")
    ctx.prompt(walrus, "first walrus note, second walrus note, third walrus note")
    accents = ctx.create_session(title="Hóa đơn tháng này")
    ctx.prompt(accents, f"{padding}Check Łódź Straße and hóa đơn details here.")
    ctx.create_session(title="Zeppelin roadmap")
    notes = ctx.create_session(title="Mixed notes")
    ctx.prompt(notes, f"{mixed}targetneedle after unicode prefix")
    general = ctx.create_session(title="General notes")
    ctx.prompt(general, "tell me about deploys")
    time.sleep(1.5)
    lookup = ctx.create_session(title="Lookup")
    ctx.prompt(lookup, "search the sessions")
    # The tools format times in local minutes; the two runs can fall either side of one.
    ctx.rec("tool-results", [re.sub(r"\d{4}-\d{2}-\d{2} \d{2}:\d{2}", "<minute>", m) if isinstance(m, str) else m
                             for m in _tool_messages(ctx)])
