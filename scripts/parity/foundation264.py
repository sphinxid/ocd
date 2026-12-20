"""opencode 2.6.4's foundation (batch S0 of the 2.6.4 catch-up): the flag registry (`session_asset`,
`subagent_join`, `codemode_shell_timeout`, `portkey`, `bifrost`, `identity_status`, `no_project` and
`sidebar_multi_select` added, `codemode_wait` and `idle_compaction` added as opt-in only, `litellm`, `identities` and
`mcp_skills` gone), the config keys and their schema text, the OpenAPI document's operations and event types, the
`experimental.session.asset` and `experimental.location.scratch` routes while their flags are off, and the database
schema with migrations 76 to 78, fresh and over a database as 2.5.1 left it.

Compared against the official 2.6.4 binary. No scenario turns on `machines`: every `OPENCODE_FLAGS` with `all` names
`-machines` (the harness refuses it otherwise)."""
import json
import os
import sqlite3

from parity.artifact import database
from parity.foundation251 import _restart, _schema, _sub
from parity.registry import scenario

METHODS = ("get", "put", "post", "delete", "patch")
MISSING_SESSION = "ses_000000000000aaaaaaaaaaaaaa"
MIGRATIONS = ["20261209191917_session_media_blobs", "20261210063519_automation_timeout",
              "20261211112203_session_asset"]


def _enum_of(v):
    if isinstance(v, dict):
        if isinstance(v.get("enum"), list) and len(v["enum"]) > 1:
            return v["enum"]
        return next((e for e in map(_enum_of, v.values()) if e), None)
    if isinstance(v, list):
        return next((e for e in map(_enum_of, v) if e), None)
    return None


@scenario("foundation264")
def foundation264_openapi(ctx):
    """/openapi.json: every operation with its method and path (217), the `types` of `GET /api/event` (with the
    three `session.asset.*` events), and the description of each `experimental` config key, read from whichever schema
    has `all_flags` (a binary names and deduplicates schemas differently at runtime, so names are not compared)."""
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
    ctx.rec("event.types", _enum_of(types.get("schema")))
    described = set()
    for schema in doc["components"]["schemas"].values():
        props = schema.get("properties") or {}
        if "all_flags" in props:
            described.add(json.dumps({k: v.get("description") for k, v in props.items()}, sort_keys=True))
    ctx.rec("config.experimental.descriptions", [json.loads(d) for d in sorted(described)])


@scenario("foundation264")
def foundation264_flags(ctx):
    """GET /api/experimental/flag reports `full_codemode`, `mcp_apps`, `env_secrets`, `sidebar_multi_select` and
    `no_project`: off by default in a release build; on where a directory's config turns them on; `OPENCODE_FLAGS=all`
    turns `sidebar_multi_select` and `no_project` on but not the opt-in only `env_secrets`; `-no_project` after `all`
    wins; the opt-in only `codemode_wait` and `idle_compaction` named; `litellm`, `identities` and `mcp_skills` are no
    flags any more."""
    ctx.set_script([])
    ctx.make_project()
    on = _sub(ctx, "on", {"sidebar_multi_select": True, "no_project": True, "mcp_apps": True})
    only = _sub(ctx, "only", {"no_project": True, "full_codemode": False, "litellm": True})
    ctx.start()
    ctx.booted()
    ctx.call("flag", "GET", "/api/experimental/flag")
    ctx.call("flag.config", "GET", "/api/experimental/flag", headers={"x-opencode-directory": on})
    ctx.call("flag.config.no_project", "GET", "/api/experimental/flag", headers={"x-opencode-directory": only})
    for flags in ["all,-machines", "all,-machines,-no_project", "codemode_wait,idle_compaction,sidebar_multi_select",
                  "all,-machines,env_secrets", "litellm,identities,mcp_skills,no_project",
                  "-full_codemode,-sidebar_multi_select"]:
        _restart(ctx, flags)
        ctx.call(f"flag.env.{flags}", "GET", "/api/experimental/flag")
        ctx.call(f"flag.env.{flags}.config", "GET", "/api/experimental/flag", headers={"x-opencode-directory": on})


@scenario("foundation264")
def foundation264_config(ctx):
    """The config keeps the ten new `experimental` flags in schema order and drops `litellm`, `identities` and
    `mcp_skills` like any unknown key; a flag that isn't a boolean is dropped (in its own directory, so the rest of
    the document stays)."""
    ctx.set_script([])
    ctx.make_project(config_extra={"experimental": {
        "sidebar_multi_select": True, "no_project": False, "identity_status": True, "bifrost": False,
        "portkey": True, "idle_compaction": True, "codemode_shell_timeout": False, "subagent_join": True,
        "codemode_wait": True, "session_asset": False, "litellm": True, "identities": True, "mcp_skills": True,
        "media_blob": True, "env_secrets": False, "session_tools": True,
    }})
    bad = _sub(ctx, "bad", {"no_project": "yes", "session_asset": 1, "portkey": True})
    ctx.start()
    ctx.booted()
    for label, headers in [("config", {}), ("config.bad", {"x-opencode-directory": bad})]:
        status, body = ctx.call(label, "GET", "/api/config", record=False, **({"headers": headers} if headers else {}))
        ctx.rec(f"{label}.experimental", {"status": status, "experimental": (body.get("data") or {}).get("experimental")
                                          if isinstance(body, dict) else body})


@scenario("foundation264")
def foundation264_flag_off_routes(ctx):
    """`experimental.session.asset` with `session_asset` off: a 503 once the path and query decode, whether or not
    the session exists (query checks first: a bad type, order, cursor or session ID; one bad type and several, like
    `model.list`'s `types`); `experimental.location.scratch`
    with `no_project` off: a 403 for the request's location, and what a location that doesn't exist gets."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    sid = ctx.create_session()
    base = f"/api/experimental/session/{sid}/asset"
    for label, path in [
        ("asset", base),
        ("asset.query", f"{base}?type=image&type=video&order=desc&counts=true&distinct=true&limit=5"),
        ("asset.unknown-session", f"/api/experimental/session/{MISSING_SESSION}/asset"),
        ("asset.bad-session", "/api/experimental/session/nope/asset"),
        ("asset.bad-type", f"{base}?type=spreadsheet"),
        ("asset.bad-second-type", f"{base}?type=image&type=spreadsheet"),
        ("asset.bad-types", f"{base}?type=sheet&type=table"),
        ("asset.bad-order", f"{base}?order=sideways"),
        ("asset.bad-counts", f"{base}?counts=yes"),
        ("asset.bad-source", f"{base}?source=nowhere"),
        ("asset.bad-message", f"{base}?messageID=nope"),
    ]:
        ctx.call(f"session.{label}", "GET", path)
    # The same union of one value or several as `model.list`'s `types`.
    ctx.call("model.bad-type", "GET", "/api/model?types=nope")
    status, body = ctx.call("model.bad-second-type", "GET", "/api/model?types=chat&types=nope", record=False)
    ctx.rec("model.bad-second-type", {"status": status, "error": body.get("error") if isinstance(body, dict) else body})
    ctx.call("scratch", "POST", "/api/experimental/location/scratch")
    ctx.call("scratch.body", "POST", "/api/experimental/location/scratch", {"x": 1})
    ctx.call("scratch.missing-location", "POST", "/api/experimental/location/scratch",
             headers={"x-opencode-directory": os.path.join(ctx.project, "nowhere")})


@scenario("foundation264", timeout=240)
def foundation264_schema(ctx):
    """A fresh database's schema (78 migrations: `blob_ref_v2`, `automation.timeout`, `session_asset` and their
    indexes), then the same database taken back to 2.5.1 (the two tables, `blob_v2_session_hash_idx`, the `timeout`
    column and the three migration records removed, a session and an automation's row kept) and started again: the
    migrations run whatever the flags, the schema matches the fresh one and the session survives."""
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
        con.execute("DROP TABLE session_asset")
        con.execute("DROP TABLE blob_ref_v2")
        con.execute("DROP INDEX blob_v2_session_hash_idx")
        con.execute("ALTER TABLE automation DROP COLUMN timeout")
        con.executemany("DELETE FROM migration WHERE id = ?", [(m,) for m in MIGRATIONS])
        con.commit()
        ctx.rec("schema.2.5.1.migrations", con.execute("SELECT count(*) FROM migration").fetchone()[0])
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
