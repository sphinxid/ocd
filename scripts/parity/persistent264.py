"""opencode 2.6.4's OpenAI Persistent mode, session side (batch S29 of the 2.6.4 catch-up; #70452, #70814, #70824):
with the `openai` provider's `gpt-6.3-astra` on its `persistent` variant, the session's `openai.persistent-mode`
instruction (`<persistent_mode>`), and the 24-hour deadline and the time recorded before each step as hidden synthetic
messages that go out as developer text; with the variant turned off, the instruction's removal and the notice that the
budget no longer applies.

Compared against the official 2.6.4 binary, on the mock provider only (the `openai` provider's base URL points at it,
over HTTP). The clock and deadline times are masked."""
import re

from parity.registry import scenario

TIME = re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d:\d\d UTC")
BLOCK = re.compile(r'<context key="openai\.persistent-mode">.*?</context>', re.S)
REMOVED = 'The context under "openai.persistent-mode" no longer applies. Disregard it.'
OFF = "The previous reasoning budget and deadline no longer apply."
REMINDER = "openai.persistent-reminder"


def _quiet(event):
    """Events without `session.created` and the instruction hashes, which carry the binary's version and the prompt
    texts other batches of the catch-up port, and the reminders' `session.synthetic` (their texts and state carry the
    clock; `messages` records them masked)."""
    return event.get("type") not in ("session.created", "session.instructions.updated", "session.synthetic")


def _strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, list):
        for item in value:
            yield from _strings(item)
    elif isinstance(value, dict):
        for key, item in value.items():
            if key in ("text", "content", "instructions"):
                yield from _strings(item)


def _mask(value):
    """Times in texts, and the numbers of a reminder's state (its shape is kept)."""
    if isinstance(value, str):
        return TIME.sub("<time>", value)
    if isinstance(value, list):
        return [_mask(item) for item in value]
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            if key == REMINDER and isinstance(item, dict):
                out[key] = {k: ({kk: "<ms>" for kk in v} if isinstance(v, dict) else "<ms>") for k, v in item.items()}
            else:
                out[key] = _mask(item)
        return out
    return value


def _classify(text):
    """What a request item says about Persistent mode, or None."""
    if "<developer_instructions>" in text or "<current_time_reminder>" in text or text == OFF:
        return _mask(text)
    found = [m.group(0) for m in BLOCK.finditer(text)] + ([REMOVED] if REMOVED in text else [])
    return found or None


def _requests(ctx):
    """Each model request: its reasoning options, and in order the items that carry Persistent mode (the instruction
    block, its removal, the reminders) or the prompts and answers."""
    out = []
    for r in ctx.mock.main_requests():
        body = r["body"] if isinstance(r["body"], dict) else {}
        items = []
        if body.get("instructions"):
            found = _classify("\n".join(_strings(body["instructions"])))
            if found:
                items.append({"role": "instructions", "persistent": found})
        for item in body.get("input", []) or []:
            if not isinstance(item, dict):
                continue
            role = item.get("role") or item.get("type")
            text = "\n".join(_strings(item.get("content")))
            found = _classify(text)
            if found:
                items.append({"role": role, "persistent": found})
            elif role in ("user", "assistant") and text in ("Start the task.", "Keep going.", "On it.", "Done."):
                items.append({"role": role, "text": text})
        out.append({"model": body.get("model"), "reasoning": body.get("reasoning"), "include": body.get("include"),
                    "items": items})
    return out


def _messages(ctx, sid, label):
    """The session's messages as types, and the synthetic ones' texts and metadata (masked)."""
    data = ctx.data(f"{label}.raw", "GET", f"/api/session/{sid}/message", record=False)
    items = data.get("items", data) if isinstance(data, dict) else data
    ctx.rec(label, [{"type": m.get("type")} if m.get("type") != "synthetic"
                    else {"type": "synthetic", "text": _mask(m.get("text")), "metadata": _mask(m.get("metadata"))}
                    for m in sorted(items or [], key=lambda m: m.get("id", ""))])


def _select(ctx, sid, variant, label):
    model = {"providerID": "openai", "id": "gpt-6.3-astra"}
    if variant:
        model["variant"] = variant
    ctx.call(label, "POST", f"/api/session/{sid}/model", {"model": model})


@scenario("persistent264")
def persistent264_on_off(ctx):
    """Persistent mode on for a prompt, then off for the next: the requests' `<persistent_mode>` instruction, the
    deadline and time reminders as developer messages ahead of the prompt, the effort turned off, then the
    instruction's removal and the notice that the budget no longer applies; the session's instruction entries after
    each, and its messages (the reminders hidden synthetic messages with their state)."""
    ctx.set_script([{"text": "On it."}, {"text": "Done."}])
    ctx.make_project(config_extra={"model": "openai/gpt-6.3-astra", "providers": {"openai": {
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test", "transport": "http"}}}})
    ctx.start()
    sid = ctx.create_session()
    _select(ctx, sid, "persistent", "model.persistent")
    ctx.prompt(sid, "Start the task.", label="session.prompt.on")
    ctx.call("entries.on", "GET", f"/api/experimental/session/{sid}/instructions/entries")
    _select(ctx, sid, "high", "model.high")
    ctx.prompt(sid, "Keep going.", label="session.prompt.off")
    ctx.call("entries.off", "GET", f"/api/experimental/session/{sid}/instructions/entries")
    _messages(ctx, sid, "messages")
    ctx.rec("requests", _requests(ctx))
    ctx.record_events(filt=_quiet)
