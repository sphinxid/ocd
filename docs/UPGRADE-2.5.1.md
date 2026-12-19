# Catching up with opencode 2.5.1

[← Compatibility](COMPATIBILITY.md)

Status: done (2026-12-19); ocd now reports 2.5.1, and its releases, web UI and plugin helper are built from the
`v2.5.1` tag (commit `d98c6c1`). Before, ocd tracked opencode 2.4.6 ([UPGRADE-2.4.6.md](UPGRADE-2.4.6.md)) and was
released as v0.5.6. Upstream released 2.5.0 (commit `e6b216f`) and 2.5.1 (commit `d98c6c1`) on Dec 9, 204 commits
after 2.4.6; the target is 2.5.1.

How it was planned: six read-only reviews of the tree diff `v2.4.6..v2.5.1`, one each for core, Code Mode, the Code
Mode language (psychoscript 0.15.0 → 0.16.0, read from the npm packages), providers and MCP, the TUI and CLI, and the
server, plugins and the rest. Items two reviews both found are counted once. As before, the opt-in features are
ported in the same catch-up, each off unless its flag is on, as in a release build (decided 2026-12-16: all of them,
`identities`, `env_secrets`, `litellm`, `mcp_apps`, `model_speeds` and `model_promotions` included). `rich_media`
stays out (decided 2026-12-10). Upstream's own Rust client (`packages/cli-rs`, `opencode-native`) is still only a
hand-started prerelease that bundles the TypeScript server, not the `opencode` of a release, so it stays out of
scope. Anything that opens a non-HTTP path (iroh, QUIC, peer links), posts to a real push relay or publishes to a
public cloud is excluded whatever the flag.

## What changes upstream

- **Database**: 1 migration (74 → 75), `add_env_secret` (the `env_secret` table, values in plain text, unique on
  `(scope_key, name)`), applied whatever the flag. The blob hash migration keeps its ID but now fails and rolls back
  on a transient read error (`EBUSY`, `EAGAIN`, `EMFILE`, `ENFILE`) and runs again at the next start.
- **API**: 207 → 212 operations and 598 → 612 schemas. New: `experimental.secret.list/set/remove` (403 while
  `env_secrets` is off) and `experimental.mcp.app.resource/.call`. `Model.Speed` and `Model.Info.experimental` come
  back (`speed`, `promotion`); `identity` on providers, remote MCP servers and credentials; `Config.Patch.agents`
  becomes a record of any agent. One new event, `env_secret.updated` (ephemeral).
- **Flags**: added `mcp_apps`, `identities`, `litellm`, `model_promotions` (ordinary: on with `all`), `env_secrets`
  and `model_speeds` (opt-in only: off even with `all`). `google_ai_plan` removed: **the Google AI Ultra sign-in is on
  in a release build** (decided 2026-12-16: port it). `codemode_repl` is no longer opt-in only, so
  `OPENCODE_FLAGS=all` now turns the REPL on (with `full_codemode`); its description drops "; opt in explicitly".
  `ui` becomes `full_codemode, mcp_apps, env_secrets`.
- **Session**: a fork or revert starts from the instruction state at its boundary (`metadata.instructionDelta` on
  instruction notices), so a revert keeps its prompt cache.
- **Config and policy**: managed config is read from the machine (Windows system drive `ProgramData`, the macOS
  account from the OS, `/usr/bin/plutil`); `plugin.use` checks what npm actually installs (aliases, paths, Git and
  URL sources, which no wildcard allow matches); `Config.Patch` sets any agent's model (legacy `mode`/`agent` blocks
  edited in place, `model#variant` split). Paired sessions last until the server password changes (cookie 400 days).
- **Providers**: the models.dev cache moves to `models-dev:v7` (2.5.1 frees `v5`, ocd's key, and `v6` at boot) with
  speeds and promotions in one snapshot; Copilot Auto tiers (`/meta`, `tier` on `/auto`), no PDF on Copilot chat
  completions, models for `COPILOT_GITHUB_TOKEN`, Copilot's 408 treated as payload too large; `temperature`/`top_p`/
  `top_k` dropped for models that reject them; Workers AI sends `""` content; OpenAI structured refusals finish as
  `content-filter`; the local agent CLI's plan limits become quota errors with a reset time; only a string `provider`
  setting goes to OpenAI-compatible hosts; typed video job outcomes (an unknown status fails the job).
- **MCP**: remote servers pool across directories unless `pool: false`; `ui://` resources stay out of the model's
  list; resource parts keep `_meta`.
- **Code Mode**: a shorter execute description (≤ 2048 characters: every Code Mode request changes); sub-calls can
  end `interrupted` (the "Failed call:" line changes); rows carry the nested call's metadata and full input; tool
  search splits non-ASCII words with ICU (CJK dictionaries, about 2.4 MB of binary); `fetch` honours
  `redirect: "manual"` and `"error"`; top-level Code Mode tool calls are repaired against the Code Mode schema.
  psychoscript 0.16.0: for a plain run only `import "std:<x>"`'s message changes; the rest is the REPL engine
  (`session.trim()`, `lastUsedCell`, a bounded `sizeHint`, `storeKeys`, a build id without the package version).
- **TUI and CLI**: pasted images in prompt history and the stash are saved under `<state>/prompt-media` (pruned
  after 24 h, read back on recall and send); reverts cut at the reverted message's place; interrupted Code Mode rows
  shown; `auth login` lists Google AI Ultra third. OpenTUI unchanged (0.9.13); `cli_help` unchanged.

## Batches

On by default:

| # | Batch | Days |
|---|---|---|
| S0 | Foundation: flag registry (6 added, `google_ai_plan` removed, `codemode_repl` no longer opt-in only, the `ui`/opt-in/local lists), migration 75 and `schema.sql`, OpenAPI 212/612 and `env_secret.updated`, the blob migration retry; this plan committed as docs/UPGRADE-2.5.1.md | 1 |
| S1 | Instruction state at fork and revert boundaries (#69000) | 1 |
| S2 | Config, policy and pairing: managed config from the machine, `plugin.use` against npm installs, `Config.Patch` for any agent (`mcp_apps`/`env_secrets` keys), the `identities` config decoded, paired sessions without expiry | 2.5 |
| S3 | AI wire and video jobs: temperature drop (needs catalog capabilities on the model), Workers AI content, refusals, Copilot 408, the `provider` setting, Bedrock region test, typed job outcomes (AI and core halves), the new built-in entry points | 1.9 |
| S4 | Copilot Auto tiers, PDF on chat completions, `COPILOT_GITHUB_TOKEN` connections; the local agent CLI's quota errors | 1.25 |
| S5 | Catalog: models.dev KV v7, the two-list snapshot and compiled format, `request.settings`, the bundled catalog regenerated from the 2.5.1 binary | 1 |
| S6 | MCP: pooling by default, the `ui://` filter, resource `_meta` | 0.3 |
| S7 | Google AI Ultra plan sign-in (OAuth with DPoP and nonce, refresh and revoke, allowance texts) and its `auth login` row | 3 |
| S8 | Code Mode surface: execute description, interrupted rows, row metadata, ICU tool search, `fetch` redirects, Code Mode schema repair, psychoscript 0.16's `std:` message and corpus check; Code Mode corpus re-recorded | 3.5 |
| S9 | TUI: prompt images on disk (save, prune, read back), revert cut by place (and the banner, last text and todos), interrupted rows | 2.2 |
| S10 | Windows: bare command names resolved through PATH + PATHEXT for MCP stdio, formatters and `ocd upgrade` (an existing gap: `npx` MCP servers fail on Windows) | 0.6 |

Opt-in (each off unless its flag is on, as in a release):

| # | Batch | Days |
|---|---|---|
| S11 | `env_secrets`: store, routes, `request_secret` tool, shell injection, redaction of tool and shell output, the `core/secrets` instructions | 4.4 |
| S12 | `model_speeds` (server side; the TUI's `/speed` and `/fast` stay gone, 2.5.1 has none) and `model_promotions` (after S5) | 2.25 |
| S13 | `mcp_apps`: capability, hidden app-only tools, `mcpApp` result metadata (Code Mode rows too), the two routes (after S6 and S8) | 2.25 |
| S14 | `identities`: OIDC and command identities for providers and remote MCP servers, `{identity:<id>}` headers, the account dialog (after S2) | 5.25 |
| S15 | `litellm`: proxy sign-in or key, models from `/v1/models` and `/v1/model/info` (after S14) | 3 |
| S16 | Code Mode REPL engine (psychoscript 0.16): `lastUsedCell`, bounded `sizeHint`, `trim()`, `storeKeys`, host-array element changes, a build id without the crate version; REPL corpus re-recorded as 0.16.0 | 5.25 |
| S17 | Code Mode REPL host and follow-ups: `trim()` unloading, refs from `storeKeys` (fixes a pruned blob of a redeclared binding), parse errors not saved, persistence hardening, revert cancelling directly backgrounded REPL jobs, upstream's repl.test; journaled row metadata for resume, the `full_codemode`/`codemode_agents` test ports (after S8 and S16) | 3.7 |
| S18 | `machines` HTTP parts (refused kill re-attaches, no upfront workdir stat on paired machines, pipelined copy reads); `artifacts` wording and the `artifact_publish` prompt title | 1.2 |

Last: S19, the release batch: version 2.5.1, the web UI and plugin helper rebuilt from v2.5.1, side-by-side checks,
docs. 2 days.

About 18.25 days on by default, 27.3 opt-in, and 2 for the release: about 47.5 in all.

Order: S0 first; then S1–S10 side by side (S3 before S4, S5 before S12); S11 after S0 and S2; S13 after S6 and S8;
S14 after S2, then S15; S16 alongside from the start (it stays in the interpreter); S17 after S8 and S16; S18 any
time after S0; then S19.

Left out:
- `rich_media`: the media viewer keys (#69107, #69212) and the video half of prompt media.
- Excluded: iroh relay read gates (#69227), the Cloudflare and Vercel artifact provider retries (#69154).
- Not applicable to ocd: psychoscript's snapshot FORMAT 5 and the REPL suspend changes (ocd has its own format and
  resumes by replay, S16 of 2.4.6), `Host.getter` (opencode doesn't use it), process-daemon v0.6.1 (not pinned by
  2.5.1), the desktop app's own changes (they reach ocd through the rebuilt web UI).

Side-by-side notes: any scenario with `all` now gets the REPL; `env_secrets` and `model_speeds` have to be named; the
harness still forces `machines` off.

## Checks

- **S0** (done): the flag registry follows 2.5.1 in its order and words: `model_promotions`, `model_speeds`,
  `litellm`, `identities`, `mcp_apps` and `env_secrets` added (`env_secrets` and `model_speeds` opt-in only like
  `todo`), `google_ai_plan` gone (the config drops it like any unknown key), and `codemode_repl` no longer opt-in only
  ("…Requires full_codemode."), so `all` and `all_flags` turn the REPL on with `full_codemode`. The flag route's `ui`
  list is `full_codemode`, `mcp_apps`, `env_secrets`; `opencode_api` stays the only local-only flag. The config
  accepts the six keys (a non-boolean is reported and dropped) and nothing acts on them yet. Migration 75
  (`20261209143635_add_env_secret`: the `env_secret` table, cascading with its project, and its unique `(scope_key,
  name)` index) runs whatever `env_secrets` says; `schema.sql` matches 2.5.1's, and the schema matches a database the
  2.5.1 binary made, one it migrated from 2.1.4 and one it migrated from a database 2.4.6 made (the fixture is now
  2.5.1's). The OpenAPI document is 2.5.1's (212 operations, 612 schemas) and `generated.rs` is regenerated from it:
  `gen.py` learnt query strings with a length range (the secret's `name`: lengths before the pattern, as Effect checks
  them) and the double options of `Config.Patch`'s agent `model` and the two new experimental keys; the body checker
  learnt the two patterns the document doesn't export (`EnvSecret.Name` and a secret value without NUL) and a
  `sessionID` annotated through `allOf`; `env_secret.updated` is a public event type. `Config.Patch.agents` is now a
  record, of which `experimental.config.update` still reads only `title` until S2.
  `experimental.secret.list/set/remove` answer 2.5.1's 403 ("Environment secrets are disabled; enable
  experimental.env_secrets.") after their query or body is checked, and a 500 for a directory that doesn't exist;
  `experimental.mcp.app.resource/call` answer "MCP Apps are not enabled" (403) the same way. With a flag on they
  answer as any operation not yet ported (500). The blob hash migration (#69195) fails on EBUSY, EAGAIN, EMFILE and
  ENFILE (Windows: sharing and lock violations, too many open files), which rolls it back so it runs again at the next
  start; any other read error still drops the row with the warning. Tests: the flag registry, descriptions and
  resolution cases; the config keys; the migration count, the 2.5.1 fixture and a 2.4.6 database getting the table
  (columns, the unique index, the cascade); upstream's unreadable-blob test (a symlink loop, POSIX only) and the
  transient errors (no migration row, no hash column, no half-built table, the files kept, and the next start
  finishing); the routes' 403s and checks (`server/test/flag.test.ts`, `env-secret.test.ts`'s gate); the bodies'
  messages; `OPENCODE_FLAGS=all` turning the REPL on (the full Code Mode test, which `all_flags` drives, names the
  REPL off). The workspace suite passes (4,472, 14 ignored). Side by side with the 2.5.1 binary: the new
  `foundation251` group is 7 of 7 identical (openapi operations, event types and key descriptions; the flag route
  under nine settings; the config keys; 27 secret and 11 MCP App requests with the flags off; fresh and re-migrated
  schemas; the REPL under `all`), and so are `api243_openapi`, `api243_flag_route`, the three `api2xx_config_keys` and
  `console_watches_off`. Expected differences: `fcm231_env_flag` (a nested call's own `metadata` on its row, #69288,
  S8) and `fcm231_all_flags` (with the REPL now on under `all_flags`, 2.5.1 counts a warm interpreter with no cells
  and no bindings as empty and sends the empty-REPL notice; S17), and a secret list with `env_secrets` on (`{data:
  []}` in 2.5.1, 500 until S11). Left: S2 `Config.Patch` for any agent and its `mcp_apps`/`env_secrets` keys; S7 the
  Google AI plan sign-in that replaces `google_ai_plan`; S8 the execute description and row metadata; S11 the secret
  store, routes and `env_secret.updated`; S12 `model_speeds` and `model_promotions`; S13 the MCP App routes; S14
  `identities`; S15 `litellm`; S17 the warm-empty REPL.
- **S16** (done): the Code Mode REPL engine as psychoscript 0.16.0 has it, in `oc-codemode`, and its one default-on
  change. On by default: `import`/`require` of `std:<name>` fails with "this runtime doesn't provide it." (a bare
  `std:` keeps the package text); `tests/fixtures/psychoscript-0.16.0.json` holds 19 cases recorded from 2.5.1's
  package, and the language recorders re-run against 2.5.1 give byte-identical results for all 43 recorded files
  (5,583 cases), so the 2.4.6 corpora keep their names. Opt-in (`codemode_repl`): every `bindings()` entry has
  `lastUsedCell` (the latest cell that read or wrote the binding as it ran: `typeof` and writes through closures of
  earlier cells count, code that never ran doesn't; a save keeps it); `sizeHint` is psychoscript's bounded
  breadth-first measure (elements, Map entries, Set keys and data properties, the first 64 entries of each object
  scaled, at most 4,096 values); `Session::trim(TrimOptions { idle_cells, min_bytes, all })` unloads idle groups
  estimated at `min_bytes` (16 KiB) or more with psychoscript's `bytesOf`, returns `{ unloaded: [{ names, bytes }],
  skipped: [{ names, sharedWith }], reloads }` and remembers what it saw so a session with nothing newly idle does no
  work; `unload` and `trim` share one plan, which keeps a host-made function resident and writes islands in the order
  asked; `Session::save_snapshot` returns the store keys the snapshot refers to; a write to an element of a host
  global or session binding array is a change a save keeps and an unload respects; a declaration other than a
  `var`/`function` pair loads an unloaded binding back before replacing it. `build_id()` is `ocd-codemode session-2`,
  a format revision without the crate version, and `tests/repl_snapshot.rs` pins the encoder's shape to it. The REPL
  corpus is re-recorded from 2.5.1 as `tests/fixtures/repl-0.16.0.json` (`tests/recorder/repl-cases.ts` gains a `trim`
  op and the store keys after each save): 182 scripts, 27 of them new (idle against used through an old closure,
  `typeof` and code that never ran, `minBytes`, `idleCells` and `all`, a pinned group with its `sharedWith` and the
  retry once it goes idle, `reloads` after a fault-in, a nothing-new trim, a redeclared unloaded binding and
  `storeKeys`, host array element writes surviving a restore, the sibling-cell cancellation that timed out under
  0.15), all identical apart from save sizes and a trimmed group's `bytes` (`tests/repl_0_16_0.rs`, no skips). The
  host in oc-core is unchanged (S17 switches it to `trim` and `store_keys`). Fenced suite: 4,466 passed, 14 ignored,
  none failed.
- **S1** (done): instruction state at fork and revert boundaries follows 2.5.1 (#69000). An instruction update notice
  records the delta it applied (`metadata.instructionDelta`), so the state the model was given through any message can
  be rebuilt (`InstructionState.at`): the epoch baseline plus the deltas of the notices up to it, or none before the
  epoch start or past a notice that records no valid delta (one from before 2.5.1). A fork starts from the parent's
  state at the copied boundary (its epoch start, baseline, fold and current values), so its request starts as the
  parent's did and reuses its prompt cache. A fork from before the parent's last compaction, or one with nothing
  copied, falls back to the newest values with its epoch after the copied messages, which hides the copied notices.
  Projecting the fork event again gives the same state while the parent moves on or reverts past the boundary. A
  committed revert no longer drops the state: it folds the surviving updates onto the baseline, which stays, and the
  removed changes (a source's removal, leaving the plan agent) are sent again at the next step. It clears the state
  only when the revert removed the epoch start or the surviving updates can't be rebuilt. The logic is in the new
  `oc-storage` `instruction_state` module. Tests: upstream's `at` test; the projector's revert cases (nothing to fold
  back, rebuilt, no delta, epoch start removed) and `at` cases (a delta that isn't `Instructions.Delta`, at or past
  the fold); and upstream's changed session-runner scenarios against a mock provider. The workspace suite passes
  (4,474, 14 ignored; `catalog_models_dev`'s off-thread decode check failed once under load and passed alone). Side by
  side with the 2.5.1 binary, the new `instructions251` group is 3 of 3 identical (fork and revert, fork before
  compaction, a source's removal and the plan agent); against 2.4.6 its fork and revert scenarios differ. Left:
  nothing.
- **S3** (done): the AI wire follows 2.5.1. Request options drop `temperature`, `topP` and `topK` when the model marks
  them unsupported (#69016). The catalog's `capabilities.temperature` reaches the model on the native path
  (`with_temperature`) and the AI SDK path (`aisdk.rs`), so a config model with `temperature: false` never sends one.
  Cloudflare Workers AI gets `requireAssistantContent`, so a replayed tool-call-only message goes out with `content:
  ""` (#69017). The AI Gateway's `workers-ai/` models never get it, as in 2.5.1: the entry point strips the prefix
  before the check. Structured refusals finish as `content-filter` with raw `refusal` and keep their text (#69281). On
  Chat this happens when `delta.refusal` streams and the finish is `stop`, and a cut at `length` keeps `length`. On
  Responses it happens on `response.refusal.*` for the active message or on a non-empty `refusal` part in the finished
  item. Copilot's 408 `user_request_timeout` ("use a smaller request size") is an invalid request classed
  payload-too-large, so the session compacts; a plain 408 stays retryable (#69149). A string `provider` setting is
  never a provider option and names only the OpenAI- and Anthropic-compatible hosts (their ID and metadata key, media
  included); any other value stays an option (#69248). The catalog lists the 11 new entry points (#69211/#69221:
  deepgram, google, google-vertex, openai, openai-compatible and opencode speech/transcriptions, plus
  `openai/decisions`), 125 in all. `openai/decisions` builds a decision model with the key, base URL,
  organization/project headers and query parameters. Video jobs have typed outcomes (#69276/#69300). An unknown status
  fails as invalid provider output ("… reported an unknown job status: \"x\""), inherited property names included.
  Google adds `queued`/`idle`/`budget_exceeded`, counts `requires_action` as finished and never fails a start on its
  status, while an OpenRouter start with an unknown status fails. Failed statuses carry the provider's error. A result
  read of an unfinished, cancelled or expired job is `JobIncomplete` ("… generation X has not finished; await it
  before reading the result" / "was cancelled" / "expired", with OpenRouter's detail), never retried and reported as
  `provider.invalid-request`. Core ends a job whose status read fails for good with that message. Cancelled and
  expired jobs read "The provider reported the job as …". Bedrock signs for the region its URL was built for (#69242).
  Tests: compile.test's sampling drop and the model-resolver temperature case; cloudflare.test's three replays; the
  Chat and Responses refusal streams with their replay; provider-error.test's Copilot 408 cases; the provider-setting
  cases and the `openai/decisions` entry point; bedrock-converse.test's region test, in its own binary, with
  environment credentials and `AWS_CONFIG_FILE`/`AWS_SHARED_CREDENTIALS_FILE` pointed at paths that don't exist;
  job-outcomes.test's video rows and the per-provider status tables; Google's queued and unknown start; the core job
  ending with the provider's message for failed and unknown statuses, and the state for expired. The workspace suite
  passes (4,484, 14 ignored). Side by side with the 2.5.1 binary, the new `ai251` group is 8 of 8 identical (the
  harness now masks 2.5.x versions). The image no-finish change (#69280) does not apply: ocd has no image stream
  folding. The `DecisionErrorReason` change has no visible effect because the decision protocols only produce
  `refusal`. Left: a chat model whose package is a speech or transcription entry point still fails as "not installed"
  (upstream core never calls those, so only the package list was ported).
- **S5** (done): the models.dev cache is `models-dev:v7:catalog[:<hash>]` (#69456), and the `v5` rows (what ocd wrote
  before) and `v6` rows are freed at startup with the older keys, as 2.5.1 does, so ocd and 2.5.1 sharing a database
  share one key again, each writing its own version and evicting the other's row. One normalized catalog holds two
  lists per provider: the models as a release lists them and, for a provider with service tiers, the list where each
  tier (`capabilities.service_tier`, read again, so a malformed one fails its model) is a model of its own marked as a
  speed of its base (slowest first, `priority` named fast, a mode listed for the tier keeping its ID, the tier asked
  for through `request.settings`, Messages' `speed` or Converse's request fields; `Route` carries `protocol`). A price
  for a while below the price on the day it ends is a promotion (`{factor, until}`) on base models with date-only
  multipliers and on dated modes and tiers, kept as dated cases with their promotion and applied to both lists for the
  day the catalog is read; `view` picks the list and drops promotions. `ModelsDev::get` reads the first list without
  promotions (a release with `model_speeds` and `model_promotions` off); `get_view(speeds, promotions)` is there for
  S12, and `Model.Info.experimental` (`speed`, `promotion`) is back. A date bound that isn't a day makes no promotion
  (upstream's `toISOString` throws and fails the catalog). The bundled catalog is the compiled snapshot the 2.5.1
  release binary embeds (332 providers, 10,639 models, 30 speeds lists, 39 dated prices); `snapshot.txt` is unchanged
  in 2.5.1. Tests: upstream's models.dev tests of #69456 (speed pricing from a tier's own prices and not per token,
  the promotion marks, a mode's ID kept for its tier, every tier as a speed, date-scoped compiled prices in both views
  with promotions, the v7 cache and eviction, the in-memory refresh in both views), one cached catalog serving every
  view, the bundled catalog's two lists, and the Bun cross-checks on the 2.5.1 source comparing both lists and the
  promotions (a new promotion edge-case catalog; the bundled catalog decoded on three days). The workspace suite
  passes. Side by side with the 2.5.1 binary: the new `catalog251` group is 2 of 2 identical (the bundled lists with
  keys for six providers and no `experimental` with the flags off; a catalog from a mock models.dev: the lists, one
  fetch without `If-None-Match`, the v7 row decoded and its check row, the `v5`/`v6` rows of the source freed at the
  next start without a fetch). One database used by each in turn (2.5.1, ocd, 2.5.1, ocd, ocd, 2.5.1, 2.5.1, `v5`/`v6`
  rows seeded twice): each start after the other's evicts its row and refetches without an `ETag`, the second start of
  the same binary fetches nothing, both free the seeded rows, and every model list is identical. Left: S12 reads the
  views by the flags, re-applies the catalog when they change and disables a speed with its base; until then
  `OPENCODE_FLAGS=all` shows promotions in 2.5.1 and not in ocd.
- **S2** (done): managed config is read from the machine and not the launch environment (#69132/#69173). On Windows
  the directory is `<GetSystemWindowsDirectoryW root>\ProgramData\opencode` (falling back to `C:\Windows`). On macOS
  the preference paths take the user from `getpwuid(geteuid())`, not `USER`: an empty, `.`, `..`, `/` or NUL-bearing
  name gives the machine-wide domain only, and the paths are posix-joined; `plutil` is called as `/usr/bin/plutil`.
  Tests use temporary directories and a child process with a forged `USER`. `plugin.use` is checked against what npm
  installs (#69172), through a port of npm-package-arg 13 (`oc_config::npa`, checked against 215 recorded upstream
  results): an alias is checked as its package; a Git shortcut is checked as npm records it, and no wildcard allow
  (other than a bare `*`) matches a non-absolute target that contains `:`; a deny matches the target or the spec as
  written; a spec npm can't parse is blocked by any deny; an absolute path is resolved before both the check and the
  load. `Config.Patch` sets any agent's model (#69420/#69209/#68325): native blocks get `model#variant`; V1
  `mode`/`agent` blocks (mode first) are edited in place with the variant split out, and pruned when empty; a cleared
  model keeps `{}` while a legacy key still supplies one. The patch also writes `experimental.mcp_apps` and
  `experimental.env_secrets`. An empty agent ID is dropped unchecked: the body checker skips keys that fail
  `propertyNames`, and `gen.py` drops empty keys of such records. Paired sessions last until the password changes
  (#69039): the cookie and token stamp are 400 days, a session is checked by signature only, and file tickets still
  expire. The `identities` config decodes whatever the flag says (#68709): `Config.Identity` is an OIDC or command
  union, and `identity` is accepted on providers and remote MCP servers; nothing uses it yet (S14). The workspace
  suite passes. Against the official 2.5.1 binary the new `config251` group is 5 of 5 identical (patching agents,
  patching the flags, identities, pairing, plugin policy); `foundation251` and the config-key scenarios stay
  identical. Managed config can't be compared side by side on Linux; the Windows directory and macOS preference paths
  are covered by tests (`oc-config` checks clean for `x86_64-pc-windows-gnu`).
- **S6** (done): MCP's default-on changes. Remote servers share one connection across the directories that configure
  them identically unless they say `pool: false` (#68977); a local server still shares only with `pool: true`,
  `legacy` never does, and the `pool` description says "Defaults to true". `list_mcp_resources` leaves MCP App views
  (`ui://` resources and templates) out of what the model sees whatever the flag (#69443), while the catalog route
  still lists them. A resource read keeps each part's `_meta` (#68890), where an MCP App keeps its view's CSP, and
  `read_mcp_resource` takes it off before the model sees the parts. Tests: the capability contract's pool column as a
  table (remote, local and legacy with `pool` unset, true and false); a remote server with no `pool` listed once for
  two Locations and a local one spawned per Location; the tests that meant a direct connection now say `pool: false`,
  as upstream's quirks and resilience tests do; a read part's `_meta` kept (and one that isn't an object dropped); and
  `tool.test.ts`'s `ui://` list plus `_meta` stripped from the read tool's output. The workspace suite passes. Side by
  side with the 2.5.1 binary, the new `mcp251` group is 2 of 2 identical: two Locations on a remote server with no
  `pool` (one discover and one listing), with `pool: false` (one each per Location), a legacy-only remote (one shared
  attempt, then a session per Location), `protocol: "legacy"` (never tried shared) and a local server with a fixed
  `cwd` (a process per Location); and the resource tools with `mcp_apps` off (`ui://` entries left out, parts without
  `_meta`, the catalog route unchanged). The MCP groups `mcp227`, `mcp241`, `mcp243`, `mcp245`, `mcpopt231`,
  `optmcp245` and `clientmcp231` are unchanged by it (20 of 22 identical; `clientmcp231_model_calls_client_tool`
  differs in the execute description, S8, and `mcp227_slow_server_misses_the_first_step` reads the slow local server
  `connected` before 2.5.1 does, without S6 too). S13 builds on the part `_meta` and the pooled key (it adds `apps`).
- **S4** (done): Copilot and the local agent CLI follow 2.5.1. Copilot Auto tiers (#63093): next to the model list,
  the plugin reads `<base>/meta` (5 s, cached as `<models key>:tiers`). Its enabled `auto` tiers become the Auto
  model's variants; unreadable entries are skipped. A 404 or 405 gives the standard `efficiency`, `balance` and
  `intelligence`. When the read fails, the standard tiers are offered and any tier is left to the router. A model
  marked `auto: true` joins the Auto pool. The session's variant goes to `/auto` as `tier` (`default` is no tier), and
  a pick is kept per tier. A tier the account lacks fails with "Copilot Auto tier 'x' is not enabled for this
  account". A compaction marks the pick for rerouting, and if that route fails the last pick stays while its token is
  valid. With nothing to keep, a tiered route fails ("could not select tier" or "selected an unavailable model"). Auto
  with no chat fallback and no discounted pool model fails with "Copilot Auto could not select a model". These hook
  failures are session errors of type `unknown`, as 2.5.1's defects are; other model resolution failures stay
  `provider.no-route`. Copilot's `/meta` and `/models` reads each get their own trace. Models served on
  `/chat/completions` lose PDF input (#69148), both in the synced list and for models.dev models routed there without
  one. A `COPILOT_GITHUB_TOKEN` key connection loads the account's endpoint, models and tiers like an OAuth login,
  with the key as bearer (#69152). The local agent CLI's plan-limit refusal is a `QuotaExceeded` error (#69369, a new
  `quota` error shape on the AI SDK route), so the session error is `provider.quota` and the turn is never retried. It
  carries `retryAfterMs` as the time until `resetsAt`: none when the CLI names no window, 0 when the window has
  already reset. Tests: models.test's tier decoding, the standard tiers on 404/405 and the PDF-by-API cases;
  provider-github-copilot.test's tier test (variants, `tier` in the router body, a pick per tier, the not-enabled
  tier, compaction keeping the last pick, the failures, standard tiers after a failed read), the models.dev PDF filter
  and the `COPILOT_GITHUB_TOKEN` test (its own binary, a fake token, a local GitHub API); error.test's spent-plan
  quota test and its non-quota 429. The workspace suite passes. Side by side with the 2.5.1 binary, the new
  `copilot251` and `claude251` groups are 5 of 5 identical but for the Code Mode `execute` description (S8); against
  2.4.6 all five differ. Left: a `COPILOT_GITHUB_TOKEN` connection isn't compared side by side, because its account
  lookup needs api.github.com, which the harness's dead proxy keeps out of reach.
- **S7** (done): the Google AI Ultra plan sign-in is on in every build, as 2.5.1 has it with the `google_ai_plan` flag
  gone. The `google-ai-plan` integration ("Google AI Ultra plan", one method "Sign in with Google (AI Ultra)") signs
  in through Google's authorize URL with PKCE, a nonce, `access_type=offline` and the per-user quota scope
  (`prompt=consent` once a reconsent is due), on a loopback `/oauth2callback` that answers a stray state with a plain
  400 and takes pasted redirects. The code exchange carries a DPoP proof (ES256 over a P-256 key kept in the sign-in's
  metadata as `kty, crv, x, y, d`; the jti is the code's SHA-256), then checks the refresh token, the ID token, the
  granted scope and the token's issuer, audience, nonce and expiry, and refreshes at once. Refresh retries once for
  `use_dpop_nonce` (keeping the nonce) and once for `invalid_dpop_proof` (the iat from Google's Date header), and
  `invalid_grant`/`unauthorized_client` ask to sign in again with /connect. Disconnecting revokes the refresh token
  (no proof, 5 s timeout), and the connection's label is the account's email. The `google-ai-plan` provider lists
  Google's five plan models (Hydrogen first, renamed, on Interactions with `thinkingSummaries: "auto"`, no cost,
  hour-long header and chunk timeouts) and makes Hydrogen the default unless one is configured. Google's API-key
  integration is "Gemini API key". Requests go to `interactions:createPerUserQuota` with a bearer and an
  `opencode/<version>` User-Agent; Google's 400/402/403/429 get its copy (402 final, a burst 429 keeping its
  Retry-After, 15 s by default), 503/504 get two retries (2 s, then 4 s), and a 401 on the second attempt refreshes
  once and replays. `auth login` lists the plan third among Popular, and the TUI picks Hydrogen at `high` right after
  the sign-in. Upstream's sign-in, refresh, revoke, response and catalog tests run against a mock Google (the token
  and revoke URLs can be overridden for tests only). The workspace suite passes. Side by side with the 2.5.1 binary,
  the new `google251` group is 4 of 5 identical: the integrations, the sign-in attempt with every callback and paste
  that ends or keeps it before a token request, a stored sign-in's provider and models, and `auth login`'s picker in a
  terminal. `google251_plan_requests` matches in every request and in Google's copy, and differs only in the Code Mode
  `execute` description (S8). No side-by-side step sends a code, refreshes or revokes, because 2.5.1's token and
  revoke URLs are fixed.
- **S8** (done): the Code Mode surface follows 2.5.1. The execute description is 2.5.1's (#69169), every variant under
  2,048 characters (`every_description_fits_2048_characters`; `full_codemode.rs` ports upstream's description
  assertions). Rows can be `interrupted` (#68000): sub-calls a failed sibling or the script's end stops, and a call
  the execution's cancellation ends whichever side the runtime sees first. A nested call's row keeps its own metadata
  (without `files`) and then shows its whole input, both counted against the 1,000,000-unit budget (#69288); the
  model's copy of the rows has no metadata, journal replay attaches it too, and a durable full-run shell call's row
  keeps none, as upstream's durable phases give it none. Tool search (#69020) sends non-ASCII text through NFC and
  lowercasing, then ICU4X `icu_segmenter` dictionary word segmentation (icu_* 2.3 to 2.4; about 3.1 MB on a standalone
  release probe); ASCII text splits as before. `fetch` (#69042): `redirect: "manual"` returns the redirect response,
  `"error"` throws a TypeError, any other value follows it. A top-level call to a Code Mode-only tool runs its before
  hook as a Code Mode call (`codemode: true`, `info: null`) and is repaired against its Code Mode definition (#69414;
  `Snapshot::repair_input_for`, the `codemode251-plugin` fixture). #68619's tests (scan ignoring `tools` shadowed by a
  `for` loop head, OpenAPI media types matched by their essence) already held. Corpora re-recorded against 2.5.1:
  search (`search-2.5.1.json`: the 272 earlier cases unchanged, 79 new over 25 tools, all matching), fetch
  (`fetch-2.5.1.json`: 118 programs, 15 new redirect programs; a body iterator's `next`/`return` names, changed in
  2.4.6 and never re-recorded, fixed in `web.rs`); path, catalog golden and scan unchanged. S16's `std:` message
  reaches Code Mode through `cannot_import`. The workspace suite passes. Side by side with the 2.5.1 binary, the new
  `codemode251` group is 8 of 8 identical (both descriptions, interrupted rows, row metadata with a 17,000-character
  shell command, redirect modes, 14 non-ASCII searches, top-level repair, `std:` imports); `codemode230`,
  `codemode231`, `codemode246`, `plugin_tool_repair` and `tools22_repair_codemode_mcp` stay identical;
  `fcm231_env_flag`'s #69288 difference is gone, and it and four other `fcm` scenarios differ only in the known
  job-update/usage-update ordering. Left: when a sibling's failure stops full Code Mode shells, upstream publishes
  `experimental.job.updated` "cancelled" for their jobs from its durable `cancel` phase, which ocd's journal has no
  counterpart for; tool-registry's cache of 32 Code Mode catalogs isn't visible from outside and has no counterpart.
  `fcm231_all_flags` and `repl246_fork_revert_remove` are S17's.
- **S10** (done): on Windows a bare command name is found the way 2.5.1's spawner finds it (cross-spawn 7.1.2 with
  which 2.0.2 and isexe 2.0.0), so `npx`-launched MCP stdio servers, formatters configured by a bare name (`npx
  prettier`, composer's `./vendor/bin/pint`, which is `pint.bat` there) and `ocd upgrade`'s package-manager probes and
  `ocd uninstall`'s removal command start their `.cmd` shims instead of failing. `oc_util::command` searches the
  working directory first, then each `PATH` folder (quoted folders unquoted, relative ones against the working
  directory). In each folder it tries the child's `PATHEXT` in order (else this process's, else
  `.EXE;.CMD;.BAT;.COM`), spelled as `PATHEXT` spells it and compared without case. A name with a dot is tried as
  written first, and the exact name with no extension is tried last. A name with a separator is only checked where it
  points, and a shebang names the interpreter. An `.exe`/`.com` runs directly. A `.bat`/`.cmd` runs by its resolved
  path through `%ComSpec% /d /e:on /v:off /s /c "…"` with `""`-quoted arguments (trailing dots and spaces still count
  as a batch file). Any other file runs by name with `^`-escaped arguments. `%` becomes `%%cd:~,%`, and a line break
  bound for `cmd.exe` is refused with cross-spawn's message as an `InvalidInput` spawn error. One deliberate
  difference: a name found nowhere is left to CreateProcess and fails with NotFound, as before, instead of starting
  `cmd.exe` to print "is not recognized". The rules are a pure function of PATH, PATHEXT and a file check, unit-tested
  on every platform (14 tests, escaping checked against golden values from cross-spawn's `escape.js` and
  shebang-command 2.0.0). Off Windows the command is built exactly as before. Windows-only tests (run by CI's
  windows-2022 job) are upstream's two spawner cases (a `.cmd` in a folder with a space, and a refused line break),
  plus an argument round trip through a `.cmd` shim found by bare name (`&|`, `%PATH%`, quotes, `^`, `!`, a trailing
  backslash), a missing bare name still giving NotFound, and an MCP stdio server started as `fake-npx` through its
  shim. The configured-formatter-by-bare-name test runs on all platforms. `cargo check --target x86_64-pc-windows-gnu`
  passes for oc-util, oc-mcp, oc-tools and ocd with tests. Left: upstream's Microsoft Store app-alias `readLink` for
  absolute paths, and killing the process tree of a `.cmd`-launched MCP server (only `cmd.exe` is killed on close; a
  server that exits when stdin closes is fine).
- **S9** (done): the TUI follows 2.5.1's prompt images, revert by place and interrupted Code Mode rows. Pasted images
  are kept as files (#69123, #69213): history and the stash write a data-URL image to `<state>/prompt-media/<sha256 of
  its bytes><ext>` (2.5.1's extension table, so `image/jpeg` is `.jpeg`; Bun's media types read it back) and store a
  `file://` URI with its `path`. An existing file is touched instead of rewritten, and a gone one is written again. On
  start, and after a trimmed rewrite, `prune_prompt_media` deletes files over 24 hours old that neither history nor
  the stash names, and deletes nothing if either is unreadable. A recalled prompt reads its kept images back, and a
  send reads them again (20 MiB cap); one that can't be read is dropped with "Could not read {names} again, so the
  prompt was sent without it/them". Pasted chips no longer carry `mime`. Reverts cut by place (#68219): the
  transcript, the banner's count, `/copy`'s last text, context usage (the last assistant with tokens after the last
  compaction, nothing when the boundary isn't loaded) and todos use the boundary's position, so a queued prompt whose
  ID sorts before the answer is cut there. A committed revert truncates at the loaded boundary or re-reads the
  messages. Interrupted Code Mode calls (#68000) are dimmed rows and count as finished in the activity summary. Ported
  tests: `history.test`'s image case and the prune and read-again properties (`state/prompt_media.rs`), the solid-data
  revert tests (`store/mod.rs`), and session-verbosity's execute counts (`app/catchup251_tests.rs`, also the staged
  revert at a queued prompt, banner counts, `/copy`, context usage, recalled and missing images, a clipboard image
  named by content, and toast width). The workspace suite passes. Side by side with the 2.5.1 binary in a pty
  (`tui_capture.py --state-file`), the prompt-image run sends the same four requests and leaves the same history,
  stash and `prompt-media` files. The revert run keeps the first answer, shows "1 message reverted" and puts the
  queued prompt back in the composer on both. The first run differed in the warning toast's width; a wrapped toast now
  takes its max width. Left: `rich_media` (the media viewer and video prompt media) is not ported; ocd re-reads a
  reverted session with its 100-message page where 2.5.1 asks for 20.
- **S11** (done): write-only environment secrets follow 2.5.1 (#68325), opt-in only: `env_secrets` has to be named,
  and `all` leaves it off. The store (`EnvSecrets`, owned by the plugins) keeps values as plain text in the
  `env_secret` table, as 2.5.1 does, with no keychain. Secrets are global or per project; setting one again rotates it
  under the same ID, and a project's secrets go with the project. It refuses the 15 reserved names, a project secret
  without its project, a global one with a project, an unknown project and a value containing NUL, each as
  `InvalidError` naming its field. `experimental.secret.list/set/remove` answer through it: list filters by scope and
  project ID as 2.5.1 does, summaries never carry a value, refusals are a 400 `env_secret_invalid` with `field`, and
  remove is a 204 even when nothing was there. Every change publishes `env_secret.updated` (`{name, scope,
  projectID?}`, without a location), and removing nothing publishes nothing. The built-in `opencode.tool.env-secret`
  plugin (listed after `opencode.tool.edit`) does three things while the flag is on and the plugin isn't removed. It
  injects the location's secrets into shell commands, project values over global ones. It offers `request_secret`:
  permission `request_secret` on the name (save `*`), `already_set` when the secret is set, otherwise an `env-secret`
  form (Done or Not now, plus a scope) and a second read of the store, failing on cancel, skip or no value with
  2.5.1's texts. The name's pattern is checked but, as in 2.5.1, not in the schema the model sees. And it scrubs tool
  results and failures (content, output, metadata and message; a changed failure loses its cause). The new `oc-tools`
  `redact` module is 2.5.1's redactor: the raw, trimmed, base64, base64url, base64-with-newline, JSON-escaped,
  URL-encoded and lower-hex forms of each value, retired values kept for the server's life, longest match first, and
  needles under six UTF-16 units skipped. Shell output is scrubbed on the flag alone: the tool's result, with a cut
  result's ends windowed with the bytes past the cut; `shell.output` pages, which hold back the longest needle while
  the command runs; and the user's `!` shell and reattached commands. `core/secrets` lists the secret names after the
  cwd instructions, sends an update notice when they change, and sends a removal when none is left. With the flag off
  nothing changes, and S0's 403s stay. Tests: upstream's two redactor tests plus empty and short values; a cut capture
  scrubbing both ends; the route CRUD test (`server/test/env-secret.test.ts`), with the flag turned on and off through
  `PATCH`; and a session test against a mock provider covering the store (rotation keeping the ID, retired values
  scrubbed, the event without value or location, every refusal, the project cascade), injection and scrubbing of the
  shell tool (POSIX only), a read and a failed read, 12-byte pages and the whole capture, the five `request_secret`
  outcomes and their forms, the instructions and their update notice, and flag off (no tool, no block, nothing
  injected or scrubbed). The workspace suite passes. Side by side with the 2.5.1 binary, the new `secrets251` group is
  6 of 6 identical, as are `foundation251` and `config251`. `plugin_inventory`, `plugin_live_changes` and
  `readonly_server` now list the plugin as 2.5.1 does, and differ only in what S14 and S15 bring. Left: nothing.
- **S12** (done): the opt-in `model_speeds` (server side) and `model_promotions` flags follow 2.5.1 (#69456). The
  models.dev plugin builds a location's catalog from the view its flags pick (`ModelsDev::get_view(speeds,
  promotions)`, each view its own memoized copy of the one cached catalog): with `model_speeds`, opt-in only and so
  off   under `all` and `all_flags`, each service tier is a model of its own marked as a speed of its model, priced by
  its   tier and asking for the tier with the request (`serviceTier` on Chat Completions and Responses, `speed:
  "fast"` on   Messages); with `model_promotions`, on under `all`, a model carries what models.dev charges it at for a
  while and   until when. A flag change while running (a config reload whose `model_speeds` or `model_promotions`
  differs) rebuilds   the catalog from the other view and announces `provider.updated` and `model.updated` once more,
  as 2.5.1's   `flags.changes()` filter does; the ChatGPT and Codex plan lists are read from the same view (their
  content doesn't   depend on it, so they never reload on a flag change). A speed is disabled with its base again
  (`materialize`, in list   order). The TUI's `/speed` and `/fast` stay gone. With both flags off nothing changes.
  Tests: model-free.test's   speeds case (`catalog_registry`); the catalog views by flag (off, promotions,
  `all_flags`, speeds with their tier   price and `serviceTier`, a disabled base, a flag change rebuilding the catalog
  and the same entries reusing it;   `oc-core/tests/catalog_flags.rs`); the reload notifications when either flag
  changes and when neither does   (`oc-backend/tests/notify.rs`). The workspace suite passes (4,583 passed, 14
  ignored; `oc-backend` `local_providers` and the TUI frame-cost check failed once under load, while an accidental
  second suite run overlapped, and passed alone). Side by side with the 2.5.1 binary, the   new `speeds251` group is 4
  of 4 identical (`/api/model` on the bundled catalog, and `/api/model` and `/api/provider`   on a mock models.dev
  catalog, each under flags off, `model_promotions`, `model_speeds` named, `all` and `all` with   `model_speeds`
  named, `machines` off throughout; a project config edited while running through speeds on,   promotions instead and
  both off, with each change's `*.updated` events; a Chat Completions speed sending   `service_tier: "priority"` and a
  Messages speed sending `speed: "fast"` through the mock provider, each message   costed at its tier's price), and
  `catalog251` stays 2 of 2. The first run differed only in the flag change's extra
  `provider.updated`/`model.updated` pair (fixed). Left: nothing.
- **S13** (done): MCP Apps follow 2.5.1 behind the ordinary flag `mcp_apps` (`all` turns it on; it is in the flag
  route's `ui` list), read once when a Location's MCP service starts, as 2.5.1's layers read it. With it on, the
  client declares `io.modelcontextprotocol/ui` (`mimeTypes: ["text/html;profile=mcp-app"]`) in both eras' handshakes,
  and the pool key carries `apps` next to `skills`, so Locations that differ in the flag never share a connection. A
  tool whose `_meta.ui.visibility` leaves out `model` is not offered to the model, directly or in Code Mode's catalog.
  A tool naming a `ui://` view in `_meta.ui.resourceUri` (or the deprecated `_meta["ui/resourceUri"]`) records
  `metadata.mcpApp` on its results: server, view, the text, link and text-resource blocks as the server sent them (an
  image or blob goes only to the model), the structured content and the result's `_meta`, with no `tool`. Code Mode
  rows carry it within the rows' budget, and the model's copy never does. Call results keep the server's blocks and
  `_meta` for this. `experimental.mcp.app.resource` reads a `ui://` view without asking and asks
  `opencode_read_mcp_resource` (`server:uri`, saved as `server:*`) for any other resource. `experimental.mcp.app.call`
  runs only tools the app may call and asks the tool's own permission with `{input, app: true}`. Refusals, declines
  and corrections are 403s with 2.5.1's texts. An unknown server on a read is a 404 (after the ask when there is one),
  a missing session a 404 once the request would ask, and a failed call a result with `isError` and the error's text.
  The routes evaluate the ask against the request Location's agents. With the flag off nothing changes and S0's 403s
  stay. Tests: `crates/oc-backend/tests/mcp_apps.rs` ports `app.test.ts`'s six tests and `mcp-route.test.ts`'s refusal
  end to end (runner, mock provider, a stand-in MCP server offering an app tool, an app-only tool and the view) and
  adds a deny rule, a failing call, unknown servers and missing sessions; plus unit tests for `appView`, the result's
  blocks and `_meta`, and the pool key with `apps`. The workspace suite passes (4,618; 14 ignored; three load-timing
  tests failed in the full run and pass alone). Side by side with the 2.5.1 binary, the new `mcpapps251` group is 9 of
  9 identical: the declared extension, the tools the model is offered, `mcpApp` on direct results and Code Mode rows,
  both routes with every ask, refusal and error, the flag off, the flag from config, and pooling across two Locations
  with the flag on, off and differing. `mcp251`, `foundation251`, `codemode251`, `mcp243`, `mcp245`, `optmcp245` and
  `clientmcp231` stay identical. Left: nothing.
- **S17** (done): the Code Mode REPL host as 2.5.1 runs it, opt-in through `codemode_repl` (which `all` turns on).
  After each cell the REPL counts the cell and calls `trim()` with its defaults (a group no cell used in the latest
  cell, estimated at 16 KiB or more, goes to the blob store), and a runtime swap trims everything first; this replaces
  the five-cells / 512 KiB rule. The saved row's blob refs come from `save_snapshot`'s `store_keys`, so a redeclared
  binding's blob is no longer pruned. A cell that fails to parse (`ParseError`, no logs, no tool calls) saves nothing;
  a failed save keeps the REPL dirty with its pending messages for the next idle cell; a blob SQLite fails to read
  keeps the saved rows, and a restore or swap that needs it fails the cell. A warm interpreter of the same mode that
  never ran a cell and holds no bindings counts as empty and gets the empty-REPL notice. A fork onto a session drops
  the target's state first and does nothing onto itself. A cell's release runs to its end in its own task. The
  session's background request marks the REPL runs it moves, and a staged revert cancels those plus running background
  Code Mode jobs that are live REPL runs of the session; other script jobs keep running (#69185). Resume by replay had
  three races, all fixed: a saved cell's REPL session is forgotten before the run stops (as upstream detaches a
  suspended interpreter), so the old server can no longer commit over the saved base; a saved run's own end is never
  its result; and a resumed call is settled as still running before its notice can be delivered. Saved runs keep the
  crate version in their fingerprint, as 2.5.1 keeps `app.version`. Tests: upstream's repl.test cases (parse error,
  runtime SyntaxError, blob read error, failed save and its retry with stale refs, the fork that drops old refs,
  starting empty over a released row, a redeclared unloaded binding surviving its pruned blob, the warm-empty
  session), job.test's closed-worker notice, the agents end-to-end reminder-turn failure, session-revert.test's REPL
  jobs case, and a journal round trip keeping row metadata. `codemode_resume` passed 48 of 48 under load (2 and 4
  failures in 30 before the fix). The workspace suite passes (4,591 passed, 14 ignored; `account_models` and an
  `oc-tunnel` renewal test failed once in the full run and pass alone). Side by side with the 2.5.1 binary, the new
  `repl251` group is 2 of 2 identical (a 100 KB binding unloaded after an idle cell, read back and redeclared while
  unloaded; a parse error leaving the saved row as it was), `repl246` is now 3 of 3, `fcm231_all_flags` differs only
  in the already-listed `job.updated` ordering, and `codemode230/231/246/251`, `cma245`, `cma246`, `fcm231`, `fcm245`,
  `fcm246` and `resume246` are as before. Left: nothing.
- **S18** (done): the `machines` HTTP parts and the `artifacts` follow-ups follow 2.5.1. A `kill` the worker refuses
  makes the driver attach again from what it delivered, so a lost exit arrives on the same connection (#69021). The
  shell tool no longer stats a paired machine's working directory before starting a command there; the worker checks
  it as it starts. Only a start that failed for another reason than an offline machine or a lost answer is followed by
  a stat, which reports "Working directory does not exist on <machine>: …" or "…is not a directory: …" (#69227). A
  copy or move from a machine reads ahead: the first read alone, then three at once within 3 MiB, so at most 1 MiB
  each, each read capped at the transfer's chunk size as it is made. The destination gets a write and then appends of
  at most 1 MiB, and copies from this server still read one chunk at a time. Wire bytes decode as
  `Uint8Array.fromBase64` reads them (whitespace skipped, padding optional, unused trailing bits ignored), and
  malformed base64 is still refused. With `artifacts` on, a provider that can't read an unpinned artifact back says it
  "couldn't confirm" it there, and the `artifact_publish` prompt reads `Publish "<title>" to <destination>
  (<visibility>)` with `↑` and no lines, in the session dock and in mini (#69153). Relay read gates, carrier framing
  and the Cloudflare/Vercel retries stay excluded. Tests: machine.test's refused kill on the scripted worker;
  machine-path's happy path with no stat and a non-directory or missing directory reported after the start fails, and
  tool-machine's chunking, all through the loopback stand-in worker, which now checks a start's cwd and records what
  it receives; read-ahead's three reads in flight and its per-read cap; machine-frames' base64 round trip, with Bun
  1.4.4's answers for 24 loose and malformed inputs; the artifact wording on update and delete; the publish title in
  both TUI presentations. The workspace suite passes (4,627; 14 ignored; a catalog load-timing test failed and the
  `upstream_replay` binary crashed under load in the full run, and both pass alone). Side by side with the 2.5.1
  binary, the new `artifact251` group is 2 of 2 identical: the "couldn't confirm" refusals and `mini --prompt`'s
  publish prompt with its panel. The first run differed only in the panel: with no lines and no diff, mini was one gap
  row short before "No diff provided" (fixed). `artifact246` is 5 of 5 identical against 2.5.1. The session dock's
  title is checked against upstream's `permission.test`, and the `machines` work against upstream's code and tests,
  since the harness refuses `machines`. Left: nothing.
- **S14** (done): the opt-in `identities` (#68709, #69406). A config defines OpenID Connect and command identities
  under `identities`; a provider or remote MCP server names one in `identity`, and header values reference one as
  `{identity:<id>}`; all of it only while the flag is on. `oc_core::identity` is the Location's identity service. An
  `oidc` identity signs in once: discovery, PKCE, a loopback listener, the `redirect_uri` checks, no `resource`,
  `access_type=offline` for Google. Its credential is stored under `identity:<id>`, bound to issuer and client. It
  renews 30 s before expiry (by the JWT's `exp`, or hourly when there is no lifetime). It keeps the ID token while
  valid, and a refused refresh invalidates only that version. A `command` identity's token is kept until 30 s before
  its `expires_at`, or for 5 minutes without one. The command has a 60 s timeout and a 1 MiB output cap. The
  `opencode.config.identity` built-in plugin puts "Sign in with <name>" first under every provider that names the
  identity, with no entry for the identity and no key method for the provider. Integrations list a shared sign-in's
  credentials under each integration that offers it, with `experimental.identity` and `needs_auth` for a refused or
  foreign one. Signing in again replaces it, and removing it signs everyone out. Model resolution reads the token on
  every resolve and sends it as the bearer, or only in a header that references it, never the configured key. Failures
  are `provider.auth` with the identity's message, and `generate` reports "Generation credentials are unavailable".
  Native packages get no key; AI SDK packages get `IDENTITY_KEY`, which the plugin host's transport swaps for the
  bearer header (host bundle rebuilt). An MCP server with an identity sends its token and registers the identity's
  sign-in only for an OIDC identity. It keeps no saved listing and is never pooled. A sign-in or sign-out reconnects
  every server using it, and turning the flag off or on switches the server's sign-in. The TUI account dialog offers
  no other account or rename for an identity sign-in and says "Signed out of <identity> everywhere". Bedrock and
  Vertex keep their own request signing under an identity (an ocd adaptation). Tests port `identity.test.ts` (15
  cases, plus a flag-toggle case), `mcp/identity.test.ts` (7), the 5 identity cases of `model-resolver.test.ts` (the
  AI SDK one against the Bun sidecar) and the two dialog cases, all against stand-ins on 127.0.0.1. The workspace
  suite passes (`codemode_225`'s timing test failed under load and passes alone). Side by side with the 2.5.1 binary,
  the new `identities251` group is 4 of 4 identical (a command identity on providers and in headers, an OIDC sign-in
  through a provider, MCP servers with identities including a sign-in through the server's integration, the flag off).
  With `PARITY_FLAGS=identities` (a new harness option), `plugin_inventory`, `plugin_live_changes` and
  `readonly_server` differ only in `opencode.provider.litellm` (S15). Left: the litellm sign-in (S15); Windows
  command-identity tests use `.cmd` scripts and haven't run on Windows here.
- **S15** (done): the opt-in `litellm` flag (#68347). `opencode.provider.litellm` now sits between Kilo and LLM
  Gateway in the built-in list, which is always listed, and `POST_START` moved to 87 so `opencode.warming` stays the
  last `pre` plugin. While the flag is on, /connect offers LiteLLM with "Sign in with LiteLLM", "LiteLLM API key" and
  the `LITELLM_API_KEY`/`LITELLM_PROXY_API_KEY` env method. Both ask for the proxy URL unless config
  `settings.baseURL` or `LITELLM_BASE_URL`/`LITELLM_PROXY_URL` names it, and toggling the flag swaps config's key
  method with the plugin's. The sign-in follows the `/.well-known/litellm-cli-auth` contract (v1, same origin, S256):
  client registration, PKCE on a 127.0.0.1 listener with `resource`, posts that don't follow redirects, a "user ·
  team" label from `/team/info`, a refused renewal turning into `needs_auth` with LiteLLM's reason, and a
  refresh-token revoke on removal. Models come from `/v1/model/info`, falling back to `/v1/models`, grouped by
  deployment with the smallest limits, tools/image/pdf, prices per million, reasoning variants and the Messages API
  cache format. Discovery runs in the background, refreshes every 10 minutes and on a credential switch, keeps the
  last list on failure, and authenticates as chat does (identity, headers, env key, `apiKey`, connection). Tests port
  `provider-litellm.test.ts` (9, plus an env-variable binary) against a loopback stand-in proxy with the LiteLLM
  1.112.1 capture. The workspace suite passes (4,692 passed, 14 ignored, nothing rerun). Side by side with the 2.5.1
  binary, the new `litellm251` group is 4 of 4 identical (the flag off, an env key, a key through /connect, and the
  proxy sign-in with its registration, code exchange, label, catalog, a prompt with the issued key and the revoke on
  removal), and `plugin_inventory`, `plugin_live_changes` and `readonly_server` are identical with
  `PARITY_FLAGS=litellm`, with `identities,litellm` and with no flags. Left: nothing.
- **S19** (done): ocd reports 2.5.1 (`--version`, the service registration, the User-Agent, and `ocd-2.5.1` as the
  models.dev cache's version, so its `v7` rows are fenced from 2.5.1's own); the release workflows, the web UI build
  and `host.js` use the `v2.5.1` tag (2.5.1 still pins bun 1.4.4, in `packageManager`, which its `setup-bun` action
  reads for every release build). The plugin helper bundles 2.5.1's plugin package, which only adds three GUI icon
  names, and its schemas (a model's speed and promotion, the identities on providers and remote MCP servers, resource
  parts' `_meta`); the tool runtime's one import of core's own modules is still `permission.js`, so the shim stays,
  and S14's identity transport is kept. `host.js` is 2.6 MiB (2,769,723 bytes, sha256 `017372f1…40daee92`) and the
  same on three rebuilds. The web UI is built from v2.5.1 with the release's version, and ocd serves the same pages as
  the 2.5.1 binary (`errors_not_found`). Side by side with the 2.5.1 binary, a release build of ocd, every group (502
  scenarios, `machines` forced off), two shards and then every difference rerun alone: **476 of 502 identical**, and
  nothing ocd had to follow (`console_artifacts` and `cli_inventory` differed only in the loaded shard run). Left, 26,
  recorded in [PARITY.md](PARITY.md): the order of a foreground job's `experimental.job.updated` against the step's
  usage update (13, as with 2.4.6); `seq` numbers one lower after a planned restart
  (`fcm246_restart_foreground_script` and three `resume246` scenarios); the completion order of parallel tool results
  (two `media246` scenarios); the unawaited `llm()` of `cma245_script_end`; timing (`stop_retry_exhausted`,
  `stop_shell_keeps_output`, and `fcm246_restart_background_script`, whose interrupted notice the release build posts
  before the harness listens, identical with a debug build); tied fuzzy matches (`readonly_fs`); the renames
  (`cli_help`); and the random push key (`push243_devices`). The batches' open items: `local_config_reload`'s extra
  `integration.updated` (S2) and `mcp227_slow_server_misses_the_first_step`'s slow server read `connected` (S6) are
  identical in five runs each, so both were timing under load with a debug build; the MCP startup test
  (`model_calls_wait_two_seconds_for_servers_still_connecting`) starts its clock before `set_servers`, as the two
  seconds run from the servers' start; the `upstream_replay` crash (S18) didn't come back in 42 copies run six at a
  time next to the side-by-side shards, its deepest recursion takes about 66 MB of the interpreter thread's 1 GiB
  stack and oc-codemode has no unsafe code but its libm calls, so no cause was found, but the runs showed its 20 s
  guard timing out a 2,000,000-step loop under load (18 of 18), now 120 s (24 of 24 pass). The other tests known to
  fail under load (`codemode_225`'s throttle, the TUI frame cost, `local_providers`, `goal_plugin`, oc-backend's
  `plugins`) passed in this batch's suite run and are left as they are, since none has a fix that keeps what it checks
  without loosening it. Fenced workspace suite: 4,692 passed, 14 ignored, none failed.

## Left after the catch-up

- **Not ported (decided):** `rich_media` (the media viewer keys of #69107 and #69212, and the video half of prompt
  media; prompt images are ported); upstream's own Rust client (`packages/cli-rs`), which isn't the `opencode` of a
  release.
- **Opt-in, ported differently:** Code Mode resume replays a script from its journal instead of restoring an
  interpreter snapshot (S16 of 2.4.6, with the refusals listed in
  [UPGRADE-2.4.6.md](UPGRADE-2.4.6.md#left-after-the-catch-up)), so psychoscript's snapshot format 5 and the REPL
  suspend changes don't apply; the REPL keeps ocd's own saved format (`ocd-codemode session-2`).
- **Opt-in in a release build, left from 2.4.5:** Code Mode's `Bun` file and glob API and image or video references on
  a machine path, video-generate's chunked machine input (#68810), the shell's `retain`/`release` around a durable
  call, and the compaction collect step for `agent()` marker children. `opencode_api` is never on in a release build.
- **Excluded:** iroh relays (`machine_relays`, relay throttling, invite relay URLs, 2.5.1's relay read gates #69227)
  and peer links between machines, workerd's resumable link state, worker pull mode and self-update, the S3,
  Cloudflare and Vercel artifact publishers (and 2.5.1's retries for the last two, #69154), OpenTunnel's public relay,
  real push relays, and workspace provider alarms.
- **Not compared side by side:** machines (2.5.1 runs them only with `machines` on, which the machines rule forbids
  outside tests; the ported tests stand in), sending push notifications (a local mock relay stands in), the Google AI
  plan's code exchange, refresh and revoke (2.5.1's token and revoke URLs are fixed; a mock Google stands in), a
  `COPILOT_GITHUB_TOKEN` connection (its account lookup needs api.github.com), managed config from the machine on
  Windows and macOS (tests stand in), and the TUI changes (compared in a pty instead).
- **Small known differences:** a chat model whose package is a speech or transcription entry point fails as "not
  installed" (S3); a reverted session is read again with a 100-message page where 2.5.1 asks for 20 (S9); on Windows
  only `cmd.exe` is killed when a `.cmd`-launched MCP server closes, upstream's Microsoft Store app-alias lookup isn't
  ported, and a bare name found nowhere fails as not found instead of `cmd.exe`'s message (S10); when a sibling's
  failure stops full Code Mode shells, 2.5.1 publishes their jobs as cancelled from its durable `cancel` phase, which
  ocd's journal has no counterpart for (S8); and, from 2.4.6, the Code Mode number formats of `es-AR`, `es-419`,
  `ar-EG`, `hi-IN` and `tr-TR`, upstream's lazy read of an iterator's `next`, three of upstream's `parity.test.ts`
  entries skipped in the replay, an `llm()` call a script returns before awaiting is never sent, the order of
  description matches in slash autocomplete, the unreachable-host wording of `--server`, and the event-order and
  timing differences in [PARITY.md](PARITY.md).
