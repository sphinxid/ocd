"""opencode 2.6.4's models.dev catalog (batch S8 of the 2.6.4 catch-up): the v9 catalog shape (the ChatGPT plan lists
with each model's modalities, `experimental.defaultVariant`, the `speech` type in the catalog request), the compiled
snapshot the 2.6.4 binary embeds with the provider plugins over it (the Claude and OpenAI context caps, the Persistent
variant), the `models-dev:v9` row with the `v7` and `v8` rows freed at boot, and a malformed row repaired despite
fresh check metadata.

From the 2.6.7 catch-up the row is 2.6.7's `models-dev:v10` (`ROW`), and `v9` is seeded and freed with `v7` and `v8`,
so the group compares against the 2.6.7 binary; the catalog contents still follow 2.6.4 until the 2.6.7 catalog lands.

Every fetch goes to the harness's mock: `OPENCODE_MODELS_URL` names it, and the dead proxy stays in front of
everything else. No scenario turns on `machines`."""
import json
import os
import sqlite3
import time

from parity.artifact import database
from parity.catalog251 import KEYS, _catalog, _fetches, _kv_rows, _lists, _models, _wait_models
from parity.registry import scenario

CATALOG_PATH = ("/experimental/v2.0/api.json?type=chat,decision,image,video,realtime,embedding,transcription,speech"
                "&include=openai-codex,openai-chatgpt")
ROW = "models-dev:v10:catalog"
CLAUDE = ("claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2")


def _catalog264():
    """catalog251's catalog plus what 2.6.4 reads from it: Anthropic's models that declare a default effort (and have
    1M windows, which the Claude caps cut to 432k), OpenAI's `gpt-6.3-astra` (the Persistent variant), a model whose
    declared default its API doesn't offer, a speech model, and a transcription model on Chat Completions."""
    out = _catalog()
    snap = json.load(open(os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
                                       "assets", "models-dev", "snapshot.txt")))
    for mid in CLAUDE:
        if mid in snap["anthropic"]["models"]:
            out["anthropic"]["models"][mid] = snap["anthropic"]["models"][mid]
    out["openai"]["models"]["gpt-6.3-astra"] = snap["openai"]["models"]["gpt-6.3-astra"]
    acme = out["acme"]["models"]
    base = {key: value for key, value in acme["acme-3"].items() if key != "cost"}
    effort = ["low", "medium", "high"]
    acme["acme-default"] = {**base, "id": "acme-default", "name": "Acme Default",
                            "capabilities": {"tools": {"supported": True},
                                             "reasoning": {"supported": True, "effort": effort,
                                                           "default": {"type": "effort", "value": "medium"}},
                                             "service_tier": ["priority"]}}
    acme["acme-unoffered"] = {**base, "id": "acme-unoffered", "name": "Acme Unoffered",
                              "capabilities": {"tools": {"supported": True},
                                               "reasoning": {"supported": True, "effort": effort,
                                                             "default": {"type": "effort", "value": "max"}}}}
    acme["acme-speak"] = {**base, "id": "acme-speak", "name": "Acme Speak", "type": "speech",
                          "modalities": {"input": ["text"], "output": ["audio/mpeg"]},
                          "api": {"speech": {"base_url": "https://api.acme.test/v1",
                                             "sdk": {"opencodeai": "@opencode/ai/providers/openai-compatible/speech"}}}}
    acme["acme-listen"] = {**base, "id": "acme-listen", "name": "Acme Listen", "type": "transcription",
                           "modalities": {"input": ["audio/wav"], "output": ["text"]},
                           "api": {"chat-completions": {"base_url": "https://api.acme.test/v1",
                                                        "sdk": {"opencodeai": "@opencode/ai/providers/alibaba/chat"}}}}
    return out


def _focus(models):
    """The models the 2.6.4 catalog changes: Claude's (context caps), the declared defaults, OpenAI's Persistent and
    capped models, and `acme`'s."""
    picked = []
    for m in models:
        mid, pid = m.get("id", ""), m.get("providerID", "")
        experimental = m.get("experimental") or {}
        if (pid == "acme" or mid.startswith("claude") or "defaultVariant" in experimental
                or mid in ("gpt-6.3-astra", "gpt-6.2-sol", "gpt-5.5", "gpt-6-luna")):
            picked.append({"providerID": pid, "id": mid, "limit": m.get("limit"), "type": m.get("type"),
                           "experimental": experimental or None,
                           "variants": [v.get("id") for v in m.get("variants") or []],
                           "capabilities": m.get("capabilities")})
    return picked


def _seed_v7_v8(ctx, source):
    """Rows as 2.5.1 (`v7`), a 2.6.x build before v9 (`v8`) and 2.6.4 (`v9`) cached them, for the default source and
    this one."""
    con = sqlite3.connect(database(ctx))
    now = int(time.time() * 1000)
    try:
        for prefix in ("models-dev:v7:catalog", "models-dev:v8:catalog", "models-dev:v9:catalog"):
            for key in (prefix, f"{prefix}:{source}"):
                for k, v in ((key, {"updatedAt": now, "digest": "old", "version": "old", "base": "", "dateCosts": []}),
                             (f"{key}:meta", {"updatedAt": now, "digest": "old", "version": "old"})):
                    con.execute("INSERT OR REPLACE INTO kv (key, value, time_created, time_updated) VALUES (?, ?, ?, ?)",
                                (k, json.dumps(v), now, now))
        con.commit()
    finally:
        con.close()


def _hash_of(ctx):
    """The hash suffix of the mock source's `ROW` key, from the row the first start wrote."""
    con = sqlite3.connect(database(ctx))
    try:
        rows = [r[0] for r in con.execute("SELECT key FROM kv WHERE key LIKE ? AND key NOT LIKE '%:meta'",
                                          (f"{ROW}:%",))]
    finally:
        con.close()
    return rows[0].split(":")[3] if rows else None


def _start_fetching(ctx, catalog):
    ctx.mock.routes[CATALOG_PATH] = (200, catalog, {"etag": 'W/"cat264"'})
    ctx.env_extra.update(KEYS)
    ctx.env_extra["OPENCODE_DISABLE_MODELS_FETCH"] = "0"
    ctx.env_extra["OPENCODE_MODELS_URL"] = f"http://127.0.0.1:{ctx.mock.port}"


@scenario("catalog264", timeout=240)
def catalog264_bundled(ctx):
    """The compiled catalog the 2.6.4 binary embeds, with keys for six providers: `/api/model`, `/api/provider` and
    `/api/model/default`, then the models 2.6.4 changes (Claude's capped at 432k, the declared default variants,
    OpenAI's Persistent variant and context caps under an API key) and the models of each type."""
    ctx.set_script([])
    ctx.make_project()
    ctx.env_extra.update(KEYS)
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: len({m.get("providerID") for m in models}) >= 5)
    _lists(ctx, "bundled")
    models = _models(ctx, "bundled.model", record=False)
    ctx.rec("bundled.focus", _focus(models))
    ctx.rec("bundled.defaults", sorted(f"{m['providerID']}/{m['id']}={m['experimental']['defaultVariant']}"
                                       for m in models if (m.get("experimental") or {}).get("defaultVariant")))


@scenario("catalog264", timeout=300)
def catalog264_fetch_and_cache(ctx):
    """A catalog fetched from a mock models.dev with the v9 request (`speech` among the types): the models listed
    once it arrives, the one fetch without `If-None-Match`, and the `models-dev:v10:catalog:<hash>` row and its check
    row (the ChatGPT plan lists with modalities, the default variants). Then `v7`, `v8` and `v9` rows put beside it for this
    source and the default one: the next start frees this source's, keeps the default source's, and reads its own row
    without fetching."""
    ctx.set_script([])
    ctx.make_project()
    _start_fetching(ctx, json.dumps(_catalog264()))
    ctx.start()
    ctx.booted()
    arrived = _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models))
    ctx.rec("fetched", arrived)
    _lists(ctx, "fetched")
    ctx.rec("fetched.focus", _focus(_models(ctx, "fetched.model", record=False)))
    ctx.stop()
    ctx.rec("fetch.calls", _fetches(ctx.mock.requests))
    ctx.rec("kv.after-fetch", _kv_rows(ctx))

    source = _hash_of(ctx)
    _seed_v7_v8(ctx, source)
    ctx.rec("kv.seeded", sorted(k.replace(source or "-", "<hash>") for k in _kv_rows(ctx) or {}))
    before = len(ctx.mock.requests)
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models))
    _models(ctx, "restart.model")
    ctx.stop()
    ctx.rec("restart.fetch.calls", _fetches(ctx.mock.requests[before:]))
    ctx.rec("kv.after-restart", sorted(k.replace(source or "-", "<hash>") for k in _kv_rows(ctx) or {}))


@scenario("catalog264", timeout=300)
def catalog264_malformed_row(ctx):
    """A catalog row that isn't JSON beside fresh check metadata (#71455): the start serves the bundled catalog,
    evicts both rows and fetches the catalog again without `If-None-Match`, then lists it."""
    ctx.set_script([])
    ctx.make_project()
    _start_fetching(ctx, json.dumps(_catalog264()))
    ctx.start()
    ctx.booted()
    _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models))
    ctx.stop()
    source = _hash_of(ctx)
    key = f"{ROW}:{source}"
    con = sqlite3.connect(database(ctx))
    now = int(time.time() * 1000)
    try:
        con.execute("UPDATE kv SET value = ? WHERE key = ?", ('{"digest":"\\&"}', key))
        meta = json.loads(con.execute("SELECT value FROM kv WHERE key = ?", (f"{key}:meta",)).fetchone()[0])
        meta["updatedAt"] = now
        con.execute("UPDATE kv SET value = ? WHERE key = ?", (json.dumps(meta), f"{key}:meta"))
        con.commit()
    finally:
        con.close()
    before = len(ctx.mock.requests)
    ctx.start()
    ctx.booted()
    repaired = _wait_models(ctx, lambda models: any(m.get("providerID") == "acme" for m in models))
    ctx.rec("repaired", repaired)
    deadline = time.time() + 20
    while time.time() < deadline and not _fetches(ctx.mock.requests[before:]):
        time.sleep(0.5)
    time.sleep(2)
    ctx.stop()
    ctx.rec("repair.fetch.calls", _fetches(ctx.mock.requests[before:]))
    rows = _kv_rows(ctx) or {}
    ctx.rec("kv.after-repair", sorted(rows))
    row = rows.get(f"{ROW}:<hash>") or {}
    ctx.rec("kv.after-repair.row", {"base": isinstance(row.get("base"), list), "digest": "digest" in row})
