"""opencode 2.5.1's instruction state at fork and revert boundaries (#69000, batch S1 of the 2.5.1 catch-up). An
instruction update notice records the delta it applied (`metadata.instructionDelta`); a fork starts from the parent's
instruction state at its boundary, so its request starts as the parent's did; a fork from before the parent's last
compaction starts from the newest values with the copied notices hidden; a committed revert keeps the baseline and
narrates the removed updates again. The changing instruction is a session context entry
(`PUT /api/experimental/session/{id}/instructions/entries/{key}`), whose hashes don't depend on the project path."""
import re

from parity.registry import scenario

TEXT = lambda t="Done.": {"text": t}  # noqa: E731
CONTEXT = re.compile(r'<context key="ctx">.*?</context>', re.S)


def _content(m):
    c = m.get("content")
    if isinstance(c, list):
        return "\n".join(p.get("text", "") for p in c if isinstance(p, dict))
    return c


def _record_llm(ctx, label="llm"):
    """Each request the mock got: the context entries its system prompt carries, then the conversation after the
    system prompt (instruction notices included). The rest of the system prompt and the tools are other batches'."""
    out = []
    for r in ctx.mock.main_requests():
        body = r["body"]
        if not isinstance(body, dict):
            out.append(body)
            continue
        msgs = body.get("messages", [])
        lead = 0
        while lead < len(msgs) and msgs[lead].get("role") == "system":
            lead += 1
        system = "\n".join(_content(m) or "" for m in msgs[:lead])
        out.append({"system.context": CONTEXT.findall(system),
                    "messages": [{"role": m.get("role"), "content": _content(m)} for m in msgs[lead:]]})
    ctx.rec(label, out)


def _setup(ctx, turns):
    ctx.set_script([TEXT(f"Answer {i}.") for i in range(turns)])
    ctx.make_project(config_extra={"permission": {"execute": "deny"}})
    ctx.start()
    ctx.booted()
    return ctx.create_session(title="Fixed")


def _context(ctx, sid, value, label):
    if value is None:
        ctx.call(f"{label}.remove", "DELETE", f"/api/experimental/session/{sid}/instructions/entries/ctx")
    else:
        ctx.call(label, "PUT", f"/api/experimental/session/{sid}/instructions/entries/ctx", {"value": value})


def _users(ctx, sid):
    _, msgs = ctx.call("messages", "GET", f"/api/session/{sid}/message", record=False)
    return {m["text"]: m["id"] for m in (msgs or {}).get("data", []) if m.get("type") == "user"}


def _revert(ctx, sid, message, label):
    ctx.call(f"{label}.stage", "POST", f"/api/session/{sid}/revert/stage", {"messageID": message})
    ctx.call(f"{label}.commit", "POST", f"/api/session/{sid}/revert/commit")


@scenario("instructions251", hold_for_title=0)
def instructions251_fork_and_revert(ctx):
    """Three prompts with the context changing before the second and the third; a fork before the second prompt
    (its messages, then its request: the parent's prompt and history, then the newest change and its own prompt);
    then the parent reverted to the second prompt and prompted again (the removed change is sent again)."""
    sid = _setup(ctx, 6)
    _context(ctx, sid, "Initial context", "context.initial")
    ctx.prompt(sid, "First")
    _context(ctx, sid, "Changed context", "context.changed")
    ctx.prompt(sid, "Second")
    _context(ctx, sid, "Latest context", "context.latest")
    ctx.prompt(sid, "Third")
    users = _users(ctx, sid)
    ctx.call("parent.messages", "GET", f"/api/session/{sid}/message")
    fork = ctx.data("fork", "POST", f"/api/session/{sid}/fork", {"before": users["Second"]})
    ctx.call("fork.messages", "GET", f"/api/session/{fork['id']}/message")
    ctx.prompt(fork["id"], "Forked")
    ctx.call("fork.messages.after", "GET", f"/api/session/{fork['id']}/message")
    _revert(ctx, sid, users["Second"], "revert")
    ctx.prompt(sid, "Fourth")
    ctx.call("parent.messages.after", "GET", f"/api/session/{sid}/message")
    _record_llm(ctx)


@scenario("instructions251", hold_for_title=0)
def instructions251_fork_before_compaction(ctx):
    """A fork from before the parent's last compaction: the parent's state at the boundary predates its epoch, so
    the fork's request carries the newest context in its system prompt and none of the copied notices."""
    sid = _setup(ctx, 6)
    _context(ctx, sid, "Initial context", "context.initial")
    ctx.prompt(sid, "First")
    _context(ctx, sid, "Changed context", "context.changed")
    ctx.prompt(sid, "Second")
    users = _users(ctx, sid)
    mark = len(ctx.server.events)
    ctx.call("compact", "POST", f"/api/session/{sid}/compact", {})
    ctx.wait_idle(sid, start=mark)
    _context(ctx, sid, "Latest context", "context.latest")
    ctx.prompt(sid, "Third")
    fork = ctx.data("fork", "POST", f"/api/session/{sid}/fork", {"before": users["Second"]})
    ctx.prompt(fork["id"], "Forked")
    ctx.call("fork.messages", "GET", f"/api/session/{fork['id']}/message")
    _record_llm(ctx)


@scenario("instructions251", hold_for_title=0)
def instructions251_revert_removal_and_agent(ctx):
    """A revert that leaves an update behind narrates the source's removal again; reverting between entering and
    leaving the plan agent keeps entering it and sends leaving it again."""
    sid = _setup(ctx, 8)
    ctx.prompt(sid, "First")
    _context(ctx, sid, "Entered mode", "context.entered")
    ctx.prompt(sid, "Second")
    _context(ctx, sid, None, "context")
    ctx.prompt(sid, "Third")
    users = _users(ctx, sid)
    _revert(ctx, sid, users["Second"], "revert")
    ctx.prompt(sid, "Fourth")

    other = ctx.create_session("create.agent", title="Agent")
    ctx.prompt(other, "First")
    ctx.call("agent.plan", "POST", f"/api/session/{other}/agent", {"agent": "plan"})
    ctx.prompt(other, "Second")
    ctx.call("agent.build", "POST", f"/api/session/{other}/agent", {"agent": "build"})
    ctx.prompt(other, "Third")
    users = _users(ctx, other)
    _revert(ctx, other, users["Second"], "agent.revert")
    ctx.prompt(other, "Fourth")
    ctx.call("agent.messages", "GET", f"/api/session/{other}/message")
    _record_llm(ctx)
