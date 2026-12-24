# Catching up with opencode 2.6.4

[← Compatibility](COMPATIBILITY.md)

Status: in progress: started 2026-12-20. ocd tracks opencode 2.5.1 ([UPGRADE-2.5.1.md](UPGRADE-2.5.1.md)),
released as v0.5.7 and v0.5.8. Upstream released 2.6.0 (commit `9399e28`), 2.6.1 (`a16cfc2`) and 2.6.3 (`af61279`)
on Dec 17 and 2.6.4 (`a448ad5`) on Dec 18; there is no 2.6.2. The target is 2.6.4. 628 commits, leaving out merges
and `packages/desktop` (its imported history); the trees were compared tag to tag.

How it was planned: seven read-only reviews of the tree diff `v2.5.1..v2.6.4`: structure (what a release ships, the
web UI, the plugin helper, the foundation counts), core, Code Mode, the Code Mode language (psychoscript 0.16.0 →
0.20.0), providers and MCP, the server and the rest, and the TUI and CLI. Items two or three reviews found are
counted once (see "Counting notes"). As before, the opt-in features are ported in the same catch-up, each off unless
its flag is on, as in a release build; `rich_media` stays out (decided 2026-12-10). A 2.6.4 release still ships the
TypeScript `opencode` (bun 1.4.4, OpenTUI 0.9.18): `packages/cli-rs` is still a hand-started prerelease and the new
`packages/ai-rs` is published to crates.io only, so both stay out of scope. Anything that opens a non-HTTP path
(iroh, QUIC, peer links), talks to the workerd/Cloudflare machine link, posts to a real push relay or depends on a
public service is excluded whatever the flag.

Decided by the user (2026-12-19): the web UI is Rune Web built from the pinned tag *[A1]*; machines stay on
protocol 3 *[A2]* (`mux-v1` waits for a later catch-up); every opt-in feature is ported, each off unless its flag is
on, `codemode_wait` and `idle_compaction` (opt-in only) included *[A3]*. Also: speech and transcription are on in
every 2.6.4 build, so they are ported, with mock servers only in tests *[A4]*; voice stays unported and keeps
answering 500 *[A5]*.

## What changes upstream

- **Release and web UI**: `packages/app`, `gui-plugins`, `session-ui`, `lab` and `patchmark` are gone. `/` serves
  **Rune Web** (Rust → wasm32, built by `web.ps1` from `packages/desktop/apps/web`, packed by the unchanged
  `buildAppArchive`), every asset `no-cache` with a strong ETag and 304; about 11 MiB of brotli wasm; Rust 1.99.1.
  The `beta` channel is retired.
- **Database**: 3 migrations (75 → 78), run whatever the flags: `session_media_blobs` (`blob_ref_v2`, 3 indexes),
  `automation_timeout` (`automation.timeout`), `session_asset` (imperative: drops a draft table, then 21 columns and 3
  indexes). Edited in place: `loose_psylocke` keeps V1 `/api/session` rows in `migration_v1_api_message` for the V1
  import; `blob_catalog` tolerates a throwing `readdir`.
- **API**: 212 → 217 operations, 612 → 633 schemas. New: `experimental.generate.speech` and `.transcription` (no
  flag), `experimental.automation.update` (PATCH), `experimental.location.scratch` (403 while `no_project` is off),
  `experimental.session.asset` (503 while `session_asset` is off). Changed: `event.subscribe`, `blob.remove` (+409),
  `job.cancel` (`quiet`), `plugin.gui` (a manifest), `session.generate` (`files`, `skills`). Events 107 → 110:
  `session.asset.added/updated/removed` (ephemeral). `credentialID` on assistant, step and compaction data.
- **Flags**: 22 → 29. Added: `session_asset`, `subagent_join`, `codemode_shell_timeout`, `portkey`, `bifrost`,
  `identity_status`, `no_project`, `sidebar_multi_select` (ordinary: on with `all`), `codemode_wait` and
  `idle_compaction` (opt-in only). **Removed with their features on in a release**: `litellm`, `identities`,
  `mcp_skills` (ocd's 2.5.1 S14 and S15 become default-on); `kong` and gateway discovery came and went, so they are
  on too. `ui` adds `sidebar_multi_select` and `no_project`; `localOnly` is unchanged.
- **Catalog**: models.dev KV `models-dev:v9:catalog` (2.6.4 frees `""` and `v2:`…`v8:` at boot, ocd's `v7` row
  included); subscriptions with modalities, `experimental.defaultVariant`, a `speech` type, `Model.realtime`.
- **Code Mode language**: every Code Mode program is parsed as TypeScript (annotations erased; `enum`, decorators and
  the like fail as `UnsupportedSyntax`); eleven typed array kinds; ArrayBuffers cross extensions as ArrayBuffers;
  syntax errors gain a code frame and V8-style token names; REPL sessions get a real `globalThis`. Every 2.5.1 REPL
  row is reset (new build id). The largest language step since the bytecode VM.
- **Everything else** is in the batch scopes below. What every recorded request sees: the execute description and
  catalog (all Code Mode requests), two new tools in every local session (`opencode.session.create/.prompt`), the
  shell environment, truncation markers and the last-step prompt.

## Batches

On by default:

| Batch | Scope | Days |
|---|---|---|
| S0 | Foundation: flag registry (10 added, `litellm`/`identities`/`mcp_skills` removed with their gates in oc-config, runner, models, identity and MCP, the `ui`/opt-in-only lists), migrations 76–78 and the two edited ones, `schema.sql`, OpenAPI 217/633 and the 3 events, models.dev KV v9 (freeing `v2:`…`v8:`); this plan committed as docs/UPGRADE-2.6.4.md | 1.3 |
| S1 | Tools and shell (oc-tools): head-and-tail truncation, non-interactive shell env and 10-minute cap, the last step keeping its tools, tool texts, `Job.Progress`, video and `image_generate` changes | 4.1 |
| S2 | Automations: `Automation.update` (tool, PATCH route, re-authorizing), timeouts and the column, a fiber per automation, pause and wake notices, the tool view | 3.95 |
| S3 | Session and runner: `/goal` lock and stored reminders (`experimental.step`), `opencode.session.create/.prompt`, depth 2 and explore, permission cancel on close, `wake_on_restart`, `latestSequence`, snapshot guards, warming | 4.95 |
| S4 | Config, instructions and project: temp dir and question texts, V1 message restore, managed config from the registry, nested worktree plugins, Console config keys, project icons, watchers | 4.45 |
| S5 | AI wire (oc-ai): GPT-5 defaults, `tool_choice`, `detail`, reasoning deltas, OpenRouter, `systemUpdates`, caching, provider fixes, TTL pricing, settings mapping, retry policy; credential-bound replay (both halves) | 3.25 |
| S6 | Media: audio input on Responses, Chat, Mistral and Meta; media job fixes; Interactions images, DeepInfra, Muse Video 2, xAI video progress and cancel (after S1, S5) | 3.85 |
| S7 | Speech and transcription *[A4]*: the protocols (7 speech, 5 transcription providers), the two routes, core `Generate.speech/.transcription`, the plugin context; mock servers only; COMPATIBILITY's row retired (after S6, S8, S15) | 6.2 |
| S8 | Catalog and provider plugins: v9 shape (subscriptions, `defaultVariant`, `speech`, `realtime`), compiled snapshot, registry aliases; context caps, Persistent mode, Copilot image models, Zen/Go, Perplexity, Google notice, Azure | 5.4 |
| S9 | Gateways and identities, now default-on: discovery for any provider, LiteLLM on it, Kong, identity fixes (after S8) | 5.75 |
| S10 | MCP fixes, the local agent CLI (quota body, no 2048 cut, windows, family); provider parity and the AI corpus re-recorded (after S5–S9) | 2.35 |
| S11 | Language: syntax-error frames and token names; TypeScript erasure (`typescript` option, parser save/restore, scan), its ESTree corpus | 7.5 |
| S12 | Language: typed arrays (11 kinds, Float16), boundaries, `arrayBuffers: "preserve"` and `fetch` bodies; language corpora re-recorded as `language-2.6.4/`, `psychoscript-0.20.0.json` (after S11) | 6.1 |
| S13 | Code Mode surface: `sessionID` and the alias removal, catalog blocks and legacy decode, the unlisted resolver, the ran-calls list, "Expected input:", MCP structured errors; Code Mode corpora re-recorded last (after S12) | 6.8 |
| S14 | Web UI and pairing *[A1]*: Rune Web build script and CI job, `webui.rs` serving rules, browser check, cookie-free pairing. | 3.1 |
| S15 | Server, PTY and plugins: ETags, SSE gzip, keep-alive, persistent PTY changes, pty 0.6.1, `job.cancel quiet`, `session.generate` files/skills, error mappings, GUI manifests (helper and `plugin.gui`), helper rebuilt, push, merman | 4.25 |
| S16 | TUI: `--continue`, storage key, shared stash, global pins, cache telemetry, Jobs tab, execute summaries, timeline, background hint, nested references, skill detail, keybinds, paste chip, OSC 7501 | 5.2 |
| S17 | Sign-in, Go and CLI: Claude Agent under Anthropic, OAuth notice, retry and cancel, discovery wait, identity send, Go notices and reset removal; Windows port owner, `plugin add` replace, CLI config, stop wait, `run`, `stats` (after S8, S9) | 3.65 |

Opt-in (each off unless its flag is on, as in a release) *[A3]*:

| Batch | Scope | Days |
|---|---|---|
| S18 | `subagent_join`, core: persistent shells, held reports across idle turns, cancel and restart; `run` ignoring and quiet-cancelling persistent shells (after S1, S3) | 4.15 |
| S19 | `subagent_join`, Code Mode: `agent()` and workers join owned work, cursors, replies, restart; the agents e2e port (after S18, S22) | 4.25 |
| S20 | Core opt-ins: `media_blob` on `blob_v2` (reads upstream's refs), `no_project` (scratch route and projects), `idle_compaction`, `console_watches`, `machines` home key check | 4.5 |
| S21 | `session_asset`: the indexer, media type detection, list route, the 3 events, revert (after S20) | 5.5 |
| S22 | `full_codemode` follow-ups (background texts, file results, resume across updates, batching line, Bun ArrayBuffer), `codemode_shell_timeout`, `codemode_agents` interrupt (after S13) | 3.2 |
| S23 | Code Mode REPL: engine `globalThis`, TS cells, typed arrays in snapshots, grouped loads with deadline, `session-3`; host drops the seed and warm-empty notice, checked blob reads, load races; `repl-0.20.0.json` (after S11–S13) | 6.85 |
| S24 | `codemode_wait`: the `wait` tool, `Job.collect`/`deliver`, wait-aware texts, tool-wait tests (after S1, S6, S22) | 5 |
| S25 | `portkey`, `bifrost`, `identity_status` (server and TUI) (after S9) | 3.2 |
| S26 | TUI experiments: `compaction_fold`, `terminal-results` (after S16) | 1.6 |

Last: S28, the release batch: version 2.6.4 and `UPSTREAM_COMMIT` `a448ad5` in both workflows, Rust 1.99.1 for the
web job *[A1]*, the web UI and plugin helper rebuilt from v2.6.4, side-by-side checks, docs (COMPATIBILITY's
speech, identity and LiteLLM rows, README). 2.5 days.

About 82 days on by default, 38.25 opt-in and 2.5 for the release: about 123 in all.

Order: S0 first. Then six lanes side by side, which touch different crates: core S1–S4 (S2 after S0's migration 77);
providers S5 → S6, S8 → S9, then S7 (after S6, S8 and S15's helper) and S10 last of the lane; the language S11 → S12;
Code Mode S13 alongside, its corpus re-recorded after S12; server S14 and S15; TUI S16, then S17 after S8 and S9.
Opt-in: S18 after S1 and S3, S19 after S18 and S22; S20 after S0, S21 after S20; S22 after S13; S23 after S11–S13;
S24 after S1, S6 and S22; S25 after S9; S26 after S16. Then S28.

Removals (things ocd ported that 2.6.x reverses):
- The warm-empty REPL notice (S17 of 2.5.1), the seeded `const globalThis = {}` (an old one is adopted) and 2.5.1's
  REPL rows (build id `session-2` → `session-3`) (S23).
- The crate version in the Code Mode run fingerprint, now a format tag plus the build id (S22).
- The `opencode:///api/session/current` alias and the ≤ 2048-character execute description test (S13); the local
  agent CLI's 2048-character tool description cut (S10).
- "Other calls completed: N…" (S13); the `<background-result>` wording (S22).
- Pairing cookies (`opencode_session`): neither issued nor accepted, a remote cookie is 401 (S14; kept under B).
- The `litellm`, `identities` and `mcp_skills` flags and gates (S0) and their opt-in wording in the docs (S28).
- The last step's `toolChoice: "none"` and `max-steps` prompt, `TERM=xterm-256color` for pipe shells, the
  "[showing lines 1-N …]" marker (S1); the 30 s automation code cap (S2); depth 1 and general's `subagent` deny (S3).
- GPT-5's default `include` (S5); ocd's `models-dev:v7` key (S0); immutable web asset caching (S14); `.cjs` GUI
  bundles and the "bundle" text of `plugin.gui` (S15); the free-tier reset time (S17); the `"dummy"` route (S16).
- Language: TS annotations as a ParseError, the refusal of non-byte host typed arrays, acorn's bare "Unexpected
  token" (S11, S12; the older upstream corpora still replay as JS through normalizers).

Left out:
- `rich_media`: nothing to skip in 2.6.x (the media viewer and PiP only change an import).
- Excluded: the iroh relay paths (relayed mux budgets, `gateRead`/`gateWrite`, the machine-link binding the CLI
  embeds), the workerd/Cloudflare machine link (`WORKERD_BUDGETS`, hibernating mux state), a hosted or proxied web UI
  (option C), real push relays and public services.
- Machines protocol 4 (`mux-v1`) *[A2]*: framing, control and dynamic channels, credits, GOAWAY, bulk file channels,
  `machine.copy` streaming (about 4.5 days). ocd stays on protocol 3: a protocol-4 worker is refused, and
  `hello-refused` keeps `maxProtocol: 3`. No worker in upstream's repo speaks 4 yet.
- Voice *[A5]*: 2.6.x widens the gap (custom and Console realtime providers, #69771; discovery by location, #70499);
  the voice routes keep answering 500. About 2 days plus the AI realtime engines if wanted later.
- Not applicable: `packages/cli-rs` and `packages/ai-rs` (not shipped), the Rune desktop app and the GUI plugin SDK,
  psychoscript engine internals (warm-up, compile cache, codec, `checkMemory`), library-only AI features (async
  tools, `video_read`, Bedrock audio and video, embeddings), #69965, the install script's CPU check.
- Kept on purpose: Code Mode resume by replay (2.6.4's format tag applies in spirit only, S22); replay must parse in
  TS mode, and journals from v0.5.7 hold JS that parses the same almost always.
- Not costed, an existing gap: the working-directory menu (Copy path / Reveal folder / Move session), about 0.25.

Side-by-side notes: `all` now also turns on `subagent_join`, `codemode_shell_timeout`, `session_asset`, `no_project`,
`portkey`, `bifrost` and `identity_status`; `codemode_wait` and `idle_compaction` have to be named; `machines` stays
forced off. The web parity group becomes asset and header checks *[A1]*.

## Counting notes

Raw report totals, default-on / opt-in: structure 4.9 / 0, core 19.6 / 11.05, Code Mode 7.4 / 15.8, language
13.5 / 4.35, providers 24.35 / 3.15, server 9.7 / 10.85, TUI and CLI 9.15 / 1.8: **88.6 / 47.0**.

Default-on, counted once (−5.2):
- Foundation: structure's 1.0 covers core's registry (0.3) and migrations (0.4): −0.7. The gate removal (providers,
  0.2) moves into S0.
- models.dev v9 key: structure's 0.1 in S0, out of providers' catalog row: −0.1.
- Speech and transcription: providers' protocols 3.5 + server's routes and glue 2.9, less the `speech` model type and
  shared mock fixtures counted in both: −0.2 (S7 = 6.2).
- Typed arrays and ArrayBuffers: Code Mode's host row (#70511, 0.5) is in the language's boundaries and `preserve`
  rows, keeping 0.1 for `fetch` bodies: −0.4. TypeScript on compile and scan (#70955, 0.1) is in the language's
  plumbing: −0.1.
- Rune Web handler: TUI/CLI's 0.4 is in structure's option A: −0.4.
- Credential-scoped replay: core's 0.75 and providers' 0.6 are the same change; 0.75 kept: −0.6.
- Smaller pairs, one copy kept: MCP structured errors (providers') −0.1; identity fixes (core's) −0.5;
  `session.generate` files and skills (core's) −0.4; the helper rebuild (server's) −0.5 and `plugin.gui` text −0.05;
  nested worktree plugins (server's; core's config row has it) −0.4; `plugin add` (TUI/CLI's) −0.3; Windows port
  owner (TUI/CLI's) −0.35; service stop wait (server's) −0.1.

Then the reviewers' release rows (structure 0.5, server 0.75: the same pins) leave default-on (−1.25) for S28, which
is costed at 2.5 (0.75 pins, 0.25 rebuilt archives, 1.0 side by side, 0.5 docs). Default-on: 88.6 − 5.2 − 1.25 =
**82.15** with option A. S14 under A is structure's 2.75 + server's pairing 0.35 = 3.1; under B 0.5 + 0 (cookies
kept) = 0.5, so 79.55; under D 0.25 + 0.35 = 0.6, so 79.65.

Opt-in, counted once (−4.25):
- Session asset indexer: server's 5.5 (indexer, media, route, tests) kept, core's 2.5: −2.5.
- `no_project`: server's 0.8 includes the scratch projects, core's 0.5: −0.5.
- `identity_status`: providers' 0.4 kept, core's 0.4: −0.4 (TUI's 0.05 is its own).
- Bun `arrayBuffer()`: Code Mode's 0.25 kept, the language's: −0.25. REPL build id bump: in Code Mode's host row, the
  language's 0.1: −0.1. (The host-side `globalThis`, 0.75, and the engine's, 1.5, are different halves.)
- Explore's `execute` with full Code Mode (#69846 #69849): in core's default-on depth row, Code Mode's 0.25: −0.25.
- `subagent_join`: core (4.0), Code Mode (4.5) and TUI/CLI (0.15) cost different parts; restart recovery of held rows
  and join scripts appears in both core and Code Mode: −0.25.
- `codemode_shell_timeout` (1.1, #69797) is Code Mode's only; core's shell row has the foreground cap: no overlap.

Opt-in: 47.0 − 4.25 = 42.75, of which `mux-v1` 4.5 is left out (the machines home key check, 0.05, stays in S20): **38.25**
without protocol 4.

Batch sums check: S0–S17 = 82.15; S18–S26 = 38.25; S28 = 2.5; `mux-v1` (left out) 4.5. Not costed by any review: decoding the
extended `GoRefusal` in oc-core that S17's Go notices need (about 0.25, inside S17's figure for now).

## Checks

- **S0** (done): the flag registry follows 2.6.4 in its order and words (29 flags): `session_asset`,
  `subagent_join`, `codemode_shell_timeout`, `portkey`, `bifrost`, `identity_status`, `no_project` and
  `sidebar_multi_select` added (on with `all`), `codemode_wait` and `idle_compaction` added as opt-in only like `todo`,
  and `litellm`, `identities` and `mcp_skills` removed with their gates in oc-config, the runner, the model resolver,
  the identity service and MCP. **So LiteLLM (2.5.1's S15), identities (S14) and MCP server skills are on in every
  build**: a provider or remote MCP server naming an identity always sends its token, `{identity:<id>}` headers are
  always filled, LiteLLM is offered in /connect with or without config, and MCP servers' skills are listed. The flag
  route's `ui` list adds `sidebar_multi_select` and `no_project`. The config accepts the ten new keys (a non-boolean is
  reported and dropped), keeps the deprecated `session_tools` and drops the three removed keys like any unknown one, as
  2.6.4 does; nothing reads the new flags yet. Migrations 76–78 (`session_media_blobs`: `blob_ref_v2` and three
  indexes; `automation_timeout`; `session_asset`, which drops a draft's table and puts `automation.timeout` back if
  the second draft removed it) run whatever the flags. `loose_psylocke` now keeps V1 `/api/session` rows in
  `migration_v1_api_message`, and the V1 import puts them back (the "V1 message restore" of S4, small enough to port
  here). `schema.sql` is 2.6.4's, and the schema fixture is the dump of the 2.1.4 database the 2.6.4 binary migrated
  (a fresh one dumps the same). The OpenAPI document is 2.6.4's (217 operations, 633 schemas) and `generated.rs` is
  regenerated from it: `gen.py` learnt the speech route's streamed audio, and a single bad value of a "one or several"
  query (`SessionAsset.Type`, `Model.Type`) is reported against both members of the union, as 2.6.4 does.
  `session.asset.added/updated/removed` are public event types (110). `credentialID` is on assistant, step and
  compaction data (set by S5), and jobs carry no `progress` (S1) or `persistent` (S18) yet. `experimental.session.asset`
  answers 2.6.4's 503 ("Session assets are off. Turn on the session_asset flag.", read from the server's base
  configuration as 2.6.4 does) and `experimental.location.scratch` its 403 ("No project is disabled") after the
  request's location resolves. `experimental.generate.speech`, `.generate.transcription` (S7) and
  `experimental.automation.update` (S2) answer as any operation not yet ported (500), as do the asset and scratch
  routes with their flags on (S21, S20). `job.cancel`'s `quiet` is decoded and not acted on (S15), `blob.remove`'s
  409 is S20's and `session.generate`'s `files` and `skills` are decoded and not used (S15); `plugin.gui` says
  "manifest" (its reading is S15's). The models.dev cache is `models-dev:v9:catalog[:<hash>]`, and the unversioned
  row and `v2:`…`v8:` (ocd's `v7` included) are freed at startup; the v9 shapes are S8's. Tests: the registry order,
  descriptions, `ui` and opt-in lists and resolution; the config keys of 2.6.4 and the removed ones; the identity,
  MCP identity and LiteLLM tests that turned a flag off now check that an old flag changes nothing; the migration
  counts, the 2.6.4 fixture, a 2.5.1 database getting the three migrations (columns, keys, cascades, the asset's blob
  set to null), upstream's three draft upgrades and V1 API history kept through the upgrade (fresh, resumed and
  overlapping, from `v1-migration.test.ts`); the v9 key and the freed rows; the flag route, the 503 and 403 routes
  with their checks, and the operation count. Workspace suite: 4,695 passed, 14 ignored and 1
  failed (2.4.3's flag route test, still expecting three flags; updated, it passes). Side by side: the new `foundation264` group is 5 of
  5 identical against the 2.6.4 binary (see PARITY.md); its first run differed only in the union message, fixed.
  Left for later: the catalog251 group still checks the `v7` row against 2.5.1 (it moves to 2.6.4 with S8), the
  bundled plugin helper still carries 2.5.1's "Requires the identities flag." texts (S15's rebuild), and every other
  group keeps the 2.5.1 reference until S28.
- **S11** (done): the language parses TypeScript as psychoscript 0.20.0 does (`compiler/typescript.js`, its acorn
  plugin, ported as `parser/typescript.rs`): **every Code Mode runtime runs TypeScript** (2.6.4's   `Language.make({
  typescript: true })`), and so do `CodeMode.compile` and the tool scans (`scanTools`, and   `scanProgram`, which
  automations read). Type-only syntax is erased before the program runs: annotations (variables,   parameters,
  returns, `catch` and `for` bindings), `interface`, `type`, `declare` and the other ambient forms   (`declare
  global`, `declare module "m"`, ambient enums), namespaces whose members are all types, `import type` and   type-only
  specifiers (an import of nothing else is dropped), `export type`, `export as namespace`, function and   method
  overload signatures, abstract and declared members, member modifiers in any order, index signatures, optional   and
  definite members, `this` parameters, `!`, `as`, `as const`, `satisfies`, type parameters and arguments,
  instantiation expressions and `f?.<T>(x)`. TypeScript with runtime meaning fails before the program runs as an
  `UnsupportedSyntax` diagnostic naming it, with no code frame: `enum`, namespaces with values, parameter properties,
  decorators, `import =`, `export =` and `<T>x`; an `import` or `export` below the top level is the parse error tsc
  gives. The parser backtracks as the plugin does, saving and restoring its whole state (tokenizer, context, labels,
  scopes and private names, and the function nodes it noted), remembering failed attempts by position, scanning each
  parenthesis run once to decide which can start a typed arrow, and following tsc on `c ? (a) : b => d`. A method's
  source text (`toString`) leaves its TypeScript modifiers out, and comments between them (`skipMethodModifiers`).
  **Parse errors change text**: acorn's bare "Unexpected token" names the token as V8 does (`Unexpected identifier
  'x'`,   `Unexpected token ':'`, `Unexpected number`, `Unexpected string`, `Unexpected template string`, `Unexpected
  end of   input`), and a `ParseError` ends with a Babel-style code frame (the line before, the line with 120 UTF-16
  units around   the column, a caret); "Exports aren't available" and an oversized BigInt literal get it too, and so
  does the input   block hint of automations and `execute`. The parser also takes acorn 8.16's parser changes
  (upstream's acorn since   2.5.1): `return` in a class static block, and `using` declarations bare in a `switch` case
  or a statement position,   or followed by `in`, `instanceof` or a `for` head's `of`; acorn 8.16's Unicode 17
  identifier tables and regular   expression script names are not ported. `CodeMode::with_typescript(false)` keeps
  plain JavaScript, which the older   upstream corpora (language-2.4.6, the psychoscript ones, the 2.2–2.3 replays)
  replay as; their older parse-error text   compares through a normalizer that drops the frame and the token's name.
  REPL cells stay JavaScript (TypeScript cells   are S23's). Tests: the ESTree corpus `parser/typescript-0.20.0.json`
  (2,700 programs: the acorn snippets and 460 new   TypeScript ones, recorded from psychoscript 0.20.0 by
  `tests/recorder/estree-ts.ts`) parses to the same tree or fails   with the same diagnostic; 43 TypeScript programs
  and parse errors run and compile as 2.6.4's Code Mode does   (`typescript-2.6.4.json`, `ts-cases.ts`), with
  codemode.test.ts's "erases type-only syntax" (programs and compiled   scripts) and the `enum E { A }` compile case;
  scan.test.ts's "reads programs with type annotations"; the acorn   snippets re-recorded from acorn 8.16; the 2.6.4
  texts in the Code Mode, automation and input-block tests. Side by side, the new `language264` group is 4 of 4
  identical against the 2.6.4 binary   (`scripts/parity/language264.py`). Left: S12   re-records the language corpora
  as `language-2.6.4/` and `psychoscript-0.20.0.json` (then running TypeScript);   S23 parses REPL cells as TypeScript
  (with `n!` and annotated cells) and records `repl-0.20.0.json`.
- **S1** (done): tools and shell. `tool_output::truncate` follows 2.6.4's `ToolOutput`: the text parts merge into one
  at the first text's place and over the limits keep their head and tail (`keep_ends`) around "[lines a-b of N cut
  (size); full output saved to …]" ("part of" inside a line), the helpers shared with the shell's capture; the   2.3.0
  single cut, `(last line cut)` and the "[showing lines 1-N …]" marker are gone, and a failed call's message   is
  bounded the same way (#69535). Pipe shells (tool, `POST /api/shell`, automations, the backend) get
  `NON_INTERACTIVE_ENV` (`TERM=dumb`, `NO_COLOR=1`, empty `COLORTERM`, pagers `cat`, `GIT_TERMINAL_PROMPT=0`, git
  editors `false`, `DEBIAN_FRONTEND`, cargo and pip progress off, `OPENCODE_TERMINAL=1`); PTYs keep
  `xterm-256color`. A direct call's foreground wait is capped at 600,000 ms with the new `timeout` text; the
  structured output always has `truncated` (schema and key order); a Code Mode or automation command its timeout
  stopped fails with `timedOut`'s text; background notices carry `outputLength`; `reattach_shell` is idempotent.   The
  last step keeps its tools (no `toolChoice: "none"`, `max-steps` prompt removed): "This is your last step:   tools
  won't run…" (or the `structured_output` wording for a structured `codemode_agents` child), `step::Input`
  `last_step` refuses other calls with "Tools are disabled on the last step." and ends the turn. Jobs carry
  `Job.Progress` (`progress`, `total`, `message`, `phase`, `etaSeconds`, `previews`; deduplicated, published as
  `experimental.job.updated`, listed after `time` and kept after the job ends), fed by video statuses through
  `to_job_progress` (windows, rendered seconds, refining steps, queue); xAI's status decodes `window`,
  `total_windows`, `rendered_s`, `eta_s`, `phase`, `refine_*`, `preview_urls` and `completed`, and the result info
  carries width and height. `generate_image`: up to 16 images, `aspect` (checked) and `resolution`, every image saved
  (`-1`, `-2`, …; a later write failure stops and says so), detected-then-declared type with svg/avif/heic/heif/bmp/
  tiff, provider `warnings` as `Note:` lines, the format list and path texts, pinned. `generate_video`: `#variant`
  (call and configured default), `experimental.video_generate.duration` (new config field) for the configured model,
  pinned, the model text; a restart that can't resume a video names why (session gone, folder gone). Tool texts: read
  media "…read successfully: <path> [<mime>]", glob `null`/`undefined` directories, ripgrep keeps POSIX   backslashes,
  patch NFC, `PATCH_CONTEXT_LINES` 1,000,000, grep `literal` text, `worktree_list` refreshes first,   report skill
  from 2.6.4. New side-by-side group `tools264`, 6 of 6 identical against 2.6.4 (without a named image   model 2.6.4
  picks `opencode/muse-image-2.0` from its catalog where ocd picks `grok-imagine-image-2.0`: S8). Left: the
  `wait`-aware texts (`startedHint`,   `backgroundInstruction`, `jobs.deliver`, `outputLength` in job metadata) for
  S24; `codemode_shell_timeout`'s capped   wording and Code Mode timeout input for S22; persistent shells for S18; xAI
  queue/step decoding and cancel, and   #72418's OpenAI Chat media half for S5/S6; #70299 (no retry of paid queued
  image jobs) has nothing to guard until   an image route polls (S6); the "worker went offline" capture text with
  machines.
- **S16** (done): the TUI follows 2.6.4. `--continue` (and `--session --fork`) resolves before Home or its prompt
  mounts ("Loading session…" after 0.5 s, then "Finishing startup…"); with nothing to continue, or on an error (a
  toast), Home opens with `--prompt` in the editor, unsent, and `--session` naming an ID the server lacks starts the
  first new session under that ID (#71300). `--server` other than the managed service stores tabs and the terminal
  selection under `sha256(origin+path)` (`ocd::service::storage_key`, #70886). The prompt stash is one file shared by
  every terminal, edited under a blocking lease in `<state>/locks` (`oc_util::flock::acquire_blocking`), last 50,
  another terminal's change showing within a second, the stash list included; its options carry the entry (#70890).
  Pins are global: a pin elsewhere lists and keeps its slot (read by ID with tabs off), an archived one drops out
  (#71012). Cache telemetry (#71264): the footer shows `N% cache` and `$x sub` (shed first when narrow), the sidebar
  `N% cached` / `cold start · 0% cached` and `$x subagents`, a turn's line counts new tokens as total less cache read
  with the hit, subagent rows and composer rows show their cost, Mini shows the hit with its cost following
  `session.usage.updated`; in oc-core a model switch starts the cache afresh (context usage, the compaction precompute
  anchor) and session import keeps the fork boundary. The composer's Jobs tab (#71648) lists scripts and image and
  video jobs ("Scripts" when only scripts run, kind column when mixed, file, model, progress, run time, ctrl+d
  cancels; `composer.script.*` keybinds), and the footer counts images and videos. Collapsed execute calls keep URL
  hosts (#71333). The timeline reads all older history while open, with "Loading session history…" and "No matches
  yet…", keeping the selection (#71385; the transcript already scrolls from the bottom, so it holds still). The
  background hint shows for scripts running as jobs and is clickable (#69714, #71399). `@alias/…` completes files
  inside references with the server's path flavour and escaped `file://` URLs (#71305). Clipped skill descriptions
  show below the list; options can be marked current themselves (#71404). New default keys: palette
  `ctrl+p,ctrl+shift+p,super+k`, user messages `super+alt+]`/`super+alt+[`. The system theme's paste chip picks a
  readable text colour by WCAG contrast (#70223). OSC 7501 reports the viewed session and visited tabs, and Mini
  reports its session and clears on exit (#71420/#71421). The `"dummy"` route is gone. Tests:
  `app/catchup264_tests.rs`   (continue, storage key, stash, pins, OSC 7501, cache telemetry, Jobs tab, execute
  summaries, timeline, background   hint, nested references, skill detail, keybinds, paste chip, Mini usage),
  `util/reference_completion.rs`   (reference-completion.test.ts), `oc-util` flock, `ocd` storage key, oc-core
  `a_model_switch_starts_the_cache_afresh`;   existing busy-tab, stash, keybind-count and paste-chip tests updated.
  Side by side in a pty (`tui_capture.py`, new `--arg`) against the 2.6.4 binary: `--continue` with and without a
  session and with `--prompt`, and `--session` with a new ID, all the same but for the logo, version, tab dot and
  timings (docs/PARITY.md). Left: OSC 7501 done/error states and `terminal-results` (S26), the   connect dialog's
  local agent CLI row that first uses per-option `current` and sign-in/Go items (S17), the turn token   dialog's step
  table with its "Hit" column (an older gap), refreshing other dialogs' options live, OpenAI Chat   `systemUpdates`
  and the SSE fast path from #71264 (provider side, not TUI).
- **S13** (done): Code Mode's 2.6.4 surface. Programs get the calling session's ID as the `sessionID` global in
  `execute` scripts, REPL cells and automation code (bound over any binding of that name, beside `inputs`), every
  execute description says "The `sessionID` global is the calling session's ID.", and the
  `opencode:///api/session/current` alias is gone (`/api/session/current` is asked and refused as any other path); the
  ≤ 2,048-character description test is now upstream's ≤ 4,096. The catalog is stored as blocks (#68798): a
  search-first header, `## Tools` with pinned signatures and the other top-level tools a sentence each in registration
  order (`order`) within about 2,000 tokens, then "More tools aren't listed here…", `## Namespaces` with   " (more:
  search)"; updates diff by block key (added or updated, signatures removed, no longer listed, entries   removed,
  namespaces gone, "Every other tool is listed now." / "No other tools are listed now.") and restate the whole
  catalog when the header changed, a side is empty or the delta isn't shorter; a 2.2.7–2.5.1 `Summary` decodes into
  the   new layout (`fromLegacy`), an older one into nothing (a full restatement), and context usage renders either.
  The   catalog golden is re-recorded from 2.6.4 (`tests/recorder/gen-catalog-golden.ts`: builds, renders, updates,
  the 35   legacy summaries, and the update texts of the property test's first 15 seeds), and `catalog.test.ts` is
  ported   whole, its 300-seed property test included. Offered direct tools are callable inside `execute` (#69434) by
  registry   ID or dotted path, kept out of `tools`, `search` and the catalog (`Host::unlisted`); one the request
  didn't advertise   (`Snapshot.offered`, set from the request's definitions after the hooks) or that is denied is
  "Unknown tool" before   it counts or runs a hook; a plugin may rename a program's call to any tool the request
  offers (direct ∪ Code Mode);   `structured_output` refuses inside `execute` and a Code Mode tool's nested
  `tool.call`; a question form asked from a   program anchors to the `execute` call. A failed script lists the last
  ten calls that already ran ("Tool calls that   already ran; a failed script doesn't undo them:", "(interrupted; it
  may have partly run)") in place of "Other calls   completed: N…" (#69795). An invalid call inside Code Mode names
  "Expected input: <TS>" (#69165). An MCP `isError`   result with structured content gives Code Mode
  `JSON.stringify(structured)`; a direct call uses it only without text   (#71425). The #70219 test (a session cell
  reusing a runId gets a fresh tool-call budget) is ported and passes. One   recorded expectation is edited by hand
  until the corpora are re-recorded: the streaming-fetch corpus's failing   `redirect: "manual"` program now lists its
  `fetch` as a call that already ran. New side-by-side group `codemode264`:   4 of 6 identical (`sessionID` and the
  alias gone, offered direct tools, the ran-calls list, "Expected input:"); in the   two catalog scenarios the
  catalog's blocks and the `sessionID` line match, and what differs is owned elsewhere: tools   2.6.4 pins
  (`generate_image`, `generate_video`: S1; `opencode.session.create`: S3), the shell output's `truncated` and   tool
  texts (S1, S3), the harness prompt, full Code Mode's background wording (S22) and the user agent's version (S28).
  Left: the Code Mode corpora re-record (after S12); the REPL description line and `globalThis` (S23);
  background-result wording, fingerprint and `codemode_shell_timeout` (S22); ArrayBuffers and typed arrays crossing as
  themselves (S12); the question tool's 2.6.4 description (S1).
- **S8** (done): the models.dev catalog has 2.6.4's v9 shape. The ChatGPT plan lists (`openai-codex`,
  `openai-chatgpt`) carry each model's modalities, which the sign-ins apply to their models. A model's declared
  reasoning default becomes `experimental.defaultVariant` when its API offers that variant, on speeds too: `none` for
  a toggle, nothing for a default it doesn't offer. The catalog request asks for `speech` models, which are routed to
  `/speech` entrypoints. Transcription models keep a loadable `transcriptions` entrypoint, or else a Chat Completions
  one. Image models that name or only offer Google's `interactions-images` packages use them. `Model.realtime` is read
  from models.dev and config. A v1 provider in a v2 catalog is kept. A catalog row that isn't JSON (the KV cache reads
  it as null, #70271), beside fresh check metadata, is evicted with that metadata: the bundled catalog serves first,
  then a forced refresh fetches without `If-None-Match` (#71455). The bundled catalog is the compiled one the 2.6.4
  binary embeds: 332 providers and 11,014 models (was 10,639), 49 dated prices (was 39); `compiled.json` grows by
  34,863 bytes (+4.5%, 807,793), and decoded by 345 KB. It is still decoded once under its lock and shared as
  `Arc<Vec<…>>`. `snapshot.txt` is 2.6.4's raw catalog. The package registry is 2.6.4's 131 generated entrypoints plus
  the `openai-compatible-responses` alias (`PACKAGE_ALIASES`). Provider plugins:
  - The OpenAI context caps cover every provider. ChatGPT sign-ins, and direct API keys for newer Sol and Terra, get
    Codex's 272k, or 500k from GPT-6.1 on (Astra stays at 272k). Elsewhere a GPT model gets its first priced context
    tier.
  - A second context-caps plugin gives any provider's 1M-window models of that family a 432k context.
  - GPT-6.3 Astra offers the Persistent variant, with effort off. Its reminders wait for the step hook (S3).
  - Copilot lists the account's image models (`capabilities.type: "image"`) on OpenAI Images under `/v1`, with editing
    when `/v1/images/edits` is listed. They are enabled, carry Copilot's User-Agent and API-version headers
    (configured headers win), and Auto and the title model never pick one. A thinking budget is sent only on Messages.
  - Zen/Go: a free-limit refusal naming Go (429 `FreeLimitGoActiveError`) fetches the Console config again at once, at
    most every 30 s, bounded to 8 s, and reloads the location if it changed. Usage limits that report Go reload a
    config that doesn't list `opencode-go`, at most once a minute per workspace. Removing a Console sign-in revokes
    its refresh token.
  - Perplexity is a web search provider (`X-Pplx-Integration: opencode/<version>`). It is listed only while a key
    resolves. Web search providers now read their integration's environment variable when no credential is saved. MCP
    SSE answers are read as complete events.
  - The Google AI Ultra plan's sign-in carries 2.6.4's Unpaid Services `notice`, as a plugin's OAuth sign-in may.
  - An Azure provider that names an identity is left alone by the Azure CLI hooks. BUILTIN_PLUGINS has 110 entries
    (the second caps plugin and `opencode.websearch.perplexity`). Tests: the v9 decode cases cross-checked with
    upstream's `decodeSnapshot` under Bun (defaults and toggles, embed, transcription and speech, promotions, a v1
    provider, interactions-images, the plan lists with modalities); the declared default, transcription entrypoints
    and malformed-row repair ports; the bundled counts; the context caps of both plugins; Copilot image models; the
    Console revoke; the Azure identity; Perplexity listing and request; SSE events. Updated: the bundled counts, the
    plan list type, the API-key caps (GPT-6.1 Sol 500k), Copilot's no-list packages, the plugin counts (110 built in,
    109 listed without the browser) and the web search registrations. Workspace suite (before rebasing onto S1): 4,708
    passed, 14 ignored and 2 failed. The backend plugin count still said 107; updated, it passes. The TUI's
    `perf_frame_cost_independent_of_transcript_length` is a frame-time budget that fails under this machine's load (it
    fails alone too); S8 doesn't touch oc-tui. Side by side: the new `catalog264` group is 3 of 3 identical against
    the 2.6.4 binary on its first run, and again after rebasing onto S1, where S1's `tools264` is 6 of 6 identical.
    With 2.6.4's catalog, the `opencode` provider's newest image model is `muse-image-2.0`, the default 2.6.4 picks.
    Left for later: Persistent reminders (S3's step hook); the provider taking its integration's name (#71024) and
    gateway discovery (S9); `catalog251` keeps checking the `v7` row against 2.5.1 until S28.
- **S14** (done): ocd builds and serves 2.6.4's web UI, Rune Web (`packages/desktop/apps/web`, Rust compiled to
  wasm32). `scripts/build-web-ui.sh` picks the UI by checkout: `packages/app` when it exists (2.5.1 has both trees),
  otherwise Rune Web. For Rune Web it runs upstream's `pwsh scripts/web.ps1 -NoServe -Out <dir>` in
  `packages/desktop`, after checking for `pwsh`, the pinned toolchain's wasm32 target and the `wasm-bindgen` that
  `Cargo.lock` names. `OPENCODE_WEB_FAST` follows the channel as upstream's does, `OPENCODE_WEB_DIR` packs a build
  made   elsewhere, and the path-leak check now covers the target directory. Upstream's `buildAppArchive` packs the
  result.   The release workflows' web job installs the Rune Web toolchain when the pinned checkout has no
  `packages/app` and   gets a 300-minute timeout; their upstream commit and Rust version are unchanged. `webui.rs`
  serves as 2.6.4 does:   every asset `no-cache` with a strong ETag of the bytes sent (`-br` added for stored brotli
  bytes, made weak when   compressed on the fly), and a 304 for a matching `If-None-Match` (`*`, weak, or in a list).
  A missing static asset   (Rune Web's folders, its fixed files and split-chunk `.wasm` names) is a `no-store` 404,
  and Rune Web's own types are   served (`.svg.body`, `.dic`/`.aff`, `.psbcpack`). **Immutable caching is gone.** A
  directory web UI   (`OPENCODE_WEB_DIR`, a new source after an embedded archive) is read from disk on each request,
  so a rebuild shows   without a restart. Effect never compresses a bodiless answer, so neither does ocd (a `HEAD` of
  the shell had come   back `br`-encoded). **Pairing is cookie-free**: a browser's `GET /auth/connect/<code>` is a
  `no-store` 302 to   `/#pair=<code>` (chunked, without a length, the code kept, any code) and the app redeems the
  code as JSON.   `opencode_session*` cookies are neither issued nor accepted, so a remote cookie alone gets 401. Side
  by side: the new   `web264` group (assets, revalidation, pairing) is 3 of 3 identical against the 2.6.4 binary with
  ocd embedding the   2.6.4 release's archive. In a browser check (Chromium and Firefox, signed out, then pair link,
  session, reload), both   servers reached the app with no cookies and gave identical screenshots, and Chromium's 304
  revalidation matched.   Left: S28 moves `UPSTREAM_COMMIT` to `a448ad5` in both workflows (the web job then takes the
  Rune Web path and   installs Rust 1.99.1 from `rust-toolchain.toml` with wasm32 and wasm-bindgen 0.2.129 on its
  own), moves BUILDING.md's   pin, rebuilds the embedded archive, and could reuse the Release run's web artifact in
  glibc2.17 instead of a second   multi-hour build. `config251_pairing` now differs from 2.5.1 by design. CORS
  `access-control-expose-headers` and   Keep-Alive are S15's. The Rune Web build itself was not run to the end locally
  (it takes hours; the reboot lost the   toolchain).
- **S5** (done): the AI wire follows 2.6.4.
  - **Defaults and Responses:**
    - GPT-5's default provider options are the effort and summary alone (#70203). The `include` is gone from them,
      while the Responses routes' stateless default still sends `store: false` and the encrypted reasoning `include`.
    - A model the bundled OpenAI catalog marks `reasoning.supported: false` (`gpt-5-search-api`, `gpt-4o`, `gpt-4.1`,
      …) gets no default reasoning options.
    - The Responses routes (OpenAI, Azure, Open Responses and its variants) send no `tool_choice` without tools, and
      images carry `detail: "auto"`.
    - Raw reasoning (`response.reasoning_text.delta/done`) streams as deltas, and the finals correct the saved text
      (the per-route `reasoning_text_delta` switch is gone).
  - **Chat Completions:**
    - A reasoning-only assistant message is left out of the request (#68985).
    - Hoisted tool media carry their file names as a text part before them (#72418's AI half; PDFs keep
      `file.filename`).
    - A model with `supportsSystemUpdates` gets a mid-conversation system message as its own `role: "system"` message,
      after any pending tool results.
  - **Provider fixes:**
    - OpenRouter replays `reasoning_details` for models that read `reasoning_content`, and sends `promptCacheKey`.
    - Venice keeps `disableParallelToolUse` and sends `promptCacheKey`.
    - Mistral and Cohere send a missing tool input as `{}`, and Cohere fails a stream that finishes with `ERROR` or
      `TIMEOUT`.
    - Azure's Anthropic Messages route (`azure-anthropic-messages`) gets cache markers.
    - Bedrock puts cache points on tool calls and media and drops blank text; Anthropic marks `tool_use`.
    - Array-wrapped Google errors are read.
  - **Settings mapping (#68623, #69839):**
    - Every protocol declares its typed option keys (`Protocol::native_keys`, with Gemini's `generationConfig` and
      Bedrock's `additionalModelRequestFields` as the field untyped keys go under). Provider options no API types are
      merged into the body as written (`protocols::with_native`/`lower`), the body winning.
    - Core's `AISDKNative.nativeOptions` table (`catalog/native_options.rs`) maps AI SDK option names onto the typed
      keys and drops the null-mapped ones.
    - The model resolver drops the AI SDK-only settings, another package's connection keys (Azure, Vertex, Workers AI)
      and, for a stored credential, the credential keys. It merges `extraBody` under the resolver's `body` and turns
      `includeUsage: false` into `streamUsage: false`.
    - `authToken` is never a provider option.
    - These are minimal edits in oc-ai's catalog (resolve.rs, the new native_options.rs), where the wire change needs
      them. S8 should keep them when it reworks the catalog.
  - **Retry policy:**
    - A content-filter refusal is never one-shot retried, whatever `x-should-retry` says (#69774).
    - A TLS certificate failure is not retried, and its message says how to give the background service the CA (`ocd
      service set env NODE_EXTRA_CA_CERTS <pem>`).
  - **Credential-bound replay, both halves (#69851):**
    - The model resolver keeps the stored credential's ID (`ResolvedModel::credential_id`, set only for a credential
      connection; an env key or identity leaves it unset).
    - The step and compaction events carry it as `credentialID`, and the projector keeps it on the assistant message
      (a restarted step takes the new one) and on the completed compaction.
    - Replay uses `sameCredential`: item IDs, encrypted reasoning, signatures and hosted tool state replay only when
      the model matches and the credentials don't both exist and differ. Native compaction windows bound history only
      for the credential that recorded them (`Boundary::Model(ref, credential)`).
  - **Not ported (library-only; core doesn't use the AI cost estimate):** TTL pricing (#70202), and #69889's cost
    clamp and tool-history change.
  - **Tests (32 new):**
    - `ai_wire_2_6_4.rs` (23, from upstream's openai-chat, openai-responses, open-responses, openrouter, venice,
      mistral, cohere, bedrock, anthropic, azure and google tests);
    - native_options (3);
    - lower's credential replay (1), the history credential boundary (1) and the projector's `credentialID` (1);
    - retry's content filter and certificate cases (2) and the certificate hint (1).
  - **Existing tests updated to 2.6.4:**
    - wire_2_2_5: `detail: "auto"`, and OpenRouter Responses sending untyped Chat options as written;
    - provider_fixes: the OpenRouter reasoning rides with text;
    - wire_2_4_6: its tool-loop helper passes only the settings each provider reads (Azure's `resourceName`, Alibaba's
      `region`), since an unread setting is now sent;
    - `credential_id` added to event and step literals.
  - **Recorded corpora:** none re-recorded. The 2.4.6 tool-loop recordings still match byte for byte.
  - **Workspace suite:** 4,729 passed, 14 ignored and 3 failed, all timing tests under a load of about 17:
    - `codemode_225`'s progress throttle passes alone, 3 of 3;
    - the two TUI perf tests pass alone.
  - **After rebasing onto S1, S13 and S16:** oc-core and oc-storage are 1,064 passed and 1 failed (`goal_plugin` timed
    out under load and passes alone; after S1 alone, `trace_roots` did the same). `credential_id` was added to the
    stop test S1 added.
  - **Side by side:** the new `ai264` group is 3 of 3 identical against the 2.6.4 binary (see PARITY.md). Its first
    run also differed in `session.created`'s version, the instruction hashes, the system prompt and the title
    request's usage race, which the group now leaves out or avoids.
  - **Left for later:**
    - audio parts and the hoisted audio label (S6);
    - Azure and Vertex `apiKey: false` bearer and #69891's auth `withKey` (S9);
    - the AI corpus re-record (S10);
    - the compaction anchor's `providerID` (S3);
    - idle compaction's `cacheTTL` (S20).
- **S12** (done): **typed arrays of every kind**, as psychoscript 0.20.0's `typedArrayGlobal` builds them:
  `Int8Array`,   `Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`, `Float16Array`,
  `Float32Array`,   `Float64Array`, `BigInt64Array` and `BigUint64Array` join `Uint8Array`, which is now built the
  same way   (`stdlib/typed_arrays.rs`) with its own base64 and hex statics and methods. One `ObjKind::Bytes` holds
  any kind   (`BytesData.kind`, the length in elements; `Obj::bytes()` is a Uint8Array's, `Obj::typed()` any kind's).
  Each kind   converts as upstream's `toElement` does (wrapping, `Uint8ClampedArray`'s round-half-even clamp, Float16
  rounding,   BigInt kinds through `ToPrimitive`), stores little-endian, and shares memory with its `ArrayBuffer` and
  every other   view of it; constructors take a length, an array, an iterable, an array-like, another kind (BigInt and
  number kinds   don't mix) or a buffer with an offset and a length, with upstream's errors (`Start offset X is
  outside the bounds of   the buffer`, `start offset of Int16Array should be a multiple of 2`, `Invalid typed array
  length: x`). The methods   are upstream's, in its property order: `at`, `slice`, `subarray`, `set` (across kinds,
  overlapping views copied   first), `fill`, `reverse`, `sort` (`NaN` last, `-0` before `0`), `toSorted`,
  `toReversed`, `with`, `copyWithin`,   `indexOf`, `lastIndexOf`, `includes`, `join` (string limit checked first),
  `toString`, the iterators and the Array   callbacks (which keep a Buffer a Buffer); each takes the receivers
  upstream's do (a `Uint8Array` method only a   Uint8Array, the others any typed array). `Array.prototype` now lists
  its methods in upstream's order too.   `structuredClone` keeps the kind, `crypto.getRandomValues` takes any integer
  kind (`expects an integer typed array,   received a Float32Array.`), `Buffer.copyBytesFrom` any kind (offset and
  length in elements), freezing a non-empty   view is refused, and the console, `Object.prototype.toString`, JSON and
  `String()` show each kind as Bun does.   **Boundaries** (#70511): a host function gets a copy of the same kind
  (`HostValue::Typed(kind, bytes)`) and one it   returns is that kind in the program; a typed array of another kind
  than Uint8Array is refused as a result (`A   Float32Array cannot cross to the host as data; pass it to a host
  function, or its values, e.g.   \`Array.from(values)\`.`); **an ArrayBuffer crosses to and from extensions as an
  ArrayBuffer** (Code Mode's   `arrayBuffers: "preserve"`, `HostValue::ArrayBuffer`;
  `CodeMode::with_preserved_array_buffers(false)` keeps the   Uint8Array the older corpora were recorded with), a
  DataView as a Uint8Array copy; a tool refuses an ArrayBuffer   (`An ArrayBuffer cannot cross to a tool; pass text
  instead, ...`) and each other kind (`An Int32Array cannot cross   to a tool; pass plain values instead, e.g.
  \`Array.from(values)\`.`), as before a Uint8Array. **`fetch`** takes an   ArrayBuffer body, refuses the other kinds
  with 2.6.4's text (`A fetch body must be a string, a Uint8Array, an   ArrayBuffer, URLSearchParams, or a file from
  Bun.file().`), and `arrayBuffer()` gives an ArrayBuffer. The journal   of resumable runs carries the two new host
  values; `Bun.write` and a file writer take an ArrayBuffer as its bytes   (so a program's ArrayBuffer still writes;
  Bun's 2.6.4 texts and `BunFile.arrayBuffer()` stay S22's). Session   snapshots keep a view's kind (typed arrays in
  REPL snapshots as upstream saves them stay S23's). Tests: the   language corpora re-recorded from 2.6.4 as
  `language-2.6.4/` (4,926 programs, run as TypeScript in a runtime   preserving ArrayBuffers; 42 results changed from
  2.4.6's, all in parsing: tokens named, code frames, imports below   the top level, a decorator as
  `UnsupportedSyntax`, an erased annotation), `modules-2.2.7.json` and the VM programs   with them;
  `psychoscript-0.20.0.json`, 442 new programs recorded from 2.6.4 (327 on typed arrays and the   boundaries, 15 more
  ArrayBuffer and typed array crossings, 60 TypeScript programs and refusals, 40 parse errors   with their frames and
  token names), all identical; `fetch-2.6.4.json` re-recorded from 2.6.4 (124 programs, 6 new:   ArrayBuffer bodies, a
  DataView, refused kinds, `arrayBuffer()`; S13's hand-added list of calls that already ran now   comes from the
  recording); upstream's "typed arrays cross as copies in both directions", "ArrayBuffers cross as copies in both
  directions" and the "CodeMode typed arrays" tests (`tests/typed_arrays.rs`); 3 gap notes in
  `psychoscript-0.15.0-binary.json` for 2.6.4's reworded view offset error. Side by side, the `language264` group
  gains `language264_typed_arrays` and `language264_typed_array_boundaries` and is 6 of 6 identical against   the
  2.6.4 binary (the boundaries one in full Code Mode, where `read` is a listed tool). Left:   S13 re-records the Code
  Mode corpora; S22 Bun's ArrayBuffer texts and `BunFile.arrayBuffer()`; S23 typed arrays in   REPL snapshots.
- **S15** (done): the server's 2.6.4 changes. The eight catalog reads (`/api/config`, `/api/config/shell`,
  `/api/model`, `/api/provider`, `/api/agent`, `/api/skill`, `/api/project`, `/api/location`) carry a weak ETag of
  their JSON (`etag.rs`, inside compression; a `HEAD` is hashed as its `GET`), `cache-control: no-cache` and   `Vary:
  Accept-Encoding, Authorization, X-OpenCode-Directory`, and a matching `If-None-Match` (weak comparison, `*`,
  lists) gets a bodiless 304. CORS exposes `etag,vary` on every answer, preflights included. `GET /api/event` is
  gzipped (level 6, flushed per event) only when `Accept-Encoding` names gzip with a non-zero weight, and gets
  `Vary: Accept-Encoding` either way. The server runs its own hyper accept loop: idle connections stay open 60 s,
  HTTP/1.1 answers say `Connection: keep-alive` and `Keep-Alive: timeout=60`, HTTP/1.0 is answered `close`, and a
  compressed API answer is sent in one piece with its length, as upstream sends it. Persistent terminals: a socket
  sends `{"type":"keepalive"}` after 20 s without output (`write_frames`), a terminal created without a command runs
  the configured `shell` of its session's location (else the request's), and `@opencode/pty` is 0.6.1 (all eight
  integrities checked against 2.6.4's `bun.lock`, binary hashes taken from the registry tarballs; the harness installs
  0.6.1). `job.cancel?quiet=true` cancels without a notice or an outbox row. `session.generate` takes `files` and
  `skills` (#71141): attachments are read as a prompt's, skills' texts go first, an unknown skill is a 400 on
  `skills` and an attachment that can't be inlined one on `files` ("Cannot include <name> in a one-shot answer
  (<mime>).") before any request; `lower::user_content` is shared with prompts. OAuth and command status and OAuth
  completion no longer look the integration up first (#70997). GUI manifests: the plugin helper takes 2.6.4's
  `Host.resolve` (`gui` as a Psychoscript `plugin.toml` or a legacy bundle, `guiError`) and ports `loadGui` (legacy
  `.cjs` warned and dropped, the manifest's real path kept inside the package, a local manifest watched and hashed
  into the revision, `GuiBundle {directory, manifest, revision, options}`); a plugin with only an invalid GUI entry
  still loads; `plugin.gui` serves the active plugin's bundle, and a changed GUI revision alone announces
  `plugin.updated`. The helper is rebuilt from `v2.6.4` with Bun 1.4.4 (2,810,888 bytes, sha256   `4450e18b…f69e33`,
  the same bytes twice); its tool runtime's `@opencode/codemode` import resolves to Code Mode's   `tool-schema.ts`
  alone (otherwise Code Mode and psychoscript add 0.7 MiB), plugins get   `experimental.generate.transcription` (its
  handler is S7's), Promise plugins get `SessionNotFoundError` for a missing session (#70874), and the "Requires the
  identities flag." texts are   gone. merman (#71250): a horizontal state diagram whose vertical fold fails keeps its
  horizontal drawing, and layout   failures show the source. Tests ported: `etag.test.ts` and `process.test.ts`
  (oc-server `api.rs`, `stream.rs` and   `etag.rs` unit tests), `pty-socket.test.ts` (keepalive), `job.test.ts`
  (quiet), `integration-oauth` statuses,   `session-generate.test.ts` (oc-backend `session_generate.rs`),
  persistent-PTY shell selection   (`persistent_pty_shell.rs`), `module.test.ts`/`plugin.test.ts`/`host.test.ts` GUI
  cases (oc-plugin `sidecar.rs`,   oc-backend `plugins.rs`), `markdown.test.ts` state layouts (oc-merman `limits.rs`).
  Workspace suite: 4,771 passed, 14 ignored and 2 failed: `plugin_instructions`, which expected
  `Session.NotFoundError` where 2.6.4's Promise adapter now gives a plugin the public `SessionNotFoundError` (#70874,
  arriving with the rebuilt helper; updated, it passes), and the load-sensitive TUI perf test (passes alone).   Side
  by side: the new `server264` group is 8 of 8 identical against the 2.6.4 binary (see PARITY.md); its first run
  differed in a compressed answer's framing (fixed), the HTTP/1.0 status line (hyper's; compared without the
  protocol) and a race in the job scenario (fixed). Left for later: push's `hasDevices` with an empty first page and a
  next cursor came with S3's #70271 port; the scan-time plugin entrypoint pass (upstream's `hasGui` and mtimes) has no
  counterpart in ocd, which loads every discovered directory; `release.yml` still pins 2.5.1, so the `Plugin helper`
  workflow matches the committed bundle only once S28 moves the pin; an empty 404 of an unknown `/api` route is
  chunked upstream and `content-length: 0` in ocd (from before 2.6.4); `Session.FolderNotFoundError` and its 400 are
  S3's, `blob.remove` 409 S20's, the automation PATCH route S2's, nested worktree plugin shadowing (#71382) S4's,
  `plugin add` replace, service stop wait and the Windows port owner S17's, speech and transcription S7's.
- **S2** (done): automations follow 2.6.4's `AutomationLifecycle`. A new `automation::lifecycle` module decodes each
  row into a record (a timer or a watch, active, paused or done) and every change (claim, settle, pause, resume,
  expire, defer, note, edit) is a pure function written back in one transaction, replacing the run-count compare and
  swap; a row that doesn't decode is skipped by lists and the scheduler. `Automation.update` is ported: the   `PATCH
  /api/experimental/automation/{id}` route (no longer a 500; unattended asks, 400 `kind: "automation"`, 404,   403 for
  automations off or a blocked ask) and the `update` tool (`tools.automation.update`, forbidden inside   automations)
  keep the id, owning session, run count and omitted fields; `false` removes `expires` or `timeout`,   `state` (`null`
  resets) replaces the saved state, a changed action or trigger is authorized again and only from the   owning
  session, an unchanged one keeps its approval (a kept subagent target is validated without an ask), a new   trigger
  or expiry restarts a finished automation, a paused one stays paused, and a run in progress finishes against   the
  edited automation. Code and shell actions take `timeout` (migration 77's column; "Timed out after <timeout>";   a
  code action's covers the program only, a shell action's counts from the run's start and stops the command); the   30
  s code cap is gone and a prompt action refuses a timeout. Each automation runs in a task of its own (four at a
  time): a stuck run holds only its automation, Run now refuses "The automation is already running", delete stops
  the run, the lease heartbeat runs while leading, and a process whose active directories all have automations off
  never takes the lease. Runs admit their prompt as a synthetic steer in the target session's location (`Automation
  "<name>"` description, for events   `· server/event: summary`; metadata `source: "automation"` and `trigger`), with
  no `session.prompt` hook or titling,   and wake the session unless a revert is staged (coalesce and restart rewake
  too); a closed Code Mode worker takes   none. An automatic pause sends the owning session `Automation "<name>"
  (<id>) paused: <reason>`. Event prompts   quote the event as a fenced `json` block; an update moves an open watch's
  expiry without reopening it, a trigger   update reopens it with no cursor and records an interrupted action
  (`skipped`, "Interrupted by trigger update").   The tool view gains `sessionID` and `timeout` (text `timeout …`,
  `created by …`), the list tool's description and   `/automation` mention `update`, compaction keeps automation tasks
  with the user messages, and automations follow   their folder into the project a resolved worktree joins. New
  side-by-side group `automation264` (3 of 3 identical against 2.6.4; the older `automation` and   `automation246`
  groups differ only in other batches' texts). Left: the `wait`   tool's automation steer (S24, opt-in),
  `wake_on_restart` on synthetic notices and subagent depth 2 (S3), refusing   a child in a missing folder (#70244,
  S3); the opencode skill's API pages, which ocd doesn't ship.
- **S9** (done): gateways and identities, on in every build. Gateway discovery (#70061): a provider config writes
  with `discovery: {format: "openai" | "openrouter" | "litellm", path?}` lists its gateway's models through the
  built-in `opencode.provider.discovery` plugin (after `opencode.config.provider`): OpenAI lists paged by `after`,
  OpenRouter's (names, limits, modalities, tools, reasoning efforts, prices), LiteLLM's model info with a plain-list
  fallback; `baseURL` plus `/models` or a same-host `path` (the schema refuses one that leaves the host); auth from
  the   configured key, the active connection or the identity the provider names, with chat's identity headers
  (#71244), the   configured headers and `tls`. Known IDs are filled from the makers' models.dev entries
  (`CATALOG_ALIASES`), configured   models win, the list refreshes every 10 minutes and is kept while the gateway is
  down; a refused key marks its   connection `needs_auth` and drops the list; late lists from a superseded key are
  ignored. LiteLLM now runs on the   same refresher (`provider_refresh.rs`): a key that can't read model info keeps a
  hand-written model's capabilities,   a refused key reads "LiteLLM rejected the credential (HTTP n): ..." and drops
  the models, an identity's sign-out   drops the discovered ones. Kong AI Gateway (#69097, #70099):
  `opencode.provider.kong` between kilo and litellm, key   (route URL form unless config or `KONG_BASE_URL` names it)
  and `KONG_API_KEY`; discovery with the key in `apikey`   (bearer for a provider written with its own package),
  models.dev fill without PDF input or freeform tools, the   request hook moving a saved or configured key from
  `Authorization` to `apikey`, and Kong's 401/403/400 refusals   rewritten. #71024: a provider whose name is its ID
  takes the name of the integration with its ID in   `available_providers`. Identities: a provider naming any identity
  offers only shared sign-ins (none for a command   identity) and keeps old connections (#71246); a missing session
  model whose provider's identity is signed out asks   to sign in (#69657); ID-token due renewal and "returned no ID
  token" status, a refresh without one after expiry   rejected; command output capped at 1 MiB, unreadable or past
  `expires_at` refused; `credential.updated` announced   when a renewal leaves no tokens; MCP servers re-register when
  their identity's definition changes; Google Vertex,   like Azure, takes the identity's token in place of its default
  credentials (#70208). #69891's `withKey` needs no   port: ocd has no per-request `apiKey` on the library's request,
  and core never sets one. Tests: `tests/kong.rs`   (15) and `tests/gateway_discovery.rs` (17) are new;
  `tests/litellm.rs` gains 6 cases, `tests/identity.rs` 7 (and   two follow 2.6.4), `tests/mcp_identity.rs` 2. Side by
  side, the new `gateway264` group is 3 of 3 identical.   Not ported: the TLS client-certificate discovery test, the
  "keeps Azure listed through the identity's sign-in"   cases, and `identity_status` (O1/O6); Bifrost and Portkey
  (S25) slot into the provider list beside Kong.
- **S3** (done): the session and runner changes of 2.6.4.
  - **`/goal` (#72057, #71584):**
    - Every goal change (command, idle review, reconcile) runs under a per-session lock, and a write checks the
      revision it read (id, status, `updatedAt`, which now always moves forward).
    - A command admits its input before it writes the goal; resume is delivered as a synthetic notice.
    - The reviewer sees this round's user messages (since the last goal message, each cut to share a 2,000-character
      budget). It may pause only when one of them exists, and a pause without one is an unusable verdict. `judge.txt`
      is 2.6.4's.
    - The idle review follows 2.6.4's order: boot, background work, pending goal input, round, rounds limit, review,
      queued input, revision.
    - The per-request goal reminder is gone. Instead, the `experimental.step` hook stores one hidden reminder
      (`{source: "goal", goalID, reminder: true}`) when a step follows a compaction and the replayed history no longer
      shows the objective.
    - A committed revert or a cancelled inbox item that removes the goal's kickoff clears the goal.
  - **`experimental.step` (#70824):**
    - The runner runs the step hook before each model step (with `first` for a fresh turn or an unsteered one) and
      again after a compaction inside the turn.
    - Each message it returns is committed as a hidden synthetic message, and the context is reloaded.
    - Plugins reach it as `session.experimental.step`.
  - **Cross-session tools (#71503):**
    - New built-in plugin `opencode.tool.cross-session`, between the machine tools and `opencode.session.interrupt`.
    - `opencode.session.create` is pinned in the Code Mode catalog. It takes a directory (relative, absolute or `~`),
      agent, model, title and first prompt. It refuses a missing directory and a hidden or subagent agent, and keeps
      the caller's permissions.
    - `opencode.session.prompt` delivers a prompt at once or queued.
    - Both are refused at the subagent depth limit and hidden in workspace sessions.
    - A prompt sent this way records `metadata.sessionOrigin`, and the context, compaction and generate requests put
      "[From session … — respond normally here, do not reply back unless asked]" before it.
  - **Depth and explore (#70264, #69570, #69846, #69849):**
    - `experimental.subagent_depth` defaults to 2, and general loses its `subagent` deny.
    - A session that can't delegate, by permission or depth, isn't offered `subagent`, and its Code Mode agent
      instructions say so.
    - Explore has 2.6.4's description and prompt line, and gets `execute` only with full Code Mode (agents reload when
      the flag changes).
    - A subagent doesn't inherit OpenAI's Persistent variant.
  - **Permission cancel on close (#71748):**
    - Closing a location cancels its pending and new asks with `Permission.CancelledError` ("Permission request
      cancelled because the location shut down."). Allow and deny rules still evaluate after the prompts close.
    - In a step, a cancelled ask (or a question dismissed because the location closed) is not the user's stop: the
      step ends `needs_continuation` and continues after the reload. A user decline next to it still wins.
    - Code Mode programs see the cancel as an error. Plugins get it as a named `Permission.CancelledError` failure,
      because the sidecar only knows Permission and Question defects (a minor difference).
  - **Folder not found (#70244):**
    - Creating a child of a local session whose folder was removed gives `Session.FolderNotFoundError` ("Session
      folder … no longer exists. Move this session to an existing folder with session.move or recreate it, then
      retry."), a 400 `InvalidRequestError` on the route.
    - The subagent tool keeps that message instead of "Parent session not found".
  - **`wake_on_restart`:**
    - A woken synthetic notice (goal, Code Mode job, video, console watch, host and backend synthetic routes) marks
      the session `wake_on_restart`, unless the session is missing or reverted.
    - A subagent's terminal report retries once and then writes the child idle and settles it directly.
  - **`latestSequence` (#70879):** a session's next event sequence also counts its stored messages and inbox rows, so
    a session whose event rows were lost doesn't reuse a number. KV scans skip rows that aren't valid JSON, and the
    push device check also reads the next cursor.
  - **Snapshot guards (#69455, #72170):**
    - No snapshots for the filesystem root, the home folder or a folder holding the data folder.
    - A `files: false` revert takes no snapshot and makes no diff.
  - **Warming (#71285, #70868):**
    - A cache whose TTL is at least the warming window isn't warmed.
    - Remote media counts toward the image limits but not the inline bytes.
  - **Already in place:** the compaction anchor's `providerID` check (S5's note) is in background compaction. S13's
    catalog leftovers for S3 are covered: the `opencode.session.create` pin and the subagent tool's explore text.
  - **Tests:**
    - New:
      - `tests/cross_session.rs` (tool-cross-session.test.ts and session-create's folder case);
      - the origin notice unit test;
      - `oc-backend/tests/session_2_6_4.rs` (the metadata-only revert and the folder route);
      - cooperative_stop's "how a step's interactions end it" (session-step.test.ts `failTools`, open and closed);
      - permission's cancel and after-close cases;
      - goal's six 2.6.4 scenarios (pause rule, a user stop across a reviewer compaction retry, no reminder for a
        previous server's goal, the stored reminder and its place across steps, the revert clear);
      - the subagent report fallback;
      - the projector sequence, KV, snapshot, warming and prompt cases.
    - Updated:
      - the subcommand scenario (a user "Stop for now" before the pause, as upstream);
      - the automation depth case (two generations, limit 2);
      - stops case 3's message;
      - the builtin plugin count and order.
    - `goal_plugin` passes (160 s, load about 11).
    - ACP's goal test now matches the reviewer by 2.6.4's opening line.
  - **Workspace suite:** 4,768 passed, 14 ignored and 1 failed (ACP's goal test, which was matching the 2.4.6 judge
    opening line). It is fixed and passes alone.
  - **After rebasing onto S8, S14, S5 and S12:**
    - The plugin count is now 111; `credential_id` was added to two new test literals.
    - Retested: oc-core lib and the goal, cooperative_stop, stops, subagent_report, cross_session, automation,
      cancel_tool, openai_sign_in, todo and codemode_agents tests; oc-backend's session_2_6_4 and plugins tests; and
      oc-storage. All pass, `goal_plugin` included (161 s, load about 15).
  - **Side by side:** the new `session264` group is 3 of 3 identical against the 2.6.4 binary.
    - Rerun with this batch, `codemode264_catalog` and `codemode264_catalog_full` no longer differ in what S13 left to
      S3.
    - What still differs there is the harness prompt, `question` (S1), background wording (S22) and the user agent
      (S28).
  - **Left:**
    - Persistent-mode reminders (`OpenAIPersistentRemindersPlugin`) need the Persistent instruction sync
      (`openai.persistent-mode`), which neither main nor S8 has. The step hook they need is now in place (S8 or a
      follow-up).
    - The `wait` tool's subagent wording (`waitOffered`) and `subagent_join`'s texts (S18).
    - Idle compaction's anchor and window (S20).
- **S4** (done): config, instructions and project. The server's temporary directory is its own instruction source
  (`core/temp-dir`) after the environment block, removed (with 2.6.4's notice) while the session's cwd is on another
  machine (#72317); an agent switch no longer says the agent "no longer applies" when it is still selected (#69617);
  the `question` tool has 2.6.4's description, the system prompt adds the guidance to use it whenever it is offered
  (all family prompts, trinity's text as upstream's), and plan mode says to use it for decisions (#71301). Stats clamp
  negative token counters and treat an empty `project` filter as none (CLI too); root sessions whose `path` is null
  (rows migrated before paths) are listed under the project root (#70892 #70891 #70887 #71304). Managed config: on
  Windows the `HKLM\SOFTWARE\Policies\opencode` `Config` string value (64-bit view, read with advapi32 like the Bun
  build; the Node `reg.exe` path isn't ported) is one more managed document after the managed directory and
  preferences, with `{env:}`/`{file:}` substitution against the managed directory; a nested git worktree's own plugin
  (file, folder or package that would load) hides the canonical checkout's copy under the same project-relative path
  (#71382, left by S15; eligibility is approximated from the package's `exports`/entry files since ocd resolves
  plugins at load, not at scan). Console workspace config also carries `model` (only for its own providers),
  `default_agent`, `compaction`, `tool_output`, `media`, `warming` and `agents` (remote fields only, no `request`,
  `allow` rules dropped), each key it gets wrong dropped on its own; compaction and media layer below user and project
  config (#69529 #71263 #71019 #71372 #71223 #71268). Project icons are 2.6.4's (#69569): a bounded breadth-first walk
  (depth 4, 400 directories, 8,000 entries) plus fixed probes (`build/icon.*`, `ios/App/Assets.xcassets`,
  `resources/windows`), ranked app icons first then depth, tier, repo name; Icon Composer bundles composited into one
  SVG (fills, gradients, masks, positions, specializations, no `rx`), `.icns` PNG chunks, Windows nearest-128 sets;
  rasters over the 64 KB budget downsampled (128/96/64/48, transparency kept); the canonical checkout first and the
  active worktree as fallback; a stored icon kept on any incomplete walk, unreadable directory or missing resizer and
  cleared only on a complete one; `refreshStale` once per discovery version (KV `project.icon.discovery_version`) at
  server start, newest-active first, skipping `scratch-` projects; one refresh at a time per project. Watchers: a
  config watch whose directory is gone is dropped on reload, and a replaced root (new directory identity) is rewatched
  (#72721 #72755; skill watcher resets don't apply, ocd rescans skills per request). Side by side: the new
  `project264` group is 2 of 2 identical against the 2.6.4 binary (six fixture projects' icons byte for byte, an icon
  cleared once deleted, the temporary-directory block, the `question` guidance, tool description and plan wording).
  Left: `CLAUDE_CODE_AUTO_COMPACT_WINDOW` removal from the local agent CLI's isolation env (S10;
  `CLAUDE_CODE_DISABLE_ARTIFACT=1` added here); scratch projects (`Project.scratch`, `visibleProject` in
  list/update/sweep) are S20's (`no_project`); CLI config last-good (#70336) is S17's; identity rows are S9's. Fenced
  suite (on a machine shared with other batches, load up to 98): 4,849 passed, 14 ignored, 3 failed in timing-bound
  tests that pass alone (`local_providers`' announcement test, the TUI frame-cost perf test, `ocd` `e2e`
  `run_stopped_by_a_signal_cancels_and_exits_at_once`; oc-core `e2e` `prompt_runs_tool_then_answers` also timed out
  once in a rerun at load 57 and passes alone).
- **S22** (done): full Code Mode's 2.6.4 follow-ups, all behind their opt-ins. With `full_codemode` a script's
  receipt says "Script X started in the background." or "Script X is still running after 2 minutes and moved to   the
  background." followed by "You'll be notified when it finishes. Don't poll, sleep, or run it again." (#69949,
  #70518, the wording without `wait`), and the execute description's background line matches; files in a   background
  script's result (a read image, say) are saved into the job's tool output and their paths added to the   output the
  notice carries (#69949); the system prompt's "use parallel tool calls" line becomes Code Mode's batching   line
  (`Promise.allSettled`) in the first system part, after plugin hooks, whenever `execute` is offered under its   real
  name, for every model family (#69826); a saved run's fingerprint is the run-state format (`run-state/1`,   #71308)
  instead of the version, so a newer release resumes it, and a lost run says "can't be resumed by this   OpenCode
  build"; `BunFile.arrayBuffer()` returns an `ArrayBuffer` of only the bytes read, and Bun.write's and a   writer's
  refusals name it (#70511). The opt-in `codemode_shell_timeout` (#69797) gives `tools.shell` a `timeout`   input
  (default 600000 ms, max 7200000, 0 for the default) that stops the command and throws with the output so far
  ("...pass a larger timeout (max 7200000)." / "..., the maximum."), says so in its description, and drops `shellID`
  and `pid` from its output schema; with the flag off nothing changes. With `codemode_agents` an `agent()` whose child
  is interrupted by something else fails only that call ("The agent was interrupted (session X)") and an aborted
  turn is not retried (#71173). Upstream's tests ported: job receipts and file saving, the batching line across
  model families and renames, the run-state fingerprint and resume across versions, Bun's ArrayBuffer program, the
  shell timeout texts and a real timed-out command, the interrupted agent beside a fulfilled sibling. Corpora
  re-recorded from 2.6.4: `search-2.6.4.json` (was 2.5.1; unchanged), `path/path-2.6.4.json` (was 2.4.5; unchanged),
  `scan_tools.jsonl` and `scan_program.jsonl` (scan-cases.ts now parses TypeScript as 2.6.4 does; one parse error
  changed to "Unexpected end of input" with its code frame), and the agent schemas (2.6.4 gives 2.4.5's results; new
  `oc-core/tests/recorder/agents-schemas.ts`). New side-by-side group `fcm264` (6 of 6 identical against 2.6.4);
  `codemode264_catalog_full` no longer differs in the background wording. The restart test's commands now sleep 600 s
  so a loaded machine can't outlast them. Left: the `wait`-offered wording and   `Job.deliver` (S24), the REPL
  description line, `globalThis` and `repl-0.16.0.json` (S23), explore's `execute`   rule (S3); the `upstream*/`
  replay corpora stay on 2.2/2.3 (recorded from upstream's own test suite with a kit   patched into the 2.3 package
  layout, which 2.6.4's psychoscript package no longer has), and the older-version   language corpora
  (`psychoscript-0.15/0.16`) stay as the versions they name.   Commits: 51b7ded (code), 3c15721 (corpora), ac533ac
  (side-by-side). Full fenced suite: 4,825 passed, 3 failed under load (automation_event
  `stops_the_stream_without_a_wake`, subagent_report `subagent_reports`, oc-tui
  `perf_frame_cost_independent_of_transcript_length`), each passing alone; the 7200 s fence ran out in oc-tui's lib
  tests, so the binaries it hadn't reached were run directly from the same build (all pass).
- **S6** (done): media. **Audio input:** OpenAI Responses sends inline audio as `input_audio` (#70188), Chat
  Completions as `input_audio` with its format name (Alibaba's as a data URL; audio hoisted out of a tool result keeps
  its label), Mistral as base64 and Meta's Responses route as its own audio part (#70699); core's media filter now
  lets the read tool's audio reach `responses` routes (video still only Gemini and Interactions), Muse models get
  tool-result audio and video in a following user message (#70234), Cohere keeps tool-result images, and a malformed
  Responses `image_generation_call` result is an invalid-output error (#70192). **Queued image jobs:** `ImageProtocol`
  gains an optional job (start, status path, result, cancel); `image::generate_with` polls a queued route at once and
  then every 5 s for up to 10 minutes ("Generation <id> did not finish within 10m"), cancels it best-effort (5 s,
  errors ignored) only when the caller drops it while running (#70298), and counts its requests so core's one-shot
  retry resubmits only an attempt that made one request (#70299: a paid job that started is never submitted twice).
  The Interactions decoding is shared by images and video (`interactions_job`, #70225). **New entrypoints:** Google
  image models on the Interactions API, `google/interactions-images` and `google-vertex/interactions-images` (#69944,
  #70068: `response_format` with `0.5K` as `512`, `background`/`store`, `base_image` and mask annotations, one image
  per request, the `model_output` steps' images, thinking counted in the output tokens, `minimal`/`high` thinking
  variants, withheld/failed/text-only errors, a Files API URI downloaded with the route's key); DeepInfra images
  (`deepinfra/images`, #69444: the `/openai` base path, one edit image in an `image` field); Meta Muse Video 2
  (`meta/videos`, #71956: start frame first among the reference images, no end frame or silent video, the video from
  `/videos/{id}/content`, metered seconds and cost, 30-day retention). **Fixes:** xAI video queue position and steps
  as progress and cancel by `DELETE` (#71338); `imagine:content-moderated` and MiniMax's "contains sensitive content"
  are content-policy refusals, and core fails a video job whose status read fails for any non-retryable reason but a
  timeout (#69488); a Gemini Omni video at a Files API URI is downloaded with the API key and sent back as a URI
  (#69887); OpenRouter keeps a job whose start status is new (#70194's video half); MiniMax `expired`; Gemini blocked
  prompts and declined images and xAI moderated images named (some withheld: the rest with a warning, shown as
  `Note:` lines) (#69491); a finished video's download is retried only for transient failures; URL download headers
  never follow a redirect to another origin; Z.ai accepts `n: 1`. Side by side: the new `media264` group is 4 of 4
  identical against 2.6.4 (Interactions images, DeepInfra, Meta video, Responses audio). Left: Gemini media usage
  (#70200), AssemblyAI's unknown start status (#70194's other half) and prepared uploads' body and query (#70187) for
  S7; library-only and not ported: `video_read`, Bedrock Converse audio and video (#70731, #70723).   Workspace suite
  (fenced, load up to about 94): 4,848 passed, 5 failed and 13 ignored (the 7,200 s fence ran out   in oc-tui after an
  hour of building, so oc-tui, oc-tunnel, oc-util and ocd ran as a second command); alone,   `local_providers`'
  announcement test, the TUI frame-cost perf test and the two ACP child-follow tests pass, and   `e2e`'s
  `run_stopped_by_a_signal_cancels_and_exits_at_once` (the background-shell case, untouched here) failed   again at a
  load of 94.   After rebasing onto S15: the core image and video generation tests pass (8 of 8).
- **S20** (done): core opt-ins, each off unless its flag is on, as in a release build. `media_blob` on the blob store
  (#67909): session media are now staged as read-only files `<data>/blobs/<sha256>` (the same folder and `publish`
  rule as the blob catalog: a file already there is kept, a new one is made read-only before it is renamed into place)
  and linked per session through a `blob_v2` row of the session's own (`blobFor`: reuse a row a message of the session
  already links, never a row no ref links, such as a generated video with the same bytes; no row when the file is
  gone) and `blob_ref_v2`; reads take bytes from the files (a 64 MiB base64 LRU) and fall back to the legacy `blob`
  table, which is still linked, forked and released for media stored before 2.6.4; release deletes the refs, then the
  unreferenced `blob_v2` rows, and hands the hashes to the store, which removes each file in its own transaction once
  no row names it (every 5 s and when the app goes away); text and folder listings stay inline (`keptInline`); imports
  stage their bytes before the transaction; context usage reads `loadMeta(referencedOnly: false)`; a database with no
  blob folder keeps media inline (`supported`), and the app gives its database the data folder's. The request names
  each pasted attachment's stored file (`noteStored` while hydrating, `attachmentPaths` on `Loaded`, used by the
  runner and compaction; S15's `userContent` takes them too, one-shot answers pass none): "The attached file "name"
  (mention) is also saved, read-only, at "<path>" (<mime>). To edit or move it, copy it to a path ending in .ext and
  make the copy writable." for viewable media and "File … is saved, read-only, at … Read it with your file tools when
  you need its contents. …" otherwise. `DELETE /api/experimental/blob/{id}` on a blob a session still references
  answers `409 ConflictError` ("Blob <id> is still referenced by a session", `resource` the ID). `no_project`
  (#71430): `experimental.location.scratch` answers 403 unless the request's location turns `no_project` on, then
  makes `<data>/scratch/<uuid v4>` (0700, realpath) or answers `503` with `service: "location"`; a folder right under
  the scratch root named by a UUID v4 resolves to `scratch-<uuid>` whatever the flag and is only upserted (no
  activation, never listed, updated (404) or swept); scratch roots are registered per app data folder.
  `idle_compaction` (#71266 #71282 #71375; with S5's `cacheTTL` and S3's anchor and window): AI SDK and local agent
  CLI usage keep the provider's raw usage (`cache_creation`, `cache_write_tokens_details`) so a step reports the cache
  lifetime it wrote (1h, 5m, 30m, 12h); after a final step a root session whose last response measured ≥200k input
  tokens on the session's model, with automatic and background compaction on, non-native compaction, the flag on and
  nothing outstanding (descendants included), arms a per-session timer for 90% of the lifetime (reported, else the
  model's `cache.ttl`, else an hour from now; under 30 minutes none); the timer reloads the session and summarizes in
  the background keeping recent context, and the first prompt after expiry swaps the summary in before it is promoted
  (`resume`: never waits, the held summary must have succeeded and still match the latest response); activity,
  `compact` and a closed location cancel the timer. `console_watches` (#69572 #72000): a wake that dies is not
  acknowledged and stays for the next delivery, a stream or poll that dies is logged and retried with backoff, and the
  watch tool descriptions say a repeated `watch` leaves `unattended` unchanged unless set. `machines` home key check
  (#70271): `KV.get` with `onInvalid` (`kv_get_or_invalid`), and `Identity::kv` loads `machine.home-key` from the KV
  store: an absent key is made and stored base64url, a damaged, non-string, padded or wrong-length one fails instead
  of being replaced; ocd itself keeps the file key; machines stay on protocol 3 and nothing here enables `machines`.
  Tests: oc-storage `stored` (blob_v2 rows and read-only files, reclaim only once no row names the bytes, a video row
  never taken over, text inline, noteStored, legacy fork/delete) and `part_rows` updated; oc-core `idle_compaction`
  (new: 11 compaction cases and the runner's four provider scenarios, with a movable compaction clock),
  `media_attachments` (stored-file lines), `console_watches` (a dying wake), `blob` unit (409 in use),
  `usage`/aisdk/local agent CLI cache lifetimes; oc-backend `v2_6_4` (scratch folders, scratch projects),
  `artifacts_media` (text inline); oc-machine `identity` (KV key). Side by side: new `optin264` group, 3 of 3
  IDENTICAL against 2.6.4; the old `media` group (2.2.7's `blob` table) now differs by design. Left: pre-staging a
  prompt attachment before the prompt's transaction (`SessionBlob.stage` in `materializeAttachment`; the transaction
  writes the file itself, so only lock time differs) is not ported; `session_asset` (S21) builds on these blob files
  and scratch folders.
- **S17** (done): sign-in, Go and CLI. Core: OpenCode Console's free-limit refusal naming the workspace's Go is
  `provider.go-active` ("OpenCode Go is active. Switch to an OpenCode Go model to keep going.") and never retried,
  whatever its retry hints say (#69823); `GoRefusal` decodes 2.6.4's full metadata (`resumesAt`, `limitName`,
  `product`, `source`, and `action`/`secondary` kept only as HTTPS links to opencode.ai or a subdomain, without
  credentials) and is shared by core and the TUI (`oc_util::go_refusal`); the local agent CLI's sign-in method is
  labelled "Claude Agent" (#70136). TUI: Go refusals, usage limits and empty balances say what happened, when Go
  comes back and link Console's steps ("Renew Go:", "Pay for next month:", "Turn on Use balance:", "Upgrade to Go
  Plus:", "Add balance:"), or name who can take them; a 402 counts as Go's only from a Console provider; a Go-active
  refusal points at the model picker (#68523, #69619, #69629, #70456, #69828); the free-tier notice and the Go offer
  lose the reset time (#70967); the Go offer picks the first Go model the default regions allow (#70524); `/connect`
  lists the local agent CLI's sign-in (ahead of the API key) and account under Anthropic, each member's active
  account marked and searchable by its name (#70136); OAuth dialogs show the attempt's notice, keep the link to two
  rows and rise to fit (#69536, #69539, #70034); a status check that finds no integration yet asks again until the
  attempt expires, a failed check leaves the attempt to be cancelled on close, and an attempt that starts after its
  dialog closed is cancelled (#70997); "Connected X as <label>" names a new account (#69657); a missing model whose
  provider uses an identity still sends (#69657); the model picker after a sign-in waits up to 10 s with "Loading
  models…", refreshes as models and providers arrive, and drops the integration filter when it still has no provider
  (#70165, #71258); the TUI keeps the last good `cli.json` when a save is caught half written. CLI: `auth login`
  prints the sign-in notice (#69536); `auth logout` waits for the global location's plugins (#70935); `plugin add`
  replaces another version of the same registry package in place, options and comments kept (#70872), and warns
  about a legacy CommonJS `./gui-experimental` bundle (#70591); the CLI config keeps its last good copy and an update
  over an invalid file fails with "Invalid CLI config" (#70336); `service stop` waits out the 10 s shutdown and 1.5 s
  log flush (#69720); a service killed by an illegal instruction gets the old-CPU hint (#70027); `serve` names the
  port's owner on Windows (`netstat`, `tasklist`) and a port in a Windows-reserved range (#72318); `run` wakes only
  for its tracked sessions (#71402); `stats` was already done by S4. Side by side: new `cli264` group (Go-active,
  extended Go-access and empty-balance errors). Not ported: the dialog's tight mode when even a raised dialog
  doesn't fit, and the spinner beside "Loading models…" (static text).
- **S7** (done): speech and transcription. **Routes:** `POST /api/experimental/generate/speech` (was 500) streams the
  audio as the provider makes it with the format's media type (`audio/mpeg` for mp3 or unset, `audio/wav`,
  `audio/pcm`, `audio/ogg` for opus, `audio/aac`, `audio/flac`, else `application/octet-stream`) and   `cache-control:
  no-store`; core reads the first chunk before answering, so a refusal is a 502 before any audio, and   sends the
  app's `User-Agent`. `POST /api/experimental/generate/transcription` (was 500) answers `{data: result}`   (`text`,
  `language`, `duration`, `segments`/`words` only when `timestamps` asked, `cost`, `tokens`, `native`), after
  2.6.4's checks (empty audio, a non-audio type, empty images); a listed transcription model with a non-transcription
  package and an audio-capable chat model transcribe through the language model (the verbatim prompt, language,
  `<transcription-context>`, images between context and audio only on image models, the audio between
  `<audio-starts>`/`<audio-ends>` with the reminder, a dedicated ASR model getting only the audio, Gemini and
  Interactions safety filters off, `x-opencode-session`, a content-filtered finish failing with its raw reason);
  timestamps on chat models, images on dedicated ones and a chat model without audio are refused before any request.
  The resolver maps `@opencode/ai/protocols/openai-transcription` to the OpenAI-compatible transcriptions entrypoint
  and refuses any other protocol package (UnsupportedModel). The one-shot retry resubmits only an attempt that made
  one request. The plugin context's `experimental.generate.transcription` runs in process with `Generate.*` tags.
  **Library (`oc-ai`):** `speech` (stream/generate) with the OpenAI (OpenAI-compatible, OpenCode), Google (Vertex),
  xAI, ElevenLabs, Cartesia and Deepgram protocols; `transcription` (generate, stream, and a queued route's start,
  status, result and cancel) with OpenAI (OpenAI-compatible, OpenCode), Google (Vertex), Deepgram, AssemblyAI and
  ElevenLabs; streamed media execution and framing in `route::media`; `media_type_extension`. Left by S6 and done
  here: Gemini media usage (#70200: tool-use prompt tokens, thoughts in the output, modality meters), AssemblyAI's
  unknown start status read as a running job (#70194), and a prepared upload's body query and `http.query` (#70187).
  ElevenLabs, Cartesia, Deepgram speech and AssemblyAI are library factories only (no package entrypoint), as
  upstream. **Tests:** upstream's ten recorded speech and transcription suites replayed (`oc-ai` `audio_recorded`,
  fixtures with audio cut to 48 bytes), `speech.test.ts`, `transcription.test.ts` and `xai-speech.test.ts`
  (`audio_protocols`, 35 tests), core's speech and transcription cases from `generate.test.ts` (`oc-core`
  `audio_generation_2_6_4`, 16 tests, with inline retry; the queued transcription retry tests need a resolver no
  catalog package reaches and are covered by the request counter), and the routes and plugin call   (`oc-backend`
  `audio_routes`). Side by side: the new `speech264` group is 3 of 3 identical against 2.6.4. Voice   (live/realtime)
  stays 500 by decision. Full fenced suite on the branch: 5075 passed, 0 failed, 14 ignored.
- **S23** (done): the Code Mode REPL's 2.6.4 changes, behind the `codemode_repl` opt-in. Engine (#69834, #70002,
  #70294): a REPL session has a real `globalThis` of its own, psychoscript 0.20.0's `globalObject` binding (`cell-0`,
  listed first, `lastUsedCell` 0 until a cell uses it): bare names read, `typeof` and write its own data properties
  once built-ins, host globals and the session's bindings miss; an accessor property is refused ("'x' is an accessor
  property of globalThis; use globalThis.x to reach it."), a write to a missing name stays "Unknown identifier", and
  `globalThis` can't be declared ("Cannot declare top-level 'globalThis' because it is the global object.") or
  reassigned; an unloaded `globalThis` answers a miss from the keys saved with it without loading; a session refuses a
  host global or binding named `globalThis`; a snapshot from a session without one (2.5.1's host seeded   `const
  globalThis = {}`) adopts a plain-object binding of that name, and refuses one that isn't a plain object.   Cells are
  TypeScript (a saved cell's source is parsed again as it was). A redeclaring cell loads the unloaded groups   it
  replaces first, 16 store reads at a time, inside its timeout ("Execution timed out after Nms.") and abort; a
  failed read fails the cell with the store's message. The snapshot's build id is `session-3` (its header says
  whether it has the global object; sources carry their TypeScript flag; islands their global keys), so rows saved by
  earlier ocd builds start the REPL empty. Host (#69721, #70216, #70217, #70218, #70513): no more seeded   `const
  globalThis = {}`; "untouched" means `lastUsedCell` 0; a warm REPL whose cells declared nothing is no longer   empty
  unless it replaced state it couldn't restore (a failed runtime swap in the same mode, or a current row that   didn't
  restore), which also drops the warm-empty reset notice (`fcm231_all_flags` loses it, as in 2.6.4); a blob read
  from SQLite checks the SHA-256 of what it decompresses, and a missing or corrupt blob fails the cell ("Missing|
  Unreadable REPL blob H: a saved variable can't be loaded anymore. Store what you need under a new name instead of
  reading or redeclaring it.") and keeps the saved state; zstd runs off the async runtime (`spawn_blocking`, the
  store's on the interpreter's thread); a revert, fork or removal landing while saved state decompresses or a runtime
  swap unloads fails the cell ("The REPL was reset while its saved state was loading. Run the cell again."), and one
  landing while a snapshot compresses keeps the row from coming back; rows from another mode or build aren't
  decompressed; a fresh session refuses an extension global named `globalThis`. The execute description's REPL line
  is 2.6.4's (#69821, #71719: "(redeclarable, no `globalThis` needed)" and "Returned values and logs enter
  conversation context; ..."). Corpus: `repl-0.20.0.json` (227 scripts recorded from 2.6.4 with
  `tests/recorder/repl-cases.ts`: 2.5.1's 182 re-recorded plus 45 new on `globalThis`, legacy adoption, TypeScript
  cells, typed arrays across saves and unloads, and grouped loads with a failing, hanging and aborted store; new ops
  `session`, `legacy`, `drop`, `storeMode`) passes with one skip (a 2.5.1-style `globalThis` that isn't a plain
  object, loaded lazily: upstream's cell rejects with the SnapshotError, ocd's fails with its words);
  `repl-0.16.0.json` and `tests/repl_0_16_0.rs` are retired as upstream retires them. Upstream's `repl.test.ts`
  ported: the bare-name `globalThis` test, the cold restore of a trimmed `globalThis`, a snapshot saved outside the
  REPL (plus a seeded 2.5.1-style one), the four race tests and the compressing-warm test (a test hook holds a
  session's next zstd call), the three bad-blob cases, the fork and unrestorable-row `isEmpty` changes. New
  side-by-side group `repl264` (4 of 4 identical against the 2.6.4 binary: bare-name `globalThis` across cells and a
  restart, TypeScript cells, no reset notice for a warm REPL that declared nothing, a corrupt blob failing only its
  cell); `repl246` and `repl251` are identical against 2.6.4 too, and `fcm231_all_flags` no longer differs in the
  warm-empty notice. Full fenced suite: 5013 passed, 2 failed, 14 ignored; the 2 (oc-ai `catalog_models_dev`:
  `a_read_spanning_a_refresh_is_not_memoized`,
  `serves_the_bundled_catalog_and_repairs_a_malformed_row_despite_fresh_metadata`)   pass alone (load-sensitive,
  untouched by this batch). Left: nothing of the REPL; `codemode_wait` (S24) and   `subagent_join` in Code Mode (S19)
  come later.
- **S18** (done): `subagent_join` core, off unless the flag is on, as in a release build (read per location: the
  drain's reading is kept for the busy period's settlement, a workspace session or a gone folder reads it off).
  Persistent shells (#71445): with the flag the shell tool (direct and Code Mode) takes `persistent` (described by
  `ShellPersistent.wording.marker`) and both descriptions gain the cleanup line before the session-ID line; Code
  Mode's output keeps `shellID` even with `codemode_shell_timeout`; `persistent: true` implies background and no
  timeout (also after the before hooks), is refused in automations ("Persistent shells cannot be started inside
  automations."), and marks the shell metadata, the job metadata and the job's recovery
  (`JobRecovery::Shell.persistent`, kept by restart reattach); the job list shows `persistent` after `command`; the
  input repair checks a call against the shell's definition as the location's flags shape it, so `persistent` is no
  longer dropped as an unknown key; the restart cleanup of a finished Code Mode call leaves persistent shells running
  unless their worker is dead. Held reports (#71464, #71864): `SubagentReport` moved onto the app; `prepare` is async
  and, with the flag, a succeeded turn of a reporting child whose subtree still owns work (`blocking`: unacknowledged
  background jobs other than persistent shells, pending user/synthetic steer or queue prompts in its subtree by
  `enqueued_seq` via `inbox::list_promotable`, then active non-stopping descendants, read after the inbox) is held: a
  live job is held (`Jobs::hold`, saving the report cursor as `afterSeq` in its row once), otherwise a held subagent
  job is started for the child; a held job's run stays open until its notice is acknowledged, it is released or
  cancelled. Held reports are rechecked when a quiet or teardown cancel settles (`Jobs::on_settled`, after the job's
  cancel hook), when an inbox row is cancelled (`App::cancel_inbox`, used by the inbox API and `stop_tree`), and when
  a held session goes idle; a settled held report (and any report under the flag) carries the final completed text of
  each turn since the cursor (`turn_final_assistants_after`, `subagent_texts`, `NO_TEXT` for a job with none) and
  never a still-running list. Subagent jobs get a cancel hook (`CancelMode` caller/quiet/teardown): cancelling an idle
  held child stops its tree and, for a caller's cancel, reports "Subagent cancelled". The `cancel` tool counts a
  running held job and prompts pending in the child's subtree as busy; the `subagent` tool's description and launch
  text say a report comes when the child goes idle. Restart: an unclaimed running subagent row whose child has the
  flag is held (not resumed, not suspended): its report state and job are restored (`Jobs::rehydrate`, keeping the
  row's notification ID and creation time) and then it is woken (deferred like other restart wakes) if prompts of its
  own wait, reported if nothing blocks it, or left held; a replayed row with a still-running snapshot drops the list
  when the child has the flag. `run` (#71445, #71528): this prompt's persistent shells are never waited on, and on
  exit (settled, failed or cancelled) they are cancelled with `quiet=true`. Without the flag nothing changes: the
  shell and subagent definitions, reports, the cancel tool and restart recovery are as before. Tests: oc-core
  `subagent_join` (new: wording, a held multi-turn report released by a quiet cancel, persistent-only work reporting
  at once, an idle held child cancelled, a grandchild's teardown and a grandchild's cancelled inbox row releasing the
  hold, narration left out, a direct child's held row with `afterSeq`, the cancel tool on a held child and on a
  pending grandchild prompt with and without the flag, restart rehydration reporting once with the row's ID and a held
  child with pending input woken, and a child's real persistent shell: listed and recovered as persistent, the report
  not waiting for it), `job_table` (persistent marker round trip and listing, unacknowledged and acknowledged, a held
  job open until acknowledged with its cursor, cancel hook before the settled listeners), `subagent_report` (async
  prepare); oc-tools shell (definitions with and without the flag) and subagent (wording) units; ocd `run` unit
  (persistent filter) and e2e (`run` not waiting on a persistent shell and cancelling it quietly). Side by side: new
  `join264` group, 3 of 3 IDENTICAL against 2.6.4. Left: Code Mode's side of the join (`agent()` children and workers
  joining owned work, join scripts after a restart, #71470's Code Mode parts) for S19; the `wait` tool's subagent
  wording (`waitOffered`) for S24.
- **S24** (done): the opt-in `codemode_wait` (opt-in only: `all` and `all_flags` leave it off; offered only with
  `full_codemode` and without `subagent_join`, upstream's `waitOffered`). New built-in plugin `opencode.tool.wait`
  (after `opencode.tool.cancel`; the built-in list is now 114) registers the top-level `wait` tool
  (`oc-core/src/wait_tool.rs`, a port of `tool/plugin/wait.ts`): no input; it returns the `<background-result>`
  messages already queued in the session's inbox (cancelling those rows; synthetic messages without a job stay), else
  holds the session's jobs with `Job.collect` until one ends, a steering user message or automation arrives (a queued
  prompt counts once promoted to steer; a pending automation steer ends it at once), or 4.5 minutes pass, and lists
  what is still running; Code Mode scripts, shells, images and videos come back inline (capped at 150 lines or 8,000
  UTF-16 units with the full output saved, keeping a shell's exit or kill notice after the preview via the job's
  `outputLength`), subagents stay unclaimed ("its result arrives as a <background-result> message.").
  `Job.collect`/`Job.deliver` (`oc-core/src/job.rs`): a claimed job's notifier sends nothing and only acknowledges its
  row (Code Mode report, shell notifier and restart reattach, image and video notifiers), a notice waits while a wait
  holds its job and goes out if the wait ends without claiming it, and concurrent waits claim a result once; the shell
  job's metadata gets `outputLength` when it settles. The wait-aware texts from S1, S2, S3, S18 and S22: shell
  `backgroundInstruction(wait)`/`backgroundParameter` (also on restart-settled calls), subagent description and launch
  text, image and video start hints (`startedHint`), the script receipts ("Do other work meanwhile, or call `wait`
  when you have nothing else to do; don't poll, sleep, or run it again.") and the execute description's background
  line; nothing changes without the flag. Tests: `oc-core/tests/tool_wait.rs` ports `tool-wait.test.ts` (registration
  under each flag mix, inline result and still-running list with no notice, a child session's own job, file results,
  queued results consumed, shell previews and exit codes, queued vs steered prompts, automation, the cap, concurrent
  claims, an interrupted wait letting the notice through); unit tests for the wait helpers, the shell, subagent,
  execute-description, receipt and image wordings. Side by side: new group `wait264` (catalog, nothing running, a
  background script returned inline, a subagent waited on). Left for later: the `wait` tool's interaction with
  `subagent_join` inside Code Mode (S19), since `wait` is never offered with `subagent_join`.
- **S21** (done): `session_asset` (#69730), off unless the flag is on in the server's base configuration (a project's
  config doesn't turn it on), as in a release build. `util/media.ts` ported as `oc_core::asset_media` (the asset
  extensions and document MIME types, `assetType` by MIME then by name in the host's flavor, `mentionedAssets` with
  backticks, links, `file://` URLs read as WHATWG does, `~/` given a home, paths rooted at the project or repeating
  its folder, a folder one part names applying to bare names in the next, never inside a fenced code block,
  `networkPath`). `core/session/asset.ts` ported as `oc_core::session_asset`: `extract` finds a message's drafts (sent
  files, path attachments, tool output files, `read` reads, `write` writes, also nested in Code Mode's `toolCalls`,
  separate part rows too, files a finished reply names, generated media from a completed notice with its `Saved N of
  M` forms), each placed at `part*1_000_000+item`; rows are keyed `file:<env>:<path>` where the file is there (checked
  through the session's environment, 10 s per check, a refused candidate tried next) else `sha256:<hex>` of the bytes,
  linked to the session's `blob_v2` row only when a ref still names it, IDs `<msgID>:<slot>`, times from their
  message. The index follows only sessions a client has listed: per-session writer with a pending queue drained in
  order, a gap or a move reindexes, settling events (execution succeeded/failed/interrupted) index the last reply,
  `synthetic`/`inbox.delivered`/`message.content.updated`/tool and step events index their message, `revert.committed`
  sweeps rows whose message is gone, rows a staged revert hides publish nothing; messages whose files couldn't be
  checked keep what was found and are retried by the next list, and by events only after 30 s; a cold environment is
  retried once ready, home paths after a failed home lookup. `experimental.session.asset` decodes `limit` (a positive
  integer) and `cursor` (`^\d+\.\d+$`) as 2.6.4 does (the generated decoder read them as strings), then the 503 while
  off, then 404 `SessionNotFoundError`, then the list (filters by source and message, distinct by key, type, order,
  keyset cursor, limit 100 by default, counts over the distinct rows before the type filter, `"counts": null` when not
  asked for, as 2.6.4 writes it). ocd has no remote workspaces, so a session in one lists its media by their bytes and
  keeps paths found before. Tests: `crates/oc-core/tests/asset_media.rs` (media.test.ts plus `file:` URL cases),
  `crates/oc-core/tests/session_asset.rs` (the 6 extract and 20 index cases of session-asset(-extract).test.ts on fake
  sandboxes, plus a committed revert), `crates/oc-backend/tests/session_asset.rs` (the 5 cases of
  server/test/session-asset.test.ts and the query checks). Side by side: the new `asset264` group is 3 of 3 identical
  against the 2.6.4 binary (first run: `"counts": null`, fixed), and `foundation264` stays 5 of 5. Still left: S20's
  `SessionBlob.stage` in `materializeAttachment` (the asset index doesn't need it).
- **S10** (done): MCP fixes, the local agent CLI and the provider corpus.
  - **MCP:** a tool's `inputSchema` reaches the model in schema order: `type`, `properties`, `required` (all strings),
    then the rest as sent (#69692; `tool_check::ordered_schema`), and a saved listing reads back in the same order,
    the tool's own keys too (name, title, description, inputSchema, outputSchema, annotations, execution, `_meta`).
    `read_mcp_resource` gives the model each text part as `[Resource <uri>]` and its text and each media part as a
    `[Resource <uri> (<mime>)]` line beside the file, keeps no content for a text-only resource (so the structured
    result is what the model reads), and a `skill://` URI of a server-hosted skill's file is refused with a pointer to
    `read` at that path (#69561). Resource reads are retried after transient failures like listings (#71473). A remote
    server that answers 404 or 410 after it was connected (a deploy) is restarted, not treated as gone; only a first
    start's 404 still means gone (#70207). The OAuth issuer check accepts Entra's `{tenantid}` template on a
    multi-tenant authority (`<origin>/{tenantid}/...` for a `<origin>/<tenant>/...` authority, nothing else), at
    discovery, at a rediscovery after a 401 and when refreshing through a saved discovery. A response to a request the
    client gave up on is only logged at debug level and never becomes the next disconnect's cause, and closing a
    connection on purpose forgets an earlier transport error (#72293). A request whose caller stops waiting (an
    interrupted tool call) now sends `notifications/cancelled` and forgets the request, as the SDK's abort does; it
    used to leave the request pending and tell the server nothing. MCP App permission cancels already answered 2.6.4's
    text; structured `isError` results (S13), SSE (S8), identity re-registration (S9) and the skills flag (S0) were
    done by their batches.
  - **The local agent CLI:** a spent plan's quota error carries the rejected window as its response body (the session
    error's `response.body`, `{status, rateLimitType, resetsAt}`; none for the CLI's own limit text without a window).
    Tool descriptions go to the CLI whole: ocd's 2,048-character cut and its "subagent list first" reordering are gone
    (#71009). Models are named the way other providers name them ("Claude Opus 5.5" from "Opus 5.5", #70093), carry a
    family (`claude-opus`, `claude-haiku`, ...; #70842), fall back to a 1,000,000-token window when the CLI reports
    none (#71151), and only an API-key account is priced. Anthropic's context-cap plugin now caps the subscription's
    aliases and resolved IDs. A chat measures its model's window with `get_context_usage` when its process starts and
    when it switches models (#71135; logged in, CLI 2.1.257 or later, sent before the prompt and never holding it for
    more than a second); a changed window is saved to the catalog and announced, in order, per config folder.
    `max_tokens` goes to the CLI for chats and compactions only when the model's config sets `limit.output` (#71162).
    `CLAUDE_CODE_AUTO_COMPACT_WINDOW` is kept out of the CLI's environment (S4's leftover). A turn that ends in an
    error (a spent plan, a failed request) now settles instead of ending interrupted: in 2.6.4 the turn completes on
    the failed result before the error part cancels the stream (2.5.1's was cancelled first, which ocd copied). So the
    next prompt, with no reply between its two inputs, no longer matches the saved history: the CLI is stopped and the
    chat so far is replayed into a fresh CLI session as one message, where ocd used to continue the same session with
    only the new input. The account rotation's hold flag, which only existed for that cancel, is gone.
  - **Provider corpus:** the four recordings 2.6.4 re-recorded that ocd copies are replaced (Alibaba and Moonshot
    image bytes and the GPT-5.5 image tool result with `detail: "auto"`; Anthropic's cache lookback with plain string
    tool results, #69902, which only the library's untyped results change: core always types its tool results). The
    new Interactions image recordings (4) and Meta's video recording are copied with their media cut to 48 bytes and
    replayed request by request (`video_recorded.rs`, which gains `image::start`, 2.6.4's `ai.image.start`). The
    async-tools and video-read recordings are library-only and not copied. All other copied recordings still match
    2.6.4.
  - **Tests (24 new, 1 extended):** oc-mcp `oauth.rs` (4, Entra), `client.rs` (3, from upstream's new
    `client.test.ts`), `resilience.rs` (2: the 404 restart and the resource read retry), the saved order (1); oc-tools
    `mcp_resource` (2); oc-core: whole descriptions (1), the output limit hook (2), names, caps and measured windows
    (3), a chat measuring its windows (`claude_agent.rs`, 1); oc-ai `video_recorded.rs` (5). Updated: the tool check
    and discovery unit tests, the resource read parts test, the quota test (its body), the text turn and rotation
    tests (their window reports) and the isolation test (`CLAUDE_CODE_AUTO_COMPACT_WINDOW`);
    `failures_become_stream_errors` now also checks the settled record and the next prompt's fresh CLI session with
    both inputs.
  - **Workspace suite:** 5,142 passed, 14 ignored and 1 failed: `goal_plugin` timed out under a load of about 11 and
    passes alone (before the failed-turn fix; after it the oc-core tests were rerun: 1,143 passed and 1 failed,
    `lmstudio_shares_discovery_requests_across_locations`, which timed out under load and passes alone).
  - **Side by side:** the new `mcp264` group is 2 of 2 identical against the 2.6.4 binary. The new `agentcli264` group
    (`agentcli264_windows`, `agentcli264_quota_body`) and `claude251_quota` differ only in `session.created`'s
    version; before the failed-turn fix the quota scenarios differed in the CLI's wire after the failed turn.
  - **Left for later:** Persistent-mode reminders and their instruction sync (`OpenAIPersistentRemindersPlugin`,
    `openai.persistent-mode`, S3's leftover) did not fit and stay open.
- **S19** (done): 2.6.4's `subagent_join` in Code Mode (#71470; off unless `subagent_join` is on, with
  `codemode_agents`). An `agent()` wait joins the work its child owns before reading anything: background jobs other
  than persistent shells (each awaited until acknowledged), notices pending in its subtree (a descendant its notice
  doesn't wake is resumed; one stopping, closed, reverted or that can't be resumed is skipped, without spinning) and
  active descendants, with no round cap. The answer is the final text of every turn since the attempt's task (a retry
  reads only its own attempt; a structured child is checked only after the join, and its reminder turn is joined too);
  a failed turn rejects at once, also one a background notice woke, and an interrupted child fails only its call ("The
  agent was interrupted (session X)"). A worker's `ask()` joins the same way and answers with every turn since the ask
  (read by sequence; shell and Code Mode notices with `resume: false` are taken as the worker's next turn); its
  `stop()` stops everything the worker owns, persistent shells included. The child's task drops the line telling it to
  wait for its background work. After a restart, a full Code Mode script resumed in a `subagent_join` session starts
  once held subagents are taken back, so its first live call sees their jobs; its call is still settled first. New
  `Coordinator::join` waits on a running execution without starting one. Ported: `codemode-agents-e2e`'s join cases
  (one test covering both flags, its 105-round case running beside the rest), and `subagent-join-restart`'s "registers
  its job before the resumed script waits" in ocd's terms. Not applicable: upstream adopting a kept `agent()` child's
  subagents across a restart (`durable-tool-restart`), since ocd saves no script while an `agent()` call runs. Side by
  side: `cmjoin264`, 3 of 3 identical. Nothing left for later batches (the `wait` tool's subagent wording was S24's).
- **S25** (done): the opt-in gateways and `identity_status`, each off unless its flag is on, as in a release. Portkey
  (#69096, #70161, #71237): `opencode.provider.portkey` after poe, "Portkey" in `/connect` by an API key (an optional
  self-hosted gateway URL in its form unless config or `PORTKEY_BASE_URL` names one) or `PORTKEY_API_KEY`; with a key,
  a gateway of its own or an authorization header among the provider's headers it lists the Model Catalog at
  `<gateway>/v1/models` (Portkey Cloud by default, paged by `offset` until `total`, 50 pages at most) with the key as
  a bearer token and in `x-portkey-api-key`, leaves out embedding, image, audio and video models, and fills the rest
  from the models.dev entry they route to (the maker's own first, `CATALOG_ALIASES`), named "<model> (@<slug>)"; a
  Claude model takes Anthropic cache breakpoints and no effort variants, others models.dev's efforts. Its request hook
  copies the bearer token into `x-portkey-api-key` unless a header sets it. Bifrost (#70178, #71229):
  `opencode.provider.bifrost` after azure, "Bifrost" in `/connect` by a virtual key with the gateway URL (required
  unless config or `BIFROST_BASE_URL` names it) or `BIFROST_API_KEY`; with a URL it lists `<gateway>/v1/models` (paged
  by `next_page_token`, 20 pages at most) with the key in `x-bf-vk` (a keyless gateway works too), fills
  capabilities from models.dev by provider (`gemini` as `google`, `bedrock` as `amazon-bedrock` and the like) then
  maker, and applies Bifrost's limits (input included) and per-token prices over models.dev's; configured models stay
  on Bifrost's package before discovery and after a refused key, so their requests show why. Its request hook moves
  a saved, environment or configured key from `Authorization` to `x-bf-vk` and leaves other bearer tokens (an
  identity's) alone; its response hook rewrites Bifrost's own 401/403 refusals ("Bifrost requires a virtual key.
  ...", "Bifrost refused the request: ... Check the virtual key in /connect, ...", "Bifrost denied the request:
  ..."). Both run on the gateway refresher (`provider_refresh.rs`) like Kong: identity headers as chat sends them, a
  sign-out dropping the discovered models, a refused key marking the connection `needs_auth` ("Portkey rejected the
  API key (HTTP n): ...", "Bifrost rejected the virtual key (HTTP n): ..."), the list kept while the gateway is down,
  rediscovery when the key, headers or URL change; `gateway::register_integration` now registers Kong, Portkey and
  Bifrost alike. `identity_status` (#71027): a provider that signs in through an OpenID Connect identity nobody has
  signed in to reports `experimental.status` `needs_auth` "Sign in with <name>" on its integration (none for a
  command identity, none with the flag off), and the TUI's `/connect` already shows it as "Sign in required →"
  (S17's fallback). Built-ins: 116, `POST_START` 94. Tests: `tests/portkey.rs` (20) and `tests/bifrost.rs` (21) are
  new, with unit tests in both gateways' catalog and core halves; `tests/identity.rs` gains 2 cases and replaces one
  with 2.6.4's; the TUI gains one. Side by side, the new `gatewayopt264` group is 3 of 3 identical, and
  `plugin_inventory` now lists both plugins where 2.6.4 does. Not ported: nothing of the   three; upstream's Portkey
  Cloud default is never contacted by the tests (a 127.0.0.1 stand-in throughout).
- **S26** (done): the two 2.6.4 TUI experiments, each off unless `true` under `experimental` in the TUI config, and
  listed in `oc_tui::config::EXPERIMENTS` ("Fold compactions", "Terminal result badges"). `compaction_fold` (#70462):
  a finished compaction with a summary (`canFold`; a running or failed one never folds) shows as `+ Compaction · …`,
  `− Compaction` when open; a click on the line toggles it and the line takes `text.base` under the mouse (hover
  tracked from mouse motion, `Click::ToggleCompaction`). "Toggle compaction summary" (`session.compaction.toggle`, in
  the palette only while one is on screen) acts on the lowest one on screen. High verbosity opens them; the reader's
  choice is kept per session (`compaction:<id>` in the view's toggles). Find opens the summary holding its current
  match (`foundMessage`, cleared by a toggle of it or a match elsewhere), counts a folded summary's matches from a
  hidden render (`· N match(es)` on `find.background.match`), and one that only Find held open stays open when Find
  closes. The scroll keeps the viewport's top line on its row through a fold or unfold (`app/compaction_fold.rs`: the
  top row and offset before the sync, put back after it with every row rendered; recorded after each draw for a
  session the cache no longer holds): a toggle keeps the reader's place, the compaction that ends the transcript
  opens from its start while the reader follows the bottom (a toggle there ends a Find jump that only left a short
  transcript's blank rows), and a summary that folds around its reader (completion, verbosity, Find moving on,
  coming back to the session) leaves them on its line; following the bottom or a Find reveal in flight is left
  alone. The compaction rule now gives an odd remainder's column to the left rule, as Yoga rounds it.
  `terminal-results` (#71422): OSC 7501 `Pending` gains `Done`/`Error`; an unread root (idle after any view) whose
  outcome is succeeded or failed and that has no running job reports `done`/`error`, the viewed session only while
  the terminal is unfocused; the root summary goes blocked, working, error, done (`N sessions failed`,   `N sessions
  done`). Tests: `app/experiments264_tests.rs` (session-compaction-fold.test.tsx's two tests, the   experiment off,
  what folds and the hover; session-tabs.test.tsx's three result tests), program-status.test.ts's   result ordering,
  the config experiments test, and session-find.test.tsx's 2.6.4 change (`**foo**bar` in a folded   summary: `1 of 2`,
  `· 1 match`, open for its match, folded again). Side by side in a pty (`tui_capture.py`) against   the 2.6.4 binary:
  folding, Find counting and opening, the palette toggle, clicks at the bottom and after a Find   jump with a short
  and a 40-step summary, all the same but for paths and durations, and one Find difference older   than this batch
  (2.6.4 shows "Jump to latest" after a jump to a match at the very bottom, ocd does not); OSC 7501   records for an
  unfocused success and failure the same, but for 2.6.4's moment of `idle` before the result, which   ocd shows only
  when a frame falls between the events (docs/PARITY.md). Left: Find's navigation-message "away"   state at the very
  bottom (an older Find gap, no batch).
- **S29** (done): OpenAI Persistent mode's session side (#70452, #70814, #70824), the follow-up for what S3 and S8
  left (no row in the plan table), and the Kimi prompt (#70123). Persistent mode is on, as in 2.6.4, whenever a
  session runs provider `openai` on variant `persistent` (S8's variant of `gpt-6.3-astra`, effort off).
  - **Instruction (#70814):**
    - The OpenAI plugin's sync keeps the session's `openai.persistent-mode` instruction entry in step: the
      `<persistent_mode>` text while the session's model (else its agent's, the default agent when it names none) is
      Persistent, removed otherwise. Turning it off reaches the model as the "no longer applies" update.
    - It runs as a prompt is prepared (a new `Sessions` prompt hook the engine installs, after the duplicate-ID
      reconcile and before a staged revert commits, so every prompt path syncs and the first step sees it) and on each
      `session.model.selected` / `session.agent.selected` (a bus subscription, so a switch mid-turn applies from the
      next step).
    - The entry reads and writes moved from the backend's store to `oc_core::instruction_entry`.
  - **Reminders (#70824):**
    - New built-in plugin `opencode.provider.openai.persistent-reminders` between `opencode.provider.openai` and
      `opencode.provider.openai-context-caps`.
    - Its step hook runs after the goal plugin's. Before each step of a root session with the entry, it records a
      24-hour deadline (renewed after 12 hours) and the time (at most once a second) as hidden synthetic messages with
      `openai.persistent-reminder` state `{clock, budget: {deadline, renewed}}`.
    - The state is read back from history, so a compacted window gets the whole budget and time again and the deadline
      carries on. Turned off, the model is told once "The previous reasoning budget and deadline no longer apply."
    - Its `context`, `compaction` and `generate` hooks send those messages as system (developer) text.
  - **#70452's session parts:** a title never uses the `persistent` variant, and an OpenAI switch to or from it is a
    `disabled` effort update.
  - **Kimi prompt (#70123, added to this batch by the lead):** `opencode.prompt.kimi` is back after
    `opencode.prompt.meta` (with the reminders plugin, two more built-ins and `POST_START` two higher). It appends
    2.6.4's short delegation note (`kimi.txt`) when the catalog family starts with `kimi`, or, with no family, when
    "<id> <name>" contains `kimi`. The prompt plugins now see the model's family and name (`ModelIdentity.family`; the
    context usage breakdown passes them too).
  - **Tests:**
    - New oc-core `openai_persistent`: provider-openai.test.ts's four Persistent tests (a fixed clock instead of
      `TestClock`), a subagent getting no reminders, and session-runner-message.test.ts's effort update; unit tests
      for the time format and the state's decoding.
    - New oc-backend `openai_persistent`: on and off end to end against a Responses mock.
    - optimize.test.ts's Kimi cases (by family, by id or name, kimiko and k3 ids left out) in oc-core's prompt unit
      tests, and Kimi in the Code Mode parallel-line test.
    - Built-in counts updated in oc-backend `plugins` and oc-core `openai_sign_in`.
    - Not ported: the randomized prompt-cache tear harness's reminder checks (`instructions/cache/`).
  - **Side by side:** the new `persistent264` group is 1 of 1 IDENTICAL against the 2.6.4 binary (clock and deadline
    times masked). It covers the requests with the variant on and then off, the instruction entries, the session's
    messages and the events (the reminders' `session.synthetic` left out, as their state carries the clock). The new
    `kimi264` group is 1 of 1 IDENTICAL: which of six configured models get Kimi's note, and where it sits.
  - **Suite:** full fenced workspace suite on the rebased branch: 5222 passed, 0 failed, 14 ignored (336 binaries).
  - **Counts:** S29 adds two pre plugins: 116 built-ins and `POST_START` 94 on main without S25 (oc-backend `plugins`
    115, oc-core `openai_sign_in` 116). S25 adds two as well, so with both: 118 built-ins, `POST_START` 96, and 117
    and 118 in those tests; whichever lands second recounts.
- **S28** (done): the release batch. ocd reports opencode 2.6.4 (workspace version, `--version`'s `(opencode 2.6.4)`,
  the server's version, the CLI golden and e2e tests); the release workflows already pinned `a448ad5`, and the
  comments now say `v2.6.4`. The plugin helper rebuilt from the pin reproduces the committed bundle (no "Requires the
  identities flag." texts); it changes only for the AI SDK fix below. The web UI archive packed from the 2.6.4
  release's own files (202 files, 69 MB unpacked) is byte-identical to the release's (a Rune Web source build needs
  the network); BUILDING.md and the ocd README say how. The harness masks versions up to 2.6.4. Side by side against
  the official 2.6.4 binary: two loaded shards with a release build (543 of 596), then fixes, every difference rerun
  alone with a debug build, the rest rerun on a quiet machine, and the 190 identical scenarios recording a failed tool
  call or `skill.updated` rerun, then the differences again with a fixed release build: **569 of 596 identical**.
  Fixed: a failed tool call keeps the failure's own message (2.6.4's step bounds `error.message`, #69535; webfetch,
  MCP skill and Code Mode repair-note cases, and on machines "Unable to execute command"/"Unable to read"), the skill
  State's baseline after the boot burst (no `skill.updated` when an MCP server connects without changing the skills),
  the AI SDK route's `http` hook request without `content-length`, and two harness masks (`config251_pairing`,
  `litellm251_flag_off`). Left (27): job/usage order, restart `seq`, parallel completion order (now also
  `loop_tool_error`), `cma245_script_end`, timing (`stop_retry_exhausted`, `run227_archived`,
  `fcm246_restart_background_script`), `readonly_fs`, `cli_help`, `push243_devices`. TUI: a Find (or message jump)
  that lands at the very bottom shows "Jump to latest" until a scroll, the bottom button or a sent prompt ends it
  (`navigationMessage`); checked in a pty side by side with 2.6.4. Docs: COMPATIBILITY.md, README, STATE.md,
  PARITY.md, BUILDING.md and the crate READMEs.
- **S30** (done): a tool that fails on a paired machine shows why again, a deliberate difference from 2.6.4 (the
  user's decision). S28 made a failed tool call keep the tool's own message, as 2.6.4's step does (#69535), which left
  a machine failure as only "Unable to read <path>", "Unable to write <path>" or "Unable to execute command: <cmd>".
  Now a machine's reason follows the tool's message: `Unable to read gpu:relative.txt: Machine paths are absolute or
  start with ~/: …`, `Unable to write gpu:/…/x.txt: gpu is offline, command not sent`, `Unable to read nowhere:/x: No
  machine named "nowhere".`, `Unable to execute command: true: Working directory does not exist on gpu: /…`. It covers
  read, write, edit, patch, glob, grep, `cd`, `machine.copy` and `machine.move` (everything that goes through
  `environment::machine_error`) and the shell's start on a machine (offline, lost connection, a start the worker
  refused, a missing or non-directory working directory). The session stores and the model sees the same message; the
  error's type still comes from the cause, and Code Mode, which reads the cause, is unchanged. Every other failure
  keeps 2.6.4's message ("Unable to fetch <url>", "Unable to load skill <id>", the Code Mode repair note, a local
  "Unable to read locked.txt"), and so does a machine's refusal of the path itself (a remote permission error), which
  2.6.4 treats like a local one. No side-by-side scenario turns `machines` on, so PARITY.md is unchanged; the Machines
  row of COMPATIBILITY.md records the difference. Tests: machine_tools.rs's four S28 assertions assert the reasons
  again, a new `a_tool_that_failed_on_a_machine_says_why` covers the shell with an unknown machine and an offline one,
  edit and glob offline, and the stored message; a unit test in file_access.rs checks the message and the kept type.
- **S31** (done): ported upstream 2.6.4's randomized prompt-cache harness (`packages/core/test/instructions/cache`:
  README.md, harness.ts, prompt-cache.tear.ts) as `crates/oc-core/tests/prompt_cache.rs`, with the README contract as
  the file's doc comment and a Testing note in docs/BUILDING.md.
  - What it drives: the real `Engine`, instruction sources and instruction state over one SQLite database, a mock
    OpenAI-compatible provider that records each request body, and a fake legacy Streamable HTTP MCP server on
    loopback. Seeded (SplitMix64) sequences of upstream's 23 actions with upstream's weights, 24 a run: steps (plus a
    turn whose `note` tool edits AGENTS.md and one whose `wait` tool lets 13 hours pass), Code Mode tool
    add/remove/pin/unpin/redescribe (top-level and namespaced), MCP attach/detach/instructions/flap, AGENTS.md, agent
    switches, context entries, Persistent mode on/off, next day, hours passing, Code Mode off/on, compaction, fork,
    revert, restart (a new `App` and `Engine` over the same database) and registration reorders.
  - Invariants after every step: prefix-stable, view-equals-truth, no-op-silence, restart-determinism (forks and
    reverted sessions held to the same), and reminders-bounded/-off/-visible/-renewed. Tool-definition and compaction
    rebuilds are counted, not failed.
  - Running: the default is four fixed seeds (25, 33, 47, 48) that between them take every action, about 35 s in a
    debug build here; `OCD_TEAR_SEEDS=<n>` runs seeds 1..n, `OCD_TEAR_SECONDS=600` or the `#[ignore]`d
    `prompt_cache_long` runs ten minutes, and `OCD_TEAR_SEED=<n>` replays one seed, printing each action, its model
    calls and the notices it sent. Seeds 1-170 pass.
  - Adapted: time is the engine's clock (`Idle::advance`), which `core/date` and the Persistent reminders now read, as
    upstream reads both from the runtime `Clock` (no change outside tests: nothing moves it there); it starts at the
    next local noon and also follows the wall clock, so a step that finds the date changed counts `core/date` as
    changed. Code Mode tools and `note`/`wait` are `Engine::extra_tools`. MCP attach/detach rewrite the location's
    config and `reload_location`; an instruction change reconnects the server. Code Mode off denies `execute` to the
    three agents in config and restarts. The OpenAI provider plugin is disabled, as upstream's harness doesn't load
    it. Compaction succeeds here (upstream's fake provider answers "ok" and every compaction there fails its
    template), so the port also meets a fork from before the parent's last compaction and a revert past one; both
    render a fresh baseline in 2.6.4 too (`projectFork`, `InstructionState.rewind`) and count as the compaction
    rebuild.
  - Left out: the `reviewer` agent's own instructions (agent instructions come only from plugins, and the test runs no
    plugin host; `reviewer` is a configured agent without them); "Plan plugin before or after the built-ins" (ocd's
    built-in plugins are native and run in a fixed order), so the reorder only rotates tool and MCP registration
    order; tear's shrinking and replay tokens (a failure prints its seed and the actions instead).
  - Fixed: on the first prompt after a restart, before the location's plugins activated, a disabled
    `opencode.provider.openai` still ran its Persistent sync and removed an entry set through the API; it now waits
    for activation (regression test in `tests/openai_persistent.rs`). Permission wildcard patterns are compiled once
    (`oc_tools::util::wildcard`), which made each request's tool selection about 0.5 s faster in a debug build.
