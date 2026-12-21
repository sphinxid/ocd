// Re-runs the REPL scripts of tests/fixtures/repl-0.20.0.json through upstream's Code Mode package (psychoscript 0.20.0's
// persistent sessions, `runtime.experimental.session`, as opencode 2.6.4 has it: TypeScript cells and a `globalThis` of
// their own) and rewrites each step's result. Run it with the dependencies of the package installed:
//
//   TZ=UTC bun run repl-cases.ts <opencode>/packages/codemode crates/oc-codemode/tests/fixtures/repl-0.20.0.json
//
// (repl-0.16.0.json was recorded the same way from 2.5.1's package, psychoscript 0.16.0.)
//
// Each script runs in a runtime of its own, made as tests/common/repl.rs rebuilds it: the language corpus's tools
// (`echo`, `shop.show`, `fail`) and extension `host`, plus the extension `repl`: `wait(name)` resolves with the name once
// some cell calls `open(name)`, `hang()` never settles (a `start` step's `until: "hang"` waits for it), `adder(n)` returns a host function adding `n`, and `count()`
// returns how many times it was called in this script. Hooks record the key of every call.
//
// A script is `{ name, options?, steps }`; `options` may set `limits`, session `bindings`, the session `runId`, and
// `store: "sync" | "async"` (an in-memory store whose keys are `k1`, `k2`, ...). Each step has an `op`:
//
// - `eval`: one cell, `{ code, bindings?, runId? }` (runId defaults to `r<step>`); the result is the cell's Result.
// - `start` / `join`: a cell started in the background under `id` (`until` waits for it to wait on that gate), and
//   later its Result (`"interrupted"` when it was).
// - `abort`: interrupts the started cell `id`.
// - `concurrent`: `cells` started together; the result is their Results in order.
// - `bindings`: `session.bindings()`.
// - `save` (`maxBytes?`), `restore` (`extensions?`: names), `unload` (`names?`), `trim` (`options?`: `idleCells`,
//   `minBytes`, `all`): `{ ok: true, value? }` or `{ ok: false, error }` with the failure's message. `restore`
//   replaces the session with the last saved one. A save's result also lists the store keys its snapshot refers to
//   (`header.session.storeKeys`, sorted): `{ ok: true, storeKeys }`.
// - `hooks`: the keys the hooks saw since the last `hooks` step. `store`: the keys put and read since the last `store`.
// - `session` (`bindings?`): replaces the session with a new one: `{ ok: true }`, or `{ ok: false, error }` when it
//   can't start.
// - `legacy` (`cells`, `unload?`): runs `cells` in a session of a plain psychoscript runtime, without a global object (as
//   2.5.1's sessions were, whose host seeded `const globalThis = {}`), unloads every binding it can when `unload` is
//   set, and keeps its save for the next `restore`.
// - `drop` (`key`): the store loses that blob. `storeMode` (`mode`: "hang" | "normal"): an async store's reads never
//   settle (each waits on the gate "get"), or do again.
const [pkg, file] = process.argv.slice(2)
const { CodeMode, Extension, Tool, toolError } = await import(`${pkg}/src/index.ts`)
const { Effect, Fiber, Exit, Cause } = await import(Bun.resolveSync("effect", `${pkg}/src`))
const { Runtime: Language } = await import(Bun.resolveSync("psychoscript/effect", `${pkg}/src`))

type Step = { op: string; [key: string]: unknown }
type Script = { name: string; options?: Record<string, any>; steps: Array<Step> }

const settle = async () => {
  for (let i = 0; i < 3; i++) await new Promise((resolve) => setImmediate(resolve))
}

const normalize = (value: unknown) => (value === undefined ? null : JSON.parse(JSON.stringify(value)))

const failure = (cause: any) => {
  const error = Cause.squash(cause) as any
  return { ok: false, error: error instanceof Error ? error.message : String(error) }
}

const runScript = async (script: Script) => {
  const options = script.options ?? {}
  const gates = new Map<string, { opened: boolean; waiters: Array<(value: string) => void> }>()
  const gate = (name: string) => {
    let found = gates.get(name)
    if (found === undefined) gates.set(name, (found = { opened: false, waiters: [] }))
    return found
  }
  let counter = 0
  let hookKeys: Array<string> = []
  let storeLog: { put: Array<string>; get: Array<string> } = { put: [], get: [] }
  const blobs = new Map<string, Uint8Array>()
  const asyncStore = options.store === "async"
  let hang = false
  let added = 0
  const store =
    options.store === undefined
      ? undefined
      : {
          put: (bytes: Uint8Array) => {
            const key = `k${++added}`
            blobs.set(key, bytes.slice())
            storeLog.put.push(key)
            return asyncStore ? Promise.resolve(key) : key
          },
          get: (key: string) => {
            storeLog.get.push(key)
            // A hanging read waits on the gate "get", so a `start` step's `until: "get"` waits for it.
            if (hang) return new Promise<Uint8Array>(() => void gate("get").waiters.push(() => {}))
            const bytes = blobs.get(key)
            if (bytes === undefined) throw new Error(`no blob ${key}`)
            return asyncStore ? Promise.resolve(bytes) : bytes
          },
        }

  const echo = Tool.make({ description: "Echo the input", input: {}, output: {}, execute: (input: unknown) => Effect.succeed(input) })
  const show = Tool.make({ description: "Show raw input", input: { type: "object" }, execute: () => Effect.succeed("ok") })
  const fail = Tool.make({ description: "Fail", input: {}, execute: () => Effect.fail(toolError("refused")) })
  const host = Extension.make({
    name: "host",
    globals: {
      echo: (...args: Array<unknown>) => args,
      echoAsync: async (...args: Array<unknown>) => args,
      reject: async () => {
        throw new TypeError("nope")
      },
      bytes: () => Buffer.from("host"),
    },
  })
  const repl = Extension.make({
    name: "repl",
    globals: {
      wait: async (name: string) => {
        const found = gate(name)
        if (found.opened) return name
        return new Promise<string>((resolve) => found.waiters.push(resolve))
      },
      open: (name: string) => {
        const found = gate(name)
        found.opened = true
        for (const resolve of found.waiters.splice(0)) resolve(name)
        return name
      },
      hang: async () => new Promise(() => void gate("hang").waiters.push(() => {})),
      adder: (n: number) =>
        function adder(x: number) {
          return x + n
        },
      count: () => ++counter,
    },
  })
  const extensions = [host, repl]
  const all = { host, repl }
  const make = (picked: ReadonlyArray<any>) =>
    CodeMode.make({
      tools: { echo, shop: { show }, fail },
      extensions: picked,
      limits: options.limits ?? { timeoutMs: 5000 },
      hooks: {
        "tool.before": (call: any) => Effect.sync(() => void hookKeys.push(`tool ${call.name} ${call.key}`)),
        "extension.before": (call: any) => Effect.sync(() => void hookKeys.push(`extension ${call.name} ${call.key}`)),
      },
    })
  const runtime = make(extensions)
  const open = (bindings: unknown) => runtime.experimental.session(bindings, { runId: options.runId ?? "session", store })
  let session = open(options.bindings)
  let saved: unknown = undefined
  const started = new Map<string, any>()

  const startCell = (step: Step, index: number) =>
    Effect.runFork(
      session.program(step.code as string, step.bindings as any, { runId: (step.runId as string) ?? `r${index}` }).run(),
    )
  const outcome = async (fiber: any) => {
    const exit = await Effect.runPromise(Fiber.await(fiber))
    if (Exit.isSuccess(exit)) return normalize(exit.value)
    if (Cause.hasInterruptsOnly(exit.cause)) return "interrupted"
    return failure(exit.cause)
  }
  const waitFor = async (fiber: any, name: string) => {
    for (let i = 0; i < 2000; i++) {
      if (gate(name).waiters.length > 0 || fiber.pollUnsafe?.() !== undefined) return
      await Bun.sleep(1)
    }
  }
  const attempt = async (effect: any, value: (v: any) => unknown = () => undefined) => {
    const exit = await Effect.runPromise(Effect.exit(effect))
    if (Exit.isSuccess(exit)) {
      const shown = value(exit.value)
      return shown === undefined ? { ok: true } : { ok: true, value: normalize(shown) }
    }
    return failure(exit.cause)
  }

  for (const [index, step] of script.steps.entries()) {
    // The event loop turns between steps, as it does between a host's tool calls: psychoscript's driver clears itself
    // a few microtasks after its last cell ends, and a cell started before that waits on the stale driver and times
    // out (an upstream race no host hits in practice).
    await settle()
    switch (step.op) {
      case "eval": {
        const fiber = startCell(step, index)
        step.result = await outcome(fiber)
        break
      }
      case "start": {
        const fiber = startCell(step, index)
        started.set(step.id as string, fiber)
        if (typeof step.until === "string") await waitFor(fiber, step.until)
        break
      }
      case "join":
        step.result = await outcome(started.get(step.id as string))
        break
      case "abort":
        await Effect.runPromise(Fiber.interrupt(started.get(step.id as string)))
        break
      case "concurrent": {
        const cells = step.cells as Array<Step>
        const fibers = cells.map((cell, i) => startCell(cell, index * 100 + i))
        const results = []
        for (const fiber of fibers) results.push(await outcome(fiber))
        step.result = results
        break
      }
      case "bindings":
        step.result = normalize(session.bindings())
        break
      case "save":
        step.result = await attempt(
          Effect.map(session.save(step.maxBytes === undefined ? undefined : { maxBytes: step.maxBytes }), (snapshot: any) => {
            saved = snapshot
            return undefined
          }),
        )
        if ((step.result as any).ok) (step.result as any).storeKeys = [...(saved as any).header.session.storeKeys].sort()
        break
      case "restore": {
        const names = step.extensions as Array<keyof typeof all> | undefined
        const target = names === undefined ? runtime : make(names.map((name) => all[name]))
        step.result = await attempt(
          Effect.map(target.experimental.restore(saved, { store }), (restored: any) => {
            session = restored
            return undefined
          }),
        )
        break
      }
      case "unload":
        step.result = await attempt(session.unload(step.names as any), (value) => value)
        break
      case "trim":
        step.result = await attempt(session.trim(step.options as any), (value) => value)
        break
      case "session":
        try {
          session = open(step.bindings)
          step.result = { ok: true }
        } catch (error) {
          step.result = { ok: false, error: error instanceof Error ? error.message : String(error) }
        }
        break
      case "legacy": {
        const plain = Language.make({ typescript: true }).experimental.session({ store })
        for (const code of step.cells as Array<string>) await Effect.runPromise(plain.eval(code))
        if (step.unload === true) await Effect.runPromise(plain.unload())
        saved = await Effect.runPromise(plain.save())
        break
      }
      case "drop":
        blobs.delete(step.key as string)
        break
      case "storeMode":
        hang = step.mode === "hang"
        break
      case "hooks":
        step.result = hookKeys
        hookKeys = []
        break
      case "store":
        step.result = storeLog
        storeLog = { put: [], get: [] }
        break
      default:
        throw new Error(`unknown op ${step.op}`)
    }
  }
}

const text = await Bun.file(file).text()
const scripts: Array<Script> = JSON.parse(text)
let changed = 0
for (const script of scripts) {
  const before = JSON.stringify(script.steps)
  for (const step of script.steps) delete step.result
  await runScript(script)
  if (JSON.stringify(script.steps) !== before) changed++
}
await Bun.write(file, "[\n" + scripts.map((script) => JSON.stringify(script)).join(",\n") + "\n]\n")
console.log(`${scripts.length} scripts, ${changed} changed`)
