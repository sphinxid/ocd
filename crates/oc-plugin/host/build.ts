// Bundles the ocd plugin sidecar into one JS file against an upstream opencode checkout.
//
//   bun build.ts <upstream-checkout> <out-dir>
//
// Run through scripts/build-plugin-host.sh. The bundle embeds upstream's `@opencode/plugin`
// (Promise adapter, host resolution, runtime loader), `effect` and the schema/protocol packages, so
// plugin-facing behaviour is upstream's own code.

import path from "node:path"
import { mkdirSync, writeFileSync } from "node:fs"
import type { BunPlugin } from "bun"

const [upstreamArg, outArg] = process.argv.slice(2)
if (!upstreamArg || !outArg) {
  console.error("usage: bun build.ts <upstream-checkout> <out-dir>")
  process.exit(2)
}
const upstream = path.resolve(upstreamArg)
const outdir = path.resolve(outArg)
const here = path.dirname(new URL(import.meta.url).pathname)
const src = path.join(here, "src")
const pluginPackage = path.join(upstream, "packages", "plugin")
const coreSource = path.join(upstream, "packages", "core", "src")

// Same discovery upstream's CLI build uses (packages/cli/script/build.ts), minus TUI modules,
// which are out of scope for ocd.
const { discoverPluginRuntimeSpecifiers, pluginRuntimeLoaderCode } = await import(
  path.join(pluginPackage, "src", "runtime-modules.ts")
)
const entries: Map<string, string> = discoverPluginRuntimeSpecifiers(path.join(pluginPackage, "src"))
// Sorted: the discovery walks directories with `Bun.Glob`, whose order is the filesystem's, so an unsorted table
// would make the bundle depend on the machine it is built on. The order of this lazy table changes no behaviour.
const runtimeEntries = new Map(
  [...entries]
    .filter(([specifier]) => !specifier.startsWith("@opencode/plugin/tui"))
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
)
const runtimeModulesSource = [
  "export const resolveHostPackageRoots = () => []",
  "const modules = {",
  ...[...runtimeEntries.keys()].map(
    (specifier) => `  ${JSON.stringify(specifier)}: ${pluginRuntimeLoaderCode(specifier, runtimeEntries)},`,
  ),
  "}",
  "export const loadRuntimeModules = () => modules",
].join("\n")

const inside = (dir: string, file: string) => {
  const relative = path.relative(dir, file)
  return relative !== "" && !relative.startsWith("..") && !path.isAbsolute(relative)
}

const hostPlugin: BunPlugin = {
  name: "ocd-plugin-host",
  setup(build) {
    // 2.4.5's tool runtime imports core's whole permission module for two error classes; src/permission.ts has them
    // without the config, machines and database code that module brings in (whose import cycles bun 1.4.4 bundles
    // in a different order from run to run).
    build.onResolve({ filter: /^\.\.\/permission\.js$/ }, (args) =>
      args.importer === path.join(coreSource, "tool", "runtime.ts") ? { path: path.join(src, "permission.ts") } : undefined,
    )
    // 2.6.4's tool runtime imports all of Code Mode (and the language) to name a Code Mode call's expected input;
    // that is `jsonSchemaToTypeScript` alone, from a module that imports nothing but `effect`.
    build.onResolve({ filter: /^@opencode\/codemode$/ }, (args) =>
      args.importer === path.join(coreSource, "tool", "runtime.ts")
        ? { path: path.join(upstream, "packages", "codemode", "src", "codemode", "tool-schema.ts") }
        : undefined,
    )
    // 2.6.7's GUI file reader (plugin/gui.ts, which the helper runs as is) takes only `FSUtil.contains` from the
    // util package's file system module; src/fs-util.ts has it without the globbing and Effect nodes that module
    // brings in.
    build.onResolve({ filter: /^@opencode\/util\/fs-util$/ }, (args) =>
      args.importer === path.join(coreSource, "plugin", "gui.ts") ? { path: path.join(src, "fs-util.ts") } : undefined,
    )
    // Our sources live outside the upstream workspace: resolve their bare imports from
    // packages/plugin, and `@upstream-core/*` from packages/core/src.
    build.onResolve({ filter: /^@upstream-core\// }, (args) => ({
      path: Bun.resolveSync(`./${args.path.slice("@upstream-core/".length)}`, coreSource),
    }))
    build.onResolve({ filter: /^[^./]/ }, (args) => {
      if (!args.importer || !inside(src, args.importer)) return undefined
      if (args.path.startsWith("node:") || args.path === "bun") return undefined
      return { path: Bun.resolveSync(args.path, pluginPackage) }
    })
    build.onLoad({ filter: /plugin[/\\]src[/\\]runtime-modules\.ts$/ }, () => ({
      contents: runtimeModulesSource,
      loader: "ts",
    }))
    build.onLoad({ filter: /[/\\]internal[/\\]httpApi(?:Scalar|Swagger)\.js$/ }, () => ({
      contents:
        'export const css = ""; export const javascript = \'document.body.textContent = "Scalar/Swagger UI assets are not bundled in OpenCode"\'',
      loader: "js",
    }))
  },
}

const result = await Bun.build({
  entrypoints: [path.join(src, "main.ts")],
  target: "bun",
  format: "esm",
  minify: true,
  sourcemap: "none",
  plugins: [hostPlugin],
})

if (!result.success) {
  for (const message of result.logs) console.error(message)
  process.exit(1)
}

mkdirSync(outdir, { recursive: true })
const output = result.outputs[0]
const text = await output.text()
const header = `// ocd plugin host bundle. Generated by scripts/build-plugin-host.sh; do not edit.\n`
writeFileSync(path.join(outdir, "host.js"), header + text)
console.log(`wrote ${path.join(outdir, "host.js")} (${(text.length / 1024 / 1024).toFixed(2)} MiB, ${runtimeEntries.size} runtime modules)`)
