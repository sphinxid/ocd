// Re-runs the programs of tests/fixtures/scan_tools.jsonl through an upstream Code Mode package's `CodeMode.scanTools`,
// and those of tests/fixtures/scan_program.jsonl through `CodeMode.scanProgram(program, ["fetch", "Bun"], ["slice"])`
// as core's automations call it (each `Map` written as its entries), and rewrites their results. Since 2.6.4 both parse
// TypeScript, as `scanTools` and the automations' compiled program do. Run from anywhere with the package's
// dependencies installed:
//
//   bun run scan-cases.ts <opencode>/packages/codemode crates/oc-codemode/tests/fixtures
const [pkg, dir] = process.argv.slice(2)
const { CodeMode } = await import(`${pkg}/src/index.ts`)
const { parseProgram } = await import(Bun.resolveSync("psychoscript/effect", `${pkg}/src`))
// A scan's `undefined` member is written as null.
const plain = (value: unknown, nulls: boolean) =>
  JSON.parse(
    JSON.stringify(value, (_, v) =>
      v instanceof Map ? [...v.entries()] : v instanceof Set ? [...v] : nulls && v === undefined ? null : v,
    ),
  )
const rewrite = async (name: string, nulls: boolean, scan: (code: string) => unknown) => {
  const file = `${dir}/${name}`
  const cases: Array<{ code: string; result: unknown }> = (await Bun.file(file).text())
    .split("\n")
    .filter((line) => line.trim())
    .map((line) => JSON.parse(line))
  let changed = 0
  for (const item of cases) {
    const result = plain(scan(item.code), nulls)
    if (JSON.stringify(result) !== JSON.stringify(item.result)) changed++
    item.result = result
  }
  await Bun.write(file, cases.map((item) => JSON.stringify(item)).join("\n") + "\n")
  console.log(`${name}: ${cases.length} cases, ${changed} results changed`)
}
await rewrite("scan_tools.jsonl", false, (code) => CodeMode.scanTools(code))
await rewrite("scan_program.jsonl", true, (code) => {
  const parsed = parseProgram(code, { typescript: true })
  if (!parsed.ok) return { error: parsed.error }
  const scanned = CodeMode.scanProgram(parsed.program, ["fetch", "Bun"], ["slice"])
  return scanned._tag === "Success" ? scanned.success : { error: scanned.failure }
})
