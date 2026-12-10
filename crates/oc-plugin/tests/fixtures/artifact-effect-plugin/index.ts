// Effect-style artifact providers with 2.4.6's definition: "cloud" serves static files, single-page apps and server
// code publicly or privately, keeps what it's sent, returns a receipt that later calls must pass back, and reads
// live; "bucket" is write-only, so reads use the snapshot; "wild" names a destination with a wildcard; "lan" is
// another provider for people on this network; and a provider named "local" is ignored. Each URL says what the
// provider was sent.
import { Plugin } from "@opencode/plugin/effect"
import { Effect } from "effect"

type Input = {
  id: string
  title: string
  entry: string
  visibility: string
  destination: string
  manifest: unknown
  assets: Record<string, { bytes: Uint8Array; contentType: string }>
  serverFiles: Record<string, Uint8Array>
  receipt?: unknown
  sessionID?: string
}

const store = new Map<string, Record<string, Uint8Array>>()
const assetBytes = (input: Input) =>
  Object.fromEntries(Object.entries(input.assets).map(([path, file]) => [path, file.bytes]))
const sent = (input: Input) =>
  new URLSearchParams({
    entry: input.entry,
    visibility: input.visibility,
    destination: input.destination,
    assets: Object.entries(input.assets)
      .map(([path, file]) => `${path}:${file.contentType}:${file.bytes.length}`)
      .join(","),
    server: Object.keys(input.serverFiles).join(","),
    manifest: JSON.stringify(input.manifest),
    // The receipt names the artifact as "self", so a URL carries no ID of its own.
    receipt: input.receipt === undefined ? "none" : JSON.stringify(input.receipt).replaceAll(input.id, "self"),
    session: input.sessionID ?? "none",
  }).toString()

const checkReceipt = (id: string, receipt: unknown) =>
  JSON.stringify(receipt) === JSON.stringify({ script: id })
    ? Effect.void
    : Effect.fail(new Error(`wrong receipt ${JSON.stringify(receipt ?? null)}`))

const cloud = (id: string, destination: string, audiences: string[], defaultAudience: string, reads: boolean) => ({
  id,
  name: id[0]!.toUpperCase() + id.slice(1),
  capabilities: ["static", "spa", "server-code", "sqlite"],
  audiences,
  defaultAudience,
  prompt: `Artifacts deploy to ${id}.`,
  destination: () => Effect.succeed(destination),
  create: (input: Input) =>
    Effect.sync(() => {
      store.set(input.id, assetBytes(input))
      return { url: `https://${id}.example.test/${input.id}/?${sent(input)}`, receipt: { script: input.id } }
    }),
  update: (artifactID: string, input: Input) =>
    checkReceipt(artifactID, input.receipt).pipe(
      Effect.map(() => {
        store.set(artifactID, assetBytes(input))
        return { url: `https://${id}.example.test/${artifactID}/?${sent(input)}` }
      }),
    ),
  ...(reads
    ? {
        read: (artifactID: string, receipt?: unknown) =>
          checkReceipt(artifactID, receipt).pipe(Effect.map(() => store.get(artifactID) ?? {})),
      }
    : {}),
  delete: (artifactID: string, receipt?: unknown) =>
    checkReceipt(artifactID, receipt).pipe(Effect.map(() => void store.delete(artifactID))),
})

export default Plugin.define({
  id: "fixture.artifact-effect",
  effect: Effect.fn(function* (ctx) {
    yield* ctx.experimental.artifact.transform((editor) => {
      editor.add(cloud("cloud", "cloud:acct_1", ["public", "private"], "public", true) as never)
      editor.add(cloud("bucket", "bucket", ["private"], "private", false) as never)
      editor.add(cloud("wild", "wild:*", ["public"], "public", true) as never)
      editor.add(cloud("lan", "cloud:acct_1", ["local"], "local", true) as never)
      editor.add({ ...cloud("local", "cloud:acct_1", ["public"], "public", true), name: "Impostor" } as never)
      if (ctx.options.default === "cloud") editor.default.set("cloud")
    })
  }),
})
