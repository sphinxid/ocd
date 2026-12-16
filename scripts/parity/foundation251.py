"""opencode 2.5.1's foundation (batch S0 of the 2.5.1 catch-up): the flag registry (`mcp_apps`, `identities`,
`litellm`, `model_promotions` added, `env_secrets` and `model_speeds` added as opt-in only, `google_ai_plan` gone,
`codemode_repl` no longer opt-in only), the config keys and their schema text, the OpenAPI document's operations and
event types, the `experimental.secret.*` and `experimental.mcp.app.*` routes while their flags are off, and the
database schema with migration 75 (`env_secret`), fresh and over a database as 2.4.6 left it.

No scenario turns on `machines`: every `OPENCODE_FLAGS` with `all` names `-machines` (the harness refuses it
otherwise)."""
import json
import os
import sqlite3

from parity.artifact import database
from parity.codemode230 import execute
from parity.registry import scenario

METHODS = ("get", "put", "post", "delete", "patch")
NEW_KEYS = ["model_promotions", "model_speeds", "litellm", "identities", "mcp_apps", "env_secrets"]
SECRET = "/api/experimental/secret"
MISSING_SESSION = "ses_000000000000aaaaaaaaaaaaaa"


def _restart(ctx, flags=None):
    """The server again, with `OPENCODE_FLAGS` set to `flags` (or unset)."""
    ctx.stop()
    if flags:
        ctx.env_extra["OPENCODE_FLAGS"] = flags
    else:
        ctx.env_extra.pop("OPENCODE_FLAGS", None)
    ctx.start()


def _sub(ctx, name, experimental):
    """A directory under the project with its own `opencode.json` setting `experimental`."""
    path = os.path.join(ctx.project, name)
    os.makedirs(path, exist_ok=True)
    with open(os.path.join(path, "opencode.json"), "w") as f:
        json.dump({"experimental": experimental}, f)
    return path


@scenario("foundation251")
def foundation251_openapi(ctx):
    """/openapi.json: every operation with its method and path (212), the `types` of `GET /api/event` (with
    `env_secret.updated`), and the description of each `experimental` config key, read from whichever schema has
    `all_flags` (a binary names and deduplicates schemas differently at runtime, so names are not compared)."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    status, _, doc = ctx.server.request("GET", "/openapi.json")
    ops = sorted(f"{m.upper()} {p} {o['operationId']}" for p, item in doc["paths"].items()
                 for m, o in item.items() if m in METHODS)
    ctx.rec("openapi", {"status": status, "operations": len(ops)})
    ctx.rec("openapi.operations", ops)
    params = doc["paths"]["/api/event"]["get"].get("parameters", [])
    types = next((p for p in params if p.get("name") == "types"), {})

    def enum_of(v):
        if isinstance(v, dict):
            if isinstance(v.get("enum"), list) and len(v["enum"]) > 1:
                return v["enum"]
            return next((e for e in map(enum_of, v.values()) if e), None)
        if isinstance(v, list):
            return next((e for e in map(enum_of, v) if e), None)
        return None

    ctx.rec("event.types", enum_of(types.get("schema")))
    described = set()
    for schema in doc["components"]["schemas"].values():
        props = schema.get("properties") or {}
        if "all_flags" in props:
            described.add(json.dumps({k: v.get("description") for k, v in props.items()}, sort_keys=True))
    ctx.rec("config.experimental.descriptions", [json.loads(d) for d in sorted(described)])


@scenario("foundation251")
def foundation251_flags(ctx):
    """GET /api/experimental/flag reports `full_codemode`, `mcp_apps` and `env_secrets`: off by default in a release
    build; on where a directory's config turns them on; `OPENCODE_FLAGS=all` turns `mcp_apps` on but not the opt-in
    only `env_secrets`, which has to be named; `-mcp_apps` after `all` wins; `google_ai_plan` is no flag any more."""
    ctx.set_script([])
    ctx.make_project()
    on = _sub(ctx, "on", {"mcp_apps": True, "env_secrets": True})
    only = _sub(ctx, "only", {"env_secrets": True, "full_codemode": False})
    ctx.start()
    ctx.booted()
    ctx.call("flag", "GET", "/api/experimental/flag")
    ctx.call("flag.config", "GET", "/api/experimental/flag", headers={"x-opencode-directory": on})
    ctx.call("flag.config.env_secrets", "GET", "/api/experimental/flag", headers={"x-opencode-directory": only})
    for flags in ["all,-machines", "all,-machines,-mcp_apps", "env_secrets,model_speeds", "all,-machines,env_secrets",
                  "google_ai_plan,mcp_apps", "-full_codemode,-env_secrets"]:
        _restart(ctx, flags)
        ctx.call(f"flag.env.{flags}", "GET", "/api/experimental/flag")
        ctx.call(f"flag.env.{flags}.config", "GET", "/api/experimental/flag", headers={"x-opencode-directory": on})


@scenario("foundation251")
def foundation251_config(ctx):
    """The config keeps the six new `experimental` flags in schema order and drops `google_ai_plan` like any
    unknown key; a flag that isn't a boolean is dropped (in its own directory, so the rest of the document stays)."""
    ctx.set_script([])
    ctx.make_project(config_extra={"experimental": {
        "env_secrets": True, "mcp_apps": False, "identities": True, "rich_media": False, "litellm": False,
        "model_speeds": True, "google_ai_plan": True, "model_promotions": True, "codemode_repl": True,
        "console_watches": False, "full_codemode": False,
    }})
    bad = _sub(ctx, "bad", {"env_secrets": "yes", "mcp_apps": True})
    ctx.start()
    ctx.booted()
    status, body = ctx.call("config", "GET", "/api/config", record=False)
    ctx.rec("config.experimental", {"status": status, "experimental": (body.get("data") or {}).get("experimental")
                                    if isinstance(body, dict) else body})
    status, body = ctx.call("config.bad", "GET", "/api/config", record=False,
                            headers={"x-opencode-directory": bad})
    ctx.rec("config.bad.experimental", {"status": status, "experimental": (body.get("data") or {}).get("experimental")
                                        if isinstance(body, dict) else body})


@scenario("foundation251")
def foundation251_secret_routes(ctx):
    """`experimental.secret.list/set/remove` with `env_secrets` off: a 403 once the request decodes, whichever
    location it names; the query and body checks first (`EnvSecret.Name`'s lengths, then its pattern; the value's
    length, then no NUL; the scope; missing keys)."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.booted()
    for label, method, path, body in [
        ("list", "GET", SECRET, None),
        ("list.scope", "GET", f"{SECRET}?scope=global", None),
        ("list.project", "GET", f"{SECRET}?projectID=prj_x&scope=project", None),
        ("list.bad-scope", "GET", f"{SECRET}?scope=nope", None),
        ("set", "PUT", SECRET, {"name": "TOKEN", "value": "abc", "scope": "global"}),
        ("set.project", "PUT", SECRET, {"name": "_T0", "value": "abc", "scope": "project", "projectID": "nope"}),
        ("set.extra-key", "PUT", SECRET, {"name": "TOKEN", "value": "abc", "scope": "global", "x": 1}),
        ("set.bad-name", "PUT", SECRET, {"name": "bad-name", "value": "abc", "scope": "global"}),
        ("set.lowercase-name", "PUT", SECRET, {"name": "token", "value": "abc", "scope": "global"}),
        ("set.digit-first", "PUT", SECRET, {"name": "1TOKEN", "value": "abc", "scope": "global"}),
        ("set.empty-name", "PUT", SECRET, {"name": "", "value": "abc", "scope": "global"}),
        ("set.long-name", "PUT", SECRET, {"name": "A" * 129, "value": "abc", "scope": "global"}),
        ("set.long-bad-name", "PUT", SECRET, {"name": "a" * 129, "value": "abc", "scope": "global"}),
        ("set.nul", "PUT", SECRET, {"name": "TOKEN", "value": "a\u0000b", "scope": "global"}),
        ("set.newline", "PUT", SECRET, {"name": "TOKEN", "value": "a\nb", "scope": "global"}),
        ("set.empty-value", "PUT", SECRET, {"name": "TOKEN", "value": "", "scope": "global"}),
        ("set.long-value", "PUT", SECRET, {"name": "TOKEN", "value": "v" * 65537, "scope": "global"}),
        ("set.no-scope", "PUT", SECRET, {"name": "TOKEN", "value": "abc"}),
        ("set.bad-scope", "PUT", SECRET, {"name": "TOKEN", "value": "abc", "scope": "machine"}),
        ("remove", "DELETE", f"{SECRET}?name=TOKEN&scope=global", None),
        ("remove.project", "DELETE", f"{SECRET}?name=TOKEN&scope=project&projectID=prj_x", None),
        ("remove.bad-name", "DELETE", f"{SECRET}?name=bad-name&scope=global", None),
        ("remove.empty-name", "DELETE", f"{SECRET}?name=&scope=global", None),
        ("remove.long-name", "DELETE", f"{SECRET}?name={'A' * 129}&scope=global", None),
        ("remove.no-query", "DELETE", SECRET, None),
        ("remove.no-scope", "DELETE", f"{SECRET}?name=TOKEN", None),
        ("remove.bad-scope", "DELETE", f"{SECRET}?name=TOKEN&scope=nope", None),
    ]:
        ctx.call(f"secret.{label}", method, path, body)
    ctx.call("secret.list.no-location", "GET", SECRET, headers={})


@scenario("foundation251")
def foundation251_mcp_app_routes(ctx):
    """`experimental.mcp.app.resource` and `.call` with `mcp_apps` off: a 403 before the session or the server is
    looked up (an unknown session, an unknown server, a resource that isn't `ui://`), after the body decodes (a
    session ID without `ses`, a missing `uri`, `arguments` that aren't an object) and the location resolves."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    sid = ctx.create_session()
    base = "/api/experimental/mcp/demo/app"
    for label, path, body, headers in [
        ("resource", f"{base}/resource", {"sessionID": sid, "uri": "ui://demo/view"}, None),
        ("resource.file", f"{base}/resource", {"sessionID": sid, "uri": "file:///x"}, None),
        ("resource.unknown-session", f"{base}/resource", {"sessionID": MISSING_SESSION, "uri": "ui://demo/view"}, None),
        ("resource.bad-session", f"{base}/resource", {"sessionID": "nope", "uri": "ui://x"}, None),
        ("resource.no-uri", f"{base}/resource", {"sessionID": sid}, None),
        ("call", f"{base}/call", {"sessionID": sid, "name": "tool", "arguments": {"a": 1}}, None),
        ("call.no-arguments", f"{base}/call", {"sessionID": sid, "name": "tool"}, None),
        ("call.unknown-session", f"{base}/call", {"sessionID": MISSING_SESSION, "name": "tool"}, None),
        ("call.bad-arguments", f"{base}/call", {"sessionID": sid, "name": "tool", "arguments": [1]}, None),
        ("call.no-name", f"{base}/call", {"sessionID": sid}, None),
        ("call.missing-location", f"{base}/call", {"sessionID": sid, "name": "tool"},
         {"x-opencode-directory": os.path.join(ctx.project, "nowhere")}),
    ]:
        kw = {"headers": headers} if headers is not None else {}
        ctx.call(f"app.{label}", "POST", path, body, **kw)


def _schema(path):
    """Migration IDs, every table's columns and foreign keys, every index (the dump of the storage fixtures)."""
    con = sqlite3.connect(path)
    try:
        out = []
        ids = [r[0] for r in con.execute("SELECT id FROM migration ORDER BY id")]
        out.append(f"migrations {len(ids)}: last={ids[-1] if ids else ''}")
        out += [f"  mig {i}" for i in ids]
        for (t,) in con.execute("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' "
                                "ORDER BY name").fetchall():
            out.append(f"table {t}")
            out += [f"  col {x!r}" for x in sorted((r[1], r[2], r[3], r[4], r[5])
                                                    for r in con.execute(f"PRAGMA table_info(`{t}`)"))]
            out += [f"  fk {x!r}" for x in sorted(tuple(r[2:8]) for r in con.execute(f"PRAGMA foreign_key_list(`{t}`)"))]
        for n, s in con.execute("SELECT name, sql FROM sqlite_master WHERE type='index' AND sql IS NOT NULL ORDER BY name"):
            out.append(f"index {n}: {s}")
        return out
    finally:
        con.close()


@scenario("foundation251", timeout=240)
def foundation251_schema(ctx):
    """A fresh database's schema (75 migrations, `env_secret` with its unique index), then the same database taken
    back to 2.4.6 (the table, its index and its migration record removed, a session kept) and started again: the
    migration runs whatever the flags, the schema matches the fresh one and the session survives."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    sid = ctx.create_session(title="Kept")
    ctx.stop()
    path = database(ctx)
    fresh = _schema(path)
    ctx.rec("schema.fresh", fresh)
    con = sqlite3.connect(path)
    try:
        con.execute("DROP TABLE env_secret")
        con.execute("DELETE FROM migration WHERE id = '20261209143635_add_env_secret'")
        con.commit()
        ctx.rec("schema.2.4.6.migrations", con.execute("SELECT count(*) FROM migration").fetchone()[0])
    finally:
        con.close()
    ctx.start()
    status, body = ctx.call("session.get", "GET", f"/api/session/{sid}", record=False)
    ctx.rec("session.kept", {"status": status, "title": (body.get("data") or {}).get("title")
                             if isinstance(body, dict) else body})
    ctx.stop()
    migrated = _schema(path)
    ctx.rec("schema.migrated.equals.fresh", migrated == fresh)
    if migrated != fresh:
        ctx.rec("schema.migrated", migrated)


REPL_OFF = ",".join(f"-{k}" for k in [
    "machines", "home_memory", "console_watches", "sqlite_fts", "project_overlay", "artifacts", "mcp_skills",
    "compaction_jobs", "media_blob", "browser_stream_tunnel", "codemode_agents", "litellm", "identities",
    "model_promotions", "mcp_apps", "rich_media"])


@scenario("foundation251", hold_for_title=0, timeout=240)
def foundation251_all_turns_on_the_repl(ctx):
    """`codemode_repl` is no longer opt-in only: `OPENCODE_FLAGS=all` (with the other flags named off, `machines`
    first) turns it on with `full_codemode`, so a binding from one `execute` call is there in the next. Only the
    results are compared (2.5.1's execute description is S8's)."""
    ctx.set_script([
        {"tools": [execute("const kept = 41\nreturn kept", "call_1")]},
        {"tools": [execute("return typeof kept === 'undefined' ? 'gone' : kept + 1", "call_2")]},
        {"text": "Done."},
    ])
    ctx.env_extra["OPENCODE_FLAGS"] = "all," + REPL_OFF
    ctx.make_project()
    ctx.start()
    sid = ctx.create_session(title="REPL")
    ctx.prompt(sid, "keep a value", timeout=90)
    messages = ctx.data("messages", "GET", f"/api/session/{sid}/message?order=asc", record=False) or []
    tools = []
    for m in messages if isinstance(messages, list) else []:
        for part in m.get("content", []) if m.get("type") == "assistant" else []:
            if part.get("type") == "tool":
                state = part.get("state", {})
                tools.append({"tool": part.get("tool") or part.get("name"), "status": state.get("status"),
                              "content": state.get("content"), "error": state.get("error")})
    ctx.rec("tools", tools)
