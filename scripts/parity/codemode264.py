"""opencode 2.6.4 Code Mode surface: the catalog as blocks (#68798), the `sessionID` global in place of the
`opencode:///api/session/current` alias (#70429), offered direct tools callable inside `execute` (#69434), the list of
calls that already ran when a script fails (#69795), and the expected input named on an invalid call (#69165)."""
from parity.codemode230 import execute
from parity.codemode251 import NO_JOBS
from parity.fullcodemode231 import QUIET
from parity.loop import run_prompt
from parity.registry import scenario


def _surface(event):
    """QUIET without `session.created` (it carries the binary's version) and the instructions' hashes, whose 2.6.4
    prompt texts and pinned tools other batches of the catch-up port."""
    return QUIET(event) and event.get("type") not in ("session.created", "session.instructions.updated")


@scenario("codemode264")
def codemode264_catalog(ctx):
    """A Code Mode session's first request: the execute description with its `sessionID` line, and the catalog's
    blocks (the search-first header, pinned signatures, the other top-level tools, the namespaces)."""
    run_prompt(ctx, [{"text": "Hi."}], llm_full=True, events=_surface)


@scenario("codemode264")
def codemode264_catalog_full(ctx):
    """With full Code Mode: the pinned built-ins listed with their signatures and the full execute description."""
    run_prompt(ctx, [{"text": "Hi."}], config_extra={"experimental": {"full_codemode": True}}, llm_full=True,
               events=lambda event: NO_JOBS(event) and _surface(event))


@scenario("codemode264")
def codemode264_session_id(ctx):
    """`sessionID` is the calling session's ID, alongside input blocks; `opencode:///api/session/current` is now just
    a path, asked for as such."""
    code = "\n".join([
        "// @input: note <<'END'",
        "hello",
        "END",
        "const ask = await fetch(\"opencode:///api/session/current\").then(() => \"sent\", (e) => e.message)",
        "return [inputs.note, typeof sessionID, sessionID.startsWith(\"ses_\"), sessionID.length, ask]",
    ])
    run_prompt(ctx, [
        {"tools": [execute(code, "call_sid")]},
        {"text": "Done."},
    ], text="session", config_extra={"permission": {"webfetch": "allow"}}, events=_surface)


@scenario("codemode264")
def codemode264_direct_tools(ctx):
    """A script calls `glob`, a direct tool the request offers, by its ID; it stays out of `tools` and `search`, and a
    tool the request doesn't offer (`patch`, hidden from this model) is unknown."""
    code = "\n".join([
        "const found = await tools.glob({ pattern: \"*.txt\" })",
        "const missing = await tools.patch({ patchText: \"\" }).then(() => \"ran\", (e) => e.message)",
        "return [Object.keys(tools).includes(\"glob\"), search(\"glob\").items.length, typeof found, missing]",
    ])
    run_prompt(ctx, [
        {"tools": [execute(code, "call_direct")]},
        {"text": "Done."},
    ], text="direct", files={"a.txt": "a\n", "b.txt": "b\n"}, events=_surface)


@scenario("codemode264")
def codemode264_ran_calls(ctx):
    """A failed script lists the calls that already ran: after a failing call (with its `Failed call:` line), and
    after a program error."""
    failing = "\n".join([
        "await tools.opencode.models({})",
        "await tools.opencode.session.interrupt({ sessionID: \"ses_missing\" })",
    ])
    thrown = "\n".join([
        "await tools.opencode.models({})",
        "await tools.opencode.models({ type: \"decision\" })",
        "null.x",
    ])
    run_prompt(ctx, [
        {"tools": [execute(failing, "call_failing")]},
        {"tools": [execute(thrown, "call_thrown")]},
        {"text": "Done."},
    ], text="ran", events=_surface)


@scenario("codemode264")
def codemode264_expected_input(ctx):
    """An invalid Code Mode call's error names the expected input as TypeScript; the same call made directly
    doesn't."""
    code = "return await tools.opencode.worktree_create({ name: 5 }).catch((e) => e.message)"
    run_prompt(ctx, [
        {"tools": [execute(code, "call_invalid")]},
        {"tools": [{"name": "glob", "id": "call_direct_invalid", "args": {"pattern": 5}}]},
        {"text": "Done."},
    ], text="invalid", events=_surface)
