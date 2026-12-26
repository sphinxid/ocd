# ocd

**ocd is [opencode](https://github.com/anomalyco/opencode) v2, the terminal AI coding agent, rewritten in Rust.**
It has the same CLI, TUI, HTTP API, config files and data folders, and it starts faster and uses far less memory.

- **Drop-in:** it reads your `opencode.json`, `.opencode/`, `~/.config/opencode`, sessions, credentials, plugins
  and `OPENCODE_*` variables. Only the program is renamed: the binary is `ocd` and the logo reads `opencode-d`.
- **Up to date:** it tracks opencode **2.6.4** (tag `v2.6.4`, commit `a448ad5`) and is compared against it side by
  side ([how](docs/COMPATIBILITY.md#how-it-is-compared)).
- **One self-contained binary:** TUI, server and web UI. It upgrades itself from its own releases with `ocd upgrade`.

> [!WARNING]
> ocd uses the **same data folder as opencode**: your real sessions and credentials, with the v2 database
> migrations applied. To try it without touching them, use the [sandbox](docs/USAGE.md#try-it-safely).

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/sphinxid/ocd/main/scripts/install.sh | bash
```

No curl? Use `wget -qO- https://raw.githubusercontent.com/sphinxid/ocd/main/scripts/install.sh | bash`.

The script installs the latest release for your system as `~/.local/bin/ocd` (no root needed), checks it against
the release checksums and adds `~/.local/bin` to your `PATH` if it isn't there. Run it again to update; if ocd was
already installed, it also restarts the background service.

| Platform | Supported |
|---|---|
| Linux x86_64 and ARM64 | glibc 2.17 or newer: RHEL/CentOS 7+, Ubuntu 14.04+, Debian 8+ (not Alpine/musl) |
| macOS | Apple silicon |
| Windows x86_64 | Download the `.zip` from [Releases](https://github.com/sphinxid/ocd/releases) |

Installer options, manual installs and upgrading: **[docs/INSTALL.md](docs/INSTALL.md)**.

## Quick start

```sh
ocd auth login                            # sign in to a provider (or use /connect in the TUI)
ocd                                       # open the TUI in the current project
ocd run "explain this repo" -m provider/model
ocd serve                                 # HTTP API and web UI in the foreground
ocd upgrade                               # install the latest release
ocd --help
```

The TUI starts a background server that keeps running after you quit, like upstream's, so later runs connect
instantly. Manage it with `ocd service status|stop|restart`, or run `ocd --standalone` to skip it. More in
**[docs/USAGE.md](docs/USAGE.md)**.

## Speed and size

Linux x86_64, the official opencode 2.6.4 release binary and the ocd v0.6.1 release binary, the same mock model and
isolated folders; medians of 9 runs (5 server starts), measured 2026-12-24:

| Measure | opencode 2.6.4 | ocd v0.6.1 |
|---|---:|---:|
| `run` with one tool call | 1.94 s | **0.62 s** |
| Server ready after start | 481 ms | **145 ms** |
| Idle server memory | 137 MB | **35 MB** |
| Peak memory during `run` | 324 MB | **233 MB** |
| Binary size (web UI included) | 270 MB | **121 MB** |

## Compatibility at a glance

| Status | Areas |
|---|---|
| ✅ **Same as upstream** | Sessions and history, the agent loop, permissions, built-in tools, Code Mode, agents/commands/skills, config and policies, all chat providers and sign-in methods (API keys, OAuth, ChatGPT, GitHub Copilot (Auto tiers included), the Google AI Ultra plan, Azure, AWS and Google cloud credentials, the Claude Agent provider, identities), gateways (LiteLLM, Kong and model discovery), speech and transcription, MCP servers (MCP skills included), server plugins and AI SDK packages, the editor integration (ACP), the full TUI (Markdown math and Mermaid diagrams included) and `ocd mini`, web UI (2.6's Rune Web), HTTP API (217 endpoints, context usage and video jobs included), `/goal`, session warming, background compaction, background service, push notifications for the mobile apps, git and worktrees, Mercurial, the desktop browser attachment, `--wizard`, v1 history import, and the opt-in features of 2.4.3 to 2.6.4 (full Code Mode with resume after a restart, the Code Mode REPL, Code Mode agents, subagent join, artifacts, home memory, MCP Apps, Portkey, Bifrost and others; 2.6.7 removed environment secrets, idle compaction and Code Mode's `wait`, and so has ocd) |
| 🟡 **Small differences** | Plugins run in a Bun helper that is downloaded on first use; a few error texts; code-block colours in `ocd mini`; Code Mode scripts resume after a restart by replay rather than from a snapshot, so a few more are reported interrupted |
| ⛔ **Not yet** | TUI plugins, the voice endpoints, machines beyond HTTP and WebSocket (iroh, peer links), the TUI's inline images and video (`rich_media`), a few other experimental features |
| ✨ **Different on purpose** | A working status line in the TUI, `ocd upgrade` from ocd's own releases, `ocd --version` shows ocd's own version |

569 of 596 side-by-side scenarios produce identical output against opencode 2.6.4; the others differ by the renames,
timing, event order, event numbering after a planned restart, a Code Mode `llm()` call that is never awaited, the
order of equal fuzzy search matches and the random push notification key. Details: **[docs/COMPATIBILITY.md](docs/COMPATIBILITY.md)**.

CI runs the whole test suite on macOS, Windows and Linux ARM on every push to main; the side-by-side comparison with
upstream runs on Linux x86_64.

## Build from source

```sh
git clone https://github.com/sphinxid/ocd.git && cd ocd
cargo build --release -p ocd          # needs Rust 1.88+ and a C compiler
./target/release/ocd --version        # ocd v0.6.1+1a2b3c4 (opencode 2.6.4)
```

Web UI, version stamping, tests and releases: **[docs/BUILDING.md](docs/BUILDING.md)**.

## Documentation

| Guide | What's in it |
|---|---|
| [Install and upgrade](docs/INSTALL.md) | Installer options, release files, manual install, `ocd upgrade` and update checks |
| [Using ocd](docs/USAGE.md) | Commands, the background service, sandbox, environment variables, certificates, troubleshooting |
| [Compatibility](docs/COMPATIBILITY.md) | What matches upstream, what differs and what's missing, and how it's compared |
| [Building and contributing](docs/BUILDING.md) | Building, web UI, testing, releases, repository layout |
| [Parity results](docs/PARITY.md) | The side-by-side comparison with upstream, scenario by scenario |
| [Porting rules](docs/PORTING.md) and [state](docs/STATE.md) | How the port is done, and where it stands |

## License

MIT, see [LICENSE](LICENSE). ocd is a derivative of opencode, which is also MIT-licensed (copyright opencode), see
[LICENSE-opencode](LICENSE-opencode).
