// Regenerates crates/oc-tools/schemas/classify.json from an opencode checkout (with node_modules):
//   bun scripts/classify-schemas.ts <opencode-checkout> crates/oc-tools/schemas/classify.json
// The classify tool's model-facing definition comes from core's own `definition` (tool/runtime.ts), so its JSON
// Schemas are exactly what Code Mode renders into the catalog signature (core/src/tool/plugin/classify.ts, 2.4.6).
const root = process.argv[2]
const out = process.argv[3]
const { ClassifyTool } = await import(`${root}/packages/core/src/tool/plugin/classify.ts`)
const runtime = await import(`${root}/packages/core/src/tool/runtime.ts`)

const definition = runtime.definition({
  name: ClassifyTool.name,
  description: ClassifyTool.description,
  input: ClassifyTool.Input,
  output: ClassifyTool.Output,
  options: { codemode: true },
})
await Bun.write(out, JSON.stringify({ inputSchema: definition.inputSchema, outputSchema: definition.outputSchema }) + "\n")
