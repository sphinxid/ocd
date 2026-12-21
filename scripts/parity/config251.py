"""opencode 2.5.1's config, policy and pairing changes (batch S2 of the 2.5.1 catch-up): `Config.Patch` for any agent's
model (V1 `mode`/`agent` blocks edited in place, `model#variant` split) and the `mcp_apps`/`env_secrets` keys; the
`identities` config decoded, with `identity` on providers and remote MCP servers; paired sessions that last until the
password changes (a 400-day cookie); `plugin.use` checked against what npm installs.

No scenario turns on `machines` or `identities`; nothing here reaches npm (every package spec is blocked)."""
import base64
import hashlib
import hmac
import http.client
import json
import os
import time
import urllib.parse

from parity.harness import LOCAL_PROVIDERS, PASSWORD
from parity.plugins import BUN, plugin_files
from parity.registry import scenario

CONFIG = "/api/experimental/config"


def _global_config(ctx):
    return os.path.join(ctx.state, "config", "opencode", "opencode.jsonc")


def _write_global(ctx, text):
    """The global config the patch edits, keeping the harness's dead local-provider endpoints."""
    providers = json.dumps({"providers": LOCAL_PROVIDERS})[1:-1]
    with open(_global_config(ctx), "w") as f:
        f.write(text.replace("$PROVIDERS", providers))


def _patch(ctx, label, body):
    """PATCH the config, then record the status, the global file as written and the agents and experimental keys the
    server reads back."""
    status, data = ctx.call(label, "PATCH", CONFIG, body, record=False)
    with open(_global_config(ctx)) as f:
        text = f.read()
    ctx.rec(label, {"status": status, "body": data if status != 204 else None, "file": text})
    _, config = ctx.call(label + ".read", "GET", "/api/config", record=False)
    entries = config.get("data") if isinstance(config, dict) else config
    if isinstance(entries, list):
        doc = next((e for e in entries if str(e.get("path", "")).endswith("config/opencode/opencode.jsonc")), {})
        info = doc.get("info") or {}
    else:
        info = entries or {}
    ctx.rec(label + ".read", {"agents": info.get("agents"), "experimental": info.get("experimental")})


@scenario("config251")
def config251_patch_agents(ctx):
    """`PATCH /api/experimental/config` with `agents` as a record of any agent: native blocks get `model#variant`
    as written; V1 `agent.<id>` and `mode.<id>` blocks (mode first) are edited in place with the variant split out,
    cleared with their variant, and pruned when empty; a cleared model keeps `{}` while a legacy key still supplies
    one (`small_model` for title, a V1 block beside a native one); comments survive; bad model references are refused
    and an empty agent ID is dropped without its value being checked."""
    ctx.set_script([])
    ctx.make_project()
    # The harness writes the global config when the server starts; the patch reads the file afresh.
    ctx.start()
    ctx.booted()
    _write_global(ctx, """{
  // keep this comment
  $PROVIDERS,
  "small_model": "legacy/small",
  "agent": {
    "explore": { "prompt": "Stay concise", "model": "legacy/fast" },
    "reviewer": { "mode": "subagent", "description": "Strict", "model": "legacy/old", "variant": "low" },
    "both": { "model": "agent/both" }
  },
  "mode": {
    "audit": { "prompt": "Audit security", "model": "legacy/audit" },
    "both": { "model": "mode/both" }
  },
  "agents": {
    "native": { "description": "Native", "model": "native/model" },
    "shadow": { "model": "native/shadow" }
  }
}
""")
    _patch(ctx, "patch.set", {"agents": {
        "general": {"model": "openai/gpt-5#high"},
        "reviewer": {"model": "anthropic/claude-sonnet-4-6#high"},
        "audit": {"model": "openai/gpt-5"},
        "both": {"model": "x/y#z"},
        "native": {"model": "anthropic/claude-haiku-4-5#low"},
    }})
    _patch(ctx, "patch.clear", {"agents": {"explore": {"model": None}, "reviewer": {"model": None},
                                           "both": {"model": None}, "general": {"model": None}}})
    _patch(ctx, "patch.title", {"agents": {"title": {"model": None}}})
    _patch(ctx, "patch.title.set", {"agents": {"title": {"model": "a/b#c"}}})
    _patch(ctx, "patch.native.clear", {"agents": {"native": {"model": None}, "shadow": {}}})
    _patch(ctx, "patch.reviewer.reset", {"agents": {"reviewer": {"model": "p/q"}}})
    _patch(ctx, "patch.numeric", {"agents": {"b": {"model": "p/b"}, "10": {"model": "p/ten"}, "2": {"model": "p/two"}}})
    for label, body in [
        ("patch.bad-model", {"agents": {"x": {"model": "not-a-model-ref"}}}),
        ("patch.empty-id", {"agents": {"": {"model": "a/b"}}}),
        ("patch.empty-id.bad-model", {"agents": {"": {"model": "not-a-model-ref"}}}),
        ("patch.empty-id.bad-value", {"agents": {"": "a/b"}}),
        ("patch.bad-agent", {"agents": {"x": "a/b"}}),
        ("patch.extra-key", {"agents": {"x": {"model": "a/b", "variant": "c"}}}),
    ]:
        status, data = ctx.call(label, "PATCH", CONFIG, body, record=False)
        ctx.rec(label, {"status": status, "body": data})
    with open(_global_config(ctx)) as f:
        ctx.rec("file.after-refusals", f.read())


@scenario("config251")
def config251_patch_flags(ctx):
    """`experimental.mcp_apps` and `experimental.env_secrets` in the patch: set, changed, removed with null, beside
    other experimental keys; a non-boolean is refused; the flag route follows the global config."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.booted()
    _write_global(ctx, '{\n  // keep this comment\n  $PROVIDERS,\n  "experimental": { "subagent_depth": 2 }\n}\n')
    _patch(ctx, "patch.mcp_apps", {"experimental": {"mcp_apps": True}})
    ctx.call("flag.after-mcp_apps", "GET", "/api/experimental/flag")
    _patch(ctx, "patch.both", {"experimental": {"mcp_apps": False, "env_secrets": True}, "shell": "/bin/sh"})
    ctx.call("flag.after-both", "GET", "/api/experimental/flag")
    _patch(ctx, "patch.clear", {"experimental": {"mcp_apps": None, "env_secrets": None}, "shell": None})
    _patch(ctx, "patch.empty", {"experimental": {}})
    for label, body in [("patch.bad-mcp_apps", {"experimental": {"mcp_apps": "yes"}}),
                        ("patch.unknown-flag", {"experimental": {"identities": True}})]:
        status, data = ctx.call(label, "PATCH", CONFIG, body, record=False)
        ctx.rec(label, {"status": status, "body": data})
    with open(_global_config(ctx)) as f:
        ctx.rec("file.after-refusals", f.read())


@scenario("config251")
def config251_identities(ctx):
    """`identities` decodes with the flag off: OpenID Connect and command identities in schema order, malformed ones
    dropped (a port out of range, an unknown token kind, a missing client ID, a command that isn't a list, an unknown
    type); `identity` on a provider and on a remote MCP server (disabled, on a dead loopback port) is kept."""
    ctx.set_script([])
    ctx.make_project(config_extra={
        "identities": {
            "acme": {"redirect_uri": "http://127.0.0.1:8765/callback", "callback_port": 8765, "token": "id",
                     "scope": "openid offline_access", "client_secret": "s", "client_id": "ocd",
                     "issuer": "https://sso.acme.example", "name": "Acme SSO", "type": "oidc", "extra": True},
            "vault": {"command": ["vault", "token", "lookup"], "name": "Vault", "type": "command"},
            "port": {"type": "oidc", "name": "x", "issuer": "https://i", "client_id": "c", "callback_port": 0},
            "float": {"type": "oidc", "name": "x", "issuer": "https://i", "client_id": "c", "callback_port": 80.5},
            "token": {"type": "oidc", "name": "x", "issuer": "https://i", "client_id": "c", "token": "refresh"},
            "missing": {"type": "oidc", "name": "x", "issuer": "https://i"},
            "string": {"type": "command", "name": "x", "command": "vault token"},
            "kind": {"type": "saml", "name": "x"},
        },
        "mcp": {"servers": {"docs": {"type": "remote", "url": "http://127.0.0.1:9/mcp", "identity": "acme",
                                     "disabled": True}}},
    })
    path = os.path.join(ctx.project, "opencode.json")
    with open(path) as f:
        cfg = json.load(f)
    cfg["providers"]["mock"]["identity"] = "acme"
    with open(path, "w") as f:
        json.dump(cfg, f, indent=2)
    empty = os.path.join(ctx.project, "empty")
    os.makedirs(empty)
    with open(os.path.join(empty, "opencode.json"), "w") as f:
        json.dump({"identities": {}}, f)
    ctx.start()
    ctx.booted()
    _, config = ctx.call("config", "GET", "/api/config", record=False)
    data = config.get("data") if isinstance(config, dict) else config
    pick = (lambda info: {"identities": info.get("identities"), "provider": (info.get("providers") or {}).get("mock"),
                          "mcp": info.get("mcp")})
    if isinstance(data, list):
        ctx.rec("config", [pick(e.get("info") or {}) for e in data if e.get("type") == "document"])
    else:
        ctx.rec("config", pick(data or {}))
    _, config = ctx.call("config.empty", "GET", "/api/config", record=False, headers={"x-opencode-directory": empty})
    data = config.get("data") if isinstance(config, dict) else config
    ctx.rec("config.empty", data.get("identities") if isinstance(data, dict) else
            [(e.get("info") or {}).get("identities") for e in data if e.get("type") == "document"])
    ctx.call("provider.list", "GET", "/api/provider")


def _sign(stamp):
    key = hmac.new(PASSWORD.encode(), b"opencode-session-v1", hashlib.sha256).digest()
    return base64.urlsafe_b64encode(hmac.new(key, stamp.encode(), hashlib.sha256).digest()).decode().rstrip("=")


def _raw(ctx, method, path, headers):
    u = urllib.parse.urlparse(ctx.server_url)
    conn = http.client.HTTPConnection(u.hostname, u.port, timeout=30)
    conn.request(method, path, headers=headers)
    resp = conn.getresponse()
    body = resp.read()
    out = {"status": resp.status, "location": resp.getheader("location"), "set-cookie": resp.getheader("set-cookie")}
    conn.close()
    try:
        out["body"] = json.loads(body) if body else None
    except ValueError:
        out["body"] = body.decode(errors="replace")[:200]
    return out


@scenario("config251")
def config251_pairing(ctx):
    """Paired sessions: a token's stamp is 400 days ahead and the browser cookie's Max-Age is 400 days; a token whose
    stamp is long past (as an older version issued it) still authenticates, by Basic auth and by cookie, while a
    tampered one, one signed with another password and a non-canonical stamp don't."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.booted()
    status, pair = ctx.call("pair", "POST", "/api/pair", record=False)
    connected = _raw(ctx, "GET", f"/auth/connect/{pair['code']}", {"accept": "application/json"})
    token = (connected.get("body") or {}).get("token", "")
    stamp = token.split(".")[0] if "." in token else ""
    ctx.rec("connect.json", {"status": connected["status"], "token.parts": len(token.split(".")),
                             "stamp.days-ahead": round((int(stamp or 0) - time.time()) / 86400) if stamp else None})
    _, pair = ctx.call("pair.browser", "POST", "/api/pair", record=False)
    browser = _raw(ctx, "GET", f"/auth/connect/{pair['code']}", {"accept": "text/html", "host": "127.0.0.1:4096"})
    cookie = browser.get("set-cookie") or ""
    name, _, rest = cookie.partition("=")
    value, _, attributes = rest.partition(";")
    # Since 2.6 a browser's link redirects to `/#pair=<code>` with no cookie (see web264).
    location = (browser.get("location") or "").replace(pair["code"], "<code>")
    ctx.rec("connect.browser", {"status": browser["status"], "location": location, "cookie.name": name,
                                "cookie.attributes": attributes.strip(), "cookie.token-parts": len(value.split("."))})
    old = f"1000000000.{_sign('1000000000')}"
    for label, credential in [
        ("issued", token),
        ("past-stamp", old),
        ("tampered-stamp", f"1000000001.{_sign('1000000000')}"),
        ("tampered-mac", old + "x"),
        ("other-password", "1000000000." + base64.urlsafe_b64encode(hmac.new(
            hmac.new(b"other", b"opencode-session-v1", hashlib.sha256).digest(), b"1000000000",
            hashlib.sha256).digest()).decode().rstrip("=")),
        ("plus-stamp", f"+1000000000.{_sign('+1000000000')}"),
        ("unsafe-stamp", f"9007199254740993.{_sign('9007199254740993')}"),
    ]:
        basic = base64.b64encode(f"opencode:{credential}".encode()).decode()
        ctx.rec(f"basic.{label}", _raw(ctx, "GET", "/api/project", {"authorization": f"Basic {basic}"})["status"])
        ctx.rec(f"cookie.{label}", _raw(ctx, "GET", "/api/project", {
            "host": "127.0.0.1:4096", "cookie": f"opencode_session_4096={credential}"})["status"])


@scenario("config251")
def config251_plugin_policy(ctx):
    """`plugin.use` against what npm installs, for plugins the config lists: an alias is checked as its package, a
    Git shortcut as npm records it (`github:…`, which no wildcard allow matches), a spec npm can't parse is blocked by
    any deny, an absolute path is resolved before the check, a local plugin by its path. Every package spec is
    blocked, so nothing is installed; the local fixture plugins that are allowed load."""
    ctx.env_extra["OCD_BUN_PATH"] = BUN
    ctx.set_script([])
    project = ctx.project
    plugins = [
        "./plugins/promise-plugin",
        "./plugins/effect-plugin",
        f"{project}/plugins/sub/../invalid",
        "my-alias@npm:opencode-denied",
        "opencode-denied@1.2.3",
        "acme/plugin",
        "github:acme/plugin#v1",
        "x@bad tag",
        "pwn@@acme/approved",
    ]
    policies = [
        {"action": "plugin.use", "resource": "opencode-denied", "effect": "deny"},
        {"action": "plugin.use", "resource": "*", "effect": "deny"},
        {"action": "plugin.use", "resource": f"{project}/plugins/promise-plugin", "effect": "allow"},
        {"action": "plugin.use", "resource": f"{project}/plugins/invalid", "effect": "allow"},
        {"action": "plugin.use", "resource": "@acme/*", "effect": "allow"},
        {"action": "plugin.use", "resource": "github:acme/*", "effect": "allow"},
    ]
    ctx.make_project(files=plugin_files("promise-plugin", "effect-plugin", "invalid"),
                     config_extra={"plugins": plugins, "policies": policies})
    ctx.start()
    ctx.create_session(title="Boot")
    d = f"directory={project}"
    ctx.settle(f"/api/plugin?{d}", timeout=10)
    status, listed = ctx.call("plugin.list", "GET", f"/api/plugin?{d}", record=False)
    items = listed.get("data", listed) if isinstance(listed, dict) else listed

    def configured(value):
        # Built-in plugins are other batches' business (2.5.1 adds some behind flags); keep the configured ones.
        if isinstance(value, list):
            return [configured(v) for v in value
                    if not (isinstance(v, dict) and (v.get("source") or {}).get("type") == "builtin")]
        if isinstance(value, dict):
            return {k: configured(v) for k, v in value.items()}
        return value

    ctx.rec("plugin.list", {"status": status, "body": configured(items)})
    ctx.call("command.list", "GET", f"/api/command?{d}")
