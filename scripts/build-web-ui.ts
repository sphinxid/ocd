// Packs the upstream web UI into the archive the CLI embeds, using upstream's own `buildAppArchive`
// (packages/cli/script/app-assets.ts): every file of the build but source maps brotli-compressed (quality 11 on
// `latest`), sorted, in the `app-archive.ts` format.
// - 2.6 and later: the Rune Web build in OPENCODE_WEB_DIR (its `.br` sidecars and SHA256SUMS left out); it must hold
//   index.html, boot.js, app.js and app_bg.wasm.
// - 2.5 and earlier: packages/app, built first by `vite build` with OPENCODE_CHANNEL, VITE_OPENCODE_SERVER_MODE=origin
//   and VITE_OPENCODE_VERSION.
// The version is the one a release build passes: its tag's version, which is the checkout's
// `packages/cli/package.json` version (OPENCODE_VERSION overrides it).
// Usage: bun build-web-ui.ts <upstream-checkout> <output> <channel>
import path from "node:path"

const [upstream, output, channel] = process.argv.slice(2)
if (!upstream || !output || !channel) throw new Error("usage: build-web-ui.ts <upstream-checkout> <output> <channel>")
const version: string =
  process.env.OPENCODE_VERSION || (await Bun.file(path.resolve(upstream, "packages/cli/package.json")).json()).version
const { buildAppArchive } = await import(path.resolve(upstream, "packages/cli/script/app-assets.ts"))
const archive: Uint8Array = await buildAppArchive(channel, version)
await Bun.write(output, archive)
console.log(`wrote ${output} (${archive.length} bytes)`)
