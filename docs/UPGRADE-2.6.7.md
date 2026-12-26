# Catching up with opencode 2.6.7

[← Compatibility](COMPATIBILITY.md)

Status: under way (from 2026-12-25). ocd tracks opencode 2.6.4 ([UPGRADE-2.6.4.md](UPGRADE-2.6.4.md)), released as v0.6.0 and
v0.6.1 (main `4fa2764`). Upstream released 2.6.5 (`224ee6e`, Dec 19), 2.6.6 (`bd15a6c`, Dec 20) and 2.6.7
(`e78283a`, Dec 22). The target is 2.6.7. As before, the trees were compared tag to tag; `packages/desktop` (except
Rune Web), `packages/cli-rs` and `packages/ai-rs` (the opencode-native previews) are out of scope.

How it was planned: five read-only reviews of `v2.6.4..v2.6.7` (session core; tools, Code Mode and plugins;
providers, MCP and AI; server, protocol and what a release ships; TUI and CLI). Items two reviews found are counted
once. Opt-in features are ported, each off unless its flag is on, as in a release build.

## What changes upstream

- **Release**: nothing in the build changes (bun 1.4.4, OpenTUI 0.9.18, Rust 1.99.1, wasm-bindgen 0.2.129,
  psychoscript 0.20.0). Rune Web's archive grows from 202 to 286 files (split wasm chunks, WOFF2 fonts) and only needs
  repacking; the plugin helper must be rebuilt at the new pin (flag registry, events, ID generator, `never` schemas).
- **Database**: 78 → 80 migrations. `20261218030000_session_doorbell` (a `session_v2.doorbell` column and partial
  index; moves `wake_on_restart` marks into it) and `20261220221803_clear_env_secret` (empties `env_secret`, keeps the
  table).
- **API**: 217 → 214 operations, 633 → 628 schemas: the three `experimental.secret.*` routes go; `plugin.gui` gains
  `include=files` and a conditional `revision` (`Plugin.GuiFile`, `files`, `filesError`). Events 110 → 109
  (`env_secret.updated` goes).
- **Flags**: 29 → 26. Removed with their features: `env_secrets`, `idle_compaction`, `codemode_wait` (the `wait`
  tool). Graduated: `identity_status` (an OIDC provider with nobody signed in always reports `needs_auth`). Added:
  `litellm_gateways` (on in local/dev builds, so opt-in here). `ui` drops `env_secrets`; `optInOnly` becomes `todo`,
  `model_speeds`.
- **Catalog**: models.dev KV `v10` (frees `v9:`); the bundled catalog grows (11,014 → 11,507 models; `gemini-helium`,
  per-API reasoning lists, `disabled` effort on six `gpt-6.3-astra` Responses routes).
- **Session**: the durable doorbell (#67630) replaces `wake_on_restart`: every admission records its wake in SQLite in
  the same transaction, stops silence pending work, resume after an interrupt drains with `input` scope, and the
  restart sweep drains work admitted before a crash. An empty stop response continues (up to two synthetic
  continuations, then `empty-response`, #73539); the first streamed delta is published at once (#72486); IDs stay
  ordered past 4,095/ms (#74399); listing pending permissions doesn't boot an idle location (#72908); a prompt racing
  a session delete is a 404 (#73163); the question-tool guidance is reverted (#73580).
- **Tools and Code Mode**: a failed tool stores and shows its cause's message cut to the output limits (#72674,
  reversing what S28 matched in 2.6.4); Code Mode `tools.shell` output up to 1 MiB with no line cap
  (`full_codemode`, #74292); empty enums render `never`; no duplicate UnknownTool suggestion; `read.limit: 0` fails
  validation before permissions; stateless `llm()` (`codemode_agents`, #73209); GUI plugin files over the API and
  watched `./gui-experimental` folders (#73679, #73905).
- **Providers, MCP and AI**: Persistent on any Responses model declaring `disabled` effort (#74258); Azure and Vertex
  in `decision()` (#74378); LiteLLM enriched from models.dev, reasoning levels from `/v1/model/info` (#69752), a
  baseURL guard, and opt-in named gateways; Claude `thinking.display` `titles`/`updates` (#74847); MCP OAuth refresh
  fixes, and MCP headers only on same-origin OAuth (#72662: **ocd sends them to a cross-origin token endpoint
  today**); Bedrock `apiKey: false` (#70736); Chat Completions strict-template history and parallel index reuse
  (#74387); Anthropic `schema_enforcement_failed` (#73127); the local agent CLI's pooled web search process (#74882),
  bare tool names (#73106) and stateless `llm()` system prompts; keep the prior catalog when models.dev returns nothing
  usable; Gemini Helium default for the Google AI plan (#73058).
- **TUI and CLI**: `terminal.copy` `primary`/`both` (default `both` on Linux); Mini keeps `!` output with tools hidden
  and fixes wrapping (#74381); live session updates survive replays and concurrent reads (#74465); permission reads
  replace the list (#72910, an older ocd bug); `run` no longer hangs on queued unwoken prompts (2 s grace, #74358); ACP
  rework (persistent subscription, wakes streamed until the next prompt, per-prompt permission registry, nearest
  listener) and quota `-32003` (#73743, #74441). No CLI command or help changes.

## Batches

Estimates are agent days. Run at most four at once. "After" means rebase onto that batch, or wait for it.

| Batch | Scope | Days | After |
|---|---|---|---|
| S0 | Foundation: this plan as docs/UPGRADE-2.6.7.md; pins (`UPSTREAM_COMMIT` e78283a in both release workflows, BUILDING.md) and the plugin helper rebuilt at the pin; models.dev KV v10; flags: `litellm_gateways` key (no behaviour yet), `identity_status` graduated (gate always true); `plugin.gui`'s new schema in the OpenAPI document; a `foundation267` parity group. The three removed flags stay until S1. | 1.5 | — |
| S1 | Removals: `env_secrets` (core, redactor, shell redaction, the secret routes, OpenAPI 214/628, the event, migration 80 `clear_env_secret`), `idle_compaction` (keep the session clock the runner's idle struct holds), `codemode_wait`/`wait` (tool, guidance texts, job collect/deliver, `subagent_join` text); flag registry 26; tests, parity groups (`secrets251`, `wait264`, optin264's idle scenario), docs. | 2.5 | S0 |
| S2 | Doorbell core: migration 79 `session_doorbell`; coordinator `ring`/`peek`/`take`/`poke`, silenced starts, settlement re-check; every admission records its wake transactionally (~20 sites); stops silence pending work; resume drains with `input`. Rerun the `wake_on_restart` transfer at every boot (older binaries share the database). | 4.0 | S1 |
| S3 | Restart sweep: `abandonSubtrees`, the boot-time transfer, the final poke phase; restart, join-restart and subagent-report tests. | 2.5 | S2 |
| S4 | Runner and server fixes: empty stop response, first delta at once, ID ordering in the three generators (oc-schema, oc-server, oc-tui), permission list without booting, prompt-vs-delete 404. | 1.75 | S1 |
| S5 | Code Mode agents (opt-in `codemode_agents`): stateless `llm()` (caller's system text only, fresh session header, no affinity headers, only `model.request`/HTTP hooks, one-shot retry, usage on the parent), new guide and skill texts; the question-tool guidance revert (system prompt, Plan prompt, trinity.txt, question tool). | 1.75 | S1 |
| S6 | Failed-tool cause message (#72674): store and show the cause's message cut to the limits; check ocd's cause texts against upstream's; keep the repair note; the machine-reason format per the user's decision; side-by-side rerun. | 2.5 | S1 |
| S7 | Code Mode and tool fixes: `never` for empty enums, no duplicate UnknownTool suggestion, `read.limit` exclusiveMinimum, execute description wording (#74742), websearch configuration errors (#70497) and the hosted 402 text (#71400, missed in 2.6.0), subagents don't inherit a `persistent` variant. | 1.25 | S0 |
| S8 | Code Mode `tools.shell` 1 MiB (`full_codemode`): script output re-read up to 1 MiB with no line cap, `max_bytes` as a floor, optional line cap in capture. | 1.25 | S1 |
| S9 | GUI plugins: `plugin.gui` `include=files`/`revision` (512 files, 2 MiB each, 16 MiB total), watched `./gui-experimental` folders (ignoring `.git`, `node_modules`, `target`) feeding the revision, upstream's `gui.ts` run in the plugin helper. | 1.25 | S0 |
| S10 | Catalog and Persistent: compiled catalog and snapshot from 2.6.7, v10 shape, per-API reasoning lists, Gemini Helium default for the Google AI plan; Persistent on any Responses model declaring `disabled` effort (drop the openai-only gates), no subagent inheritance. | 3.0 | S0 |
| S11 | AI wire: Azure and Vertex decisions (registry 133), Claude `thinking.display`, Bedrock `apiKey: false` and settings isolation, strict Chat Completions history and parallel index reuse, Anthropic `schema_enforcement_failed`, keep the prior catalog on an empty models.dev answer. | 2.75 | S10 |
| S12 | LiteLLM: models.dev enrichment, `/v1/model/info` reasoning levels, the baseURL sign-in guard; opt-in `litellm_gateways` (named gateways, own sign-ins and catalogs). | 4.0 | S10 |
| S13 | MCP OAuth and credentials: MCP headers only on same-origin OAuth (fixes ocd's cross-origin leak); refresh invalidates in place after a 401, reads `code` error fields, retries `invalid_scope` without `scope`, no new refresh while closing; `?codemode=false` omitted for two hosts; `identity_status` side of credentials. | 2.5 | — |
| S14 | Local agent CLI: pooled web search process (5 min idle, 1 min startup and search timeouts), bare tool names, stateless `llm()` keeps caller system prompts, the `raw.cache_creation` usage removal. Stub CLI only. | 2.5 | S1 |
| S15 | TUI clipboard, Mini and `run`: `terminal.copy` `primary`/`both` (second selection written off the UI thread), Mini `!` output and wrapping fixes, `run` 2 s grace. | 1.5 | — |
| S16 | TUI live sync (#74465) and permission reads replacing the list (#72910). | 3.25 | — |
| S17 | ACP rework (#74441) and quota `-32003`. | 3.0 | — |
| S18 | Release: workspace version 2.6.7 and goldens, web archive repack, parity re-baseline (version mask, catalog groups, totals), README, COMPATIBILITY, PARITY, BUILDING, STATE. | 2.0 | all |

Total about 45 days. Waves: S0 with S13, S16 and S17 (they touch no foundation files); then S1, S10, S15, S9; then
S2, S4, S6, S7; then S3, S5, S8, S11; then S12, S14; then S18.

## Decisions

- *[D1]* (user, 2026-12-25): remove `env_secrets`, `idle_compaction` and `codemode_wait` like 2.6.7 (S1).
- *[D2]* (user, 2026-12-25): follow 2.6.7's failed-tool text; a machine failure shows the reason alone and S30's
  "<tool message>: <reason>" prefix goes (S6). No deliberate difference is left there.
- Lead decisions: migration 79 goes in with S2 (not S0), so main never clears `wake_on_restart` marks it can't read;
  the doorbell is ported in full; `litellm_gateways` is ported as an opt-in (the standing "port all opt-ins").

## Checks

Batch entries are added here as they merge.

- **S0** (done): the foundation. This plan is committed as docs/UPGRADE-2.6.7.md and linked from COMPATIBILITY.md.
  `UPSTREAM_COMMIT` is `e78283a` (tag `v2.6.7`) in both release workflows and in BUILDING.md. The plugin helper was
  rebuilt from that commit with bun 1.4.4. The build is reproducible: two builds give the same bytes (SHA-256
  `58ca6635…`), and a build at the old pin still gives the old bundle. Nothing was held back from the bundle, because
  all of it is safe. The rebuilt bundle has 2.6.7's flag registry, so the config plugins can read through the API no
  longer have `codemode_wait`, `idle_compaction`, `env_secrets` or `identity_status`, and they do have
  `litellm_gateways`. Its API client and event manifest no longer have `experimental.secret.*` or
  `env_secret.updated`, so a plugin can't reach the secret routes, as in 2.6.7. It also has `plugin.gui`'s
  `include`/`revision` and `Plugin.GuiFile`, the ID generator that keeps its order past 4,095 IDs per millisecond, and
  `never` for an empty enum. The helper's GUI loader is ocd's own (`loader.ts`), so serving the GUI's files is still
  S9's job.
  - The models.dev cache is `models-dev:v10:catalog[:<hash>]`, and the `v9` row (ocd's before) is freed at startup
    along with the older ones. The catalog's contents and shape are unchanged (S10's).
  - Flags: `litellm_gateways` is registered after `sqlite_fts` with 2.6.7's text. Like any ordinary flag it is off in a
    release build and on with `all`/`all_flags`. The config accepts it, but nothing reads it yet (S12).
    `identity_status` has graduated: its key is gone, so the config drops it like any unknown key, and a provider that
    signs in through an OpenID Connect identity nobody is signed in to always reports `needs_auth` "Sign in with
    <name>". `codemode_wait`, `idle_compaction`, `env_secrets` and the `subagent_join` text are unchanged until S1. The
    registry therefore still has 29 flags, and `ui` and `optInOnly` are 2.6.4's.
  - OpenAPI: `plugin.gui` gets the optional `include` (`files`) and `revision` query parameters and 2.6.7's
    description. `Plugin.GuiFile` is added, `Plugin.GuiBundle` gets the optional `files` and `filesError`, and
    `Config.InfoEncoded`'s experimental keys follow the registry. That makes 217 operations (the secret routes stay
    until S1) and 634 schemas. `generated.rs` was regenerated. `plugin.gui` decodes the new parameters (a bad
    `include` is 2.6.7's 400) and still answers without `files` (S9).
  - Not here: migrations 79 and 80 (S2 and S1), the workspace version, the web archive and the parity totals (S18).
  - Tests: the registry's order, descriptions and release defaults with `litellm_gateways`, and `identity_status`
    gone; `v2_6_7_experimental_flag_keys` (the key kept in order, `identity_status` dropped, a non-boolean rejected);
    the identity tests port 2.6.7's (the "flag off" test now checks that an old `identity_status` setting changes
    nothing, and the others no longer set it); the v10 key, and the v9 row freed.
    Workspace suite (fenced, with three other batches building): 5,285 passed, 15 ignored and 3 failed. All three
    pass when rerun alone, so they were load timing: `local_providers`' event order, `codemode_agents_join_owned_work`
    and the TUI's frame-cost check.
  - Side by side against the 2.6.7 binary (debug build): the new `foundation267` group is 4 of 4 identical. It
    covers the operation list (214 once the secret routes are masked), the event types, the `experimental` config
    keys in order, `plugin.gui`'s parameters, description and answer schema, the flag route under four
    `OPENCODE_FLAGS` values, the config keys, and `plugin.gui` with the new query (404 and 400). ocd's three flags
    that 2.6.7 removes, the secret routes and `env_secret.updated` are masked in the group until S1, which drops the
    mask. `gatewayopt264_identity_status` is identical against 2.6.7: both arms now ask for the sign-in.
    `catalog264_fetch_and_cache` and `catalog264_malformed_row` are identical; the group now reads the `v10` row and
    seeds a `v9` row, which both binaries free. `catalog264_bundled` still differs, because the bundled catalog is
    2.6.4's until S10. The harness masks version 2.6.7.
  - Left for later: S1 removes the three flags (and their masks in foundation267), the secret routes and the event;
    S9 serves `include=files`; S10 the v10 catalog shape and contents; S12 `litellm_gateways`; S16 the TUI test that
    still names `identity_status` in a comment; S18 the version, archive, parity totals and the catalog groups'
    re-baseline (catalog251 still names `v9` in its docstring). `oc-ai/tests/catalog_models_dev_upstream.rs` and
    BUILDING.md's test checkout still name `opencode-2.6.4`, because that test compares ocd's normalizer with 2.6.4's
    (S10 moves it).
- **S13** (done): MCP OAuth and credentials (providers-mcp-ai rows 15–18, batch P4).
  - Headers to the server's origin only (2.6.5 #72662), its own commit first: a remote server's configured `headers`
    (often secrets, such as Cloudflare Access tokens) were sent by ocd on refresh with every OAuth request, including
    discovery and the token request at an authorization server on another origin. `Fetcher::for_server` now merges
    them only into requests whose origin equals the server URL's, and both a connection's refresh (`connect_provider`)
    and a login (`authorize`, whose probe no longer adds them itself) use it. User-visible: an authorization server
    elsewhere no longer receives the headers; a login's discovery and token requests to the server's own origin now
    carry them (as upstream).
  - Refresh after a 401 (#73776, #71723, #69605, #71902): a refused refresh invalidates the credential in place (no
    tokens, `expires` 0, `metadata.rejected`) instead of removing it, so no other saved account gets selected, and the
    next connect sends no refresh; a token endpoint naming the OAuth error in `code` (with `description`) instead of
    `error` is read as that error; an `invalid_scope` refresh is retried once without `scope` (the saved scope is
    kept); once a connection closes (`ConnectionAuth`, one per connection), its requests reuse the token last sent and
    a 401 refuses without a refresh, so the legacy session's DELETE can't start a refresh.
  - Credentials (#74368): `OAuthValue::invalidated`/`is_invalidated` moved to oc-ai's credential layer (identities use
    them); any sign-in now removes the invalidated rows of its integration and, without a label of its own, takes the
    replaced row's label (a shared sign-in still replaces every row).
  - Codemode hosts (#74439): `agenttools.wolfram.com` and `mcp.launchdarkly.com` are dialed without `?codemode=false`;
    the dial URL is now `connection::dial_url`, tested with upstream's quirks table without connecting.
  - Tests: oc-mcp tests/oauth.rs (refresh and login with a cross-origin authorization server never receiving the
    header, both shown to fail with the origin check removed; invalidated in place, `code` errors, another account
    kept unselected, scope retry, legacy DELETE with the last token, shown to fail without the closing guard; existing
    sign-out tests now expect invalidation), tests/http.rs (manager sign-out keeps the row invalidated), fetch.rs and
    connection.rs unit tests (origin merge, `code` rename, dial URLs), oc-ai credentials_integration.rs (the ported
    integration case). Every OAuth and MCP server is a loopback mock; the Wolfram and LaunchDarkly cases only build
    URLs.
  - Full fenced suite (`cargo test --workspace --no-fail-fast`, CARGO_BUILD_JOBS=2): exit 0, 336 test binaries, 5297
    passed, 0 failed, 15 ignored.
  - Side by side: new group `mcpauth267` (scripts/parity/mcpauth267.py, in PARITY.md) 4 of 4 identical against the
    2.6.7 binary; `mcp227` and `auth230` 10 of 10 identical against 2.6.7.
  - Left for later: `identity_status` graduation itself (flag key, gate always true, flipping the oc-core identity
    tests and the TUI test) is S0's; nothing of it is touched here. Row 13 (the LiteLLM sign-in bound to its proxy) is
    S12's.
- **S17** (done): ACP rework (#74441) and quota `-32003` (#73743), in `crates/ocd/src/acp.rs`.
  - Quota: a session failure named `provider.quota` (from `session.execution.failed` or `session.step.failed`) answers
    JSON-RPC `-32003` with the bare message and the same `data` (`service`, `errorName`, `status`, `retryAfterMs`);
    every other failure keeps `-32603` "Internal error: …" (`AcpError::service_failure`).
  - Turn engine rewritten after 2.6.7's `turn.ts`: one event subscription per attached session (`Sub`: a queue with
    `prompt`/`replied` markers, an ask registry, one ask worker) that outlives the prompt. After the response a
    background consumer streams it until the next prompt, which drains it to its marker and reuses its queue, asks and
    worker; events before the new prompt's own `session.inbox.delivered` go to the background consumer, after it the
    prompt inherits its children, shells, asks and tools. A slash command with an active background consumer is
    submitted without taking it over. The subscription closes when a prompt fails before any terminal, when a prompt
    cancelled before anything started has no pending work (children kept for the next prompt), when the feed ends, and
    synchronously on `session/close`, `session/delete` and re-attach.
  - Ask registry (`Pending{session, tool, prompt, settled}`): only a root ask not raised by a completed call holds the
    prompt's response (the turn reads on for the background until it is answered); a `session.tool.success` with a
    `metadata.jobID` detaches its asks; `session.execution.interrupted` withdraws the session's tool asks; a cancelled
    prompt answers only its own asks with the fallback; settled asks are not asked or have their request cancelled
    without a reply.
  - Nearest listener: each subscription keeps a depth map of its descendants (indexed from `session.created` for every
    listener before the event is queued); a descendant's permission or form is asked only by the closest attached
    session, and once across listeners.
  - User-visible: after `end_turn` (or a cancel) ACP clients now see the turns that wake the session (MCP events,
    media completions, notices, `/goal` rounds) without a tracked child or shell; a wake still running when the next
    prompt is sent streams until that prompt starts; `/review`-style commands no longer cut a running wake off; a
    background script's or image job's permission no longer holds `end_turn`, and older child or wake permissions
    survive the next prompt and its cancellation; a directly prompted child session asks its own and its descendants'
    permissions and forms; an exhausted quota is `-32003`.
  - Tests: new wire harness `crates/ocd/src/acp_wire.rs` (fake opencode server on loopback with a driven event feed,
    the agent's JSON-RPC to an in-process client, generous 120 s deadlines and no fixed short timeouts), with 16
    ported cases: `permission.test.ts` (10, the image-job case's three rows in one), `turn.test.ts` (4),
    `prompt.test.ts` quota rows (with a `-32603` control) and "streams a later wake after cancelling…". Existing
    in-crate ACP tests (42 with these) and `tests/acp.rs` (5) pass. Full fenced suite (debug, load 12-18): 5301
    passed, 15 ignored, 2 failed under load that pass alone (oc-core `codemode_225`
    `progress_is_sent_at_most_every_100_ms`, `codemode_agents_join` `codemode_agents_join_owned_work`; neither touches
    ACP).
  - Side by side (debug build, 2.6.7 binary): `acp` group with the new `acp267.py` (`acp_267_quota`,
    `acp_267_wakes_after_end_turn`) **10 of 10 identical**; against 2.6.4 both new scenarios differ as expected.
  - Docs: COMPATIBILITY.md ACP row, PARITY.md `acp` row and a results paragraph; `acp267` registered in
    `scripts/parity/scenarios.py`.
  - Left for later: nothing in ACP. The `run` 2 s inbox grace (#74358, `run/noninteractive.ts`) is not ACP and is left
    to S15 (its plan row).
- **S16** (done): TUI live sync (#74465) and permission reads replacing the list (#72910), in `crates/oc-tui` only.
  - Store (`store/mod.rs`, new `store/live.rs`): `Event` gains `durable` (`aggregateID`, `seq`, `version`). Each
    session's transcript read in flight is a `MessageRead` (token, rows added/updated, parts changed, compaction
    fallback, missed/again). `message_read_begin`/`message_read_end` replace the app's direct `apply_read`: a read in
    flight is followed by one more when invalidated (`sync.run` semantics), and only the read whose token is current
    publishes, so evict and delete (`clear_transcript`) retire the active and the queued read. The publish merges live
    changes (`mergeAssistant` by tool ID or text/reasoning ordinal, newer/older retry attempts, running compaction,
    the compaction fallback that keeps the start's identity, rows added during the read kept beside the answer and
    outside the history window); streams of an open assistant updated during the read keep their prefixes, the rest
    become `reloaded` and wait for their full text. Events: text/reasoning addressed by ordinal (replayed starts
    ignored, gaps and missing parts re-read once, deltas only to the last open part of a streaming assistant);
    `tool.input.started` deduped, `tool.called` only from streaming, `tool.success` while streaming re-reads, a
    durable tool event for an unknown call re-reads; step starts ignored for a completed assistant or an older/equal
    `started`; compaction `ended`/`failed` deduped by `durable.seq`; a durable event naming an assistant the
    transcript lacks re-reads during a read; `clearRetry` marks the row changed. Older pages carry a request token
    (`OlderPage`), so a page taken from the same cursor before an eviction or delete cannot publish into the
    replacement (`owns()`).
  - Moves and forms: `session_read_begin`/`end` + `remember_read` (a `session.moved` during a session or family read
    wins over its answer); `form_read_begin`/`end` merge forms created, answered or cancelled while the list was in
    flight (an empty answer over none stores nothing).
  - Permissions (#72910): a session's permission read now replaces its list (`apply_permission_list`); before, ocd
    added to it, so a request answered elsewhere never cleared. An empty read over no list stores nothing.
  - App (`app/mod.rs`): `fetch_messages` goes through the read token (re-reads once when asked), `fetch_session` and
    the family children read apply racing moves, the per-session permission and form reads use the new store calls.
    `app/commands.rs` (timeline paging) passes the `OlderPage`.
  - User-visible: a transcript re-read (reconnect, revert, stuck tool) no longer drops text, tool results, retries or
    compaction settlements that streamed while it was in flight; replayed events no longer duplicate or rewind parts;
    a permission answered elsewhere disappears on the next read (route open or reconnect).
  - Tests: new `store/live_tests.rs`, 29 tests porting the 2.6.7 cases of `solid-data.test.ts` (22, with the
    text/reasoning and outcome variants as loops), `solid-compaction.test.ts` (1), `solid-eviction.test.ts` (5) and
    the TUI's `data.test.tsx` family permission/form sync (1). A mutation check (no live merge, no compaction seq)
    fails 10 of them. Updated: `streaming_assistant` and busy `retry_compaction_and_attention` (a restart needs a
    later `started`), the find fixture's streamed answer left open (upstream's own session-find fixture change), the
    fuzz event generator (random `durable`), reread tests (`OlderPage`).
  - Perf (debug, shared machine, `perf_bench`/`perf_flood_bench --ignored`): on_event throughput 94k deltas/s (main
    61k on the same machine), frame after delta 11–20 ms both (noise), flood key latency p95 89 ms (main 114 ms), all
    24 keys shown; `perf_frame_cost_independent_of_transcript_length` and `perf_flood_keys_responsive` pass.
  - Side by side (pty, `scripts/tui_capture.py` through the guard, 100x34, against the official 2.6.7 binary): a
    prompt typed into a new session (streamed reasoning, text and a `read` call, then reasoning and Markdown text
    after a stall), and the same turn reopened from a seeded session with `--session`: identical transcripts apart
    from durations, the work directory's name and the tab dot 2.6.7 puts before a reopened session (docs/PARITY.md).
    The races themselves cannot be set up in a capture.
  - Suite (fenced, `cargo test --workspace --no-fail-fast`, debug): 339 test binaries, 5316 passed, 0 failed, 15
    ignored (oc-tui lib 803 passed, 5 ignored). A first run while three other suites shared the machine failed four
    timing-bound tests outside this change (`local_providers` discovery, `account_models`, `stream`
    `default_port_counts_up_when_busy`, `perf_frame_cost_independent_of_transcript_length` at load ~18); each passed
    alone (perf frame: 16 msgs 12.9 ms, 1500 msgs 30.2 ms, budget 40 ms) and the clean rerun above had none.
  - Left: the location-wide permission and form lists (`sync_location`, ocd's own) still add to the store; the races
    themselves (a read overtaken by events, a missed `permission.replied`) are not reproducible in a pty capture, so
    they rest on the ported tests.
- **S15** (done): `terminal.copy` `primary`/`both`, Mini `!` output and wrapping (#74381), and the `run` inbox grace
  (#74358).
  - TUI (#32370, #75019): `terminal.copy` takes `manual`, `select`, `primary` or `both`; unset it is `both` on Linux,
    `manual` on Windows, `select` elsewhere (`config::default_copy_mode`). A drag release copies to the mode's
    selections (`select` clipboard, `primary` the primary selection, `both` clipboard then primary); Ctrl+C/Esc only
    dismiss and right-click doesn't copy under `select`/`both`, while `primary` keeps the manual right-click and
    Ctrl+C clipboard copies. `clipboard::write_to(text, selections)`: every selection's OSC 52 goes out at once (`p`
    target for primary), host tools `wl-copy --primary`, `xclip -selection primary`, `xsel --primary --input` (none on
    macOS/Windows); the first selection decides success, a primary-only copy is silent, and later selections' host
    tools run on a thread of their own so `both` doesn't stall the UI. Explicit copies stay clipboard-only. Settings
    row lists the four values with the platform default and the new keywords. Tests: `clipboard` tests (first
    selection decides, primary host tools, OSC 52 `p`), `app::catchup267_tests` (four values and default, release
    routing and reporting per mode with and without failures, primary/both right-click and Ctrl+C, explicit copies).
    Tests use the `TEST_WRITES`/`TEST_FAIL` seam; nothing touches the host clipboard.
  - Mini (#74381): `!` commands stay visible with tools hidden (`tool_transcript`); an entry after a pending spacer
    starts on a new line, so a reply's first line gets the full width; streamed text rows end their lines (`hithere`
    fixed); with tools hidden a finished reply renders whole, once, whether settlement reads it before or after its
    live text (`quiet_rendered`). Tests: footer `hiding_tools_keeps_shell_commands`, scrollback
    `a_reply_after_a_prompt_row_gets_the_full_width_for_its_first_line` and
    `text_streamed_in_several_commits_keeps_each_row_on_its_own_line` (vt100 terminal text),
    `mini_renders_a_quiet_reply_once_whichever_comes_first` (before/after); three scrollback goldens (`stream-md`,
    `quiet-full-reasoning-first`, `r9-reasoning-w60`) recaptured from 2.6.7's `RunScrollbackStream` (only
    `startOnNewLine` changes).
  - `run` (#74358): a job session's `session.execution.started` counts as movement; `background()` checks active
    before inbox and, with only queued inbox items, waits up to `INBOX_GRACE` (2 s) for an execution to start or end
    before giving up. Tests: `run::tests::an_inbox_item_nothing_wakes_stops_holding_the_run_after_the_grace`,
    `an_inbox_item_whose_execution_starts_during_the_grace_is_waited_on` (fake API, configurable grace).
  - Side by side (2.6.7 binary): new `run267` group 1/1 identical (pre-batch build hung until killed); `run227` 6/7
    with the known `run227_signal` timing. pty checks with `scripts/tui_capture.py` (no DISPLAY, no clipboard tools):
    OSC 52 writes and toasts identical for every copy mode; Mini `!` output, streamed rows and wrapping identical but
    for version and duration.
  - Docs: COMPATIBILITY (new "Copy on select and Mini (2.6.7)" row, "Scripted runs"), PARITY (`run267` row, results),
    spec 01/07.
  - Left: T2 (`gemini-helium` sign-in default) is S10's; nothing else.
- **S1** (done): removes the three experiments 2.6.7 drops (#74135 `env_secrets`, #74413
  `idle_compaction`, #74716 `codemode_wait` and its `wait` tool) and adds migration `20261220221803_clear_env_secret`.
  - Changes: the flag registry goes from 29 to 26 keys, in upstream's order and with its texts. `subagent_join` now
    reads "Let subagent work join before it reports: mark a shell persistent to keep it running after its session
    reports."; `ui` is [full_codemode, mcp_apps, sidebar_multi_select, no_project] and the opt-in-only list is [todo,
    model_speeds]. Gone with `env_secrets`:
    - the `opencode.tool.env-secret` plugin, `request_secret`, the shell environment, the redactor and the shell
      output scrubbing;
    - the `core/secrets` instructions, `Config.Patch.env_secrets` and the three `experimental.secret.*` routes;
    - `env_secret.updated` (109 event types); `assets/openapi.json` is now upstream's (214 operations, 628 schemas)
      and `generated.rs` is regenerated. Gone with `idle_compaction`: the idle timers, windows and resume, the step's
      cache window, usage `cache_ttl`, the AI SDK's raw cache-write lifetimes and the local agent CLI's `creation`
      usage. The runner's `Idle` keeps only the session clock that `core/date`, Persistent reminders and the summary
      cache-age guard read. Gone with `codemode_wait`: the `opencode.tool.wait` plugin and tool, the wait guidance,
      job collect, deliver and annotate, `ToolConfig.wait_offered` and the wait-only texts. The shell, image, video,
      subagent and Code Mode texts are always the non-wait ones. Migration 80 runs `DELETE FROM env_secret` and keeps
      the table, which brings the count to 79 without S2's doorbell migration.
  - User-visible: 2.6.7 treats these keys as unknown, and ocd now does the same.
    - A config or `OPENCODE_FLAGS` that names any of the three flags drops it silently.
    - `PATCH /api/experimental/config` doesn't write `env_secrets`.
    - `/api/experimental/secret` answers an empty 404.
    - Stored secrets are deleted on first start. The `env_secret` table stays.
    - No `wait` tool, and no idle summary.
  - Tests:
    - oc-config: registry order, count and texts, the ui and opt-in lists; the 2.6.4, 2.6.7 and 2.5.1 normalize tests
      (the removed keys are dropped without a diagnostic); `update_sets_and_clears_the_mcp_apps_flag`.
    - oc-storage: `clear_env_secret_empties_the_retained_table`, ported from `database-migration.test.ts`. Migration
      counts are 79, and the 2.6.4 schema fixture test adds the new id.
    - oc-backend: `the_secret_routes_are_gone` (GET, PUT and DELETE give 404 with or without `env_secrets` in config;
      a PATCH writes nothing), plus the v2_4_3 and v2_6_4 flag route data.
    - oc-server: op count 214, validate.
    - restart_daemon: the second part is `BACKGROUND_INSTRUCTION`, from `session-execution.test.ts`.
    - Deleted: `env_secrets.rs`, `tool_wait.rs`, `idle_compaction.rs`, and the wait-wording, redaction and idle unit
      tests. Full fenced suite: 5,287 passed, 4 failed, 15 ignored (336 result lines). All 4 failures were plugin
      counts and the pre/post split after the two removed built-ins (`POST_START` 96 -> 94, 118 -> 116 built-ins, 117
      -> 115 listed). After the fix, and after clearing stale fingerprints, the three targets pass when rerun alone:
      oc-backend `plugins` 32/32, oc-core lib 438/438, `openai_sign_in` 9/9.
  - Side by side with the official 2.6.7 binary: `foundation267` is **5 of 5 identical** with S0's masks dropped. That
    includes the new `foundation267_removed`: the secret routes' empty 404 (also with `env_secrets` on in a
    directory), a config naming the removed keys, booleans or not, and four PATCH calls naming them. `secrets251` (6)
    and `wait264` (4) are retired, bringing the suite to 596 scenarios; optin264 never compared idle compaction and
    keeps 3. COMPATIBILITY, PARITY and the README are updated.
  - Left for later:
    - Whoever owns #73160 (`hasConfigPath`: a null delete of a missing key is a no-op) should port upstream's "ignores
      null deletions for missing keys when updating an empty config" test.
    - Migration 79 `20261218030000_session_doorbell` is S2's. Its id goes before mine in `migration_ids.txt`, and the
      counts become 80.
    - Upstream's "ShellTool.notify persistent shells" reattach test is not ported. ocd's reattach never gated on a
      subagent's report or added `persistent` to the notice, so the behaviour already matches.
    - `foundation251`, `config251_patch_flags` and `foundation264` still exercise the removed flags against their own
      binaries, so they now differ there.
- **S10** (done): the models.dev catalog has 2.6.7's v10 shape and contents, and Persistent mode is on for any
  Responses model that declares `disabled` effort.
  - Catalog: `assets/models-dev/compiled.json` is the compiled catalog the 2.6.7 binary embeds (332 providers, 11,507
    models, 32 speeds lists, 55 dated prices; extracted from the binary's `{base, dateCosts}` literal without running
    it, the same extraction reproduces 2.6.4's file byte for byte), and `snapshot.txt` is 2.6.7's committed raw
    catalog (11,944 models). Each API's own `capabilities.reasoning` (decoded like the model's, with its declared
    default; an API whose reasoning doesn't decode is skipped) decides the model's variants and default variant, so
    OpenAI's and Azure's GPT models on Chat Completions routes lose the efforts their route doesn't list. The Azure
    and Vertex decision entrypoints join the package lists (`CATALOG_PACKAGES` now matches 2.6.7's 133 generated
    entrypoints plus the alias, and `BUILDS_OWN_URL`), so a fetched or snapshot catalog keeps `gemini-decision-2` as
    the bundled one does; their request side is S11's.
  - Persistent (#74258): `openai-responses` and `open-responses` variants map `disabled` to the `persistent` variant
    (`Variant.persistent()`), which OpenCode's, Azure's and OpenAI's `gpt-6.3-astra` and `gpt-6.3-astra-healthcare`
    (and their fast modes) offer in the bundled catalog. The new `oc_ai::catalog::persistent` (plugin
    `opencode.provider.openai.persistent-reminders`, after the OpenAI plugin) keeps the original picker for older
    catalogs: OpenAI's `gpt-6.3-astra` gets the variant unless it has one or runs on a Chat Completions package; the
    OpenAI plugin no longer adds it. The instruction sync moved to that plugin's ID, and Persistent mode is on for a
    `persistent` variant on `openai`, or on another provider when the catalog model's `persistent` variant has
    `reasoningEffort: "disabled"`. A switch to or from `persistent` is a `disabled` effort update on any provider.
  - Google AI plan (#73058): Gemini Helium is listed first and is the default for new sessions and the TUI's pick at
    `high` right after the sign-in.
  - Tests: models.test's per-API reasoning cases (`acme-responses` `["high", "persistent"]`, `acme-chat` `["low"]`),
    the bundled catalog's counts and Persistent models, a new `v10_cases_normalize_like_upstream` and the bundled
    compiled catalog on four days (one more for 2.6.7's January prices) against upstream's normalizer, both now on the
    2.6.7 checkout (`catalog_models_dev_upstream.rs`, BUILDING.md); provider-openai's gateway Persistent sync (a
    configured provider whose `persistent` variant turns effort off, and one that keeps an effort), the Persistent
    plugin's disable switch (and the OpenAI plugin's no longer stopping the sync), session-runner-message's opencode
    effort update; provider-google-ai-plan's Helium order and default, and dialog-model's sign-in default in the TUI.
    The prompt-cache harness turns only the instruction sync off (`Engine::persistent_sync_off`), as upstream's
    harness host refuses its writes.
  - Workspace suite (fenced): 339 test binaries, 5,315 passed, 1 failed, 15 ignored; the failure, `oc-tui`
    `app::perf::perf_frame_cost_independent_of_transcript_length` (54 ms against a 40 ms budget while three other
    batches built), passes alone. An earlier run cut short by its timeout had `oc-core`
    `browser::stream_mux::tests::a_silent_peer_times_out_and_pings_are_sent_meanwhile` fail once; it passed in the
    full run and alone.
  - Side by side with the 2.6.7 binary: the new `catalog267` group is 3 of 3 identical (the bundled Persistent models
    and Chat Completions efforts; per-API reasoning from a mock models.dev with the legacy picker, also with the
    plugin disabled; Persistent mode on OpenCode's `gpt-6.3-astra`). `catalog264` 3 of 3 (`catalog264_bundled` now
    identical), `catalog251` 2 of 2, `persistent264` 1 of 1. `google251` 4 of 5: `google251_plan_requests` differs
    only in prompt and tool texts other batches port (question tool description and harness line, `read.limit`'s
    `exclusiveMinimum`, the `execute` description); `google251_signed_in` lists Helium first in both.
  - Left for later: S7, subagents not inheriting a `persistent` variant on any provider (oc-tools `tools/subagent.rs`
    still drops it only for `openai`; upstream's `subagent.ts` drops the openai check); S11, the Azure and Vertex
    decision request side (`decision_model` arms; the package names are listed here), the empty-catalog rule (#74828,
    `isSnapshotArray` with `length > 0`); S18, the catalog groups' docstrings and the COMPATIBILITY/README counts it
    re-baselines. `needsSpeeds` (#74836) is a performance refactor with no observable change and is not ported.
- **S9** (done): GUI plugins: `plugin.gui` `include=files`/`revision` and watched `./gui-experimental` folders
  (tools-codemode-plugins rows 15–16, #73679, #73905).
  - Helper: upstream's `packages/core/src/plugin/gui.ts` (`readGuiFiles`) is now bundled into host.js unchanged
    (build.ts resolves its `@opencode/util/fs-util` import to src/fs-util.ts, upstream's `FSUtil.contains` alone, so
    the globbing and Effect nodes stay out). loader.ts follows 2.6.7's `loadGui`: a local plugin's GUI revision is
    `sha256(JSON.stringify([revision, manifestHash, guiFiles]))` and the folder is watched with `[".git",
    "node_modules", "target"]` (the `watch` notification now carries `ignore`). A new `gui.files` request runs 2.6.7's
    `Plugin.gui` file branch (read → `filesError` with the base revision, else `sha256(JSON.stringify([revision,
    files]))`, files left out when the caller's revision matches). host.js rebuilt at the 2.6.7 pin with
    scripts/build-plugin-host.sh; two builds give identical bytes (sha256 `70190880…992161da1`).
  - Rust: `HostEvent::Watch` gains `ignore`; oc-core `Plugins` watches such a folder as a tree (`gui_trees`), every
    folder below it except the ignored entries of the folder itself (parcel resolves literal `ignore` paths against
    the watched folder, so a nested `node_modules` is still watched, as upstream), new subfolders included; a change
    there reloads the locations whose local targets hold it (compared through the real path too). `Plugins::gui` is
    async and takes `include_files`/`known`; backend.rs passes `include=files` and `revision` (an empty `revision`
    counts as none, like upstream's truthiness check). If the helper call fails the answer carries its message in
    `filesError` (ocd only; upstream's reader never fails).
  - User-visible: `GET /api/plugin/gui?include=files` returns the folder's UTF-8 source and asset files (Rune Web
    2.6.6+ and remote clients need it), with the 512-file / 2 MiB / 16 MiB limits and upstream's three `filesError`
    texts; any GUI file edit in a local plugin announces `plugin.updated` without restarting the server entry. Every
    GUI revision changes once on upgrade (the hash input gains the files).
  - Tests: oc-backend tests/plugins.rs `local_plugin_gui_manifest_is_served_and_reloads_alone` (upstream's
    plugin.test.ts additions: files with `plugin.toml`, matching revision without files, 2 MiB `filesError`, the GUI
    script edit publishing `plugin.updated` without restarting) and new `gui_files_are_filtered_sorted_and_capped`
    (kept filter, links, invalid UTF-8, UTF-16 sort, the hash byte for byte, all three limits at their boundaries);
    oc-plugin tests/sidecar.rs `gui_only_and_tui_only_packages` (the watch with `ignore`, `gui.files` with and without
    a known revision); oc-core unit test `a_gui_folder_watch_leaves_out_its_vcs_dependency_and_build_folders`.
  - Side by side against the 2.6.7 binary: new group `gui267` **3 of 3 identical** (`gui267_files`, `gui267_limits`,
    `gui267_watch`); `foundation267_plugin_gui` and `server264_plugin_gui` identical. PARITY.md: row, results
    paragraph, `## Scenarios (609)`. COMPATIBILITY.md: Server plugins row.
  - Left for later: nothing in S9's scope. (The permission-list guard in the same report's T5 suggestion, row 17, is
    not S9's row.)
  - Full fenced suite (after clearing the workspace crates' fingerprints left by the reused S16 target): 5,313 passed,
    3 failed under load, all three passing alone (oc-core `browser::stream_mux::…a_silent_peer_times_out…`, oc-core
    automation_event `moves_an_open_watchs_expiry…`, oc-tui `perf_frame_cost_independent_of_transcript_length`). The
    side-by-side runs above were repeated with the rebuilt binary: still identical.
- **S7** (done): Code Mode and tool fixes.
  - Code Mode: an empty enum renders `never` in signatures (#74435, oc-codemode tool_schema.rs); an UnknownTool
    diagnostic whose suggestion would read the same as the attempted name quotes the attempt as an expression
    (`Unknown tool 'tools.tools.shop.show'. Did you mean tools.shop.show?`, #74479, tool_runtime.rs); execute's
    description uses 2.6.7's `fetch` line, plain and full (#74742, execute_tool.rs). The `wait` variants are left as
    they are for the removals batch.
  - `read`: `limit` has `exclusiveMinimum: 0` in schemas/read.json (#73502), so `limit: 0` fails validation ("Invalid
    arguments for tool \"read\": - limit: Expected a value greater than 0 …") before any permission; the Code Mode
    signature says `@integer @exclusiveMinimum 0`. The in-execute check stays (upstream keeps it too).
  - `websearch` (#70497): no provider (none at all, or the consent form's choice not listed) gives "No web search
    provider is configured. Connect a provider or set a search API key (https://opencode.ai/docs/websearch).";
    disabled (selection `false`, a disabled `default()`, or the consent form's "Disable web search") gives "Web search
    is disabled. Set websearch.provider or choose a provider to enable it.", both `tool.execution`. A 402 from the
    hosted `opencode` provider gives 2.6.0's "OpenCode Web Search requires payment (HTTP 402). Check workspace credits
    in Console → Settings → Billing or choose another websearch.provider." (#71400, missed in 2.6.0).
  - `subagent`: a new child never inherits its parent's `persistent` variant, whatever the provider (#74258; the
    `provider_id == "openai"` check is gone from subagent.rs).
  - Tests: oc-codemode tests/tools_2_6_7.rs (signature.test.ts "renders an empty enum as never", tool-paths.test.ts "a
    display-prefixed walk points to the extra tools segment"); oc-tools tests.rs `read_rejects_a_zero_limit_before_
    reading` (now the schema's validation message and definition), `websearch_reports_safe_http_failures_with_the_
    attempted_provider` (the 402 table), `websearch_explains_disabled_and_missing_provider_configuration` (both new
    tool-websearch tests plus the consent "disable"), `subagents_do_not_inherit_a_persistent_variant`
    (tool-subagent.test.ts, across providers); oc-core codemode.rs and full_codemode.rs (execute wording, read's Code
    Mode signature).
  - Side by side: new `tools267` group (scripts/parity/tools267.py; fake_mcp.py gains `--never`), **5 of 5 identical**
    against the 2.6.7 binary; against 2.6.4 the definitions, Code Mode and consent scenarios differ where 2.6.7
    changed. "No web search provider…" isn't reachable through the API (the tool is hidden without providers; the
    consent form accepts only listed providers), and the 402 text and subagent variant need a Console sign-in or a
    model with a `persistent` variant: unit tests cover those. PARITY.md row, results paragraph and `## Scenarios
    (611)`; COMPATIBILITY.md Built-in tools, Code Mode and Subagents rows.
  - Full fenced suite: 5,317 passed, 2 failed, 15 ignored; both failures are timing tests under load (oc-core
    codemode_225 `progress_is_sent_at_most_every_100_ms`, oc-tui `perf_frame_cost_independent_of_transcript_length`,
    load average about 12) and pass alone.
  - Left for later: nothing in S7's scope. S10 owns Persistent on the provider/variant layer (the subagent change here
    only drops the openai gate).
