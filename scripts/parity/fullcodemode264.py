"""opencode 2.6.4 full Code Mode follow-ups (opt-in: `experimental.full_codemode`, and `codemode_shell_timeout` for the
shell's timeout): the background wording without `wait` (#69949, #70518), a background script's file results saved
into its job output (#69949), the Code Mode batching line in place of the parallel tool line (#69826), Bun's
ArrayBuffer (#70511) and the Code Mode shell's timeout (#69797)."""
import re

from parity.codemode230 import execute
from parity.codemode264 import _surface
from parity.fullcodemode231 import FLAG
from parity.loop import run_prompt
from parity.registry import scenario

TIMEOUT_FLAG = {"experimental": {"full_codemode": True, "codemode_shell_timeout": True}}

# A 1x1 PNG, written by the script so a read attaches it as an image.
PNG = [
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49,
    0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D,
    0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
]


def _events(event):
    """`_surface`, without `session.usage.updated`, which races a script's `experimental.job.updated` in both
    binaries."""
    return _surface(event) and event.get("type") != "session.usage.updated"


def _first_request(ctx):
    """What the batching line and the shell definition change in the first request, apart from the prompt texts
    other batches port: the system prompt's tool-call guidance lines, the catalog's `tools.shell` block and the
    execute description."""
    body = next(r["body"] for r in ctx.mock.main_requests() if isinstance(r["body"], dict))
    system = "\n".join(m["content"] for m in body.get("messages", []) if m.get("role") == "system"
                       and isinstance(m.get("content"), str))
    shell = re.search(r"tools\.shell\(\{.*?\}\): Promise<\{.*?\}>[^\n]*", system, re.S)
    execute_tool = next((t["function"] for t in body.get("tools", []) or []
                         if t.get("function", {}).get("name") == "execute"), {})
    ctx.rec("first-request", {
        "toolCallLines": [line for line in system.split("\n") if "parallel" in line or "Promise.allSettled" in line
                          or line.startswith(("  ```", "  const [first"))],
        "shell": shell.group(0) if shell else None,
        "execute": execute_tool.get("description"),
    })


def _notice(event):
    data = str(event.get("data", {}))
    return "background-result" in data and "codemode" in data


def _background(ctx, args, call, text):
    """Runs one execute call whose script ends in the background, waits for its notice and the turn it wakes, and
    records the call's receipt, the notice and the requests."""
    ctx.set_script([
        {"tools": [{"name": "execute", "args": args, "id": call}]},
        {"text": "Started."},
        {"text": "Got the result."},
    ])
    ctx.start()
    sid = ctx.create_session()
    mark = len(ctx.server.events)
    ctx.prompt(sid, text, timeout=60)
    ev = ctx.wait_for("session.inbox.enqueued", start=mark, timeout=60, pred=_notice)
    if ev is None:
        ctx.rec("TIMEOUT waiting for the <background-result> message", sid)
    ctx.wait_idle(sid, start=ctx.server.events.index(ev) if ev else None, timeout=60)
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.record_events(filt=_events)
    ctx.record_llm()


# Long enough for the turn that started it to end first in both binaries.
SLOW = "const r = await tools.shell({ command: \"sleep 5; echo late\" })\nreturn \"result: \" + r.output.trim()"


@scenario("fcm264", timeout=180)
def fcm264_background_receipt(ctx):
    """`background: true` starts a script in the background: the receipt says the model will be notified and not to
    poll, sleep, or run it again, and the result arrives as a `<background-result kind="codemode">` notice."""
    ctx.make_project(config_extra=FLAG)
    _background(ctx, {"code": SLOW, "background": True}, "call_bg", "start it in the background")


@scenario("fcm264", timeout=180)
def fcm264_moved_receipt(ctx):
    """A script still running after its `timeout` (300 ms) moves to the background with the same advice."""
    ctx.make_project(config_extra=FLAG)
    _background(ctx, {"code": SLOW, "timeout": 300}, "call_moved", "run the slow script")


@scenario("fcm264", timeout=180)
def fcm264_file_result(ctx):
    """A background script whose result carries an image (a read attaches it): the job saves the file when it finishes
    and names its path in the output, which the notice passes on as is."""
    code = "\n".join([
        f"await Bun.write(\"pixel.png\", new Uint8Array({PNG}))",
        "await tools.read({ path: \"pixel.png\" })",
        "await tools.shell({ command: \"sleep 5\" })",
        "return \"read the pixel\"",
    ])
    ctx.make_project(config_extra=FLAG)
    _background(ctx, {"code": code, "background": True}, "call_file", "read the image in the background")


@scenario("fcm264")
def fcm264_batching_line(ctx):
    """The first request of a full Code Mode session: the system prompt's parallel tool line is the Code Mode batching
    line (`Promise.allSettled`), and the execute description's background line names no `<background-result>`."""
    run_prompt(ctx, [{"text": "Hi."}], config_extra=FLAG, events=_surface, after=lambda ctx, sid: _first_request(ctx))


@scenario("fcm264")
def fcm264_bun_array_buffer(ctx):
    """`BunFile.arrayBuffer()` gives an ArrayBuffer of only the bytes read, and `Bun.write` and a file writer take one;
    what they refuse names it."""
    code = "\n".join([
        "await Bun.write(\"data.bin\", new Uint8Array([1, 0, 255, 2]))",
        "const file = Bun.file(\"data.bin\")",
        "const full = await file.arrayBuffer()",
        "const part = await file.slice(1, 3).arrayBuffer()",
        "const writer = Bun.file(\"part.bin\").writer()",
        "const count = writer.write(part)",
        "await writer.end()",
        "const failure = async (run) => { try { await run() } catch (e) { return e.name + \": \" + e.message } }",
        "return [full instanceof ArrayBuffer, [...new Uint8Array(full)], part.byteLength, new DataView(part).getUint16(0),",
        "  count, await Bun.write(\"copy.bin\", part), [...await Bun.file(\"copy.bin\").bytes()],",
        "  await failure(() => Bun.write(\"x.txt\", { a: 1 })), await failure(() => Bun.file(\"y.txt\").writer().write(5))]",
    ])
    run_prompt(ctx, [
        {"tools": [execute(code, "call_buffer")]},
        {"text": "Done."},
    ], text="buffers", config_extra=FLAG, events=_events)


@scenario("fcm264", timeout=120)
def fcm264_shell_timeout(ctx):
    """With `codemode_shell_timeout`: `tools.shell` lists a `timeout` and its output has no `shellID` or `pid`; a
    command past its timeout is stopped and the call throws with the output so far; 0 is the default."""
    code = "\n".join([
        "const stopped = await tools.shell({ command: \"printf partial; sleep 30\", timeout: 300 }).then(() => \"ran\", (e) => e.message)",
        "const quick = await tools.shell({ command: \"printf quick\", timeout: 0 })",
        "return [stopped, Object.keys(quick), quick.output]",
    ])
    run_prompt(ctx, [
        {"tools": [execute(code, "call_timeout")]},
        {"text": "Done."},
    ], text="time it out", config_extra=TIMEOUT_FLAG, events=_events, after=lambda ctx, sid: _first_request(ctx))
