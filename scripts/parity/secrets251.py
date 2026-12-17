"""opencode 2.5.1's write-only environment secrets (batch S11 of the 2.5.1 catch-up), opt-in only: `env_secrets` has to
be named (`OPENCODE_FLAGS=env_secrets` or `experimental.env_secrets`; `all` leaves it off). The store and its routes
(`experimental.secret.list/set/remove`) with `env_secret.updated`; values injected into shell commands and scrubbed
from shell output (tool results, `shell.output` pages, the user's `!` commands) and from every other tool's result and
failure; `request_secret` and its form; the `core/secrets` instructions; and nothing of it with the flag off.

Every secret here is a throwaway value. No scenario turns on `machines`."""
import json
import os
import time

from parity.registry import scenario

SECRET = "/api/experimental/secret"
GLOBAL_VALUE = "sk_parity_global_0123456789"
PROJECT_VALUE = "sk_parity_project_9876543210"
ROTATED_VALUE = "sk_parity_rotated_5555555555"
VALUES = (GLOBAL_VALUE, PROJECT_VALUE, ROTATED_VALUE)


def _boot(ctx, script=None, files=None, flags="env_secrets", config_extra=None):
    ctx.set_script(script or [])
    if flags:
        ctx.env_extra["OPENCODE_FLAGS"] = flags
    ctx.make_project(files=files, config_extra=config_extra)
    ctx.start()
    ctx.booted()


def _project_id(ctx):
    location = ctx.data("location", "GET", f"/api/location?directory={ctx.project}")
    return ((location or {}).get("project") or {}).get("id")


def _summary(item):
    """A secret summary without its times (each run's clock), which only have to be ordered."""
    if not isinstance(item, dict):
        return item
    out = {k: v for k, v in item.items() if k not in ("timeCreated", "timeUpdated")}
    if "timeCreated" in item:
        out["times"] = "ordered" if item["timeUpdated"] >= item["timeCreated"] > 0 else [item["timeCreated"], item["timeUpdated"]]
    return out


def _secret(ctx, label, method, path, body=None, **kw):
    """A secret route's answer, with times reduced and a check that no stored value comes back."""
    status, data = ctx.call(label, method, path, body, record=False, **kw)
    text = json.dumps(data)
    if isinstance(data, dict) and isinstance(data.get("data"), list):
        data = {**data, "data": [_summary(i) for i in data["data"]]}
    elif isinstance(data, dict) and isinstance(data.get("data"), dict):
        data = {**data, "data": _summary(data["data"])}
    ctx.rec(label, {"status": status, "body": data, "leaks": [v for v in VALUES if v in text]})
    return status, data


def _updates(ctx):
    ctx.rec("env_secret.updated", [{"keys": sorted(e), "location": e.get("location"), "data": e.get("data")}
                                   for e in ctx.events() if e.get("type") == "env_secret.updated"])


@scenario("secrets251", hold_for_title=0)
def secrets251_routes(ctx):
    """`OPENCODE_FLAGS=env_secrets`: the store's routes. Empty lists; a global and a project secret of one name; the
    project's rotated (same ID); every list filter; the refusals (a reserved name, a project secret without its
    project, a global one with a project, an unknown project), each a 400 `env_secret_invalid` naming its field; a
    removal, a removal of nothing (204, no event); `env_secret.updated` for each change, never with a value."""
    _boot(ctx)
    pid = _project_id(ctx)
    ctx.rec("project.known", bool(pid))
    _secret(ctx, "list.empty", "GET", SECRET)
    _secret(ctx, "list.empty.project", "GET", f"{SECRET}?projectID={pid}")
    _secret(ctx, "set.global", "PUT", SECRET, {"name": "PARITY_API_KEY", "value": GLOBAL_VALUE, "scope": "global"})
    _, created = _secret(ctx, "set.project", "PUT", SECRET,
                         {"name": "PARITY_API_KEY", "value": PROJECT_VALUE, "scope": "project", "projectID": pid})
    _, rotated = _secret(ctx, "set.rotate", "PUT", SECRET,
                         {"name": "PARITY_API_KEY", "value": ROTATED_VALUE, "scope": "project", "projectID": pid})
    ctx.rec("rotate.keeps.id", ((created or {}).get("data") or {}).get("id") == ((rotated or {}).get("data") or {}).get("id"))
    _secret(ctx, "set.same-value", "PUT", SECRET,
            {"name": "PARITY_API_KEY", "value": ROTATED_VALUE, "scope": "project", "projectID": pid})
    _secret(ctx, "set.other", "PUT", SECRET, {"name": "A_FIRST", "value": "short", "scope": "global"})
    for label, query in [
        ("list", ""),
        ("list.project", f"?projectID={pid}"),
        ("list.global", "?scope=global"),
        ("list.scope-project", "?scope=project"),
        ("list.scope-project.id", f"?scope=project&projectID={pid}"),
        ("list.global.id", f"?scope=global&projectID={pid}"),
        ("list.other-project", "?projectID=prj_000000000000aaaaaaaaaaaaaa"),
    ]:
        _secret(ctx, label, "GET", f"{SECRET}{query}")
    for label, body in [
        ("refuse.reserved", {"name": "PATH", "value": "/evil/bin", "scope": "global"}),
        ("refuse.reserved.opencode", {"name": "OPENCODE_FLAGS", "value": "all-flags", "scope": "project", "projectID": pid}),
        ("refuse.no-project", {"name": "MY_KEY", "value": "secret_value_1234", "scope": "project"}),
        ("refuse.global-with-project", {"name": "MY_KEY", "value": "secret_value_1234", "scope": "global", "projectID": pid}),
        ("refuse.unknown-project", {"name": "MY_KEY", "value": "secret_value_1234", "scope": "project",
                                    "projectID": "prj_000000000000aaaaaaaaaaaaaa"}),
    ]:
        _secret(ctx, label, "PUT", SECRET, body)
    _secret(ctx, "remove.global-with-project", "DELETE", f"{SECRET}?name=PARITY_API_KEY&scope=global&projectID={pid}")
    _secret(ctx, "remove.project-without-id", "DELETE", f"{SECRET}?name=PARITY_API_KEY&scope=project")
    _secret(ctx, "remove.project", "DELETE", f"{SECRET}?name=PARITY_API_KEY&scope=project&projectID={pid}")
    _secret(ctx, "remove.again", "DELETE", f"{SECRET}?name=PARITY_API_KEY&scope=project&projectID={pid}")
    _secret(ctx, "remove.missing", "DELETE", f"{SECRET}?name=NEVER_SET&scope=global")
    _secret(ctx, "list.after", "GET", f"{SECRET}?projectID={pid}")
    time.sleep(0.5)
    _updates(ctx)


@scenario("secrets251", hold_for_title=0)
def secrets251_config_flag(ctx):
    """`experimental.env_secrets` in a directory's config turns the routes on there only; `OPENCODE_FLAGS=all` (with
    `machines` off) leaves them off; turning the flag off again through `PATCH /api/experimental/config` locks them,
    and the stored secret is kept."""
    ctx.set_script([])
    ctx.env_extra["OPENCODE_FLAGS"] = "all,-machines"
    ctx.make_project()
    on = os.path.join(ctx.project, "on")
    os.makedirs(on, exist_ok=True)
    with open(os.path.join(on, "opencode.json"), "w") as f:
        json.dump({"experimental": {"env_secrets": True}}, f)
    ctx.start()
    ctx.booted()
    _secret(ctx, "all.list", "GET", SECRET)
    _secret(ctx, "dir.list", "GET", SECRET, headers={"x-opencode-directory": on})
    _secret(ctx, "dir.set", "PUT", SECRET, {"name": "DIR_KEY", "value": GLOBAL_VALUE, "scope": "global"},
            headers={"x-opencode-directory": on})
    _secret(ctx, "dir.list.after", "GET", SECRET, headers={"x-opencode-directory": on})
    _secret(ctx, "root.list.after", "GET", SECRET)
    ctx.call("patch.on", "PATCH", "/api/experimental/config", {"experimental": {"env_secrets": True}})
    time.sleep(1.0)
    _secret(ctx, "patched.list", "GET", SECRET)
    ctx.call("patch.off", "PATCH", "/api/experimental/config", {"experimental": {"env_secrets": False}})
    time.sleep(1.0)
    _secret(ctx, "patched.off.list", "GET", SECRET)
    _secret(ctx, "dir.list.still", "GET", SECRET, headers={"x-opencode-directory": on})
    time.sleep(0.5)
    _updates(ctx)


def _set(ctx, name, value, scope="global", pid=None):
    body = {"name": name, "value": value, "scope": scope}
    if pid:
        body["projectID"] = pid
    status, _ = ctx.call(f"set.{name}.{scope}", "PUT", SECRET, body, record=False)
    ctx.rec(f"set.{name}.{scope}", status)


def _tool_results(ctx, sid):
    """Each tool call's state as the transcript keeps it: what the model and clients see."""
    _, body = ctx.call("messages", "GET", f"/api/session/{sid}/message", record=False)
    text = json.dumps(body)
    ctx.rec("transcript.leaks", [v for v in VALUES if v in text])
    out = []
    for msg in (body or {}).get("data") or []:
        for part in msg.get("content") or msg.get("parts") or []:
            if isinstance(part, dict) and part.get("type") == "tool":
                state = part.get("state") or {}
                out.append({"name": part.get("name") or part.get("tool"), "status": state.get("status"),
                            "result": state.get("result") or state.get("output"), "error": state.get("error"),
                            "content": state.get("content"), "metadata": state.get("metadata")})
    ctx.rec("tool.results", out)


SHELL_SCRIPT = (
    "printf 'len=%s\\n' \"${#PARITY_API_KEY}\"; printf 'raw=%s\\n' \"$PARITY_API_KEY\"; "
    "printf 'b64=%s\\n' \"$(printf '%s' \"$PARITY_API_KEY\" | base64)\"; "
    "printf 'b64nl=%s\\n' \"$(printf '%s\\n' \"$PARITY_API_KEY\" | base64)\"; "
    "printf 'global=%s\\n' \"$GLOBAL_ONLY\"; printf 'short=%s\\n' \"$SHORT_ONE\"; printf 'old=%s\\n' 'OLD_VALUE_MARK'"
)


@scenario("secrets251", hold_for_title=0, timeout=240)
def secrets251_shell(ctx):
    """A project secret overriding a global one of its name, a global-only one and a short one (under six characters,
    never scrubbed) injected into the shell tool's command; its output scrubbed raw, base64 and base64 of the value
    with a newline; a value rotated away still scrubbed. The same command through `POST /api/shell`, read back in
    12-byte `shell.output` pages that never show half a secret, and as the user's `!` command. Other tools' results
    and failures are scrubbed too (a file read, a missing path that names the value)."""
    old = "sk_parity_old_value_1111111"
    files = {"leak.txt": f"token: {PROJECT_VALUE}\nold: {old}\n"}
    script_text = SHELL_SCRIPT.replace("OLD_VALUE_MARK", old)
    _boot(ctx, files=files, script=[
        {"tools": [{"name": "shell", "args": {"command": script_text, "description": "Print"}}]},
        {"tools": [{"name": "read", "args": {"path": "$PROJECT/leak.txt"}}]},
        {"tools": [{"name": "read", "args": {"path": f"$PROJECT/{PROJECT_VALUE}.txt"}}]},
        {"text": "Done."},
        {"text": "Saw it."},
    ])
    pid = _project_id(ctx)
    _set(ctx, "PARITY_API_KEY", GLOBAL_VALUE)
    _set(ctx, "PARITY_API_KEY", old, "project", pid)
    _set(ctx, "PARITY_API_KEY", PROJECT_VALUE, "project", pid)
    _set(ctx, "GLOBAL_ONLY", ROTATED_VALUE)
    _set(ctx, "SHORT_ONE", "abc12")
    sid = ctx.create_session(title="Fixed")
    ctx.prompt(sid, "print the key", timeout=90)
    _tool_results(ctx, sid)
    ctx.record_llm()

    status, body = ctx.call("shell.create", "POST", "/api/shell", {"command": script_text}, record=False)
    shell_id = ((body or {}).get("data") or {}).get("id")
    ctx.rec("shell.create", status)
    deadline = time.time() + 20
    while shell_id and time.time() < deadline:
        _, info = ctx.call("shell.get", "GET", f"/api/shell/{shell_id}", record=False)
        if ((info or {}).get("data") or {}).get("status") != "running":
            break
        time.sleep(0.2)
    pages, cursor = [], 0
    for _ in range(80):
        _, page = ctx.call("shell.output", "GET", f"/api/shell/{shell_id}/output?cursor={cursor}&limit=12", record=False)
        page = (page or {}).get("data") or {}
        pages.append(page.get("output"))
        if page.get("cursor", cursor) >= page.get("size", 0) or page.get("cursor") == cursor:
            break
        cursor = page["cursor"]
    ctx.rec("shell.output.pages", pages)
    ctx.rec("shell.output.joined", "".join(p or "" for p in pages))
    _, whole = ctx.call("shell.output.whole", "GET", f"/api/shell/{shell_id}/output", record=False)
    ctx.rec("shell.output.whole", ((whole or {}).get("data") or {}).get("output"))

    mark = len(ctx.server.events)
    ctx.call("session.shell", "POST", f"/api/session/{sid}/shell", {"command": script_text})
    ended = ctx.wait_for("session.shell.ended", start=mark, timeout=20)
    ctx.rec("session.shell.ended.output", ((ended or {}).get("data") or {}).get("output"))
    time.sleep(1.5)
    _, body = ctx.call("messages.after", "GET", f"/api/session/{sid}/message", record=False)
    ctx.rec("messages.after.leaks", [v for v in VALUES + (old,) if v in json.dumps(body)])


@scenario("secrets251", hold_for_title=0, timeout=240)
def secrets251_request_secret(ctx):
    """`request_secret`: offered to the model (its definition); a name already set answers
    `already_set`; a new one opens the env-secret form (its metadata and fields): the client adds the secret through
    the route and answers Done (`set`); answering Not now, cancelling the form, and answering Done without adding it
    each fail with their own text."""
    _boot(ctx, script=[
        {"tools": [{"name": "request_secret", "args": {"name": "PARITY_API_KEY"}, "id": "call_already"}]},
        {"tools": [{"name": "request_secret", "args": {"name": "NEW_API_KEY", "reason": "Needed for the parity CLI",
                                                       "scope": "global"}, "id": "call_new"}]},
        {"tools": [{"name": "request_secret", "args": {"name": "SKIPPED_KEY"}, "id": "call_skip"}]},
        {"tools": [{"name": "request_secret", "args": {"name": "CANCELLED_KEY", "reason": ""}, "id": "call_cancel"}]},
        {"tools": [{"name": "request_secret", "args": {"name": "UNSAVED_KEY"}, "id": "call_unsaved"}]},
        {"tools": [{"name": "request_secret", "args": {"name": "bad-name"}, "id": "call_bad"}]},
        {"text": "Done."},
    ])
    pid = _project_id(ctx)
    _set(ctx, "PARITY_API_KEY", PROJECT_VALUE, "project", pid)
    sid = ctx.create_session(title="Fixed")
    mark = len(ctx.server.events)
    ctx.prompt(sid, "get the keys", wait=False)
    answers = [
        ("NEW_API_KEY", "saved", lambda: _set(ctx, "NEW_API_KEY", GLOBAL_VALUE, "project", pid)),
        ("SKIPPED_KEY", "skipped", None),
        ("CANCELLED_KEY", "cancel", None),
        ("UNSAVED_KEY", "saved", None),
    ]
    forms = []
    start = mark
    for name, answer, before in answers:
        ev = ctx.wait_for("form.created", start=start, timeout=40)
        if not ev:
            ctx.rec(f"form.{name}", "missing")
            break
        start = ctx.server.events.index(ev) + 1
        form = ev["data"]["form"]
        forms.append(form)
        if before:
            before()
        if answer == "cancel":
            ctx.call(f"form.{name}.cancel", "DELETE", f"/api/session/{sid}/form/{form['id']}")
        else:
            ctx.call(f"form.{name}.reply", "POST", f"/api/session/{sid}/form/{form['id']}/reply",
                     {"answer": {"status": answer, "scope": "project"}})
    ctx.rec("forms", forms)
    ctx.wait_idle(sid, start=mark, timeout=90)
    _tool_results(ctx, sid)
    requests = ctx.mock.main_requests()
    tools = (requests[0]["body"].get("tools") or []) if requests and isinstance(requests[0]["body"], dict) else []
    ctx.rec("definition", [t for t in tools if (t.get("function") or {}).get("name") == "request_secret"])
    ctx.record_llm()
    ctx.record_events(filt=lambda e: e.get("type", "").startswith(("form.", "env_secret.")))


def _secret_lines(ctx):
    """What each request told the model about environment secrets (the system prompt's block and any update)."""
    out = []
    for r in ctx.mock.main_requests():
        body = r["body"] if isinstance(r["body"], dict) else {}
        found = []
        for m in body.get("messages", []):
            content = m.get("content")
            text = content if isinstance(content, str) else json.dumps(content)
            if "environment secrets" in text or "env-secrets" in text:
                found.append({"role": m.get("role"), "content": content})
        out.append(found)
    ctx.rec("secrets.instructions", out)


@scenario("secrets251", hold_for_title=0, timeout=240)
def secrets251_instructions(ctx):
    """`core/secrets`: no block without secrets; the `<env-secrets>` block (sorted by name, a project secret
    overriding a global one's scope) once some are set; the update notice after one is added and one removed; and the
    removal notice once none is left."""
    _boot(ctx, script=[{"text": "One."}, {"text": "Two."}, {"text": "Three."}, {"text": "Four."}])
    pid = _project_id(ctx)
    sid = ctx.create_session(title="Fixed")
    ctx.prompt(sid, "first")
    _set(ctx, "ZED_KEY", GLOBAL_VALUE)
    _set(ctx, "ALPHA_KEY", PROJECT_VALUE)
    _set(ctx, "ALPHA_KEY", ROTATED_VALUE, "project", pid)
    ctx.prompt(sid, "second")
    ctx.call("remove.zed", "DELETE", f"{SECRET}?name=ZED_KEY&scope=global", record=False)
    _set(ctx, "MID_KEY", GLOBAL_VALUE)
    ctx.prompt(sid, "third")
    for name, scope in (("ALPHA_KEY", "global"), ("MID_KEY", "global")):
        ctx.call(f"remove.{name}", "DELETE", f"{SECRET}?name={name}&scope={scope}", record=False)
    ctx.call("remove.alpha.project", "DELETE", f"{SECRET}?name=ALPHA_KEY&scope=project&projectID={pid}", record=False)
    ctx.prompt(sid, "fourth")
    _secret_lines(ctx)


@scenario("secrets251", hold_for_title=0, timeout=240)
def secrets251_off(ctx):
    """A secret stored while `env_secrets` was on, then the server started again without the flag: the routes answer
    403, shell commands don't get it, output that shows the value is not scrubbed, `request_secret` is not offered
    and no instructions mention it."""
    _boot(ctx, script=[
        {"tools": [{"name": "shell", "args": {"command": f"printf 'set=%s\\n' \"${{HIDDEN_KEY:-no}}\"; echo {PROJECT_VALUE}",
                                              "description": "Print"}}]},
        {"text": "Done."},
    ])
    _set(ctx, "HIDDEN_KEY", PROJECT_VALUE)
    ctx.stop()
    ctx.env_extra.pop("OPENCODE_FLAGS", None)
    ctx.start()
    ctx._booted = False
    ctx.booted()
    _secret(ctx, "list.off", "GET", SECRET)
    sid = ctx.create_session(title="Fixed")
    ctx.prompt(sid, "print")
    _tool_results(ctx, sid)
    ctx.record_llm()
    _secret_lines(ctx)
    status, body = ctx.call("shell.create", "POST", "/api/shell", {"command": f"echo {PROJECT_VALUE}"}, record=False)
    shell_id = ((body or {}).get("data") or {}).get("id")
    time.sleep(1.5)
    _, page = ctx.call("shell.output", "GET", f"/api/shell/{shell_id}/output", record=False)
    ctx.rec("shell.output", ((page or {}).get("data") or {}).get("output"))
