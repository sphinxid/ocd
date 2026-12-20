// Records what psychoscript 0.20.0 (opencode 2.6.4's language) does with each program of the parser corpus when it
// parses TypeScript, for tests/parser_typescript.rs. Run with bun, against the package in an opencode 2.6.4 checkout
// with its dependencies installed:
//
//   bun run estree-ts.ts <opencode>/node_modules/.bun/psychoscript@0.20.0+<hash>/node_modules/psychoscript \
//     crates/oc-codemode/tests/fixtures/parser
//
// Inputs:  snippets.js (the JavaScript corpus of the acorn comparison) and ts-snippets.js, in that directory.
// Output:  typescript-0.20.0.json — [{src, expected}], where `expected` is {ast} with the program
//          `parseProgram(code, { typescript: true })` gives, or {error} with its diagnostic {kind, message, location}.
//
// The ESTree is normalized as gen.js normalizes it (see its header), but with classes in full, as ocd's
// `to_estree_full` writes them: a ClassBody takes its class's position, a static block's body is left empty, and an
// explicit constructor's MethodDefinition and key take the position of its function.
import { createRequire } from "node:module"
import path from "node:path"

const [pkg, dir] = process.argv.slice(2)
const { parseProgram } = await import(path.join(pkg, "dist/index.js"))
const require = createRequire(import.meta.url)
const snippets: string[] = [...require(path.join(dir, "snippets.js")), ...require(path.join(dir, "ts-snippets.js"))]

const BARE = new Set(["DebuggerStatement", "WithStatement", "MetaProperty"])

const hasLoneSurrogate = (s: string) => {
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i)
    if (c >= 0xd800 && c <= 0xdbff) {
      const n = s.charCodeAt(i + 1)
      if (n >= 0xdc00 && n <= 0xdfff) i++
      else return true
    } else if (c >= 0xdc00 && c <= 0xdfff) return true
  }
  return false
}
const str = (s: string) => (hasLoneSurrogate(s) ? Array.from({ length: s.length }, (_, i) => s.charCodeAt(i)) : s)
const f64 = (v: number) => {
  const b = Buffer.alloc(8)
  b.writeDoubleBE(v)
  return { f64: b.toString("hex") }
}
const position = (node: any) => ({
  start: node.start,
  end: node.end,
  loc: { line: node.loc.start.line, column: node.loc.start.column },
})

function norm(node: any, parent?: any): any {
  if (node === null || node === undefined) return null
  if (Array.isArray(node)) return node.map((n) => norm(n, parent))
  if (typeof node !== "object" || typeof node.type !== "string") throw new Error("unexpected value " + node)
  const out: any = { type: node.type, ...position(node) }
  if (BARE.has(node.type)) return out
  if (node.type === "ClassBody") Object.assign(out, position(parent))
  if (node.type === "StaticBlock") return { ...out, body: [] }
  const constructor = node.type === "MethodDefinition" && node.kind === "constructor"
  if (constructor) Object.assign(out, position(node.value))
  for (const key of Object.keys(node)) {
    if (key === "type" || key === "start" || key === "end" || key === "loc" || key === "raw") continue
    const v = node[key]
    if (constructor && key === "key") {
      out.key = { type: "Identifier", ...position(node.value), name: "constructor" }
      continue
    }
    if (node.type === "Literal" && key === "value") {
      if (node.regex || node.bigint !== undefined) continue
      if (typeof v === "number") out.value = f64(v)
      else if (typeof v === "string") out.value = str(v)
      else out.value = v
      continue
    }
    if (node.type === "Literal" && key === "regex") {
      out.regex = { pattern: str(v.pattern), flags: str(v.flags) }
      continue
    }
    if (node.type === "TemplateElement" && key === "value") {
      out.value = { raw: str(v.raw), cooked: v.cooked === null || v.cooked === undefined ? null : str(v.cooked) }
      continue
    }
    if (v === null || v === undefined) out[key] = null
    else if (typeof v === "object") out[key] = norm(v, node)
    else if (typeof v === "string") out[key] = str(v)
    else out[key] = v
  }
  return out
}

const seen = new Set<string>()
const out: Array<{ src: string; expected: unknown }> = []
let accepted = 0
for (const src of snippets) {
  // An empty program is refused before it is parsed; the corpus is about the parser.
  if (seen.has(src) || src.trim() === "") continue
  seen.add(src)
  let expected: unknown
  try {
    const parsed = parseProgram(src, { typescript: true })
    if (parsed.ok) {
      expected = { ast: norm(parsed.program) }
      accepted++
    } else expected = { error: parsed.error }
  } catch (error: any) {
    expected = { exception: `${error?.name}: ${error?.message}` }
    console.error("exception for", JSON.stringify(src), error?.message)
  }
  out.push({ src, expected })
}
await Bun.write(path.join(dir, "typescript-0.20.0.json"), JSON.stringify(out) + "\n")
console.log(`${out.length} programs (${accepted} accepted, ${out.length - accepted} refused)`)
