"""opencode 2.6.4's language (batches S11 and S12 of the 2.6.4 catch-up, psychoscript 0.20.0) through the Code Mode
`execute` tool: programs are TypeScript, with type-only syntax erased before they run and TypeScript with runtime
meaning refused as `UnsupportedSyntax`; a parse error names the token it found and ends with a code frame; a method's
source text leaves its TypeScript modifiers out (S11). Typed arrays of every kind, and what crosses where: a typed
array of another kind than Uint8Array is no result, and no typed array or ArrayBuffer is a tool's argument (S12).

Compared against the official 2.6.4 binary."""
from parity.codemode230 import execute
from parity.loop import run_prompt
from parity.registry import scenario


def _language(event):
    """The events the language decides. Left out: `session.created` (it carries the binary's version) and the
    instructions' hashes, whose 2.6.4 prompt texts other batches of the catch-up port."""
    return event.get("type") not in ("session.created", "session.instructions.updated")


def _full_language(event):
    """`_language` in full Code Mode, also without `session.usage.updated`: each script there is a job, and its
    `experimental.job.updated` races the step's usage event in both binaries."""
    return _language(event) and event.get("type") != "session.usage.updated"


def _run(ctx, calls, text, config_extra=None):
    # One program per step, so the order of the results is not a race between parallel calls.
    script = [{"tools": [execute(code, f"call_{i}")]} for i, code in enumerate(calls)]
    events = _full_language if config_extra else _language
    run_prompt(ctx, script + [{"text": "Done."}], text=text, events=events, config_extra=config_extra)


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


@scenario("language264")
def language264_typed_arrays(ctx):
    """The twelve typed array kinds: views of several kinds over one ArrayBuffer, each kind's conversions (wrapping,
    clamping, Float16 rounding, BigInt), sorting, a mapped copy, and the console's view of them."""
    _run(ctx, ["\n".join([
        "const buf = new ArrayBuffer(16)",
        "const u32 = new Uint32Array(buf, 0, 2), i32 = new Int32Array(buf, 0, 2)",
        "const u16 = new Uint16Array(buf, 0, 4), f64 = new Float64Array(buf, 8, 1)",
        "u32[0] = 0x00020001; i32[1] = -7; f64[0] = 3.5",
        "const kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array,",
        "  Float16Array, Float32Array, Float64Array, BigInt64Array, BigUint64Array]",
        "const big = (k: Function) => k === BigInt64Array || k === BigUint64Array",
        "console.log(new Float16Array([1.5, 70000]), new BigInt64Array([2n ** 63n]), new Uint8ClampedArray([300]))",
        "return [u16[0], u16[1], u32[1], i32[1], f64[0],",
        "  kinds.map((k: any) => [k.name, k.BYTES_PER_ELEMENT, String(big(k) ? k.of(1n, -1n) : k.of(300, -1.5, 0.6))]),",
        "  new Int16Array([3, -1, 2]).toSorted().join(), String(new Float32Array([0.1, NaN]).map(x => x * 2)),",
        "  Object.prototype.toString.call(new Float64Array(1).subarray(0)), Int16Array.prototype.at.call(new Uint8Array([7]), 0)]",
    ])], "typed arrays")


@scenario("language264")
def language264_typed_array_boundaries(ctx):
    """What crosses where: a Float32Array or a BigInt64Array as the result is refused as data, an ArrayBuffer and a
    DataView as before; an ArrayBuffer, a Uint8Array, a Float32Array and an Int32Array are refused as a tool's
    argument, each with its own text. Full Code Mode, so `read` is among the listed tools."""
    _run(ctx, [
        "return new Float32Array([1, 2])",
        "return { values: new BigInt64Array([1n]) }",
        "return new ArrayBuffer(2)",
        "return new DataView(new ArrayBuffer(2))",
        "await tools.read({ path: new ArrayBuffer(2) })",
        "await tools.read({ path: new Uint8Array([1]) })",
        "await tools.read({ path: new Float32Array([1]) })",
        "await tools.read({ path: [new Int32Array([1])] })",
    ], "typed array boundaries", config_extra={"experimental": {"full_codemode": True}})
