"""opencode 2.4.5's core opt-ins (batch S11), each turned on in config as a release build needs: `compaction_jobs`
(the checkpoint's subagent list), `sqlite_fts` (`opencode.session.search` and `read` through Code Mode),
`home_memory` (the `files` workspace), `project_overlay` (`<config>/project/<project-id>/`), and the OpenCode
Console's 2.4.5 watch and artifact changes against the local mock Console of `console231.py` (never the real one):
status changes that settle before they wake, anyone's words flushing them, `gh pr create` and `opencode-console
artifact share` watched from the shell tool's `exitCode`, the share watched from the root session, an unattended
watch, a subagent's artifact published with its root session, and an artifact's files read back from Console.

Not compared here: the home memory maintenance run (it starts a day after the first hourly tick; `opt246.py` runs it
with the watermark moved back), and the burst's longest wait (30 seconds after the first change; only the 15 quiet
seconds are run here)."""
import json
import os
import re
import time

from parity.console231 import ConsoleMock, boot, execute, masked, requests, wait, watch_event
from parity.harness import TERMINAL
from parity.registry import scenario


def _messages(ctx, sid):
    _, data = ctx.call("messages", "GET", f"/api/session/{sid}/message", record=False)
    return (data or {}).get("data", []) if isinstance(data, dict) else []


def _tool_messages(ctx):
    """The tool results the model read, in order."""
    out = []
    for r in ctx.mock.main_requests():
        for m in (r.get("body") or {}).get("messages") or []:
            if m.get("role") == "tool":
                out.append(m.get("content"))
    seen = []
    for item in out:
        if item not in seen:
            seen.append(item)
    return seen


@scenario("opt245", hold_for_title=0, timeout=180)
def opt245_compaction_jobs(ctx):
    """`compaction_jobs`: a manual compaction after a subagent ran lists it in the checkpoint's metadata, the
    compaction prompt says "this session's ID", and the next request renders the `<subagents>` list."""
    # Each turn is keyed on what only its request carries, and the subagent answers 6 seconds late, so its result
    # always wakes the parent after the parent's own follow-up (never folded into it), on both binaries.
    ctx.set_script([
        {"match": "delegate it", "tools": [{"name": "subagent", "id": "call_sub", "args": {
            "agent": "explore", "description": "Look around", "prompt": "SUBTASK-LOOK: list the files"}}]},
        {"match": '"content": "SUBTASK-LOOK', "delay": 6, "text": "Nothing here."},
        {"match": "You MUST summarize", "text": "## Objective\n- Look around\n\n## Next Move\n1. (none)"},
        {"match": "keep going", "text": "Continuing."},
        {"text": "Delegated."},
        {"text": "Noted."},
    ])
    ctx.make_project(config_extra={"permission": {"*": "allow"}, "experimental": {"compaction_jobs": True}})
    ctx.start()
    sid = ctx.create_session(title="Jobs")
    ctx.prompt(sid, "delegate it")
    # The parent's second turn, the one the subagent's result wakes, has ended.
    deadline = time.time() + 60
    while time.time() < deadline and sum(1 for e in list(ctx.server.events) if e.get("type") in TERMINAL
                                         and (e.get("data") or {}).get("sessionID") == sid) < 2:
        time.sleep(0.2)
    time.sleep(1)
    mark = len(ctx.server.events)
    ctx.call("compact", "POST", f"/api/session/{sid}/compact", {})
    ctx.wait_idle(sid, start=mark)
    ctx.prompt(sid, "keep going")
    checkpoints = [m for m in _messages(ctx, sid) if m.get("type") == "compaction"]
    ctx.rec("checkpoint.metadata", [{k: v for k, v in (m.get("metadata") or {}).items() if k in ("subagents", "background")}
                                    for m in checkpoints])
    requests_ = [r["body"] for r in ctx.mock.main_requests() if isinstance(r.get("body"), dict)]
    summary = [b for b in requests_ if "You MUST summarize the conversation above" in json.dumps(b)]
    ctx.rec("compaction.prompt", [(b.get("messages") or [{}])[-1].get("content") for b in summary])
    after = [b for b in requests_ if "keep going" in json.dumps(b)]
    ctx.rec("next.request", [[m for m in b.get("messages", []) if m.get("role") != "system"] for b in after[-1:]])


@scenario("opt245", hold_for_title=0, timeout=180)
def opt245_sqlite_fts(ctx):
    """`sqlite_fts`: the index built in the background and kept current, searched and read through Code Mode
    (`tools.opencode.session.search` with and without a query, `read` around a match, a scope of "all")."""
    code = ("const found = await tools.opencode.session.search({ query: \"walrus\" });\n"
            "const hit = found.results.find((r) => r.matches?.some((m) => m.messageID));\n"
            "const read = hit ? await tools.opencode.session.read({ sessionID: hit.sessionID, messageID: hit.matches.find((m) => m.messageID).messageID }) : null;\n"
            "const listed = await tools.opencode.session.search({});\n"
            "const all = await tools.opencode.session.search({ query: \"walrus OR blue\", scope: \"all\", limit: 5 });\n"
            "const phrase = await tools.opencode.session.search({ query: '\"blue green\"' });\n"
            "return { found, read, listed, all, phrase }")
    ctx.set_script([
        {"text": "Noted the walrus pipeline."},
        execute(code, "call_search"),
        {"text": "Found it."},
    ])
    ctx.make_project(config_extra={"permission": {"*": "allow"}, "experimental": {"sqlite_fts": True}})
    ctx.start()
    first = ctx.create_session(title="Deploys")
    ctx.prompt(first, "The walrus deployment uses blue green pipelines")
    time.sleep(1.5)
    second = ctx.create_session(title="Lookup")
    ctx.prompt(second, "find what we said about deploys")
    # The tools format times in local minutes; the two runs can fall either side of one.
    ctx.rec("tool-results", [re.sub(r"\d{4}-\d{2}-\d{2} \d{2}:\d{2}", "<minute>", m) if isinstance(m, str) else m
                             for m in _tool_messages(ctx)])
    tools = []
    for r in ctx.mock.main_requests()[:1]:
        for tool in (r["body"] or {}).get("tools") or []:
            fn = tool.get("function") or {}
            if fn.get("name") == "execute":
                tools.append([line for line in fn.get("description", "").splitlines() if "opencode.session" in line])
    ctx.rec("catalog", tools)


@scenario("opt245", hold_for_title=0, timeout=120)
def opt245_home_memory(ctx):
    """`home_memory`: the `files` reference in a project and at home, the same workspace, its folders, and the
    reference as the model's instructions name it."""
    ctx.set_script([{"text": "Hello."}])
    ctx.make_project(config_extra={"experimental": {"home_memory": True}})
    ctx.start()
    sid = ctx.create_session(title="Memory")
    ctx.settle("/api/reference")
    _, project = ctx.call("references.project", "GET", "/api/reference")
    home = os.path.join(ctx.state, "home")
    ctx.call("references.home", "GET", "/api/reference", headers={"x-opencode-directory": home})
    data = os.path.join(ctx.state, "data", "opencode", "files")
    ctx.rec("folders", sorted(os.listdir(data)) if os.path.isdir(data) else None)
    ctx.rec("memory.folders", sorted(os.listdir(os.path.join(data, "memory"))) if os.path.isdir(os.path.join(data, "memory")) else None)
    ctx.prompt(sid, "hi")
    system = []
    for r in ctx.mock.main_requests()[:1]:
        for m in (r["body"] or {}).get("messages") or []:
            if m.get("role") == "system":
                text = m.get("content") if isinstance(m.get("content"), str) else json.dumps(m.get("content"))
                system.extend(line for line in text.splitlines() if "files" in line and ("workspace" in line or "reference" in line.lower()))
    ctx.rec("instructions", system)


@scenario("opt245", hold_for_title=0, timeout=120)
def opt245_project_overlay(ctx):
    """`project_overlay`: `<config>/project/<project-id>/` read like an extra `.opencode` dir above the repo's: its
    skills, agents and config win, for this project only; with the flag off in the repo it stays out."""
    def skill(name, description):
        return f"---\nname: {name}\ndescription: {description}\n---\n# {name}\n"

    files = {
        ".opencode/skills/shared/SKILL.md": skill("shared", "from repo"),
        ".opencode/agents/reviewer.md": "---\ndescription: from repo\n---\nrepo",
    }
    ctx.make_project(files=files, config_extra={"agents": {"helper": {"description": "from repo"}}})
    config = os.path.join(ctx.state, "config", "opencode")
    os.makedirs(config, exist_ok=True)
    with open(os.path.join(config, "opencode.json"), "w") as f:
        json.dump({"experimental": {"project_overlay": True}}, f)
    ctx.start()
    sid = ctx.create_session(title="Overlay")
    project_id = ctx.data("session.get", "GET", f"/api/session/{sid}", record=False).get("projectID")
    ctx.stop()
    overlay = os.path.join(config, "project", project_id)
    for rel, content in {
        "skills/shared/SKILL.md": skill("shared", "from overlay"),
        "skills/personal/SKILL.md": skill("personal", "from overlay"),
        "agents/reviewer.md": "---\ndescription: from overlay\n---\noverlay",
        "opencode.json": json.dumps({"agents": {"helper": {"description": "from overlay"}, "mine": {"description": "mine"}}}),
    }.items():
        path = os.path.join(overlay, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(content)

    def listing(label):
        ctx.start()
        ctx._booted = False
        ctx.booted()
        ctx.settle("/api/skill")
        skills = ctx.data(f"{label}.skills", "GET", "/api/skill", record=False)
        agents = ctx.data(f"{label}.agents", "GET", "/api/agent", record=False)
        ctx.rec(f"{label}.skills", sorted((s.get("name"), s.get("description")) for s in skills or []
                                          if s.get("name") in ("shared", "personal")))
        ctx.rec(f"{label}.agents", sorted((a.get("id") or a.get("name"), a.get("description")) for a in agents or []
                                          if (a.get("id") or a.get("name")) in ("reviewer", "helper", "mine")))
        ctx.stop()

    listing("on")
    with open(os.path.join(ctx.project, ".opencode", "opencode.json"), "w") as f:
        json.dump({"experimental": {"project_overlay": False}}, f)
    listing("off")


class ArtifactConsole(ConsoleMock):
    """The mock Console with the blobs' bytes kept, so it lists an artifact's last published revision (only
    `index.html` inlined) and serves the other files as blobs; a slug in `gone` answers 404."""

    def __init__(self, **kw):
        super().__init__(**kw)
        self.bytes = {}
        self.published = []
        self.gone = set()

    def _route(self, h, method, url, body):
        path = url.path
        if self.artifacts and method == "PUT" and path.startswith("/api/artifacts/blobs/"):
            self.bytes[path.rsplit("/", 1)[1]] = body
        elif self.artifacts and method == "PUT" and path.startswith("/api/artifacts/") and not self.refuse:
            self.published.append((path.rsplit("/", 1)[1], body))
        if self.artifacts and method == "GET" and path.startswith("/api/artifacts/") and path.endswith("/files"):
            slug = path.split("/")[3]
            revisions = [b for s, b in self.published if s == slug]
            if slug in self.gone or not revisions:
                return h._send(404, {"message": "Not found"})
            files = []
            for f in revisions[-1]["files"]:
                item = dict(f)
                if f["path"] == "index.html":
                    item["text"] = self.bytes.get(f["sha256"], b"").decode()
                files.append(item)
            return h._send(200, {"revision": len(revisions), "files": files})
        if self.artifacts and method == "GET" and "/blobs/" in path:
            data = self.bytes.get(path.rsplit("/", 1)[1], b"")
            h.send_response(200)
            h.send_header("content-type", "application/octet-stream")
            h.send_header("content-length", str(len(data)))
            h.end_headers()
            h.wfile.write(data)
            return None
        return super()._route(h, method, url, body)


@scenario("opt245", hold_for_title=0, timeout=300)
def opt245_console_watches(ctx):
    """Console watches in 2.4.5: an unattended watch (Console never hears of it), status changes seconds apart that
    settle into one wake after 15 quiet seconds, a CI failure still settling flushed by a review, `gh pr create`
    watched from the shell result's `exitCode`, and `opencode-console artifact share` in a child session watched
    from its root."""
    console = ConsoleMock(watches=True)
    shell_pr = "echo https://github.com/Acme/App/pull/42 # gh pr create --fill"
    shell_share = "echo 'Shared plan-a: https://share.example/a' # opencode-console artifact share ./plan"
    try:
        boot(ctx, console, flags=["console_watches"], script=[
            execute("return await tools.console_watch.watch({ target: \"acme/app#1\", unattended: true })", "call_watch"),
            {"text": "Watching."},
            {"text": "Saw the merge."},
            {"text": "Saw the review."},
            {"tools": [{"name": "shell", "id": "call_pr", "args": {"command": shell_pr, "description": "Open the PR"}}]},
            {"text": "Opened."},
            {"match": "share the plan", "tools": [{"name": "shell", "id": "call_share", "args": {"command": shell_share, "description": "Share"}}]},
            {"match": "share the plan", "text": "Shared."},
            {"text": "Thanks."},
        ])
        sid = ctx.create_session(title="Watches")
        wait(ctx, "the event socket", lambda: console.opens >= 1)
        ctx.prompt(sid, "watch the pull request")
        # Two status changes 5 seconds apart: one wake, once 15 seconds pass without another.
        mark = len(ctx.server.events)
        console.push([watch_event(sid, "evt_checks", kind="check", status="all 1 passed")])
        time.sleep(5)
        console.push([watch_event(sid, "evt_merged", kind="state", status="merged")])
        time.sleep(5)
        ctx.rec("acked.before-settling", [i for i in console.acked() if i in ("evt_checks", "evt_merged")])
        wait(ctx, "the settled acknowledgement", lambda: "evt_merged" in console.acked(), timeout=40)
        ctx.wait_idle(sid, start=mark)
        # A CI failure waits; a review a second later takes it along at once.
        mark = len(ctx.server.events)
        console.push([watch_event(sid, "evt_ci", kind="workflow_run", status="failure", body="Run tests: exit 1")])
        time.sleep(1)
        console.push([watch_event(sid, "evt_review", body="Looks good")])
        wait(ctx, "the review acknowledgement", lambda: "evt_review" in console.acked(), timeout=10)
        ctx.wait_idle(sid, start=mark)
        ctx.rec("acks", [ids for ids in console.acks if ids])
        # The shell tool's own result is watched now.
        ctx.prompt(sid, "open a pull request")
        wait(ctx, "the pull request watch", lambda: any(
            r["method"] == "POST" and r["path"] == "/api/event-watches" and "pull/42" in json.dumps(r["body"]) for r in requests(console)))
        # A child session's share is watched from the root, the session a person talks to.
        _, child = ctx.call("session.child", "POST", "/api/session", {"parentID": sid, "title": "Child"}, record=False)
        child_id = (child or {}).get("data", child or {}).get("id")
        ctx.prompt(child_id, "share the plan")
        wait(ctx, "the artifact watch", lambda: any(
            r["method"] == "POST" and r["path"] == "/api/event-watches" and "ArtifactComments" in json.dumps(r["body"]) for r in requests(console)))
        time.sleep(2)
        ctx.rec("watches.created", [r["body"] for r in requests(console) if r["method"] == "POST" and r["path"] == "/api/event-watches"])
        ctx.rec("root", sid)
        ctx.rec("wakes", [{k: m.get(k) for k in ("type", "text", "description", "metadata")}
                          for m in _messages(ctx, sid) if m.get("type") == "synthetic"])
    finally:
        console.close()


@scenario("opt245", hold_for_title=0, timeout=180)
def opt245_console_artifacts(ctx):
    """the `console` artifact provider in 2.4.5: a child session's artifact published with its root session, its
    files read back (`index.html` inlined, the rest downloaded from the listed revision), and the read of one Console
    no longer has."""
    console = ArtifactConsole(watches=True, artifacts=True)
    site = {"index.html": "<h1>Hi</h1>", "app.js": "console.log(1)"}
    try:
        boot(ctx, console, flags=["artifacts", "console_watches"])
        sid = ctx.create_session(title="Artifacts")
        _, child = ctx.call("session.child", "POST", "/api/session", {"parentID": sid, "title": "Child"}, record=False)
        child_id = (child or {}).get("data", child or {}).get("id")
        ctx.settle("/api/experimental/artifacts/providers")
        status, created = ctx.call("create", "POST", "/api/experimental/artifacts",
                                   {"title": "Screens", "files": site, "sessionID": child_id}, record=False)
        ctx.rec("create", masked({"status": status, "body": created}))
        aid = (created or {}).get("data", {}).get("id") if isinstance(created, dict) else None
        status, got = ctx.call("get", "GET", f"/api/experimental/artifacts/{aid}", record=False)
        ctx.rec("get", masked({"status": status, "body": got}))
        for slug, _ in console.published:
            console.gone.add(slug)
        status, gone = ctx.call("get.gone", "GET", f"/api/experimental/artifacts/{aid}", record=False)
        ctx.rec("get.gone", masked({"status": status, "body": gone}))
        reqs = [r for r in requests(console) if r["path"].startswith("/api/artifacts")]
        blobs = sorted(json.dumps(r) for r in reqs if r["path"].startswith("/api/artifacts/blobs/"))
        ctx.rec("console.artifacts", masked([r for r in reqs if not r["path"].startswith("/api/artifacts/blobs/")]))
        ctx.rec("console.blobs", [json.loads(b) for b in blobs])
        ctx.rec("root", sid)
    finally:
        console.close()
