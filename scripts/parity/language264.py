"""opencode 2.6.4's language (batch S11 of the 2.6.4 catch-up, psychoscript 0.20.0) through the Code Mode `execute`
tool: programs are TypeScript, with type-only syntax erased before they run and TypeScript with runtime meaning
refused as `UnsupportedSyntax`; a parse error names the token it found and ends with a code frame; a method's source
text leaves its TypeScript modifiers out.

Compared against the official 2.6.4 binary."""
from parity.codemode230 import execute
from parity.loop import run_prompt
from parity.registry import scenario


def _language(event):
    """The events the language decides. Left out: `session.created` (it carries the binary's version) and the
    instructions' hashes, whose 2.6.4 prompt texts other batches of the catch-up port."""
    return event.get("type") not in ("session.created", "session.instructions.updated")


def _run(ctx, calls, text):
    # One program per step, so the order of the results is not a race between parallel calls.
    script = [{"tools": [execute(code, f"call_{i}")]} for i, code in enumerate(calls)]
    run_prompt(ctx, script + [{"text": "Done."}], text=text, events=_language)


@scenario("language264")
def language264_typescript(ctx):
    """Type-only syntax erased: annotations, an interface, `as`, `satisfies`, `!`, generics, an overload, an abstract
    class with an abstract method, optional and declared fields."""
    _run(ctx, ["\n".join([
        "const add = (a: number, b: number): number => a + b",
        "interface P { x: number }",
        "type Pair<T> = [T, T]",
        "function twice<T>(x: T): Pair<T>;",
        "function twice(x: any) { return [x, x] }",
        "abstract class B { abstract m(): number; n() { return this.m() } }",
        "class C extends B { declare d: string; o?: number; m(): number { return 5 } }",
        "let v!: number",
        "v = 4",
        "return [add(({ x: 1 } as P).x, 2), twice<number>(v!), new C().n() satisfies number, Object.keys(new C())]",
    ])], "typescript")


@scenario("language264")
def language264_refused(ctx):
    """TypeScript with runtime meaning, each refused before the program runs: an enum, a namespace with a value, a
    parameter property, a decorator, `import =`, `export =` and an angle-bracket assertion."""
    _run(ctx, [
        "enum E { A }\nreturn 1",
        "namespace N { export const x = 1 }",
        "class A { constructor(private x: number) {} }",
        "@dec class A {}",
        "import fs = require('fs')",
        "export = 1",
        "const n = 1\nreturn <number>n",
    ], "refused")


@scenario("language264")
def language264_syntax_errors(ctx):
    """Parse errors with the token named and a code frame: an identifier, a number, a string, the end of input, a
    punctuator, an export, and a long line shown around its column."""
    _run(ctx, [
        "const a = 1\nconst b = a c",
        "let x = 1 2",
        "let s = 'a' 'b'",
        "return (",
        "return a ]",
        "const y = 1\nexport { y }",
        "const long = '" + "x" * 200 + "' + oops oops",
    ], "syntax errors")


@scenario("language264")
def language264_method_source(ctx):
    """A method's source text without its modifiers, comments between them included."""
    _run(ctx, ["\n".join([
        "class A {",
        "  public /* c */ override m(x: number): void {}",
        "  private static async *g() {}",
        "  protected get v(): number { return 1 }",
        "}",
        "return [String(new A().m), String(A.g), String(Object.getOwnPropertyDescriptor(A.prototype, 'v').get)]",
    ])], "method source")
