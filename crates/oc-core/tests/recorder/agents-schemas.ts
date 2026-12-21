// Re-runs every schema of tests/fixtures/codemode-agents/schemas.json through upstream's `CodeModeAgents.output` and
// each recorded value through `check`, and rewrites the results (the normalized schema and whether it is wrapped, the
// compile failure, or each check's value or lines). Run with the opencode checkout's dependencies installed:
//
//   bun run agents-schemas.ts <opencode> crates/oc-core/tests/fixtures/codemode-agents/schemas.json
const [root, file] = process.argv.slice(2)
const { output, check } = await import(`${root}/packages/core/src/codemode/agents.ts`)
const { Result } = await import(Bun.resolveSync("effect", `${root}/packages/core/src`))

type Case = {
  schema: unknown
  json?: unknown
  wrapped?: boolean
  error?: string
  checks?: Array<{ value: unknown; ok?: unknown; error?: string }>
}
const cases: Array<Case> = await Bun.file(file).json()
let changed = 0
const next = cases.map((item) => {
  const compiled = output(item.schema)
  const values = (item.checks ?? []).map((c) => c.value)
  const result: Case = Result.isFailure(compiled)
    ? { schema: item.schema, error: compiled.failure }
    : {
        schema: item.schema,
        json: compiled.success.json,
        wrapped: compiled.success.wrapped,
        checks: values.map((value) => {
          const checked = check(compiled.success, value)
          return Result.isSuccess(checked) ? { value, ok: checked.success } : { value, error: checked.failure }
        }),
      }
  if (JSON.stringify(result) !== JSON.stringify(item)) changed++
  return result
})
await Bun.write(file, JSON.stringify(next, null, 1) + "\n")
console.log(`${cases.length} schemas, ${changed} changed`)
