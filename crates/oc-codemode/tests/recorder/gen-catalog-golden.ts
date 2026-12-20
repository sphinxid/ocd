// Regenerates crates/oc-codemode/tests/fixtures/catalog-golden.json from upstream core (last run: 2.6.4):
//   bun gen-catalog-golden.ts <opencode checkout> <golden> <out>
// <golden> is the current file, whose base inventories and stored summaries (catalogs a session stored before blocks,
// from 2.4.6) it keeps. Catalogs, renders, update texts and the legacy decodes come from
// packages/core/src/codemode/{catalog,instructions}.ts.
const [root, oldPath, out] = process.argv.slice(2)
const { CodeModeCatalog } = await import(`${root}/packages/core/src/codemode/catalog.ts`)
const { CodeModeInstructions } = await import(`${root}/packages/core/src/codemode/instructions.ts`)
const { Schema } = await import(Bun.resolveSync("effect", `${root}/packages/core/src/codemode`))
const old = JSON.parse(await Bun.file(oldPath).text())
const codec = Schema.toCodecJson(CodeModeCatalog.Catalog)
const decode = Schema.decodeUnknownSync(codec)
const encode = Schema.encodeSync(codec)

type Entry = any
const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v))
const tool = (name: string, description: string, pinned?: boolean, order?: number) => ({
  type: "tool",
  name,
  description,
  signature: `tools.${name}({ q: string }): Promise<string>`,
  ...(pinned === undefined ? {} : { pinned }),
  ...(order === undefined ? {} : { order }),
})
const namespace = (name: string, tools: Entry[], description?: string) => ({
  type: "namespace",
  name,
  ...(description === undefined ? {} : { description }),
  tools,
})

// The stored summaries, by `<inventory>/<budget>`, and the inventories they summarized.
const stored: Record<string, { inventory: string; summary: any }> = {}
const inventories: Record<string, Entry[]> = {}
if (old.summaries)
  for (const [key, value] of Object.entries<any>(old.summaries)) {
    inventories[key.split("/")[0]] ??= value.inventory
    stored[key] = { inventory: key.split("/")[0], summary: value.summary }
  }
else
  for (const item of old.legacy) {
    inventories[item.inventory] ??= old.inventories[item.inventory]
    stored[item.key] = { inventory: item.inventory, summary: item.summary }
  }
// Top-level tools, registration order, nested namespaces with and without their own line, and the budget.
inventories.top = [
  tool("read", "Read a file.\nWith pages.", true, 0),
  tool("cd", "Change directory. It loads AGENTS.md.", false, 1),
  tool("generate_image", "Generate an image!  Or edit one.", false, 2),
  tool("approve_alert", "Approve an alert", false, 3),
  tool("blank", "", false, 4),
  tool("odd-name", "Odd. Name.", false, 5),
  namespace(
    "opencode",
    [
      { ...tool("session_create", "Create a session.\nReturns its ID."), pinned: true },
      tool("models", "List models."),
      namespace("session", [{ ...tool("move", "Move a session."), pinned: true }]),
      namespace("worktree", [tool("list", "List worktrees.")], "Worktree tools."),
      namespace("empty", [], "Nothing."),
    ],
    "Manage OpenCode.",
  ),
  namespace("github", [tool("get_issue", "Get an issue."), tool("list_prs", "List pull requests.")]),
  namespace("context-7", [{ ...tool("resolve", "Resolve."), pinned: true }, tool("query", "Query.")]),
  namespace("browser", [], "Drive the desktop browser."),
]
inventories.crowd = Array.from({ length: 100 }, (_, index) =>
  tool(
    `plugin_${String(index).padStart(3, "0")}`,
    `Plugin ${index} does things across a sentence long enough to fill its line, and then some more words. More.`,
    false,
    100 - index,
  ),
)
// Inventories past the budget take only the variants that touch the top-level list.
const crowded = new Set(["crowd", "big"])
const many = new Set(["one", "top", "mixed"])

const variants = (name: string): Record<string, Entry[]> => {
  const inv = inventories[name]
  const result: Record<string, Entry[]> = {}
  const firstNamespace = (list: Entry[]) => list.find((e) => e.type === "namespace" && e.tools.length > 0)
  const ns = firstNamespace(inv)
  if (ns && !crowded.has(name)) {
    const added = clone(inv)
    firstNamespace(added).tools.push(tool("zz_added", "A tool that was added"))
    result.added = added
    const addedPinned = clone(inv)
    firstNamespace(addedPinned).tools.push(tool("zz_pinned", "A pinned tool that was added", true))
    result.addedPinned = addedPinned
    const removed = clone(inv)
    firstNamespace(removed).tools.pop()
    result.removed = removed
    const pinFlip = clone(inv)
    for (const entry of firstNamespace(pinFlip).tools) if (entry.type === "tool") entry.pinned = !entry.pinned
    result.pinFlip = pinFlip
    const described = clone(inv)
    const leaf = firstNamespace(described).tools.find((e: Entry) => e.type === "tool")
    if (leaf) {
      leaf.description = "A changed description\nwith a second line"
      leaf.signature = leaf.signature.replace("q: string", "q: number")
      result.described = described
    }
    const nsDescribed = clone(inv)
    firstNamespace(nsDescribed).description = "A changed namespace description"
    result.nsDescribed = nsDescribed
    const nested = clone(inv)
    firstNamespace(nested).tools.push(namespace("inner", [tool("deep", "Deep.", true), tool("deeper", "Deeper.")]))
    result.nested = nested
    const nestedDescribed = clone(inv)
    firstNamespace(nestedDescribed).tools.push(namespace("inner", [tool("deep", "Deep.", true)], "Inner tools."))
    result.nestedDescribed = nestedDescribed
    result.nsRemoved = clone(inv).filter((e: Entry) => e.name !== ns.name)
  }
  const top = clone(inv)
  top.push(tool("zz_top", "A top tool. With more.", false, 1_000))
  result.top = top
  const topPinned = clone(inv)
  topPinned.push(tool("zz_top", "A top tool. With more.", true, 1_000))
  result.topPinned = topPinned
  if (many.has(name)) {
    const topMany = clone(inv)
    for (let i = 0; i < 60; i++)
      topMany.push(
        tool(`bulk_${String(i).padStart(3, "0")}`, `Bulk tool ${i} with ${"words ".repeat(20)}to spend the budget.`, false, 10 + i),
      )
    result.topMany = topMany
  }
  if (!crowded.has(name)) {
    result.unpinned = clone(inv).map((entry: Entry) => (entry.type === "tool" ? { ...entry, pinned: false } : entry))
    const newNs = clone(inv)
    newNs.push(namespace("zz_new", [tool("one", "First"), tool("two", "Second")], "A new namespace"))
    result.newNamespace = newNs
  }
  if (!crowded.has(name)) {
    const pinned = clone(inv)
    pinned.push(namespace("aa_pinned", [tool("pin", "Pinned tool", true)]))
    result.pinned = pinned
  }
  result.empty = []
  return result
}

const all: Record<string, Entry[]> = { ...inventories }
for (const name of Object.keys(inventories))
  for (const [label, variant] of Object.entries(variants(name))) all[`${name}~${label}`] = variant
// Every catalog has the same header: it is stored once, and left out of the blocks and renders below.
const header = CodeModeCatalog.header
const bare = (text: string) => (text.startsWith(header) ? `<header>${text.slice(header.length)}` : text)
const blocks = (catalog: any) => {
  const encoded = encode(catalog) as any
  if (encoded.header !== header) throw new Error("another header")
  return encoded.blocks
}
const catalogs: Record<string, any> = {}
for (const [name, inventory] of Object.entries(all)) {
  const catalog = CodeModeCatalog.build({ tools: inventory })
  // Renders are kept for the base inventories: a variant's blocks render the same way.
  catalogs[name] = {
    blocks: blocks(catalog),
    ...(name.includes("~") ? {} : { render: bare(CodeModeInstructions.render(catalog)) }),
  }
}

const updates: any[] = []
const update = (previous: string, current: string) => {
  const text = CodeModeInstructions.update(
    CodeModeCatalog.build({ tools: all[previous] }),
    CodeModeCatalog.build({ tools: all[current] }),
  )
  updates.push({ previous, current, text: text === undefined ? null : text.replace(header, "<header>") })
}
const names = Object.keys(inventories)
for (const a of names) for (const b of names) if (a !== b) update(a, b)
for (const name of names)
  for (const label of Object.keys(variants(name))) {
    update(name, `${name}~${label}`)
    update(`${name}~${label}`, name)
  }

// Catalogs stored before blocks: decoded into the new layout, rendered, and updated to the fresh catalog.
const legacy: any[] = []
for (const [key, { inventory, summary }] of Object.entries(stored)) {
  const decoded = decode(summary)
  const updated = CodeModeInstructions.update(decoded, CodeModeCatalog.build({ tools: inventories[inventory] }))
  const text = updated?.replace(header, "<header>")
  legacy.push({ key, inventory, summary, blocks: blocks(decoded), render: bare(CodeModeInstructions.render(decoded)), update: text ?? null })
}

// The update texts of catalog.test.ts's "catalog updates match a fresh catalog" for its first seeds, which the Rust
// port of that test replays (`TRACE_SEEDS` there).
const { toolExpression } = await import(`${root}/packages/codemode/src/index.ts`)
const trace: Record<string, Array<string | null>> = {}
{
  const random = (seed: number) => () => {
    seed = (seed * 1_103_515_245 + 12_345) % 2_147_483_648
    return seed / 2_147_483_648
  }
  type State = { version: number; pinned: boolean; description: string }
  type Space = { description?: string; tools: Map<string, State>; nested: Map<string, Space> }
  const tools = (space: Space, parent: string): any[] => [
    ...[...space.tools].map(([name, state]) => ({
      type: "tool" as const,
      name,
      description: state.description,
      pinned: state.pinned,
      signature: `${toolExpression(`${parent}${name}`)}({\n  v${state.version}: string,\n}): Promise<string>`,
    })),
    ...[...space.nested].map(([name, nested]) => ({
      type: "namespace" as const,
      name,
      ...(nested.description === undefined ? {} : { description: nested.description }),
      tools: tools(nested, `${parent}${name}.`),
    })),
  ]
  for (let seed = 1; seed <= 15; seed++) {
    const texts: Array<string | null> = []
    const next = random(seed)
    const pick = <A>(items: ReadonlyArray<A>) => items[Math.floor(next() * items.length)]!
    const root: Space = {
      tools: new Map([
        ["read", { version: 0, pinned: true, description: "Read a file.\nWith pages." }],
        ["cd", { version: 0, pinned: false, description: "Change directory." }],
      ]),
      nested: new Map([
        [
          "opencode",
          {
            description: "Manage OpenCode.",
            tools: new Map([["session_create", { version: 0, pinned: true, description: "Create a session." }]]),
            nested: new Map(),
          },
        ],
      ]),
    }
    let header = CodeModeCatalog.header
    const build = () => Schema.decodeUnknownSync(codec)({ ...(encode(CodeModeCatalog.build({ tools: tools(root, "") })) as any), header })
    let previous = build()
    for (let step = 0; step < 25; step++) {
      const top = pick(["opencode", "github", "cua-driver", "machine"])
      const space = pick([root, root, root.nested.get(top), root.nested.get(top)?.nested.get("session")])
      const name = pick(["read", "cd", "classify", "generate_image", "approve_alert", "plugin_tool", "t1", "t2"])
      const state = space?.tools.get(name)
      const change = pick([
        "add", "add", "remove", "rename", "pin", "signature", "description", "namespace", "namespace",
        "namespace-description", "nested", "nested-description", "burst", "clear", "header", "detach",
      ])
      if (change === "add" && space !== undefined && state === undefined)
        space.tools.set(name, { version: 0, pinned: next() < 0.3, description: `${name} tool` })
      if (change === "remove" && state !== undefined) space?.tools.delete(name)
      if (change === "rename" && state !== undefined) {
        space?.tools.delete(name)
        space?.tools.set(`${name}_v${step}`, state)
      }
      if (change === "pin" && state !== undefined) state.pinned = !state.pinned
      if (change === "signature" && state !== undefined) state.version += 1
      if (change === "description" && state !== undefined) state.description = `${name} ${step}\nline ${step}`
      if (change === "namespace" && root.nested.has(top)) root.nested.delete(top)
      else if (change === "namespace")
        root.nested.set(top, {
          ...(next() < 0.5 ? { description: `${top} tools` } : {}),
          tools: new Map([[name, { version: 0, pinned: next() < 0.3, description: name }]]),
          nested: new Map(),
        })
      if (change === "namespace-description" && root.nested.has(top)) {
        const target = root.nested.get(top)!
        target.description = next() < 0.3 ? undefined : `${top} ${step}`
      }
      if (change === "nested" && root.nested.has(top)) {
        const parent = root.nested.get(top)!
        if (parent.nested.has("session") && next() < 0.5) parent.nested.delete("session")
        else
          parent.nested.set("session", {
            ...(next() < 0.5 ? { description: `Sessions ${step}` } : {}),
            tools: new Map([["move", { version: step, pinned: next() < 0.5, description: "Move." }]]),
            nested: new Map(),
          })
      }
      const session = root.nested.get(top)?.nested.get("session")
      if (change === "nested-description" && session !== undefined)
        session.description = session.description === undefined ? `Sessions ${step}` : undefined
      if (change === "burst")
        for (let index = 0; index < 50; index++)
          root.tools.set(`burst_${step}_${index}`, { version: 0, pinned: false, description: `Burst ${"tool ".repeat(60)}.` })
      if (change === "clear" && next() < 0.3) {
        root.tools.clear()
        root.nested.clear()
      }
      if (change === "header")
        header = CodeModeCatalog.header.replace("# Code Mode\n\n", `# Code Mode\n\nDeploy ${step}.\n\n`)
      const detached = change === "detach" ? root.nested.get(top) : undefined
      if (detached !== undefined) root.nested.delete(top)
      const currents = detached === undefined ? [build()] : [build(), (root.nested.set(top, detached), build())]
      for (const current of currents) {
        const text = CodeModeInstructions.update(previous, current)
        // The catalog's header, whichever deploy wrote it, stands as `<header>`.
        texts.push(text === undefined ? null : text.replace(header, "<header>"))
        previous = current
      }
    }
    trace[seed] = texts
  }
}

// One line per entry keeps the file small and its diffs readable.
const lines = (record: Record<string, any> | any[]) =>
  Array.isArray(record)
    ? `[\n${record.map((item) => JSON.stringify(item)).join(",\n")}\n]`
    : `{\n${Object.entries(record).map(([key, item]) => `${JSON.stringify(key)}: ${JSON.stringify(item)}`).join(",\n")}\n}`
await Bun.write(
  out,
  `{"header": ${JSON.stringify(header)},\n"inventories": ${lines(all)},\n"catalogs": ${lines(catalogs)},\n"updates": ${lines(updates)},\n"legacy": ${lines(legacy)},\n"trace": ${lines(trace)}}\n`,
)
console.log(
  `catalogs ${Object.keys(catalogs).length}, updates ${updates.length}, null updates ${updates.filter((u) => u.text === null).length}, legacy ${legacy.length}`,
)
