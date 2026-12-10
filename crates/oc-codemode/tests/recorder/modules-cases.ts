// Re-runs the programs of tests/fixtures/language-2.4.6/modules-2.2.7.json (`import`, `import()` and `require` of
// built-in modules and extension globals) through an upstream Code Mode package and rewrites their results. A case
// with `extension` runs with the extension `files`, whose `readFile(path)` returns `text of <path>` and whose async
// `stat(path)` returns `{ path, size: 3 }`; the others in a plain runtime. Run from anywhere with the package's
// dependencies installed:
//
//   bun run modules-cases.ts <opencode>/packages/codemode crates/oc-codemode/tests/fixtures/language-2.4.6/modules-2.2.7.json
const [pkg, file] = process.argv.slice(2)
const { CodeMode, Extension } = await import(`${pkg}/src/index.ts`)
const { Effect } = await import(Bun.resolveSync("effect", `${pkg}/src`))
const files = Extension.make({
  name: "files",
  globals: {
    readFile: (path: string) => `text of ${path}`,
    stat: async (path: string) => ({ path, size: 3 }),
  },
})
const plain = CodeMode.make()
const withFiles = CodeMode.make({ extensions: [files] })
const cases: Array<{ code: string; extension: boolean; result: unknown }> = await Bun.file(file).json()
let changed = 0
for (const item of cases) {
  const runtime = item.extension ? withFiles : plain
  // Normalize the way the Rust side compares: a round trip through JSON text.
  const result = JSON.parse(JSON.stringify(await Effect.runPromise(runtime.execute(item.code))))
  if (JSON.stringify(result) !== JSON.stringify(item.result)) changed++
  item.result = result
}
await Bun.write(file, JSON.stringify(cases, null, 1) + "\n")
console.log(`${cases.length} cases, ${changed} results changed`)
