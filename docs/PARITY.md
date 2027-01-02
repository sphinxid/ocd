# Differential parity: upstream opencode v2 vs ocd

Upstream reference: since the 2.6.7 catch-up's release batch (2026-12-26), for every group, the official opencode
2.6.7 release binary for Linux x64 (tag `v2.6.7`, commit `e78283a`, checksum-verified; reports `2.6.7`, channel
`latest`, and serves its web UI, Rune Web). Port: `target/debug/ocd`, or for the release batch's run
`target/release/ocd` (workspace version 2.6.7 since that batch, channel `latest`, with the 2.6.7 release's web UI
embedded). The 2.6.7 catch-up's own groups (`foundation267` to `agentcli267`) used that binary from their first run
(2026-12-25). From 2026-12-21 to 2026-12-25 every other group ran against the official 2.6.4 release binary (tag
`v2.6.4`, commit `a448ad5`), with ocd reporting 2.6.4; the 2.6.4 catch-up's own groups (`foundation264` to `kimi264`)
used it from 2026-12-20. From 2026-12-16 to 2026-12-21 every other group ran against the official 2.5.1 release binary (tag
`v2.5.1`, commit `d98c6c1`), with ocd reporting 2.5.1. From 2026-12-10
to 2026-12-15 the reference was the official 2.4.6 release binary (tag `v2.4.6`, commit `9f37636`). From 2026-12-06
to 2026-12-09 the reference was the official 2.4.5 release binary (tag `v2.4.5`, commit `891bb1b`); from 2026-12-01
to 2026-12-05 the official 2.4.3 release binary (tag `v2.4.3`, commit `4e517ca`).
From 2026-11-26 to 2026-11-30 the reference was a local
build of `anomalyco/opencode` at tag `v2.4.1` (commit `6f05140`, built in `packages/cli` with
`OPENCODE_CHANNEL=detached bun run script/build.ts --single`; reports `0.0.0-detached-<timestamp>`, channel
`detached`, and serves its web UI). From 2026-11-22 to 2026-11-25 the reference was the same kind of build at tag `v2.3.2`
(commit `c0ad18b`, without the web UI); from 2026-11-18 to 2026-11-21 it was the same kind of build at tag `v2.3.1` (commit
`c769de8`); from 2026-11-17 to 2026-11-18 the reference was the same kind of build at tag `v2.3.0` (commit
`a6b15d3`); from 2026-11-11 to 2026-11-16 the reference was the same kind of build at tag `v2.2.7` (commit
`fedc6f2`); from 2026-11-07 to 2026-11-10 the reference was the same kind of build at tag `v2.2.5` (commit
`9bbb8ce`); from 2026-10-30 to 2026-11-06 the reference was the same kind of build at tag `v2.2.2`
(commit `098aa7f`); from 2026-10-27 to 2026-10-29 it was the same kind of build at tag `v2.1.4` (commit
`68bc26b`; ocd then reported 2.1.4). Results before 2026-10-27 were against the build of
branch `v2` at commit `4617210` (reports `0.0.0-v2-<timestamp>`, channel `v2`; ocd then reported 2.0.26), and the
upstream sources cited below are relative to `packages/` of that commit unless they say otherwise.

## Running the suite

```sh
export PATH=$HOME/.cargo/bin:$PATH
cargo build -p ocd                          # debug build is enough
python3 scripts/parity.py --list            # scenarios and groups
python3 scripts/parity.py -q                # everything (about 3 hours; split it with --group to run shards side by side)
python3 scripts/parity.py --group session   # one group: loop session permission form readonly errors cli plugin websocket stop todo wire22 goal compaction tools22 tools227 hg browser shell225 api225 api227 claude session225 automation image artifact media wire227 run227 mcp227 acp session243 local api230 freeform230 auth230 subagent codemode230 codemode231 tls230 api231 providers231 daemon231 partrows mcpopt231 mcp241 warming231 console231 clientmcp231 fcm231 fcm245 wire241 session241 video claude241 api243 cli243 providers243 mcp243 space243 push243 session245 providers245 mcp245 tools245 opt245 optmcp245 cma245 stream245 automation246 codemode246 providers246 media246 fcm246 context246 artifact246 opt246 cma246 repl246 resume246 foundation251 instructions251 ai251 catalog251 config251 mcp251 copilot251 claude251 google251 codemode251 speeds251 mcpapps251 repl251 artifact251 identities251 litellm251 foundation264 tools264 language264 codemode264 catalog264 web264 ai264 server264 automation264 gateway264 session264 project264 fcm264 media264 optin264 cli264 speech264 repl264 join264 asset264 mcp264 agentcli264 cmjoin264 gatewayopt264 persistent264 kimi264 foundation267 mcpauth267 run267 catalog267 gui267 tools267 doorbell267 runner267 errors267 litellm267 restart267 cma267 fcm267 ai267 agentcli267
python3 scripts/parity.py 'loop_*' cli_run  # by name or glob
```

Options: `--upstream BIN` (default: `$OCD_SCRATCH/up-dist/cli-linux-x64/bin/opencode`, or
`$PARITY_UPSTREAM`), `--rust BIN` (default `target/debug/ocd`), `--out DIR` (default `$OCD_SCRATCH/parity-out`),
`-q` prints only the per-scenario status. `PARITY_FLAGS` sets `OPENCODE_FLAGS` for every server and CLI a scenario starts (a scenario's own setting wins; `machines` stays refused), e.g. `PARITY_FLAGS=identities` for the plugin inventory scenarios. `PARITY_CONFIG_EXTRA` (JSON) adds config to every scenario's default project config, merging object values (`{"experimental": {"part_rows": true}}` reruns the loop and session scenarios with the part-row writer). Each scenario writes `<out>/<name>/{upstream,rust}.txt` and `diff.txt`;
the exit code is 0 only when every selected scenario is identical. `PARITY_TRACE=1` prints Python tracebacks.

Layout:

| file | role |
|---|---|
| `scripts/parity.py` | runner: selection, per-binary runs, diff, summary |
| `scripts/parity/harness.py` | `Server` (isolated `serve --port 0`, SSE capture), `Ctx` (per-run API used by scenarios), the normalizer, the dump format |
| `scripts/parity/mock.py` | scriptable provider: chat completions, Responses and Anthropic Messages SSE streams by request path, Open Responses over WebSocket, non-streaming completions, GET routes (also behind `scripts/mock_provider.py`) |
| `scripts/parity/{loop,sessions,readonly,errors,cli,plugins,copilot,websocket,stops,todo}.py` | scenarios, one function each, registered with `@scenario(group)` |

How a scenario runs, for each binary in turn: the project directory and the XDG state root are recreated at the
**same paths** (so path-derived values such as project IDs are directly comparable), the mock starts on one
port shared by both runs with the scenario's script, the binary runs `serve --port 0` with isolated
`XDG_*`, `HOME` and `OPENCODE_TEST_HOME` (the background service is also disabled in the isolated config, so CLI
commands can never reach a service on the default port), and the scenario records HTTP responses (status,
content type, body), CLI results (exit code, stdout, stderr), SSE events and the requests the binary sent to the
mock. Durable events are dumped per aggregate in `seq` order, ephemeral events in arrival order.

### Mock script format

A script is a list of turns; each non-title request consumes the first unused turn (optionally filtered by a
`match` substring). Title requests always answer `Smoke test`. Turn fields: `text`, `reasoning` (string or
chunks), `tools` (`[{name, args, id}]`, several = parallel calls), `finish`, `usage`, `status` + `body` +
`headers` (HTTP error, e.g. 429 with `retry-after`), `cut` (drop the connection mid-stream), `delay`, `stall`
(pause after the first chunk), `hang` (never answer), `coalesce` (chat completions: the whole answer in one write, so
the client reads its frames together), `raw` (chat completions and Anthropic Messages: exactly these SSE payloads,
then the end of the response; no finish chunk or `[DONE]` unless listed). On `.../messages`, `finish` sets the
`stop_reason` and `cut`/`stall` apply too. `"$PROJECT"` in any string is replaced by the project path.
With a title expected, the first main response is held until the title was answered (+0.5 s), which makes the
title/step ordering deterministic. The wire format follows the request path: `.../messages` answers Anthropic
Messages events (text and tool calls), `.../responses` Open Responses / OpenAI Responses events
(`response.created`, output items, deltas, `response.completed` with output and usage; response IDs `resp_<n>`
counted per mock, `resp_t<n>` for titles so a title racing the first step never shifts them), other paths
chat-completions chunks; a request with `"stream": false` gets one JSON chat completion. The Responses events also
go out as text frames on a WebSocket (a GET upgrade; every `response.create` frame consumes a turn). WebSocket-only
turn fields: `error_frame` (send this frame instead of a response), `drop` (send the content, then drop the TCP
connection), `close: [code, reason]` (the same with a close frame), `reject_upgrade: <status>` (refuse the next
upgrade while this is the first unused turn). The mock records every upgrade (headers, connection number), frame
(parsed and raw), client close (code) and drop. `mock.routes[path] = (status, json)` answers other GET requests
(e.g. a Copilot `/models` list); the rest are 404.

### What the normalizer masks (and nothing else)

- generated IDs (`<prefix>_` + 12 hex + 14 base62, also with derived suffixes like `msg_…_4`, a schedule or
  automation ID inside a derived message or session ID, `msg_sch_…_<n>`, `msg_aut_…_<n>_send`, `ses_aut_…_<n>`, and the
  fork's ID in its fork notice's message ID,
  `msg_fork_notice_ses_…`), renumbered by first appearance; UUIDs;
- epoch-millisecond numbers (any key), ISO timestamps, `duration`/`elapsed`-style keys, `pid` (and the number of a
  backgrounded shell result's `PID:` line);
- session `slug`s;
- the build version (`0.0.0-v2-…` or `0.0.0-detached-…` upstream, and every version the port has reported, `2.0.26` to `2.6.7`) wherever it appears,
  the channel in the User-Agent and in the report skill's diagnostics (`v2`/`detached` vs `latest`);
- the per-run project/state/server paths and URL (identical between runs; masked for readability);
- pagination cursors are base64url-decoded and normalized instead of masked;
- CLI output: the program name `ocd` → `opencode` in command position and in completion-script identifiers,
  epoch-ms numbers in JSON lines, local date-times (`session list`);
- plugin failure references (`err_` + 8 random hex digits);
- the importer named in a missing AI SDK module's message (`imported from <bundle>`: upstream's compiled chunk
  `/$bunfs/root/chunk-<hash>.js` vs ocd's sidecar bundle `.../ocd-plugin-host/<hash>/host.js`);
- the random IDs inside `b3`/`traceparent` header values: trace and span IDs are renumbered by first appearance
  (`<trace1>`, `<span1>`, ...), so which requests share a trace or a span stays visible and the presence,
  absence and format of the headers are compared.

Harness waits that work around upstream laziness (documented below as races, not masked): the first session
creation waits until `agent.list` answers the same twice and `plugin.updated` was seen; `readonly_server` settles
the agent/command/skill/model/provider/integration lists the same way; `readonly_vcs*` issue one unrecorded
`vcs.get` first.

## Code Mode engine: replayed recordings, not side by side

The Code Mode interpreter (`crates/oc-codemode`) is checked against recordings of upstream's own `packages/codemode`
test suite rather than by these scenarios: `crates/oc-codemode/tests/recorder/record.sh` instruments upstream, runs
its suite and the vendored test262 corpus, and records every program with its tools, limits, host calls and
`Result`; `cargo test -p oc-codemode` replays them (see that crate's README, Tests). Two corpora are replayed:
upstream 2.2.2 (legacy interpreter) and upstream 2.3.0, where the bytecode VM is the only engine. On 2.3.0, 1 841 of
1 843 recorded programs and 3 339 of the 3 340 sampled test262 files give the identical `Result`; the rest are the
two permanent divergences of the 2.2 corpus (`crates/oc-codemode/tests/fixtures/replay-skips-2.3.0.txt`). 2.3.0's
BM25 `search` ranking and namespace-call suggestions are also checked on a generated 400-tool catalog
(`crates/oc-codemode/tests/search_ranking.rs`, 272 programs). Streaming `fetch` responses are checked against upstream core 2.4.5's `execute` outputs on 103 programs read from a local server (26 of them on request bodies: what is sent, and the object bodies refused) (`crates/oc-codemode/tests/fetch_stream.rs`). No recorded program differs because of the engine change.
Probing past upstream's tests (the `tests/stdlib_*.rs` cases and targeted programs, run through 2.2.7 and 2.3.0) did
find VM differences: the VM's standard library is partly program code, so some error texts, coercions and nested
imports changed. ocd follows them (`crates/oc-codemode/tests/language_2_4_5.rs`, `vm-2.3.0.json`) except the VM's
lazy check of an iterator's `next`.

The language corpora are recorded through 2.4.5's Code Mode (psychoscript 0.11.0), which ships no tests of its own:
`crates/oc-codemode/tests/fixtures/language-2.4.5/` holds the 4 926 programs first recorded for 2.2.7 to 2.4.3 (the
2.3.1 and 2.4.1 cases, the 2.3.0 VM programs, psychoscript's former language tests, the 0.3.0 programs with BigInt and
number formatting, the module programs), and `psychoscript-0.11.0*.json` 559 programs written for 0.11.0. All are
identical but 14 gap cases: 9 where upstream reads an iterator's `next` lazily, and 5 number formats in a locale ocd
has no data for (`es-AR`, `es-419`, `ar-EG`, `hi-IN`, `tr-TR`). The search, `path`, `scanTools` and fetch recordings
are also 2.4.5's. The replay corpora above stay as recorded (2.2.2, 2.3.0, 2.3.1); 2.4.5's failure text is mapped back
to theirs, and the records whose result a later version changed are in the skip lists, most of them naming the
2.4.5 recording that holds the new result.

## Scenarios (642)

| group | scenarios |
|---|---|
| loop | trace headers of every outgoing request (title, steps, `webfetch`) over two prompts incl. an incoming `traceparent`, text only, read tool, reasoning, three parallel tools (read/glob/grep), write + edit, patch, shell tool, tool errors (missing file, unknown tool, malformed JSON args), HTTP 500 (retry scheduled, then interrupt), HTTP 400, 429 + Retry-After, stream cut mid-way, context overflow → compaction, manual compaction, steer/queue inbox (list/update/cancel), session `!` shell + synthetic, slash command + skill activation, full first LLM request (system prompt, tool schemas, headers), text followed by a failing finish reason in the same read (`network_error`, an unknown one: the text is kept and the run retries into a fresh message; since 2.3.0 without a "continue" notice, the failed message replayed cut at its last local call that ran), a location reload while a permission ask is pending (the run continues) |
| stop | how a run ends (slow, real-time retries and timeouts): chat-completions finish reasons (`stop` with tool calls, `tool_calls` without, `length` mid tool call and on text, `content_filter`, unknown, `network_error`, an empty stream, no `finish_reason`, no `[DONE]`), Anthropic stop reasons (`end_turn` with a tool call, `max_tokens`, `pause_turn`, unknown, a stream cut before `message_delta`, an `error` event after text), `chunkTimeout`/`headerTimeout` stalls up to the timeout-retry cap, HTTP 503 until the 10 retries are spent, a 24-step tool run with an auto compaction and an overflow compaction in the middle, a background shell command resuming a finished turn, `stop_shell_keeps_output` (2.3.0: a stopped shell call fails with the output so far, the output file and the shell ID, its command stays listed as killed, the next request replays the failed call; a silent command), `stop_first_token` (2.3.0: `session.step.first-token` and `time.firstToken` for reasoning, a tool call and a step retried after a 429) |
| session | CRUD (create/get/update title/metadata/permissions, list with limit/cursor next+previous/order/search/parentID/directory, bad cursor/limit, active, remove incl. children), messages (paging, get, context, inbox, diff, log, export, instruction entries, stats in three tool modes), export/import, fork (all / before), revert (stage with files, clear, stage, commit) in a git repo, interrupt of a hanging request, experimental wait, agent/model switch incl. Plan mode (agent instructions from 2.4.3) |
| permission | read `.env` → ask → once / always (second read auto-approved) / reject / reject with feedback; client-created requests, saved list/remove, errors; two projects with different rules, each decided by its own (`permission_two_projects`) |
| form | form API (create, list, get, invalid answers, reply, reply again, cancel, global list, invalid field), question tool round trip |
| readonly | server info, location, config, shells, agents, commands, skills, models (+default), providers, integrations, MCP, plugins, credentials, websearch providers, references, forms, permissions, PTYs, shells, projects, debug locations, v1 migration status; fs list/read/find (incl. traversal and content types); vcs in a git repo (status, branches, base, three diff modes, bad mode, worktree list) and outside one (incl. `vcs.init`); instruction entries + full LLM request with AGENTS.md/skill/command present; debug location evict + reload |
| errors | 25 not-found shapes, 42 validation cases (params, query, payload, invalid JSON, empty body, wrong content types), 7 auth cases |
| cli | `--help` for the root and all 17 subcommands and 29 nested ones, `--version`, unknown flag, bash completions; `run` default and `--format json` with a tool call, `run` without a message; `models`, `stats` (+`--json`, `--all`), `session list`, `debug paths/config/agents`, `mcp list`, `plugin list`, `auth list`, `service status/get` |
| websocket | a configured provider on the native OpenAI package with `transport: "websocket"` against the mock's Open Responses endpoint; every upgrade (headers without the random key, host and Bun's `permessage-deflate` offer), frame (body with instructions/tool schemas as digests, key order) and close is compared. `ws_session`: five prompts on one session, a read tool round trip and the answer as continuation frames (`previous_response_id` + only the new input) over one socket, a `previous_response_not_found` error frame (rejected → step retried in full on a new socket), a server error frame (retry on a new socket), a socket dropped mid-answer (`WebSocket closed with code 1006`, continue), a close frame 1011 before any output (retry). `ws_interrupt`: an interrupt while the socket waits closes it; the next prompt reconnects in full. `ws_fallback`: a refused upgrade pins the session to HTTP (both steps POST with tracing headers), a second session gets its own socket, a provider with `transport: "http"` never opens one. `ws_plugin_hooks`: oc-plugin's `ws-plugin` fixture (`experimental.ws.handshake/send/receive` rewriting the upgrade URL and headers, each sent frame and the received text; `session.http.request` marking HTTP requests): the title and, after an error frame and a refused reconnect, the HTTP fallback carry the HTTP hook's header, the socket traffic carries only the ws hooks' marks |
| plugin | oc-plugin's fixture plugins (`crates/oc-plugin/tests/fixtures`) copied into the project and configured as local plugins; the port runs them in its Bun sidecar (`OCD_BUN_PATH`, default `$OCD_SCRATCH/bun144/bun-linux-x64/bun`), upstream in-process. `plugin_inventory`: Promise + Effect + invalid + failing-transform plugins → `plugin.list` (order, sources, failures, the `skill.transform` failure disabling its plugin), `command.list`, `agent.list`, `skill.list`, boot and failure events. `plugin_tool`: a plugin tool offered to the model (tool names and full definitions of the first request) and executed with `tool.execute.before` rewriting its input, tool progress, a plugin command writing storage, the storage rows. `plugin_tool_stop` (2.3.0): Promise tools of the `stoppable-plugin` fixture that read their `signal`, stopped by the user while they run: one rejects with its own error, one resolves with what it had. `plugin_hooks`: `permission.evaluate` allowing/denying `.env` reads, `tool.execute.after` replacing a result, `session.prompt` rewriting the prompt, `session.context` adding a system part, `shell.create.before` adding an env variable. `plugin_effect`: agent/skill transforms and a rejecting `tool.execute.before`. `plugin_skill_files`: a plugin adds an in-memory skill with files (`add(skill, files)`); the model loads it and reads its folder, one file with offset/limit, `SKILL.md` and a missing file (2.2.7's plugin editor drops the files, so the skill lists none and only `SKILL.md` reads). `plugin_rpc_storage`: `rpc.call` (success, declared error, invalid input, unknown method, unknown RPC), storage incl. `ctx.event.subscribe` rows. `plugin_http_hooks`: `session.http.request` rewriting headers and body of every model request (title + steps; what the hook saw is echoed in a header) and `session.http.response` rewriting the streamed body. `plugin_vcs_worktree`: a plugin VCS provider selected with `default.set` (get/base/status/branches with search+limit/three diff modes incl. a failing one, `vcs.init` conflict) and a plugin worktree strategy (create, list, refresh, remove without and with `force`). `plugin_aisdk`: a configured provider whose package is oc-plugin's fixture AI SDK provider (`aisdk:file://.../aisdk-provider/index.js`, a LanguageModelV3 package talking to the mock through the SDK `fetch`): a read tool call, reasoning + text with cached/reasoning usage, an HTTP 400 (`APICallError`), a stream cut mid-way, then a model whose package does not exist (initialization failure); every request the provider sent (V3 prompt, tools, call headers, provider options, SDK options) is compared. `plugin_aisdk_hooks`: the same provider with plugin `aisdk.sdk` / `aisdk.language` hooks (wrapped SDK and language model) and `session.http.*` hooks around the SDK's fetch. `plugin_copilot`: the built-in GitHub Copilot plugin against the mock as a Copilot API (a fake OAuth credential created through the API, its `apiEndpoint` metadata = the mock; HTTPS goes to a dead proxy): the `/models` sync, the derived catalog, a `/responses` tool round trip (gpt-5.4), `/chat/completions` (gemini) and the native `/v1/messages` route (claude) after model switches, the utility-model title; every request the mock received (headers lowercased and sorted, transport headers dropped). `plugin_copilot_unsynced`: the same with a failing sync (404): every models.dev model through the in-tree AI SDK provider at the connection's API base |
| todo | the experimental todo list (`experimental.todo`). `todo_loop`: the model writes a three-item list, sends an invalid status (input validation error), updates it (a completed long item, a cancelled one, quotes in the in-progress summary), clears it and answers; every full model request (the `todowrite` definition and description, the `execute` catalog without it), the tool results, stored parts, durable and ephemeral events and `plugin.list`. `todo_off`: with `todo: false` the tool is not offered and a call is an unknown tool while `opencode.tool.todo` stays listed; then the config file turns it on (file watching enabled for this scenario) and the next request offers and runs it. `todo_permission`: `permission: {todowrite: "ask"}`, the first ask rejected with feedback, the second answered `always` (saved `todowrite *`) |
| wire22 | provider wire changes of 2.2: typed Go, budget, model-budget and ChatGPT limit errors, provider-reported costs (incl. a reported 0), shared OpenAI Chat options, an unknown finish reason, text after the finish reason, throttling that mentions tokens (retried, not an overflow), the 1% output headroom, and an MCP server with malformed tools |
| goal | `/goal`: the reviewer loop to "met", pause/resume/clear, no verdict, pausing by command and by interrupt, and the command/plugin inventory; command replies and errors, `opencode.goal` RPC replies, `rpc.opencode.goal.changed` sequences and the reviewer requests |
| compaction | background compaction on (the 2.3.1 default; the retired `experimental.background_compaction: false` no longer turns it off) and off (`compaction.background: false`): the event sequence and the requests the provider receives |
| tools22 | tool changes of 2.2: webfetch redirects (a chain, a denied target, a `file:` target), patch moves, a subagent asked to use a decision model, `$0` in commands |
| hg | Mercurial repositories (needs `hg` on `PATH`, otherwise recorded as skipped; the helper fixes author, date and config so changeset and project IDs match): a clean repo with every vcs endpoint and mode, worktree list/create, every kind of change (modified, added, removed, missing, moved, untracked files and folders, binary and BOM files), named branches and `.hg/branch` changes, a repo with no commits, git and hg nested both ways, `vcs.init?provider=hg`, a session with a write tool |
| browser | the desktop browser attachment against a stand-in desktop (`scripts/parity/browser.py`, answering like a 2.4.1 desktop): attach, replace and detach with the control events and session permissions, the `browser.*` Code Mode tools and what the model receives, tool errors, a desktop leaving mid-request, the 60 s timeout, tunnels, the attachment ending with its session, its location or the plugin; from 2.4.1 workspace files in tabs (`path`: an HTML file in a tab, another in the file panel, line links and `file:`/`workspace:` addresses, and the refusals before the desktop hears of a call), `wait` (pauses, text, a URL, an element polled until visible, `met: false`), `tabs.list` and `[browser.not_attached]` without a desktop, the open tabs an unknown tab lists, aliases and async scripts, configured `[browser.denied]` refusals, and a subagent's session losing its copied grant |

| shell225 | shell permission asks and saved patterns under the 2.2.5 scanner, bash and PowerShell (redirects, dynamic `cd`, an eval sink, method calls) |
| api225 | the 2.2.5 policy split (connect and use, per account, legacy conversion), artifact and schedule answers with the features off, and the catalog notifications of credential changes |
| session225 | reasoning across model switches and an interrupt, `read`/`edit` misses and `bash` as `shell`, MCP stdio framing, quiet location close, Code Mode `fetch` permissions, well-known config, terminal rename and removal with the session, restart recovery only under `serve --service` |
| claude | the Claude Agent provider against a scripted stand-in for `claude` (both binaries use the same stand-in, which logs its arguments, environment and every message): sign-in states, prices, a missing or crashing executable, text and tool turns, an unoffered tool, errors, cancel, fork and compaction; 2.3.1: a chat's `claude` reporting a model the saved catalog doesn't know (one full check for its context size, none on the next chat) |

| automation | automations, on by default since 2.4.1 (`scripts/parity/automation.py`; `OPENCODE_FLAGS=automations` against 2.3.1): the automation API and its errors (triggers, targets, sessionless automations, shell actions, list filters, the command list), unattended creation over HTTP, `automations: false` turning them off while the removed `experimental` keys don't, automations whose folder is gone staying manageable where they are off, a prompt automation firing into its session and into a new subagent child, `/automation` and the `automation` tools through Code Mode (`tools.automation.create`) and directly (`automation_create`; summaries, input errors), code actions (programs refused at creation, state, sends to the creator and to a child, an invalid result recorded as a failed run (2.4.3; it paused before), failures), shell actions (`automation_shell`: exit codes and output recorded, refused asks, no prompt), two servers on one data directory running an automation once (KV `automation:leader`) |
| image | image generation and decisions over HTTP (with the one-shot retry), the image tool by default (called through Code Mode since 2.4.3), edits, model choice, turned off, failures, restart recovery, the plugin API, background jobs at the idle boundary |
| claude241 | 2.4.1's local agent CLI provider changes (`scripts/parity/claude241.py`, on the `claude` group's stand-in, every config folder under the isolated HOME): `claude_config_dir`, a provider `configDir: "~/.claude-work"` (the login check and chats in that folder, the transcript written there) and a model's own logged-out folder (the chat fails before any prompt with the command that logs in to it; the provider's status stays); `claude_config_dir_default`, `configDir: "~/.claude"` run without naming it; `claude_accounts`, a two-folder list: a plan-limit refusal retried unseen on the next folder, the next turn staying there, a turn refused on both showing one error with the reset time, then a web search on the folder chats used last; `claude_session_deleted`, the CLI process stopping when its session is deleted; `claude_renamed_models`, a model listed under a new ID keeping the one it was offered under and the IDs no longer listed `deprecated`; `claude_websearch`, the web search provider listed only once connected, a query's search process (a one-off CLI with only WebSearch before 2.6.7, `claude --setting-sources= mcp serve` from 2.6.7: spawn arguments, environment and the messages it got) and its results with the summary on the first link, a refused search and one that found only a note, and no default provider |
| video | 2.4.1 video generation (`scripts/parity/video.py`, an xAI video model on the mock): `POST /generate/video` at the base config (the submit body, typed errors for unknown and chat models and unknown jobs), the server polling the job and storing the video as a `blob_` blob, `GET /generate/video/{id}`, `/blob/{id}` (its metadata since 2.4.5) and `/blob/{id}/content`; the `generate_video` tool offered with a video model (in the Code Mode catalog and called through `execute` since 2.4.3), its background job saving the file and the `<background-result kind="video">` notice resuming the session; `experimental.video_generate: false` |
| session241 | 2.4.1 session and tool changes the model sees (`scripts/parity/session241.py`): misplaced tool calls run under their tool with a `<tool-repair>` note, small fields before large output in structured tool results, a command the shell scanner can't analyze asking for approval, the `<background-result>` block a background shell reports in, and the job cancel route with `experimental.job.updated` |
| wire241 | 2.4.1 provider wire changes (`scripts/parity/wire241.py`): a Google Interactions response continued across two requests, an undeclared replayed tool name in provider-safe form, OpenAI's `cyber_policy` and Gemini's terms-of-use refusals as content policy, and the ChatGPT workspace usage limit's own error type |
| api243 | 2.4.3 foundation (`scripts/parity/api243.py`): the OpenAPI document (operation and schema lists), `GET /api/experimental/flag` and the four new flag keys, skill files (bodies, dot segments, unsafe, missing and undecodable paths), the browser stream tunnel route with no tickets (credentials, upgrades, origins), `server.connected`'s stream ID, the default agent rules, the built-in plugin ids, and the routes that bring an archived session back |
| session243 | 2.4.3 session and tools (`scripts/parity/session243.py`): Plan mode as agent instructions (a session started in plan, switching to and from it, switching away and back, the agent list's `instructions`), `read`'s whole lines and oversized-line excerpt, grep's match window and note, a patch's final empty `+` line, "Allow always" on a webfetch saving the site, a Markdown agent's `name`, an unborn git repository's project ID and branch lists with `/HEAD` names and symbolic refs |
| cli243 | 2.4.3 CLI (`scripts/parity/cli243.py`): an invalid `service.json` (bad JSON, a wrong type, every issue at once, a remote without a route, a legacy boolean `remote` with a bad port, not an object) refused by `service get/set/unset`, `serve --service` on a free port and `models`, and left as it was, while `service status`, `service stop` and `debug heap-dump` read only the registration file; a legacy `remote: false` still repaired; `run` in the process's directory with `PWD` naming another one (the project's config and a relative `--file` found, a file beside `PWD` not) |
| providers243 | 2.4.3 provider changes at the mock (`scripts/parity/providers243.py`): a plugin tool declaring `freeform: {type: "text", field: "script"}` beside `timeout` and `background` (fixture `freeform-options-plugin`) as a custom tool with the `// @options:` line's grammar and description, a streamed call with the line run with its parsed input and replayed as written, a malformed line, and the same tool on a text-only model; the base system prompt by model ID (GPT-6.2, GPT, the default for Kimi, Meta appended for Muse); the catalog v4 embedding, transcription and realtime models of the bundled snapshot listed by type |
| providers245 | 2.4.5 provider changes at the mock (`scripts/parity/providers245.py`): the catalog's Gemini models routed by models.dev's `recommended_api` (Interactions for 3.5 Flash, streamGenerateContent for 2.5 Flash), an Interactions error naming the API (`google/interactions`), thinking streamed with an empty signature replayed until the gateway rejects it and then left out, a NewAPI `sensitive_words_detected` 500 as content policy, and an OpenAI-compatible model without a base URL |
| providers246 | 2.4.6 provider changes at the mock (`scripts/parity/providers246.py`): a Responses read tool round trip whose replayed `function_call` carries `status: "completed"`, a Responses WebSocket chain that continues (`previous_response_id` and only the new input) across steps whose `max_output_tokens` changed (the context left after large reported inputs), choice options without a description on the OpenAI decisions route (`description: ""`) and in System One criteria (`""`), and the provider sign-ins' loopback servers (Poe, OpenAI's browser login, ChatGPT token sharing, GitLab on a local instance): another path, a POST (which OpenAI's handlers accept, ending that sign-in), the wrong state with an error, no code, a declined sign-in, a good redirect (held until GitLab's local token endpoint refuses it, a second one meanwhile getting 409), with the pages and the attempts' outcomes (only the status of an exchange that met the dead proxy) |
| media246 | 2.4.6 media (`scripts/parity/media246.py`): the read tool on MP3, WAV, MP4, WebM, Matroska and AVI files, a mislabelled JPEG and a broken PNG on the OpenAI-compatible route; the same plus a password-protected, an owner-password and a plain PDF on Gemini's generate-content route, where audio and video go out as media; a media-count 400 then success (the retry trimmed to the newest image with the removal notice); a 413 before any output that compacts and continues |
| context246 | 2.4.6's context usage routes (`scripts/parity/context246.py`): `GET /api/experimental/session/{id}/context/usage` and `.../context/raw` in every shape (plain, `topItems=1`, `topItems=50&includeText=true`, raw with and without `includePrompt`), while the location is live and again after a restart (estimated from the stored instruction values, the request sent without a directory so nothing boots it): two text turns with cached tokens (and before any turn; a 404 for an unknown session, a 400 for a bad ID, `topItems` 0, 51, 2.5 or a word, and booleans that aren't `true`/`false`), shell, a text read and an image read after a prompt image, the same with `experimental.media_blob` (blobs sized from their rows), a direct MCP tool call, a loaded project skill, a manual compaction (before, right after and a turn later), and Code Mode programs that only read, only run the shell and mix an MCP call with a read. Code Mode is denied outside its scenario, and `classify`, `opencode_session_interrupt`, `opencode_models` and `automation_create` everywhere: other batches change their definitions |
| space243 | 2.4.3 experimental spaces (`scripts/parity/space243.py`, each event stream read on its own `/api/event` connection): `space243_write_sync`, writes across spaces (heads in first-appearance order, deletes as tombstones, a delete of an unset key taking no revision), snapshots and deltas from a cursor, unusable cursors (ahead, another epoch, unparsed, a snapshot continuation), a 510-key snapshot in pages with writes between them, several spaces sharing the 500-row batch, the 1 MiB cap on a write's values, the request checks, and the `space` table with the epoch the server made at start; `space243_streams`, a stream's catch-up and live changes of its spaces only whatever its `types`, a stream following nothing, a subscription replaced and a space unsubscribed, resync for unusable cursors and a catch-up past the batch, the errors (unknown and closed streams, repeated, missing and too many spaces); `space243_restart_and_reset`, the epoch and revisions kept across a restart, a new stream catching up from a cursor saved before it, a reset making saved cursors unusable |
| push243 | 2.4.3 push notifications (`scripts/parity/push243.py`; no scenario lets either binary send one: no turn, question, permission or failure while a phone is registered, and nothing sent, so nothing to clear): `push243_devices`, registering, renewing and replacing a phone (the server key kept for the same phone key; with the P-256 generator as the phone's key, the stored secret checked against the HKDF of the server key's x coordinate), updates, a phone's and the shared bells, the pause, every refusal (13 callback URLs, bare `?` and `#` accepted, 6 bad keys, past times, unknown phones, bad IDs and levels, bells on a subagent), removal and the `kv` rows; `push243_events_and_sessions`, `experimental.push.updated` for each change and none for a change that changes nothing, a deleted session's bells dropped and an archived one's kept, everything kept across a restart, an expired phone dropped |
| session245 | 2.4.5 session correctness (`scripts/parity/session245.py`): a message read mid-stream (list and single message) with the text streamed so far, then the committed text; the default model without a configured one (the newest unarchived top-level session's, a subagent's and an archived one's skipped) and a session without a model staying on its last step's; a deleted session and one moved to another directory (applied at once while idle, no inbox handoff) cancelling their pending forms and rejecting their permission requests, and a move within the directory keeping them |
| opt245 | 2.4.5's core opt-ins, each turned on in config (`scripts/parity/opt245.py`): `opt245_compaction_jobs`, a manual compaction after a subagent ran (the checkpoint's `subagents` list, the compaction prompt, the next request's rendering); `opt245_sqlite_fts`, `opencode.session.search` and `read` through Code Mode (a query, the list, a read around a match, `scope: "all"`, a phrase) and the catalog line; `opt245_home_memory`, the `files` reference in a project and at home, its folders and the instructions naming it; `opt245_project_overlay`, `<config>/project/<project-id>/` skills, agents and config winning over the repo's, and staying out with the flag off in the repo; `opt245_console_watches` and `opt245_console_artifacts` against the mock Console of `console231.py`: an unattended watch, two status changes settling into one wake, a CI failure flushed by a review, `gh pr create` and `opencode-console artifact share` (in a child session, watched from the root) watched from the shell result, a child session's artifact published with the root session, its files read back, and a read Console can't serve |
| tools245 | 2.4.5 tools, policy and push (`scripts/parity/tools245.py`; no scenario lets either binary send a notification): `t245_shell_output_keeps_both_ends`, a 3000-line command keeping its first and last lines with the note naming the cut part, an empty result read as `(no output, exit code N)`, a single long line keeping both ends; `t245_policy_actions`, `experimental.tool.auto` asking every time with `metadata.required` and no saving, `experimental.permission.save` saving nothing on Allow always, `tool.use` refusing with its message; `t245_api_shell_cwd`, `POST /api/shell` resolving a relative cwd and answering 503 for the shell service; `t245_push_register`, any https callback URL accepted and http, credentials and a missing scheme refused |
| stream245 | 2.4.5's opt-in browser stream tunnel (`scripts/parity/stream245.py`, on the stand-in desktop of `browser.py`): without the flag, no capabilities and `tunnel.ticket`, `tunnel.grant` and the route refused; with `experimental.browser_stream_tunnel`, the attached event's capabilities, a ticket's shape, the route's refusals (a ticket in the query, empty or unknown tickets, a wrong session, connection or protocol, an untrusted origin, no credentials), one upgrade per ticket, `tunnel.grant`'s refusals, a stream to a loopback echo server, the egress policy's refusals before connecting (the server's own port, port 22, a closed port, the metadata addresses, a private address, 0.0.0.0), PING, a newer socket superseding the older, a text frame and a client OPENED closing the socket, a replacement attach ending it with GOAWAY, the attachment outliving its `attach` request while a socket is open, and a ticket expiring after 30 s; every target is on 127.0.0.1 or refused by policy, and no name is resolved |
| codemode246 | 2.4.6's Code Mode surface (`scripts/parity/codemode246.py`): the whole first request of a Code Mode session with and without a decision model (the catalog with `classify` and `opencode.session`, the execute description); `tools.classify` from a script (a predicate, a numeric choice and a score about one JSON object, the decision request on the wire, a named model, the three model errors and a refused question) and `opencode.models` with `type: "decision"`; `opencode.session.interrupt` without `full_codemode`; a function converted to its source text |
| automation246 | 2.4.6 automations (`scripts/parity/automation246.py`): a subagent target's `model` over HTTP (valid with and without a variant, the pattern's refusals, a session target with a model, a missing model, an unknown variant, a variant on a model without any, an image model, a code action naming one), list and get, then Run now starting the child on that model; `running` in run, get and list while a slow shell command runs and gone once it exits, never on a prompt run; a code action whose return value exceeds the 32768-byte output limit failing with the reason and its logs, and one under it running |
| opt246 | 2.4.6's fixes to two core opt-ins, each turned on in config (`scripts/parity/opt246.py`): `opt246_home_memory_maintenance`, two maintenance runs (the server stopped, the plugin's stored watermark moved two days back, the server started again and the project loaded; the global config names the mock, since the session runs in the home directory): the stored state, the maintenance session (archived, in the home directory, `metadata.homeMemoryMaintenance`), its prompt with a long user message and a long answer each cut to head and tail around `\n[cut]\n`, its answer, the session lists with and without `archived`, and a second run that gets a fresh session and leaves the first out by its tag alone; `opt246_sqlite_fts_snippets`, `opencode.session.search` through Code Mode for 13 queries over titles, user text and answers with accents, `ß`, ligatures, emoji, backticks and carets (ranking, matches and each snippet's window and ellipses) |
| artifact | `experimental.artifacts`: the HTTP routes and `view`, location resolution, the tools directly and through Code Mode, a plugin provider and its failures |
| artifact246 | 2.4.6 artifacts (`scripts/parity/artifact246.py`): `a246_effect_providers_http`, Effect plugin providers (fixture `artifact-effect-plugin`) over HTTP: audiences and default audiences, a plugin's `local` ignored, `artifact.json` bundles (what a provider is sent, every Effect Schema, path, overlap, missing-folder, binding and capability error), audiences no provider has, a wildcard destination, receipts passed back, live and saved reads with `omitted`, a moved and an unpinned destination, a provider that is gone, with the table rows; `a246_tools_directory`, folders through the tools (dotfiles and `node_modules` skipped, `artifact.json` reading only what it declares, a symlink, a file over 25 MiB, a missing folder, a file, files and a directory together or neither, a denied read rule, an invalid manifest, a folder through a symlink elsewhere) and `artifact_publish` asked despite `"*": "allow"` (once, always then saved, rejected), the read text with omitted files and an update from a folder; `a246_publish_permission_rules`, `artifact_publish` rules that allow, deny and ask, and the routes never asking; `a246_promise_provider`, a Promise plugin provider with 2.4.6's definition (fixture `artifact-plugin`; ocd needs `OCD_PLUGIN_HOST_JS` set to a helper built at 2.4.6 until S17); `a246_console`, the Console provider against a mock Console that also serves reads (private audience, destinations by workspace and by a key's fingerprint, entries it can't open, an `artifact.json` whose assets are all Console gets, live reads, adoption of an unpinned destination) |
| media | `experimental.media_blob`: images stored from a prompt and from the read tool, reads with and without the media capability, the media route, fork, import, cancel, revert and delete, a fork from a location without the flag (2.2.7's `blob` table; since 2.6.4 the port stores new media as files with `blob_v2` rows, so these scenarios differ there by design; `optin264` covers the 2.6.4 store) |

| api227 | 2.2.7's cross-site 403, `session.generate` tokens and cost, the legacy `auth.json` import into a fresh database, the new config keys and their order, download headers, input for a session whose directory is gone |
| wire227 | unreachable and refused hosts (the retry schedule and the error text), the ChatGPT workspace limit, Azure Messages for Foundry models; plus `plugin_model_resolve` (the `experimental.model.resolve` hook) and `plugin_copilot_auto` (Copilot Auto's router, picks, fallback and compaction reroute) |
| tools227 | 2.2.7's `read` (past the end, negative offsets, suggestions, `skill://`), shell exit and partial-line notices, webfetch fragments and credentials, Code Mode `import` and `fetch` redirects, the job list, `session_move` |
| mcp227 | MCP OAuth refresh rotation across two locations, temporary refresh failures (503, 429) keeping the login, a pasted redirect URL, stdio probes, `~` in `cwd`, an invalid URL, a slow server missing the first step |
| mcpopt231 | 2.3.1's opt-in MCP features against `scripts/parity/fake_mcp_modern.py`, a stdio server speaking the 2026-07-28 revision (or only the legacy handshake): `mcpopt231_pool_shares_local_servers`, two Locations of one server with `pool: true` servers (a modern one with a fixed `cwd` spawned once, a legacy one private per Location after one shared attempt, one without a fixed `cwd` per directory, an unpooled one per Location; spawn counts, wire methods, the `mcp.*` events per Location), and the shared process kept by one Location after the other disconnects, stopped by the last; `mcpopt231_automation_event_fires` (`automations: true`): the model creates event automations with `opencode_automation_create` (a poll-only type and bad arguments refused, then a watch of `job.finished`), the event fires the prompt into the session, `event_position` before and after, and an event the payload schema refuses dropped by the MCP client (2.4.1). 2.3.x's `mcpopt231_watch_wakes_session` went with the `watch_mcp_event` tool |
| mcp241 | 2.4.1's MCP changes (`scripts/parity/mcp241.py`, on `fake_mcp_modern.py`): `mcp241_unset_protocol_negotiates_auto`, unpooled local servers with no `protocol` (a 2026-07-28 one, a legacy one refusing the probe, one exiting on it and spawned again, one never answering it with a 2 s startup timeout, an explicit `legacy` one; statuses, spawn counts, wire methods); `mcp241_list_mcp_events`, `opencode_list_mcp_events` with no flag (Code Mode off) listing a server's push types and failing for a legacy connection, with the tool's definition in the recorded model requests (automations and media generation off, so other batches' tools stay out of the requests); `mcp241_event_watch_wire`, an event automation created through Code Mode's `tools.automation.create`: `events/list` and `events/stream` params, the event firing the prompt, `event_position`, and an event the payload schema refuses dropped while the watch stays active |
| run227 | the rewritten `run`: message arguments, waiting for background jobs, retry notices, a permission question it cannot answer, `--worktree`, `--archived`, SIGTERM |
| run267 | 2.6.7's inbox grace for `run` (#74358), against the 2.6.7 binary (`scripts/parity/run267.py`): `run267_inbox_grace`, a `run --server --session` waiting for its subagent while a prompt admitted with `resume: false` lands in the finished child's inbox during the report's turn; the run exits 2 s after that turn (the timing in coarse buckets) and the item is still queued |
| doorbell267 | 2.6.7's durable session doorbell (#67630), against the 2.6.7 binary (`scripts/parity/doorbell267.py`; each step records the sessions' `doorbell` and claim, their inbox rows with `wake_on_restart`, and the turns the mock saw): `doorbell267_admissions`, a prompt with `resume: false` ringing nothing and staying queued, a resuming synthetic notice ringing and draining, a queued prompt moved to steer by `PATCH .../inbox/{id}` ringing and draining both; `doorbell267_stop_silences`, a prompt queued during a turn ringing the doorbell and a user stop silencing it so the prompt stays in the inbox, through a server restart too, a stop while idle, then a prompt draining both; `doorbell267_resume_input`, `interrupt?resume=true` with a steer and a queued prompt pending draining both in one busy period with `input` scope, and with only a queued prompt pending resuming nothing; `doorbell267_restart_transfer`, a database seeded as an older binary leaves it (a pending prompt whose inbox row has `wake_on_restart`, a ringing doorbell with nothing pending, a ringing doorbell for a pending prompt): the boot moves the mark into the doorbell and drains it, silences the stale doorbell without a turn and drains the rung one |
| runner267 | 2.6.7's runner and server fixes, against the 2.6.7 binary (`scripts/parity/runner267.py`): `runner267_empty_stop` (a reasoning-only and a whitespace-only `stop` each nudged with "Your previous response had no visible output…" and run again, three in a row failing with `empty-response`, new input starting a new streak; the messages and every request), `runner267_first_delta` (three chunks streamed at once: the first published as its own `session.text.delta`), `runner267_permission_list` (a never-booted session folder deleted, then its pending permissions listed as 200 `[]`), `runner267_prompt_deleted` (prompt, synthetic and compaction to a deleted session: 404) and `runner267_config_null_delete` (a config PATCH deleting keys the global file doesn't have leaves it alone) |
| fcm267 | 2.6.7's Code Mode shell output (#74292, opt-in `full_codemode`), against the 2.6.7 binary (`scripts/parity/fullcodemode267.py`): a script `cat`s a payload and returns a summary of `tools.shell`'s result (`truncated`, whether it has a `fullOutputPath`, the output's size, line count, first and last lines, and the cut note without its path). `fcm267_medium_output`, 3,000 lines (99 KB, over the default limits) whole; `fcm267_large_output`, 1.26 MiB cut at 1 MiB with no line cap; `fcm267_tight_limits`, `tool_output` `{max_lines: 2, max_bytes: 1000}` still giving the script the whole 99 KB; `fcm267_raised_cap`, a 2 MiB `max_bytes` letting a 1 MiB + 4 KiB line through whole |
| errors267 | 2.6.7's failed-tool text (#72674), against the 2.6.7 binary (`scripts/parity/errors267.py`): each failed call's stored type and message, and what the model was sent for it. `errors267_file_tools`, read, write and edit on a file this user can't open, a folder it can't list or write into and a path through a regular file (the file system's failure has no message, so each keeps the tool's own, type `tool.execution`); `errors267_search_shell`, glob and grep in a folder this user can't list ("ripgrep execution failed") and the shell in a missing working directory and in a file (the reason alone); `errors267_fetch_skill`, webfetch on a closed port and on HTTP 404 and 500 (the HTTP client's message), a skill that doesn't exist, a subagent session that doesn't exist (the tool's own message) and a top-level call to a Code Mode tool on an MCP server that isn't there (the repair note, then the cause's message). Skipped (recorded as such) when run as root |
| restart267 | 2.6.7's restart sweep on the durable doorbell (`session/execution/restart.ts`), against the 2.6.7 binary (`scripts/parity/restart267.py`; each step records the sessions' `doorbell`, claim, `resume_attempts`, Code Mode closed marker, inbox rows and job rows, and the turns the mock saw): `restart267_abandon`, a database seeded as a crash leaves it (an orphaned child, its parent deleted, claimed, ringing and with attempts counted, whose grandchild's running shell job survived; a dead Code Mode worker owed a settled report from its own child; a cancelled subagent child that kept its claim and a ringing doorbell for a pending prompt; a ringing `agent()` child of a run nobody resumes): the managed service's boot abandons all four trees without a turn (claims, attempts and doorbells cleared, the running shell row deleted, their prompts left in the inbox), admits the worker's report into its inbox without waking it and marks the worker closed, and delivers `Subagent cancelled` to the cancelled child's parent, which drains it |
| acp | `opencode acp` over stdio (`scripts/parity/acp227.py`, a minimal ACP client with the child-session capability that answers permission requests `once`): a background subagent outliving the root turn (2.3.0: and the root's answer to its report, streamed after the prompt's response), outliving a cancelled turn with its `read: ask` permission request, and a session closed while it runs. Every JSON-RPC message the client received is compared in three ordered lists (the root's updates with responses and requests, the child updates, everything after the prompt response), plus the root's and the child's model requests each in order: the server publishes a background child's start concurrently with the root's tool result, so how those interleave during the turn is a race in both binaries. 2.3.1 (`acp231.py`): a prompt that ends while its background shell runs, the turn the shell's notice wakes streamed after the response, a fast shell's reaction and a follow-up prompt. 2.4.3 (`acp243.py`): the model options with the provider's display name, the commands with the skills no command shadows, a `/notes` prompt and the skill it attaches to the model request, the generated title as `session_info_update`, a failing `/goal` and `/goal pause` reporting the command's own message; the usage cost of a prompt after a subagent finished (its cost added) and `session/list` linking the subagent session to its parent; `session/load` from a subdirectory of the session's git project and from a directory outside it (the error naming the session's directory). 2.4.6 (`acp246.py`): a session's goal changes (active, complete, cleared) as `session_info_update` with `_meta["opencode/goal"]`. 2.6.7 (`acp267.py`, against the 2.6.7 binary): `acp_267_quota`, a provider's 429 `insufficient_quota` answering the prompt with `-32003`, the provider's message and the session failure's data, then a prompt that succeeds; `acp_267_wakes_after_end_turn`, a `/goal` slash command answering `end_turn` while the goal's work and review rounds that wake the session afterwards stream their text as session updates (no child or shell tracked; 2.6.4 dropped it), then the next prompt taking the subscription over |
| local | the LM Studio, Ollama and vLLM discovery plugins against mock servers (`scripts/parity/local.py`, ephemeral ports shared by both runs, configured `baseURL`s only): the discovery requests (paths, bearer keys, Ollama's `/api/show` bodies), the provider, model and integration lists they produce (embedding, foreign and failing models left out, contexts, families, capabilities), `apiKey` and `/api`/`/api/v1` base URLs, a chat through a discovered vLLM model (path, key, model), a 30 s outage keeping the inventory and the next answer replacing it, a config change moving LM Studio to another server and key and dropping vLLM's endpoint; the `*.updated` counts of the boot and of each change. 2.3.0: an LM Studio decision model (`max_context_length: null`, `has_vision_adapter`) in the lists and through `/generate/decisions` (the System One request and answer), a key saved through `/api/credential` while LM Studio refuses requests without it, and the integration's env key `LMSTUDIO_API_KEY` |
| api230 | 2.3.0's config keys: the flags `shell_timeout_background` and `mcp_events`, the deprecated `codemode_vm` and the retired `codemodeVm` alias, provider `settings.tls` (echoed by `/api/config` and `/api/provider`, never a model setting; malformed ones invalidate the provider), model `capabilities.freeform` in config (and on the listed model), and the event filter with the new public types |
| api231 | 2.3.1's API and config (`scripts/parity/api231.py`): `compaction.background` and the reworked flag keys (`automations`, `video_generate`, `full_codemode`, `schedules` after the registry; the retired `background_compaction` and `shell_timeout_background` dropped) echoed by `/api/config`, invalid values; the schedule routes gone; the automation routes' checks and 403s with the flag off; the tool plugins in `plugin.list` and the commands; the video routes' decoding and 403s; blobs served from `<data>/blobs/` (type sniffing, ETag, 304, ranges, `If-Range`, 416, 404) |
| providers231 | 2.3.1 provider and server changes (`scripts/parity/providers231.py`): reasoning replay on an OpenRouter route at the mock (signed `reasoning_details` with scalar reasoning, one session per model declaring no field, `reasoning_content` or `reasoning_details`, and a mid-session model switch) and through an OpenAI-compatible gateway whose Kimi-style answers carry `reasoning_content` and details, every replayed assistant message compared; a ChatGPT token-sharing login whose expired token can't be refreshed, over a models.dev catalog (`OPENCODE_MODELS_PATH`) with GPT 6.1/6.2 Sol, Astra and Terra and an xAI video model: the OpenAI model list and provider settings before and after the login, video models listed only by type and a video model's ref sent to image generation (422); another process holding the database's write lock past the busy timeout (500 "Storage is in use by another process", then a write once it is released) |
| daemon231 | 2.3.1 shell commands in the process daemon (`scripts/parity/daemon231.py`): a server replaced through the PTY handoff (`POST /api/experimental/persistent-pty/handoff`, then `serve --service` with `OPENCODE_PTY_HANDOFF`) while a foreground shell call or a background shell job runs: the next service settles the call as moved to the background, resumes the session, and the command's completion notice (its whole output) wakes it again |
| partrows | the opt-in `experimental.part_rows` writer (`scripts/parity/partrows.py`), comparing the stored `session_message` and `session_part` rows (each part's data and key order, whether it was updated after it was created) as well as the reads: `partrows_loop` (reasoning, text and two parallel tools, a failed tool, a step retried after a 500, the replayed requests), `partrows_fork_revert` (a fork of everything and one before the second prompt, a prompt in the fork, a committed revert, the session deleted), `partrows_compaction` (a manual compaction and a prompt after it), `partrows_move` (a session moved from a project without the flag to a directory with it and back, a step in each), `partrows_roundtrip` (one database, `OPENCODE_DB`, for both binaries: this binary writes with the flag on, the other reads it with the flag off and on and prompts on it, this binary reads and prompts again; the upstream run is upstream → ocd → upstream, the port's the reverse) |
| warming231 | Opt-in session warming (`scripts/parity/warming231.py`, `core/src/plugin/warming.ts` as of 2.3.1) with second-long intervals: every request the mock receives over a warming cycle (bodies and headers) and what is stored. An OpenAI-compatible model pinged at 2, 4 and 6 s of a 7 s window and then no more; Anthropic Messages with a provider `cache.warming` (the pings carry the turn's prompt-cache markers) where a ping that writes more cache than it reads stops warming until the next prompt; which sessions get warmed (a model's `cache.warming: false`, `"auto"` on a `cache.ttl` of an hour outliving the window, an explicit interval as long as the window, an invalid `cache.warming` falling back to the top level); an interrupted turn whose pings come on schedule until the session is deleted, and a manual compaction restarting warming with a failed ping followed by the next one an interval later |
| auth230 | 2.3.0 MCP OAuth and provider sign-in (`scripts/parity/auth230.py`, on mcp227's fake server): a token due within 30 s refreshed with the login's saved discovery before it is sent, a login whose issuer discovery no longer names (no refresh sent, login kept), a 403 `insufficient_scope` (needs_auth, no step-up), both loopback redirects registered and the code redeemed with the localhost one the browser came back on (the saved discovery included); the Poe, Snowflake, Codex browser and ChatGPT sign-ins with `paste: true` and their pasted-URL checks (Poe's issuer and state-echo rules), using only pastes that end or keep the attempt before any token request |
| subagent | 2.3.0 subagents (`scripts/parity/subagent230.py`): a report each time the child goes idle (the launch, then a follow-up prompted to the child over HTTP), a child whose background shell is still running when its report goes out (`state="running"`, "Background work still running:") and its second report once the shell's notice woke it, a child created and prompted directly over HTTP reporting to its parent, a stopped child ("Subagent cancelled"), and a restart with a child in flight (`serve --service` on a free port, SIGKILL mid-turn, a second service resuming the child). Compared: the parent's and the child's messages, the job list (also mid-run), durable events per aggregate, and each session's model requests in order |
| tls230 | 2.3.0 provider client certificates (`scripts/parity/tls230.py`): an HTTPS OpenAI-compatible server that requires a client certificate signed by a CA made with `openssl` for the run (trusted through `NODE_EXTRA_CA_CERTS`), called through `/generate/text`, `/generate/decisions` and sessions: a certificate presented (its common name echoed), none, a missing `{file:}`, a plain HTTP endpoint with an unusable key; another certificate's key, a certificate as the key, a wrong or missing passphrase, a scrypt-encrypted key, a redirect; PKCS#1, PKCS#8 encrypted with PBES2 AES and 3DES and PKCS#12 3DES, legacy OpenSSL AES and 3DES, SEC1 P-384, Ed25519, a chain, a passphrase for a plain key; a decision model; the fixture AI SDK provider (certificate, none, redirect); in sessions the first failure of each kind (retried as a transport error) |
| freeform230 | 2.3.0 freeform tool input against the mock's Responses and Chat endpoints (`scripts/parity/freeform230.py`; the mock streams `custom_tool_call` items): `execute` and `patch` as custom tools (free text, and the Lark patch grammar) on a model configured with `capabilities.freeform`, custom calls run with their object input, the stored parts, the files the patch wrote, and the replay of the calls as `custom_tool_call`/`custom_tool_call_output` in later requests; the formats a model lists (`["text"]`, `[]`, unset) deciding which tools go out custom; `openai/gpt-5.4-mini` freeform from the bundled models.dev catalog (and its `/api/model` capabilities); Chat Completions custom tools and a streamed `custom` call. Every request body (custom tools in full, function tools as one digest each, input/messages in full) is compared |
| codemode230 | 2.3.0 Code Mode (`scripts/parity/codemode230.py`): `search` over the built-in and fake MCP tools (whole and partial words, plurals, a namespace filter), an unknown tool's suggestion and namespace calls naming up to three tools, a compact JSON result; streaming `fetch` against mock routes that send chunks 80 ms apart (a reader, `for await` with a streaming `TextDecoder`, a second whole-body read failing, the response's keys and `Headers`, `bodyUsed`), a redirect whose open body the mock sees discarded, and a body left open at the program's end that the mock sees cancelled |
| codemode231 | 2.3.1 Code Mode (`scripts/parity/codemode231.py`): `Buffer` (text in each encoding, number reads and writes, views, Node's error codes, the `buffer` module, a Buffer returned and logged, a logging-only program with no `null` line); arguments of fake MCP calls crossing as host copies then JSON (a `toJSON` not run, functions left out, promises awaited, Dates/Sets/URLs/errors converted; an iterator, a symbol, `tools`, a Uint8Array and a Buffer refused; a rejected promise), `search("text")` and its input error's suggestion, the reworded diagnostics; a plugin (`crates/oc-plugin/tests/fixtures/codemode-rename-plugin`) renaming calls inside a program to another Code Mode tool (structured output returned) or to a direct or unknown tool (not available); a nested `worktree_remove` asking `edit`, whose `permission.asked` names the `execute` call as its source |
| console231 | OpenCode Console opt-in features against a local mock Console signed in with a fake API key (`scripts/parity/console231.py`; the mock answers the config with the headers a scenario turns on, the event stream over a WebSocket or long polls, the watch and artifact routes, and records every request with its sign-in headers). `console_watches` (2.2.7, `experimental.console_watches` + `x-opencode-event-watches`): the `console_watch` tools through Code Mode (a target, an MCP event type with minutes, the list, an unwatch of another session's watch, both kinds at once, the event types) and the catalog's `console_watch` namespace; a teammate's review waking the session (the steer and the model request it resumes), another machine's event left unacknowledged, a lease end reconnecting at once, two shell calls that printed a pull request URL (2.3.1's shell result has `exitCode` where the watch reads `exit`: neither binary watches them), a deleted session's watches cancelled and its later event acknowledged, the upgrade's sign-in headers. `console_watches_poll`: a refused upgrade, long polls with Console's cursor, a CI failure waking the session. `console_watches_off`: no flag, or no header: no socket, no request, no tools. `console_artifacts` (2.3.1, `artifacts` + `x-opencode-artifacts`): the providers, a publish over HTTP (prepare, only missing blobs, the publish with the session), an update over the same slug, a read Console can't serve, a name another member took, `artifact_create` from a session, the list and a delete, `artifact.updated`. `console_artifacts_quiet`: without watches the publish names no session; without the header `local` stays the default |
| clientmcp231 | Experimental client-hosted MCP (`scripts/parity/clientmcp231.py`; a scripted client over the harness's own WebSocket client, `scripts/parity/wsclient.py`): `clientmcp231_model_calls_client_tool`, a client named `tui` hosting `open_terminal` and `write_terminal` (the `initialize` it is sent, `/api/mcp` not listing it, the model calling both and a missing one through Code Mode with the session in `_meta`, the catalog update after it disconnects); `clientmcp231_stacked_clients`, two clients under one name (the newer, answering in binary frames, takes the calls; the older one after the newer disconnects); `clientmcp231_tickets_and_refusals`, the ticket route's checks and envelope, the socket's 401/403/400/404 refusals in order, a ticket presented for another name or directory staying valid for its own, a used one refused, a rejected `initialize` closing with 1011 and a reload with 1012 before the client attaches again |
| mcp243 | 2.4.3's MCP changes (`scripts/parity/mcp243.py`): `mcp243_invalid_configs`, servers with an empty command, an invalid URL, `redirect_uri` or `auth_server_metadata_url` (`failed` with the reason, no sign-in) beside an empty `redirect_uri` (unset), and the MCP sign-in integrations; `mcp243_prompt_arguments`, an MCP prompt as a command (`fake_mcp.py --prompts`): a missing required argument's usage line, a prompt the server refuses, the optional argument left out and the embedded text resource kept in the model request; `mcp243_legacy_http_quirks`, a legacy HTTP server answering the probe with a 500 (connected over the legacy handshake), its 404 with method-not-found for template listing (one session), then a 401 on every request (the prompt fails, `needs_auth`) |
| mcp245 | 2.4.5's MCP resilience (`scripts/parity/mcp245.py`, on `fake_mcp_resilient.py`, a legacy stdio server steered through a control folder, and a legacy HTTP fake): `mcp245_drop`, a server that exits during a tool call (the call's error, `failed` with the exit and stderr tail, its tools still in the next model request, the next call reconnecting it on a second spawn); `mcp245_saved_tools`, a restart with the server broken (`failed`, the saved tools and instructions still in the model request, a call that tries once more and says the server lost its connection); `mcp245_restart`, a legacy HTTP server answering a forgotten session with a 400 `No valid session ID provided` (the call reconnects on a new session) beside a server without OAuth answering the probe with a 401 (`needs_auth`) |
| optmcp245 | 2.4.5's opt-in `mcp_skills` (`scripts/parity/optmcp245.py`, on `fake_mcp_modern.py --skills`, a stdio server speaking 2026-07-28 that offers MCP Skills): `optmcp245_skills`, the listing (`team:deploy`), the skill file route, the skill tool on a listed skill, on one the server confirms (`team:skill://billing/disputes/SKILL.md`) and on one it doesn't, `read` on a skill file and a missing one, activating the skill and an unknown one, and the skill lines of each model request; `optmcp245_skills_off`, the same server with the flag off (no skills listed and no `skills/*` or `resources/*` request); `optmcp245_skills_tampered`, files that no longer match their listed digests refused by the file route, `read` and the skill tool. Its `model_speeds` scenarios went with the flag in 2.4.6 (#68766) |
| fcm231 | 2.3.1 opt-in `full_codemode` (`scripts/parity/fullcodemode231.py`), as 2.4.5 has it since S9: with `experimental.full_codemode` the tool definitions and Code Mode catalog the model sees (shell, read, edit, write, patch and websearch in Code Mode, all pinned; grep, glob and webfetch gone; `execute` with `timeout` and `background`), two parallel `tools.shell` calls, a read, a write and an edit through Code Mode, a Code Mode shell's `background` key (dropped), Node's `path` (both flavours, `node:path`, `require("path")`); `OPENCODE_FLAGS=full_codemode`; `experimental.all_flags` leaving the tools direct and programs without `path`; a script still running after its `timeout` (3 s) returning its receipt, listed as a running `codemode` job, and its `<background-result>` waking the session; a session-wide background request moving a script at once (only the parts are recorded: where the request's own notice lands relative to the receipt is a race) |
| fcm245 | 2.4.5 full Code Mode (`scripts/parity/fullcodemode231.py`): `background: true` starting a script as a job at once (a Code Mode shell's `timeout` dropped, so the command runs until it exits), the `Bun` global and `bun` module (a write, a read, a glob scan, a missing file's error, `typeof Bun.spawn`), and the `cancel` tool cancelling a background script quietly and answering an unknown ID as missing |
| fcm246 | 2.4.6 `full_codemode` handoff and restart (`scripts/parity/fullcodemode246.py`): during a handoff (`POST /api/experimental/persistent-pty/handoff`) a foreground `execute`, a `background: true` one and a Code Mode tool called at the top level fail on their calls with the restart message and start no job, and after the fallback (`persistentPty.shutdown`) a script runs again; a background or foreground script holding a live fetch body (which 2.4.6 refuses to snapshot) when the service is replaced through the handoff: the next service reports it interrupted, and the background one's notice wakes the idle session; a caller's cancel of a background script's job (`POST /api/experimental/job/{id}/cancel`) reported as a `cancelled` notice that wakes the session, and of a foreground script's job ending its call interrupted and its turn failed (`Step interrupted`), so a later service replacement resumes nothing; a direct shell call (Code Mode off for the agent) saving no `session.tool.durable` data |
| repl246 | 2.4.6 opt-in Code Mode REPL (`scripts/parity/repl246.py`, with `experimental.codemode_repl` and `full_codemode`): `repl246_bindings`, top-level `const`, `let` and function bindings kept across execute calls in later steps and later prompts, redeclared in a later cell, kept through a cell that throws, the execute description's REPL line (instead of "Each call is a fresh program") and the saved row's mode; `repl246_compaction_restart`, a REPL with state kept through a compaction and a server restart with no notice, and a session that never declared anything getting the "Code Mode REPL reset" notice (`metadata.notice: "repl-reset"`) once after a compaction; `repl246_fork_revert_remove`, a fork through the latest message carrying the state, a fork before the latest cell starting empty with the notice, a staged revert keeping the saved row and its commit deleting it (the next step gets the notice and the earlier binding is gone too), and removing the session deleting its row and keeping its fork's. The saved snapshots' bytes differ by design and are not compared |
| resume246 | 2.4.6 `full_codemode` resume after a restart (`scripts/parity/resume246.py`, with `full_codemode`, and `codemode_repl` for the cell): a service replaced through the handoff while a script that made a side effect (`POST /effect`) waits on a GET: `resume246_foreground_script` and `resume246_background_script` (the next service resumes the script, the call settles as "still running", the GET is sent again and the POST is not, and the result's notice wakes the session), `resume246_repl_cell` (a REPL cell resumed on the saved state, reading an earlier cell's binding), and `resume246_refused_live_body` (a script holding a live fetch body is not saved: reported interrupted, its call failed, its POST sent once). 2.4.6 restores an interpreter snapshot and ocd re-runs the script from its journal; the requests the mock saw are compared |
| cma245 | 2.4.5 opt-in `codemode_agents` (`scripts/parity/codemodeagents245.py`): the globals' shape and the argument errors a script catches; `agent()` with a schema, its first answer corrected and the second returned, the child marked closed and refusing a prompt with a 409; a worker's two asks answered in call order (one with a wrapped string schema), `jobs()`, `close()` and the closed handle's errors; `llm()` with a schema (forced `respond`, the system text and the identity, a retry naming what was wrong) and without; an `agent()` call the script never yields after starting nothing while an unawaited `llm()` is sent; and the script's end closing two workers and stopping an `agent()` child while their turns hang |
| cma246 | 2.4.6 opt-in `codemode_agents` (`scripts/parity/codemodeagents246.py`): with `full_codemode` too, an `agent()` child that starts a background script and ends its turn while the script still runs; the wait takes the script's notice as the child's next turn and returns that turn's text, not the interim one, without cancelling the script; without `full_codemode`, a child that runs a script and answers; and the guide following the session's agent: the full guide, then (switched to a primary agent denying `subagent`) the notice that agent() and agent.start() went before the `llm()`-only guide, the full guide again, and (an agent denying `execute`) the removal notice |
| foundation251 | 2.5.1's foundation (`scripts/parity/foundation251.py`): `foundation251_openapi`, `/openapi.json`'s operations (212), the `types` of `GET /api/event` (with `env_secret.updated`) and the description of every `experimental` config key; `foundation251_flags`, `GET /api/experimental/flag` (`full_codemode`, `mcp_apps`, `env_secrets`) by default, where a directory's config turns them on, and under six `OPENCODE_FLAGS` values (`all` turning `mcp_apps` on and not the opt-in-only `env_secrets`, `-mcp_apps` after `all`, `env_secrets` named, `google_ai_plan` no longer a flag); `foundation251_config`, the six new keys in schema order with `google_ai_plan` dropped, and a key that isn't a boolean; `foundation251_secret_routes`, `experimental.secret.list/set/remove` with `env_secrets` off (the 403, and the query and body checks before it); `foundation251_mcp_app_routes`, `experimental.mcp.app.resource/.call` with `mcp_apps` off; `foundation251_schema`, a fresh database's schema and the same database taken back to 2.4.6 (no `env_secret`, 74 migrations) and started again; `foundation251_all_turns_on_the_repl`, `OPENCODE_FLAGS=all` (every other flag named off, `machines` first) keeping a binding from one `execute` call for the next |
| instructions251 | 2.5.1's instruction state at fork and revert boundaries (#69000, `scripts/parity/instructions251.py`): `instructions251_fork_and_revert`, a session context entry changed before the second and third prompts, a fork before the second (its messages with the notices' `instructionDelta`, and its request: the parent's prompt and history, then the newest change and its own prompt), then the parent reverted to the second prompt and prompted again (the removed change sent again); `instructions251_fork_before_compaction`, a fork from before the parent's last compaction (the newest context in its system prompt, no copied notices); `instructions251_revert_removal_and_agent`, a revert that leaves an update behind (the source's removal sent again) and one between entering and leaving the plan agent (leaving it sent again) |
| ai251 | 2.5.1's AI wire and video jobs (`scripts/parity/ai251.py`): `ai251_chat_refusal`, a Chat Completions `delta.refusal` that finishes with `stop` (its text kept, the step failed as `content-filter` with raw `refusal` and left out of the next request) and one cut at `length`; `ai251_responses_refusal`, the same through the Responses `response.refusal.*` events and a `refusal` part (the mock's `refusal` turn option); `ai251_workers_tool_replay`, a Workers AI tool-call-only message replayed with `content: ""` and the same history sent to an OpenAI-compatible model; `ai251_temperature_dropped`, a plugin's `temperature`/`topP`/`topK` with a model whose config says `capabilities.temperature: false` and one that doesn't; `ai251_copilot_request_timeout`, a 408 `user_request_timeout` compacting and a plain 408 retried; `ai251_provider_setting`, a string `provider` setting on an OpenAI-compatible host left out of the body and OpenRouter's object one sent; `ai251_video_job_outcomes`, xAI jobs reporting an unknown status, a failure with and without a code, and `expired`; `ai251_openai_decisions`, `POST /generate/decisions` on the `openai/decisions` entry point |
| catalog251 | 2.5.1's models.dev catalog (`scripts/parity/catalog251.py`): `catalog251_bundled`, `/api/model`, `/api/provider` and `/api/model/default` on the bundled catalog (the compiled one the 2.5.1 binary embeds) with keys for six providers, then the models that carry `experimental` with `model_promotions` and `model_speeds` named off; `catalog251_fetch_and_cache`, a catalog served by the mock as models.dev (`OPENCODE_MODELS_URL` on loopback: tiered OpenAI and Anthropic models, OpenCode's dated Gemini prices, the ChatGPT plan lists, and `acme` with a base model and a tier on offer and a malformed tier list): the lists once it arrives, the one fetch without `If-None-Match`, the `models-dev:v7:catalog:<hash>` row and its check row (the gzipped snapshots decoded, with the second list where a provider has speeds, the dated prices and promotions, the digest and ETag; each binary's `version` left out), then `v5` and `v6` rows put beside it for this source and the default one (the next start frees this source's, keeps the default source's, and reads its own row without fetching) |
| speeds251 | 2.5.1's opt-in `model_speeds` and ordinary `model_promotions` (`scripts/parity/speeds251.py`): `speeds251_bundled_views`, `/api/model` on the bundled catalog with keys for six providers under five settings (both flags off, `model_promotions`, `model_speeds` named, `all` and `all` with `model_speeds` named; `all` always with `-machines`) and the models that carry `experimental`; `speeds251_fetched_views`, the same with `/api/provider` on a catalog from the mock as models.dev (catalog251's, with `speedy`'s Chat Completions and Messages tiers); `speeds251_flag_change`, the project's `opencode.json` edited while running (`model_speeds` on, then `model_promotions` instead, then both off): `config.updated`, the list once it changed and the `*.updated` events since; `speeds251_speed_request`, a session on `speedy`'s Chat Completions speed and then its Messages speed through the mock provider (`service_tier`, `speed`, the requests in full, the messages with their cost) |
| config251 | 2.5.1's config, policy and pairing changes (`scripts/parity/config251.py`): `config251_patch_agents`, `PATCH /api/experimental/config` with `agents` as a record of any agent (native blocks get `model#variant`; V1 `agent`/`mode` blocks edited in place with the variant split out, cleared and pruned; `{}` kept while a legacy key still supplies a model; comments kept; bad references refused, an empty agent ID dropped unchecked); `config251_patch_flags`, `experimental.mcp_apps` and `experimental.env_secrets` set, changed, removed and refused, and the flag route after each; `config251_identities`, OpenID Connect and command identities and `identity` on a provider and a remote MCP server decoded with the flag off, malformed ones refused; `config251_pairing`, the 400-day cookie and token stamp, an old stamp still accepted, tampered, foreign and non-canonical tokens refused; `config251_plugin_policy`, `plugin.use` against what npm installs (aliases, Git shortcuts, unparseable specs, resolved absolute paths, local plugins) with every package spec blocked |
| mcp251 | 2.5.1's default-on MCP changes (`scripts/parity/mcp251.py`, on a Streamable HTTP fake defined there that speaks 2026-07-28, or only the legacy handshake under `/legacy*`, and `fake_mcp_modern.py`): `mcp251_pool_by_default`, two Locations of one process configuring the same servers (a remote server with no `pool` discovered and listed once for both, one with `pool: false` once per Location, a legacy-only one with one shared attempt and then a session per Location, one configured `protocol: "legacy"` never tried shared, a local one with a fixed `cwd` and no `pool` spawned per Location); `mcp251_app_resources`, a server with an MCP App view (`ui://`) and a `ui://` template, `mcp_apps` off: `list_mcp_resources` for the server and for all servers leaving both out while the catalog route lists them, and `read_mcp_resource` giving the model parts without their `_meta` |
| copilot251, claude251 | 2.5.1's Copilot and local agent CLI changes (`scripts/parity/plugins251.py`, on the `plugin` group's Copilot mock and the `claude` group's stand-in): `copilot251_auto_tiers`, an account whose `/meta` enables two Auto tiers (a disabled one, a `manual` one and an unreadable entry left out) and whose pool has an `auto: true` model: the Auto variants, prompts routed with `tier`, the pick kept per tier, one untiered route for no variant and `default`, a tier the account lacks failing, a compaction whose next route fails keeping the last pick, and a second session whose tiered and untiered routes fail; `copilot251_auto_standard_tiers`, a failed `/meta` read offering the standard tiers and leaving any tier to the router; `copilot251_pdf_synced` and `copilot251_pdf_unsynced`, PDF input only on the models served on Messages or Responses, synced or from models.dev; `claude251_quota`, the local agent CLI's spent plan as `provider.quota` with and without a wait, and a plain failure staying `provider.unknown` |
| codemode251 | 2.5.1's Code Mode surface (`scripts/parity/codemode251.py`): `codemode251_description` and `codemode251_description_full_repl`, the shorter `execute` descriptions (#69169: plain, and full Code Mode with the REPL line); `codemode251_interrupted`, two fetches a failed sibling call stops and one still pending when the script returns, recorded `interrupted` (#68000); `codemode251_row_metadata`, a full Code Mode script's rows with each call's own metadata and a whole 17,000-character shell input, where a write's long content is still cut, and the model's copy without metadata (#69288); `codemode251_fetch_redirect`, `fetch` with `redirect: "manual"`, `"error"` and following through a 307 and a 301 (#69042); `codemode251_search_non_ascii`, tool search over descriptions in Chinese, French, Japanese, Thai, Russian and German (#69020); `codemode251_repair_top_level`, a top-level call to a plugin tool repaired against its Code Mode input (#69414); `codemode251_std_import`, psychoscript 0.16's `std:` import message |
| google251 | 2.5.1's Google AI Ultra plan sign-in (`scripts/parity/google251.py`), with no step that sends a code, refreshes or revokes (2.5.1's token and revoke URLs are fixed): `google251_integrations`, the plan's integration and Google's API-key integration renamed "Gemini API key"; `google251_sign_in_attempt`, the attempt (authorize URL params and their order, the loopback `/oauth2callback` redirect, `paste: true`), a stray callback, another path and a POST that leave it waiting, refused pastes, and the redirects that end it before a token request (a cancelled sign-in pasted and in the browser, Google's other errors, no code, a blank code), and a cancelled attempt; `google251_signed_in`, a stored sign-in that expires in a year: the `google-ai-plan` provider and models, the configured default model kept, the integration list with the connection; `google251_plan_requests`, model calls with the plan's base URL at the mock (the per-user quota endpoint, the bearer, the User-Agent, Google's 403/429/400 copy, a burst 429 and a 503 retried); `google251_auth_login_picker`, `auth login`'s picker in a terminal |
| mcpapps251 | 2.5.1's MCP Apps (#68890, #69264, #69443; `scripts/parity/mcpapps251.py`, on a Streamable HTTP fake defined there that speaks 2026-07-28, or the legacy handshake under `/legacy*`, offering a tool with a `ui://` view, one with the deprecated `ui/resourceUri`, an app-only one, one for no one, a result echo and a plain one, plus the view and a readme; `OPENCODE_FLAGS=mcp_apps` unless said, never `machines`): `mcpapps251_direct_calls`, each handshake's declared extensions, the tools the model is offered, and calls (plain, with an image, with links and embedded resources, the deprecated spelling, no view) with their `metadata.mcpApp` and what the model got; `mcpapps251_codemode_rows`, the same through Code Mode, `mcpApp` on the `execute` part's rows only; `mcpapps251_routes`, `experimental.mcp.app.resource` and `.call` with every permission asked: the view read without asking, other reads asked as `opencode_read_mcp_resource`, calls asked with `app: true`, declines, feedback, a failing call, tools the app may not call, unknown servers and sessions; `mcpapps251_denied`, deny rules refusing a call and a read without asking; `mcpapps251_off`, no flag: no extension, every tool offered, no `mcpApp`, both routes 403; `mcpapps251_config_flag`, the flag from `experimental.mcp_apps`; `mcpapps251_pool_flag_on`, `_off` and `_differs`, two Locations sharing one connection when they agree on the flag and not when they don't |
| repl251 | 2.5.1's Code Mode REPL persistence (`scripts/parity/repl251.py`, with `experimental.codemode_repl` and `full_codemode`): `repl251_trim_unload`, a 100 KB binding kept in memory while the latest cell used it, unloaded to the blob store once a cell passed without it (`trim()` after each cell), read back by the next cell that uses it, and redeclared while unloaded and unloaded again reading as the new value; `repl251_parse_error_keeps_state`, a cell that doesn't parse leaving the saved row untouched and the bindings in place, and a SyntaxError raised as the program runs saving what it declared first. Only the results, the notices and whether the saved state refers to blobs or changed are compared; the saved bytes differ by design |
| artifact251 | 2.5.1's artifact follow-ups (#69153, `scripts/parity/artifact251.py`, `artifacts` on, the `artifact-effect-plugin` fixture's providers, which publish nowhere; never `machines`): `artifact251_unconfirmed`, an artifact never pinned to a destination on a provider that can't read it back: the update and the delete refused with "couldn't confirm", the row left unpinned; `artifact251_publish_prompt`, `mini --prompt` in a terminal with a mock model calling `opencode_artifact_create` under `"*": "allow"`: the `artifact_publish` prompt's title line, `Publish "<title>" to <destination> (<visibility>)`, and the panel around it (no lines, so "No diff provided") |
| identities251 | 2.5.1's opt-in `identities` (`scripts/parity/identities251.py`, with `OPENCODE_FLAGS=identities`; every identity provider is a stand-in OpenID Connect issuer on 127.0.0.1 and every MCP server a 2026-07-28 fake there that refuses a request without the token it wants; the "browser" is urllib following the authorize redirect): `identities251_command_provider`, a command identity named by one provider that puts it only in a header, by one with a configured key and a stale `authorization` header (the token as its bearer), and referenced in a header by a provider that names none (its own key kept), with the providers' `experimental.identity`, the integrations, a prompt on each, the headers the mock got and how often the command ran; `identities251_oidc_provider`, a provider naming an OpenID Connect identity: its integration's one sign-in method, a prompt before signing in (refused with the identity's message), the sign-in (the authorize URL's shape, the listener's page, the attempt), the shared connection and its label, a prompt with the access token as bearer, the issuer's token requests, then signing out and a prompt again; `identities251_mcp`, remote MCP servers naming a command identity (its token as bearer, no integration) and an unsigned OpenID Connect one (needs a sign-in, its integration offering the identity's sign-in), then the sign-in through that server's integration and the server connecting; `identities251_flag_off`, the same configuration with the flag off |
| litellm251 | 2.5.1's opt-in LiteLLM provider (`scripts/parity/litellm251.py`, with `OPENCODE_FLAGS=litellm` unless said; the proxy is a stand-in on 127.0.0.1 on a port fixed per suite run, serving the model routes captured from LiteLLM 1.112.1 (`crates/oc-core/tests/fixtures/litellm.json`), refusing them without a key it issued, publishing `/.well-known/litellm-cli-auth`, and forwarding chat to the suite's mock; the "browser" is urllib following its authorize redirect): `litellm251_flag_off`, a hand-written `litellm` provider and LiteLLM's env variables without the flag (config's key method, its one model, no request to the proxy, the sign-in refused); `litellm251_env_key`, `LITELLM_PROXY_API_KEY` and `LITELLM_BASE_URL`: the integration and its env connection, the discovered provider and models (smallest limits, tools/images/PDFs, prices, variants, the Claude cache format), the proxy's requests and a prompt through it; `litellm251_connect_key`, both methods asking for the proxy URL, a key connected with it as `/v1/`, and models from `/v1/models` behind a gateway; `litellm251_sign_in`, the browser sign-in with a configured `baseURL` and headers (the attempt by shape, the listener's page, the client registration and code exchange, the connection labelled with the user and team), the catalog, a prompt with the issued key, then removing the connection, which revokes its refresh token |
| automation264 | 2.6.4's automation changes, against the 2.6.4 binary (`scripts/parity/automation264.py`): `automation264_update`, creating with `timeout` and `state` and the timeout errors, then `PATCH /api/experimental/automation/{id}` with a new trigger and state, `expires: false`, a rename, `state: null`, a code action's timeout and its removal when switching to a prompt, and the errors (a bad trigger, a prompt timeout, a malformed body, an unknown id); `automation264_shell_timeout`, a shell action with `timeout: "1 second"` run now, stopped and failed with "Timed out after 1 second"; `automation264_notices`, Run now admitting the prompt as a synthetic steer the model answers (description, `source: "automation"`, `trigger: "manual"`), and a pause notice to the owning session when a target session is gone |
| foundation264 | 2.6.4's foundation, against the 2.6.4 binary (`scripts/parity/foundation264.py`): `foundation264_openapi`, `/openapi.json`'s operations (217), the `types` of `GET /api/event` (with `session.asset.added/updated/removed`) and the description of every `experimental` config key; `foundation264_flags`, `GET /api/experimental/flag` (`full_codemode`, `mcp_apps`, `env_secrets`, `sidebar_multi_select`, `no_project`) by default, where a directory's config turns them on, and under six `OPENCODE_FLAGS` values (`all` turning `sidebar_multi_select` and `no_project` on, `-no_project` after `all`, the opt-in-only `codemode_wait` and `idle_compaction` named, `env_secrets` after `all`, the removed `litellm`, `identities` and `mcp_skills` named); `foundation264_config`, the ten new keys in schema order with `litellm`, `identities` and `mcp_skills` dropped (the deprecated `session_tools` kept), and keys that aren't booleans; `foundation264_flag_off_routes`, `experimental.session.asset` with `session_asset` off (the 503, and the path and query checks before it, `model.list`'s `types` beside it) and `experimental.location.scratch` with `no_project` off (the 403, and a location that doesn't exist); `foundation264_schema`, a fresh database's schema and the same database taken back to 2.5.1 (no `blob_ref_v2`, `session_asset`, `blob_v2_session_hash_idx` or `automation.timeout`; 75 migrations) and started again |
| language264 | 2.6.4's language (psychoscript 0.20.0) through Code Mode's `execute`, against the 2.6.4 binary (`scripts/parity/language264.py`; one program per step; `session.created` and the instructions' hashes left out, as other batches port 2.6.4's prompt texts): `language264_typescript`, type-only syntax erased (annotations, an interface, a type alias, `as`, `satisfies`, `!`, type arguments, an overload, an abstract class and method, declared and optional fields); `language264_refused`, TypeScript with runtime meaning refused before the program runs (an enum, a namespace with a value, a parameter property, a decorator, `import =`, `export =`, `<T>x`); `language264_syntax_errors`, parse errors naming the token (an identifier, a number, a string, the end of input, a punctuator) with their code frames, an export's, and a 200-character line framed around its column; `language264_method_source`, method source text without its TypeScript modifiers and the comments between them; `language264_typed_arrays` (S12), the twelve typed array kinds: views of four kinds over one ArrayBuffer, each kind's conversions, sorting, a mapped copy, a `%TypedArray%` method on a Uint8Array and the console's view of them; `language264_typed_array_boundaries` (S12, in full Code Mode, `session.usage.updated` also left out as it races each script's job event), a Float32Array and a BigInt64Array refused as results, an ArrayBuffer and a DataView as before, and an ArrayBuffer, a Uint8Array, a Float32Array and an Int32Array refused as a tool's argument with their own texts |
| tools264 | 2.6.4's tools and shell, against the 2.6.4 binary (`scripts/parity/tools264.py`): `tools264_truncation`, `seq 1 3000`, a 120,000-character line and a malformed `read` input quoted back, kept head and tail around "[lines a-b of N cut (size); full output saved to …]" (stored and sent to the model); `tools264_shell_environment`, a pipe shell's `NON_INTERACTIVE_ENV` variables and the offered shell `timeout` and grep `literal` texts; `tools264_shell_structured`, with `full_codemode`, a program reading the shell's structured output (`truncated` always present); `tools264_last_step`, an agent with `steps: 2`: the last request keeps its tools and history with no `tool_choice` and ends with "This is your last step…", and its tool call is refused; `tools264_read_glob`, read's media text with path and type, glob in directories named `null` and `undefined`, a literal grep for `a|b`; `tools264_image_every_image`, `generate_image` (the mock model named) with `aspect` and `resolution` saving both images the provider returned (`cat.png`, `cat-1.png`) and refusing a bad `aspect` |
| codemode264 | 2.6.4's Code Mode surface, against the 2.6.4 binary (`scripts/parity/codemode264.py`): `codemode264_catalog` and `codemode264_catalog_full`, a session's first request (plain and full Code Mode): the execute description with its `sessionID` line and the catalog as blocks (#68798, #70429); `codemode264_session_id`, `sessionID` beside an input block and `opencode:///api/session/current` asked as a plain path; `codemode264_direct_tools`, a direct `glob` called by its ID inside `execute`, hidden from `tools` and `search`, and `patch` (not offered to this model) unknown (#69434); `codemode264_ran_calls`, the calls that already ran listed after a failing call and after a program error (#69795); `codemode264_expected_input`, an invalid call's "Expected input:" inside Code Mode and not on a direct call (#69165); `session.created` and the instructions' hashes left out, as other batches port 2.6.4's prompt texts |
| fcm264 | 2.6.4 full Code Mode follow-ups, against the 2.6.4 binary (`scripts/parity/fullcodemode264.py`): `fcm264_background_receipt` and `fcm264_moved_receipt`, a `background: true` script and one still running after its `timeout` (300 ms): the receipt's "You'll be notified when it finishes. Don't poll, sleep, or run it again." and the `<background-result kind="codemode">` notice that wakes the session (#69949, #70518); `fcm264_file_result`, a background script whose result carries an image, saved into the job output and named in the notice (#69949); `fcm264_batching_line`, a full Code Mode session's first request with the Code Mode batching line in place of the parallel tool line (#69826) and the execute description's background line; `fcm264_bun_array_buffer`, `BunFile.arrayBuffer()` as an `ArrayBuffer` of only the bytes read, taken by `Bun.write` and a file writer, and their refusals' texts (#70511); `fcm264_shell_timeout`, with `codemode_shell_timeout` a Code Mode shell's `timeout` stopping the command and throwing with the output so far, 0 as the default, and the shell's definition without `shellID` or `pid` (#69797) |
| catalog264 | 2.6.4's models.dev catalog, against the 2.6.4 binary (`scripts/parity/catalog264.py`): `catalog264_bundled`, `/api/model`, `/api/provider` and `/api/model/default` on the bundled catalog (the compiled one the 2.6.4 binary embeds) with keys for six providers, then the models 2.6.4 changes (Claude's 1M windows capped at 432k, the declared default variants, OpenAI's Persistent variant and context caps under an API key) and every `experimental.defaultVariant`; `catalog264_fetch_and_cache`, a catalog served by the mock as models.dev with the v9 request (`speech` among the types; catalog251's catalog plus Claude models, `gpt-6.3-astra`, `acme` models whose declared default its API does or doesn't offer, a speech model and a transcription model on Chat Completions): the lists and those models once it arrives, the one fetch without `If-None-Match`, the `models-dev:v9:catalog:<hash>` row and its check row, then `v7` and `v8` rows put beside it for this source and the default one (the next start frees this source's, keeps the default source's, and reads its own row without fetching; from the 2.6.7 catch-up the row is `models-dev:v10` and a `v9` row is seeded and freed too, so the group runs against the 2.6.7 binary); `catalog264_malformed_row`, the row replaced by one that isn't JSON beside fresh check metadata (the start serves the bundled catalog, evicts both rows and fetches again without `If-None-Match`) |
| web264 | 2.6.4's web UI and cookie-free pairing, against the 2.6.4 binary with ocd serving the same release's Rune Web (`scripts/parity/web264.py`): `web264_assets`, the shell, deep routes and 24 assets (boot, app and wasm files, the service worker, fonts, icons, dictionaries, plugin packs, math, locales, the first split chunk) with no `Accept-Encoding`, `br`, `gzip` and all three: status, headers, what the ETag is the digest of and the decoded body's digest; HEAD; 12 missing static assets (`no-store` 404s) and a POST; `web264_revalidate`, `If-None-Match` with the tag as sent, weak, in a list, `*`, another tag and the other encoding's tag; `web264_pairing`, a browser's pairing link redirected to `/#pair=<code>` (`no-store`, no cookie, the code kept, unknown and encoded codes), the code redeemed once as JSON, the token by Basic, and session cookies (port, `4096`, plain, same origin, beside the password) refused |
| ai264 | 2.6.4's AI wire, against the 2.6.4 binary (`scripts/parity/ai264.py`; `session.created`, the instructions' hashes and the system prompt left out, as other batches port their 2.6.4 texts): `ai264_gpt5_defaults`, an OpenAI Responses `gpt-5` sending the default `reasoning` (medium effort, auto summary) next to the route's `store: false` and `include`, and `gpt-5-search-api` (not reasoning in the bundled catalog) sending none; `ai264_provider_options`, an OpenAI-compatible provider's settings: an untyped option and a wire field sent as written, `reasoningEffort` mapped, `extraBody` merged, `includeUsage: false` turning `stream_options` off, and `logitBias`, `name` and `structuredOutputs` never sent; `ai264_reasoning_only_reply`, a reasoning-only reply left out of the next Chat Completions request (from 2.6.7 the nudge for a visible response, then the second prompt's) |
| server264 | 2.6.4's server, PTY and plugin changes, against the 2.6.4 binary (`scripts/parity/server264.py`): `server264_catalog_etags`, the eight catalog reads plain, gzipped, cross-origin and as `HEAD` (a weak ETag of the bytes before compression, `no-cache`, `Vary: Accept-Encoding, Authorization, X-OpenCode-Directory, Origin`, `access-control-expose-headers: etag,vary`, the keep-alive headers, a compressed answer's length), reads that get no ETag and a preflight asking for `If-None-Match`; `server264_revalidate`, `If-None-Match` as sent, strong, lowercase, listed, `*`, with gzip asked for, another tag and empty (bodiless 304s with the validators), `HEAD` and a non-catalog route; `server264_event_stream`, `GET /api/event` under ten `Accept-Encoding`s (gzip only when named with a non-zero weight, any case), its headers and first event; `server264_keep_alive`, two HTTP/1.1 requests on one connection, `Connection: close`, HTTP/1.0 with and without keep-alive, a 401; `server264_job_cancel_quiet`, three background shells cancelled with `quiet=true` (no notice, gone from the list), without `quiet` and with `quiet=false` (a notice each), an unknown job and an invalid `quiet`; `server264_integration_status`, OAuth and command status and OAuth completion of an unregistered and a registered integration; `server264_session_generate_files`, `session.generate` with a text file and a skill (the model request), an unknown skill and an archive (400s on `skills` and `files`); `server264_plugin_gui`, `plugin.gui` for a local plugin with a `plugin.toml` (its bundle, the revision as a SHA-256), a legacy `.cjs` one and an unknown id, and the plugin list's features |
| gateway264 | 2.6.4's gateways, against the 2.6.4 binary (`scripts/parity/gateway264.py`; the gateway is a stand-in on 127.0.0.1 on a port fixed per suite run, with a Kong route that forwards chat to the suite's mock): `gateway264_discovery`, two providers config writes with `discovery`, one on an OpenAI-style list (paged by `after`, a configured key and header, a configured model kept as written) and one on an OpenRouter-style list (names, limits, modalities, tools and reasoning, prices), with the providers, their models and the gateway's requests; `gateway264_kong`, Kong with a route config names (the key method without the route form), a key connected in `/connect`, the discovered catalog with the key in `apikey`, a prompt through the route (the bearer token moved to `apikey`) and a prompt on a model the route denies (Kong's 403 rewritten); `gateway264_names`, LiteLLM and Kong at a URL nothing answers, named after their integrations before any discovery, and LiteLLM's integration offering no method while a command identity supplies its token |
| gatewayopt264 | 2.6.4's opt-in gateways and `identity_status`, against the 2.6.4 binary (`scripts/parity/gatewayopt264.py`; Portkey and Bifrost are stand-ins on 127.0.0.1 on a port fixed per suite run that forward chat to the suite's mock): `gatewayopt264_portkey`, Portkey (`portkey` on) with a gateway config names, a key connected in `/connect`, the Model Catalog discovered over its pages and a prompt, with the gateway's requests; `gatewayopt264_bifrost`, Bifrost (`bifrost` on) likewise, plus a prompt on a model the virtual key may not use (Bifrost's 403 rewritten); `gatewayopt264_identity_status`, the integrations of a provider under an OpenID Connect identity nobody signed in to and one under a command identity, with `identity_status` on and off (from the 2.6.7 catch-up the flag has graduated, so both arms ask for the sign-in; identical against the 2.6.7 binary) |
| session264 | 2.6.4's session and runner, against the 2.6.4 binary (`scripts/parity/session264.py`): `session264_cross_session`, a Code Mode script that creates a session in a subdirectory with `opencode.session.create`, is refused a missing directory and a subagent (explore), fails to prompt an unknown session and queues a prompt to itself with `opencode.session.prompt`; the queued prompt's `sessionOrigin` metadata, the sessions created, and the next request with "[From session … — respond normally here, do not reply back unless asked]" before it (#71503); `session264_folder_gone`, a child of a session whose folder was removed answering 400 `InvalidRequestError` (#70244); `session264_agents`, general without its `subagent` deny and explore's 2.6.4 description (#70264, #69570) |
| project264 | 2.6.4's project icons, temporary directory and question texts, against the 2.6.4 binary (`scripts/parity/project264.py`): `project264_icons`, six fixture projects resolved and their stored icons compared byte for byte (an Icon Composer bundle with a gradient fill, a hidden group, a scaled and moved layer with a solid fill, a raster and a gradient-filled layer composited into one SVG; a deep `.icns`'s embedded PNG over a root favicon; `src-tauri/icons` over the root favicon; a root favicon over a deeper touch icon; a keyword-only fill giving the plain layer; skipped and hidden folders giving none), then one project's icons deleted and a session created there: its icon cleared; `project264_prompt`, a build turn and a plan turn: the temporary directory's own block right after `</env>` (the path left out, and that it exists), the system prompt's `question` guidance, plan mode's question wording and the `question` tool's description |
| media264 | 2.6.4's media, against the 2.6.4 binary (`scripts/parity/media264.py`): `media264_interactions_images`, a Google image model on the Interactions API (`google/interactions-images`) through `POST /generate/image`: the background interaction's body (`background`, `store`, `response_format` with `0.5K` as `512`) and its poll, two images from the `model_output` step (not the thought), usage with thinking in the output and the interaction's metadata, then a withheld result, a failed interaction, a text-only answer and `n: 2` refused before sending; `media264_deepinfra_images`, DeepInfra's images entrypoint under its `/openai` path, an edit uploading its one image as `image` and two images refused; `media264_meta_video`, Meta Muse Video 2 (`meta/videos`) through `POST /generate/video`: the start frame first among the reference images, the finished job and its video from the `/content` path, an end frame and a silent video refused; `media264_responses_audio`, the read tool's MP3 sent on to an OpenAI Responses model as `input_audio` |
| optin264 | 2.6.4's core opt-ins, against the 2.6.4 binary (`scripts/parity/optin264.py`; never `machines`): `optin264_media_blob_store`, `media_blob` on the blob store (#67909): a pasted image and a read tool's image share one read-only file in `<data>/blobs` and one `blob_v2` row for the session with its `blob_ref_v2` refs, a text attachment stays inline, the stored rows, reads with and without the media capability, and the model requests naming the image's stored file on both turns; `optin264_media_blob_in_use`, deleting a blob a pending prompt references (409 `ConflictError`), then the row gone with the cancelled prompt (404) and its file removed once the store reclaims it; `optin264_no_project_scratch`, `no_project` on (#71430): two scratch locations (new private folders under `<data>/scratch`, mode 0700), sessions there in their own hidden `scratch-<uuid>` projects (never listed; updating one is a 404), and a move into a listed folder |
| cli264 | 2.6.4's sign-in and Go changes the server shows, against the 2.6.4 binary (`scripts/parity/cli264.py`): `cli264_go_refusals`, Console's Go-active free limit (429 with `retry-after: 3600` and `x-should-retry: true`) stored as `provider.go-active` with its message and asked once, a Go refusal with 2.6.4's extended metadata (plan, window, Console's steps) as `provider.go-access`, and an empty Go balance (402) as `provider.quota` (`session.created`, which carries the binary's version, left out). The batch's CLI and terminal UI changes need the network, a real service, a sign-in or a terminal, so ocd's own tests cover them |
| speech264 | 2.6.4's speech and transcription routes, against the 2.6.4 binary (`scripts/parity/speech264.py`; the mock answers `/audio/speech`, `/audio/transcriptions`, `/tts` and `/listen` from its media queue): `speech264_speech`, `POST /generate/speech` on an OpenAI speech model streamed over SSE (mp3 and pcm), `tts-1` answering bytes, xAI's `/tts` (wav), each with its media type, `cache-control: no-store` and the bodies sent, then a voice the provider refuses (502 before any audio), `language` on OpenAI refused before sending, an unknown model, a chat model and empty text; `speech264_transcription`, `POST /generate/transcription` on a model whose package names the OpenAI transcription protocol (the multipart fields, language and prompt; word and segment times only when asked), Deepgram's `/v1/listen` with word times, a protocol package without an entrypoint, images on a dedicated model, empty audio, a non-audio type, an unknown model and a speech model; `speech264_chat_transcription`, an audio-capable chat model (the transcription prompt and the audio between its markers, the answer's text and tokens) and timestamps refused before any request |
| repl264 | 2.6.4's Code Mode REPL, against the 2.6.4 binary (`scripts/parity/repl264.py`, with `experimental.codemode_repl` and `full_codemode`): `repl264_global_this`, a cell that only writes `globalThis` properties (a value and a closure) saving a row, later cells reading and writing them by bare name, `typeof` of a missing name, a bare write to a missing name, declaring or reassigning `globalThis` refused, the properties kept through a server restart, another session's `globalThis` its own, and the execute description's REPL line (#69834, #70002, #70294, #69821, #71719); `repl264_typescript`, TypeScript cells (interfaces, generics, `as` and `!`) whose declarations persist, and an `enum` refused before the cell runs; `repl264_warm_not_empty`, a session whose cells declared nothing getting no reset notice after a compaction, and one that never ran a cell getting it once (#69721); `repl264_bad_blob`, a blob overwritten with bytes that aren't zstd while the server is stopped: the cell that reads its binding fails with "Unreadable REPL blob <hash>: a saved variable can't be loaded anymore. ..." and the row and the other binding stay (#70217). The saved bytes differ by design, so blob hashes are masked |
| join264 | 2.6.4's `subagent_join` core, against the 2.6.4 binary (`scripts/parity/join264.py`; the flag named in the project's config, as a release needs): `join264_held_report`, a child that starts a background shell and ends its turn: no report while the shell runs, then, once its notice wakes the child, one `completed` report with both turns' final texts (#71464), the jobs listed meanwhile, and the `subagent` and `shell` tools as offered with the flag (the idle-only wording, `persistent` and the cleanup line); `join264_persistent_shell`, a child's `persistent: true` shell (no `background`, its timeout ignored): listed with `persistent`, the child's report sent at once without it, and a quiet cancel leaving no notice (#71445); `join264_run_persistent`, `run` whose prompt starts a persistent shell: it exits once the turn settles, and the shell is cancelled quietly, so no notice starts another turn (#71528) |
| asset264 | 2.6.4's session asset index (#69730), against the 2.6.4 binary (`scripts/parity/asset264.py`, `session_asset` in the base configuration): `asset264_off`, the flag off (on only in the project's config): `experimental.session.asset`'s query checks (`limit` a positive integer, the `cursor`, then order, type, source and booleans, first issue only) before the 503, and a missing session's 503; `asset264_list`, an imported session's images, videos, audio and documents (inline, `file://` and path attachments, tool output, `read` and `write` calls, a failed call, files a finished reply names inside and outside code blocks, a generated image, an unfinished reply) listed whole, again, distinct, by type, source and message, paged both ways, with counts, past the end and before a staged revert, the `session.asset.added` events of the first list, and a missing session's 404; `asset264_events`, a committed revert's `session.asset.removed` and no event for a file created after it was checked |
| mcp264 | 2.6.4's MCP changes, against the 2.6.4 binary (`scripts/parity/mcp264.py`, on a Streamable HTTP fake defined there that speaks 2026-07-28): `mcp264_tool_schema_order`, a tool whose `inputSchema` lists `required`, `additionalProperties`, `properties`, `$schema` and `type` in that order: the schema the model is offered (with the key order of every object in it) and the call; `mcp264_resource_reads`, `read_mcp_resource` on a text-only resource, on one with a text part and a PNG blob, and on one the server answers 503 the first time: the tool results in the session, what the next model requests carry, and the reads the server saw |
| agentcli264 | 2.6.4's local agent CLI provider changes, against the 2.6.4 binary (`scripts/parity/agentcli264.py`, on the `claude` group's stand-in): `agentcli264_windows`, the login check's windows and the models' names and families, then a chat that finds a smaller window when it starts and another after switching models, each saved to the model list, with the stand-in's wire (where the windows were asked, the tools offered); `agentcli264_quota_body`, a spent plan's quota error with the rejected window as its response body, and the CLI's own limit error without one |
| cmjoin264 | 2.6.4's `subagent_join` in Code Mode, against the 2.6.4 binary (`scripts/parity/cmjoin264.py`; the flag named in the project's config with `codemode_agents`): `cmjoin264_agent_joins_shell`, an `agent()` child that starts a background shell and ends its turn: the wait takes the shell's notice as the child's next turn and returns both turns' final texts, and the child's task has no line telling it to wait for its background work (#71470); `cmjoin264_worker_joins_shell`, a worker whose first ask starts a background shell: the ask joins it and answers with both turns' texts, the second ask with its own turn only; `cmjoin264_agent_persistent_shell`, an `agent()` child's persistent shell: not waited for, the answer comes back at once, and closing the child stops it |
| persistent264 | 2.6.4's OpenAI Persistent mode, session side (#70452, #70814, #70824), against the 2.6.4 binary (`scripts/parity/persistent264.py`; the `openai` provider's base URL on the mock, over HTTP, its bundled `gpt-6.3-astra`): `persistent264_on_off`, the `persistent` variant selected for one prompt and `high` for the next: the `<persistent_mode>` instruction entry and its block in the first request, the 24-hour deadline and the time as developer messages ahead of the prompt with reasoning effort `disabled`, then the entry removed, the "no longer applies" update and the notice that the budget no longer applies; the session's messages (the reminders as hidden synthetic messages with their `openai.persistent-reminder` state). Clock and deadline times are masked, and the reminders' `session.synthetic` events left out |
| catalog267 | 2.6.7's models.dev catalog and Persistent mode (#74258, #73058), against the 2.6.7 binary (`scripts/parity/catalog267.py`): `catalog267_bundled_persistent`, the bundled catalog (the compiled one the 2.6.7 binary embeds) with keys for OpenAI, Azure and OpenCode: every model offering the `persistent` variant (OpenCode's, Azure's and OpenAI's `gpt-6.3-astra`, OpenAI's `gpt-6.3-astra-healthcare` and their fast modes) with its settings, and the variants of GPT models whose Chat Completions routes list fewer efforts; `catalog267_fetched_reasoning`, a catalog served by the mock as models.dev whose APIs declare their own `capabilities.reasoning` (a Responses route with `disabled` and a default, the OpenAI-compatible Responses package, a Chat Completions route listing fewer efforts, a route turning reasoning off, one whose reasoning doesn't decode beside a good one, one without its own) and OpenAI's `gpt-6.3-astra` as older catalogs list it, beside a copy on the Chat Completions package: each model's variants, Persistent settings and default variant, then the OpenAI models with `opencode.provider.openai.persistent-reminders` disabled; `catalog267_persistent_gateway`, Persistent mode on OpenCode's `gpt-6.3-astra` (the provider's base URL on the mock): the instruction entry and block, the reminders as developer messages and effort `disabled`, then on `high` the removal and the off notice, as in `persistent264` |
| kimi264 | 2.6.4's Kimi prompt (`opencode.prompt.kimi`, #70123), against the 2.6.4 binary (`scripts/parity/kimi264.py`): `kimi264_prompt`, one prompt on each of six configured models: Kimi's note appended (once, after the base prompt and before the identity) for a `kimi` id without a family, a `kimi-pro` family whatever the id, and a model named "Kimi Latest"; not for a `qwen` family whose id says kimi, nor an id and name without it. Only the note and what surrounds it are recorded |
| foundation267 | 2.6.7's foundation, against the 2.6.7 binary (`scripts/parity/foundation267.py`): `foundation267_openapi`, `/openapi.json`'s operations (214: no `experimental.secret.*`), the `types` of `GET /api/event`, the `experimental` config keys in order with their descriptions (`litellm_gateways` after `sqlite_fts`, no `identity_status`), and `plugin.gui`'s query parameters (`include`, `revision`), description and answer (`files`, `filesError`), with schema references resolved; `foundation267_flags`, `GET /api/experimental/flag` by default, where a directory turns flags on (with `litellm_gateways` and `identity_status`), and under six `OPENCODE_FLAGS` values (each `all` naming `machines` off; two name the removed `env_secrets`, `codemode_wait` and `idle_compaction`, as does a directory's config); `foundation267_config`, `litellm_gateways` kept after `sqlite_fts`, `identity_status` dropped like any unknown key, and a `litellm_gateways` that isn't a boolean rejected; `foundation267_plugin_gui`, `plugin.gui` for a plugin that doesn't exist with `include=files` and `revision` (404), a bad `include` and a missing `id` (400); `foundation267_removed`, what 2.6.7 removed where a client or config still names it (batch S1): `experimental.secret.*` (GET, PUT, DELETE, by default and where a directory turns `env_secrets` on), a config naming `env_secrets`, `codemode_wait` and `idle_compaction` (booleans or not), and four `PATCH /api/experimental/config` calls naming them (beside `mcp_apps`, alone, not a boolean, null) with the global file each leaves and the flag route after |
| gui267 | 2.6.7's GUI plugin files (#73679, #73905), against the 2.6.7 binary (`scripts/parity/gui267.py`; revisions hash the plugin's path and modification time, so they are compared as relations: 64 hex digits, equal to the plain bundle's or not, and equal to `sha256(JSON.stringify([revision, files]))` computed by the scenario): `gui267_files`, `plugin.gui?include=files` for a local plugin's folder: the kept files sorted by path with their contents (scripts, styles, JSON, HTML, WGSL, `plugin.toml`, SVG icons at most two folders below `icons/`; no `.d.ts`, other SVG, Markdown, hidden, `node_modules` or `target` folder, file that isn't UTF-8 or link out of the folder; a link inside it under its own name, a looping folder link once), a matching `revision` answering without files, a stale or empty one with them, and `revision` alone changing nothing; `gui267_limits`, 512 kept files passing and a 513th failing, a 2 MiB file passing and a larger one failing (large files that aren't kept count for nothing), more than 16 MiB in all failing, each with its `filesError`, the bundle's own revision and no files; `gui267_watch`, the folder watched: a GUI script edit and a script added in a new folder change the revision and announce `plugin.updated`, while edits to a file that isn't kept or under the folder's `node_modules`, `.git` or `target` announce nothing |
| tools267 | 2.6.7's Code Mode and tool fixes, against the 2.6.7 binary (`scripts/parity/tools267.py`): `tools267_definitions`, the `read` and `execute` definitions the model is offered (`limit` with `exclusiveMinimum: 0`, the reworded `fetch` line) and `read` with `limit: 0` failing validation before any permission; `tools267_codemode`, with `full_codemode`, the full `execute` description, `read`'s signature (`@integer @exclusiveMinimum 0`) and a `limit: 0` call inside a script, an MCP tool whose input has an empty enum (`fake_mcp.py --never`: `choice: never`), and a walk over `"tools.read".split(".")` whose UnknownTool message quotes `tools.tools.read`; `tools267_websearch_consent_disable`, the consent form answered "Disable web search" ("Web search is disabled. Set websearch.provider or choose a provider to enable it."); `tools267_websearch_none` and `tools267_websearch_disabled`, no provider (a `websearch.use` policy denying them all) or `websearch: false`: the tool isn't offered and a call the model makes anyway fails as an unknown tool. "No web search provider is configured…" (unreachable once the tool is hidden), the hosted provider's 402 text and the subagent `persistent` variant need a hidden tool, a Console sign-in or a model the mock doesn't declare, so ocd's own tests cover them |
| litellm267 | 2.6.7's LiteLLM changes (#74424 #69752 #71623), against the 2.6.7 binary (`scripts/parity/litellm267.py`; the proxies are `litellm251`'s stand-ins on 127.0.0.1 on ports fixed per suite run, models.dev is each binary's bundled catalog, and `litellm_gateways` is named in `OPENCODE_FLAGS` where said, never with `machines`): `litellm267_models_dev`, a key connection's models filled in from models.dev by the model the proxy sends them to, a `base_model` or the exposed name (an exposed name of one model sent to another, LiteLLM's limits, tools and prices kept ahead, an embedding model left out unless config lists it, a model nobody describes); `litellm267_reasoning_efforts`, `reasoning_effort_levels` and `default_reasoning_effort` as variants and the default effort (repeated, empty, `default` filtered, a default alone or not offered, levels without `supports_reasoning`, deployments that share, disagree or only partly declare, levels and defaults against models.dev's, a configured `reasoningEffort`); `litellm267_moved_proxy`, a browser sign-in, a prompt with its key, then the config pointing `litellm` at another proxy after a restart: the connection's `needs_auth`, the models, a prompt to a configured model and what the other proxy got; `litellm267_gateways_off`, two providers config gives `canonical: "litellm"` without the flag (config's key method, no discovery); `litellm267_gateways`, the same with `litellm_gateways`: each gateway's integration beside the built-in one, a sign-in to one, both catalogs, a prompt through its proxy, both proxies' requests, then removing the sign-in (the revokes and the models after) |
| ai267 | 2.6.7's AI wire (#74847 #74842 #74387 #74378 #70736 #74596 #74896 #74828), against the 2.6.7 binary (`scripts/parity/ai267.py`; every provider, decision host and models.dev is the mock; `session.created` and the instructions' hashes left out): `ai267_thinking_titles`, Claude with `thinking.display: "titles"` on Opus 5.6 and 4.8 (the titles beta in `anthropic-beta`, beside the binding beta on 5.6) and `summarized` on Sonnet 4.5 (no titles beta), then Bedrock Converse's `anthropic_beta` for the same two models (their answers refused); `ai267_schema_enforcement`, an Anthropic tool call stopped with `schema_enforcement_failed`, failed as a retryable incomplete stream (the open call not run) and answered by the retry; `ai267_strict_history`, a Mistral model whose first request failed: the next request merges the two user messages; `ai267_parallel_index`, two parallel read calls streamed at the same `index` with their own `id`s, both run and replayed; `ai267_decisions`, POST `/generate/decisions` on `azure/decisions` (deployment URL, `api-version`, `api-key`) and `google-vertex/decisions` (Interactions base URL, bearer access token); `ai267_bedrock_keyless`, a Bedrock provider naming a command identity (its token as `authorization`, no SigV4 headers despite configured keys) and one that also sets `auth: "sigv4"` (the model fails to load); `ai267_settings_isolation`, a `canonical: "amazon-bedrock"` provider on the OpenAI-compatible package (no `region`, `profile` or `auth` in the body, `${AWS_REGION}` filled in the URL) and a `canonical: "google-vertex"` one on the Anthropic package (no `project` or `location`); `ai267_empty_catalog`, a models.dev answering an error object: the bundled catalog's providers stay listed, also after a restart |
| agentcli267 | 2.6.7's local agent CLI provider changes (#73106 #74882 #74993 #75024), against the 2.6.7 binary (`scripts/parity/agentcli267.py`, on the `claude` group's stand-in, which also plays `claude mcp serve`): `agentcli267_bare_tool`, a model that calls `read` by its bare name (the `toolAliases` in `initialize`, the hooks and tool server getting the resolved name, the call and its result in the session); `agentcli267_websearch_pool`, three web searches on one `claude --setting-sources= mcp serve` (its arguments and folder under the cache, the MCP handshake and `WebSearch` calls on the wire, the results with the summary on the first link, and a logged-out answer) |
| cma267 | 2.6.7's stateless Code Mode `llm()` (#73209), opt-in `codemode_agents`, against the 2.6.7 binary (`scripts/parity/cma267.py`, with the `llm267-plugin` fixture: a `generate` hook adding system text, a `model.request` hook routing `generate` requests and reporting what it saw, an `http.request` hook marking the wire request): `cma267_llm_request`, three `llm()` calls (with system text, without, and with a schema): each request's system and other messages, tools and tool choice, cache keys, whether its `x-opencode-session` looks like a session ID, is the parent's or repeats another call's, the affinity headers it carries, the User-Agent (version normalised), whether `x-opencode-project` is the parent's project, `x-opencode-client`, the hooks' marks and what `model.request` saw (scope and header names); then the parent's `session.usage.recorded` events and input tokens |

## Results

**Run after the 2.6.7 catch-up (batch S18, 2026-12-26):** all 642 scenarios against the official 2.6.7 binary
(`e78283a`), the reference for every group from now on: **617 of 642 identical**. The run was three parallel shards
next to the workspace test suite, with ocd built by `cargo build --release` and the 2.6.7 release's web UI embedded
(`experimental.all_flags` and `OPENCODE_FLAGS=all` with `machines` forced off; no scenario registers a phone with a
real relay): 614 identical. Every difference was then rerun alone with a debug build carrying this batch's fixes,
whose results are the total. `ai251` and `providers246`, which S11 left differing in the system prompt and the
question tool's description, are identical now that S5's revert is in. Changed:
- `ai264_reasoning_only_reply` is re-baselined for the nudge 2.6.7 sends after a reasoning-only `stop` (#73539): the
  nudge request is the next one and leaves the reasoning out, and a third scripted answer serves the second prompt
  (the mock had answered it "(script exhausted)"). It is the only scenario whose requests the nudge changed; the 13
  that end on "(script exhausted)" did so against 2.6.4 too;
- `catalog251`'s docstring names 2.6.7's `models-dev:v10` row (`catalog264` checks it).

Fixed in ocd alongside (no scenario sends a Muse Ember or GPT-6.3 Astra model's system prompt): the Muse Ember prompt
after the base prompt's first line (#70347) and the GPT-6.3 Astra prompt (#70836), both in 2.6.4 and missed then.
The 34 scenarios that send model prompts or run local and gateway discovery were rerun with the debug build and
stayed identical. `codemode230_fetch_stream` (one more `session.tool.progress` while the script's fetches finish),
`fcm264_shell_timeout` (the order of two `experimental.job.updated`) and `fcm246_restart_background_script` (the
release build's next service posting the interrupted script's notice before the harness's event stream connects, as
in the 2.6.4 run) differed only in the loaded run; `run227_archived` was identical this time. Left, 25, the same
causes as against 2.6.4:
- a foreground job's `experimental.job.updated` arriving before the step's `session.usage.updated` (2.6.7, like
  2.6.4, publishes it after resuming the call): the shell scenarios `loop_shell_tool`, `tools227_shell`,
  `tools22_repair_builtin`, `session225_tool_misses`, `session241_tool_repair`, `stop_long_run_compaction`, and with
  full Code Mode `fcm231_tools` (also the order two parallel shells finish in), `fcm231_env_flag`, `fcm231_all_flags`,
  `fcm245_bun`, `session241_structured_order`, `fcm246_handoff_refuses_scripts` and `fcm246_cancel_foreground_script`;
- a planned restart: `seq` numbers one lower in ocd from the restart on (2.6.7 writes one more durable event while the
  old service shuts down) in `fcm246_restart_foreground_script`, `resume246_foreground_script`, `resume246_repl_cell`
  and `resume246_refused_live_body`;
- the completion order of parallel tool results (`media246_read_audio_video_openai_compatible`,
  `media246_read_media_generate_content`: every read gives the same result; `loop_tool_error`: 2.6.7 settles the call
  to a tool that doesn't exist before the read beside it, ocd after it, with the same results);
- `cma245_script_end` (an `llm()` call the script returns before awaiting: 2.6.7 sends it and aborts it, ocd never
  sends it);
- timing: `stop_retry_exhausted` (upstream's extra ephemeral `project.updated`);
- `readonly_fs` (two directories with the same fuzzy score);
- `cli_help` (the renames, `upgrade`'s own help and `--version`);
- `push243_devices` (each server's push key is random).

Gaps documented elsewhere and not seen by any scenario: the patch tool's I/O failure text is Rust's rather than
Node's `EACCES` wording (S6); a start a machine's worker refuses keeps its own text rather than upstream's
`PlatformError` wrapper (S6, machines are off in the harness); Anthropic's `schema_enforcement_failed` is carried in
the error body only, as ocd's error type has no `code` field (S11).

**2.6.7 AI wire (batch S11 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official 2.6.7 binary,
the new `ai267` group is **8 of 8 identical**: the `thinking-display-titles-2026-12-01` beta for `display: "titles"`
on Anthropic Messages and Bedrock Converse; `schema_enforcement_failed` retried as an incomplete stream; a Mistral
model's two user messages merged after a failed request; parallel calls sharing one `index` kept apart; the Azure
and Vertex decision entry points; a Bedrock provider sending a command identity's token without signing, and the
load error for `auth` with it; Bedrock and Vertex settings kept off a `canonical` provider's other packages; and the
bundled catalog kept when models.dev answers with an error object. (A first version of `ai267_bedrock_keyless` set
`apiKey: false` in config, which 2.6.7 refuses as "Expected JSON value"; it now uses an identity, as upstream's
test does.) Rerun against the 2.6.7 binary: `ai264` 3 of 3, `gateway264` 3 of 3, `identities251` 4 of 4,
`catalog267` 3 of 3 and `litellm267` 5 of 5 identical; `ai251` 7 of 8 and `providers246` 2 of 4, whose
differences are only the system prompt and the question tool's description, which other batches port.

**2.6.7 local agent CLI (batch S14 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official 2.6.7
binary, the new `agentcli267` group is **2 of 2 identical** (on top of S5): a model calling `read` by its bare name
(the `toolAliases` of `initialize`, the hooks and tool server on the resolved name, the call and result in the
session), and three searches on one `claude --setting-sources= mcp serve` (arguments, cache folder, MCP handshake and
`WebSearch` calls, results, a logged-out answer). Rerun against the 2.6.7 binary, `claude_websearch` (now on the pooled
process), `claude_config_dir_default`, `claude_session_deleted`, `claude_renamed_models`, `claude_connect`, `claude_text_turn` and
`claude_tool_turn` are identical; `claude_accounts`, `agentcli264_windows` and, on some runs, the `claude` group's other
chat scenarios log the stand-in's answer to a chat's `get_context_usage` before that chat's user message instead of
after: a timing race between two lines of the stand-in's log (the same scenario comes out identical on another run,
and the messages are the same).

**2.6.7 LiteLLM (batch S12 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official 2.6.7 binary, the
new `litellm267` group is **5 of 5 identical** on the first run: models filled in from the bundled models.dev catalog
by upstream model, `base_model` or exposed name (LiteLLM's metadata and prices ahead, embedding models left out unless
configured); the declared reasoning efforts and defaults across deployments, against models.dev's and under a
configured `reasoningEffort`; a browser sign-in whose proxy the config moves after a restart (the connection's
`needs_auth`, the models gone, a prompt failing with the sign-in message, nothing sent to the other proxy); and two
providers with `canonical: "litellm"` without `litellm_gateways` and with it named in `OPENCODE_FLAGS` (each
gateway's integration, sign-in, catalog and prompt; removing the sign-in through the global location revokes nothing
in either, as that location has no such gateway). Rerun against the 2.6.7 binary, `litellm251` (4) and `gateway264`
(3) stay identical.

**2.6.7 stateless Code Mode `llm()` and the question-tool revert (batch S5 of the 2.6.7 catch-up; debug build,
2026-12-26):** against the official 2.6.7 binary, the new `cma267` group is **1 of 1 identical**: three `llm()` requests
with only the caller's system text (none without one, and not the `generate` hook's), a fresh `x-opencode-session` per
call that isn't the parent's, no affinity or session-ID headers and no cache key, the client headers after the session
header as `model.request` sees them (scoped to the parent session and its agent), the `http.request` hook's mark, and
the usage recorded on the parent as `generate`. Against the 2.6.4 binary every request differs (the identity and the
hook's system text, the parent's session headers). Rerun against the 2.6.7 binary, the groups that record the system or
plan prompt and the Code Mode agents groups: `cma245` 5 of 6 (`cma245_script_end` as before), `cma246` (3),
`cmjoin264` (3), `project264` (2), `instructions251` (3), `kimi264`, `s243_plan_instructions`, `loop_llm_request`,
`readonly_instructions` and `plugin_hooks` identical; `session225` 9 of 10: `session225_reasoning_switch` and
`session225_reasoning_interrupted`, which differed in 2.6.7's system prompt (ocd still sent 2.6.4's question-tool
line), are now identical, and `session225_tool_misses` differs only in the order of a step's `session.usage.updated`
against its shell's `experimental.job.updated`, as noted for S2.

**2.6.7 Code Mode shell output (batch S8 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official
2.6.7 binary, the new `fcm267` group is **4 of 4 identical**: a script gets 3,000 lines (99 KB) of shell output whole,
1.26 MiB cut at 1 MiB with no line cap (`[lines 15888-24113 of 40000 cut (265 KB); …]`), the whole 99 KB under
`tool_output` `{max_lines: 2, max_bytes: 1000}`, and a 1 MiB + 4 KiB line whole under a 2 MiB `max_bytes`. Rerun
against the same binary, `fcm264` is 6 of 6 identical, `fcm231` 2 of 5, `fcm245` 2 of 3 and `fcm246` 3 of 6: the
differences are the known ones listed below (a job's `experimental.job.updated` before the step's
`session.usage.updated`, the planned restart's `seq` numbers) and, in `fcm231_tools` and `fcm231_all_flags`, 2.6.7's
question-tool and Code Mode agents texts, which batch S5 ports.

**2.6.7 Code Mode and tool fixes (batch S7 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official
2.6.7 binary, the new `tools267` group is **5 of 5 identical**: `read`'s `limit` with `exclusiveMinimum: 0` in the
definition and the Code Mode signature, `limit: 0` refused by validation, the reworded `fetch` line of both `execute`
descriptions, an MCP tool's empty enum rendered `never`, the UnknownTool message for `tools.tools.read`, and "Web search
is disabled…" after the consent form's "Disable web search". Against the 2.6.4 binary the definitions, Code Mode and
consent scenarios differ where 2.6.7 changed; the two hidden-tool web search scenarios are identical to both.

**2.6.7 GUI plugin files (batch S9 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official 2.6.7
binary, the new `gui267` group is **3 of 3 identical**: `plugin.gui?include=files` with the kept files in order and their
contents (a top-level dotfile such as `.eslintrc.json` is kept, hidden folders are not; a link inside the folder counts
under its own name), a revision equal to `sha256(JSON.stringify([revision, files]))` that a matching `revision` answers
without files; the 512-file, 2 MiB and 16 MiB limits with their `filesError` texts and the bundle's own revision; and the
watched folder (a script edit and a script added in a new folder announce `plugin.updated`, edits to `README.md` or under
`node_modules`, `.git` or `target` don't). `foundation267_plugin_gui` stays identical against 2.6.7.

**2.6.7 durable session doorbell (batch S2 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official
2.6.7 binary, the new `doorbell267` group is **4 of 4 identical**: a `resume: false` prompt ringing nothing, a resuming
notice and a queued prompt moved to steer each ringing and draining, a user stop silencing the doorbell a queued
prompt rang so the prompt stays in the inbox (also through the managed service's restart sweep), an idle stop, an
`interrupt?resume=true` that drains a steer and then the queued prompt in one busy period and one with only a queued
prompt that resumes nothing, and a database seeded as an older binary leaves it (a `wake_on_restart` mark, a stale
doorbell, a rung one) whose marks the managed service moves into doorbells and drains, silencing the stale one. The
first runs waited on `session.step.started` before stopping and lost the race in both binaries; the group now waits
for the mock to receive the request. Rerun against the 2.6.7 binary, the groups that touch the inbox and wakes:
`join264` (3), `run267` (1), `daemon231` (2), `goal` (6) and `subagent` 5 of 6 identical, `subagent_run_waits_for_report`
differing in where the run prints `background_wait` among the parent's own steps; `stop` 5 of 8 (`stop_retry_exhausted`
upstream's known extra `project.updated`, `stop_first_token` and `stop_long_run_compaction` the 2.6.7 binary's split
reasoning deltas and the order of a step's `session.usage.updated` against its shell's `experimental.job.updated`) and
`session225` 7 of 10 (`session225_reasoning_switch`, `session225_reasoning_interrupted` and `session225_tool_misses`: the
same delta split and event order, and 2.6.7's system prompt, which other batches port); none of these differences is
in the inbox, the doorbell or what drains.

**2.6.7 runner and server fixes (batch S4 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official
2.6.7 binary, the new `runner267` group is **5 of 5 identical**: a reasoning-only and a whitespace-only `stop` each
nudged with "Your previous response had no visible output. Continue and produce a visible response." and run again,
three empty responses in a row failing the turn with `empty-response` "Response remained empty after two
continuations" after two nudges, and new input starting a new streak (the messages and all nine requests); three chunks
streamed at once published as `"Hel"` then `"lo there."` (one delta for all three before this batch); a deleted,
never-booted session folder listing its pending permissions as 200 `{"data": []}`; prompt, synthetic message and
compaction to a deleted session answered 404 `SessionNotFoundError`; and a config PATCH deleting `shell` and
`experimental.mcp_apps` from a global file that has neither leaving it as it was. The ID order past 4,095 IDs in a
millisecond and the prompt that races a delete inside its admission are covered by ocd's own tests only (neither can be
made to happen from outside).

**2.6.7 restart sweep (batch S3 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official 2.6.7 binary,
the new `restart267` group is **1 of 1 identical**: a database seeded as a crash leaves it, whose four dead trees (an
orphaned child, a dead Code Mode worker, a cancelled child that kept its claim and doorbell, a ringing `agent()` child
of a run nobody resumes) the managed service abandons without a turn, admitting the worker's settled report quietly
and draining only the cancelled child's parent. Rerun against the 2.6.7 binary, the groups that cover restarts:
`doorbell267` (4), `daemon231` (2), `join264` (3), `cmjoin264` (3), `session225_restart_recovery`, `image_tool_restart`,
`subagent_restart_child_in_flight` and `fcm246_restart_background_script` identical; `subagent` 5 of 6 with S2's
`subagent_run_waits_for_report` difference; `resume246` 1 of 4 and `fcm246_restart_foreground_script` differing only in
the known `seq` one lower after a planned restart.

**2.6.7 copy on select, Mini and `run` (batch S15 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the
official 2.6.7 binary, the new `run267` group is **1 of 1 identical**: the run exits within the grace with the
child's item still queued (the build before this batch waited until the harness killed it), and `run227` stays 6 of 7
identical with the known `run227_signal` timing. The TUI and Mini changes were checked in a pty with
`scripts/tui_capture.py`, 2.6.7 and ocd side by side, with no `DISPLAY`/`WAYLAND_DISPLAY` and no clipboard tools on the
machine, so only the OSC 52 writes reach the terminal. A drag over `ctrl+p` on Home (100x30) and then a right-click, for
each `terminal.copy`: `primary` writes `52;p` and shows no toast, then the right-click writes `52;c` and "Copied to
clipboard"; `both` and the unset Linux default write `52;c` then `52;p` with the toast; `select` writes `52;c`;
`manual` copies only on the right-click. The OSC 52 writes and toasts are the same in both (the right-click writes
`52;c` three times in both, as before). Mini, 60 columns, tools hidden: a prompt that fills most of a row and its
two-row reply, `!echo hi; sleep 1; echo there; sleep 1; exit 3` and `!echo shell-visible`: the screens are identical
but for the version and the duration (the build before this batch showed neither `!` command).

**2.6.7 MCP OAuth refresh (batch S13 of the 2.6.7 catch-up; debug build, 2026-12-25):** against the official 2.6.7
binary, the new `mcpauth267` group is **4 of 4 identical**: a server's configured headers sent with its own resource
metadata and MCP requests but not to an authorization server on another port (ocd sent them there on refresh before
this batch), a refused refresh (`invalid_grant` in `error` or in `code`) leaving the login invalidated in place, and an
`invalid_scope` refresh retried without `scope`. `mcp227` and `auth230` stay 10 of 10 identical against 2.6.7 (2.6.7
keeps the revoked login of `mcp227_oauth_refresh_unavailable` in place too). The legacy DELETE reusing the last token
(#71902) and the two hosts dialed without `?codemode=false` (#74439) are covered by ocd's own tests only: the first
isn't observable through the API, and the second would need the real hosts.

**Run after the 2.6.4 catch-up (batch S28, 2026-12-21):** all 596 scenarios against the official 2.6.4 binary
(`a448ad5`), the reference for every group from now on: **569 of 596 identical**. The run was two parallel shards
next to the workspace test suite, with ocd built by `cargo build --release` and the 2.6.4 release's web UI embedded
(`experimental.all_flags` and `OPENCODE_FLAGS=all` with `machines` forced off; no scenario registers a phone with a
real relay): 543 identical. The differences it found that ocd had to follow are fixed; with the fixes every
difference was rerun alone, first with a debug build (and again on a quiet machine), then with a new release build,
whose results are the total. The 190 identical scenarios that record a failed tool call or `skill.updated` were rerun
with the debug build too, and all stayed identical except `video_tool_generate` (a nested call's extra progress
event, timing: identical with the release build). Fixed:
- a failed tool call is stored with the failure's own message, the tool's (with any `<tool-repair>` note), and only
  its type comes from the cause: 2.6.4's step bounds `error.message` (#69535), so a session shows "Unable to fetch
  <url>" rather than "URL must not include credentials" and "Unable to load skill <id>" for an MCP skill that fails
  to load (`tools22_webfetch_redirects`, `tools227_webfetch`, `optmcp245_skills`, `optmcp245_skills_tampered`), and a
  refused or failed top-level call to a Code Mode tool keeps its note (`a246_tools_directory`,
  `a246_publish_permission_rules`). On a machine, too, the session shows "Unable to execute command: …" or "Unable to
  read …", with the machine's reason only in the cause;
- no `skill.updated` when an MCP server connects after boot without changing the listed skills: the skill State's
  baseline is recorded after the boot burst like the other domains' (`wire22_mcp_malformed_tools`,
  `tools22_repair_direct_mcp`, `tools22_repair_codemode_mcp`, `session225_mcp_framing`,
  `session225_codemode_fetch_allowed`, `session225_codemode_fetch_denied`, `automation_checks`,
  `mcp227_slow_server_misses_the_first_step`, `codemode230_search`, `codemode231_crossing`,
  `mcpopt231_automation_event_fires`, `mcp241_list_mcp_events`);
- the plugin helper's AI SDK route hands an `http` hook its request without `content-length`, as 2.6.4's
  `HttpClientRequest.toWeb` does (`plugin_aisdk_hooks`);
- the harness: `config251_pairing` masks the code in 2.6's `/#pair=<code>` redirect, and `litellm251_flag_off` the
  random state, challenge and callback port of the sign-in 2.6.4 starts with no flag to turn LiteLLM off.

`cli_run`, `cli_inventory`, `stop_shell_keeps_output`, `hg_nested` and `wait264_subagent` differed only in a loaded
run.
`catalog251_fetch_and_cache` is identical but checks less than against 2.5.1: 2.6.4 and ocd request the catalog with
`speech` among the types, which that group's mock doesn't serve, and cache `models-dev:v9` (`catalog264` checks
that row). Left, 27:
- a foreground job's `experimental.job.updated` arriving before the step's `session.usage.updated` (2.6.4, like 2.5.1,
  publishes it after resuming the call): the shell scenarios `loop_shell_tool`, `tools227_shell`,
  `tools22_repair_builtin`, `session225_tool_misses`, `session241_tool_repair`, `stop_long_run_compaction`, and with
  full Code Mode `fcm231_tools`, `fcm231_env_flag`, `fcm231_all_flags`, `fcm245_bun`, `session241_structured_order`,
  `fcm246_handoff_refuses_scripts` and `fcm246_cancel_foreground_script`;
- a planned restart: `seq` numbers one lower in ocd from the restart on (2.6.4 writes one more durable event while the
  old service shuts down) in `fcm246_restart_foreground_script`, `resume246_foreground_script`, `resume246_repl_cell`
  and `resume246_refused_live_body`;
- the completion order of parallel tool results (`media246_read_audio_video_openai_compatible`,
  `media246_read_media_generate_content`: every read gives the same result; `loop_tool_error`: 2.6.4 settles the call
  to a tool that doesn't exist before the read beside it, ocd after it, with the same results);
- `cma245_script_end` (an `llm()` call the script returns before awaiting: 2.6.4 sends it and aborts it, ocd never
  sends it);
- timing: `stop_retry_exhausted` (upstream's extra ephemeral `project.updated`), `run227_archived` (2.6.4 leaves out
  the first run's `> build · m1` line in some runs; identical in the quiet debug-build rerun), and
  `fcm246_restart_background_script` (the release build of the next service posts the interrupted script's notice
  and starts the turn before the harness's event stream connects, as in the 2.5.1 run; identical with a debug build);
- `readonly_fs` (two directories with the same fuzzy score);
- `cli_help` (the renames, `upgrade`'s own help and `--version`);
- `push243_devices` (each server's push key is random).

**Run after the 2.5.1 catch-up (batch S19; release build, 2026-12-19):** all 502 scenarios against the official 2.5.1
binary, ocd built with `cargo build --release` and the 2.5.1 release's web UI embedded (`experimental.all_flags` and
`OPENCODE_FLAGS=all` with `machines` forced off; no scenario registers a phone with a real relay): **476 of 502
identical**. The run was two parallel shards (474 identical), then every difference rerun alone.
`console_artifacts` (2.5.1 listed the Console provider only after the scenario read the providers) and
`cli_inventory` (`debug agents` before the browser plugin's rules were in) differed only in the loaded shard run, and
nothing differed that ocd had to follow. The open items from the batches: `local_config_reload` (one
`integration.updated` more in ocd, S2) and `mcp227_slow_server_misses_the_first_step` (the slow local server
`connected` in ocd, S6) are identical in five runs each, so both were timing under load with a debug build. Left, 26:
- a foreground job's `experimental.job.updated` arriving before the step's `session.usage.updated` (2.5.1, like 2.4.6,
  publishes it after resuming the call): the shell scenarios `loop_shell_tool`, `tools227_shell`,
  `tools22_repair_builtin`, `session225_tool_misses`, `session241_tool_repair`, `stop_long_run_compaction`, and with
  full Code Mode `fcm231_tools`, `fcm231_env_flag`, `fcm231_all_flags`, `fcm245_bun`, `session241_structured_order`,
  `fcm246_handoff_refuses_scripts` and `fcm246_cancel_foreground_script`;
- a planned restart: `seq` numbers one lower in ocd from the restart on (2.5.1 writes one more durable event while the
  old service shuts down) in `fcm246_restart_foreground_script`, `resume246_foreground_script`, `resume246_repl_cell`
  and `resume246_refused_live_body`;
- the completion order of parallel tool results (`media246_read_audio_video_openai_compatible`,
  `media246_read_media_generate_content`: every read gives the same result);
- `cma245_script_end` (an `llm()` call the script returns before awaiting: 2.5.1 sends it and aborts it, ocd never
  sends it);
- timing: `stop_retry_exhausted` (upstream's extra ephemeral `project.updated`), `stop_shell_keeps_output` (2.5.1
  settles the stopped command's job `cancelled` or `completed` depending on which fiber sees the exit first; ocd waits
  for the exit, so `completed`), and `fcm246_restart_background_script` (the release build of the next service posts
  the interrupted script's notice and starts the turn before the harness's event stream connects, so the recording
  starts at the delivery, with the same `seq` numbers; identical with a debug build);
- `readonly_fs` (two directories with the same fuzzy score);
- `cli_help` (the renames, `upgrade`'s own help and `--version`);
- `push243_devices` (each server's push key is random).

**Run after the 2.4.6 catch-up (batch S17; release build, 2026-12-12):** all 426 scenarios against the official 2.4.6
binary, ocd built with `cargo build --release` and the 2.4.6 release's web UI embedded (`fcm231_all_flags` runs again:
the harness now forces `machines: false` under `experimental.all_flags`; no scenario registers a phone with a real
relay): **402 of 426 identical**. The run (two parallel shards next to the workspace test suite, then every difference
rerun alone) found one difference that is fixed: with `home_memory` on, the built-in `opencode.home-memory` plugin adds
the `files` reference between the agents and the commands, so a booting location announces `reference.updated` right
after `agent.updated` (`fcm231_all_flags`, whose `all_flags` turns `home_memory` on). `tools22_repair_codemode_mcp`
(a nested call's last progress row) and `hg_init` (upstream's first `vcs.get` answering `{"branch": {}}`) differed
only in the loaded shard run. The 2.4.5 run's `run227_signal` and `stop_shell_keeps_output` are identical this time.
Left, 24:
- a foreground job's `experimental.job.updated` arriving before the step's `session.usage.updated` (2.4.6, like 2.4.5,
  publishes it after resuming the call): the shell scenarios `loop_shell_tool`, `tools227_shell`,
  `tools22_repair_builtin` (also the order of two `glob` results, ripgrep's parallel walk), `session225_tool_misses`,
  `session241_tool_repair`, `stop_long_run_compaction`, and with full Code Mode `fcm231_tools`, `fcm231_env_flag`,
  `fcm231_all_flags`, `fcm245_bun`, `session241_structured_order`, `fcm246_handoff_refuses_scripts` and
  `fcm246_cancel_foreground_script`;
- a planned restart: `seq` numbers one lower in ocd from the restart on (2.4.6 writes one more durable event while the
  old service shuts down) in `fcm246_restart_foreground_script`, `resume246_foreground_script`, `resume246_repl_cell`
  and `resume246_refused_live_body`;
- the completion order of parallel tool results (`media246_read_audio_video_openai_compatible`,
  `media246_read_media_generate_content`: every read gives the same result);
- `cma245_script_end` (an `llm()` call the script returns before awaiting: 2.4.6 sends it and aborts it, ocd never
  sends it);
- timing: `stop_retry_exhausted` (upstream's extra ephemeral `project.updated`);
- `readonly_fs` (two directories with the same fuzzy score);
- `cli_help` (the renames, `upgrade`'s own help and `--version`);
- `push243_devices` (each server's push key is random).

**2.6.7 ACP (batch S17 of the 2.6.7 catch-up; debug build, 2026-12-25):** against the official 2.6.7 binary, the
`acp` group with the two new `acp267` scenarios is **10 of 10 identical**: a provider's exhausted quota answered with
`-32003` and the bare message, and the turns a `/goal` wakes after its command's `end_turn` streamed to the client, as
well as the eight earlier ACP scenarios (background children and shells, cancel, close, catalog, load, cost, goal
updates) on the reworked turn engine. Against the 2.6.4 binary both new scenarios differ where 2.6.7 changed: `-32603`
with "Internal error: …", and no wake text after the response.

**2.6.4 automations (batch S2 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, the new `automation264` group is **3 of 3 identical**: creating with `timeout` and `state` and the timeout
errors, `PATCH /api/experimental/automation/{id}` (a new trigger and state, `expires: false`, a rename, `state: null`,
a code action's timeout, switching it to a prompt with and without `timeout: false`, a bad trigger, a prompt
timeout, a malformed body and an unknown id); a shell command stopped at its 1-second timeout; and Run now admitting
the prompt as a synthetic steer the model answers, then an automatic pause telling the owning session. The first run
differed in two things: ocd admitted a run's prompt without a location on `session.inbox.enqueued` (upstream admits it
in the target session's location; the pause notice has none in both), now fixed, and the scenario read the messages
before the notice's turn had started, which is timing; it now waits for the second model request. Against the same binary the older `automation` and
`automation246` groups are 7 of 14 identical, and the other 7 differ only in what other batches port (`session.created`'s
version, the instructions' hashes, the system prompt, the session tools and `skill.updated`, the user agent): the
synthetic admissions, their descriptions and metadata, and the automation tools' schemas match.

**2.6.4 session and runner (batch S3 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, the new `session264` group is **3 of 3 identical**: the cross-session tools from a Code Mode script (a session
created in a subdirectory, the missing-directory, subagent and unknown-session errors, a queued prompt to itself with
its origin and the origin notice in the next request), the 400 for a child of a session whose folder is gone, and the
general and explore agents. Rerun with this batch, `codemode264_catalog` and `codemode264_catalog_full` no longer
differ in what S13 left to S3 (the `opencode.session.create` pin and the subagent tool's explore text); what still
differs is the harness prompt, the `question` description (S1), full Code Mode's background wording (S22) and the user
agent's version (S28).

**2.6.4 config, instructions and project (batch S4 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4 binary, the new `project264` group is **2 of 2 identical**: six fixture projects' icons byte for byte (an Icon Composer bundle composited into one SVG with its gradient and solid fills, masks, a moved and scaled layer and a raster, painted back to front; an `.icns` container's PNG; app icon directories before web icons; the shallowest web icon; a keyword-only fill; none from skipped and hidden folders) and an icon cleared once deleted, and the system prompt's temporary-directory block after `</env>`, the `question` guidance and tool description and plan mode's wording. The first run recorded the deleted icon as still stored in both: resolving a location again reuses it, so the scenario now creates a session there, which resolves the project again.

**2.6.4 media (batch S6 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4 binary, the new `media264` group is **4 of 4 identical**: Google Interactions images (the polled interaction, its images, usage and metadata, and the withheld, failed, text-only and `n: 2` errors), DeepInfra's image generation and one-image edit, Meta Muse Video 2's submit, result and download with its two refusals, and the read tool's audio on a Responses route. A first run under a load of about 14 had 2.6.4 answer `ModelNotFoundError` for the three media models (its plugins hadn't settled after the warm-up); each passes alone and the group passes on a second run.

**2.6.4 sign-in and Go (batch S17 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the official 2.6.4
binary, the new `cli264` group is **1 of 1 identical**: Console's Go-active free limit stored as `provider.go-active`
with its message and asked once despite `retry-after` and `x-should-retry: true`, a Go refusal with 2.6.4's extended
metadata as `provider.go-access`, and an empty Go balance as `provider.quota`. The batch's CLI changes (`plugin add`,
which installs from npm; `service stop`; the Windows port owner; `run`; `auth login` and `logout`) and its terminal UI
changes are covered by ocd's own tests.

**2.6.4 speech and transcription (batch S7 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the official 2.6.4 binary, the new `speech264` group is **3 of 3 identical**: speech streamed from OpenAI's SSE (mp3 and pcm), bytes from `tts-1` and xAI, their media types and `cache-control`, the bodies sent and five refusals; transcription through a catalog's OpenAI transcription protocol (plain, word and segment times) and Deepgram, with six refusals; and a chat model's transcription request and answer.

**2.6.4 Code Mode REPL (batch S23 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the official 2.6.4
binary, the new `repl264` group is **4 of 4 identical**: bare names reaching a session's own `globalThis` across cells
and a restart (with the refusals for a missing name and for declaring or reassigning it), TypeScript cells, a warm REPL
whose cells declared nothing getting no reset notice after a compaction, and a corrupt blob failing only the cell that
reads it in 2.6.4's words, with the saved row kept (the hash masked, as each binary hashes its own snapshot bytes).
`repl246` (3 of 3) and `repl251` (2 of 2) are identical against 2.6.4 too, and `fcm231_all_flags` no longer differs in
the warm-empty notice (2.6.4 dropped it); it differs only in the version, the `core/codemode` instructions' hash
(other batches port 2.6.4's prompt texts) and where a script's `experimental.job.updated` lands among the usage
updates, as before.

**2.6.4 subagent join (batch S18 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the official 2.6.4
binary, `python3 scripts/parity.py --group join264` is 3 of 3 IDENTICAL: a held report (nothing while the child's
background shell runs, then one `completed` report with both turns' texts, and the `subagent` and `shell` tools as
offered with the flag), a child's persistent shell (listed with `persistent`, the report sent without waiting for it,
a quiet cancel with no notice, and the parent's answer to the report), and `run` leaving a persistent shell behind
and cancelling it quietly as it exits. The events leave out `session.created`, which carries the binary's version. A
first run recorded before the parent had answered the report on one side; the persistent-shell scenario now waits for
that answer. Code Mode's side of the join (`agent()` children and workers) is S19's.

**2.6.4 session assets (batch S21 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the official 2.6.4
binary, the new `asset264` group is **3 of 3 identical**: the route's query checks and 503 with the flag off (a
project's config doesn't turn it on); an imported session's 16 asset rows from every place 2.6.4 finds them, the list's
filters, keyset pages both ways, counts and staged-revert boundary, and the events the first list publishes; and a
committed revert's `session.asset.removed`. The first run differed in one field: 2.6.4 answers `"counts": null` when
no counts were asked for, which ocd left out (fixed in the generated type). Environments other than the server's own
disk (workspace sandboxes, which ocd doesn't have) are covered by ocd's own tests only.

**2.6.4 MCP and the local agent CLI (batch S10 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the
official 2.6.4 binary, the new `mcp264` group is **2 of 2 identical**: an MCP tool's `inputSchema` offered to the
model in schema order (`type`, `properties`, `required`, then `additionalProperties` and `$schema` as sent; every
object's key order recorded), and `read_mcp_resource` (a Code Mode tool in 2.6.4, so the direct calls are repaired
into `execute`) on a text-only resource (no content kept, so the result is the structured JSON), on a text part with
a PNG blob (`[Resource docs://mixed]` and the text, a `[Resource docs://mixed (image/png)]` line and the file), and on
a resource answered 503 once (read again, two reads at the server). The new `agentcli264` group, on the `claude`
group's stand-in, differs in both scenarios only in `session.created`'s version: `agentcli264_windows` (the windows
measured at the login check, at the chat's start and after the switch to opus, the saved model list with 2.6.4's
names, families and limits, and the whole wire) and `agentcli264_quota_body` (the quota error with the rejected window
as its response body, none for the CLI's own limit text, and the turn after it). A first run showed a different wire
after the failed turn: in 2.6.4 the turn settles on the failed result before the error part cancels the stream, so
its record is not interrupted (2.5.1's ended interrupted), and the next prompt, which has no reply between its two
inputs, no longer matches the saved history; 2.6.4 stops the CLI and replays the chat into a fresh CLI session.
ocd now does the same, and `claude251_quota` (identical against 2.5.1) is again identical but for the version.

**2.6.4 subagent join in Code Mode (batch S19 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the official
2.6.4 binary, `python3 scripts/parity.py --group cmjoin264` is 3 of 3 IDENTICAL: an `agent()` child's background
shell joined before the wait returns both turns' texts (the child's task without the line telling it to wait for its
background work), a worker's first ask joining its shell the same way while the second answers with its own turn
only, and an `agent()` child's persistent shell not waited for and stopped when the child closes.

**2.6.4 Persistent mode (batch S29 of the 2.6.4 catch-up; debug build, 2026-12-21):** against the official 2.6.4
binary, the new `persistent264` group is **1 of 1 identical**: with `gpt-6.3-astra`'s `persistent` variant, the session's
`openai.persistent-mode` entry and its `<persistent_mode>` block, the deadline and time reminders as developer messages
before the prompt (stored as hidden synthetic messages with their state), then with `high` the entry's removal, its "no
longer applies" update and "The previous reasoning budget and deadline no longer apply." (times masked). A first run
differed only in where the title's rename landed among the first step's events, a race in both binaries; the scenario now
holds the first request for the title. The new `kimi264` group is **1 of 1 identical** too: Kimi's note appended for a
model whose family starts with `kimi`, or without a family whose id or name says Kimi, and nowhere else.

**2.6.4 core opt-ins (batch S20 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, `python3 scripts/parity.py --group optin264` is 3 of 3 IDENTICAL: `media_blob`'s file store (the shared
read-only file, the session's `blob_v2` row and refs, the text attachment kept inline, reads, and the stored-file lines
in both model requests), a referenced blob's 409 and its reclaim after the prompt is cancelled, and `no_project`'s
scratch folders and hidden projects. `idle_compaction` (an hour of cache lifetime), `console_watches` (the Console) and
the `machines` home key are covered by the port's own tests only; no scenario turns `machines` on.

**2.6.4 AI wire (batch S5 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4 binary,
the new `ai264` group is **3 of 3 identical**: GPT-5's default reasoning options with the Responses route's
stateless `store` and `include`, and none for `gpt-5-search-api`; an OpenAI-compatible provider's untyped option and
wire field sent as written, `reasoningEffort` mapped, `extraBody` merged, no `stream_options` with
`includeUsage: false` and the AI SDK-only settings dropped; and a reasoning-only reply left out of the next request.
The first run also differed in `session.created`'s version, the instructions' hashes and the system prompt (Code Mode's
2.6.4 texts), which the group now leaves out, and in when the title request's usage landed, a race the group now
avoids by holding the first request for the title.

**2.6.4 typed arrays (batch S12 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, the `language264` group is **6 of 6 identical** with its two new scenarios: typed arrays of every kind and
what crosses where. The boundaries scenario runs in full Code Mode, where `read` is a listed tool (run before S13's
unlisted resolver, plain Code Mode differed there), and leaves out `session.usage.updated`, which races each script's
`experimental.job.updated` in both binaries.

**2.6.4 gateways (batch S9 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4 binary,
the new `gateway264` group is **3 of 3 identical** on its first run: discovery for providers config writes with
`discovery` (an OpenAI-style list paged by `after` with the configured key and header, an OpenRouter-style list with
names, limits, modalities, tools, reasoning and prices, a configured model kept as written); Kong with a route from
config (the key method without its form, a key connected in `/connect`, `/openai/models` with the key in `apikey`,
models it doesn't know with the defaults, a prompt through the route with the key moved from `Authorization` to
`apikey`, and a 403 rewritten to "Kong AI Gateway denied access to this model: ..."); and LiteLLM and Kong named after
their integrations before discovery answers, LiteLLM offering no method under a command identity. `plugin_inventory`
against the 2.6.4 binary now lists `opencode.provider.kong` and `opencode.provider.discovery` where 2.6.4 does; it
still differs in `opencode.provider.bifrost` and `opencode.provider.portkey` (S25) and plugins of other batches.

**2.6.4 opt-in gateways and identity status (batch S25 of the 2.6.4 catch-up; debug build, 2026-12-21):** against
the official 2.6.4 binary, the new `gatewayopt264` group is **3 of 3 identical** on its first full run: Portkey with
its flag on (the key method with the optional gateway form, a key connected in `/connect`, the Model Catalog over its
`offset` pages with the key as a bearer token and in `x-portkey-api-key`, the embedding model left out, `chat-latest`
filled from models.dev as "Chat Latest (@openai-prod)", a model it doesn't know with the defaults, and a prompt with
the key in both headers); Bifrost with its flag on (the virtual key method, its `next_page_token` pages with the key
in `x-bf-vk`, Bifrost's limits, modalities and prices, a prompt with the bearer token moved to `x-bf-vk`, and a 403
rewritten to "Bifrost denied the request: ..."); and `identity_status`, where a provider under an OpenID Connect
identity nobody signed in to reports `needs_auth` "Sign in with Acme SSO" on its integration while one under a command
identity reports nothing, and with the flag off neither does. The first run pointed Bifrost's config at the gateway
root, which both binaries keep as the chat base URL (config's `baseURL` wins over the plugin's), so both prompts got
the stand-in's 404; the scenario now names `<gateway>/v1` as a user would. `plugin_inventory` against the 2.6.4
binary now lists `opencode.provider.bifrost` and `opencode.provider.portkey` where 2.6.4 does, and differs only in
other batches' plugins (`opencode.provider.openai.persistent-reminders`, `opencode.prompt.kimi`) and the report
skill's diagnostics.

**2.6.4 Code Mode surface (batch S13 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, the new `codemode264` group is **4 of 6 identical**, and the two that differ do so only in texts other batches
port. Identical: `sessionID` beside an input block with `opencode:///api/session/current` asked as a plain path; a
direct `glob` called inside `execute` but kept out of `tools` and `search` while `patch` is unknown; the list of calls
that already ran after a failing call and after a program error; "Expected input:" inside Code Mode and not on a direct
call. In `codemode264_catalog` and `codemode264_catalog_full` the catalog's blocks match (header, `search`, `## Tools`
with the pinned signatures and the other top-level tools a line each, `## Namespaces` with `(more: search)` and the
pinned namespace tools), as do both execute descriptions' `sessionID` line; what differs is that 2.6.4 pins
`generate_image` and `generate_video` (S1) and `opencode.session.create` (S3) and adds `truncated` to the shell output
(S1), the harness prompt, the `grep`, `question`, shell and subagent descriptions (S1, S3), full Code Mode's background
wording (S22, since matched) and the user agent's version (S28). The group leaves out `session.created` (it carries the binary's
version) and the instructions' hashes, like `language264`. The first run also differed on a branded ID's issue
("Expected Session.ID" against ocd's "Expected string"), which isn't S13's; the scenario now uses an unbranded field.

**2.6.4 server, PTY and plugins (batch S15 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official
2.6.4 binary, the new `server264` group is **8 of 8 identical**: catalog ETags and 304s, CORS's exposed headers,
keep-alive, the gzipped event stream, `job.cancel` with `quiet`, integration status without the lookup, `session.generate`
with files and skills, and `plugin.gui`. The first run differed in three ways: upstream sends a compressed API answer
in one piece with its length (ocd streamed it chunked, as 2.5.1's checks never looked at), Bun answers an HTTP/1.0
request with an HTTP/1.1 status line where hyper writes HTTP/1.0 (the scenario now compares the status without the
protocol), and the job scenario's two notices could arrive in one turn or two (now one at a time). An empty 404 of an
unknown `/api` route is chunked in upstream and has `content-length: 0` in ocd, from before 2.6.4; the group leaves it
out. `errors` and `api227` against 2.5.1 keep only their web UI and pairing differences (S14's 2.6.4 changes).

**2.6.4 full Code Mode follow-ups (batch S22 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official
2.6.4 binary, the new `fcm264` group is **6 of 6 identical**: both background receipts and their notices, a background
script's image saved into its job output and named in the notice, the batching line and execute description of a full
Code Mode session's first request, Bun's `ArrayBuffer`, and `codemode_shell_timeout` (the `tools.shell` definition and
a command stopped at its 300 ms timeout). The scenarios leave out `session.created`, the instructions' hashes and
`session.usage.updated` (which races a script's job update in both binaries), and record only the batching line,
`tools.shell` block and execute description of the first request, as the rest of the prompt is other batches'. The
scripts sleep 5 s so the turn that started them ends first in both binaries. `codemode264_catalog_full` no longer
differs in full Code Mode's background wording; what is left there is S1's and S3's.

**2.6.4 web UI and pairing (batch S14 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, with ocd embedding the 2.6.4 release's own Rune Web archive, the new `web264` group is **3 of 3 identical**:
the shell, deep routes and 24 assets under four `Accept-Encoding`s (stored brotli bytes keep their tag with `-br`
added, bytes compressed on the fly get a weak tag, every answer `no-cache` and chunked), `HEAD`, the `no-store` 404s
of missing static assets, `If-None-Match` revalidation, and cookie-free pairing (the browser link redirected to
`/#pair=<code>`, the code redeemed once as JSON, session cookies refused). The first runs differed in three ways:
upstream's compression makes a strong ETag weak, its pairing redirect is chunked without a length, and it never
compresses a bodiless answer (a `HEAD` of the shell had come back `br`-encoded from ocd).

**2.6.4 language (batch S11 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4 binary,
the new `language264` group is **4 of 4 identical**: TypeScript programs run with their types erased, the seven kinds of
TypeScript with runtime meaning refused with upstream's texts, parse errors naming the token with the code frame
(the line before, a long line clipped around the column), and method source text without TypeScript modifiers. The
first run also differed in the order of the results of seven programs run as parallel calls (settled in completion
order), and in `session.created`'s version and the instructions' hashes, which the group now leaves out.
**2.6.4 tools and shell (batch S1 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, the new `tools264` group is **6 of 6 identical**: kept head and tail around the cut note for 3,000 lines, a
120,000-character line ("part of line 1 of 1") and a failed call's malformed input quoted back, both in the stored
parts and in what the model is sent; a pipe shell's 14 non-interactive variables; the shell `timeout` and grep
`literal` texts; the structured shell output's keys with `truncated` false and true from Code Mode; the last step's
request (same tools and history, no `tool_choice`, the closing assistant message) and its tool call refused; read's
media text, glob in `null` and `undefined` directories and a literal `a|b` grep; and `generate_image` saving both
images it got back (`cat.png`, `cat-1.png`), the 16:9 `1K` size sent, the formats listed and a bad `aspect` refused.
The first run differed in nothing ocd does: the scenario named no image model, so both fell back to the built-in
`opencode` provider, whose default image model is `muse-image-2.0` in 2.6.4's catalog and `grok-imagine-image-2.0`
in ocd's (the catalog is batch S8's); it now names the mock model. A rerun also showed the image notice arriving
inside the turn when the first call ran slower than the mock's delay, which is timing; the delay is now longer.

**2.6.4 catalog (batch S8 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4 binary,
the new `catalog264` group is **3 of 3 identical** on its first run: the bundled catalog (the compiled one 2.6.4
embeds: 332 providers, 11,014 models) through `/api/model`, `/api/provider` and `/api/model/default` with keys for six
providers, the 1M-window models the new provider-wide context caps cut to 432k, OpenAI's context caps under an API
key, GPT-6.3 Astra's Persistent variant and every declared default variant; a catalog fetched from the mock with the
v9 request (`speech` among the types), its `models-dev:v9` row and check row, the ChatGPT plan lists with modalities,
a declared default the API doesn't offer left out, a speech model and a transcription model on Chat Completions; `v7`
and `v8` rows freed for this source at the next start with no fetch; and a malformed row beside fresh check metadata
served from the bundled catalog, evicted and fetched again without `If-None-Match`. The 2.5.1 `catalog251` group still
checks the `v7` row, which ocd no longer writes; it stays against the 2.5.1 binary until S28.

**2.6.7 foundation (batch S0 of the 2.6.7 catch-up; debug build, 2026-12-25):** against the official 2.6.7 binary (`e78283a`), the new `foundation267` group is **4 of 4 identical**: `/openapi.json`'s operations (214 with ocd's three `experimental.secret.*` routes masked until the removals batch), event types (`env_secret.updated` masked), the `experimental` config keys in order (`litellm_gateways` after `sqlite_fts`, no `identity_status`; ocd's `codemode_wait`, `idle_compaction` and `env_secrets` masked) and `plugin.gui`'s new `include` and `revision` parameters, description and answer schema; the flag route by default, per directory and under four `OPENCODE_FLAGS` values; the config keys; and `plugin.gui` with the new query for a plugin that doesn't exist (404) or with a bad `include` or no `id` (400). The first run differed only in the `location` parameter, which the binary's document and ocd's write differently for every operation; the group now names it without comparing its schema. Rerun against the 2.6.7 binary: `gatewayopt264_identity_status` is identical (the graduated `identity_status` asks for the sign-in in both arms), and so are `catalog264_fetch_and_cache` and `catalog264_malformed_row` on the `models-dev:v10` row; `catalog264_bundled` differs until the 2.6.7 catalog lands. The total stays the 2.6.4 run's until the release batch.

**2.6.7 removals (batch S1 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official 2.6.7 binary, `python3 scripts/parity.py --group foundation267` is **5 of 5 identical** with nothing masked: ocd no longer has the `codemode_wait`, `idle_compaction` and `env_secrets` flags, the three `experimental.secret.*` routes or `env_secret.updated`, so the S0 masks are gone, the flag route is also compared with a directory's config and two `OPENCODE_FLAGS` values naming the removed flags, and the new `foundation267_removed` compares what a client or config that still names them gets: the secret routes' empty `404` (also where a directory turns `env_secrets` on), a config naming the three keys (booleans or not) keeping the rest of each document, and four `PATCH /api/experimental/config` calls that write none of them to the global file. Two groups that only exercised removed features are retired, as `schedule` was when 2.3.1 replaced schedules with automations: `secrets251` (6 scenarios, 2.5.1's environment secrets) and `wait264` (4, 2.6.4's `codemode_wait`), so the suite has 596 scenarios. `optin264` never compared `idle_compaction` (it needs an hour of cache lifetime), so it keeps its 3 scenarios. The older groups that still name the removed flags beside other things (`foundation251`'s flag route, config keys and secret routes, `config251_patch_flags`'s `env_secrets` patch, `foundation264`'s flag route and config keys) stay against their own binaries and now differ from them in those parts, as `catalog251` does for the `v7` row.

**2.6.7 catalog and Persistent mode (batch S10 of the 2.6.7 catch-up; debug build, 2026-12-26):** against the official 2.6.7 binary, the new `catalog267` group is **3 of 3 identical** on its first run: the bundled catalog's Persistent models (Azure's, OpenAI's and OpenCode's `gpt-6.3-astra`, OpenAI's `gpt-6.3-astra-healthcare` and the fast modes) with the variant's settings, and GPT models with their Chat Completions efforts; a catalog from the mock whose APIs declare their own reasoning (the Persistent variant and default variant of a Responses route declaring `disabled`, the efforts of a Chat Completions route, a route turning reasoning off, one that doesn't decode skipped, one without its own using the model's) and OpenAI's `gpt-6.3-astra` without per-API efforts getting the variant from the Persistent plugin except on the Chat Completions package, and not at all with the plugin disabled; and Persistent mode on OpenCode's `gpt-6.3-astra`. With the 2.6.7 catalog bundled, `catalog264` is 3 of 3 identical against the 2.6.7 binary (`catalog264_bundled` too), `catalog251` 2 of 2 and `persistent264` 1 of 1. `google251` is 4 of 5: `google251_plan_requests` differs only in prompt and tool texts other batches port (the question tool's description and harness line, `read.limit`'s `exclusiveMinimum`, the `execute` description); the plan's models in `google251_signed_in`, Gemini Helium first, are identical.

**2.6.4 foundation (batch S0 of the 2.6.4 catch-up; debug build, 2026-12-20):** against the official 2.6.4
binary, the new `foundation264` group is **5 of 5 identical**: the operation list (217), the event types (with the
three `session.asset.*` events) and the `experimental` key descriptions of `/openapi.json`; the flag route by default,
where a directory turns the flags on, and under six `OPENCODE_FLAGS` values (each `all` naming `machines` off, the
removed `litellm`, `identities` and `mcp_skills` named in one); the ten new config keys with the three removed ones
dropped and `session_tools` kept, and keys that aren't booleans rejected; `experimental.session.asset` with
`session_asset` off (503 whether or not the session exists, after the path and query checks) and
`experimental.location.scratch` with `no_project` off (403, and 404 for a location that doesn't exist); a fresh
database's schema and one taken back to 2.5.1 (75 migrations) and migrated again. The first run differed in one
message: a single bad `type` fails both members of the "one or several" union in 2.6.4, which ocd reported once
(fixed for every such query, `model.list`'s `types` included). Outside the harness, the 2.1.4 database the storage
fixture comes from, migrated by the 2.6.4 binary, dumps the same as a fresh one, and ocd matches both.

**2.6.7 TUI live sync (batch S16 of the 2.6.7 catch-up; debug build, 2026-12-25):** a TUI change, so checked in a
pty with `scripts/tui_capture.py` against the official 2.6.7 binary, 100x34, the mock answering a prompt with streamed
reasoning, text and a `read` call, then streamed reasoning and Markdown text after a stall. Typed into a new session,
and reopened from a seeded session (`--session`): the transcripts are identical (`+ 1 thought`, the text, `+ 1 thought,
1 read`, the answer with its bold, the footer line) apart from durations, the work directory's name and the tab dot
2.6.7 puts before a reopened session. What 2.6.7 changes here are races (events overtaking a transcript read, replays
after a reconnect, a missed `permission.replied`), which a pty capture cannot set up, so they rest on the 29 store
tests ported from the client and TUI suites.

**2.6.4 TUI experiments (batch S26 of the 2.6.4 catch-up; debug build, 2026-12-21):** TUI changes, so checked in a
pty with `scripts/tui_capture.py` against the official 2.6.4 binary, 100x30, a seeded session (`hi`, answered with
`Hello foobar from the mock.`) and `/compact`, the mock answering with a templated summary. `compaction_fold` on:
the finished compaction folds to `+ Compaction · 1.2K in · 80 out`; Find `foobar` counts it (`Find · 1 of 2`,
`+ Compaction · 1.2K in · 80 out · 1 match`), opens it for the second match and folds it again for the first;
"Toggle compaction summary" from the palette opens it; clicks on the line open and close it at the bottom; after a
Find jump left the transcript short of the viewport a click opens it at the bottom, and with a 40-step summary from
its start. Every screen is the same in both but for the work directory, durations and one: after Find moves to a
match at the very bottom, 2.6.4 shows "Jump to latest" (a jump keeps its message even with nothing below) where ocd,
at the bottom, does not (Find's own behaviour, older than this batch). `terminal-results` on: a turn finishing while
the terminal is unfocused (`ESC [ O`) and one failing with a 400, focus coming back after each: the OSC 7501 records
are the same (`working`, `done` with the title, cleared on focus; then `error`), except that 2.6.4 always reports a
moment of `idle` between `working` and the result where ocd does so only when a frame falls between the session's
status and its idle time (one of two runs). The compaction line's rules now split an odd remainder with the extra
column on the left, as Yoga rounds it (also for the unfolded line).

**2.6.4 TUI startup and cache telemetry (batch S16 of the 2.6.4 catch-up; debug build, 2026-12-20):** TUI changes, so
checked in a pty with `scripts/tui_capture.py` (now with `--arg`, one more TUI argument, repeatable; give it as
`--arg=--continue`) against the official 2.6.4 binary, 140x34, the mock answering with 20,000 prompt tokens of which
19,900 cached, then 21,000 with 20,000. `--continue --prompt hello-there` in a project with no session: both open Home
with `hello-there` in the editor, unsent. A seeded session and `--continue`: both open it, with `99.5% cached` in the
sidebar and `20.1K (20%) · 99.5% cache` in the footer. The same with `--prompt again`: both open it, send `again`
(after "Switched model to Mock One") and then show `95% cached` and `21.0K (21%) · 95% cache`. `--session` with an ID
the server doesn't have, then `hello` and Enter: both start the session under that ID (read back from the database)
and title it. The screens differ only in the logo and version, the dot 2.6.4 puts before the tab's title, the work
directory's name, durations, and how long the debug build takes to load its providers (an Enter before the model is
known is ignored, so the first run of that scenario kept `hello` in the editor; the rerun typed it later).

**2.5.1 foundation (batch S0; debug build, 2026-12-16):** against the official 2.5.1 binary, the new
`foundation251` group is **7 of 7 identical**: the operation list (212), the event types (with `env_secret.updated`)
and the `experimental` key descriptions of `/openapi.json`; the flag route by default, where a directory turns the
flags on, and under six `OPENCODE_FLAGS` values (each `all` naming `machines` off); the six new config keys with
`google_ai_plan` dropped and `env_secrets: "yes"` rejected; 27 `experimental.secret.*` requests and 11
`experimental.mcp.app.*` ones with the flags off (the 403s, and every query and body check that comes first); a fresh
database's schema and one taken back to 2.4.6 and migrated again; and `OPENCODE_FLAGS=all` keeping a REPL binding
between two `execute` calls. `api243_openapi`, `api243_flag_route`, `api227_config_keys`, `api230_config_keys`,
`api231_config_keys` and `console_watches_off` are identical against 2.5.1 too. `fcm231_env_flag` and
`fcm231_all_flags` differ only in what later batches port: 2.5.1 gives a Code Mode script's nested `read` call its
own `metadata` (#69288, S8), and with `all_flags` the REPL is now on and 2.5.1 counts a warm interpreter with no cells
and no bindings as empty, so the empty-REPL notice comes before the next step (S17). Outside the harness, the same
requests with `env_secrets` turned on list `{"data": []}` in 2.5.1 and fail (500) in ocd until S11.

**2.5.1 model speeds and promotions (batch S12; debug build, 2026-12-18):** against the official 2.5.1 binary, the new `speeds251` group is **4 of 4 identical**: `/api/model` on the bundled catalog and `/api/model` and `/api/provider` on one from the mock as models.dev, each under five settings (both flags off; `model_promotions`; `model_speeds` named; `all`, which shows promotions and no speeds; `all` with `model_speeds` named; `machines` off throughout); the project's `opencode.json` edited while running (speeds on, then promotions instead, then both off), each change re-applying the catalog with one more `provider.updated`/`model.updated` pair than a reload that leaves both flags alone; and a session on a Chat Completions speed (`service_tier: "priority"`) and a Messages speed (`speed: "fast"`) through the mock provider, each message costed at its tier's price. The first run differed only in that extra pair (two pairs in ocd, three in 2.5.1; fixed).

**2.5.1 catalog (batch S5; debug build, 2026-12-17):** against the official 2.5.1 binary, the new `catalog251`
group is **2 of 2 identical**: the bundled catalog's model, provider and default-model lists with keys for six
providers (and no model with `experimental` once `model_promotions` and `model_speeds` are named off), and a catalog
fetched from the mock as models.dev: the lists, one fetch without `If-None-Match`, the `models-dev:v7` row decoded
(both lists, the dated prices and promotions, the digest and ETag) and its check row, and the `v5`/`v6` rows of the
source freed at the next start, which fetches nothing. The first run differed in a free promotion's factor in the
cached row (`0.0` where 2.5.1 writes `0`; fixed). Outside the harness, one database used by each in turn (2.5.1, ocd,
2.5.1, ocd, ocd, 2.5.1, 2.5.1, with `v5`/`v6` rows seeded twice): each start after the other's evicts its row and
refetches without an `ETag`, a second start of the same binary fetches nothing, both free the seeded rows, and every
model list is the same.

**2.5.1 Google AI Ultra plan (batch S7; debug build, 2026-12-17):** against the official 2.5.1 binary, the new
`google251` group is **4 of 5 identical**, with no step that sends a code, refreshes or revokes (2.5.1's token and
revoke URLs are fixed, so those are covered by ocd's own tests against a mock Google): the plan's integration and
Google's renamed "Gemini API key"; the sign-in attempt (authorize URL params in order, the quota scope, the loopback
`/oauth2callback`, `paste: true`), a stray state (plain 400 "Invalid OAuth state"), another path and a POST (404),
three refused pastes that keep it waiting, and the cancelled, failed, code-less and blank-code redirects pasted and in
the browser; a stored sign-in's provider and models (Hydrogen first, renamed, on Interactions, the hour-long
timeouts); and `auth login`'s picker in a terminal (Google AI Ultra plan third, "Gemini API key" last among Popular).
`google251_plan_requests` matches in every request (`interactions:createPerUserQuota`, the bearer, the
`opencode/<version>` User-Agent) and in Google's copy for the 403, the monthly allowance, region and feature errors,
a burst 429 and a 503 retried; it differs only in the Code Mode `execute` tool's description, which 2.5.1 reworded
(another batch).

**2.5.1 instruction state at boundaries (batch S1; debug build, 2026-12-16):** against the official 2.5.1 binary, the
new `instructions251` group is **3 of 3 identical**: the notices' `metadata.instructionDelta`; a fork before the second
of three prompts whose request keeps the parent's system prompt (the initial context) and copied notice, then sends the
newest change before its own prompt; a revert to the second prompt that keeps the baseline and sends the removed change
again; a fork from before the parent's compaction (the newest context in its system prompt, no copied notices); a
revert that sends a source's removal again; and reverting between entering and leaving the plan agent. Against the
2.4.6 binary the first and third scenarios differ, as they should.
**2.5.1 Copilot and the local agent CLI (batch S4; debug build, 2026-12-17):** against the official 2.5.1 binary, the new `copilot251` and `claude251` groups are **5 of 5 identical but for the Code Mode `execute` description** (2.5.1's shorter text, batch S8): the account's Auto tiers from `/meta` as the Auto variants, the router called with `tier`, a pick per tier, a tier the account lacks and a route with nothing to keep failing as `unknown`, a compaction keeping the last pick; the standard tiers after a failed `/meta` read; PDF input only on Messages and Responses, synced and from models.dev; and the local agent CLI's spent plan as `provider.quota` (with `retryAfterMs: 0` for a window that already reset, without it when the CLI names no window) while another failure stays `provider.unknown`. Against the 2.4.6 binary all five differ. The Copilot syncs are now recorded by path (2.5.1 reads `/models` and `/meta` side by side, each on its own trace). With 2.5.1, `plugin_copilot`, `claude_errors` and `claude_accounts` differ only in the `execute` description, `plugin_copilot_unsynced` also in the free title model (the catalog, S5), and `plugin_copilot_auto` sends the same Copilot requests, but 2.5.1 has already woken the parent session with its child's `<background-result>` when the scenario reads the messages. A `COPILOT_GITHUB_TOKEN` connection is not compared: its account lookup needs api.github.com, which the dead proxy keeps out of reach.
**2.5.1 Code Mode surface (batch S8; debug build, 2026-12-17):** against the official 2.5.1 binary, the new
`codemode251` group is **8 of 8 identical**: the shorter execute descriptions (plain, and full Code Mode with the REPL
line); two fetches a failed sibling call stops, and one still pending when the script returns, recorded `interrupted`
rather than `error`; a full Code Mode script's rows with each call's own metadata (a read's `truncated`; an edit's diffs
left out, which leaves it none) while a durable shell call's row keeps none and its capped input, as upstream's durable
phases do; `fetch` with `redirect: "manual"` (the 301 and 307 themselves), `"error"` (a `TypeError` naming the URL) and
any other value followed; 14 searches over plugin tools described in Chinese, French, Japanese, Thai, Russian and German
(words from ICU's dictionaries, a decomposed accent, other cases); a plugin tool whose Code Mode input adds a field,
repaired against it when the model calls it at the top level as when a program does; and `std:` imports (psychoscript
0.16, S16). The first run differed in three scenarios: progress updates thinned by the 100 ms throttle at different
points (the redirect scenario now leaves progress out, as `fcm231` does), a durable shell call's row carrying metadata
(fixed) and, in a variant with two shells a failing read stops, upstream's `experimental.job.updated` for the shells'
cancelled jobs (the durable phases' `cancel`, which ocd has no counterpart for; 2.4.6 does the same, so the scenario
uses fetches). As regressions, `codemode230` (2 of 2), `codemode231` (4 of 4; `codemode231_nested_permission` differed
once in a loaded shard and is identical alone), `codemode246` (5 of 5), `plugin_tool_repair` and
`tools22_repair_codemode_mcp` are identical, and `repl246` is 2 of 3 (`repl246_fork_revert_remove` differs in 2.5.1's
REPL reset notices after a fork and a revert, S17); `fcm231_env_flag` and `fcm245_bun` now differ only in where a
foreground script's `experimental.job.updated` lands among the usage updates (the nested `read`'s row metadata is
identical), as do `fcm231_tools` (with the two parallel shells' job order) and `fcm246_handoff_refuses_scripts` and
`fcm246_cancel_foreground_script`; `fcm231_all_flags` differs in the REPL's warm-empty notice (S17),
`fcm246_restart_foreground_script` in `seq` numbers (as under 2.4.6); `fcm231_slow_script`, `fcm231_background_request`,
`fcm245_cancel`, `fcm246_restart_background_script`, `fcm246_cancel_background_script` and `fcm246_direct_shell` are
identical, and `fcm245_background_input` is identical alone (it differed in the loaded shard).
**2.5.1 prompt images and revert by place (batch S9; debug build, 2026-12-17):** TUI changes, so checked in a pty
with `scripts/tui_capture.py` (now with `--state-file`, which seeds the TUI's state directory, and `state.txt` and
`requests.json`, which keep it and the mock's requests) against the official 2.5.1 binary, 100 columns, `highlights`
off. Prompt images: a history holding a lost kept image, an inline image and a kept one, and `prompt-media` holding
an old and a young unnamed file and an old named one; Up and Enter on the lost one, then Up twice and Enter on the
inline one, then Up and Enter again. Both warn "Could not read clipboard again, so the prompt was sent without it",
send the same four requests (the lost one as text only, the red image twice as the same data URL), keep the same
history (the inline line as it was, the new one as `file://$STATE/prompt-media/<sha256>.png` with its `path`) and
leave the same three files (the old unnamed one pruned); the first run differed in the warning's width (fixed: a
wrapped toast takes its max width). Revert by place: a turn whose answer lands after a prompt queued behind it (so
the queued prompt's ID sorts first), then `<leader>u`: both keep the first answer, show "1 message reverted" and put
the queued prompt back in the composer. The screens differ only in durations, the logo and version, ocd's status row
while busy, and, in the images run, the dot 2.5.1 put before the tab's title (as 2.4.5 did in S16).

**2.5.1 Code Mode REPL host (batch S17; debug build, 2026-12-18):** against the official 2.5.1 binary, the new
`repl251` group is **2 of 2 identical**: a 100 KB binding stays in memory while the latest cell uses it, goes to the
blob store once a cell passes without it (`trim()` after each cell; ocd's old five-cells / 512 KiB rule kept it), comes
back when read, and reads as the new value when redeclared while unloaded; a cell that doesn't parse leaves the saved
row untouched, while a SyntaxError raised as the program runs saves what it declared first. `repl246` is now 3 of 3
(`repl246_fork_revert_remove` gets the warm-empty REPL notice as 2.5.1 does) and `fcm231_all_flags` differs only in
where a foreground script's `experimental.job.updated` lands among the usage updates, as `fcm231_tools`,
`fcm231_env_flag`, `fcm245_bun`, `fcm246_handoff_refuses_scripts` and `fcm246_cancel_foreground_script` do.
`resume246_foreground_script`, `resume246_repl_cell`, `resume246_refused_live_body` and
`fcm246_restart_foreground_script` differ only in `seq` numbers, as before; `cma245_script_end` as before.
`codemode230` (2 of 2), `codemode231` (4 of 4), `codemode246` (5 of 5), `codemode251` (8 of 8), `cma246` (3 of 3) and
the rest of `cma245`, `fcm231`, `fcm245`, `fcm246` and `resume246` are identical (`codemode231_nested_permission`,
`codemode246_classify` and `fcm245_background_input` differed in the group runs, in progress updates and a job list
read on a busy machine, and are identical alone).

**2.5.1 AI wire and video jobs (batch S3; debug build, 2026-12-17):** against the official 2.5.1 binary, the new `ai251` group is **8 of 8 identical**: Chat and Responses refusals failing the step as `content-filter` (raw `refusal`) with their text kept, a refusal cut at `length`; a Workers AI tool-call-only message replayed with `content: ""` and the same history sent to an OpenAI-compatible model with `null`; a plugin's sampling options with `temperature` dropped for a model whose config says `capabilities.temperature: false`; a 408 `user_request_timeout` compacting and the turn continuing, a plain 408 retried; a string `provider` setting kept out of the body and OpenRouter's object sent; xAI video jobs that report `warming_up` (failed at once with `xAI Video reported an unknown job status`), a failure with and without a code, and `expired`; and `POST /generate/decisions` on `openai/decisions`. The harness masks 2.5.x versions now (the session's `version` and the User-Agent), as it did up to 2.4.6.
**2.5.1 artifact follow-ups (batch S18; debug build, 2026-12-18):** against the official 2.5.1 binary, with `artifacts` on and the fixture providers only (they publish nowhere; `machines` never on), the new `artifact251` group is **2 of 2 identical**: an update and a delete of an artifact never pinned, on a provider that can't read it back, refused with "couldn't confirm artifact … at …"; and `mini --prompt` in a terminal, where the `artifact_publish` prompt reads `↑ Publish "Report" to cloud:acct_1 (private)` in the same panel. The first run differed in that panel only: with no lines and no diff, ocd left out the empty lines' box and so one row of gap before "No diff provided" (fixed). The session dock's title is the same text, checked against upstream's `permission.test` (the full TUI is not compared side by side). `artifact246` is 5 of 5 identical against 2.5.1 too, its unconfirmed updates now reading "couldn't confirm" in both. The `machines` changes of S18 are not compared: the harness refuses `machines`.

**2.5.1 MCP Apps (batch S13; debug build, 2026-12-18):** against the official 2.5.1 binary, with `OPENCODE_FLAGS` naming `mcp_apps` unless said (and `machines` never on), the new `mcpapps251` group is **9 of 9 identical**: the `io.modelcontextprotocol/ui` extension in both eras' handshakes, app-only and no-one tools kept from the model (direct and in the Code Mode catalog), `metadata.mcpApp` on direct results and Code Mode rows (text, links and text resources only; no `tool`), nothing of it in what the model gets, both routes with their asks, refusals and errors, the flag from config, and pooling across two Locations (shared when they agree on the flag, a connection each when they don't). With the flag off nothing changes and both routes answer 403. `mcp251`, `foundation251`, `codemode251`, `mcp243`, `mcp245`, `optmcp245` and `clientmcp231` stay identical.

**2.5.1 environment secrets (batch S11; debug build, 2026-12-17):** against the official 2.5.1 binary, with `OPENCODE_FLAGS` naming `env_secrets` (and `machines` never on), the new `secrets251` group is **6 of 6 identical**: the secret routes, their checks and every list filter, `env_secret.updated` for each change (no location, no value, none for removing nothing); the flag from a directory's config and `PATCH /api/experimental/config`, with `all` leaving it off; a project secret injected into the shell tool's command and scrubbed from its output (raw, base64, base64 with a newline, a rotated-away value; five characters not scrubbed), from 12-byte `shell.output` pages that never show half a value, from the user's `!` command, and from a read's result and a failed read's message; `request_secret` with its form and its five outcomes (the name's pattern is checked but, as in 2.5.1, not in the schema the model sees); the `core/secrets` block, its update and its removal; and with the flag off, none of it. `plugin_inventory`, `plugin_live_changes` and `readonly_server` now list `opencode.tool.env-secret` as 2.5.1 does and differ only in `opencode.provider.litellm` (S15), `opencode.config.identity` (S14) and, run before S7 was merged, the `google-ai-plan` provider; the `foundation251` and `config251` groups stay identical. Outside the harness, the routes with `env_secrets` on list `{"data": []}` in both.
**2.5.1 config, policy and pairing (batch S2; debug build, 2026-12-17):** against the official 2.5.1 binary, the new
`config251` group is **5 of 5 identical**: the config patch for native and V1 agent blocks and the two new
`experimental` keys (with the flag route after each), the `identities` config and `identity` references, paired-session
tokens and the cookie, and `plugin.use` decided on npm's reading of each spec. The first run differed in an empty
agent ID, which 2.5.1 drops as an excess key of `Record(NonEmptyString, …)` without checking its value (fixed in the
body checker and the generated body type). The built-in plugin list is left out of the policy recording:
`opencode.provider.litellm`, `opencode.tool.env-secret` and `opencode.config.identity` come with S15, S11 and S14.
The `foundation251` group, `errors_auth`, `api225_policy_split`, `api227/230/231_config_keys` and
`mcp243_invalid_configs` stay identical; `local_config_reload` differs in one count (`integration.updated` 3 against
2.5.1's 2) with or without S2. Managed config from the machine (the Windows directory, the macOS preference paths) is
not observable on Linux and is covered by tests only.

**2.4.6 `home_memory` and `sqlite_fts` fixes (batch S10; debug build, 2026-12-10):** against the official 2.4.6
binary, the new `opt246` group is **2 of 2 identical**: two home memory maintenance runs (the state with `pending`
cleared, a fresh archived session per run tagged `homeMemoryMaintenance`, the cut prompt, the answers, the session
lists) and 13 session searches' snippets and ranking.
**2.4.6 artifacts (batch S9; debug build, 2026-12-10):** against the official 2.4.6 binary, the new `artifact246`
group (5 scenarios) is **5 of 5 identical**, with ocd running a scratch plugin helper built at 2.4.6
(`OCD_PLUGIN_HOST_JS`) for the Promise fixture. The first runs differed in a receipt's artifact ID inside a URL and
the mock Console's address and slugs (recordings now mask them), in a reply waited for 15 s on a loaded machine and a
Console provider offered after the first request (the scenarios now wait for both), and in the tool's own refusals,
which ocd reported as `unknown` with a repair note where 2.4.6 reports `tool.execution` without one (fixed: they
reach the session as the cause of the failure that wraps them). `artifact` (4 of 6 identical; `artifact_tools_direct`
and `artifact_plugin_provider` differ only in the automation tool's `model` field, batch S7) and `console231` (5 of 5)
are unchanged.
**2.4.6 Code Mode resume (batch S16; debug build, 2026-12-12):** against the official 2.4.6 binary with
`full_codemode` (and `codemode_repl` for the cell) on, the new `resume246` group (4 scenarios) is **1 of 4 identical,
the other three differing only in `seq` numbers** (one lower in ocd from the restart on, as in
`fcm246_restart_foreground_script`: 2.4.6 writes one more durable event while the old service shuts down). A
foreground script, a background script and a REPL cell, each waiting on a GET after a side effect, are resumed by the
next service: the call settles as "Script ... is still running", the mock sees the GET twice and the POST once, and
the result's notice (the cell's reads the earlier cell's binding) wakes the session for a turn of its own; a script
holding a live fetch body is reported interrupted with its call failed, its POST sent once. 2.4.6 restores a snapshot
and ocd replays the script from its journal, which the comparison can't tell apart. The first run found one
difference, fixed: a resumed script's notice was admitted with a location (2.4.6's boot resumes it outside one). The
re-sent GET answers after 4 s so the notice comes after the restart's own turn in both binaries (with an instant
answer, ocd's re-run finished before that turn's first request and steered into it). As regressions: `repl246` (3 of
3) and `fcm246` (3 of 6, the same three differences) are unchanged; `daemon231` (2 of 2) is identical (it differed in
S12's environment, where the handoff answered `handoff: null`); `fcm231_slow_script`, `fcm231_background_request`,
`fcm245_background_input` and `fcm245_cancel` are identical, and `fcm231_tools`, `fcm231_env_flag`, `fcm231_all_flags`
and `fcm245_bun` differ only in where job updates land among the usage and catalog updates (as before).

**2.4.6 Code Mode REPL (batch S15; debug build, 2026-12-12):** against the official 2.4.6 binary with
`experimental.codemode_repl` and `full_codemode` on, the new `repl246` group (3 scenarios) is **3 of 3 identical**:
bindings kept across execute calls and redeclared (with the execute description's REPL line), a REPL with state kept
through a compaction and a restart while a session with none gets the "Code Mode REPL reset" notice once after its
compaction, and a fork carrying the state, an earlier fork and a committed revert starting empty with the notice, and a
removal deleting the session's saved row and keeping its fork's. The saved rows are compared by which exist and their
mode, not by their bytes (each binary saves its own interpreter's snapshot). The first run's compactions failed in both
binaries (the mock's summary missed the template's headings), so the compaction notice went untested until the
summary was fixed. As regressions, `fcm246` is unchanged (3 of 6 identical, the same three differences),
`fcm245_cancel`, `fcm231_slow_script` and `fcm231_background_request` are identical, and `fcm231_tools`,
`fcm231_env_flag` and `fcm245_bun` differ only in where a foreground script's `experimental.job.updated` lands among
the usage updates (as before); `fcm245_background_input` differed once on a loaded machine and is identical alone.

**2.4.6 Code Mode agents (batch S13; debug build, 2026-12-12):** against the official 2.4.6 binary, the new `cma246`
group (3 scenarios) is **3 of 3 identical**: with `full_codemode` on, an `agent()` child whose background script
outlives its turn ("Still running") is woken by the script's notice and the wait returns its next turn
(`child-final`), with the script completed rather than cancelled; without `full_codemode` a child's answer comes back
as before; and the guide drops to the `llm()`-only text with "agent() and agent.start() are no longer available in
Code Mode scripts; llm() still is." in front, comes back in full, and is removed. 2.4.5 against 2.4.6 on the same
group shows what changed: 2.4.5 returned the interim "Still running" and closed the child, and its guide update had no
notice. `cma245` against 2.4.6 is unchanged: 5 of 6 identical, `cma245_script_end` still differing in the unawaited
`llm()` as under 2.4.5.

**2.4.6 `full_codemode` handoff and restart (batch S12; debug build, 2026-12-12):** against the official 2.4.6
binary, the new `fcm246` group (6 scenarios) is **3 of 6 identical**: a background script holding a live fetch body
when the service is replaced (the next service's `Interrupted by server restart.` notice, admitted without a
location, wakes the idle session), a caller's cancel of a background script (the `cancelled` notice wakes the
session), and a direct shell call saving no `session.tool.durable` data. `fcm246_cancel_foreground_script` (its call
ends `Tool execution interrupted`, its turn fails with `Step interrupted`, and a later service replacement resumes
nothing) and `fcm246_handoff_refuses_scripts` (all three calls refused, then a script runs after the fallback)
differ only in where a foreground script's `experimental.job.updated` lands among the usage updates (as under 2.4.5).
`fcm246_restart_foreground_script` matches in every message, notice and request and differs only in the recovery's
`seq` numbers, one lower in ocd: 2.4.6 writes one more durable event while the old service shuts down, which neither
event stream shows. The comparison found three differences that are fixed: a call that ended interrupted on its own
(a cancelled job's call) left the turn interrupted, so the next service resumed it; the restart's "Continuing after
restart" notice went through the inbox, behind a Code Mode notice admitted first; and the boot sweep's Code Mode
notices, failed calls and restart notice carried a location. 2.4.5 against 2.4.6 on the same group shows what
changed: 2.4.5 started scripts during a handoff, saved shell data on a direct call, and never settled a cancelled
foreground script's call. `daemon231_restart_foreground_shell` and `daemon231_restart_background_shell` differ here
because ocd's handoff answers `handoff: null` (no process daemon) in this environment; another batch's build shows
the same, so it is not from S12.

**2.4.6 Code Mode surface (batch S6; debug build, 2026-12-10):** against the official 2.4.6 binary, the new
`codemode246` group (5 scenarios) is **3 of 5 identical**: `classify` from a script (the decision request on the wire,
answers by name, a named model, the three model errors, a refused question) with `opencode.models` and
`type: "decision"`, `opencode.session.interrupt` without `full_codemode`, and a function converted to its source text.
The two catalog scenarios differ only in the system prompt's line about parallel tool calls (#68947, batch S4); their
catalogs, execute descriptions and tool lists are identical. The first run also differed in an unknown session's
interrupt error (2.4.6 shows the leaf, `Unable to interrupt session …`; fixed) and in the chat models listing (a free
model the 2.4.6 bundled catalog adds, batch S1; the scenario now lists only decision models). The older Code Mode
groups against 2.4.6: `codemode230_search`, `codemode231_buffer`, `codemode231_plugin_rename`,
`codemode231_nested_permission`, `session225_codemode_fetch_allowed`/`_denied`, `fcm231_background_request`,
`fcm245_cancel` and 5 of 6 `cma245` scenarios identical; `artifact_tools_codemode` differs only in the S4 prompt
line, `cma245_script_end` as under 2.4.5, `fcm231_tools`/`fcm231_env_flag`/`fcm245_bun` only in where a foreground
script's `experimental.job.updated` lands (as under 2.4.5), and `codemode231_crossing`, `codemode230_fetch_stream`,
`tools227_codemode` and `tools22_repair_codemode_mcp` only in whether the last throttled `session.tool.progress`
(all calls completed) is sent before the result (both binaries drop a pending one at success, so it depends on
timing; it went either way). `fcm231_slow_script` and `fcm245_background_input` differed on a loaded machine (load
about 22) because the debug build ended the receipt's step only after the script had finished, so the result arrived
inside the step; both were identical under 2.4.5.

**Run after the 2.4.5 catch-up (batch S17; debug build, 2026-12-07):** 380 of the 381 scenarios against the official
2.4.5 binary (`fcm231_all_flags` left out: `experimental.all_flags` turns on `machines`, which opens an iroh endpoint,
not plain HTTP; no scenario registers a phone with a real relay, so the push watcher never sends): **364 of 380
identical**. The run (two parallel shards, then every difference rerun alone) found four differences that are fixed:
on the AI SDK route a step now starts with the first event the SDK streams, so a request that fails before streaming
(`plugin_aisdk`'s 400) publishes no `session.step.streamed`; a shell command the tool starts in the background carries
`background: true` in its metadata (`tools227_job_list`, `stop_background_shell`, `daemon231_restart_background_shell`,
`subagent_report_running_work`); session warming pings each start a trace of their own (`warming231_cycle`,
`warming231_anthropic_miss`); and the web UI is built with the release's version, so ocd serves the same pages as the
2.4.5 binary and `errors_not_found` no longer needs the harness's empty web UI. `video_http_generate` now reads a
blob's bytes from `/content`, since 2.4.5's blob route answers its metadata. `stop_shell_keeps_output`,
`image_tool_models`, `automation_command`, `fcm245_background_input`, `mcp243_legacy_http_quirks`,
`session241_background_result` and `subagent_run_waits_for_report` differed only in the loaded shard run. Left, 16:
- a foreground job's `experimental.job.updated` arriving before the step's `session.usage.updated` (2.4.5 publishes it
  after resuming the call): the shell scenarios `loop_shell_tool`, `tools227_shell`, `tools22_repair_builtin`,
  `session225_tool_misses`, `session241_tool_repair`, `stop_long_run_compaction`, and the full Code Mode scenarios
  `fcm231_tools`, `fcm231_env_flag`, `fcm245_bun`, `session241_structured_order`;
- timing: `run227_signal` (the SIGTERM after 1 s reaches the debug build before it prints that it waits for the
  background job), `stop_retry_exhausted` (upstream's extra ephemeral `project.updated`), `stop_shell_keeps_output`
  (2.4.5 itself settles the stopped command's job `cancelled` or `completed` depending on which fiber sees the exit
  first; ocd always waits for the exit, so `completed`);
- `readonly_fs` (two directories with the same fuzzy score);
- `cli_help` (the renames and `upgrade`'s own help);
- `push243_devices` (each server's push key is random).

**2.4.6 automations (batch S7 of the 2.4.6 catch-up; debug build, 2026-12-10):** against the official 2.4.6
binary, the new `automation246` group is **3 of 3 identical** (a subagent target's `model`: valid, bad patterns, a
session target with one, unresolvable models, Run now starting the child on it; `running` during a slow shell
command; an oversized code return).

**Find in session and TUI tools (batch S13; debug build, 2026-12-06):** TUI changes, so checked in a pty with `scripts/tui_capture.py` rather than this suite, against the official 2.4.5 binary with both experiments on (`{"experimental":{"session-find":true,"client-mcp":true}}` in `cli.json`), 100x30. Find: a seeded session (a prompt, then an answer with bold text, a code block, a table and concealed markers), `<leader>f`, a query, Enter three times, Up, Esc, with the screen taken every 2 s and replayed with its colours: for the queries `needle` (4 matches), `foobar` (1, across `**foo**bar`) and `e` (21, none in the fence's language), all six screens of each are identical in text and colours (the current match, the other matches keeping their own foreground, the bar, the counter, the keys, "Jump to latest" over the slack, and the prompt back after Esc) apart from the turn's duration and the work directory's name. TUI tools: a session where the mock calls `tools.tui.open_terminal({})` through Code Mode, then, after a second prompt typed into the TUI, `tools.tui.write_terminal({ text: "echo hi-from-tool\n" })`: both open the session's terminal beside the transcript without taking the keyboard (the second prompt goes to the prompt) and run the line in it; the final screens are identical apart from the work directory's name and durations (ocd's debug build, on a loaded machine, finished the first turn later). ocd's server took `@opencode/pty` from a local copy (`OPENCODE_PTY_BIN`), since the network is fenced. Not compared: Shift+Enter (the pty sends no kitty keyboard protocol), the Experiments dialog (upstream opens it from its DevTools bar, which ocd does not draw).

**Markdown math and diagrams (batch S16; debug build, 2026-12-06):** a TUI change, so checked in a pty with `scripts/tui_capture.py` rather than this suite: the official 2.4.5 binary and ocd, the mock streaming an answer with inline and display math and a flowchart (100 columns), a sequence diagram and a state diagram that folds to top-down (100), and a flowchart that fits only at the terminal width (118), each streamed and then reopened from a seeded session: the transcript rows are identical in all five (the reopened session's tab title differs only by the dot 2.4.5 puts before it).

**2.4.5 browser stream tunnel (batch S14; debug build, 2026-12-06):** against the official 2.4.5 binary, the new
`stream245` group is **5 of 5 identical**, in two runs (flag off; ticket issuing, the route's refusals and grants; a stream to a
loopback echo server and the policy's refusals before connecting; superseding, protocol errors, replacement and
detaching; expiry). The first run differed in the close code a client saw after closing the socket itself (1006: ocd
did not send the close reply; fixed). As regressions, `browser` (15 scenarios) and `api243` (6) are identical, but
`browser_location_end` once differed under load in whether a desktop reattached within the wait after a config
change; alone it is identical. Only loopback targets and refusals decided before connecting are compared; public and
granted private targets, hosts-file aliases and DNS pins need name resolution or outside connections and are left to
the ported unit tests.

**Run after the 2.4.3 catch-up (batch S10; debug build, 2026-12-01):** 340 of the 341 scenarios against the official
2.4.3 binary (`fcm231_all_flags` left out: `experimental.all_flags` turns on `machines`, which opens an iroh endpoint,
not plain HTTP; no scenario registers a phone, so the push watcher never sends): **321 of 340 identical**. The run (two
parallel shards, every difference then rerun alone) found one difference that is fixed: 2.4.3 publishes a
subagent's `experimental.job.updated` (started, finished, cancelled) with no location, since the job runs in the
global context `SubagentJob.start` captured (`subagent_report_per_idle`, `subagent_report_running_work`,
`subagent_stopped_child`). `plugin_copilot_unsynced` now waits up to 180 s for its first turn, which waits out the
retries against the unreachable Copilot host in both binaries and came close to the old 90 s limit in the debug build;
`plugin_copilot_auto` and `image_tool_models` differed only in the loaded shard run. Left, 19:
- a foreground shell command's `experimental.job.updated` arriving before the step's `session.usage.updated`
  (2.4.3 publishes it after resuming the call): `loop_shell_tool`, `tools227_shell`, `tools22_repair_builtin`,
  `session225_tool_misses`, `session241_tool_repair`, `stop_long_run_compaction`;
- timing: `run227_signal` (the SIGTERM after 1 s reaches the debug build before it prints that it waits for the
  background job), `video_tool_generate` (an ephemeral progress update the debug build sends because the call took
  over 100 ms), `stop_retry_exhausted` (upstream's extra ephemeral `project.updated`);
- `loop_tool_error` (the order of instantly failing calls) and `readonly_fs` (two directories with the same fuzzy
  score);
- `cli_help` (the renames and `upgrade`'s own help);
- `errors_not_found`: the reference serves its web UI for an unknown root path, and the harness points ocd at an
  empty web UI;
- opt-in features ported only partly: `fcm231_tools`, `fcm231_env_flag`, `fcm231_slow_script` and
  `session241_structured_order` (full Code Mode). `console_artifacts` and `console_watches` were on this list until
  S11 ported the Console's fixes.

**2.4.5 core opt-ins (batch S11; debug build, 2026-12-06):** against the official 2.4.5 binary, the new `opt245`
group is **6 of 6 identical**: `compaction_jobs` (the checkpoint's subagent list, the compaction prompt and the next
request), `sqlite_fts` (search, list, read, `scope: "all"` and a phrase through Code Mode), `home_memory` (the `files`
reference and its folders), `project_overlay` (overlay skills, agents and config over the repo's, and out with the
flag off), and the Console's 2.4.5 watches and artifacts. The `console231` group is **5 of 5 identical**. Its
`console_watches` scenario now expects 2.4.5's watch of a shell result's `exitCode`, and the mock Console answers the
refused watch 3 seconds late, so the notice wakes the session after the turn on both binaries. A refused watch's
notice ID hashes the session ID, so the harness masks it (`msg_watch_<hash>`) as it does MCP wakes; the Rust test
checks the hash. Three races in the first runs were fixed in the scenarios, not the port:
- the subagent's result reaching the parent before or after its own follow-up;
- which request took an unkeyed mock turn;
- the minute the search tools print.
Not compared: the daily maintenance run (it starts a day after the first hourly tick), the burst's 30-second cap (only
the 15 quiet seconds are run), and an overlay created while the server runs.

**2.4.5 TUI, CLI and ACP (batch S7; debug build, 2026-12-06):** against the official 2.4.5 binary, `cli_help`
differs only by the known renames, version and `upgrade` texts (the `-p` alias of `--prompt` shows the same on both
sides); `cli_run`, `cli_run_last_step` and `run227_*` identical apart from the known `run227_signal` timing; the `acp`
group 6 of 7 identical, `acp_243_catalog_and_skills` (like `cli_inventory`) differing only in the free models of the
bundled catalog (S5/S17), and `acp_child_after_turn` identical in three of four runs (once, under load, the debug build
had not woken the parent within the scenario's wait). Pty screens through `scripts/tui_capture.py`, side by side: a
session ID typed into the command palette offers the same "Session · project" row, and `/undo` then the redo key
put back the same prompt text and then clear it.

**2.4.5 MCP skills and model speeds (batch S12; debug build, 2026-12-06):** against the official 2.4.5 binary, the new
`optmcp245` group is 5 of 5 identical. As regressions: `mcp245_*`, `mcpopt231_pool_shares_local_servers`,
`mcpopt231_automation_event_fires`, `api243_skill_file`, `freeform_models_dev_openai` and `providers243_model_types`
are identical, and `tools227_read` and `loop_command_skill` differ only by the version line of the `report` skill.
Not compared side by side: the Sign in with ChatGPT account's tiers narrowing the speeds (it needs a sign-in), the
TUI speed selector and pickers (unit tests), and skills over a pooled connection (an oc-mcp test).

**2.4.5 tools, policy and plugins (batch S3; debug build, 2026-12-06):** against the official 2.4.5 binary, the new
`tools245` group is 4 of 4 identical. As regressions: `push243_events_and_sessions` identical, and `push243_devices`
differs only by the random server key of the callback URLs 2.4.5 now accepts (both binaries accept and refuse the same
ones); `session245` as after S2; `permission_*` (but `permission_api`, identical), `shell225_*` and most `plugin_*` differ
only by the Code Mode instructions, the system prompt, the `report` skill text, the versioned-skill rule plugin agents
still carry (S17) and the Copilot model list (S5). `plugin_aisdk` differed: a stream cut on the AI SDK route settled
as `Step interrupted` instead of being retried, since the route reported no incomplete stream and S2 made the
publisher's rejection a defect; the AI SDK stream now applies 2.4.5's terminal-event rule, so the cut is retried.

**2.4.5 Code Mode surface and automations (batch S4; debug build, 2026-12-06):** against the official 2.4.5 binary,
with the catalog listing only namespaces and pinned tools: `providers245`, `wire241`, `providers243` and
`clientmcp231` are **16 of 16 identical** (S5 and S6 had left them differing in the catalog line), and `automation`,
`codemode230`, `codemode231`, `providers231`, `auth230`, `mcp241`, `mcpopt231` and `mcp245` are 32 of 33.
`automation_command` stops at the automation's `session.execution.started` in the debug build, as the binary before
this batch does too: `wait_fired` waits for idle from the first turn's terminal, so only the 1 s settle covers the
automation's turn. The 5 `fcm231` scenarios differ in S9's durable execute, `cancel` tool and background notice.

**2.4.5 full Code Mode (batch S9; debug build, 2026-12-06):** against the official 2.4.5 binary, `fcm231` (4 scenarios,
`fcm231_all_flags` left out as before) and the new `fcm245` group (3 scenarios): **4 of 7 identical**
(`fcm231_slow_script`, `fcm231_background_request`, `fcm245_background_input`, `fcm245_cancel`; before this batch none
of the 4 `fcm231` scenarios was). The first run also differed in the catalog's `opencode` namespace (2.4.5 adds
`opencode.session.interrupt` with the flag, now ported) and in where `session.tool.durable` lands for a script started
in the background (2.4.5 saves the run as the job starts, before the receipt; fixed). `fcm231_tools`, `fcm231_env_flag`
and `fcm245_bun` differ only in where a foreground script's `experimental.job.updated` (completed) lands: 2.4.5
publishes it after the next step's `session.usage.updated`, the same class as the foreground shell command's below.

**2.4.5 Code Mode agents (batch S10; debug build, 2026-12-06):** against the official 2.4.5 binary, the new `cma245`
group (6 scenarios) is **5 of 6 identical**: the globals and argument errors, `agent()` with a schema correction and
the closed child's 409, a worker's ordered asks and closed handle, `llm()` with and without a schema, and the script's
end closing two workers and stopping an `agent()` child. The first run also differed in `llm()`'s system text (2.4.5's
`generate` hooks add the identity; now ported) and in an `agent()` call the script never yields after (2.4.5 queues a
durable call and never starts it; fixed). `cma245_script_end` still differs in the unawaited `llm()` of the same
script: 2.4.5 sends its request before the run's end aborts it, while ocd drops the call before it is sent. Not
compared: a restart with a worker running (the harness keeps no server across a restart; `codemode_agents` covers it),
a usage or rate limit stopping later calls (unit tests), and the `respond` fallback when a provider rejects the tool
choice.

**2.4.5 session correctness (batch S2; debug build, 2026-12-06):** against the official 2.4.5 binary, the new
`session245` group: `s245_live_text` and `s245_settle_interactions` identical; `s245_default_model` differs only in
the default before any session has a model (the first available free OpenCode model of the bundled catalog, S5/S17).

**2.4.3 ACP (batch S6; debug build, 2026-12-01):** against the official 2.4.3 binary, the `acp` group with the three
new `acp243` scenarios is **7 of 7 identical**: provider display names in the model options, skills among the
commands and attached to a `/notes` prompt, the title update, `/goal`'s own failure messages, the subagent's cost in the usage update, the child
link in `session/list`, and both `session/load` cases.

**2.4.3 push notifications (batch S8; debug build, 2026-12-01):** against the official 2.4.3 binary, the new
`push243` group is 2 of 2 identical (`push243_devices`, `push243_events_and_sessions`), the stored secret agreeing
with the key agreement on both; `api243` (6 of 6), `space243` (3 of 3), `loop_text_only`, `loop_read_tool`,
`session_crud` and `errors_validation` are identical with the watcher running. Sending is not compared side by side:
upstream would post to its relays, so the sealed messages, clears and relay answers are checked against upstream's
own tests instead (`oc-core/tests/push.rs`).

**2.4.3 experimental spaces (batch S7; debug build, 2026-12-01):** against the official 2.4.3 binary, the new
`space243` group is 3 of 3 identical (`space243_write_sync`, `space243_streams`, `space243_restart_and_reset`), and
with the event stream now carrying each stream's own space events, `api243` (6 of 6), `loop_text_only`,
`loop_read_tool`, `loop_reasoning`, `loop_inbox`, `session_crud`, `errors_validation` and `errors_auth` are identical.

**2.4.3 Code Mode surface and automations (batch S2; debug build, 2026-12-01):** against the official 2.4.3 binary,
103 scenarios (the `loop`, `tools227`, `tools22`, `permission`, `readonly`, `codemode230`, `codemode231`,
`session225`, `session243`, `automation`, `image`, `video`, `mcp241`, `artifact` and `mcpopt231` groups; the
differing ones rerun alone on top of S3): **96 identical**. The `execute` text and the catalog with `generate_image`
and `generate_video` now match everywhere, and so do S3's `freeform*`, `wire22_*`, `wire241_*` and
`providers231_reasoning_replay` (22 of 22). Scenario changes: the image and video tools are called through `execute`
(the video call names `vids/director`, since 2.4.3's catalog lists an OpenCode video model first),
`automation_checks` pauses the invalid-result automation once its run failed, and `automation_shell` waits for its
third command instead of racing it. Left: the shell job event order (`loop_shell_tool`, `tools227_shell`,
`tools22_repair_builtin`, `session225_tool_misses`), `loop_tool_error` and `readonly_fs` as before, and
`video_tool_generate`, which differs only in an ephemeral `session.tool.progress` the debug build publishes because
the call took over 100 ms (upstream's finished sooner and dropped it).

**2.4.3 MCP (batch S4; debug build, 2026-12-01, on top of S2):** against the official 2.4.3 binary, **21 of 21
identical**: the new `mcp243` group (3), `mcp227` (5), `auth230` (5), `mcp241` (3), `mcpopt231` (2) and `clientmcp231`
(3). A first run had `auth230_oauth_refresh_ahead` and `mcp227_oauth_refresh_rotation` differ only in the
`credential.create` response: both binaries list the stored row after the create, and ocd's connection had already
refreshed it by then (a race, not an OAuth difference; the token requests, bearers and final rows were the same), so
the scenarios now record only the created row's identity.

**2.4.3 TUI and CLI (batch S5; debug build, 2026-12-01):** against the official 2.4.3 binary, the new `cli243` group
is 2 of 2 identical (Bun's stack frames under the refused config are scrubbed; ocd prints the error without them),
`cli_run` and `cli_run_last_step` are identical, `cli_help` differs only in the known rename, version and `upgrade`
lines, and `cli_inventory` only in a free model the 2.4.3 catalog lists (S3).

**Run after porting 2.4.1's browser plugin (debug build, 2026-11-29):** the scenarios this port touches rerun against
the local v2.4.1 build: the nine it left (`browser_tools`, `browser_tool_errors`, `browser_disconnected`,
`browser_timeout`, and the `browser` skill's text in `readonly_server`, `plugin_inventory`, `plugin_effect`,
`plugin_live_changes`, `plugin_skill_files`) and the other `browser` scenarios are identical, and so are five new ones:
`browser_path_tabs`, `browser_wait`, `browser_not_attached`, `browser_denied` and `browser_child_grant`. The stand-in
desktop answers 2.4.1's file actions and waits, and the scrub masks the session hash in the export directory. With the
R12 run below, **295 of 314 identical** (`fcm231_all_flags` still left out); the 19 left are R12's list without the
browser item.

**Run after the 2.4.1 catch-up (batch R12; debug build, 2026-11-28):** 309 of the 310 scenarios against the local
v2.4.1 build (`fcm231_all_flags` left out: `experimental.all_flags` turns on 2.4.1's `machines`, which opens an iroh
endpoint, not plain HTTP): **281 of 309 identical**. The harness now masks the version `2.4.1`. The run (partly in three
parallel shards, every difference then rerun alone) found five differences that are fixed: the plugin lists lacked the
five flag-gated built-in plugins 2.4.1 adds (`opencode.home-memory`, `opencode.tool.machine`,
`opencode.tool.session-interrupt`, `opencode.tool.session-search`, `opencode.config.session-search`; about a dozen
scenarios), `plugin_copilot_auto` offered `patch` where 2.4.1's tool policy reads the session's selected `auto` model
and keeps `edit` and `write`, `wire22_output_headroom` asked 10 more output tokens because 2.4.1 counts the shell's name
in its registered description, `stop_shell_keeps_output` reported the stopped command's job `cancelled` where 2.4.1's
settles `completed` from the exit, and `subagent_stopped_child` gave the cancelled subagent's job update a location.
`local_discovery` and `freeform_models_dev_openai` now poll until the location's plugins answer, since 2.4.1's
handlers no longer wait for them. Left, 28:
- 2.4.1's desktop browser plugin changes, since ported (see the run above): `browser_tools`, `browser_tool_errors`, `browser_disconnected`,
  `browser_timeout`, and the `browser` skill's new text in `readonly_server`, `plugin_inventory`, `plugin_effect`,
  `plugin_live_changes` and `plugin_skill_files`;
- a foreground shell command's `experimental.job.updated` arriving before the step's `session.usage.updated`
  (2.4.1 publishes it after resuming the call): `loop_shell_tool`, `tools227_shell`, `tools22_repair_builtin`,
  `session225_tool_misses`, `session241_tool_repair`, `stop_long_run_compaction`;
- opt-in features ported only partly: `fcm231_tools`, `fcm231_env_flag`, `fcm231_slow_script` and
  `session241_structured_order` (full Code Mode), `console_artifacts` and `console_watches` (2.4.1's Console fixes);
- `errors_not_found`: the reference build serves its web UI for an unknown root path, the debug build has none;
- `run227_signal`: the SIGTERM after 1 s reaches the debug build before it prints that it waits for the background
  job;
- the known `cli_help`, `cli_inventory`, `stop_retry_exhausted`, `loop_tool_error` and `readonly_fs`.

**2.4.1 local agent CLI provider (batch R5; debug build, 2026-11-27):** against the opencode 2.4.1 binary, with the
`claude` group's stand-in. The new `claude241` group: **6 of 6 identical** (config folders with a logged-out model
folder, the default folder, rotation over two folders followed by a web search, a deleted session, renamed model IDs,
the web search provider). In the `claude` group 13 of 14 are identical; `claude_connect` differs only in its plugin
list (2.4.1's `opencode.home-memory`, `opencode.tool.machine`, `opencode.tool.session-interrupt`,
`opencode.tool.session-search` and `opencode.config.session-search`, other batches).

**2.4.1 video generation and the media tool renames (batch R6; debug build, 2026-11-27):** against the opencode 2.4.1
binary. The new `video` group (an xAI video model on the mock): **3 of 3 identical** (`video_http_generate`: the submit
body, typed errors, the polled job, the stored `blob_` blob and its download; `video_tool_generate`: the tool's
definition, the background job, the saved file and the `<background-result kind="video">` notice; `video_tool_off`).
The media tools (`generate_image`/`generate_video`) now match everywhere they differed before: the whole `automation`
group but `automation_shell` (whose `outside` automation fires later than the scenario reads it in ocd, a timing
difference), `mcpopt231_automation_event_fires`, all five `mcp227`, the three `clientmcp231`, `mcp241_list_mcp_events`
(`opencode_models` takes `type: "video"`), `loop_write_edit`, `loop_patch`, `loop_llm_request` and the other `loop_*`
are identical, as are `image_*` with the tool renamed (`image_idle_background` differs in plugin
`experimental.job.updated` deliveries, a later batch). `loop_shell_tool`, `loop_tool_error`, `session241_tool_repair` and
`session241_background_result` differ only in the order of concurrent events (a usage update against a job update, the
idle marker between two turns); `session241_structured_order` differs in the Code Mode instructions' hash (batch R2's
Code Mode surface). 2.4.1's generate routes no longer wait for the base location's plugins, so a server's first generate
request finds no configured models there; `boot_global` now boots that location (unrecorded) before the recorded calls,
which makes `image_http_*` and `tls230_*` identical again.

**2.4.1 MCP (R3; debug build, 2026-11-26, on top of the automation batch):** against the opencode 2.4.1 binary:
`mcp241_unset_protocol_negotiates_auto` (a modern, a legacy, an exiting, a silent and a pinned-legacy server:
statuses, spawn counts and wire methods) and `mcp241_event_watch_wire` (the event automation's rows, `events/*`
params and wire methods) identical. `mcp241_list_mcp_events` matches in the tool's definition, its place in the tool
list, the listing and the failure; what differs is `opencode_models`' `video` type. In the `automation` group
`automation_api`, `automation_api_unattended`, `automation_config_off`, `automation_folder_gone`, `automation_lease`
and `automation_shell` are identical, and `automation_fires`, `automation_subagent`, `automation_checks`,
`automation_command` and `automation_tools_direct` differ only in the media tools (`generate_image`/`generate_video`
against ocd's `experimental_image_generate`); `mcpopt231_automation_event_fires` likewise differs only there.
`mcpopt231_pool_shares_local_servers`, four of five `mcp227` and `clientmcp231_tickets_and_refusals` are identical;
`mcp227_slow_server_misses_the_first_step` differs in the media tools and in the slow server already being connected
when ocd's prompt ends (ocd's session start and prompt took about 2 s longer here, with or without the probe), and
the other `clientmcp231` diffs are the media tools.

**Opt-in full Code Mode (debug build, 2026-11-20):** the new `fcm231` group (5 scenarios) against the opencode 2.3.1
binary: **5 identical**. The tool definitions, system prompt and Code Mode catalog the model sees with the config key
and with `OPENCODE_FLAGS=full_codemode` (the pinned `shell`, `read`, `edit`, `write` and `patch` listings with their
annotated signatures, `websearch` in Code Mode, no `grep`, `glob` or `webfetch`), `all_flags` leaving the tools direct,
parallel `tools.shell` calls, read/write/edit through Code Mode, a `background` input dropped, the `path` global (and
none without the flag), a script backgrounded
after 10 s and by a session-wide background request (the receipt, the `codemode` job in `experimental.job.list`, the
`<codemode>` message and the step it wakes) match.

**2.4.1 catch-up, automations and the Code Mode surface (batch R2; debug build, 2026-11-26):** against the opencode
2.4.1 binary through the isolation guard. The `automation` group, rewritten for automations on by default (no
`OPENCODE_FLAGS`; `automation_config_alias` became `automation_config_off`, and the new `automation_shell`):
**4 of 11 identical** (`automation_api_unattended`, `_config_off`, `_folder_gone`, `_shell`), and the other 7 differ
only by later batches' tools: the code actions of `_checks` (refused programs, state, sends, pauses), the system prompt's Code Mode catalog (the `automation` namespace and its five
tools, `opencode.session.move` pinned, `opencode.session.rename`), `/automation`'s text, the direct
`automation_create` summaries and input errors, the shell action's `Exit code: N` outputs and the hidden/refused
automations all match. What still differs belongs to other batches: 2.4.1 always offers
`opencode.list_mcp_events` and checks an event trigger without `mcp_events` (batch R3: the catalog hash, `event.off`'s
`MCP server not found: ci`), and offers `generate_image`/`generate_video` (batch R6). The same holds for `loop_write_edit`,
`loop_patch`, `loop_llm_request`, `tools227_session_move` (`tools.opencode.session.move`), `codemode231_*` (plus batch
R10's import messages), `plugin_hooks`, `plugin_tool` and `api231_automation_routes` (plugin listing of later batches).
`fcm231_tools` (opt-in `full_codemode`) differs as expected: 2.4.1's Code Mode description overrides of `edit`/`patch`,
the pinned `websearch` and the model's tool policy applied to the catalog are not ported.

**Client-hosted MCP (debug build, 2026-11-20):** the new `clientmcp231` group (3 scenarios) against the opencode
2.3.1 binary through the isolation guard: **3 identical** (two runs). The handshake opencode sends the client, the
tool calls and their `_meta`, the stored parts, events and model requests, the stacking and fallback, and every
refusal and close code match. Probing the binary first showed that a ticket presented for another name, location or
PTY is not used up (2.3.1's `Cache.invalidateWhen`); ocd's PTY tickets were used up by any attempt and now behave the
same. Rerun with this change: `mcpopt231` and `api231` identical, `mcp227` 4 of 5 (`mcp227_slow_server_misses_the_first_step`
found the slow server already connected on a loaded machine, a timing difference of the debug build).

**OpenCode Console opt-in features (debug build, 2026-11-20):** the new `console231` group (5 scenarios) against the
opencode 2.3.1 binary with a local mock Console and a fake API key: **5 identical**. The watch tools, the catalog
namespace, a wake and the model request it resumes, the WebSocket lease reconnect, the long polls, the dormant cases,
the `console` artifact provider's requests (blobs compared sorted, since they upload concurrently; slug suffixes come
from the random artifact ID and are masked) and the `artifact.updated` notifications match. Two shell calls that
printed a pull request URL are watched by neither binary: 2.3.1's shell result reports `exitCode` where the watch reads
`exit` (the ported unit tests trigger the hook with `exit` like upstream's own). Code Mode's ephemeral tool progress is
left out of `console_watches`, where upstream sometimes sends none.

**Opt-in part rows (`experimental.part_rows`; debug build, 2026-11-20):** against the opencode 2.3.1 binary, the new
`partrows` group (5 scenarios, comparing the stored `session_message` and `session_part` rows down to each part's key
order) is **identical**, including `partrows_roundtrip`, where each binary reads, with the flag off and on, and
continues a database the other wrote. Groups `loop` and `session` rerun with
`PARITY_CONFIG_EXTRA='{"experimental": {"part_rows": true}}'` (30 scenarios): **28 identical**, the two left being the
known `loop_tool_error` and `loop_http_400` event-order races; with the flag off (`loop`, `session`, `media`, 34
scenarios) the same two differ and the rest are identical. Through the isolation guard, sessions written by each
binary with the flag on (two prompts with reasoning, a tool call and text: 8 part rows) export identically from both
binaries with the flag on and off, before and after the other binary continued them with the flag off and then on.

**Opt-in MCP features (debug build, 2026-11-20):** the new group `mcpopt231` against the opencode 2.3.1 binary,
through the isolation guard: **3 of 3 identical**. `mcpopt231_pool_shares_local_servers` (one process for both
Locations, the legacy server's single probe and three handshakes, the per-directory server, the status and catalog
events, the shared process outliving one Location's disconnect), `mcpopt231_watch_wakes_session` (the watch tool's
definition in the full request, its listing, the wake message and its ID, the stream cancelled after the first
event) and `mcpopt231_automation_event_fires` (the creation checks, the fired prompt quoting the event,
`event_position` as 2.3.1 writes it, the pause on a payload the schema refuses). The wake's message ID hashes the
session ID, so the normalizer masks `msg_mcp_<hash>` and the scenario checks the hash itself. A first run showed that 2.3.1's SDK fails a 2026-07-28
`tools/list` result without `ttlMs` and `cacheScope` (a Zod error dump as the status); the fake now sends them as
the SDK's server does. ocd does not check those fields (P3, left).

**2.3.1 catch-up, core tools and sessions (Q2; debug build, 2026-11-18):** against the opencode 2.3.1 binary,
groups `loop`, `permission`, `stop`, `tools22`, `tools227` and `shell225` plus `readonly_*` (57 scenarios): **53
identical**, among them `readonly_instructions` and `loop_llm_request` (the 2.3.1 `read`/`shell` descriptions and
schemas in the request), `loop_shell_tool`, `tools227_read`, `tools227_shell`, `stop_background_shell`,
`stop_shell_keeps_output` and every `permission_*`. Left: `loop_tool_error`, `loop_http_400` and
`stop_retry_exhausted`, the known races below, and `readonly_fs`, where both now index hidden files and only the
fuzzy ranking of two equally scored directories differs (`fs.find` approximates fff). With the tool texts in place,
`automation_tools_direct`, `claude_*` (13), `plugin_aisdk*`, `plugin_copilot*` and
`wire22_{chat_options,mcp_malformed_tools,output_headroom}` are identical too; `automation_command` differs only by an
ephemeral Code Mode tool-progress event and `subagent_report_running_work` only by the order of ephemeral usage events
(its durable reports, built from the outstanding-work snapshot, match).

**Session warming (debug build, 2026-11-20):** the new `warming231` group (4 scenarios) against the opencode 2.3.1
binary is **identical**: the same pings at the same points of each cycle with the same bodies, headers (a ping stays in
the trace of the request that scheduled it) and prompt-cache markers, the same usage on the session and no stored
messages. The first run differed only by the pings' trace IDs (ocd gave each ping a trace of its own).

**2.3.1 catch-up, automations (Q5; debug build, 2026-11-18):** the new `automation` group (10 scenarios, replacing
`schedule`) against the opencode 2.3.1 binary with `OPENCODE_FLAGS=automations`: **8 identical** (`automation_api`,
`_api_unattended`, `_config_alias`, `_folder_gone`, `_fires`, `_subagent`, `_checks`, `_lease`). `automation_command`
and `automation_tools_direct` sent the same automation tool calls, results, input errors and Code Mode catalog, and
differ only by the `read` and `shell` tool texts of another 2.3.1 batch.

**2.3.1 catch-up, providers and server (Q3; debug build, 2026-11-18):** against the opencode 2.3.1 binary, the new
`providers231` group (reasoning replay on OpenRouter and gateway routes, the ChatGPT token-sharing model list and
settings with an expired unrefreshable token, video models listed by type and their 422, a database locked by another
process) is **identical**, as are `errors_{not_found,validation,auth}` (the validation cases' 500s are now
`UnknownError` with a ref in both), `claude_{connect,logged_out,api_key_prices,missing_binary,exit_on_start}`, all of
`wire227` and `auth230`, and `wire22` except three scenarios. The new `claude_new_model_context` (a chat reporting a
model the catalog doesn't know runs one full check: four `claude` spawns and Sonnet at 1M in both) and the other
`claude_*`, `plugin_aisdk*`, `plugin_copilot*`, `wire22_{chat_options,mcp_malformed_tools,output_headroom}` differ
only by the `read`/`shell` tool texts of the core-tools batch (Q2), which also move `output_headroom`'s
`max_completion_tokens` by 4. Below the server, 512 replayed request bodies (`crates/oc-ai/tests/wire_2_3_1.rs`) and
the models.dev normalization (`catalog_models_dev_upstream.rs`, now on the 2.3.1 checkout, with a video model) match
2.3.1's own code under Bun.

**2.3.1 catch-up, foundation (Q0: migrations, API, flags, background compaction; debug build, 2026-11-18):** against
the opencode 2.3.1 binary (`up-dist-2.3.1`), groups `api225`, `api227`, `api230`, the new `api231`, `readonly`,
`errors`, `cli`, `compaction` and `schedule` (36 scenarios), then the scenarios a boot-event fix touched again:
**27 identical**, among them all of `api231` (config keys, automation routes with the flag off, video and blob
routes), `api225`, `api227`, `api230_config_keys`, `readonly_{server,vcs,vcs_none,debug}`, `errors_{not_found,auth}`,
`cli_run`, `cli_run_last_step`, `schedule_api`, `schedule_api_unattended` and `schedule_checks` (the schedule routes
are gone in both). Every location boot of 2.3.1 announces `artifact.updated` after `skill.updated` (the built-in
`opencode` provider plugin transforms the artifact providers); ocd does the same now. The rest differ only by later
batches or known causes: `compaction_background_{swap,off}` sent the same requests (background summary on by
default, off with `compaction.background: false`) and differed only by the Code Mode instruction digest, and are
identical once rebased on the 2.3.1 Code Mode batch (as are `api231`, `readonly_server`, `readonly_debug` and
`schedule_api`, rerun then);
`readonly_instructions` by the `read`/`shell` tool texts (Q2) and Code Mode's 500-character tool descriptions in the system prompt (Q1);
`readonly_fs` by hidden files in file search (Q2); `errors_validation` by readable 500 bodies (Q3);
`schedule_{fires,command,lease}` wait for a schedule that fires in neither and differed only by that boot event
(fixed; not rerun);
`schedule_tools_direct` by the automation tools 2.3.1 offers with `experimental.schedules: true` (Q5); `cli_help` and
`cli_inventory` as before (version, wording, the channel's database name). Databases: a 2.3.0 database with real
schedules (created through 2.3.0's API) migrates to the same schema and the same `automation` rows with ocd and with
2.3.1; 2.3.1 lists and resumes the automations ocd migrated, and each binary opens a fresh database of the other.

**Small 2.3.0 items (P7: tool result shapes, fork notice, hook metadata, provider fixes; debug build, 2026-11-17):**
groups `loop`, `stop`, `session`, `readonly` and `plugin` plus `subagent_report_running_work` against the local v2.3.0
build (`up-dist-2.3.0`): **58 of 62 identical**. `loop_shell_tool`, `loop_session_shell`, `stop_shell_keeps_output`,
`stop_long_run_compaction`, `stop_background_shell` and `subagent_report_running_work` now match (the `PID:` line,
`pid` metadata and structured output; `shell.created` with the `pid`; the shell's completion notice admitted without
a location), `readonly_server` lists `opencode.fork-notice`, and `session_fork` has the same fork notices once the
normalizer masks the fork ID inside `msg_fork_notice_<id>`. Left: `loop_tool_error`, `loop_http_400` and
`stop_retry_exhausted`, the scheduler and title races described below.

**Provider client certificates (debug build, 2026-11-17):** the new group `tls230` against the local v2.3.0 build
(`up-dist-2.3.0`): **6 of 6 identical** (`tls230_chat`, `tls230_bad_keys`, `tls230_key_formats`, `tls230_decisions`,
`tls230_aisdk`, `tls230_session`). The certificate reaches the server on chat, decision and AI SDK requests; every
unusable key fails with `FailedToOpenSocket: Was there a typo in the url or port?`, a refused handshake with
`EPROTO: The TLS handshake failed. Does the server speak TLS on this port?`, a redirect with Bun's `UnexpectedRedirect
fetching "…"` text, and each of them is retried as a transport error in sessions. P-521 keys were left out: Bun
presents them, ocd can't (COMPATIBILITY.md).

**Local model discovery, 2.3.0 (debug build, 2026-11-17):** the new `local` scenarios against the local v2.3.0 build:
**3 of 3 identical** (`local_decision`: the decision model in the lists and its System One request and answer without
a key; `local_saved_key`; `local_env_key`).

**Code Mode features of 2.3.0 (debug build, 2026-11-17):** the new group `codemode230` and the Code Mode scenarios
`tools227_codemode` and `tools22_repair_codemode_mcp` against the local v2.3.0 build (`up-dist-2.3.0`): 3 of 4
identical (`codemode230_search`, `codemode230_fetch_stream` with both bodies seen cancelled by the mock in both runs,
`tools227_codemode`). `tools22_repair_codemode_mcp` no longer differs by its result's JSON (compact now); it still
has one more `session.tool.progress` than upstream, a race with the 100 ms progress throttle: upstream's three
nested MCP calls finish in about 34 ms, before the trailing update is due, while the debug build's take about 80 ms
plus the program's teardown (measured in-program with `Date.now()`), so its trailing update fires first. The
throttle is the same as upstream's (`codemode/tool.ts` `record`/`publish`).

**ACP background shells, 2.3.1 (debug build, 2026-11-18):** the `acp` group with the new
`acp_background_shell_wakes_turn` against the 2.3.1 release (`up-dist-2.3.1`), through the isolation guard: **4 of 4
identical** (the woken turn's `slow shell reaction` arrives after the prompt's response in both, never before the
release file exists).

**Final 2.3.1 differences (debug build, 2026-11-18):** `hg_session` and `acp_background_shell_wakes_turn` against the
2.3.1 release, five runs each: identical in all. A Mercurial location now announces its branch right after
`skill.updated`, before `artifact.updated`, where 2.3.1's hg plugin first changes the Vcs State (a git location still
announces it after `model.updated`; `session_revert` identical). The fast background shell's prompt response differed
by its token counts (2.3.1 30/15, ocd 20/10): `usage` sums every step of the prompt's execution, and 2.3.1's shell
notice lands about 30 ms after the step that ran the shell, after the next step took its input, so it wakes a third
step, while ocd's lands within a few ms and the second step answers it. A build of the ACP batch shows 20/10 too, so
the scenario now records only the usage field names of that response. The neighbouring groups: `hg` 7 of 7, `acp` 4
of 4, `loop` 20 of 22 and `readonly` 5 of 6, the same three differences as the full run (`loop_tool_error` and
`loop_http_400` orderings, `readonly_fs`'s directory order).

**Code Mode features of 2.3.1 (debug build, 2026-11-18):** the new group `codemode231` and the Code Mode
scenarios `codemode230_*`, `tools227_codemode`, `session225_codemode_*` and `tools22_repair_codemode_mcp` against
the 2.3.1 release (`up-dist-2.3.1`): every Code Mode part, tool result, permission request and model request is
identical in all ten. Each still differs by one ephemeral `artifact.updated` event that 2.3.1 publishes when a
location loads (another batch's catch-up), which also renumbers the later event ids. Left out of the scenario:
`search.name`, which the source names `searchCall` (as ocd does) but the minified release build names `R`.

**Subagent lifecycle (debug build, 2026-11-17):** the new `subagent` group and the `acp` group against the local
v2.3.0 build (`up-dist-2.3.0`), both through the isolation guard: **8 of 9 identical**. `acp` 3 of 3 (the root's answer
to the subagent's report is now streamed after the prompt's response, like 2.3.0) and `subagent` 5 of 6:
`subagent_report_per_idle`, `subagent_direct_child`, `subagent_stopped_child`, `subagent_restart_child_in_flight` and
`subagent_run_waits_for_report` identical. `subagent_report_running_work` has the same reports (the first tagged
`state="running"` with the still-running shell listed, the second after the shell's notice), job lists and requests;
its diff is only the background shell's `PID:` line and `pid` metadata (2.3.0's shell result shape, another batch)
and the order of two racing `session.usage.updated` events. In the `goal`, `compaction`, `tools22`, `run227` and
`loop` groups, run before the step-lifecycle batch landed, every difference was `firstToken`/`session.step.first-token`,
the shell `PID:` line, Code Mode's compact JSON or the fork notice (other batches); nothing from subagents.

**MCP OAuth and pasted provider sign-in (debug build, 2026-11-17):** groups `mcp227` and the new `auth230` against
the local v2.3.0 build (`up-dist-2.3.0`): `auth230` **5 of 5 identical** (refresh ahead of expiry, issuer mismatch,
insufficient scope, the localhost redirect, the provider pastes) and `mcp227` 4 of 5 identical, the logins now saving
`metadata.discovery` as upstream's do; `mcp227_slow_server_misses_the_first_step` differs only by `time.firstToken`
and `session.step.first-token` (P3). `mcp227_oauth_refresh_unavailable` now records the status after the
`credential.switched` reconnect settles: before it, upstream sometimes still showed the refused attempt's message.
In one run of four, upstream's `auth230_oauth_refresh_ahead` listed the login unrefreshed (`old`/`ref-1`) half a
second after connecting with the refreshed token; the scenario now waits 1.5 s.

**Freeform tool input (debug build, 2026-11-17):** the new group `freeform230` against the local v2.3.0 build
(`up-dist-2.3.0`), with `api230` now comparing the listed models' `capabilities`: `api230_config_keys` identical; in
the four `freeform230` scenarios every freeform part is identical (the custom `execute` and `patch` definitions with
the grammar text, the custom calls and their stored parts, the files the patch wrote, the replayed
`custom_tool_call`/`custom_tool_call_output` items, which tools go out custom per listed format, the Chat custom
tools, and `/api/model`'s `freeform` capabilities). They differ only by two 2.3.0 changes of other batches:
`time.firstToken` on assistant messages (P3) and the `subagent` tool's schema and description (P2).

**2.3.0 catch-up, API/config batch (debug build, 2026-11-17):** against an opencode 2.3.0 binary
(`up-dist-2.3.0`), groups `api227`, `readonly`, `errors`, `cli` and the new `api230` (20 scenarios): 15 identical
(`api230_config_keys`, `api227_config_keys`, `api227_{download_headers,cross_site,stranded_session_input,
legacy_credentials_fresh}`, `readonly_{fs,vcs,vcs_none,debug}`, `errors_*`, `cli_run`, `cli_run_last_step`);
`cli_help` and `cli_inventory` differ as before (version, wording, the channel's database name). The other three
differ only by what later 2.3.0 batches port: `time.firstToken` on assistant messages (`api227_session_generate`,
`readonly_instructions`: step lifecycle), the `subagent` and `execute` tool texts (`readonly_instructions`: subagent
lifecycle, Code Mode) and the `opencode.fork-notice` plugin in `plugin.list` (`readonly_server`: fork notice; the
`opencode.tools.mcp-events` id is listed now). `debug config --standalone` with valid and malformed `tls` and
`freeform` keys prints the same document and the same diagnostics.

**Local model discovery (debug build, 2026-11-13):** the new group `local` against the local v2.2.7 build: **5 of 5
identical** (`local_discovery`, `local_api_key`, `local_chat`, `local_outage`, `local_config_reload`). The first runs
differed only in the `*.updated` counts: upstream's plugins start inside the boot batch, so an inventory found at once
is part of the boot's notifications (ocd's boot now waits up to 250 ms for the first round), and each reload's
`integration.updated` compares with the list at that moment (ocd publishes a reload's notifications before the plugin
goes on). With the harness's new global `opencode.jsonc` (the three providers at a dead port), the groups `readonly`,
`cli`, `session`, `permission`, `form`, `api225` and `api227` (35 scenarios) keep their status: 33 identical, plus the
known `cli_help` and `cli_inventory`. Their outputs change the same way on both sides: the config document is listed,
LM Studio's models.dev provider and models become available and `ollama`/`vllm` integrations appear.

**ACP background following (debug build, 2026-11-13):** the new `acp` group (`acp_child_after_turn`,
`acp_child_outlives_cancel`, `acp_child_close_stops`) against the local v2.2.7 build, both through the isolation
guard: **3 of 3 identical**. After the prompt response both send the child's updates (and its permission request)
until it completes, nothing of the root's answer to the report, and nothing after `session/close`.
`plugin_skill_files` is identical too: like 2.2.7, the files a third-party plugin passes to `add(skill, files)` are
dropped (only the Console plugin attaches files, which ocd now keeps through the plugin transform and serves from
the `skill` and `read` tools).

**Run after the 2.3.2 catch-up (debug build, 2026-11-22):** all 288 scenarios against the local v2.3.2 build:
**282 of 288 identical**. The full run showed nine more until the harness masked the port's new version `2.3.2`
like the earlier ones (the built-in report skill and the User-Agent carry it); `subagent_run_waits_for_report` then
differed once in three reruns, by when the `waiting for 1 background job` line prints relative to the next step,
a timing race. Left: the six known `cli_help`, `cli_inventory`, `stop_retry_exhausted`, `loop_http_400`,
`loop_tool_error` and `readonly_fs`.

**Run with full Code Mode, client-hosted MCP and image previews (debug build, 2026-11-21):** all 288 scenarios against the
local v2.3.1 build: **282 of 288 identical** (the full run, then `tools227_codemode`, `tools227_session_move`,
`hg_changes`, `hg_nested` and `subagent_run_waits_for_report`, which raced while another build loaded the machine,
identical in 3 of 3 reruns). Left: the six known `cli_help`, `cli_inventory`, `stop_retry_exhausted`, `loop_http_400`,
`loop_tool_error` and `readonly_fs`.

**Run with the opt-in features of 2.2.6–2.3.1 (debug build, 2026-11-20):** all 280 scenarios against the local v2.3.1
build after the MCP pooling, MCP Events and automation event triggers, part-row writer, session warming and Console
watches/artifacts batches: 274 identical; the six left are the known `cli_help`, `cli_inventory`,
`stop_retry_exhausted`, `loop_tool_error` and `readonly_fs`, plus `partrows_loop`, whose two parallel tools included a
`glob` of two files that rg lists in directory order (upstream's glob does not sort); the part-row scenarios now glob a
single file and were identical in 4 of 4 reruns (`loop_http_400`, a known race, matched in this run).

**Final run against 2.3.1 (debug build, 2026-11-18):** all 263 scenarios against the local v2.3.1 build, ocd
reporting 2.3.1: **257 of 263 identical** (the full run, then `hg_session` and `acp_background_shell_wakes_turn`
rerun after their fixes, identical in 5 of 5 runs each). Left: `cli_help`, `cli_inventory`, `stop_retry_exhausted`,
`loop_http_400` and `loop_tool_error` as before, and `readonly_fs` (two directories with the same fuzzy score come
back in a different order; both binaries index hidden files).

**Final run against 2.3.0 (debug build, 2026-11-17):** all 246 scenarios against the local v2.3.0 build, ocd
reporting 2.3.0: **241 of 246 identical**. Left: `cli_help` (the intended renames), `cli_inventory` (the upstream
build's database file name), `stop_retry_exhausted` and `loop_http_400` (upstream races) and `loop_tool_error`
(Effect's scheduler), the same five as against 2.2.7. The normalizer now masks 2.3.x versions and the shell PID
inside `run --format json` lines.

**Process daemon 0.6.0 (2026-11-18):** the harness installs the 0.6.0 `opencode-pty` from an opencode checkout at
`<cache>/opencode/bin/opencode-pty/0.6.0-3a781ac5ff8bc189/` for every scenario, where upstream 2.3.1 puts its embedded
copy, so both binaries run terminals (and, since the 2.3.1 catch-up, shell commands) in the same daemon without a
download. `session225_terminal_rename_and_delete` is identical against the 2.3.1 build. Since 2026-12-12 the
harness takes the binary from any `$OCD_SCRATCH/src/opencode-*` checkout with its dependencies installed (2.3.1 and
later all pin 0.6.0; the bytes are checked against the directory's hash) and warns when there is none: with only
2.4.x checkouts left it had found nothing, ocd could not download the daemon through the dead proxy, ran shell
commands without it and answered the handoff with `handoff: null`, so both `daemon231` scenarios differed.
Since 2.6.4 (S15) it installs 0.6.1 at `<cache>/opencode/bin/opencode-pty/0.6.1-601fc891dd061e87/`, from the 2.6.4
checkout, the version ocd pins.

**Shell commands in the process daemon (2.3.1 catch-up, debug build, 2026-11-18):** against the 2.3.1 build, with
both binaries running shell commands in their daemons: `loop_shell_tool`, every `stop_*` scenario but
`stop_retry_exhausted` (its known timing difference), `shell225_bash_permissions`, `shell225_powershell_permissions`,
`tools227_shell`, `subagent_report_running_work`, `run227_background`, `session225_restart_recovery` and the new
`daemon231` group are identical. `daemon231_restart_foreground_shell` replaces a server through the handoff while a
foreground shell call runs (the next service settles the call as moved to the background, resumes the session, and
the command's notice wakes it again); `daemon231_restart_background_shell` does the same with a background job. The
foreground command sleeps 12 s because ocd's server takes longer to stop (it waits up to 2 s for open requests).
`shell225_bash_permissions` also showed that ocd announced `permission.asked` before registering the request, so an
immediate reply could get a 404; the request is now registered first, as upstream does.

**Run after closing the 2.2.7 gaps (debug build, 2026-11-15):** all 216 scenarios against a fresh local v2.2.7
build: **211 of 216 identical**, including the new `acp` (3), `local` (5) and `plugin_skill_files` scenarios. Left:
the same five as the final run below (`cli_help`, `cli_inventory`, `stop_retry_exhausted`, `loop_http_400`,
`loop_tool_error`). The harness now gives ocd an empty web UI by itself, and `session225_terminal_rename_and_delete`
finds the 0.4.0 terminal daemon in any 2.2.x checkout.

**Final run against 2.2.7 (debug build, 2026-11-11):** all 207 scenarios against the local v2.2.7 build, `hg` 7.2.4
on `PATH`, the scripted stand-in for the Claude Agent provider: **202 of 207 identical**. Left: `cli_help`,
`cli_inventory`, `stop_retry_exhausted` and `loop_http_400` as before (in 10 extra upstream runs of `loop_http_400`,
2 had ocd's order), `loop_tool_error` (Effect's fiber scheduler yields after 2,048 operations, so upstream settles
instantly failing tool calls in the middle of a read; ocd keeps the 2.2.5-era order). The first
full run found the per-drain trace roots, the browser plugin's state machine, `session.moved` sent once, the
destination's boot events after a tool move, `project.updated` for a missing directory, the 416 headers, and
`run227_signal` exiting 1 under load (a stopped `run` kept its event stream open and could strand a cancelled job's
notice); all fixed. `tools227_session_move` once showed an extra `tool.progress` event in five runs (timing).

**Run with the opt-in features of 2.2.x (debug build, 2026-11-09):** all 177 scenarios against the local v2.2.5
build: **173 of 177 identical**, including every `schedule` (7), `image` (11), `artifact` (6) and `media` (4) scenario.
Left: `cli_help`, `cli_inventory`, `stop_retry_exhausted`, and `loop_http_400` (the title rename vs failed step race,
on both sides).

**Final run against 2.2.5 (debug build, 2026-11-09):** all 149 scenarios against the local v2.2.5 build, `hg`
7.2.4 on `PATH`, the scripted stand-in for the Claude Agent provider: **145 of 149 identical**. Left: `cli_help`,
`cli_inventory`, `stop_retry_exhausted` as before, and `tools22_repair_builtin`, which was identical in three reruns
(two files created in the same millisecond sort by modification time either way). The first full run found the
credential-change notifications, the plugin restart order, Copilot's per-location model sync, invalid browser
results' decode errors and the MCP tool list after a server closes; all fixed. Two upstream races are recorded
robustly: Copilot sometimes syncs its models a third time, and `mcp.*` events race the failed step's usage event.

**Run after the tool input repair and the plugin reload fix (debug build, 2026-11-01):** all 121 scenarios
against the local v2.2.2 build, `hg` 7.2.4 on `PATH`: **118 of 121 identical**. Left: `cli_help`, `cli_inventory` and
`stop_retry_exhausted`. New: `tools22_repair_builtin`, `tools22_repair_disabled`, `tools22_repair_codemode_mcp`,
`tools22_repair_direct_mcp`, `plugin_tool_repair` and `plugin_live_changes` (eight successive live `plugins`
changes); `browser_location_end` again changes the config twice on one server. `loop_http_400` and
`cli_run_last_step` were identical in this run; both stay timing-sensitive.

**Run after Mercurial, `--wizard` and the browser attachment (debug build, 2026-11-01):** all 115 scenarios
against the local v2.2.2 build, `hg` 7.2.4 on `PATH`: **110 of 115 identical**, including all 7 `hg` and 10
`browser` scenarios. Left: `cli_help`, `cli_inventory` and `stop_retry_exhausted` as before, `loop_http_400` (the
title rename vs failed step race, on both sides) and `cli_run_last_step`, where ocd's 150 ms hold for `run`'s last
burst missed the final step header once in five reruns on a busy machine. The CLI timestamp mask no longer matches
digits inside IDs (a message ID whose hex part was all digits was masked as a timestamp).

**Final run against 2.2.2 (debug build, 2026-10-30):** all 98 scenarios against the local v2.2.2 build, both
binaries through the isolation guard (which now also fences off the network), ocd pointed at an empty web UI
archive: **95 of 98 identical**. The 3 left are `cli_help` (intended wording), `cli_inventory` (the upstream build's
`opencode-detached.db` path) and `stop_retry_exhausted` (upstream's extra ephemeral `project.updated`). The first
run after the seven port batches found five more differences, all fixed: the built-in `browser` skill and its deny
rules, events of location-free session routes carrying a location, the MCP startup order, an extra
`skill.updated` after a failing plugin transform, and the prompt estimate behind the output limit. `loop_http_400`
(the title rename vs failed step race) was identical in this run; it still flips between runs on both sides.

**Final run (debug build, 2026-10-28, after the parallel tool, ACP and prompt fixes):** all 74 scenarios (`loop_parallel_settle` added) against the local v2.1.4 build, both binaries through the isolation guard, ocd pointed at an empty web UI archive: **69 of 74 identical**. `loop_tool_error` is identical now; the 5 left are `loop_http_400` (title rename vs failed step race), `cli_help` (intended wording), `cli_inventory` (`debug paths`/`debug agents`), `plugin_copilot_unsynced` (network error wording; in this run upstream also timed out once waiting for idle) and `stop_retry_exhausted` (the extra ephemeral `project.updated`).

**Parallel tool calls (2026-10-28):** upstream forks each tool execution as a fiber that first runs when the provider loop yields to the event loop, so every `tool.called` (and, for a response read at once, `step.streamed`) is published before any tool starts; ocd now defers its executions the same way (`oc-core/src/step.rs`, `start_tools`). Results settle in completion order in both, which is a timing race (upstream shuffles reads between runs too), so the harness sorts consecutive `tool.success`/`tool.failed` events by call ID (`record_events(race_sort=...)`) in `loop_parallel_tools`, `loop_tool_error` and the new `loop_parallel_settle` (unknown tool + read in one step, identical 15/15).

**Release-candidate run (debug build, 2026-10-28):** all 73 scenarios (the new `cli_run_last_step` included) against the local v2.1.4 build, both binaries through the isolation guard, ocd pointed at an empty web UI archive: **67 of 73 identical**. `cli_run` and `cli_run_last_step` are identical since `run` skips the last burst of events like upstream (below), and the WebSocket group stays identical with the new proxy-aware client. The 6 left are the two races, the intended help wording, `debug paths`/`debug agents`, the extra ephemeral `project.updated` and the network error wording listed below.

**Todo list run (batch 8a, debug build, 2026-10-27):** all 72 scenarios (the new group `todo` included) against the same local v2.1.4 build, both binaries through the isolation guard, ocd pointed at an empty web UI archive: **65 of 72 identical**. `todo_loop`, `todo_off`, `todo_permission` and the four plugin-listing scenarios (`readonly_server`, `plugin_inventory`, `plugin_effect`, `plugin_rpc_storage`, which differed only by `opencode.tool.todo`) are identical; the 7 left are the races, the intended help wording, `run`'s last step, `debug paths`/`debug agents` and the network error wording listed below.

**2.1.4 release run (batch 7, debug build, 2026-10-27):** all 69 scenarios against the local v2.1.4 build, both
binaries started through the isolation guard. **55 of 69 identical** in the full run; two diffs were real and are
fixed (#50, #51), and `errors_not_found` differed only because the upstream build has no web UI while ocd embeds
one (identical with ocd pointed at an empty web UI archive, `OCD_WEB_UI`). After the fixes, **57 of 69 identical**
(reruns of the differing scenarios). The 12 left:

| scenario | cause |
|---|---|
| ~~readonly_server, plugin_inventory, plugin_effect, plugin_rpc_storage~~ | ~~2.1.4 lists the built-in plugin `opencode.tool.todo`, which ocd did not have~~; identical since batch 8a |
| ~~loop_tool_error~~, loop_http_400 | ~~unknown-tool failure vs `step.streamed`~~: not a race but upstream's fork scheduling, fixed 2026-10-28 (tool executions start only when the provider loop waits); title rename vs failed step (race), both runs |
| stop_retry_exhausted | the known extra ephemeral `project.updated` at the end of upstream's run (timing) |
| cli_help | by design: ocd's root and `upgrade` descriptions, `upgrade --yes`, the version |
| ~~cli_run~~, cli_inventory | ~~`run` output for the last step of a run (below)~~ identical since 2026-10-28; `debug paths` db name (channel), `debug agents` (upstream laziness race) |
| plugin_copilot_unsynced | network error wording: Bun's `ECONNREFUSED: Unable to connect. …` vs reqwest's message for the same refused proxy connection (by design, see "Error texts" in the README) |

`run` and the last step: upstream's `run` prints the `> agent · model` header and, with `--format json`, the
`step_start`/`text`/`step_finish` events only for steps whose live events reach its event stream before
`session.wait` answers. Upstream's server writes the event stream only while its runner waits for I/O, so the events
published after the runner's last wait (a step that fails at once, the last step of a fast provider) arrive after
`wait` and `run` prints that step from the projected messages instead (no header, no `step_start`/`step_finish`).
Fixed on 2026-10-28: ocd's `run` holds each live event for 150 ms and treats the held ones as arriving after `wait`
when the execution ends meanwhile (`crates/ocd/src/run.rs`, `Shared::consume`); scenario `cli_run_last_step`.

The CLI help, completions and parse errors of every `cli.json` golden case (help of every command, completion
scripts, ~70 parse errors) were also compared directly against the 2.1.4 binary: identical apart from the version
and the program name.

Run-ending paths (debug build, 2026-10-13): group `stop` 6 of 6 identical after the fixes #37-#38
(`stop_finish_reasons`, `stop_anthropic_finish`, `stop_stall_timeouts`, `stop_retry_exhausted`,
`stop_long_run_compaction`, `stop_background_shell`; `stop_retry_exhausted` once differed by an ephemeral
`project.updated`); group `loop` 18 of 21 identical, the three diffs being the known `loop_parallel_tools`,
`loop_tool_error` and `loop_http_400` ordering races. The new `loop_error_after_text` and `loop_location_reload_ask`
differ on the pre-fix binary (text dropped and a full retry instead of a continuation; the run interrupted as a
"declined" tool call).

Copilot + Responses WebSocket combined (debug build, 2026-10-13): groups websocket + plugin + loop in one run,
**33 of 34 identical** (`ws_*` 4 of 4, `plugin_copilot` and `plugin_copilot_unsynced` identical); the one diff is
the known `loop_tool_error` race. The mock now serves both batches' Responses scenarios with one event generator
(`created_at`/`model` in the response objects, which the AI SDK's Responses parser requires; separate title IDs).

GitHub Copilot (debug build, 2026-10-13): `plugin_copilot` and `plugin_copilot_unsynced` identical; groups plugin
(11 of 11) and loop (18 of 19, the known `loop_tool_error` race) show no new diffs. Also compared by hand per
route (gpt-5.4 `/responses`, grok without advertised endpoints `/responses`, gemini and gpt-5-mini
`/chat/completions`, claude native `/v1/messages`, claude unsynced `/chat/completions`): identical catalogs and
request bodies; on the AI SDK routes even header name case and order match (both send through Bun's `fetch`).

Responses WebSocket (debug build, 2026-10-13): group `websocket` **4 of 4 identical** (`ws_session`,
`ws_interrupt`, `ws_fallback`, `ws_plugin_hooks`): the same upgrades, the same frames (content and key order;
continuation frames with `previous_response_id`, full frames after a rejection or on a new socket), the same
closes, HTTP fallbacks and session events. Groups loop + plugin + websocket in one run: 30 of 32 identical; the two diffs
are the known `loop_tool_error` race and a `loop_http_400` title-rename vs failed-step race (identical in reruns;
the pre-change binary shows the same race in 2 of 4 runs).

AI SDK bridge (debug build, 2026-10-13): `plugin_aisdk` and `plugin_aisdk_hooks` identical (repeated runs);
upstream runs the fixture package in-process, ocd in its Bun sidecar. Both scenarios create the session with a
title: on the AI SDK route the step starts before the provider request (upstream `streamLanguage` emits
`step-start` first), so the mock's title hold cannot order title and first step, and the order is a race (see
"Inherent races"). By hand (network): `@ai-sdk/deepseek` under a provider id other than `deepseek` (so it is not
rewritten to a native package) installs `@ai-sdk/deepseek@ai-v6` (2.0.72) into the same cache layout in both
binaries and answers `ocd run` identically against the mock; `ocd run` with the fixture package prints the same
as upstream.

Remaining-items pass (debug build, 2026-10-13): `loop_llm_request`, `readonly_instructions` and the new
`loop_trace_headers`, `plugin_http_hooks` and `plugin_vcs_worktree` are identical; see "Fixed" #24-#32 for what
changed. Groups loop + readonly + plugin: 31 of 32 identical, the remaining diff being the known `loop_tool_error`
race; `plugin_hooks` once differed because upstream's own `glob` call failed (`ripgrep execution failed` on the
upstream side) and was identical in two reruns.

Regression run after the plugin integration (debug build, 2026-10-13, groups loop + session + plugin): 29 of 31
identical; the two diffs are the known `loop_tool_error` race and `loop_llm_request` tracing headers below.

Plugin group (debug build, 2026-10-13): **5 of 5 identical** (`plugin_inventory`, `plugin_tool`,
`plugin_hooks`, `plugin_effect`, `plugin_rpc_storage`), repeated runs stable except one
`plugin_hooks` diff seen once in seven runs and not reproduced (a timing race between hook events
and the step). Fixed on the way: plugin tool progress carried a location (upstream publishes it
from plugin code, outside the location scope), the inventory did not reflect a plugin disabled by
a failing transform, and the refresh events after that failure (`command.updated`,
`skill.updated`, `plugin.updated`) were missing because ocd only rebuilt domains lazily (it now
rebuilds every plugin-transformed domain once after a location's first activation).

Final full run (debug build, 2026-10-13): **38 of 45 scenarios identical**. The 7 remaining diffs are all
classified below; none is an unexplained behavioral difference.

| scenario | status | cause |
|---|---|---|
| loop_parallel_tools | diff | ripgrep walk order (race, changes between runs) |
| loop_tool_error | diff | unknown-tool failure vs `step.streamed` ordering (race) |
| loop_llm_request, readonly_instructions | identical since #24 | were: upstream's `b3`/`traceparent` tracing headers |
| cli_help | diff | by design: description/upgrade wording, version |
| cli_inventory | diff | `debug paths` db file name (channel), `debug agents` (upstream laziness race) |
| everything else (38) | identical | |

`cargo test -p oc-schema -p oc-server -p oc-tools -p oc-ai -p oc-backend -p oc-core` is green (47 result lines,
0 failures).

## Differences

### Fixed

| # | difference | upstream reference | fix |
|---|---|---|---|
| 1 | Numbers serialized as `0.0` (e.g. `cost`) instead of JS `0` | `JSON.stringify` number formatting | `oc-server/src/support.rs` `JsFormatter`/`js_number_string` (ECMAScript `Number::toString`) used for every JSON response, error body, SSE frame and PTY JSON message; unit tests for integral, small/large exponent, `-0`, NaN |
| 2 | `/api/experimental/session/stats` 500 (reported by the CLI agent) | protocol/src/groups/session.ts `session.stats` | not reproducible any more: every query the CLI sends (`from`/`to`/`timezone`/`tools` in all three modes, `--json`, `--all`) answers like upstream in `session_messages` and `cli_inventory`. A `NaN` range (unparsable `from`/`to`) now answers upstream's 500 (empty body) instead of a 400 |
| 3 | No `*.updated` notifications when a location boots | core/src/state.ts `batch`/`notify`, core/src/plugin.ts `activate` | `oc-backend/src/locations.rs` publishes `integration/provider/model/agent/command/skill/websearch/reference/plugin.updated` (and `vcs.branch.updated` for git repos, core/src/vcs.ts `refresh`) with the location |
| 4 | `project.updated` from location activation had no location | core/src/location-lifecycle.ts:32, core/src/bus.ts `publish` | `Locations::activate` takes the location |
| 5 | `project.updated` came later than upstream after `session.create` | core/src/session.ts `create` | `oc-backend/src/sessions.rs` boots the session's location right after creating it |
| 6 | `session.deleted`, `session.inbox.cancelled`, `session.inbox.delivery.changed` carried a location | routes without location middleware (protocol/src/groups/session.ts `session.remove`, `session.inbox.cancel`, `session.inbox.update`) | `oc-core/src/bus.rs` publishes them without location |
| 7 | "Always" permission replies were not saved (asked again) | core/src/permission.ts `reply`, `savedRules` | `PermissionContext::saved/save` take the session ID instead of a thread-local; regression test `oc-core/tests/permission_always.rs` |
| 8 | Validation errors used serde wording (`missing field ...`), accepted bad IDs (`id: "nope"`), rejected nothing upstream rejects | effect@4 `SchemaParser`/`SchemaIssue.makeFormatterDefault`, `SchemaAST.getCandidateIndex` | new `oc-server/src/validate.rs`: Effect-style check of every JSON body against the operation's request schema in the embedded openapi.json (missing keys, identifiers, union candidate selection, `string \| null`, brand prefixes, numeric/length checks, tuple `prefixItems`), `Expected a valid JSON body`, `Expected object`; query/params messages (`Expected an integer`, `a value greater than 0`, `"asc" \| "desc"`, `Vcs.Mode`, `a string starting with "ses"`) in `router.rs` + codegen (`query_enum` expected text, `query_pos_int`); unit tests with upstream's exact strings; `oc-backend` `forms_flow` test updated to upstream's empty-form answer |
| 9 | Relative `directory` (session list) / `location.directory` (session create) succeeded | upstream fails with a defect (500, empty body); `AbsolutePath` has no check | emulated in `oc-server/src/handlers.rs` and `oc-backend/src/sessions.rs` |
| 10 | Shell tool description lacked `Commands run on Linux using bash.` | core/src/tool/plugin/shell.ts `description(ShellSelect.name(compatibleShell))` | `oc-core/src/runner.rs` passes the compatible shell |
| 11 | Missing system part about `tools.opencode.session_move` | core/src/tool/plugin/opencode.ts:96 (context/compaction/generate hooks) | `oc-core/src/prompt.rs` `SESSION_MOVE_GUIDANCE` |
| 12 | Model request `User-Agent: opencode/<version>` | core/src/app.ts `useragent` = `opencode/<channel>/<version>/<name>` | `oc-core/src/runner.rs` |
| 13 | `fs.read` content type from `mime_guess` (`.rs` → `text/x-rust`) | util/src/fs-util.ts `mimeType` = npm `mime-types@3.0.2` | generated `oc-tools/src/mime_db.rs` (1239 extensions) + exact `lookup` algorithm (`extname("x." + path)`), used by `oc-tools` and `oc-backend` |
| 14 | New config/Markdown agents had no default permissions; no `browser` deny | core/src/agent.ts `editor.update` → `Info.default`; plugin-browser/src/connection.ts:27 | `oc-core/src/location.rs` `agents()` |
| 15 | OpenCode Zen provider absent without credentials | core/src/plugin/provider/opencode.ts:329-354 | `oc-ai` catalog plugin `OpencodeZen` (public key, paid models disabled) wired in `oc-core/src/models.rs` |
| 16 | `model.default` ignored the configured `model` | core/src/config/plugin/provider.ts:99 | `oc-core/src/models.rs` passes it to `ConfigProviders::with_default_model` |
| 17 | `localeCompare` approximation sorted punctuation by code point (`aiand` before `ai-router`) | V8/ICU root collation | `oc-schema/src/collate.rs` (DUCET punctuation order, accents, case), used by oc-ai, oc-core and oc-tools |
| 18 | `plugin.list` was empty | core/src/plugin/internal.ts (`pre`, provider/websearch plugins, `post`) | `oc-backend` reports the 88 built-in plugins as active |
| 19 | `azure-cognitive-services` / `google-vertex-anthropic` listed as integrations | core/src/plugin/models-dev.ts `snapshots` filter | `oc-ai` `models_dev::integrations` |
| 20 | Calls to known tools that were not offered (e.g. `patch` for non-GPT models) executed | core/src/tool.ts:275 | `oc-core/src/runner.rs` passes the advertised set to `Snapshot::execute` |
| 21 | `shell.created`/`shell.exited` had no location and `shell.created` included `pid` | core/src/shell.ts:424 publishes the pre-spawn `info` from a location service | `oc-core/src/services.rs` |
| 22 | Interrupt before any provider output left no step; the aborted request was retried | session/runner/step.ts (`pendingStartSnapshot` forked; `llmFailure` only for `AIError`) | `oc-core/src/step.rs` drives the start snapshot eagerly and ignores the abort error of an interrupted stream |
| 23 | Provider integration methods (key labels/forms, env names, removed key method for github-copilot, OAuth methods) and the exa/firecrawl/parallel/tavily/tinyfish integrations were missing; the oc-ai OAuth flows were never registered | core/src/plugin/provider/*.ts, core/src/plugin/websearch/*.ts, core/src/plugin/models-dev.ts | new `oc-core/src/integrations.rs` (registrations replayed after models.dev on every catalog build, in plugin order; the 10 oc-ai OAuth flows registered once; ChatGPT plugin storage in the `plugin:<hex id>:` kv namespace) wired from `oc-core/src/models.rs`; all 229 non-config integrations now match upstream in content and order; unit tests for copilot/openai/bedrock/exa method JSON |
| 24 | Outgoing requests lacked the `b3`/`traceparent` headers of Effect's traced HTTP client | effect 4.0.1 `HttpClient.make` (`http.client <METHOD>` span, `HttpTraceContext.toHeaders`), native tracer IDs (`Hex.random`) | measured on the upstream binary: one random 32-hex trace ID per **process** (shared by every execution, session and location; an incoming `traceparent` is not adopted), a fresh 16-hex span ID and a fresh 16-hex parent span ID per request (retries included), always sampled: `b3: <trace>-<span>-1-<parent>`, `traceparent: 00-<trace>-<span>-01`. New `oc-util/src/trace.rs`; set after the request hooks in `oc-ai` `transport::execute_with` (all model requests: steps, titles, compaction, generate) and on the other Effect-HttpClient requests (`webfetch`, web search providers incl. the MCP-based one, models.dev, remote skills, well-known manifests, ripgrep download, the Azure resource listing); not on upstream's plain-`fetch` requests (OAuth flow helpers, MCP transports). Scenario `loop_trace_headers`; `oc-ai/tests/http_hooks.rs` |
| 25 | Title requests had none of the session headers (`x-opencode-session-id`, `User-Agent`, `x-opencode-project`, ...) nor the prompt cache key | session/model-request.ts `prepare` (titles go through it too) | `Engine::session_http` shared by step/compaction/generate/title requests (`oc-core/src/runner.rs`, `title.rs`) |
| 26 | `session.http.request` / `session.http.response` plugin hooks were not run | session/model-request.ts:337-366, ai/src/route/executor.ts `executeOnce` | `oc-ai` `HttpHook` (per call, `Client::stream_with`/`generate_with`): the request hook sees the prepared request (`content-length` included, before trace headers), the response hook sees status, empty `statusText`, headers and the body (read in full; only when a plugin registered `http.response`), then the status check runs on the hook's response; hook failures are transport errors. `oc-core/src/plugin_request.rs` `http_hooks` builds it from the plugins (`{sessionID, agent, model, kind, request[, response]}`) for primary, compaction, generate and title requests. Scenario `plugin_http_hooks`; `oc-ai/tests/http_hooks.rs` |
| 27 | Hook events carried `model: {providerID, modelID}` | `Model.Ref` = `{id, providerID, variant?}` | `plugin_request.rs` `model_json` (all `session.*` hooks) |
| 28 | No VCS provider / worktree strategy registry: plugin `vcs` and `worktree` transforms had no effect | core/src/vcs.ts, core/src/worktree/strategies.ts, core/src/worktree.ts, core/src/plugin/host.ts:475-532 | new `oc-core/src/vcs.rs` (`Registry`, `Provider`, `Vcs` with upstream's `protect`/`review` fallbacks and the 10 MB budget) and a strategy registry in `oc-core/src/worktree.rs` (`Strategies`, `Strategy`; create uses the selected strategy, remove the stored one, refresh asks every strategy newest first; `Worktree strategy <id> failed to <op>: ...`, `Worktree strategy unavailable: ...`, `Worktree directory unavailable: ...`); `Plugins::vcs` / `Plugins::worktree_strategies` run the transforms with the built-ins as `rs:vcs.git.*` / `rs:worktree.git.*` handles (plugins can wrap them); the backend's `vcs.*` and `worktree.*` endpoints and the worktree tools use them (strategies from the project's canonical location). `WorktreeError.data.forceRequired` is now `null` when unset, like upstream. Scenario `plugin_vcs_worktree`; `oc-backend/tests/plugins.rs` `vcs_and_worktree_transforms`; `vcs.rs` unit tests |
| 29 | ChatGPT token sharing read the saved client id from the selected `openai` credential row | core/src/plugin/provider/chatgpt.ts:218-237 | `oc-ai` `active_connection_client_id`: `Integration.connection.active("openai")` (stored credentials, then env-var connections) → `resolve` (expiring tokens refreshed; a failure means none) → `metadata.clientID` of a `chatgpt-token-sharing` OAuth value that passes `decodeMetadata`; `SavedClientId` is async. Test `credentials_integration.rs` `chatgpt_saved_client_id_follows_the_active_connection` |
| 30 | Azure `azure-cli` connect form never listed resources | core/src/plugin/provider/azure.ts:374-408 | `oc-core/src/integrations.rs` `list_azure_resources` (signed-in `azureProfile.json` under `$AZURE_CONFIG_DIR` or `<home>/.azure`, BOM stripped; management token from `az account get-access-token`; Azure Resource Graph query with `$top: 1000`; options `{value, label, description: "<group> · <location>"}` for names matching the resource pattern), started once per location in the background like upstream; the form then offers the resources (`custom: true`) or says none were found. `configuredResource` now treats an empty `AZURE_RESOURCE_NAME` as winning (`??`). Test `oc-core/tests/azure_resources.rs` with a fake `az` on `PATH` and a local Resource Graph mock |
| 31 | Plugin-registered integrations and web search providers were process-wide; the "always" re-check of other pending permission requests skipped the `permission.evaluate` hook and dropped their metadata/source | core/src/integration.ts and core/src/websearch.ts are location nodes; core/src/permission.ts `reply` | `Models` keeps one `Integrations` registry per location (credentials stay global; OAuth implementations, the ChatGPT client lookup and the Azure listing per registry; dropped on location close); backend integration endpoints and the plugin `integration.connection.*` API use the location's registry. `Plugins` keeps one web search service per location forked from the built-ins (plugin providers, plugin `default.set` selection, config selection, cooldowns, random affinity per location; built-ins a plugin re-registers keep their executor through `rs:websearch.<id>`); the tool resolves it through `ToolHost::websearch`. `Permissions::reply` is async and re-evaluates through `evaluate_hooked` with the stored request. Tests: `oc-backend/tests/plugins.rs` (second location sees neither the plugin's integration nor its provider), `permission.rs` unit test `always_recheck_runs_the_evaluate_hook` |
| 32 | A location's plugins could load twice when the runner and the backend booted it at the same time (a fixture plugin's `boots` counter read 2) | core/src/plugin.ts (one activation per location) | `Plugins::ensure` claims the configuration before spawning the load |
| 33 | `aisdk:` packages (AI SDK providers without a native implementation) failed with `Unsupported package`; plugin `aisdk.*` hooks were inert | core/src/aisdk.ts, core/src/model-resolver.ts `loadAISDK`, core/src/plugin/provider/{dynamic,sdk-factory,cohere,perplexity,vercel,gitlab,sap-ai-core}.ts, core/src/plugin/host.ts:157 | AI SDK bridge: oc-ai `src/aisdk.rs` (route, `callOptions` lowering, stream-part raising, `llmError` from error shapes), oc-plugin `src/aisdk.rs` + `host/src/aisdk.ts` (sidecar: package install/import, internal and plugin `aisdk` hooks, `prepareOptions` fetch with timeouts/extra body/HTTP hooks, `doStream`), oc-core `src/aisdk.rs` (`LocationBridge`) and `Models::resolve_model` (eager load at resolution, `ModelInitializationError` phase `init`). Scenarios `plugin_aisdk`, `plugin_aisdk_hooks`; `oc-plugin/tests/aisdk.rs`, `oc-backend/tests/aisdk.rs` |
| 34 | GitHub Copilot models kept models.dev's packages (native OpenAI/Anthropic/OpenAI-compatible routes at api.githubcopilot.com, without Copilot headers); the plugin's `/models` sync, `sdk`/`language` hooks, `session.model.request` / `session.title` / `session.http.request` hooks and the `gpt-5-chat-latest` model transform were missing | core/src/plugin/provider/github-copilot.ts:159-345, core/src/github-copilot/ | oc-ai `catalog/copilot.rs` (live-model decoding, `derive`/`build`, the provider/model transforms) and `js_date.rs` (`Date.parse` incl. the legacy format, for release dates from model versions; 106k-string differential test against Bun); oc-core `copilot.rs` (per-location loaded state: initial load when the location's catalog is first built, reload on `credential.switched`; interaction headers, utility title, native-route HTTP hook, which also routes every Copilot request through the HTTP middleware as upstream); sidecar `host/src/aisdk.ts` internal plugin `opencode.provider.github.copilot` with upstream's in-tree provider (`core/src/github-copilot`) bundled from the checkout. Also: the sidecar's `ctx.app.name` is now `cli` (was `opencode`; upstream's server passes the CLI's name), a `session.title` hook `result` is used verbatim (was: its first non-empty line), and a switched session model keeps `variant: "default"` in the step's model ref. Scenarios `plugin_copilot`, `plugin_copilot_unsynced`; `oc-backend/tests/copilot.rs` |
| 35 | No Responses WebSocket transport: every model streamed over HTTP SSE | ai/src/protocols/open-responses-channel.ts, open-responses-continuation.ts, openai-responses.ts `channelTransport`, providers/{azure,xai}.ts, route/transport/websocket*.ts; core/src/session/model-transport.ts, session/model-request.ts:367-391, session/runner/llm.ts, plugin/provider/{openai,xai,azure}.ts | oc-ai `route/websocket.rs` (channel exchange types, tokio-tungstenite connector, close codes as Bun reports them) and `protocols/open_responses_channel.rs` (`response.create` message, base and continuation drivers, rejections); the `channel` of the openai/azure/xai Responses routes; `Client::stream_opts` (`StreamOptions.web_socket`; the HTTP fallback keeps the `session.http.*` hook and trace headers, the handshake has neither); catalog plugin `ResponsesWebSockets` (`transport: "websocket"` default for openai, xai and capable azure providers). oc-core `model_transport.rs` (`SessionModelTransport`: one socket per session, reuse, rotation on handshake change or age, checkpoint staged on completion and committed after the route stream ends, close after error frames, poison on dropped/incomplete exchanges, HTTP pinning after a failed connect, a 1009 rejection or 5 lost exchanges, 15 s connect and 30 min / `chunkTimeout` idle limits); the runner binds it for primary steps of `transport: "websocket"` models with the `experimental.ws.*` plugin hooks (`plugin_request.rs` `ws_hooks`) and closes it on session remove/move, location close and server shutdown (normal closure). Group `websocket`; `oc-core/tests/model_transport.rs`, unit tests in oc-ai |
| 36 | Step events of a session created with a model but no variant lacked `variant: "default"` | core/src/model-resolver.ts `resolveModel` (`...(variant === undefined ? {} : { variant })`) | `oc-core/src/models.rs` `resolve_for_session` keeps the requested variant (`"default"` included) in the model ref, the same change as in #34 (seen in `ws_fallback`) |
| 37 | An error frame read together with earlier frames (text, then `finish_reason: network_error`/unknown, or an Anthropic `error` event) dropped the earlier frames' events: no text was recorded and the step was retried from scratch instead of continued; the error body was the re-serialized event instead of the wire text | ai/src/route/client.ts (per-frame `Stream.mapEffect`, `frameError`) | `oc-ai/src/client.rs` `StreamDriver::push_events`/`finish_events` yield every event decoded before the failure, then the failure; a body equal to the re-serialized frame is replaced by the frame text. Scenario `loop_error_after_text`; tests in `oc-ai/tests/openai_chat.rs`, `anthropic_messages.rs` |
| 38 | A location shut down (`location.reload`, `debug.location.evict`, `vcs.init`) while a permission ask or question was pending ended the run as a user decline (`execution.interrupted`, reason `shutdown`) | session/runner/step.ts:211-219, 278-279 (`isLocationClosed`), llm.ts:75-78 (`Reloaded`) | `oc-core` `Location::is_closed` (set by `Engine::close_location`), passed to the step; the run continues on a fresh load. Scenario `loop_location_reload_ask`; `oc-core/tests/stops.rs` |
| 39 | A panicking tool task read as an interrupted step (the run ended silently, reason `shutdown`); a panicking drain left the session active forever with no terminal event | step.ts `classifyToolExits` (a dying tool fiber fails its call), execution.ts `terminal` (a dying drain → `execution.failed`) | `oc-core/src/step.rs` (panic → tool defect, the call fails with the message, the run continues), `coordinator.rs` (`catch_unwind` → failed execution). `oc-core/tests/stops.rs`, `tests/coordinator.rs` |
| 40 | An interrupt during a retry wait (up to 15 min with `Retry-After`) took effect only after the wait | retry.ts `wait` (an interrupted `Effect.sleep`) | `oc-core/src/retry.rs` `wait` selects on the cancellation; no synthetic continue notice after an interrupted wait. `oc-core/tests/stops.rs` |
| 41 | TUI: an escape sequence split across terminal reads (mouse motion, focus, kitty key reports; common over SSH) became an Esc press plus typed text, so two of them within 5 s interrupted the running session and put `[<35;10;10M` into the prompt | OpenTUI `StdinParser` holds a lone ESC 20 ms (`DEFAULT_TIMEOUT_MS`) | `oc-tui/src/app/escape.rs` `JoinEscapes` (20 ms window, reassembled sequences decoded or dropped) around crossterm's `EventStream` in both modes; unit tests there; reproduced with `tui_capture.py` (ESC, 5 ms, rest) |
| 42 | A plugin hook call that lost its sidecar (crash mid-call) failed the caller, e.g. a step's `session.context` hook ended the run with `Plugin host is not running: exited` (upstream runs plugins in-process, so this cannot happen there) | plugin/src/promise/adapter.ts (hooks in-process) | `oc-plugin/src/host.rs` `trigger_hook` treats a closed sidecar like one that is not running (hook skipped, warning logged); `oc-plugin/tests/sidecar.rs` `hook_is_skipped_when_the_sidecar_dies_during_the_call` |
| 43 | A ChatGPT sign-in changed nothing but the credential: Codex requests went to api.openai.com without `originator`/`chatgpt-account-id`, every OpenAI model stayed listed with its price, token sharing used the WebSocket route and native compaction, and provider `openai` requests carried `max_output_tokens` | core/src/plugin/provider/openai.ts, chatgpt.ts, openai-context-caps.ts (v2.1.4) | oc-ai `catalog/openai.rs` (`ChatGpt`, `OpenAi`, `OpenAiContextCaps` catalog plugins keyed on the active connection's `SignIn`; credential-metadata migration helpers), oc-core `openai.rs` (per-location loaded sign-in), `models.rs` (load on catalog build and on active-connection change, the `chatgpt-browser` → `chatgpt-token-sharing` move), `plugin_request.rs` (output limit, `session.model.request` base URL and headers, token-sharing retry stop; `has_retry_hook` for the runner). Checked against the 2.1.4 build with fake credentials: catalog listings and mock-received requests identical. `oc-ai/tests/catalog_openai.rs`, `oc-core/tests/openai_sign_in.rs` |
| 44 | `opencode.prompt.verbosity` was listed but did nothing: OpenAI Responses requests lacked `text.verbosity: "low"` | core/src/plugin/verbosity.ts | oc-core `verbosity.rs` (`defaults_to_low`), applied in `plugin_request.rs` `shape` from the location's latest catalog (`Plugins::catalog`) on step, compaction, generate and title requests. Unit test ported from `verbosity.test.ts`; `oc-core/tests/openai_sign_in.rs` |
| 45 | Config `policies` did nothing: `provider.use`, `integration.use` (MCP servers, skills) and `tool.use` statements were parsed but never applied | core/src/config/plugin/policy.ts, managed-policy.ts (v2.1.4) | oc-core `policy.rs` (catalog plugin after the config providers, `Plugins::mcp_servers`/`skills` filters, `permission.evaluate` deny with "Blocked by configuration policy" in `app.rs`), oc-config `policy.rs` reading top-level `policies`. Checked against the 2.1.4 build (batch 4): provider list, MCP list and a denied shell call identical |
| 46 | Config documents went into the agent fold twice, so top-level and agent `permissions` were appended twice to every agent | core/src/config/plugin/agent.ts | oc-core `location.rs` `agents_from` folds `agent_documents(entries)` only; agent list identical to 2.1.4 |
| 47 | `shell.exited` carried `"exit": null` for a command without an exit code (killed, timed out) | core/src/shell.ts `Exited` | oc-core `services.rs` omits `exit` when absent |
| 48 | Plugin tool failures were always `tool.execution`; upstream takes the session error from the `Tool.Error` cause (`unknown` for a thrown Error, `permission.rejected` for a rejected `ctx.permission.assert`) | core/src/session/to-session-error.ts, plugin/src/promise/adapter.ts (v2.1.4) | oc-plugin host `location.ts` `sessionCause` sent as `data.cause`, oc-core `plugins.rs` `with_cause` |
| 50 | A session without its own model failed with `Model unavailable: <config model>` when the configured model was not in the catalog (2.1.4's models.dev snapshot dropped `github-copilot/gpt-5.4`); upstream falls back to the first available text model | core/src/model.ts `Model.default`, model-resolver.ts `resolve` (v2.1.4) | oc-core `models.rs` `resolve_for_session` takes the configured model only when the catalog has it enabled with a package, else `Catalog::select(None)` |
| 51 | A Responses WebSocket dropped without a close frame reported the body `Connection ended`; 2.1.4 (Bun 1.4.4) reports an empty close reason | ai/src/route/transport/websocket.ts `onClose` (`body: event.reason`) | oc-ai `route/websocket.rs` sends an empty reason for 1006 |
| 49 | `project.list`/`project.update` did not boot the request's location, so `GET /api/project` neither resolved nor (2.1) unarchived the caller's project first | protocol/src/api.ts `ProjectGroup.middleware(locationMiddleware)` | `oc-backend` `project_list`/`project_update` call `locations.get` first. Checked against the 2.1.4 build (batch 5) |

### By design (not fixed)

| difference | reason |
|---|---|
| The GitHub Copilot plugin's own HTTP calls (the `/models` sync, the utility title) are sent by ocd's Rust HTTP client: lowercase header names, `accept-encoding: gzip,br`, no `Connection: keep-alive` (upstream: Bun's `fetch`); the first catalog build of a location waits for the initial model sync (at most 5 s), where upstream syncs in the background after activation and then reloads the providers (core/src/plugin/provider/github-copilot.ts:172-251) | same URLs, header values and bodies; the model requests go through Bun in both (AI SDK routes) or the native routes as for every provider |
| `--version`, report-skill diagnostics, User-Agent channel/version | local build `0.0.0-detached-…`/channel `detached` (before: `0.0.0-v2-…`/`v2`) vs port 2.1.4/`latest`; masked |
| `debug paths` db `opencode-detached.db` (before: `opencode-v2.db`) vs `opencode.db`; service config file name | derived from the channel of the local build |
| Web UI | until 2.4.1 the local upstream build was made with `--skip-web-ui` (404 for web pages), so the harness pointed ocd at an empty web UI directory; since 2.4.5 both serve the same release's app (ocd built with `scripts/build-web-ui.sh`), and the harness leaves `OCD_WEB_UI` alone |
| Program name `ocd`: help `DESCRIPTION` reads `ocd command line interface` (upstream `OpenCode command line interface`), completion function names | rename; masked where it is just the name |
| `upgrade` help: ocd's description ("Upgrade ocd to the latest GitHub release, or to the given version"), the `--method` description ("Ignored: ocd installs only from its GitHub releases") and the extra `--yes, -y` flag | ocd upgrades from its own GitHub releases, not through upstream's install methods |
| `pair --yes` parses but has nothing to accept | ocd has no OpenTunnel, so `pair --remote` stops before upstream's consent prompt |
| `POST /api/debug/heap-dump` writes a V8 heap snapshot upstream; ocd answers `500 UnknownError` ("Failed to write heap snapshot: ocd has no JavaScript heap, …"), after the same `400` for a relative directory | no JavaScript heap in ocd |
| Upstream 500s on bad input reproduced on purpose (relative directories, `NaN` stats range) | deterministic upstream behavior kept |
| `/openapi.json` component schemas: a binary builds its document at runtime (2.4.3: 575 schemas, some names hashed or suffixed `_1`); ocd serves the published `packages/protocol/openapi.json` (561). The 195 operations are the same | the published document is what clients are generated from |

### Inherent races and upstream quirks (not fixed, worked around in the harness)

| behavior | upstream reference |
|---|---|
| Title rename vs first step: commit order depends on which LLM call finishes first | core/src/session/runner/llm.ts:174 forks `title.generate` |
| Until 2.4.3, on the AI SDK route the step started before the provider request went out (since 2.4.5 it starts with the first streamed event, like the other routes), so title vs first step is a race even with the mock's title hold (ocd's title round trip through the sidecar is slower than upstream's in-process call); the `plugin_aisdk*` scenarios use titled sessions | core/src/aisdk.ts `streamLanguage` (`stepStart` first) |
| Location services are built lazily and filled by asynchronously activated plugins: the first `agent.list` of a location answers `[]` (so `ocd debug agents` prints agents where upstream prints `[]`), early permission asks evaluate to `deny`, the plan plugin misses an agent switch right after boot, config agents/commands/skills appear only after the config plugins' debounced reload | core/src/state.ts, core/src/plugin.ts `activate`, core/src/config/plugin/agent.ts reload |
| First `vcs.get` of a location answers `{"branch": {}}` while the forked refresh runs | core/src/vcs.ts `refresh` via `State.reconcile` |
| `location.reload` boots the replacement location's plugins asynchronously; an evict right after it cancels that (no boot notifications) | core/src/location-service-map.ts `reload` |
| `glob`/`grep` result order is ripgrep's parallel walk order (both binaries run `rg` with the same arguments; order changes between runs) | core/src/ripgrep.ts |
| An unknown-tool failure and `session.step.streamed` race (concurrent tool fibers vs stream end) | session/runner/step.ts |
| An HTTP 400 on the first step and the forked title rename can commit in either order (`loop_http_400`, occasionally) | core/src/session/runner/llm.ts:174 |
| `b3`/`traceparent` header values are random (one trace ID per session drain and the process's own outside one, fresh span IDs per request except a compaction's requests, which share one) | Effect's native tracer; normalized by the harness, see #24 |
| `run` without `-m` used to pick OpenCode Zen's free model in both (network) | caused by the harness passing the parent's `PWD`, which both binaries prefer over the working directory; the harness now sets `PWD` to the project (2026-10-25) |
| Plugins activate asynchronously after a location boots: an early `plugin.list` (e.g. `ocd plugin list` against a fresh standalone server) shows only built-ins in both binaries; the plugin scenarios wait for `plugin.updated` and settle the lists | core/src/plugin/supervisor.ts |

### Remaining

`plugin add` was compared by hand (network): same output and npm cache layout
(`opencode-models-discovery@1.10.0`).

| difference | upstream reference | note |
|---|---|---|
| Session creation boots the location synchronously, so the nine boot notifications follow `project.updated` immediately; upstream publishes them ~0.5 s later | core/src/plugin.ts `activate` (async) | timing only; same events, same order |
| `session.http.response` reads the response body in full before the hook runs (upstream hands the hook a streaming `Response`); bodies are passed as UTF-8 text | session/model-request.ts:355 | only when a plugin registered `http.response`; the hook sees the same text |
| No Mercurial VCS provider: an hg repository has no built-in provider (vcs endpoints answer empty, `vcs.init?provider=hg` answers 503) | core/src/plugin/vcs/hg.ts | the registry is ready for it (`oc-core/src/vcs.rs` `Registry::native`) |
| Before a location's first VCS refresh, `vcs.get` reads the info from the provider; upstream answers `{branch:{}}` until its refresh (about 1.5 to 2 s after the first request). After that both answer the cached info, refreshed when `HEAD` (hg: `.hg/branch`) changes, and announce `filesystem.changed` and `vcs.branch.updated` the same way | core/src/vcs.ts `info`, filesystem/location-watcher.ts | timing only; checked side by side with checkout, commit, detach and re-checkout |
| AI SDK packages upstream bundles in its binary (`@ai-sdk/cohere`, `@ai-sdk/perplexity`, `@ai-sdk/vercel`, `gitlab-ai-provider`) are installed from npm on first use, at upstream's pinned versions | core/package.json, core/src/plugin/provider/{cohere,perplexity,vercel,gitlab}.ts | first use needs the registry |
| An AI SDK package install failure reads `Failed to install <spec>: <bun output>` in the initialization detail (upstream: the npm/arborist error message) | util/src/npm.ts `InstallFailedError` | ocd installs with `bun add` |
| Third-party packages for upstream's own runtime (exporting `model(modelID, settings)` for `@opencode/ai`, loaded by `Provider.loadPackage` from npm) are not supported: `Provider package <x> is not installed` | core/src/provider.ts `loadPackage` | AI SDK packages (`aisdk:`) are |
| The worktree tools use the strategies of the project's canonical location only when that location is already loaded (the HTTP endpoints boot it first) | core/src/worktree.ts `load` | the tool path falls back to the git strategy |

## CLI-crate differences (for the CLI owner; `crates/ocd` was not edited)

Everything else in `cli_help` (root, 17 subcommands, 29 nested subcommands, unknown flag, bash completions),
`cli_run` (`run` default and `--format json` with a tool call, `run` without a message) and `cli_inventory`
(`models`, `stats` three ways, `session list`, `debug config`, `mcp list`, `plugin list`, `auth list`,
`service status/get`) is identical after masking the program name.

| command | upstream | ocd | classification |
|---|---|---|---|
| `--help` / `-h` DESCRIPTION | `OpenCode command line interface` | `ocd command line interface` | upstream prints the literal product name regardless of the binary name; by design if the port wants its own name, otherwise use the literal |
| `upgrade --help` and the root SUBCOMMANDS line | `Upgrade OpenCode to the latest or a specific version` | `Show how to upgrade opencode (it is built from source)` | by design |
| `--version` | `opencode v0.0.0-detached-…` | `opencode v2.1.4` | build version |
| `--completions bash` | `_opencode…` identifiers | `_ocd…` identifiers | by design (derived from the program name; masked) |
| `debug paths` | `db …/opencode-detached.db` | `db …/opencode.db` | channel (`detached` local build vs `latest`) |
| `debug agents` | `[]` | the agent list | upstream race: the first `agent.list` of a fresh standalone server answers `[]` (lazy Agent state); ocd's answer is the intended one |

## Safety notes

All runs use isolated `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `HOME` and
`OPENCODE_TEST_HOME` under the scratchpad; servers bind `--port 0`; the background service is disabled in the
isolated config (`service.json` and `service-<channel>.json` for `v2`, `local`, `detached`, `latest`, `dev` and `beta`,
with `{"disabled": true}`) and
server-backed CLI commands also get `--standalone`. The real `~/.local/share/opencode` is never touched. Both
binaries run the local model discovery plugins by default, which ask `127.0.0.1:1234`, `:11434` and `:8000`; the
isolated global config therefore has an `opencode.jsonc` (a file no scenario writes) setting the `baseURL` of
`lmstudio`, `ollama` and `vllm` to the dead port `127.0.0.1:9`, and the `local` scenarios configure their own mock
servers on top. (The configured providers are `enabled`, so every scenario's provider, model and integration lists now
include LM Studio's models.dev models and `ollama`/`vllm` entries, the same on both sides.)

Machines (S15) are not compared side by side. Upstream's home side opens an iroh endpoint, which reaches public
relays over UDP, as soon as `machines` is on, so neither upstream's binary, its code nor its tests are run with the
flag on, and ocd is run with it on only by its own Rust tests. Machines were checked against upstream's source, its
tests (ported as Rust tests) and its pinned fixtures: `noise-xx-vectors.json` and `link-v1-transcript.json`
reproduce byte for byte, and the driver's messages match `machine-v3.json`. Every worker in those tests is a
stand-in written in Rust that speaks the link protocol on 127.0.0.1; no public host, model provider or local model
server is reached. The harness enforces this: a scenario config that sets `experimental.all_flags` gets an explicit
`machines: false` (a per-flag setting wins over `all_flags` in both binaries), and a config with `machines: true` or
an `OPENCODE_FLAGS` naming `all` or `machines` without `-machines` is refused (`no_machines` and `no_machine_flags`
in `scripts/parity/harness.py`).

The environment layer, the `cd` and `machine` tools and the machine instructions (S15, second part) were checked the
same way: against upstream's source (`file-access.ts`, `environment/`, `shell.ts`, `shell/capture.ts`,
`session/instructions.ts`, `session/cwd-instructions.ts`, `instructions/builtins.ts`, `machine/instructions.ts`,
`tool/plugin/cd.ts`, `tool/plugin/machine.ts`, `server/src/handlers/shell.ts`) and its tests, ported as Rust tests.
The `cd` and `machine` tool schemas were generated with upstream's own `tool/runtime.ts` from the same Schema structs.
`crates/oc-backend/tests/machine_tools.rs` drives the mock provider against a stand-in worker on 127.0.0.1: the file
tools, the shell, `cd`, copy and move, and `/api/shell` on `gpu:` paths.
