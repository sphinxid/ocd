"""opencode 2.5.1's models.dev catalog (batch S5 of the 2.5.1 catch-up): the bundled catalog (the compiled one the
2.5.1 release binary embeds, with each provider's speeds list and the dated promotions) listed with the
`model_speeds` and `model_promotions` flags off, and a catalog fetched from a mock models.dev (`OPENCODE_MODELS_URL`
on loopback) cached under `models-dev:v7`, both lists in one row, with the `v5` and `v6` rows freed at boot.

The `v7` row is 2.5.1's: 2.6.4 and ocd request the catalog with `speech` among the types, which this group's mock
doesn't serve, and cache `models-dev:v9`. Against 2.6.4 `catalog251_fetch_and_cache` still runs side by side but
checks only a failed fetch and the old rows; `catalog264` checks the `v9` row.

Every fetch goes to the harness's mock: `OPENCODE_MODELS_URL` names it, and the dead proxy stays in front of
everything else. No scenario turns on `machines`."""
import base64
import gzip
import json
import os
import sqlite3
import time
import urllib.parse

from parity.artifact import database
from parity.registry import scenario

CATALOG_PATH = ("/experimental/v2.0/api.json?type=chat,decision,image,video,realtime,embedding,transcription"
                "&include=openai-codex,openai-chatgpt")
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
KEYS = {"OPENAI_API_KEY": "test", "ANTHROPIC_API_KEY": "test", "GEMINI_API_KEY": "test", "XAI_API_KEY": "test",
        "DEEPSEEK_API_KEY": "test", "ACME_API_KEY": "test"}


def _models(ctx, label, record=True):
    q = urllib.parse.quote(ctx.project)
    status, body = ctx.call(label, "GET", f"/api/model?directory={q}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    items = sorted(data, key=lambda m: (m.get("providerID", ""), m.get("id", ""))) if isinstance(data, list) else data
    if record:
        ctx.rec(label, {"status": status, "data": items})
    return items if isinstance(items, list) else []


def _lists(ctx, prefix):
    q = urllib.parse.quote(ctx.project)
    _models(ctx, f"{prefix}.model")
    status, body = ctx.call(f"{prefix}.provider", "GET", f"/api/provider?directory={q}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    ctx.rec(f"{prefix}.provider", {"status": status, "data": sorted(data, key=lambda p: p.get("id", ""))
                                   if isinstance(data, list) else data})
    ctx.call(f"{prefix}.default", "GET", f"/api/model/default?directory={q}")


def _wait_models(ctx, done, timeout=60):
    """Until `done(models)`, then until the list is unchanged for 3 s (the providers of a boot load one by one)."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        models = _models(ctx, "poll", record=False)
        if done(models):
            stable = time.time()
            while time.time() < deadline and time.time() - stable < 3:
                time.sleep(0.5)
                again = _models(ctx, "poll", record=False)
                if again != models:
                    models, stable = again, time.time()
            return True
        time.sleep(0.5)
    return False


def _snapshot():
    with open(os.path.join(ROOT, "assets", "models-dev", "snapshot.txt")) as f:
        return json.load(f)


def _catalog():
    """A small catalog: OpenAI's tiered models (one with a dated introductory tier price), Anthropic's fast tier on
    Messages, OpenCode's dated Gemini prices, the ChatGPT plan lists, and `acme`, whose base model and one tier are on
    offer until 2999 (a promotion while the flag is off)."""
    snap = _snapshot()
    keep = {"openai": ["gpt-6.2-sol", "gpt-5.5", "gpt-6-luna", "gpt-5.5-pro", "gpt-4o"],
            "anthropic": ["claude-opus-5-5", "claude-opus-5"],
            "opencode": ["gemini-4-argon", "gemini-3.7-flash", "gpt-6.2-sol", "claude-opus-5"]}
    out = {}
    for pid, ids in keep.items():
        provider = json.loads(json.dumps(snap[pid]))
        provider["models"] = {k: v for k, v in provider["models"].items() if k in ids}
        out[pid] = provider
    for pid in ("openai-codex", "openai-chatgpt"):
        out[pid] = snap[pid]
    base = {"type": "chat", "release_date": "2026-01-01", "modalities": {"input": ["text"], "output": ["text"]},
            "limit": {"context": 128000, "output": 8192},
            "api": {"responses": {"base_url": "https://api.acme.test/v1",
                                  "sdk": {"opencodeai": "@opencode/ai/providers/openai/responses"}}}}
    caps = {"tools": {"supported": True}, "reasoning": {"supported": False}, "temperature": True}
    out["acme"] = {"id": "acme", "name": "Acme", "env": ["ACME_API_KEY"], "models": {
        "acme-1": {**base, "id": "acme-1", "name": "Acme One",
                   "capabilities": {**caps, "service_tier": ["ultrafast", "flex"]},
                   "cost": {"text": {"input": {"price": 2, "cache": {"read": 0.2}}, "output": {"price": 10}},
                            "multipliers": [
                                {"when": {"date": {"lt": "2999-01-01"}}, "factor": 0.5},
                                {"when": {"service_tier": {"equals": "flex"}}, "factor": 0.5},
                                {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"lt": "2999-01-01"}},
                                 "factor": 2},
                                {"when": {"service_tier": {"equals": "ultrafast"}, "date": {"gte": "2999-01-01"}},
                                 "factor": 4}]},
                   "experimental": {"modes": {"ultrafast": {"body": {"service_tier": "ultrafast"}},
                                              "pro": {"body": {"reasoning": {"mode": "pro"}}}}}},
        "acme-2": {**base, "id": "acme-2", "name": "Acme Two",
                   "capabilities": {**caps, "service_tier": "flex"}},
        "acme-3": {**base, "id": "acme-3", "name": "Acme Three", "capabilities": caps,
                   "cost": {"text": {"input": {"price": 1}, "output": {"price": 4}},
                            "multipliers": [{"when": {"date": {"lte": "2998-12-31"}}, "factor": 0}]}},
    }}
    return out


def _fetches(requests):
    """The catalog requests the mock answered: the path and `If-None-Match`."""
    out = []
    for r in requests:
        if r.get("kind") == "GET" and "api.json" in (r.get("path") or ""):
            headers = {k.lower(): v for k, v in (r.get("headers") or {}).items()}
            out.append({"path": r.get("path"), "if-none-match": headers.get("if-none-match")})
    return out


def _gunzip(text):
    return json.loads(gzip.decompress(base64.b64decode(text)))


def _kv_rows(ctx):
    """The `models-dev` KV rows: each key (a source's hash shown as `<hash>`), the row's fields but `updatedAt` and
    `version` (each binary writes its own), `base` decoded, and `dateCosts`."""
    path = database(ctx)
    if not path:
        return None
    con = sqlite3.connect(path)
    try:
        rows = con.execute("SELECT key, value FROM kv WHERE key LIKE 'models-dev%' ORDER BY key").fetchall()
    finally:
        con.close()
    out = {}
    for key, value in rows:
        parts = key.split(":")
        if len(parts) >= 4 and parts[2] == "catalog" and parts[3] != "meta":
            parts[3] = "<hash>"
        row = json.loads(value)
        shown = {k: v for k, v in row.items() if k not in ("updatedAt", "version", "base")}
        shown["version"] = "version" in row
        if row.get("base"):
            shown["base"] = _gunzip(row["base"])
        out[":".join(parts)] = shown
    return out


def _seed_old_rows(ctx, source):
    """Rows as 2.4.6, ocd before 2.5.1 (`v5`) and a 2.5.0 build (`v6`) cached them, for the default source and this
    one."""
    path = database(ctx)
    con = sqlite3.connect(path)
    now = int(time.time() * 1000)
    try:
        for prefix in ("models-dev:v5:catalog", "models-dev:v6:catalog"):
            for key in (prefix, f"{prefix}:{source}"):
                for k, v in ((key, {"updatedAt": now, "digest": "old", "version": "old", "base": "", "dateCosts": []}),
                             (f"{key}:meta", {"updatedAt": now, "digest": "old", "version": "old"})):
                    con.execute("INSERT OR REPLACE INTO kv (key, value, time_created, time_updated) VALUES (?, ?, ?, ?)",
                                (k, json.dumps(v), now, now))
        con.commit()
    finally:
        con.close()


def _hash_of(ctx):
    """The hash suffix of the mock source's v7 key, from the row the first start wrote."""
    con = sqlite3.connect(database(ctx))
    try:
        rows = [r[0] for r in con.execute("SELECT key FROM kv WHERE key LIKE 'models-dev:v7:catalog:%' "
                                          "AND key NOT LIKE '%:meta'")]
    finally:
        con.close()
    return rows[0].split(":")[3] if rows else None


@scenario("catalog251", timeout=240)
def catalog251_bundled(ctx):
    """The bundled catalog with keys for six providers (OpenAI's dated introductory tier prices, the tiers that are
    models only in the speeds list): `/api/model`, `/api/provider` and `/api/model/default` with the flags off show
    the first list and no promotion; the same with `OPENCODE_FLAGS=model_promotions` turned off by name."""
    ctx.set_script([])
    ctx.make_project()
    ctx.env_extra.update(KEYS)
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: len({m.get("providerID") for m in models}) >= 5)
    _lists(ctx, "bundled")
    ctx.stop()
    ctx.env_extra["OPENCODE_FLAGS"] = "-model_promotions,-model_speeds"
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: len({m.get("providerID") for m in models}) >= 5)
    models = _models(ctx, "flags-off.model", record=False)
    ctx.rec("flags-off.experimental", sorted(m["id"] for m in models if "experimental" in m))
    ctx.rec("flags-off.count", len(models))


@scenario("catalog251", timeout=300)
def catalog251_fetch_and_cache(ctx):
    """A catalog fetched from a mock models.dev: the models listed once it arrives (both lists normalized, the first
    shown, promotions stripped), the `models-dev:v7:catalog:<hash>` row and its check row (the normalized snapshots
    with the second list where a provider has speeds, the dated prices and promotions, the digest and ETag), and the
    one fetch without `If-None-Match`. Then `v5` and `v6` rows put beside it (as 2.4.6, ocd before 2.5.1 and 2.5.0
    left them) for this source and the default one: the next start frees this source's (the rows of the key in use,
    as upstream derives them), keeps the default source's, and reads its own row without fetching."""
    catalog = json.dumps(_catalog())
    ctx.set_script([])
    ctx.mock.routes[CATALOG_PATH] = (200, catalog, {"etag": 'W/"cat1"'})
    ctx.make_project()
    ctx.env_extra.update(KEYS)
    ctx.env_extra["OPENCODE_DISABLE_MODELS_FETCH"] = "0"
    ctx.env_extra["OPENCODE_MODELS_URL"] = f"http://127.0.0.1:{ctx.mock.port}"
    ctx.start()
    ctx.booted()
    arrived = _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models))
    ctx.rec("fetched", arrived)
    _lists(ctx, "fetched")
    ctx.stop()
    ctx.rec("fetch.calls", _fetches(ctx.mock.requests))
    ctx.rec("kv.after-fetch", _kv_rows(ctx))

    source = _hash_of(ctx)
    _seed_old_rows(ctx, source)
    ctx.rec("kv.seeded", sorted(k.replace(source or "-", "<hash>") for k in _kv_rows(ctx) or {}))
    before = len(ctx.mock.requests)
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models))
    _models(ctx, "restart.model")
    ctx.stop()
    ctx.rec("restart.fetch.calls", _fetches(ctx.mock.requests[before:]))
    ctx.rec("kv.after-restart", sorted(_kv_rows(ctx) or {}))
