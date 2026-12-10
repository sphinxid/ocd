// Re-records crates/oc-tools/tests/fixtures/classify-2.4.6.json from an opencode checkout (with node_modules):
//   bun scripts/classify-cases.ts <opencode-checkout> crates/oc-tools/tests/fixtures/classify-2.4.6.json
// `decode`: each input as core's tool runtime decodes it for the classify tool in Code Mode (the decoded value, or the
// "Invalid arguments" text). `lines`: each answer as the tool's `line` writes it for a direct call (the function is
// taken from core/src/tool/plugin/classify.ts as it is).
const [root, file] = process.argv.slice(2)
const source = `${root}/packages/core/src/tool/plugin/classify.ts`
const { ClassifyTool } = await import(source)
const runtime = await import(`${root}/packages/core/src/tool/runtime.ts`)
const { Effect, Exit, Cause } = await import(Bun.resolveSync("effect", `${root}/packages/core/src`))
const tool = {
  name: ClassifyTool.name,
  description: ClassifyTool.description,
  input: ClassifyTool.Input,
  output: ClassifyTool.Output,
  options: { codemode: true },
}
const text = await Bun.file(source).text()
const js = new Bun.Transpiler({ loader: "ts" }).transformSync(text.slice(text.indexOf("function line(")))
const line = new Function(`${js}\nreturn line`)() as (answer: unknown) => string

const fixture = JSON.parse(await Bun.file(file).text())
for (const item of fixture.decode) {
  const exit = await Effect.runPromiseExit(runtime.decode(tool, item.input, true))
  delete item.ok
  delete item.error
  if (Exit.isSuccess(exit)) item.ok = exit.value
  else item.error = Cause.squash(exit.cause).message
}
for (const item of fixture.lines) item.line = line(item.answer)
await Bun.write(file, JSON.stringify(fixture, null, 1) + "\n")
console.log(`${fixture.decode.length} inputs, ${fixture.lines.length} answers`)
