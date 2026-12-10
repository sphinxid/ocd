// A `session.compaction` hook that supplies the summary with a native replacement window and its tokens (2.4.6
// #68836, #68531): the window replays on the session's model, not the compaction agent's.
import { Plugin } from "@opencode/plugin"

export default Plugin.define({
  id: "fixture.compaction-window",
  setup: async (ctx) => {
    await ctx.session.hook("compaction", (event) => {
      event.result = {
        summary: "hooked summary",
        native: { messages: [{ role: "user", content: [{ type: "text", text: "hooked window" }] }] },
        tokens: { input: 7, output: 3, reasoning: 0, cache: { read: 0, write: 0 } },
      } as never
    })
  },
})
