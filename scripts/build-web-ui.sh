#!/usr/bin/env bash
# Builds the upstream web UI and packs it into the archive ocd embeds (crates/ocd/web-ui/app-archive.bin, not
# committed).
#
# Usage: scripts/build-web-ui.sh <upstream-opencode-checkout> [output]
#   (or set OPENCODE_UPSTREAM). The checkout must be the pinned upstream commit with its dependencies installed
#   (`bun install` at its root). BUN selects the bun binary (default: `bun` on PATH; upstream pins bun 1.4.4).
#   OPENCODE_CHANNEL selects the channel the UI is built for (default `latest`, ocd's default channel).
#   OPENCODE_VERSION selects the version the UI reports (default: the checkout's `packages/cli/package.json`
#   version, as a release build).
#
# Which UI depends on the checkout:
#
# - 2.6 and later: Rune Web (`packages/desktop/apps/web`, Rust compiled to wasm32). Like upstream's `build-web` job,
#   this runs `pwsh scripts/web.ps1 -NoServe -Out <dir>` in `packages/desktop`. That needs PowerShell 7, the Rust
#   toolchain `packages/desktop/rust-toolchain.toml` names with the `wasm32-unknown-unknown` target, and
#   `wasm-bindgen` at the version `packages/desktop/Cargo.lock` pins (`cargo install wasm-bindgen-cli --version <v>
#   --locked`); bun runs its build steps. Without `wasm-opt` on PATH or in WASM_OPT it downloads Binaryen's into
#   ~/.cache/binaryen. OPENCODE_WEB_DIR names a Rune Web build made elsewhere (like upstream's `build-web`
#   artifact) and skips the build. OPENCODE_WEB_FAST=1 makes the quicker, larger build upstream makes for its other
#   channels (the default: fast for any channel but `latest`).
# - 2.5 and earlier: the web app (`packages/app`), built by its own `vite build` like upstream's
#   `packages/cli/script/build.ts`. It writes `packages/app/dist` in the checkout (git-ignored there).
#
# Either way upstream's own `buildAppArchive` (`packages/cli/script/app-assets.ts`) packs the files with brotli in
# upstream's archive format (`packages/cli/src/app-archive.ts`).
#
# Rebuild ocd afterwards (`cargo build -p ocd`): the archive is embedded at compile time. A binary
# built without it serves no web UI (404 for non-API paths), like an upstream `--skip-web-ui` build.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
upstream="${1:-${OPENCODE_UPSTREAM:-}}"
output="${2:-$root/crates/ocd/web-ui/app-archive.bin}"
bun="${BUN:-bun}"
channel="${OPENCODE_CHANNEL:-latest}"

if [ -z "$upstream" ]; then
  echo "usage: $0 <upstream-opencode-checkout> [output]" >&2
  exit 2
fi
upstream="$(cd "$upstream" && pwd)"
if [ ! -f "$upstream/packages/cli/script/app-assets.ts" ]; then
  echo "error: $upstream does not look like an opencode v2 checkout (packages/cli missing)" >&2
  exit 2
fi
# 2.5.1 has both trees; its CLI serves packages/app.
if [ -f "$upstream/packages/app/package.json" ]; then
  ui=app
elif [ -f "$upstream/packages/desktop/apps/web/Cargo.toml" ]; then
  ui=rune
else
  echo "error: $upstream has neither packages/app nor packages/desktop/apps/web" >&2
  exit 2
fi
if [ ! -d "$upstream/node_modules" ]; then
  echo "error: run 'bun install' in $upstream first" >&2
  exit 2
fi

# The build calls `bun` by name; make it the selected one.
bun="$(command -v "$bun")"
export PATH="$(dirname "$bun"):$PATH"
version="${OPENCODE_VERSION:-$(cd "$upstream" && "$bun" -e 'console.log((await Bun.file("packages/cli/package.json").json()).version)')}"

mkdir -p "$(dirname "$output")"
tmp="$output.tmp.$$"
work=""
cleanup() {
  rm -f "$tmp"
  if [ -n "$work" ]; then rm -rf "$work"; fi
}
trap cleanup EXIT

if [ "$ui" = app ]; then
  # `vite build` runs under `node` when one is on PATH (bun stands in for it otherwise), and the
  # app's bundler (rolldown) needs Node ^20.19 or >=22.12.
  if command -v node >/dev/null 2>&1; then
    node_version="$(node --version)"
    if ! node -e 'const [a, b] = process.versions.node.split(".").map(Number); process.exit(a > 22 || (a === 22 && b >= 12) || (a === 20 && b >= 19) ? 0 : 1)'; then
      echo "error: node $node_version on PATH is too old for the web UI build (needs ^20.19 or >=22.12)" >&2
      exit 2
    fi
  fi
  # Never upload source maps from a local build.
  unset SENTRY_AUTH_TOKEN SENTRY_ORG SENTRY_PROJECT
  built="$upstream/packages/app/dist"
  echo "building the web app with bun $("$bun" --version) (channel $channel, version $version) from $upstream"
elif [ -n "${OPENCODE_WEB_DIR:-}" ]; then
  built="$(cd "$OPENCODE_WEB_DIR" && pwd)"
  echo "packing the Rune Web build in $built (channel $channel)"
else
  desktop="$upstream/packages/desktop"
  for tool in pwsh rustup wasm-bindgen; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "error: building Rune Web needs $tool on PATH (see the comment at the top of $0)" >&2
      exit 2
    fi
  done
  want="$(grep -A1 '^name = "wasm-bindgen"$' "$desktop/Cargo.lock" | sed -n 's/^version = "\(.*\)"/\1/p')"
  have="$(wasm-bindgen --version | sed 's/^wasm-bindgen //')"
  if [ "$have" != "$want" ]; then
    echo "error: wasm-bindgen $have doesn't match Cargo.lock's $want: cargo install wasm-bindgen-cli --version $want --locked" >&2
    exit 2
  fi
  if ! (cd "$desktop" && rustup target list --installed | grep -qx wasm32-unknown-unknown); then
    echo "error: the toolchain $desktop/rust-toolchain.toml names has no wasm32-unknown-unknown target:" \
      "run 'rustup toolchain install && rustup target add wasm32-unknown-unknown' in $desktop" >&2
    exit 2
  fi
  work="$(mktemp -d "${TMPDIR:-/tmp}/ocd-web-ui.XXXXXX")"
  built="$work/web"
  # web.ps1 maps the checkout, the cargo home and the sysroot out of the paths the wasm keeps; a target
  # directory outside the checkout needs the same.
  if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    mkdir -p "$CARGO_TARGET_DIR"
    CARGO_TARGET_DIR="$(cd "$CARGO_TARGET_DIR" && pwd)"
    export CARGO_TARGET_DIR RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=$CARGO_TARGET_DIR=/target"
  fi
  if [ -z "${OPENCODE_WEB_FAST:-}" ]; then
    if [ "$channel" = latest ]; then export OPENCODE_WEB_FAST=0; else export OPENCODE_WEB_FAST=1; fi
  fi
  echo "building Rune Web with $(cd "$desktop" && rustc --version) (channel $channel, version $version," \
    "fast $OPENCODE_WEB_FAST) from $upstream"
  (cd "$desktop" && CARGO_INCREMENTAL=0 OPENCODE_VERSION="$version" OPENCODE_CHANNEL="$channel" \
    pwsh -NoProfile -File scripts/web.ps1 -NoServe -Out "$built")
fi
if [ "$ui" = rune ]; then
  for asset in index.html boot.js app.js app_bg.wasm; do
    if [ ! -f "$built/$asset" ]; then
      echo "error: the Rune Web build in $built has no $asset" >&2
      exit 1
    fi
  done
  export OPENCODE_WEB_DIR="$built"
fi
(cd "$upstream" && OPENCODE_VERSION="$version" "$bun" "$root/scripts/build-web-ui.ts" "$upstream" "$tmp" "$channel")

# The archive is embedded in the binary: it must not carry local paths. Prebuilt .wasm files come
# from dependencies as published and can name their authors' build paths (on a GitHub runner,
# /home/runner/.cargo/... is also $HOME here), so the $HOME check skips them; the wasm built here is
# checked against the checkout and the target directory.
check_paths() {
  local needle="$1"
  shift
  if grep -rlaF --exclude='*.map' --exclude='*.br' "$@" "$needle" "$built" >&2; then
    echo "error: the files above mention $needle" >&2
    exit 1
  fi
}
check_paths "$upstream"
check_paths "$root"
check_paths "$HOME" --exclude='*.wasm'
if [ "$ui" = rune ] && [ -n "${CARGO_TARGET_DIR:-}" ]; then check_paths "$CARGO_TARGET_DIR"; fi
mv "$tmp" "$output"
echo "web UI archive: $output ($(wc -c <"$output") bytes)"
