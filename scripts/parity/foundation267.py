"""opencode 2.6.7's foundation (batch S0 of the 2.6.7 catch-up): the flag registry (`litellm_gateways` added as an
ordinary flag, `identity_status` graduated), the config keys and their schema text, the OpenAPI document's
operations and event types, and `plugin.gui`'s new `include` and `revision` query parameters with the `files` and
`filesError` fields of its answer (the GUI's files themselves are a later batch's: these scenarios ask for a plugin
that doesn't exist, so both binaries answer before any file is read). With batch S1, the three experiments 2.6.7
removes (`codemode_wait`, `idle_compaction`, `env_secrets`), the `experimental.secret.*` routes and the
`env_secret.updated` event are gone from both, and a config or `OPENCODE_FLAGS` that still names them changes nothing.

Compared against the official 2.6.7 binary. No scenario turns on `machines`: every `OPENCODE_FLAGS` with `all` names
`-machines`."""
import json

from parity.foundation251 import _restart, _sub
from parity.registry import scenario

METHODS = ("get", "put", "post", "delete", "patch")


def _enum_of(v):
    if isinstance(v, dict):
        if isinstance(v.get("enum"), list) and len(v["enum"]) > 1:
            return v["enum"]
        return next((e for e in map(_enum_of, v.values()) if e), None)
    if isinstance(v, list):
        return next((e for e in map(_enum_of, v) if e), None)
    return None


def _resolve(doc, schema, depth=0):
    """A schema with its `$ref`s replaced by what they name (a binary names and deduplicates schemas differently at
    runtime, so names are not compared)."""
    if depth > 8:
        return "<deep>"
    if isinstance(schema, dict):
        ref = schema.get("$ref")
        if isinstance(ref, str) and ref.startswith("#/components/schemas/"):
            return _resolve(doc, doc["components"]["schemas"].get(ref.rsplit("/", 1)[1], {}), depth + 1)
        return {k: _resolve(doc, v, depth + 1) for k, v in schema.items()}
    if isinstance(schema, list):
        return [_resolve(doc, v, depth + 1) for v in schema]
    return schema


@scenario("foundation267")
def foundation267_openapi(ctx):
    """/openapi.json: every operation with its method and path (214: no `experimental.secret.*`), the `types` of
    `GET /api/event` (no `env_secret.updated`), the `experimental` config keys in order with their descriptions,
    from every object schema with `all_flags` (`litellm_gateways` after `sqlite_fts`, no `identity_status`), and `plugin.gui`:
    its query parameters, description and answer (`files` of `{path, content}` and `filesError`)."""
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
    ctx.rec("event.types", _enum_of(types.get("schema")) or [])
    described = set()

    def walk(v):
        """Every object schema with `all_flags` among its properties, wherever it is nested (`Config.InfoEncoded`
        holds `experimental` inline): its keys in order with their descriptions."""
        if isinstance(v, dict):
            props = v.get("properties")
            if isinstance(props, dict) and "all_flags" in props:
                described.add(json.dumps([[k, (p or {}).get("description")] for k, p in props.items()]))
            for x in v.values():
                walk(x)
        elif isinstance(v, list):
            for x in v:
                walk(x)

    walk(doc["components"]["schemas"])
    ctx.rec("config.experimental.descriptions", [json.loads(d) for d in sorted(described)])
    gui = doc["paths"]["/api/plugin/gui"]["get"]
    # Every operation's `location` parameter is written differently in the served document (the binary wraps its
    # description in `allOf`), so it is named and its schema left out.
    params = gui.get("parameters") or []
    ctx.rec("plugin.gui.parameters", [p.get("name") for p in params])
    ctx.rec("plugin.gui.parameters.own", _resolve(doc, [p for p in params if p.get("name") != "location"]))
    ctx.rec("plugin.gui.description", gui.get("description"))
    ok = (gui.get("responses") or {}).get("200", {}).get("content", {}).get("application/json", {}).get("schema")
    ctx.rec("plugin.gui.200", _resolve(doc, ok))


@scenario("foundation267")
def foundation267_flags(ctx):
    """GET /api/experimental/flag reports `full_codemode`, `mcp_apps`, `sidebar_multi_select` and `no_project`: off
    by default in a release build, on where a directory's config turns them on, and with `OPENCODE_FLAGS=all`; naming
    `litellm_gateways`, the graduated `identity_status` or the removed `env_secrets`, `codemode_wait` and
    `idle_compaction` changes nothing there."""
    ctx.set_script([])
    ctx.make_project()
    on = _sub(ctx, "on", {"sidebar_multi_select": True, "no_project": True, "mcp_apps": True,
                          "litellm_gateways": True, "identity_status": False, "env_secrets": True,
                          "codemode_wait": True, "idle_compaction": True})
    ctx.start()
    ctx.booted()
    for label, headers in [("flag", None), ("flag.config", {"x-opencode-directory": on})]:
        _, body = ctx.call(label, "GET", "/api/experimental/flag", record=False,
                           **({"headers": headers} if headers else {}))
        ctx.rec(label, body)
    for flags in ["all,-machines", "all,-machines,-no_project", "litellm_gateways,identity_status,no_project",
                  "-full_codemode,-sidebar_multi_select", "env_secrets,codemode_wait,idle_compaction,mcp_apps",
                  "all,-machines,-env_secrets"]:
        _restart(ctx, flags)
        for label, headers in [(f"flag.env.{flags}", None), (f"flag.env.{flags}.config", {"x-opencode-directory": on})]:
            _, body = ctx.call(label, "GET", "/api/experimental/flag", record=False,
                               **({"headers": headers} if headers else {}))
            ctx.rec(label, body)


@scenario("foundation267")
def foundation267_config(ctx):
    """The config keeps `litellm_gateways` in schema order (after `sqlite_fts`) and drops the graduated
    `identity_status` like any unknown key; a `litellm_gateways` that isn't a boolean is dropped (in its own directory,
    so the rest of the document stays)."""
    ctx.set_script([])
    ctx.make_project(config_extra={"experimental": {
        "bifrost": True, "identity_status": True, "litellm_gateways": True, "sqlite_fts": False, "portkey": False,
        "no_project": True,
    }})
    bad = _sub(ctx, "bad", {"litellm_gateways": "yes", "identity_status": 1, "portkey": True})
    ctx.start()
    ctx.booted()
    for label, headers in [("config", {}), ("config.bad", {"x-opencode-directory": bad})]:
        status, body = ctx.call(label, "GET", "/api/config", record=False, **({"headers": headers} if headers else {}))
        ctx.rec(f"{label}.experimental", {"status": status, "experimental": (body.get("data") or {}).get("experimental")
                                          if isinstance(body, dict) else body})


@scenario("foundation267")
def foundation267_plugin_gui(ctx):
    """`plugin.gui` with 2.6.7's query: `include=files` and `revision` decode (a plugin that doesn't exist is still not
    found), an `include` other than `files` is a bad request, and so is a missing `id` with them."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.booted()
    for label, query in [
        ("plain", "id=nope"),
        ("include", "id=nope&include=files"),
        ("include.revision", "id=nope&include=files&revision=r1"),
        ("revision", "id=nope&revision="),
        ("bad-include", "id=nope&include=all"),
        ("bad-include.empty", "id=nope&include="),
        ("missing-id", "include=files&revision=r1"),
    ]:
        ctx.call(f"plugin.gui.{label}", "GET", f"/api/plugin/gui?{query}")


@scenario("foundation267")
def foundation267_removed(ctx):
    """What 2.6.7 removed (batch S1) stays gone where a client or config still names it: `experimental.secret.*` is
    an unknown route (GET, PUT and DELETE, also where a directory's config turns `env_secrets` on); a config naming
    `env_secrets`, `codemode_wait` or `idle_compaction` (booleans or not) keeps the rest of the document; and
    `PATCH /api/experimental/config` writes none of them to the global file, beside `mcp_apps` or on their own."""
    from parity.config251 import CONFIG, _global_config, _write_global

    ctx.set_script([])
    ctx.make_project(config_extra={"experimental": {
        "env_secrets": True, "codemode_wait": True, "idle_compaction": True, "sqlite_fts": True,
    }})
    bad = _sub(ctx, "bad", {"env_secrets": "yes", "codemode_wait": 1, "idle_compaction": "on", "portkey": True})
    ctx.start()
    ctx.booted()
    secret = "/api/experimental/secret"
    for label, headers in [("default", None), ("config", {"x-opencode-directory": ctx.project})]:
        extra = {"headers": headers} if headers else {}
        ctx.call(f"secret.list.{label}", "GET", secret, **extra)
        ctx.call(f"secret.set.{label}", "PUT", secret, {"scope": "global", "name": "TOKEN", "value": "x"}, **extra)
        ctx.call(f"secret.remove.{label}", "DELETE", secret + "?scope=global&name=TOKEN", **extra)
    for label, headers in [("config", {}), ("config.bad", {"x-opencode-directory": bad})]:
        status, body = ctx.call(label, "GET", "/api/config", record=False, **({"headers": headers} if headers else {}))
        ctx.rec(f"{label}.experimental", {"status": status, "experimental": (body.get("data") or {}).get("experimental")
                                          if isinstance(body, dict) else body})
    _write_global(ctx, '{\n  // keep this comment\n  $PROVIDERS,\n  "experimental": { "subagent_depth": 2 }\n}\n')
    for label, body in [
        ("patch.both", {"experimental": {"mcp_apps": True, "env_secrets": True, "codemode_wait": True}}),
        ("patch.removed-only", {"experimental": {"env_secrets": True, "idle_compaction": True}}),
        ("patch.removed-not-boolean", {"experimental": {"env_secrets": "yes"}}),
        ("patch.removed-null", {"experimental": {"mcp_apps": None, "env_secrets": None}}),
    ]:
        status, data = ctx.call(label, "PATCH", CONFIG, body, record=False)
        with open(_global_config(ctx)) as f:
            ctx.rec(label, {"status": status, "body": data if status != 204 else None, "file": f.read()})
    ctx.call("flag.after-patches", "GET", "/api/experimental/flag")
