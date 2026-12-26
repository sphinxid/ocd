"""opencode 2.6.7's Code Mode and tool fixes (batch S7 of the 2.6.7 catch-up): `read`'s `limit` is positive in the
schema (`exclusiveMinimum: 0`, #73502), so `limit: 0` fails validation before permissions; the reworded `fetch`
line of `execute`'s description, plain and full (#74742); an empty enum renders `never` in a signature (#74435); an
UnknownTool diagnostic never suggests the very name it rejects (#74479); and web search's configuration errors
(#70497), here "Web search is disabled…" after the consent form's "Disable web search".

Compared against the official 2.6.7 binary. Not observable here: "No web search provider is configured…" (with no
provider, or with web search off, the tool isn't offered and a call fails as an unknown tool, as the two
`websearch_*` scenarios record; the consent form only accepts listed providers), the hosted provider's 402 text (it
needs a Console sign-in) and subagents not inheriting a `persistent` variant (the mock provider declares none): ocd's
own tests cover those. No scenario turns on `all` or `machines`."""
import json
import os
import sys
import time

from parity.codemode230 import execute
from parity.registry import scenario
from parity.tools245 import _tool_results
from parity.tools264 import _llm_tool_results

HERE = os.path.dirname(os.path.abspath(__file__))


def _offered(ctx, names):
    """The first request's definitions of the named tools (`None` for a tool it doesn't offer)."""
    first = (ctx.mock.main_requests() or [{}])[0].get("body") or {}
    found = {}
    for tool in first.get("tools") or []:
        fn = tool.get("function") or {}
        if fn.get("name") in names:
            found[fn["name"]] = {"description": fn.get("description"), "parameters": fn.get("parameters")}
    return {name: found.get(name) for name in names}


def _run(ctx, script, text, config_extra=None, files=None, during=None):
    ctx.set_script(script)
    ctx.make_project(files=files, config_extra=config_extra)
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, text, wait=False)
    if during:
        during(ctx, sid, mark)
    ctx.wait_idle(sid, start=mark, timeout=90)
    return sid


def _mcp_connected(ctx, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        _, _, data = ctx.server.request("GET", f"/api/mcp?directory={ctx.project}",
                                        headers={"x-opencode-directory": ctx.project})
        if "connected" in json.dumps(data):
            return
        time.sleep(0.2)


@scenario("tools267", hold_for_title=0)
def tools267_definitions(ctx):
    """The definitions the model is offered: `read` (its `limit` has `exclusiveMinimum: 0`) and `execute` (the
    reworded `fetch` line); `read` with `limit: 0` fails validation, quoting the arguments, without asking."""
    sid = _run(ctx, [
        {"tools": [{"name": "read", "id": "call_zero", "args": {"path": "a.txt", "limit": 0}}]},
        {"text": "Done."},
    ], "read it", files={"a.txt": "alpha\n"})
    ctx.rec("offered", _offered(ctx, ["read", "execute"]))
    ctx.rec("results", _tool_results(ctx, sid))
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))


@scenario("tools267", hold_for_title=0, timeout=180)
def tools267_codemode(ctx):
    """Full Code Mode: the full `execute` description; `read`'s signature (`@integer @exclusiveMinimum 0`) and a
    `limit: 0` call; an MCP tool whose input has an empty enum (`choice: never`); and a walk over
    "tools.read".split(".") that lands on `tools.tools.read`, whose UnknownTool message quotes the attempt as an
    expression instead of repeating the suggestion."""
    server = os.path.join(HERE, "fake_mcp.py")
    mcp = {"fake": {"type": "local", "command": [sys.executable, server, "--never"], "timeout": {"startup": 10000}}}
    code = "\n".join([
        "const found = (query) => search(query).items.slice(0, 3).map((item) => [item.path, item.signature])",
        "const zero = await tools.read({ path: 'a.txt', limit: 0 }).then(() => 'ran', (e) => e.message)",
        "let fn = tools",
        "for (const segment of 'tools.read'.split('.')) fn = fn[segment]",
        "const walk = await Promise.resolve().then(() => fn({ path: 'a.txt' })).then(() => 'ran', (e) => e.message)",
        "return { read: found('read'), pick: found('pick'), zero, walk }",
    ])

    def connected(ctx, sid, mark):
        _mcp_connected(ctx)

    _run(ctx, [
        {"tools": [execute(code, "call_code")]},
        {"text": "Done."},
    ], "run it", files={"a.txt": "alpha\n"}, during=connected,
        config_extra={"permission": {"*": "allow"}, "mcp": {"servers": mcp},
                      "experimental": {"full_codemode": True}})
    ctx.rec("offered", _offered(ctx, ["execute"]))
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))


@scenario("tools267", hold_for_title=0)
def tools267_websearch_none(ctx):
    """No web search provider (a `websearch.use` policy denies them all): the tool isn't offered, and a call the
    model makes anyway fails as an unknown tool."""
    sid = _run(ctx, [
        {"tools": [{"name": "websearch", "id": "call_search", "args": {"query": "effect"}}]},
        {"text": "Done."},
    ], "search", config_extra={"permission": {"*": "allow"},
                               "policies": [{"action": "websearch.use", "resource": "*", "effect": "deny"}]})
    ctx.rec("offered", _offered(ctx, ["websearch"]))
    ctx.rec("results", _tool_results(ctx, sid))
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))


@scenario("tools267", hold_for_title=0)
def tools267_websearch_disabled(ctx):
    """`websearch: false`: the tool isn't offered, and a call the model makes anyway fails as an unknown tool."""
    sid = _run(ctx, [
        {"tools": [{"name": "websearch", "id": "call_search", "args": {"query": "effect"}}]},
        {"text": "Done."},
    ], "search", config_extra={"permission": {"*": "allow"}, "websearch": False})
    ctx.rec("offered", _offered(ctx, ["websearch"]))
    ctx.rec("results", _tool_results(ctx, sid))
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))


@scenario("tools267", hold_for_title=0)
def tools267_websearch_consent_disable(ctx):
    """No provider chosen yet: the call asks which to use, the user picks "Disable web search", and the model is told
    web search is disabled (nothing is searched)."""
    def answer(ctx, sid, mark):
        ev = ctx.wait_for("form.created", start=mark, timeout=30)
        if not ev:
            ctx.rec("form", None)
            return
        form = ev["data"]["form"]
        ctx.rec("form", {"title": form.get("title"), "fields": form.get("fields"), "metadata": form.get("metadata")})
        ctx.call("form.reply", "POST", f"/api/session/{sid}/form/{form['id']}/reply", {"answer": {"choice": "disable"}})

    sid = _run(ctx, [
        {"tools": [{"name": "websearch", "id": "call_search", "args": {"query": "effect"}}]},
        {"text": "Done."},
    ], "search", config_extra={"permission": {"*": "allow"}}, during=answer)
    ctx.rec("results", _tool_results(ctx, sid))
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))
