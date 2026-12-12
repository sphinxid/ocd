// 2.4.6 (#68531): a plugin that rebuilds messages the way `@opencode/ai` constructors do, with provider metadata
// under `native`.
import { Plugin } from "@opencode/plugin/effect"
import { Effect } from "effect"

export default Plugin.define({
  id: "fixture.native-writer",
  effect: Effect.fn(function* (ctx) {
    yield* ctx.session.hook("context", (event) =>
      Effect.sync(() => {
        event.messages = event.messages.map((message: any) => ({
          ...message,
          native: { fixture: { message: "writer" } },
          content: message.content.map((part: any) =>
            part.type === "text" ? { ...part, native: { fixture: { part: "writer" } } } : part,
          ),
        })) as never
      }),
    )
  }),
})
