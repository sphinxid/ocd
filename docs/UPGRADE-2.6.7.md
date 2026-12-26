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
