"""opencode 2.4.6 Code Mode surface: the `classify` tool (`opencode.tool.classify`, Code Mode only, registered while a
decision model is available) with its input decoding, model choice and errors; `opencode.models` with
`type: "decision"`; `opencode.session.interrupt` in every Code Mode session (no longer behind `full_codemode`); the
new execute description; and a function converted to its source text (psychoscript 0.15.0)."""
from parity.codemode230 import execute
from parity.image import providers, record_media
from parity.loop import run_prompt
from parity.registry import scenario

SYSTEM_ONE = {
    "model": "jev-1.13", "id": "dec_1", "provider": "typesafe",
    "answers": {
        "apology": {"type": "noul", "noul": 0.9},
        "rating": {"type": "choice", "choice": "5", "probabilities": {"5": 0.7, "1": 0.3}, "confidence": 0.7},
        "tone": {"type": "score", "score": 1.4, "probabilities": {"0": 0.1, "1": 0.4, "2": 0.5}, "confidence": 0.5},
    },
    "usage": {"input_tokens": 40, "output_tokens": 3, "cost": 0.0004},
}


def _decisions(ctx):
    return {"providers": providers(ctx.mock.port, decision_models={"jev": {"name": "Jev", "type": "decision"}})}


@scenario("codemode246")
def codemode246_catalog(ctx):
    """A Code Mode session's whole first request (system prompt, Code Mode catalog, execute description and tool list)
    with a decision model configured: `classify` is listed, and so is `opencode.session` without `full_codemode`."""
    run_prompt(ctx, [{"text": "Hi."}], config_extra=_decisions(ctx), llm_full=True)


@scenario("codemode246")
def codemode246_catalog_without_decisions(ctx):
    """The same request with only a chat model configured: no `classify`."""
    run_prompt(ctx, [{"text": "Hi."}], llm_full=True)


@scenario("codemode246")
def codemode246_classify(ctx):
    """`tools.classify` from a script: a predicate, a numeric choice and a score about one JSON object (the decision
    request and the answers keyed by name), a named model, the three model errors and a refused question; then
    `opencode.models({ type: "decision" })`."""
    ctx.mock.media = [{"match": '"jev"', "json": SYSTEM_ONE}, {"match": '"jev"', "json": SYSTEM_ONE}]
    classify = "\n".join([
        "const questions = [",
        '  { type: "predicate", name: "apology", instructions: "The reply apologizes.", extra: 1 },',
        '  { type: "choice", name: "rating", instructions: "The rating.", choices: [{ value: 5 }, { value: 1 }] },',
        '  { type: "score", name: "tone", instructions: "How warm?", levels: [{ label: "cold" }, { label: "neutral" }, { label: "warm" }] },',
        "]",
        'const first = await tools.classify({ input: { stars: 5, text: "Sorry, refunding you now." }, questions })',
        'const named = await tools.classify({ input: "Sorry.", questions, model: "deciders/jev" })',
        "const errors = []",
        'for (const model of ["jev", "mock/m1", "deciders/nope"])',
        '  try { await tools.classify({ input: "x", questions, model }) } catch (e) { errors.push(e.message) }',
        'try { await tools.classify({ input: "x", questions: ["Is it a bug?"] }) } catch (e) { errors.push(e.message) }',
        "return { first, named, errors }",
    ])
    models = 'return await tools.opencode.models({ type: "decision" })'
    run_prompt(ctx, [
        {"tools": [execute(classify, "call_classify")]},
        {"tools": [execute(models, "call_models")]},
        {"text": "Done."},
    ], text="classify", config_extra=_decisions(ctx))
    record_media(ctx)


@scenario("codemode246")
def codemode246_interrupt(ctx):
    """`opencode.session.interrupt` without `full_codemode`: interrupting the calling session is refused, an unknown
    session fails."""
    code = "\n".join([
        "const out = []",
        'for (const sessionID of [undefined, "ses_missing"])',
        "  try { out.push(await tools.opencode.session.interrupt(sessionID ? { sessionID } : {})) } catch (e) { out.push(e.message) }",
        "return out",
    ])
    run_prompt(ctx, [{"tools": [execute(code, "call_interrupt")]}, {"text": "Done."}], text="interrupt")


@scenario("codemode246")
def codemode246_function_source(ctx):
    """A function made into a string gives its source text; a built-in `function name() { [native code] }`."""
    code = "\n".join([
        "const f = (a, b) => a + b",
        "class A { m() { return 1 } }",
        "return [String(f), `${new A().m}`, [f].join(), new Error(f).message, Object.keys({ [f]: 1 }), String(Math.max),",
        "  String(f.bind(null))]",
    ])
    run_prompt(ctx, [{"tools": [execute(code, "call_source")]}, {"text": "Done."}], text="source")
