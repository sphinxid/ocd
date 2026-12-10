"""2.4.5's opt-in `mcp_skills` (an `experimental` flag, off by default as in a release build). 2.4.6 removed
`model_speeds` (#68766), and with it this group's speed scenarios.

MCP Skills: a server offering the io.modelcontextprotocol/skills extension lists its skills as `<server>:<skill>`;
the skill tool, `read` on `skill://`, the skill file route and skill activation load them from the server, checking
each file against the digest it listed; `<server>:<SKILL.md uri>` names a skill the server confirms without listing
it. The server is `fake_mcp_modern.py --skills`."""
import os
import sys
import time
import urllib.parse

from parity.mcp243 import _settled
from parity.registry import scenario

HERE = os.path.dirname(os.path.abspath(__file__))
FAKE = os.path.join(HERE, "fake_mcp_modern.py")


def _server(*args):
    return {"type": "local", "command": [sys.executable, FAKE, "--skills", *args], "codemode": False,
            "timeout": {"startup": 10000}}


def _config(flag, *args):
    extra = {"mcp": {"servers": {"team": _server(*args)}}, "permission": {"*": "allow"}}
    if flag:
        extra["experimental"] = {"mcp_skills": True}
    return extra


def _skills(ctx):
    _, data = ctx.call("skills", "GET", f"/api/skill?directory={urllib.parse.quote(ctx.project)}", record=False)
    items = data.get("data", data) if isinstance(data, dict) else data
    return [s for s in items or [] if isinstance(s, dict) and ":" in (s.get("id") or "")]


def _listed(ctx, want, timeout=20):
    """The MCP skills once `want` of them are listed (or whatever is listed when the time is up)."""
    deadline = time.time() + timeout
    while True:
        found = _skills(ctx)
        if len(found) >= want or time.time() > deadline:
            return found
        time.sleep(0.25)


def _tool_outputs(ctx, sid):
    _, data = ctx.call("messages", "GET", f"/api/session/{sid}/message", record=False)
    out = []
    for message in (data or {}).get("data", []) if isinstance(data, dict) else []:
        for part in message.get("content") or []:
            if part.get("type") != "tool":
                continue
            state = part.get("state") or {}
            out.append({"tool": part.get("tool") or part.get("name"), "status": state.get("status"),
                        "input": state.get("input"), "output": state.get("output"), "error": state.get("error")})
    return out


def _skill_text(ctx):
    """Each model request's mention of the MCP skills: the skill tool's description and the system prompt lines
    naming `team:`."""
    out = []
    for r in ctx.mock.main_requests():
        body = r["body"] if isinstance(r["body"], dict) else {}
        lines = []
        for tool in body.get("tools") or []:
            fn = tool.get("function") or tool
            if fn.get("name") == "skill":
                lines += [line for line in (fn.get("description") or "").splitlines() if "team:" in line]
        for m in body.get("messages") or []:
            if m.get("role") == "system":
                content = m.get("content")
                text = content if isinstance(content, str) else " ".join(
                    c.get("text", "") for c in content or [] if isinstance(c, dict))
                lines += [line for line in text.splitlines() if "team:" in line]
        out.append(lines)
    return out


def _files(ctx, label, skill, files):
    for name in files:
        ctx.call(f"{label}.{name}", "GET", f"/api/experimental/skill/{urllib.parse.quote(skill, safe=':')}/file/{name}")


def call(name, args, id):
    return {"name": name, "args": args, "id": id}


@scenario("optmcp245", timeout=180)
def optmcp245_skills(ctx):
    """`mcp_skills` on: the listing, the skill file route, the skill tool (listed and confirmed-only skills),
    `read` on a skill's files and activating it."""
    ctx.set_script([
        {"tools": [call("skill", {"id": "team:deploy"}, "call_listed")]},
        {"tools": [call("read", {"path": "skill://team:deploy/scripts/run.sh"}, "call_file")]},
        {"tools": [call("read", {"path": "skill://team:deploy/nope.md"}, "call_missing")]},
        {"tools": [call("skill", {"id": "team:skill://billing/disputes/SKILL.md"}, "call_confirmed")]},
        {"tools": [call("skill", {"id": "team:skill://billing/none/SKILL.md"}, "call_unconfirmed")]},
        {"text": "Done."},
    ])
    ctx.make_project(config_extra=_config(True))
    ctx.start()
    sid = ctx.create_session()
    ctx.rec("skills", _listed(ctx, 1))
    _files(ctx, "file", "team:deploy", ["SKILL.md", "scripts/run.sh", "missing.md"])
    ctx.prompt(sid, "use the skills", timeout=90)
    ctx.rec("tools", _tool_outputs(ctx, sid))
    ctx.rec("skills.after", [s.get("id") for s in _skills(ctx)])
    ctx.call("activate", "POST", f"/api/experimental/session/{sid}/skill", {"id": "team:deploy", "resume": False})
    ctx.call("activate.unknown", "POST", f"/api/experimental/session/{sid}/skill", {"id": "team:nope", "resume": False})
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.rec("llm.skills", _skill_text(ctx))
    ctx.record_llm()


@scenario("optmcp245", timeout=120)
def optmcp245_skills_off(ctx):
    """`mcp_skills` off (the default): the same server's skills are neither asked for nor listed."""
    wire = os.path.join(ctx.work, "wire.log")
    ctx.set_script([])
    ctx.make_project(config_extra=_config(False, f"--wire-log={wire}"))
    if os.path.exists(wire):
        os.remove(wire)
    ctx.start()
    ctx.create_session()
    ctx.rec("servers", {name: s["status"]["status"] for name, s in _settled(ctx).items()})
    time.sleep(1.0)
    ctx.rec("skills", _skills(ctx))
    _files(ctx, "file", "team:deploy", ["SKILL.md"])
    try:
        with open(wire) as f:
            methods = sorted({m for m in f.read().splitlines() if m.startswith(("skills/", "resources/"))})
    except OSError:
        methods = None
    ctx.rec("wire.skills", methods)


@scenario("optmcp245", timeout=150)
def optmcp245_skills_tampered(ctx):
    """A skill file that no longer matches its listed digest: the file route and `read` refuse it."""
    ctx.set_script([
        {"tools": [call("read", {"path": "skill://team:deploy/scripts/run.sh"}, "call_file")]},
        {"tools": [call("skill", {"id": "team:deploy"}, "call_skill")]},
        {"text": "Done."},
    ])
    tamper = os.path.join(ctx.state, "tamper")
    ctx.make_project(config_extra=_config(True, f"--tamper={tamper}"))
    with open(tamper, "w") as f:
        f.write("on")
    ctx.start()
    sid = ctx.create_session()
    ctx.rec("skills", [s.get("id") for s in _listed(ctx, 1)])
    _files(ctx, "file", "team:deploy", ["SKILL.md", "scripts/run.sh"])
    ctx.prompt(sid, "read it", timeout=90)
    ctx.rec("tools", _tool_outputs(ctx, sid))
