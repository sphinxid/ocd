// Promise-style artifact providers with 2.4.6's definition (`ctx.experimental.artifact.transform`): "pages" keeps
// files in memory, reports its own URL and a receipt, publishes publicly to `pages:site` and reads live; "broken"
// fails every call, and the default moves to "pages" when the plugin's `default` option says so.
import { Plugin } from "@opencode/plugin"

const store = new Map<string, Record<string, Uint8Array>>()
const decoder = new TextDecoder()
const assetBytes = (input: { assets: Record<string, { bytes: Uint8Array }> }) =>
  Object.fromEntries(Object.entries(input.assets).map(([path, file]) => [path, file.bytes]))

export default Plugin.define({
  id: "fixture.artifact",
  setup: async (ctx) => {
    await ctx.experimental.artifact.transform((editor) => {
      editor.add({
        id: "pages",
        name: "Pages",
        capabilities: ["static", "server-code"],
        audiences: ["public"],
        defaultAudience: "public",
        prompt: "Artifacts are published to the Pages fixture.",
        destination: async () => "pages:site",
        create: async (input) => {
          store.set(input.id, assetBytes(input))
          const names = Object.keys(input.assets).join(",")
          const sizes = Object.values(input.assets).map((file) => decoder.decode(file.bytes).length).join(",")
          return {
            url: `https://pages.example/${input.id}/${input.entry}?files=${names}&sizes=${sizes}&session=${input.sessionID ?? "none"}`,
            receipt: { site: input.id },
          }
        },
        read: async (id, receipt) => {
          const files = store.get(id)
          if (!files) throw new Error(`no pages artifact ${id}`)
          if ((receipt as { site?: string } | undefined)?.site !== id) throw new Error(`wrong receipt ${JSON.stringify(receipt)}`)
          return files
        },
        update: async (id, input) => {
          store.set(id, assetBytes(input))
          return input.title === "keep url" ? {} : { url: `https://pages.example/${id}/v2/${input.entry}` }
        },
        delete: async (id) => {
          store.delete(id)
        },
      })
      editor.add({
        id: "broken",
        name: "Broken",
        capabilities: ["static"],
        audiences: ["public"],
        defaultAudience: "public",
        prompt: "Always fails.",
        destination: async () => "broken",
        create: async () => {
          throw new Error("quota exceeded")
        },
        read: async () => {
          throw "not an error"
        },
        update: async () => {
          throw new Error("")
        },
        delete: async () => {
          throw new Error("cannot delete")
        },
      })
      if (ctx.options.default === "pages") editor.default.set("pages")
      if (ctx.options.default === "missing") editor.default.set("missing")
    })
  },
})
