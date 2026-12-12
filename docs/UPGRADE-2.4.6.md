# Catching up with opencode 2.4.6

[← Compatibility](COMPATIBILITY.md)

Status: done (2026-12-12); ocd now reports 2.4.6, and its releases, web UI and plugin helper are built from the
`v2.4.6` tag (commit `9f37636`). Before, ocd tracked opencode 2.4.5 ([UPGRADE-2.4.5.md](UPGRADE-2.4.5.md)) and was
released as v0.5.5. Upstream released 2.4.6 (commit `9f37636`) on Dec 8, 186 commits after 2.4.5.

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
- **S1** (done): `model_speeds` is gone everywhere 2.4.5 put it (#68766). The catalog no longer lists service tiers
  as models (no tier ranking or tier request settings, and the `service_tier` capability isn't read, so a malformed
  one no longer drops its model), `Model.Info.experimental` and `Model.Speed` go, a "speed" is no longer disabled
  with its model, and the catalog and the bundled snapshot are cached once rather than per speeds view. The TUI loses
  `/speed` and `/fast`, the speed dialog, `speed.cycle`/`speed.list`, the footer speed and `model.json`'s `speed`
  (kept on write like any unknown key, as upstream does), and a switch between what were a model's speeds reads
  "Switched model to …" again; `optmcp245`'s two speed scenarios go. With the flag off nothing changes, as in 2.4.6.
  The models.dev cache moves to `models-dev:v5:catalog[:<hash>]` as upstream has it (#68631, #68761): the row is
  `{updatedAt, digest, version, base, dateCosts}`, `base` the base64 of the gzipped normalized snapshots, the check
  row gains `version`; a row or check row of another version, or a row that doesn't decode, gunzip or hold snapshots,
  is evicted or ignored, the `v4` rows are freed at startup, and a refresh normalizes once, caches that and hands it
  to the next read without reading the cache again (with the check state kept in memory when the cache rejects the
  row). ocd writes its version as `ocd-<version>` (`ocd-2.4.5` until S17 moves to 2.4.6): its rows hold ocd's own
  normalization, so ocd and opencode sharing a database treat each other's rows as another version's, each evicting
  the other's and refetching without an `ETag`, as two opencode versions do. The bundled catalog is the compiled
  snapshot the 2.4.6 release binary embeds (332 providers, 10,438 models, 5 dated prices; extracted as S17 of 2.4.5
  did: the object literal in the binary turned into JSON, a method that reproduces 2.4.5's file byte for byte), and
  `snapshot.txt` is 2.4.6's (#68583). Tests: upstream's models.dev cache tests of #68631 (v5 caching smaller than the
  raw body, version eviction with a refetch without `ETag`, misshapen rows, dated prices applied when read, the
  handoff without a cache read, the check state in memory when writes fail), the reworded mode pricing test, and the
  Bun cross-checks now on the 2.4.6 source (`decodeSnapshot`, `decodeSnapshotForCompile` with its `dateCosts`, and
  `decodeCompiledSnapshot` of the bundled catalog), and the background refresh test reads the v5 row; the speed
  tests are removed with the code. Side by side with the
  2.4.6 binary: `/api/model`, `/api/provider` and `/api/model/default` identical on the bundled catalog (with and
  without keys for five providers, 132 models with OpenAI's dated price) and on a mock models.dev (both fetch once
  without `ETag` and cache the same digest); one database used by each in turn (2.4.6, ocd, 2.4.6, ocd, ocd): each
  start after the other's evicts its row and refetches, the second ocd start uses its own row without a fetch, the
  lists are the same each time, and both free `v4` rows at startup. Left: the compatibility page (S17).
- **S6** (done): 2.4.6's Code Mode surface and language. `classify` (`opencode.tool.classify`, after
  `video-generate`) is a Code Mode tool, registered only while a decision model is available; its input and
  questions decode and fail as upstream's schema does (`crates/oc-tools/tests/fixtures/classify-2.4.6.json`: 57
  inputs and 19 answer lines recorded from upstream's checkout by `scripts/classify-cases.ts`), the model is the one
  named, else the session's provider's, else the first, with upstream's three errors, and answers come back keyed by
  name, one content line each, with model, cost and tokens as metadata. `opencode.models` takes `type: "decision"`.
  `opencode.session.interrupt` no longer needs `full_codemode` (an unknown session fails with the leaf, as 2.4.6
  shows it). The execute description has #68950's text. A catalog update also names existing tools whose listing
  becomes shown (the golden catalog cases regenerated from 2.4.6; 23 of 306 texts changed). Functions convert to
  their source text as psychoscript 0.15.0 does. The language corpora are re-recorded through 2.4.6
  (`language-2.4.6/`: 7 cases changed; `psychoscript-0.15.0*.json`: 4), with 38 new function-to-source programs and
  three of upstream's `parity.test.ts` entries skipped in the replay with the reason. Upstream's catalog,
  internal-flag interrupt, classify and models cases are ported. Side by side with the 2.4.6 binary (`codemode246`,
  docs/PARITY.md): classify, the decision models, the interrupt and function source identical; the catalog
  scenarios differ only in S4's system prompt line.
- **S8** (done): slash autocomplete lists each command once (#68880): the aliases match through their own key,
  a row shows the alias the search names (`/qu` lists `/quit`, `/resu` lists `/resume`), the pad width counts the
  aliases and an alias match counts double; a command with arguments still inserts its own name. `prompt.hints`
  (#68395) is in the TUI config schema (`prompt.hints`, the only key 2.4.6 adds there apart from `rich_media`'s, which
  isn't ported) and in Settings → Input as "Shortcut hints" after "Image previews"; `false` hides "tab agents" and
  "ctrl+p commands" under the prompt while the usage, goal and live items stay. `/usage` (#68413) lists the OpenCode
  Go allowance first ("5-hour", "Weekly", "Monthly" under "OpenCode Go", "resets …", "N% used", red when limited,
  selected first, enter opens nothing); with it, Console rows get the category "Console limits" and the header says
  "Console limits reset …". `provider.go-access` (#68522, matched by name, so it works once S4's core class lands)
  is handled like a Go limit: no notification or toast, the prompt comes back, no Go offer. Prompt history and stash
  (#63056, the part a release build has) are rewritten through a temporary file and a rename, with the writes to one
  path serialized; a server's file (`file:` without a path or an `@` mention) records `server`, the origin of the
  client URL, unless it was recalled with one, and an entry without it reads as `server: ""`; `server` never reaches
  the server, and a file under `<state>/prompt-media` goes without a `source`. The global `--server` (#68410) gives a
  bare host `https://` (`http://` for a loopback host) and refuses a non-http(s) URL at parse time with upstream's
  message; the CLI golden's six `--server u` cases now decode to `https://u`. Tests: upstream's autocomplete-mount,
  prompt-footer, usage-limits, notifications, the history and persistence cases without videos (a random sequence of
  rewrites and appends over blocked and free files, concurrent writers, saving and loading every kind of file for
  each server), and server-connection's inference and error cases. Side by side with the 2.4.6 binary under the
  guard: `--server` with `ftp://example.com` and `exa mple.com` (help and error identical, also on the root),
  `localhost:1`, `127.0.0.1:1`, `[::1]:1`, `http://127.0.0.1:1` and `nohost.invalid:1` (the same URL tried each
  time; the unreachable-host wording differs, as before); pty runs of `/qu`, `/resu` and `/` (the same rows; the
  order of the description matches under `/resu` differs, as ocd's fuzzy ranking did before), Settings searched for
  "hints" and toggled (same row, the same `cli.json`, hints gone from the footer), `/usage` against a mock Console with
  a Go allowance (identical dialog), and history and stash files seeded with legacy entries, recalled, re-saved and
  stashed by each binary (byte-identical files) and then read by the other (the same recalls and stash list). Left:
  `rich_media` (videos kept in `<state>/prompt-media`, their pruning and re-reading on send) is not ported, so ocd
  never writes there.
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
- **S2** (done): media as 2.4.6 has it. One shared sniffer (`oc_util::media_type`) knows AVI, AIFF/AIFC, Matroska
  (by its EBML DocType, else WebM), ID3 v2-4 only, ADTS and MPEG Layer II/III frames (not Layer I, which looks like a
  UTF-16LE byte order mark), Ogg Theora as `video/ogg`, and the `mkv`/`avi`/`aif`/`aiff` extensions; the read tool,
  attachments and stored media all use it, and an attachment whose bytes are binary takes its declared type, then
  its extension's (#68384). The read tool returns the 15 Gemini audio and video types as media ("Audio/Video read
  successfully"); requests refuse them unless the route's API is `generate-content` or `interactions`; audio and
  video attachments and the AI SDK route's tool files go out as media; the media bound gives audio and video their
  own budget (60 MiB or 4 items, down to 30 MiB or 2) with upstream's removal notice (#68388). Stored media is
  classified by its bare type and MCP files and resource blobs carry it (#68390, #68361); compaction estimates video
  and audio by size (#68645). Provider errors gain `media-limit` (400/413/422, never throttling), payload-too-large is
  checked before context overflow with the new patterns (`request_too_large` moves there; a bare 413 counts only
  after the overflow check); `oc_core::media_limit` learns per-route and per-session count and byte caps with 75%
  windows; before any output a step trims older media and retries (at most 4 times, upstream's log line), a
  payload-too-large error with no media to trim compacts like an overflow, neither is retried as is, a compaction
  rejected for its media is resent as text, and compaction clears the learned caps (#68824). PDFs needing a
  password (Standard security handler R2-R6 with RC4/AES and MD5/SHA-2, or any other filter; `/ID` must be an array)
  become upstream's notice (#68911, #69022). Inline images with empty or invalid base64, or bytes that are not an
  image, become notices, and a wrong declared image type is repaired, in tool outputs and outbound requests
  (#69008). @-mentioned inline media gets upstream's attachment labels (#68157). Upstream's tests are ported (error
  classification and executor, sniffer, read, image, MCP, media bound and hysteresis, unsupported media, PDF
  password fixtures, compaction estimates, attachment labels, and the runner's media-limit, payload-too-large and
  compaction cases against a scripted mock). Side by side with the 2.4.6 binary (`scripts/parity/media246.py`, 4
  scenarios): reads of MP3, WAV, MP4, WebM, Matroska, AVI, a mislabelled JPEG and a broken PNG on the
  OpenAI-compatible route, the same plus a password-protected, an owner-password and a plain PDF on generate-content,
  a media-count 400 then success (3 images, retry trimmed to 1 with the removal notice), and a 413 that compacts and
  continues. They are identical apart from the Code Mode instruction and system prompt texts (other batches) and the
  completion order of parallel tool results.
- **S4** (done): the remote access policy (#68919). While `experimental.server.pair` is denied for `*` in the
  server's base config, `server.pair` and `server.connect` answer `403 ForbiddenError` "Blocked by configuration
  policy: remote access is turned off", and a layer inside the gate refuses the same way requests from another
  machine (the server now tracks the peer address; loopback, mapped or not, and requests without a socket are local)
  and requests signed in with a paired session (token or cookie; the password wins over a cookie). The service logs
  `<message>; not starting the remote access tunnel` and starts no tunnel. `pair --remote` (before the consent and
  again once the service is up) and `service set remote true` first ask a running service for its global-config
  policies (`config.get` at the config directory; the last matching all-star statement over the documents in
  reverse) and refuse with "Blocked by configuration policy: remote access is turned off"; they never start a service
  to ask. The system prompts' parallel tool-call line (#68947) and the `opencode` skill's API link (#68488) follow
  2.4.6. A resume that arrives while an execution's drains settle waits for it and runs fresh (#68568). A window a
  compaction hook supplies is stamped with the session's model (#68836); the hook result is decoded as upstream's
  `{summary, native?, metadata?, tokens?}` (it was taken as a string), its tokens are billed, and hook messages and
  stored windows given under `native` read the same as `providerMetadata` (#68531; hooks still see
  `providerMetadata`). A 403 authentication error with an OpenCode Go refusal (reason and `org_`/`wrk_` workspace in
  `metadata`) becomes `provider.go-access` (#68522). A video check re-reads its job and does nothing unless it is still
  running, and a submission wakes the poller at once (#68762, #68428). ACP forwards a session's goal changes as
  `session_info_update` with `_meta["opencode/goal"]` (`null` once cleared, #68394). `OSC7577_TOKEN` is removed from
  the process environment at startup (#68676). On Windows the lock directory's mkdir waits out a directory still being
  deleted (EPERM, 8 tries over about 2.5 s) and a breaker that loses that race is not acquired (#68770). The edit
  tool's CRLF cases were checked against #68633's fast paths (same bytes; a test for the uniform cases added).
  OpenTunnel follows 0.6.2: `OPENTUNNEL_API` (when set and not empty) picks the service, replacing the test-only
  `OCD_TEST_OPENTUNNEL_API`, and the user agent is `opentunnel-sdk/0.6.2`; tests use only the loopback fake. The
  persistent-PTY handoff call on service replacement waits at least 3 s (client side of #68168). Tests ported or
  added: upstream's remote-access cases (deny, no policy, the engine reporting the denial) with injected peers, the
  CLI refusal leaving `service.json` unchanged, the peer and policy-lookup rules, the session coordinator's resume
  during settlement, a compaction hook window replaying on the session's model with no model call, the go-access
  cases, the `native` key, the video wake-up, ACP goal updates, the token kept from a shell tool child, the lock
  helpers and `OPENTUNNEL_API`. Side by side with the 2.4.6 binary (through the guard): `serve` with and without the
  deny policy, 13 identical answers (pair, connect as JSON and HTML, info with the password, with nothing and with a
  paired session); a service with a remote route under the deny policy, the same log line and no tunnel URL; `pair
  --remote --yes` and `service set remote true` against a running service, both refused with the same message and
  `service.json` unchanged (upstream also prints its stack trace); the parity scenarios `acp_246_goal_updates` (new,
  identical) and `loop_llm_request`, whose system prompt carries the new line in both (left: the Code Mode catalog
  lines, S6). A non-loopback peer was only checked with injected peer addresses, as upstream's own test does. Left:
  the plugin host's between-plugin `native` → `providerMetadata` conversion comes with S17's helper rebuild.
- **S5** (done): Responses replays end every `function_call` and `custom_tool_call` input item with
  `status: "completed"` (after `arguments`/`input`, #68992). The WebSocket continuation compares only whether
  `max_output_tokens` is present, so a step whose budget changed still continues from the previous response
  (#68610; upstream's two cases ported). The OpenAI decisions route sends `description: ""` for a choice without
  one, and System One criteria send `""` instead of `null` (#68743). Google reads its key from
  `GOOGLE_GENERATIVE_AI_API_KEY`, then `GEMINI_API_KEY`, then `GOOGLE_API_KEY` for language (both packages),
  image, video and decisions; an explicit `apiKey` still wins (#68544, `google_env_key.rs`). Websearch reads what
  it needs (#68638): Firecrawl without `success`, Parallel without `search_id`/`session_id`/`warnings`/`usage`,
  Exa whatever its `_meta`; 8 lenient bodies were run through upstream's own decoders under Bun 1.4.4 in the
  2.4.5 and 2.4.6 checkouts and `lenient_bodies_match_upstream_2_4_6` encodes 2.4.6's answers (2.4.5 rejected 4
  of them). Dropbox's MCP server is dialed without `?codemode` (#68582). OAuth loopbacks (#68640): GitLab and
  Poe already matched the shared `codeFlow` (404 with no body on other paths and methods, state checked before
  the error, 409 for a second callback, the held answer); ChatGPT and OpenAI's browser login keep their own
  handlers in 2.4.6 (`Not found`, error checked first, any method), so the only change is the shared PKCE (a
  base64url verifier of 32 random bytes); Google AI plan is local-only and not ported. Keyless (#68585) needed no
  change: the native packages get no key, the AI SDK packages keep their settings. Recordings: the 12 of the 15
  re-recorded for `status` that ocd copies are replaced (the two `responses/` GPT-5.5 ones were older copies), and
  `wire_2_4_6.rs` replays 11 of them request by request, byte for byte (MiniMax's by value: its first request was
  recorded with an older key order); the Cloudflare AI Gateway GPT-5 nano tool loop and the PDF OpenAI/xAI tool
  results are not in ocd. The Alibaba effort matrix recordings 2.4.6 dropped are deleted (#68553); #68554 only
  changes a comment (ocd never had the Seedance cassette). Side by side with the 2.4.6 binary (`providers246`):
  identical decisions (both bodies) and OAuth loopback answers (4 sign-ins, 6 probes each, the pages, 409 and the
  outcomes); the Responses round trip and the WebSocket budget chain match in every S5 field (4 replayed calls
  with `status`, 6 continuation frames over budgets 32000/16000/28992/32000) and differ only in the 2.4.6 system
  prompt and Code Mode text (other batches). The comparison found that ocd's callback page had a
  `prefers-reduced-motion` rule no upstream page has; both copies (provider and MCP sign-ins) dropped it.
  Re-run against 2.4.6: `image_http_decisions` and the `mcp227` OAuth scenarios identical, `websocket`,
  `freeform230` and `providers245` differing only in the prompt, Code Mode text and the new `classify` and
  `opencode_session_interrupt` tools; `mcp227_slow_server_misses_the_first_step` also shows the slow server
  `connected` where 2.4.6 still has it `pending`. Fenced suite (on a machine shared with three other
  batches' builds): 4,273 passed, 13 ignored, 6 failed in 5 timing-bound targets that pass when run alone
  (`oc-backend` `local_providers`, `oc-codemode` `psychoscript_0_11_0` and `upstream_replay`, the TUI's frame-cost
  test, `ocd` `acp`).
- **S7** (done): automations. A subagent target may name the child's `model` (#68503): `"providerID/modelID"` or
  `"providerID/modelID#variant"`, checked against upstream's pattern by the HTTP schema and the regenerated
  automation tool schemas (`assets/automation/tools.json`, which also carry the new `CodeActionInput` text), never on
  a `session` target, and in a code result's `send.to.model` (a malformed one fails to decode, a failed run, with
  Effect's wording). It is resolved as `Model.resolveRef` does, in the agent's location, when the automation is
  created and on every run (an `InvalidError` with the resolver's reason; a run whose model went away pauses without
  starting a child). The child starts on the target's model, else the agent's, else the creating session's; an
  adopted run child on another model is refused ("…has a different parent, agent, model or project", an absent
  variant read as `default`). The tool text reads `prompt subagent X on p/m: …`. The resolver's messages moved into
  shared helpers the subagent tool uses too, which now also names a video model as upstream's always did.
  `Automation.Info.running: true` while a shell command (from launch until its result is recorded) or a code run of
  that automation is in flight in this process, counted per automation; prompt runs never set it (#68521). A code
  result Code Mode replaced with its output-limit notice fails with "The automation's return value exceeded the
  32768-byte output limit; return a smaller value", keeping the logs (#68973). The served schemas
  (`Automation.Info.running`, `Automation.Target.model`) were already S0's and serialise as upstream's; ocd ships no
  `api/*.md` skill files (they come with the local-only `opencode_api`), so the skill line changes have nowhere to
  go. Tests: upstream's automation.test additions (target model wins over agent and session, a model gone before
  the next run, a code handoff's model, inheriting the session's model, an unavailable model at creation with the
  resolver's other reasons, adopting a child on the same model, refusing one on another, the malformed and missing
  send models, the oversized return), tool-automation's summary, the schema pattern cases, automation-shell's
  `running`, a code run's `running`, and the decode cases captured from 2.4.6's `decodeCodeResult`. Side by side
  with the 2.4.6 binary, the new `automation246` group is 3 of 3 identical (create/list/get with a target model:
  valid, three bad patterns, a number, a session target with a model, missing, an unknown variant, an image model,
  a code action; Run now starting the child on its model; `running` in run, get and list during a slow shell
  command and gone after; an oversized code return and one under the limit). As regressions, the `automation` group's
  `automation_api`, `_api_unattended`, `_config_off`, `_folder_gone` and `_shell` are identical; the other six differ
  only by the Code Mode prompt, catalog and new tools of S6 (`automation_command` differs the same way with a
  binary without S7). Full fenced suite: 4272 passed, 1 failed, 14 ignored; the failure,
  `oc-tui` `perf_frame_cost_independent_of_transcript_length`, is a timing test under load and passes alone.
- **S10** (done): `home_memory` and `sqlite_fts` as 2.4.6 has them. Home memory (#67230): a location's setup only
  prepares the folders and never takes the maintenance lock (ocd's never did; the lock's comment now says why);
  each run gets a fresh "Memory maintenance" session, archived in the home directory and created with
  `metadata.homeMemoryMaintenance: true`, and a session so tagged is never read into a later run's transcripts
  (sessions are otherwise listed as before: archived, so only `archived=true` lists it); the state gains `pending`,
  written before the prompt so a prompt that fails is retried with the same session, and the watermark moves (and
  `pending` clears) only once the prompt is accepted; a day with nothing new keeps `pending`; a message over 4,000
  characters keeps its first 1,500 and last 2,500 around `\n[cut]\n` (UTF-16 units, as upstream slices). Session
  search (#68632): snippet terms are parsed once per search, and the snippet offsets take an ASCII fast path (only
  `^` and `` ` `` drop out), with the same snippets and ranking as before; batch row decoding with a per-row fallback
  was already how ocd decodes. Tests: upstream's cut, tag, retry-with-`pending` (a prompt made to fail with a SQLite
  trigger) and cold-home activation cases, the existing daily run updated for a fresh session per run, and the two
  new search cases (snippet offsets across backticks, carets, ligatures and emoji with a title-only hit; a corrupt
  row skipped in a read window) plus the terms parsing. Side by side with the 2.4.6 binary (`opt246`,
  docs/PARITY.md): 2 of 2 identical, two maintenance runs (state, session metadata and archiving, the cut prompt,
  answers, session lists, the first run's session left out of the second by its tag alone) and 13 queries' search
  snippets. Fenced suite: 4,346 passed, 14 ignored, none failed.
- **S11** (done): `machines`, the HTTP/WebSocket parts (still off unless the flag is on). A served link carries the
  worker key its handshake proved, and `Machines::connect` refuses it (`UnknownKey`) once the machine wears another
  key, even one that got past the handshake first (#68363); the backend closes it quietly, as upstream's handler does.
  Pairing a machine again with a new key disconnects the old worker (its processes fail as `Machine.Unknown`); the
  same key re-pairing is left alone. `disconnect` is split from `close`, which also serves nothing after it. A
  unique-index clash on join was already an `InvalidJoin`; now tested. File replies are checked against the call
  (stat/list/read results, `null` for the rest): another call's result fails that call only, with "Worker answered
  <call> with an unexpected result", and only the refusals a call allows map to `NotFound` (stat, move, list, read)
  or `WrongKind` (list, read); the rest are `Failed` with the worker's message. The outbox has two lanes (#68625):
  control and small messages go ahead of `fs` writes and appends over 16 KiB, each lane FIFO, pieces never
  interleaved, both lanes dropped when the link ends. A reconnect from the same worker instance drains the old link
  for up to 5 s (`DRAIN_GRACE`): replies land on the link they come on, and a reply on the current link also
  settles a call owed on a draining one; the old link ends once nothing is owed, a call given up on is forgotten,
  `busy` counts draining links, a kill is sent again on the new link at once (it waits on `detached`), and a stdin
  write owed on a draining link blocks a new one. A restarted instance fails the old link at once. A stdin producer
  (`Process::pipe_stdin`, upstream's `spawn` `stdin` stream; ocd has no caller yet) that fails before its end still
  closes remote stdin unless `end_on_done` is false (#68812). A frame read failure other than a closed carrier and a
  message that does not decode are logged as warnings, as text (#68810). Tests: the non-peer parts of 2.4.6's
  `machine.test` (served nothing after close, unexpected results, refusal mapping, stdin EOF on producer failure,
  the same-instance drain: new calls on the new link, replies from either link, the 5 s timeout, restarted
  instance, a process missing while draining, the kill resent, a pending stdin write), `machines.test` (key
  replaced: old worker disconnected, process failed, the new key served; unique-index clash) and `machine-frames`
  (stale key refused at connect, lane order and FIFO, lanes dropped at the end, the served link's priority by
  message, the warning logs), on the scripted worker and the stand-in worker's in-memory carrier; a mutation run
  confirmed the drain, reply-check, key and priority tests fail without the change. Not ported: `machine-link`'s new
  test (workerd's resumable link state, which ocd does not have), the peer-link parts (#68363's `endedLinks`,
  `closeLinks`, grant revocation; `peer-accept` on a draining link), relay throttling and `machine_relays`. No side by
  side: 2.4.6 can only be run with `machines` on outside tests, which the machines rule forbids, so the ported tests
  stand in for it. Left: video-generate's chunked machine input read (#68810) stays with the existing "Left" item,
  since ocd's video-generate reads local files only. Fenced suite (on a machine shared with other batches' builds):
  4,357 passed, 14 ignored, 2 failed in timing-bound targets that pass when run alone (the TUI's frame-cost test,
  `ocd` `e2e` `run_stopped_by_a_signal_cancels_and_exits_at_once`).
- **S9** (done): artifacts as 2.4.6 has them (#66227, all behind `artifacts`). Providers declare `audiences` and a
  `defaultAudience` (`local`/`private`/`public`; a plugin provider that declares none is public), an artifact
  records its `visibility`, and a provider names its `destination(target)`, pinned at create: one with `*` or `?`
  is refused, an update or delete refuses while the provider publishes elsewhere, and an artifact published before
  pinning takes the destination only once the provider reads it there (a write-only provider never confirms).
  What a provider returns as a receipt is stored and passed back to `update`, `read` and `delete`. Reads are live
  where the provider reads (the saved copy follows them; with an `artifact.json` only the assets are replaced),
  otherwise from the saved copy, with text past 64 KiB a file or 256 KiB in all and binary files listed in
  `omitted` by size, entry first; an update keeps the omitted files of the same layout. `artifact.json` bundles:
  an assets folder (the only public files), `spa`, a server bundle, `sqlite`/`kv`/`blob` bindings with migration
  folders, crons; its errors are upstream's Effect Schema texts (probed through the 2.4.6 checkout) and its path,
  overlap, missing-folder and capability checks upstream's, and a provider gets the assets with their content types,
  the server files and the manifest. The artifact tools take `visibility`, and `files` or a `directory` read
  through file access (every file's own read rule asked once with the folder saved, a folder whose real path is
  elsewhere approved there, symlinks and special files refused, dotfiles and `node_modules` skipped, 25 MiB a file
  and 100 MiB in all, only what an `artifact.json` declares; a machine's folder through its driver); a directory is
  the whole artifact. Publishing past this server asks the new `artifact_publish` permission on
  `<destination>:<visibility>`, which a blanket allow doesn't grant (`policy::EXPLICIT_ACTIONS`, in `matchLast`,
  the reachable effects and the scoped rules); the HTTP routes never ask. The read tool's text names the omitted
  files, and the read and update descriptions are 2.4.6's; `assets/artifact/tools.json` is regenerated from 2.4.6.
  Console: `audiences: ["private"]`, only `index.html`/`index.md` entries, destination `console:<orgID>`, else
  `console:key-<sha256[0..12]>`, else `console:account-<id>`, with the host first for another Console server.
  get/update/delete of an artifact whose provider is gone answer `ProviderNotFoundError` (a get still reads the
  saved copy). Storage writes visibility, destination, manifest and receipt on update. The plugin helper's artifact
  domain speaks the new definition (`destination`, an optional `read(id, receipt)`, `delete(id, receipt)`,
  `ArtifactPublishInput` with base64 asset and server bytes; a plugin's `local` is ignored), and `host.js` is
  rebuilt from it at the pinned 2.4.5 commit, whose Promise adapter still drops a definition's destination: Effect
  plugins work now, Promise plugins once S17 rebuilds the helper at 2.4.6 (their test skips until the bundle
  carries that adapter). Tests: upstream's artifact.test.ts additions (`oc-core/tests/artifacts.rs`, with native
  providers registered by `artifact::transform`), the conformance suite as `tests/common/artifact_conformance.rs`
  run over the local and Console providers with their pinned matrices, provider-opencode-artifacts' new cases, the
  server's `ProviderNotFoundError`, the explicit-action permission cases, and the Effect and Promise plugin
  fixtures through the routes. Side by side with the 2.4.6 binary (`artifact246`, 5 scenarios, a local mock
  Console, the Effect and Promise fixtures with a scratch helper built at 2.4.6): all identical (bundles and every
  manifest error, audiences, wildcard and moved destinations, receipts, live and saved reads, folders with their
  edge cases and read prompts, `artifact_publish` asked, saved, allowed and denied, Console's destinations and
  live reads). The comparison found that the tool's own refusals must reach the session as the cause of the
  failure that wraps them (`tool.execution`, no repair note), as upstream's `mapError(failure)` has it. `artifact`
  and `console231` against 2.4.6: identical apart from S7's automation `model` field in the tool schemas.
  Not ported (excluded): the S3, Cloudflare and Vercel publishers. Fenced suite: 4,363 passed, 14 ignored, none
  failed. Left for S17: rebuild the helper at 2.4.6 (2.4.6's Promise adapter: `...definition` spread with
  `destination(target)`, an optional `read(id, receipt)`, `delete(id, receipt)`), after which the Promise test runs.
- **S3** (done): `GET /api/experimental/session/{id}/context/usage` and `.../context/raw` (#68429), in
  `oc_core::context_usage`. They read the active epoch (after the last completed compaction that can be replayed,
  its kept tail rebuilt as the checkpoint text), project it the way requests are built (instruction updates routed by
  source, skills, synthetic `<system-update>` blocks split by `Instructions from:` into global and local AGENTS.md,
  user files and tool results kept as blob refs and sized from the `blob` rows, never loaded) and attribute each
  step's provider delta to what was added since the step before: estimates at upstream's chars per token (4 for
  prose, 3.5 for tool calls, tool definitions and the Code Mode catalog, 3.1 for a checkpoint's recent context),
  calibrated to the delta between 0.3 and 3 times, the remainder on the last item, a negative delta rescaling
  reasoning, encrypted reasoning seeded from its step's reasoning tokens, Code Mode calls classified by the tools
  they ran (files, shell, codemode with in and out tokens), steps with no usage ignored, deduplicated media keeping
  its file index; buckets and items in upstream's order, `topItems` (1-50, default 12) and `includeText`. While the
  session's location is live the prompt is the session's own (`source: "live"`: the agent prompt or the model's
  prompt re-derived as `OptimizePlugin.apply` does, instructions from the live sources, the tool definitions it
  would send, the model's window and compaction trigger); otherwise it is rebuilt from the stored instruction values
  (`source: "estimated"`, window limit 0, the tools only `execute` when a Code Mode catalog is stored). `raw` lists
  the parts in wire order with offsets, and the system prompt and tools as sent with `includePrompt`. Numbers follow
  JavaScript: UTF-16 lengths, `Math.round`, `JSON.stringify` key order. Upstream's 5 tests are ported
  (`context_usage.rs`); each also compares the whole output of both routes with what upstream's code returned for
  the same rows (recorded by running a copy of upstream's test in the 2.4.6 checkout). Side by side with the 2.4.6
  binary (`context246`, 7 scenarios, 5 shapes of the two routes each, live and after a restart): identical for
  plain text turns with cached tokens (and the 404, 400 and query checks), shell with a text read and an image read
  after a prompt image, the same with `media_blob`, a direct MCP tool, a loaded skill and a manual compaction
  (before, right after and a turn later); the Code Mode scenario (programs that read, run the shell, and call an MCP
  tool) matches in every bucket, item, label and step and differs only by `execute`'s 2.4.6 description (69
  characters, S6), which moves the tool definitions' size and the offsets after it. The scenarios deny the tools
  other batches change (`classify`, `opencode_session_interrupt`, `opencode_models`, `automation_create`) and set a
  title, which otherwise races the first step for the session's seqs. In a debug build a live answer takes about 1 s
  (selecting the session's tools and instructions as a step does); an estimated one a few milliseconds.
  `subagent_report` hung a suite run: under load the nested case's grandchild reported while the child was still
  answering its launch, so the root got one report instead of two, and the failure then hung for good (dropping the
  runtime waits for the blocking reader of the background command still waiting for its release file). The
  grandchild now starts its work after the child's first busy period, and the release files are written when the
  test unwinds (a forced failure now ends in 44 s instead of hanging; the fixed test passed 4 runs under load). Fenced suite: 4,342
  passed, 14 ignored, none failed.
- **S12** (done): `full_codemode` handoff and restart as 2.4.6 has them, without interpreter snapshots (every
  suspend was refused, as upstream refuses one for a run holding a live fetch body; since S16 a handoff saves what it
  can for resume by replay). While a handoff is in flight no
  full script starts: `execute` (foreground or `background: true`) and a Code Mode tool the model called at the top
  level fail on the call, before any job, with "The server is restarting, so this Code Mode script was not started.
  Run it again after the restart.", and the execute tool's own start refuses too (#68168, #68400). The handoff route
  runs Code Mode's prepare hook (`suspendAll`: whether there are live full runs) before the daemon's ticket and caps
  the daemon at 1 s only when it reports some; a failure or the client's fallback (`shutdown`) clears the signal
  first and then discards the saved runs (none yet). During a handoff a call that only ended interrupted no longer
  stops its siblings (the step's handoff test stays the Code Mode signal with the flag on). Outside one, a call that
  ended interrupted on its own (a cancelled job's call, a sibling the failure watch stopped) fails the step with
  "Step interrupted" as upstream's does, so the execution fails and releases its claim; only the step's own
  interruption (a stop or a shutdown while it waited) leaves the turn for the next server. At the next boot a script
  job that was still running (or a running execute call with a saved run) in a non-worker session is reported with a
  notice that wakes the idle owner (#68382, #68377, #68375); a worker keeps its notice admit-only, as does every
  session with the flag off. The boot sweep's Code Mode notices, failed calls and "Continuing after restart" notice
  are published outside any location, and the restart notice goes straight to the session rather than through its
  inbox (where a Code Mode notice admitted first held it back). A blocked call whose job was cancelled ends
  interrupted, a caller's cancel of a script job is reported (`state="cancelled"`, which wakes the session and
  completes the outbox row) while a teardown cancel stays quiet (#68387, #68401, #68400), and a worker's script
  notice no longer wakes the worker. Only `execute` saves durable data (#68371): the shell tool no longer emits
  `session.tool.durable`. The seam for S16 is `oc_core::codemode_runs`: `suspend_all` (save the live runs and report
  whether there were any), `saved_run`/`park_saved` (a saved job's call doesn't cancel it, and its interrupted run
  waits for a failed handoff's release before settling) and `discard_saved` (the failed handoff's cancel), wired
  into `oc_backend::pty_handoff::Hooks::default()`, `codemode_job::run` (`CancelOnDrop` and the interrupted run) and
  the restart sweep. Tests: the persistent-pty-handoff cases in `pty_handoff.rs`, the session-step sibling cases in
  `cooperative_stop.rs`, and the snapshot-free codemode-execute-options, execute-durable and durable-tool-restart
  cases in `full_codemode.rs` (refusal during a handoff, caller and teardown cancels, a cancelled foreground job, the
  restart wake rules). Side by side with the 2.4.6 binary (`fcm246`, 6 scenarios): 3 identical (a background script
  interrupted by a service replacement, a caller's cancel of a background script, a direct shell call); the handoff
  refusal and the foreground cancel differ only in where a foreground script's `experimental.job.updated` lands (as
  under 2.4.5), and the foreground restart only in `seq` numbers one lower (2.4.6 writes one more durable event while
  the old service shuts down). Fenced suite: 4,347 passed, 14 ignored, none failed.
- **S13** (done): `codemode_agents` as 2.4.6 has it, still off unless its flag is on. When the guide drops from the full
  text to the `llm()`-only one (the agent now denies `subagent`), the update starts "agent() and agent.start() are no
  longer available in Code Mode scripts; llm() still is." (#68998); coming back from no guide at all, or to the full
  guide, renders the guide alone, and the update no longer returns nothing for an unchanged value, as upstream's.
  With `full_codemode` on too, an `agent()` attempt waits for its child's own background scripts before reading the
  reply (`awaitScripts`, #68385, #68401), in upstream's order: wait for every notice the child's settled scripts are
  delivering (`CodeModeJob.waitBackground`: a per-session set of deliveries registered before the delivery task starts
  and cleared when it ends), else wait out a turn the child is already running, else resume the child once for a
  Code Mode notice left in its inbox (at most 100 such resumes), else stop; a failed resume fails the attempt after an
  assistant error and the resume's own failure are checked. The flag is the location's, as upstream reads it at
  plugin activation. The rest of #68401 that ocd can show: a dead Code Mode worker (closed, or orphaned with no script
  left) is never told its script was interrupted, since the notice would wake it for a turn nobody waits on; its saved
  run is discarded and its running execute call failed (`cleanupDeadWorker`), whether the script had a job row or ran
  in the foreground, and whatever `full_codemode` says. Tests: instructions.test's "says agent() is gone when the
  guide drops to llm() only" (plus the way back to the full guide), durable-tool-restart's "waits for a resumed
  agent() child's own background job before reading its reply" without the restart (ocd resumes no scripts, and the
  child's turn ends while its script still runs all the same; `tests/codemode_agents_scripts.rs`), and
  session-execution's "does not wake a dead worker for its interrupted Code Mode call" with a job row and with a
  foreground call (`tests/codemode_restart.rs`); the last two fail without the change. Side by side with the 2.4.6
  binary (`cma246`, 3 scenarios): all identical (the child's background script outliving its turn, a child without
  `full_codemode`, and the guide's drop, return and removal); 2.4.5 against 2.4.6 on the same group returns the
  interim text and shows no notice. `cma245` is unchanged (5 of 6, `cma245_script_end` as before). Closing a
  child also forgets its REPL in 2.4.6 (`repl.forget`); that came with the REPL host (S15 calls
  `codemode_repl::global().forget(child_id)` in `close_agent`). Fenced suite: 4,433 passed, 14 ignored, 1 failed under load (`oc-git`
  `captures_concurrently_from_independent_services`, which this batch does not touch; it passed when rerun alone).
- **S15** (done): the Code Mode REPL host (`oc_core::codemode_repl`), on only when both `codemode_repl` and
  `full_codemode` apply (`Snapshot::repl`; `subagent` marks a child session). Each session keeps one warm S14
  interpreter (at most 64 and 256 MiB in all, idle for 30 minutes, 5 for a subagent; a sweeper evicts them, and a
  location's close drops its idle ones), so top-level bindings persist across `execute` calls and can be redeclared,
  and cells may overlap on it: a cell's tool calls and extension globals reach its own call through a router keyed by
  its run ID (`Host::call_keyed`, `session::current_run_id`). After a cell, once no other runs, the root snapshot is
  saved in `codemode_repl_session` (mode and S14's `build_id` in its metadata, `visible_seq` from the cell's message)
  with cold bindings (untouched for 5 cells, or 512 KiB and up at once) unloaded to `codemode_repl_blob` (sha256 keys,
  zstd, refs in `codemode_repl_blob_ref`, orphans pruned) and loaded back lazily. A first cell that declares nothing
  saves nothing. A cold session restores from its row; a row from another build or mode reads as empty and is
  replaced, a missing blob resets the REPL ("Missing REPL blob X."), and a new tool inventory moves the state onto a
  new interpreter. `execute` parses input blocks and runs as a cell (parse errors explained by `InputBlocks.explain`),
  and its description says the REPL persists. The step's context load adds the "Code Mode REPL reset" notice
  (`metadata.notice: "repl-reset"`) once the REPL is empty after a completed `execute` call or a compaction, except on
  a retry. The projector forks the row (if the cell is within the fork), deletes it on a committed revert at or before
  its cell and on removal; a staged revert cancels the session's background REPL scripts (`markBackground`) and drops
  the interpreter, and closing a subagent child forgets its REPL (#68385, #68401; the TODO S13 left in `close_agent`).
  Tests: `tests/codemode_repl.rs` (upstream's `repl.test.ts` without its suspend and resume cases, plus another
  build's row, a missing blob and overlapping cells) and `tests/codemode_repl_session.rs` (flags, description, fork,
  revert, notice, a closed child's REPL forgotten, removal). Side by side with the 2.4.6 binary (`repl246`, 3
  scenarios): 3 identical; `fcm231`, `fcm245` and `fcm246` unchanged. For S16 (resume by replay): a cell's run ID is
  the durable run's, `Repl::active_runs` lists a session's live runs, and the saved row is the state at the last
  finished cell; S16 saves a cell running alone and re-runs it on that row (in place of upstream's
  `suspendEntryOnce`, `resume` and `dropResumed`). Fenced suite (on main with S13): 4,448 passed,
  14 ignored, none failed.
- **S16** (done): resume after a restart, by replay rather than interpreter snapshots, behind `full_codemode` (and
  `codemode_repl` for a REPL cell). The interpreter records a run's draws (`Date.now`, `Math.random`,
  `crypto.getRandomValues`/`randomUUID` and the like) and the order its host work settles in
  (`oc_codemode::replay::Recorder`); a re-run takes both from the recording and goes on live where it ends, and a
  re-run stuck on settlements its recording promised goes "another way". `oc_core::codemode_journal` keeps each host
  call's outcome under its identity (kind, name and a digest of its input, then a count), so concurrent calls that
  start in another order find their own: tool results (with the input the before hook produced; diffs and output files
  are recomputed), extension calls, `fetch` exchanges at the HTTP level with their body chunks, and the permission
  checks behind them. A planned handoff (`codemode_runs::suspend_all`) saves each live full run into the snapshot
  store as the execute input, the journal and the recording, under a fingerprint of its own and with no program
  bytes, and stops it there; its job is parked for the next server or a failed handoff (`discard_saved` cancels it).
  The save is refused where 2.4.6 refuses one: a call in flight that isn't safe to repeat (a tool not marked
  idempotent, `agent()`, a fetch other than GET or HEAD), a response whose body can still deliver data (#68386,
  #68959), and a value the journal can't keep (a Bun file or glob, an `agent.start()` worker); an idempotent call in
  flight is left out and runs again with its before hook's outcome kept. A refused run keeps going until it ends here,
  and the next boot reports it "Interrupted by server restart." as before. At the next boot a running script job
  (`recoverCodeModeJobs`) or a running execute call with a saved run and no job row (`recoverCodeModeCalls`) re-runs as
  a background job under the run's ID, after the shell sweeps: its call settles as "Script X is still running; its
  result will arrive in this session." with `{jobID}`, the result arrives as a notice admitted outside any location,
  and the outer execute's after hook runs once when it settles. A REPL cell running alone on the saved state it
  started from is saved too, and re-runs on that state (checked by a digest of the saved row, `Repl::base`). A re-run
  that goes another way (stuck, another draw, or journaled calls it never makes again) or whose REPL state changed
  ends as 2.4.6's failed resume: "Script X was lost: its saved state is gone or from another OpenCode build."
  Differences from 2.4.6, all from replay: a durable shell or `agent()` call in flight refuses the save (2.4.6
  reattaches to it); any Bun call makes the run unsaveable (2.4.6 refuses only while a Bun file is reachable);
  overlapping REPL cells refuse the save (2.4.6 saves the whole group); the agents' limit counters are not replayed; a
  diverged re-run is reported as lost; refusal reasons are logged rather than shown. Tests: `oc-codemode`
  `tests/replay_resume.rs` (settlement order, going on live, divergence, a session cell); `oc-core`
  `codemode_journal` and `codemode_runs` unit tests; `tests/codemode_journal.rs` (execute-durable's GET and HEAD in
  flight sent again, a POST in flight refusing, an unconsumed response and a held reader refusing, a body read to the
  end, by a reader or by invalid JSON, not refusing; the same draws on a re-run; another script diverging);
  `tests/codemode_resume.rs` (a run saved during a slow idempotent call resumes with the same result, its side effect
  once and its before hook's outcome kept; a run with a non-idempotent call in flight refused and reported
  interrupted; a REPL cell resumed with its binding and a `globalThis` closure). Not ported, as replay can't match
  them: execute-durable's reconnect to a durable call's work, its output-file and change-record ordering across a
  suspend, its wait/cancel races during a slow save (ocd has no wait on a saved run; only the boot resumes one), and
  the JSON checks on before-hook outcomes; durable-tool-restart's shell reattach and its two-scripts-in-one-step case;
  repl.test's staged blobs and multi-cell siblings on resume. Side by side with the 2.4.6 binary (`resume246`, 4
  scenarios): 1 identical (a background script) and 3 differing only in `seq` numbers one lower (a foreground script,
  a REPL cell, a live fetch body refused), as in `fcm246_restart_foreground_script`; the run found the notice's
  location (fixed). `fcm246`, `repl246` and `daemon231` unchanged or better; `fcm231` and `fcm245` as before.
  Fenced suite: 4,462 passed, 14 ignored, none failed.
- **S17** (done): ocd reports 2.4.6 (`--version`, the service registration, the User-Agent, and `ocd-2.4.6` as the
  models.dev cache's version, so its `v5` rows are fenced from 2.4.5's); the release workflows, the web UI build and
  `host.js` use the `v2.4.6` tag (2.4.6 still pins bun 1.4.4, in `packageManager` and its release workflow). The
  plugin helper bundles 2.4.6's plugin package: a Promise plugin's artifact provider reaches the host whole
  (`...definition`: audiences, `defaultAudience`, `destination(target)`, an optional `read(id, receipt)`,
  `delete(id, receipt)`), so S9's Promise test now always runs, and a Promise sign-in's `authorize` or `refresh` that
  rejects is a failure rather than a defect. The hook chain follows core's `PluginHooks.trigger` (S4's carry-over,
  #68531): after each plugin's `session.context`, `.compaction`, `.generate` or `.title` hook, a `native` it set on a
  message or part is shown to the next plugin as `providerMetadata`. `host.js` is 2.6 MiB (2,759,086 bytes, sha256
  `f5cc1306…d868e`) and the same on three rebuilds. The bundled catalog was already 2.4.6's (S1). The web UI is built
  from v2.4.6 with the release's version, and ocd serves the same pages as the 2.4.6 binary (`errors_not_found`).
  Fixed after the side-by-side run: with `home_memory` on, a booting location announces `reference.updated` right
  after `agent.updated`, where `opencode.home-memory` adds the `files` reference (`fcm231_all_flags`). Tests: two
  plugins in a row through the real helper (one rebuilding messages with `native`, one reporting what it sees), the
  Promise artifact provider, and the boot order with `home_memory`. Side by side with the 2.4.6 binary, a release build
  of ocd, every group (426 scenarios; `fcm231_all_flags` runs again now that the harness forces `machines: false`), two
  shards and then every difference rerun alone: **402 of 426 identical**. Left, 24, recorded in
  [PARITY.md](PARITY.md): the order of a foreground job's `experimental.job.updated` against the step's usage update
  (13: `loop_shell_tool`, `tools227_shell`, `tools22_repair_builtin`, `session225_tool_misses`,
  `session241_tool_repair`, `stop_long_run_compaction`, `fcm231_tools`, `fcm231_env_flag`, `fcm231_all_flags`,
  `fcm245_bun`, `session241_structured_order`, `fcm246_handoff_refuses_scripts`, `fcm246_cancel_foreground_script`);
  `seq` numbers one lower after a planned restart (`fcm246_restart_foreground_script` and three `resume246`
  scenarios); the completion order of parallel tool results (two `media246` scenarios); the unawaited `llm()` of
  `cma245_script_end`; timing (`stop_retry_exhausted`); tied fuzzy matches (`readonly_fs`); the renames (`cli_help`);
  and the random push key (`push243_devices`). Fenced suite (next to the side-by-side shards, before the boot-order
  fix and its test): 4,463 passed, 14 ignored, none failed.

## Left after the catch-up

- **Not ported (decided):** `rich_media` (inline images and video in the TUI, the media viewer, picture-in-picture,
  and the prompt videos kept in `<state>/prompt-media`); Google AI plan (local-only upstream).
- **Opt-in, ported differently:** Code Mode resume replays a script from its journal instead of restoring an
  interpreter snapshot (S16), so a durable shell or `agent()` call in flight, any Bun call and overlapping REPL cells
  refuse the save, the agents' limit counters are not replayed, a re-run that goes another way is reported lost, and
  refusal reasons are logged rather than shown; a restored REPL session loses suspended generators, pending promises
  and host-made functions (S14). Not ported from upstream's tests for the same reason: execute-durable's reconnect to
  a durable call's work, its ordering across a suspend and its wait/cancel races during a slow save,
  durable-tool-restart's shell reattach and two scripts in one step, and repl.test's staged blobs and multi-cell
  siblings on resume.
- **Opt-in in a release build, left from 2.4.5:** Code Mode's `Bun` file and glob API and image or video references on a machine path,
  video-generate's chunked machine input (#68810), the shell's `retain`/`release` around a durable call, and the
  compaction collect step for `agent()` marker children. `opencode_api` and `google_ai_plan` are never on in a
  release build.
- **Excluded:** iroh relays (`machine_relays`, relay throttling, invite relay URLs) and peer links between machines
  (with #68363's grant revocation and `peer-accept` on a draining link), workerd's resumable link state, worker pull
  mode and self-update, the S3, Cloudflare and Vercel artifact publishers, OpenTunnel's public relay, real push relays,
  and workspace provider alarms.
- **Not compared side by side:** machines (2.4.6 runs them only with `machines` on, which the machines rule forbids
  outside tests; the ported tests stand in), a non-loopback peer under the remote access policy (checked with
  injected peer addresses, as upstream's test does), sending push notifications (a local mock relay stands in), and
  the TUI changes (compared in a pty instead).
- **Small known differences:** the Code Mode number formats of `es-AR`, `es-419`, `ar-EG`, `hi-IN` and `tr-TR`,
  upstream's lazy read of an iterator's `next`, three of upstream's `parity.test.ts` entries skipped in the replay, an
  `llm()` call a script returns before awaiting is never sent, the order of description matches in slash autocomplete, the
  unreachable-host wording of `--server`, and the event-order and timing differences above.
