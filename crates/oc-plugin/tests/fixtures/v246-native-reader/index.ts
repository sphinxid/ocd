// 2.4.6 (#68531): a plugin after `fixture.native-writer` reports the messages it was given.
import { Plugin } from "@opencode/plugin/effect"
import { Effect } from "effect"

export default Plugin.define({
  id: "fixture.native-reader",
  effect: Effect.fn(function* (ctx) {
    yield* ctx.session.hook("context", (event) =>
      Effect.sync(() => {
        event.system.push({ type: "text", text: JSON.stringify(event.messages) } as never)
      }),
    )
  }),
})
