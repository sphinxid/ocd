// opencode 2.5.1 (#69414): a Code Mode tool whose Code Mode input adds a field. The built-in input repair repairs a call
// to it against that input, at the top level as inside a program; the before hook here records what it saw after the
// repair.
// The `intl` tools are described in other scripts, for Code Mode's search (#69020).
import { Plugin } from "@opencode/plugin"
import { Schema } from "effect"

export default Plugin.define({
  id: "fixture.codemode251",
  setup: async (ctx) => {
    const seen: Array<{ codemode: boolean; info: string | null; input: unknown }> = []
    await ctx.tool.hook("execute.before", async (event) => {
      if (event.tool !== "inspect") return
      seen.push({ codemode: event.codemode, info: event.info ? event.info.name : null, input: event.input })
      await ctx.storage.set("seen", seen)
    })
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "inspect",
        description: "Inspect",
        input: Schema.Struct({ count: Schema.Int }),
        options: {
          codemode: {
            input: Schema.Struct({ count: Schema.Int, detail: Schema.optionalKey(Schema.Boolean) }),
          },
        },
        execute: async (input) => ({ content: JSON.stringify(input) }),
      })
      for (const [name, description] of [
        ["notes_find", "搜索记录"],
        ["notes_tags", "列出所有标签和分类"],
        ["menu", "Lister le menu du café"],
        ["history", "チャンネルの履歴を検索"],
        ["thai", "ภาษาไทยสำหรับทุกคน"],
        ["russian", "Отправить сообщения в канал"],
        ["strasse", "Straße und Größe prüfen"],
      ])
        editor.add({
          name,
          options: { codemode: true, namespace: "intl" },
          description,
          input: Schema.Struct({}),
          execute: async () => ({ content: name }),
        })
    })
  },
})
