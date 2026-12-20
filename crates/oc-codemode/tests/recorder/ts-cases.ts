// Records what opencode 2.6.4's Code Mode does with TypeScript programs and parse errors, for
// tests/parser_typescript.rs: each program's `execute` result in a runtime without tools or extensions, and what
// `CodeMode.compile` gives for it ("ok", or its diagnostic). Run from anywhere with the package's dependencies installed:
//
//   TZ=UTC bun run ts-cases.ts <opencode>/packages/codemode crates/oc-codemode/tests/fixtures/typescript-2.6.4.json
const [pkg, file] = process.argv.slice(2)
const { CodeMode } = await import(`${pkg}/src/index.ts`)
const { Effect } = await import(Bun.resolveSync("effect", `${pkg}/src`))
const runtime = CodeMode.make({ limits: { timeoutMs: 5000 } })
const programs = [
  "const add = (a: number, b: number): number => a + b\ninterface P { x: number }\nreturn add(({ x: 1 } as P).x, 2)",
  "class A { public static m() {} }\nreturn A.m.toString()",
  "class A { public /* c */ override m(x: number): void {} }\nreturn new A().m.toString()",
  "class A { static /* c */ m() {} }\nreturn A.m.toString()",
  "class A { static\n// c\nm() {} }\nreturn A.m.toString()",
  "class A { private async *g() {} }\nreturn new A().g.toString()",
  "class A { protected get x(): number { return 1 } }\nreturn Object.getOwnPropertyDescriptor(A.prototype, 'x').get.toString()",
  "class A { static [`k`]() {} }\nreturn A.k.toString()",
  "enum E { A }",
  "return (",
  "let x = 1 2",
  "export const y = 1",
  "x = 1n\nreturn <T>x",
  "function f(): void;\nfunction f() { return 1 }\nreturn f()",
  "return [1, 2].map((x: number): number => x * 2)",
  "class A { constructor(public x: number) {} }",
  "const f = <T,>(x: T) => x\nreturn f<number>(3)",
  "let x!: number\nx = 4\nreturn x! satisfies number",
  "type A = number\nreturn typeof A",
  "abstract class B { abstract m(): number; n() { return this.m() } }\nclass C extends B { m() { return 5 } }\nreturn new C().n()",
  "class P { declare x: number; y?: string; z!: number }\nreturn Object.keys(new P())",
  "  \n ",
  "return 1 +\n  2 +",
  "const s = '😀😀'; return s s",
  "// a comment\nreturn @x",
  "class A { #x = 1 }",
  "return x => y => z +",
  "let a = 1;\nlet b = 2;\nlet c = a b;",
  "return import.meta",
  "if (a) { export type A = 1 }",
  "return f<T>`x`",
  "const o = { m<T>(x: T): T { return x } }\nreturn o.m(7)",
  "try { throw 1 } catch (e: unknown) { return e }",
  "for (const x: number of [1]) { return x }",
  "return (x as any)?.y ?? 'none'",
  "namespace N { const v = 1 }",
  "namespace N { export type T = 1 }\nreturn 2",
  "declare const k: number\nreturn typeof k",
  "import type { A } from 'node:path'\nreturn 1",
  "import x = require('m')",
  "export = 1",
  "@dec class A {}",
  "class A { m(): void; m() { return 9 } }\nreturn new A().m()",
]
const out = []
for (const code of programs) {
  const result = JSON.parse(JSON.stringify(await Effect.runPromise(runtime.execute(code))))
  const compiled = CodeMode.compile(code)
  out.push({ code, result, compile: compiled.ok ? "ok" : compiled.error })
}
await Bun.write(file, JSON.stringify(out, null, 1) + "\n")
console.log(`${out.length} programs`)
