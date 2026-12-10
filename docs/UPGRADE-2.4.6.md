# Catching up with opencode 2.4.6

[← Compatibility](COMPATIBILITY.md)

Status: planned (2026-12-10). ocd tracks opencode 2.4.5 ([UPGRADE-2.4.5.md](UPGRADE-2.4.5.md)) and was released
as v0.5.5. Upstream released 2.4.6 (commit `9f37636`) on Dec 8, 186 commits after 2.4.5.

How it was planned: six read-only reviews of the tree diff `v2.4.5..v2.4.6`, one each for core, Code Mode and
automations, providers and MCP, the TUI and CLI, machines and the rest, and the Code Mode language (psychoscript
0.11.0 → 0.15.0, read from the npm packages). Items two reviews both found are counted once. As in 2.4.5, the
opt-in features are ported in the same catch-up, each off unless its flag is on, as in a release build; the one
exception is `rich_media`, which is left out (decided 2026-12-10). Upstream's own Rust client (`packages/cli-rs`) is
still only published as a hand-started prerelease (`cli-rs-v*`), not as the `opencode` of a release, so it stays out
of scope. Anything that opens a non-HTTP path (iroh, QUIC, peer links), posts to a real push relay or publishes to a
public cloud is excluded whatever the flag.

## What changes upstream

- **Database**: 4 migrations (70 → 74): `artifact` (moves the KV `artifact:item:*` records into a new table and
  deletes them), `artifact-provider` (visibility, destination, manifest, receipt), and the Code Mode REPL's
  `codemode_repl` and `codemode_repl_metadata`. They run whatever the flags, so ocd's artifact store has to move to
  the table on day one or artifacts vanish once 2.4.6 has run on the same data.
- **API**: 205 → 207 operations and 579 → 598 schemas. New: `experimental.session.contextUsage` and `contextRaw`
  (not behind a flag). `server.pair` and `server.connect` gain a 403; the artifact routes gain
  `ProviderNotFoundError`; `Model.Speed` and `Model.Info.experimental` go. No new events.
- **Flags**: `model_speeds` removed (ocd ported it in 2.4.5, so this is a removal, `/speed` and `/fast` included);
  `codemode_repl` added as opt-in only (off even with `OPENCODE_FLAGS=all`, needs `full_codemode`); `rich_media`
  added (TUI only, off in a release).
- **Prompts**: the system prompts' parallel tool call line changes (every recorded request changes); the execute
  description gains a `Promise.allSettled` line; the Code Mode catalog gains `opencode.session` (interrupt without
  `full_codemode`) and a `classify` tool whenever a decision model exists (in practice always).
- **Media**: audio and video read for Gemini's native routes with their own rolling budget, a stricter sniffer,
  password-protected PDFs replaced by a notice, image bytes sniffed and base64 checked, recovery from media-count and
  payload-too-large rejections (trim older media and retry up to 4 times, else compact), bare MIME types for MCP
  media, compaction estimates for audio and video.
- **Providers**: the models.dev cache moves to a `v5` KV key (gzipped, fenced by version; 2.4.6 deletes `v4`, ocd's
  key), Responses replays send `status: "completed"` on tool calls, OpenCode Go refusals become `provider.go-access`,
  native compaction windows are stored under `native`, a refreshed bundled catalog, small decision, websearch, video
  and OAuth fixes.
- **Policy**: a managed policy that denies the new `experimental.server.pair` action turns remote access off:
  non-loopback peers and paired sessions get 403s, pairing and connect refuse, the tunnel doesn't start, and
  `pair --remote` / `service set remote true` refuse.
- **Code Mode and automations**: the `classify` tool, `opencode.models` type `decision`, subagent automation targets
  with a `model`, `running` on automations, an error for an oversized code result. With `full_codemode`, a planned
  service restart now saves running scripts and resumes them at the next start. psychoscript 0.15 turns a function
  into its source text where 0.11 gave `[object Function]`; the rest of 0.15 is the persistent-session engine the
  new opt-in REPL uses.
- **TUI and CLI**: slash commands listed once, `prompt.hints`, OpenCode Go rows in `/usage`, prompt history and stash
  written atomically, `--server` scheme inference, `OSC7577_TOKEN` cleared, ACP goal updates, OpenTunnel 0.6.2.
  OpenTUI is unchanged; Markdown math and Mermaid are untouched.

## Batches

On by default:

| # | Batch | Days |
|---|---|---|
| S0 | Foundation: flag registry (drop `model_speeds`, add `codemode_repl` opt-in only and `rich_media`), OpenAPI 207/598, the 4 migrations and `schema.sql`, the artifact store on the new table, `experimental.machine_relays` and the new policy action accepted | 2.25 |
| S1 | Catalog: the `model_speeds` removal (catalog, compiled snapshot format, config, TUI `/speed` `/fast`), models.dev KV v5, the refreshed bundled catalog | 2.25 |
| S2 | Media: sniffer, audio/video read and budgets, bare MIME, estimates, media-limit and payload-too-large classification and recovery, PDF passwords, inline image checks, attachment labels | 5.6 |
| S3 | Context usage and raw context routes (after S2) | 3 |
| S4 | Session, server and policy: remote access policy (server and CLI), go-access, native window key, compaction hook windows, resume during settlement, video polling, ACP goal, `OSC7577_TOKEN`, Windows lock retry, OpenTunnel 0.6.2, the 3 s handoff wait, prompt text | 3.6 |
| S5 | Providers wire and MCP: Responses `status` and continuation budget, decision descriptions, Gemini key fallbacks, websearch parsing, OAuth loopback check, Dropbox, the 16 recordings re-synced | 1.7 |
| S6 | Code Mode surface and language: `classify`, `opencode.models` decision type, interrupt ungated, texts, catalog updates for newly shown tools, function-to-source; corpora re-recorded | 4.2 |
| S7 | Automations: subagent target `model`, `running`, oversized code result | 2 |
| S8 | TUI and CLI: slash autocomplete, `prompt.hints`, `/usage` Go rows, history and stash writes, `--server` | 1.5 |

Opt-in (ported now; each stays off unless its flag is on, as in a release build):

| # | Batch | Days |
|---|---|---|
| S9 | `artifacts` as 2.4.6 has them: providers with audiences and destinations, saved copies, live reads, `artifact.json` bundles, folder publishing, the `artifact_publish` permission, the Console provider and the plugin helper domain (after S0) | 6 |
| S10 | `home_memory` and `sqlite_fts` fixes | 0.6 |
| S11 | `machines`, the HTTP parts: key checks on connect and re-pair, checked file replies, write lane priority, reconnect drain, stdin EOF on failure | 2.5 |
| S12 | `full_codemode` handoff and restart: refusing new scripts during a handoff, the handoff route, sibling interrupts, `resume: true` notices, uninterruptible settlement, only `execute` keeping durable data | 3.25 |
| S13 | `codemode_agents`: the guide-change notice, `agent()` waiting for its child's scripts (after S12) | 1.1 |
| S14 | Code Mode REPL engine (`codemode_repl`): persistent top-level bindings and redeclaration, concurrent cells, per-cell budgets; then saving and restoring a session (ocd's own format, checked by build id as upstream does), then unloading cold bindings to a store and loading them back; a REPL corpus recorded from psychoscript 0.15.0 | 25.5 |
| S15 | Code Mode REPL host: warm sessions, idle eviction, execute plumbing, the empty notice, fork/revert/remove, persistence in SQLite, upstream's `repl.test` (after S12 and S14) | 6 |
| S16 | Resume after a restart, by replay: a journal of each host call's outcome, re-running a saved script (or REPL cell) to where it stopped, then going on; refusal where upstream refuses (a live fetch body) (after S12, S14 and S15) | 18 |

Last: S17, the release batch: version 2.4.6, the web UI and plugin helper rebuilt from v2.4.6, side-by-side checks,
docs. 2 days.

About 26 days on by default, 63 opt-in (31.5 of them for the REPL and 18 for resume), and 2 for the release: about
91 in all.

Order: S0; then S1, S2, S4, S5, S6, S7 and S8 side by side (S6 re-records the Code Mode corpus); S3 after S2; S9
after S0; S10 and S11 alongside; S12 before S13; S14 alongside from the start (it stays in the interpreter); S15
after S12 and S14; S16 last of the Code Mode work; then S17.

Left out:
- `rich_media` (inline images and video in the TUI, a media viewer, picture-in-picture): about 12 days for images
  only, about 21 with video decoding; decided 2026-12-10 not to port.
- Excluded: iroh relays (`machine_relays`, relay throttling and invite relay URLs), peer link hardening, the S3,
  Cloudflare and Vercel artifact publishers, OpenTunnel's public relay (tests stay on loopback), workspace provider
  alarms (only embedders register workspace providers).
- Resume replays a script rather than restoring an interpreter snapshot, so a suspended generator or a promise
  pending in ocd's own code doesn't survive; upstream's exact behaviour there would need a snapshotting bytecode VM
  (40–60 days).

## Checks

Filled in as batches land.

- **S0** (done): the flag registry follows 2.4.6 (`model_speeds` gone from the registry and the config, so service
  tiers are never listed as speeds; `codemode_repl` added with upstream's text and opt-in only like `todo`, so `all`
  and `all_flags` skip it; `rich_media` added, which nothing reads). The config accepts `experimental.machine_relays`
  (`false` or a list checked as `Machine.RelayUrl`, kept and ignored) and the policy action
  `experimental.server.pair` (accepted, not yet acted on). The 4 migrations apply in upstream's order (74): the KV
  `artifact:item:*` records move to the new `artifact` table and leave KV (only those keys: the key range, not
  `LIKE`), Console's get `private` and local ones `local` at `local`, and the Code Mode REPL's 3 tables come with
  their metadata change; `schema.sql` matches 2.4.6's, and the schema matches a database the 2.4.6 binary made, one
  it migrated from 2.1.4 and one it migrated from 2.4.5. The artifact store reads and writes the table (lookups by ID
  within the project, `locate` across projects, lists `time_updated DESC, id DESC`); otherwise artifacts behave as in
  2.4.5, apart from what the regenerated types require: `visibility` on an artifact that has one (a local create
  records `local` at `local`, a Console one `private`, as the migration would), `audiences`/`defaultAudience` on
  providers (a plugin provider that declares none is taken as public), and `omitted: {}` and `source` on a read. The
  OpenAPI document is 2.4.6's (207 operations, 598 schemas) and `generated.rs` is regenerated from it (`gen.py`
  learnt `Record<string, number>` for `Artifact.Content.omitted`); `experimental.session.contextUsage` and
  `contextRaw` answer as any operation not yet ported does (500), and the 403s of `server.pair`/`server.connect` are
  only in the schema. Upstream's migration test and the flag and config cases are ported, with the relay URL rule
  checked case by case against upstream's schema. Side by side with the 2.4.6 binary (38 comparisons): identical
  flag listings (default, `all`, `codemode_repl`, `all,-artifacts`, `model_speeds,rich_media`), config documents
  (the new keys, `model_speeds` dropped, valid and invalid relay lists), schemas (fresh, migrated from a 2.4.5
  database holding KV artifacts, migrated equal to fresh), and artifact list, get, view, update, delete and create
  over artifacts 2.4.5 had written and over fresh ones, with the table rows they leave. Expected differences: the
  served `/openapi.json` (2.4.6 serves the document with 16 duplicated schemas named `_1`/`_39`/`_49` where the
  protocol package's has 2 hashed names, as 2.4.5 did; ocd serves the package's) and the two context routes (500
  until S3). Left: S1 removes the speeds code (`oc-ai` catalog `speeds` switch, `ModelExperimental`/`ModelSpeed`,
  the per-speed catalog cache, the TUI's `/speed`, `/fast` and speed selector, `scripts/parity/optmcp245.py`'s speed
  scenarios); S3 the context routes; S4 the `experimental.server.pair` policy and the 403s; S9 artifacts as 2.4.6
  has them (destinations, receipts, manifests, snapshots, `omitted` sizes, plugin audiences); S17 the
  compatibility page.
- **S14** (done): the Code Mode REPL engine in `oc-codemode`, for S15 to host. `CodeMode::session` and
  `CodeMode::restore_session` start a session; `Session::eval` runs a cell (cells may overlap);
  `Session::bindings`, `Session::save` and `Session::unload` work on the session, and `SessionStore` is the
  store unload writes to. `session::build_id` names the snapshot format. Nothing changes unless a session is
  used. The REPL corpus (`tests/fixtures/repl-0.15.0.json`: 155 multi-cell scripts recorded from psychoscript
  0.15.0 through upstream's checkout with `tests/recorder/repl-cases.ts`) matches in full, with no skips.
  Snapshots are ocd's own JSON, so a few things don't survive a restore (`tests/repl_snapshot.rs`): a suspended
  generator or iterator helper stops working, a pending promise never settles, and a function the host made
  (a held fetch response's methods, for one) throws upstream's "was lost when the run was suspended" error when
  called.
