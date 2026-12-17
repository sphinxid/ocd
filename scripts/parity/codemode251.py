"""opencode 2.5.1 Code Mode surface: the execute description under 2,048 characters (#69169), sub-calls a failed sibling
or the script's end interrupts recorded as `interrupted` (#68000), a nested call's own metadata on its row (#69288),
`fetch` with `redirect: "manual"` and `"error"` (#69042), tool search over non-ASCII words (#69020), and a top-level
call to a Code Mode tool repaired against its Code Mode input (#69414)."""
import json
import time

from parity.codemode230 import execute
from parity.fullcodemode231 import QUIET
from parity.loop import run_prompt
from parity.plugins import boot
from parity.registry import scenario

FULL = {"experimental": {"full_codemode": True}}


def NO_JOBS(event):
    """QUIET without job updates: where a foreground script's `experimental.job.updated` lands among the usage updates
    is a known timing difference (see `fcm231_tools`)."""
    return QUIET(event) and event.get("type") != "experimental.job.updated"


@scenario("codemode251")
def codemode251_description(ctx):
    """A Code Mode session's first request: the shorter execute description."""
    run_prompt(ctx, [{"text": "Hi."}], llm_full=True)


@scenario("codemode251")
def codemode251_description_full_repl(ctx):
    """The longest execute description: full Code Mode with the REPL ("Persistent REPL: ...")."""
    run_prompt(ctx, [{"text": "Hi."}], config_extra={"experimental": {"full_codemode": True, "codemode_repl": True}},
               llm_full=True)


@scenario("codemode251")
def codemode251_interrupted(ctx):
    """A failing call stops a script while two fetches wait: their rows are `interrupted`, the failed call's `error`;
    then a fetch still pending when the script returns is `interrupted` too."""
    def slow(handler):
        time.sleep(3)
        handler.send_response(200)
        handler.send_header("content-type", "text/plain")
        handler.send_header("content-length", "4")
        handler.end_headers()
        handler.wfile.write(b"late")
    for name in ("a", "b", "c"):
        ctx.mock.routes[f"/slow-{name}"] = slow
    base = f"http://127.0.0.1:{ctx.mock.port}"
    failed = "\n".join([
        f'await Promise.all([fetch("{base}/slow-a"), tools.opencode.session.interrupt({{ sessionID: "ses_missing" }}),',
        f'  fetch("{base}/slow-b")])',
    ])
    pending = "\n".join([
        f'fetch("{base}/slow-c")',
        "return \"left\"",
    ])
    run_prompt(ctx, [
        {"tools": [execute(failed, "call_failed")]},
        {"tools": [execute(pending, "call_pending")]},
        {"text": "Done."},
    ], text="interrupt", config_extra={"permission": {"webfetch": "allow"}}, events=QUIET)


@scenario("codemode251")
def codemode251_row_metadata(ctx):
    """With full Code Mode, a script's rows carry each call's own metadata (an edit's without its `files`, so none), and
    a row with metadata shows the call's whole input (a 17,000-character shell command) where a write's long content
    is still cut; the model's copy of the rows has no metadata."""
    code = "\n".join([
        "await tools.write({ path: \"note.txt\", content: \"alpha\\n\" + \"x\".repeat(20000) })",
        "await tools.edit({ path: \"note.txt\", oldString: \"alpha\", newString: \"beta\" })",
        "const read = await tools.read({ path: \"note.txt\", limit: 1 })",
        "await tools.shell({ command: \"printf %s \" + \"y\".repeat(17000) + \" | wc -c\" })",
        "return typeof read === \"string\" ? read.slice(0, 40) : Object.keys(read)",
    ])
    run_prompt(ctx, [
        {"tools": [execute(code, "call_rows")]},
        {"text": "Done."},
    ], text="rows", config_extra=FULL, events=NO_JOBS)


@scenario("codemode251")
def codemode251_fetch_redirect(ctx):
    """`redirect: "manual"` returns the redirect response with its Location, `"error"` fails on it, and any other
    value follows it, through a 307 to a 301 to the JSON route."""
    base = f"http://127.0.0.1:{ctx.mock.port}"
    ctx.mock.routes["/json"] = (200, {"a": 1})

    def redirect(status, location):
        def route(handler):
            handler.send_response(status)
            handler.send_header("location", location)
            handler.send_header("content-type", "text/plain")
            handler.send_header("content-length", "5")
            handler.end_headers()
            handler.wfile.write(b"moved")
        return route
    ctx.mock.routes["/moved"] = redirect(301, "/json")
    ctx.mock.routes["/hop"] = redirect(307, "/moved")
    code = "\n".join([
        f'const at = (path, redirect) => fetch("{base}" + path, redirect === undefined ? undefined : {{ redirect }})',
        "const show = async (res) => [res.status, res.redirected, res.url.replace(/^http:\\/\\/[^/]+/, \"\"),",
        "  res.headers.get(\"location\"), await res.text()]",
        "const out = []",
        "for (const [path, mode] of [[\"/moved\", \"manual\"], [\"/hop\", \"manual\"], [\"/hop\", \"follow\"],",
        "  [\"/hop\", \"MANUAL\"], [\"/hop\", undefined], [\"/hop\", \"error\"], [\"/json\", \"error\"]])",
        "  out.push(await at(path, mode).then(show, (e) => [e.name, e.message.replace(/http:\\/\\/[^/]+/, \"\")]))",
        "return out",
    ])
    run_prompt(ctx, [
        {"tools": [execute(code, "call_redirects")]},
        {"text": "Done."},
    ], text="redirects", config_extra={"permission": {"webfetch": "allow"}}, events=QUIET)


@scenario("codemode251")
def codemode251_search_non_ascii(ctx):
    """search over plugin tools described in Chinese, French, Japanese, Thai, Russian and German: words from ICU's
    dictionaries, a decomposed accent, other cases."""
    queries = ["记录", "搜索记录", "标签", "cafe\u0301", "CAFÉ", "履歴", "検索", "ไทย", "ภาษา", "сообщения",
               "СООБЩЕНИЯ", "STRASSE", "größe", "notes 搜索"]
    code = "\n".join([
        f"const queries = {json.dumps(queries)}",
        "return queries.map((query) => [query, search({ query, namespace: \"intl\" }).items.map((item) => item.path)])",
    ])
    boot(ctx, ["./plugins/codemode251-plugin"], ["codemode251-plugin"], script=[
        {"tools": [execute(code, "call_search")]},
        {"text": "Done."},
    ])
    sid = ctx.create_session()
    ctx.prompt(sid, "search")
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.record_llm()


@scenario("codemode251")
def codemode251_repair_top_level(ctx):
    """A plugin tool whose Code Mode input adds `detail`: called at the top level with strings and an extra key, it is
    repaired against the Code Mode input (and runs as a Code Mode call), as it is inside a program."""
    args = {"count": "3", "detail": "true", "extra": True}
    boot(ctx, ["./plugins/codemode251-plugin"], ["codemode251-plugin"], script=[
        {"tools": [{"name": "inspect", "id": "call_top", "args": args}]},
        {"tools": [execute("return await tools.inspect({ count: \"4\", detail: \"false\", extra: 1 })", "call_nested")]},
        {"text": "Done."},
    ])
    sid = ctx.create_session()
    ctx.prompt(sid, "inspect")
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.record_events()
    ctx.record_llm()


@scenario("codemode251")
def codemode251_std_import(ctx):
    """psychoscript 0.16's runtime modules (S16): importing `std:fs` names a runtime module this one doesn't provide,
    while bare `std:` is a package."""
    out = []
    for i, spec in enumerate(["std:fs", "std:", "node:fs/promises"]):
        out.append({"tools": [execute(f'import x from "{spec}"\nreturn x', f"call_import_{i}")]})
    run_prompt(ctx, out + [{"text": "Done."}], text="imports")
