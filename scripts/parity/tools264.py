"""opencode 2.6.4's tools and shell (batch S1 of the 2.6.4 catch-up): output over the limits keeps both ends with
"[lines a-b of N cut (size); full output saved to …]", a failed call's message too; pipe shells get the
non-interactive environment (`TERM=dumb`, `NO_COLOR`, pagers set to `cat`…); the shell's structured output always
has `truncated`; the `timeout` and grep `literal` texts; the last step keeps its tools and only says it is the last
one; read's media text names the path and type; glob searches a directory named `null`; and `generate_image` saves
every image it gets back and refuses a bad `aspect`.

Compared against the official 2.6.4 binary. No scenario turns on `all` or `machines`."""
import json
import os
import re

from parity import image
from parity.mock import PIXEL
from parity.registry import scenario
from parity.tools245 import SAVED, _tool_results

ENV_NAMES = ["TERM", "NO_COLOR", "COLORTERM", "PAGER", "GIT_PAGER", "GH_PAGER", "GIT_TERMINAL_PROMPT", "GIT_EDITOR",
             "GIT_SEQUENCE_EDITOR", "DEBIAN_FRONTEND", "CARGO_TERM_PROGRESS_WHEN", "PIP_NO_INPUT", "PIP_PROGRESS_BAR",
             "OPENCODE_TERMINAL"]
# `printf` each variable as NAME=<value> or NAME unset, so an empty value and a missing one differ.
ENV_COMMAND = " ; ".join(f'if [ -n "${{{n}+x}}" ]; then printf "%s\\n" "{n}=${n}"; else echo "{n} unset"; fi'
                         for n in ENV_NAMES)
WALL = re.compile(r'"wallTimeSeconds":[0-9.e+-]+')


def _llm_tool_results(ctx):
    """What each binary sent the model for its tool calls, the saved output's path and the wall time left out."""
    out = []
    for request in ctx.mock.main_requests():
        for message in (request.get("body") or {}).get("messages") or []:
            if message.get("role") == "tool":
                content = message.get("content")
                if isinstance(content, str):
                    content = WALL.sub('"wallTimeSeconds":<n>', SAVED.sub("full output saved to <file>]", content))
                out.append(content)
    return out


@scenario("tools264", hold_for_title=0)
def tools264_truncation(ctx):
    """Output over the line limit keeps its first and last lines around "[lines a-b of N cut (size); full output
    saved to …]"; a single long line keeps both ends ("part of"); and a call failing with a message over the limit
    (a malformed input quoted back) is cut the same way."""
    ctx.set_script([
        {"tools": [{"name": "shell", "id": "call_0", "args": {"command": "seq 1 3000"}}]},
        {"tools": [{"name": "shell", "id": "call_1", "args": {"command": "head -c 120000 /dev/zero | tr '\\0' x"}}]},
        {"tools": [{"name": "read", "id": "call_2", "args": {"filePath": 1, "lines": [f"line {i}" for i in range(1, 2401)]}}]},
        {"text": "Done."},
    ])
    ctx.make_project(config_extra={"shell": "/bin/bash", "permission": {"*": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, "run them", wait=False)
    ctx.wait_idle(sid, start=mark)
    results = _tool_results(ctx, sid)
    for result in results:
        if result.get("error"):
            result["error"] = SAVED.sub("full output saved to <file>]", result["error"])
    ctx.rec("results", results)
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))


@scenario("tools264", hold_for_title=0)
def tools264_shell_environment(ctx):
    """A pipe shell's environment (`NON_INTERACTIVE_ENV`: `TERM=dumb`, `NO_COLOR=1`, an empty `COLORTERM`, pagers set
    to `cat`, no git prompts or editors…), and the texts the model is offered: the shell's `timeout` (capped at ten
    minutes) and grep's `literal`."""
    ctx.set_script([
        {"tools": [{"name": "shell", "id": "call_0", "args": {"command": ENV_COMMAND}}]},
        {"text": "Done."},
    ])
    ctx.make_project(config_extra={"shell": "/bin/bash", "permission": {"*": "allow"}})
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, "show the environment", wait=False)
    ctx.wait_idle(sid, start=mark)
    ctx.rec("results", _tool_results(ctx, sid))
    first = (ctx.mock.main_requests() or [{}])[0].get("body") or {}
    offered = {}
    for tool in first.get("tools") or []:
        fn = tool.get("function") or {}
        if fn.get("name") == "shell":
            offered["shell.timeout"] = ((fn.get("parameters") or {}).get("properties") or {}).get("timeout")
        if fn.get("name") == "grep":
            offered["grep.literal"] = ((fn.get("parameters") or {}).get("properties") or {}).get("literal")
    ctx.rec("offered", offered)


@scenario("tools264", hold_for_title=0, timeout=180)
def tools264_shell_structured(ctx):
    """With `full_codemode`, a program reads the shell's structured output: `truncated` is always there, after
    `killed`'s place and before `fullOutputPath`, false for short output and true for output over the limits."""
    code = ("const a = await tools.shell({command: 'echo short'});"
            " const b = await tools.shell({command: 'seq 1 3000'});"
            " return [Object.keys(a), a.truncated, a.exitCode, a.output, Object.keys(b), b.truncated, b.exitCode];")
    ctx.set_script([
        {"tools": [{"name": "execute", "id": "call_0", "args": {"code": code}}]},
        {"text": "Done."},
    ])
    ctx.make_project(config_extra={"shell": "/bin/bash", "permission": {"*": "allow"},
                                   "experimental": {"full_codemode": True}})
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, "run it", wait=False)
    ctx.wait_idle(sid, start=mark, timeout=90)
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))


@scenario("tools264", hold_for_title=0)
def tools264_last_step(ctx):
    """An agent with `steps: 2`: the last step's request keeps the same tools and history with no `tool_choice`, and
    ends with an assistant message saying it is the last step; a tool call there is refused ("Tools are disabled on
    the last step.") and the turn ends without another request."""
    ctx.set_script([
        {"tools": [{"name": "shell", "id": "call_0", "args": {"command": "echo one"}}]},
        {"tools": [{"name": "shell", "id": "call_1", "args": {"command": "echo two"}}]},
        {"text": "Not reached."},
    ])
    ctx.make_project(config_extra={"shell": "/bin/bash", "permission": {"*": "allow"},
                                   "agents": {"build": {"steps": 2}}})
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, "work until the limit", wait=False)
    ctx.wait_idle(sid, start=mark)
    requests = [r.get("body") or {} for r in ctx.mock.main_requests()]
    shape = []
    for body in requests:
        messages = body.get("messages") or []
        shape.append({
            "tool_choice": body.get("tool_choice"),
            "tools": [(t.get("function") or {}).get("name") for t in body.get("tools") or []],
            "roles": [m.get("role") for m in messages],
            "last": messages[-1] if messages else None,
        })
    ctx.rec("requests", shape)
    if len(requests) >= 2:
        first, last = requests[0], requests[1]
        ctx.rec("same-tools", first.get("tools") == last.get("tools"))
        ctx.rec("same-prefix", (first.get("messages") or [])[:1] == (last.get("messages") or [])[:1])
    ctx.rec("results", _tool_results(ctx, sid))


@scenario("tools264", hold_for_title=0)
def tools264_read_glob(ctx):
    """read's media result names the path and type ("Image read successfully: pixel.png [image/png]"), glob searches
    a directory literally named `null` or `undefined`, and grep's literal search matches `|` as text."""
    ctx.set_script([
        {"tools": [{"name": "read", "id": "call_0", "args": {"path": "pixel.png"}}]},
        {"tools": [{"name": "glob", "id": "call_1", "args": {"pattern": "*.txt", "path": "null"}}]},
        {"tools": [{"name": "glob", "id": "call_2", "args": {"pattern": "*.txt", "path": "undefined"}}]},
        {"tools": [{"name": "grep", "id": "call_3", "args": {"pattern": "a|b", "literal": True}}]},
        {"text": "Done."},
    ])
    ctx.make_project(files={"null/inside.txt": "inside\n", "undefined/other.txt": "other\n", "top.txt": "a|b\n",
                            "alt.txt": "a\nb\n"},
                     config_extra={"permission": {"*": "allow"}})
    with open(os.path.join(ctx.project, "pixel.png"), "wb") as f:
        f.write(image.PNG)
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, "look around", wait=False)
    ctx.wait_idle(sid, start=mark)
    ctx.rec("results", _tool_results(ctx, sid))


@scenario("tools264", hold_for_title=0, timeout=240)
def tools264_image_every_image(ctx):
    """`generate_image` with `aspect` and `resolution`: the provider's two images are both saved, the second with
    `-1`; the start notice lists every format; a bad `aspect` fails before any job starts. The model is named:
    without one, 2.6.4 picks the built-in `opencode` provider's image model from its catalog."""
    # Long enough that the job ends after the turn on a loaded machine, so its notice starts a turn of its own.
    ctx.mock.media = [{"delay": 10, "json": {"data": [{"b64_json": PIXEL}, {"b64_json": PIXEL}], "output_format": "png"}}]
    sid = image.open_session(ctx, [
        image.call({"prompt": "two cats", "model": "mock/painter", "path": "pics/cat.jpg", "aspect": "16:9",
                    "resolution": "1K"}),
        image.call({"prompt": "bad", "model": "mock/painter", "aspect": "wide"}),
        {"text": "Started."},
        {"match": 'kind=\\"image\\"', "text": "Your images are ready."},
    ])
    ctx.prompt(sid, "draw two cats", timeout=60)
    image.wait_notice(ctx, sid, 4)
    ctx.rec("llm.tool-results", _llm_tool_results(ctx))
    image.record_media(ctx)
    saved = {}
    for dirpath, _, names in os.walk(os.path.join(ctx.project, "pics")):
        for name in sorted(names):
            saved[os.path.relpath(os.path.join(dirpath, name), ctx.project)] = os.path.getsize(os.path.join(dirpath, name))
    ctx.rec("files", saved)
    _, page = ctx.call("messages", "GET", f"/api/session/{sid}/message", record=False)
    notices = []
    for message in (page or {}).get("data", []):
        text = json.dumps(message)
        if "background-result" in text and message.get("type") in ("synthetic", "user"):
            notices.append(message.get("text") or message.get("content"))
    ctx.rec("notices", notices)
