// Plugin module loading (port of packages/core/src/plugin/module.ts `load`).
//
// Rust resolves configuration, policy and npm installation; the sidecar resolves entrypoints with
// upstream's `Host.resolve`, imports the module (local sources through upstream's fingerprinting
// `createPluginSources`, so edited local plugins re-import on the next activation), validates the
// default export, and wraps Promise plugins with upstream's `fromPromise` adapter.

import { Host } from "@opencode/plugin/host"
import { createPluginSources } from "@opencode/plugin/source"
import { fromPromise } from "@opencode/plugin/promise/adapter"
import { readGuiFiles } from "@upstream-core/plugin/gui.js"
import type { Plugin } from "@opencode/plugin/effect/plugin"
import { Effect, Schema } from "effect"
import { createHash } from "node:crypto"
import path from "node:path"
import { readFile, realpath, stat } from "node:fs/promises"
import { fileURLToPath, pathToFileURL } from "node:url"
import type { Generation } from "./location.js"
import { log } from "./peer.js"

export interface Operation {
  readonly type: "add"
  readonly target: string
  readonly options?: Record<string, unknown>
  readonly mtime?: number
}

export interface Installed {
  readonly directory: string
  readonly name: string
  readonly version?: string
  readonly revision?: string
}

export class LoadError extends Error {}

// `GuiBundle.fields.options` (@opencode/schema/plugin): the options a `./gui-experimental` manifest receives.
const GuiOptions = Schema.Record(Schema.String, Schema.Json)

// `Hash.sha256` (@opencode/util/hash).
const sha256 = (input: string | Buffer) => createHash("sha256").update(input).digest("hex")

const Module = Schema.Struct({
  default: Schema.Union([
    Schema.Struct({
      id: Schema.String,
      effect: Schema.declare<Plugin["effect"]>((input): input is Plugin["effect"] => typeof input === "function"),
    }),
    Schema.Struct({
      id: Schema.String,
      setup: Schema.declare<(context: unknown) => unknown>(
        (input): input is (context: unknown) => unknown => typeof input === "function",
      ),
    }),
  ]),
})

// module.ts `IGNORED_GUI_DIRS` (2.6.7): a local plugin's `./gui-experimental` folder is watched without these.
const IGNORED_GUI_DIRS = [".git", "node_modules", "target"]

/**
 * `Plugin.gui` with 2.6.7's `includeFiles` (core/src/plugin.ts): the folder's kept files read now with upstream's
 * `readGuiFiles`, a revision over the bundle's revision and those files, and no files when the caller already has that
 * revision. A read error answers `filesError` with the bundle's own revision.
 */
export async function guiFiles(directory: string, revision: string, known: string | undefined) {
  const read = await readGuiFiles(directory)
  if ("error" in read) return { revision, filesError: read.error }
  const next = sha256(JSON.stringify([revision, read.files]))
  if (known && known === next) return { revision: next }
  return { revision: next, files: read.files }
}

export function makeLoader(watch: (file: string, ignore?: readonly string[]) => void) {
  const sources = createPluginSources(async (file) => watch(file))
  const generations = new Map<string, Generation>()

  const key = (target: string, revision: string) => `${target}\u0000${revision}`

  const loadServer = async (entrypoint: string, local: boolean, revision: string | undefined) => {
    const loaded = await (local
      ? sources.read(entrypoint)
      : Host.load(entrypoint).then((module) => ({ module, version: revision })))
    let value: any
    try {
      value = Schema.decodeUnknownSync(Module)(loaded.module).default
    } catch {
      throw new LoadError("Plugin must export a default definition with an id and an effect or setup function.")
    }
    const plugin: Plugin = "effect" in value ? value : fromPromise(value)
    return { plugin, version: loaded.version }
  }

  // `loadGui` (2.6.7): only a Psychoscript `plugin.toml` inside the package is a GUI; a legacy Electron bundle is
  // warned about and ignored.
  const loadGui = async (
    entry: Host.GuiEntrypoint,
    packageRoot: string,
    pluginID: string,
    operation: Operation,
    revision: string,
    local: boolean,
  ) => {
    if (entry.format === "legacy-cjs") {
      log("warn", "legacy Electron .cjs GUI bundle is no longer supported; migrate to Psychoscript plugin.toml", {
        pluginID,
        file: entry.file,
      })
      return undefined
    }
    const resolved = await (async () => {
      try {
        const [realRoot, realManifest] = await Promise.all([realpath(packageRoot), realpath(fileURLToPath(entry.manifest))])
        const info = await stat(realManifest)
        // `FSUtil.contains`
        const relative = path.relative(realRoot, realManifest)
        const inside = relative !== "" && !relative.startsWith("..") && !path.isAbsolute(relative)
        if (!info.isFile() || !inside) return undefined
        return { directory: path.dirname(realManifest), manifest: realManifest }
      } catch {
        return undefined
      }
    })()
    if (!resolved) {
      log("warn", "ignoring invalid or escaped ./gui-experimental plugin.toml manifest", {
        pluginID,
        manifest: entry.manifest,
      })
      return undefined
    }
    // A local plugin's `./gui-experimental` folder is outside the server entry's import graph: watch its directory
    // and hash kept files so web and remote clients receive `plugin.updated` on any GUI file edit without restarting
    // the server entry.
    if (local) watch(resolved.directory, IGNORED_GUI_DIRS)
    const manifestHash = local ? await readFile(resolved.manifest).then(sha256, () => undefined) : undefined
    if (local && !manifestHash) {
      log("warn", "ignoring unreadable ./gui-experimental plugin.toml manifest", { pluginID, manifest: resolved.manifest })
      return undefined
    }
    const files = local ? await readGuiFiles(resolved.directory) : undefined
    // The GUI receives the same options as the server entry; they cross to the app, so they must be JSON.
    let options: Record<string, unknown>
    try {
      options = Schema.decodeUnknownSync(GuiOptions)(operation.options ?? {}) as Record<string, unknown>
    } catch {
      throw new LoadError("Plugin options must be JSON to reach its ./gui-experimental")
    }
    return {
      directory: resolved.directory,
      manifest: resolved.manifest,
      revision: sha256(JSON.stringify([revision, manifestHash, files])),
      options,
    }
  }

  const load = async (operation: Operation, installed: Installed | undefined) => {
    const local = path.isAbsolute(operation.target)
    // Legacy auto-discovery still admits standalone server sources. Configured local plugins always arrive here
    // as directories.
    const entrypoints: Host.Entrypoints =
      local && (await stat(operation.target)).isFile()
        ? { server: pathToFileURL(operation.target).href }
        : Host.resolve(installed ?? { directory: operation.target })
    const entrypoint = entrypoints.server
    // A TUI-only package is not the server's to list; the TUI loads it from its own config.
    const guiUrl = entrypoints.gui
      ? entrypoints.gui.format === "psychoscript"
        ? entrypoints.gui.manifest
        : entrypoints.gui.file
      : undefined
    const found = entrypoint || guiUrl || entrypoints.guiError
    if (!found) throw new LoadError(`Plugin entrypoint not found: ${operation.target}`)
    log("info", "loading plugin", { id: operation.target, entrypoint: found })
    // A package with only a GUI part (and maybe a TUI part) has nothing to run here: its id is its package name.
    const server = entrypoint ? await loadServer(entrypoint, local, installed?.revision) : undefined
    const plugin: Plugin = server?.plugin ?? {
      id: Host.packageID(installed ?? { directory: operation.target }),
      effect: () => Effect.void,
    }
    const revision = JSON.stringify([operation, server ? server.version : installed?.revision])
    if (entrypoints.guiError) {
      log("warn", "ignoring invalid ./gui-experimental export", { pluginID: plugin.id, reason: entrypoints.guiError })
    }
    const gui = entrypoints.gui
      ? await loadGui(entrypoints.gui, installed?.directory ?? operation.target, plugin.id, operation, revision, local)
      : undefined
    const generation: Generation = {
      id: plugin.id,
      target: operation.target,
      features: {
        ...(entrypoint ? { server: true as const } : {}),
        ...(entrypoints.tui ? { tui: true as const } : {}),
        ...(entrypoint && entrypoints.rpc ? { rpc: true as const } : {}),
        ...(gui ? { gui: true as const } : {}),
      },
      gui,
      revision,
      // A local plugin's directory (or legacy standalone file), where clients resolve its other parts.
      source: local
        ? { type: "local" as const, path: operation.target }
        : {
            type: "package" as const,
            target: operation.target,
            ...(installed?.version ? { version: installed.version } : {}),
          },
      effect: (host) => plugin.effect({ ...host, options: operation.options ?? {} }) as any,
    }
    generations.set(key(generation.target, generation.revision), generation)
    return generation
  }

  return {
    /** Returns `{id, revision, features, source}` or `{error, ref}` like the supervisor's catch. */
    load: async (operation: Operation, installed: Installed | undefined) => {
      try {
        const generation = await load(operation, installed)
        return {
          id: generation.id,
          revision: generation.revision,
          features: generation.features,
          source: generation.source,
          ...(generation.gui ? { gui: generation.gui } : {}),
        }
      } catch (cause) {
        const ref = `err_${crypto.randomUUID().slice(0, 8)}`
        log("warn", "failed to load plugin", {
          target: operation.target,
          ref,
          cause: cause instanceof Error ? (cause.stack ?? cause.message) : String(cause),
        })
        return { error: cause instanceof LoadError ? cause.message : "Plugin failed to load", ref }
      }
    },
    get: (target: string, revision: string) => generations.get(key(target, revision)),
    dispose: () => sources.dispose(),
  }
}
