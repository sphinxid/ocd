"""`run` in opencode 2.6.7 (`run/noninteractive.ts`, #74358): an inbox item that no execution picks up within 2 s no
longer holds the run open.

The run attaches to a served session (`--server`, `--session`) with the mock model; nothing can reach a real
provider."""
import subprocess
import time

from parity.harness import PASSWORD
from parity.registry import scenario
from parity.subagent230 import child_of, launch


def attached_run(ctx, sid, text, requests=1, on_request=None, timeout=40):
    """`run --server <url> --session <sid> <text>`, calling `on_request()` once `requests` model requests were made:
    exit code, output, and how long the run took from then (in coarse buckets: the last turn takes 3 s, and the grace
    2 s more)."""
    env = ctx.env()
    env["OPENCODE_PASSWORD"] = PASSWORD
    env["PWD"] = ctx.project
    start = len(ctx.mock.main_requests())
    p = subprocess.Popen([ctx.binary, "run", "--server", ctx.server_url, "--session", sid, "-m", "mock/m1", "--format", "json", text],
                         cwd=ctx.project, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    deadline = time.time() + 30
    while time.time() < deadline and len(ctx.mock.main_requests()) < start + requests:
        time.sleep(0.05)
    if on_request:
        on_request()
    began = time.time()
    try:
        out, err = p.communicate(timeout=timeout)
        code = p.returncode
    except subprocess.TimeoutExpired:
        p.kill()
        out, err = p.communicate()
        code = "TIMEOUT"
    took = time.time() - began
    return {"exit": code, "stdout": out, "stderr": err, "took": "under 3 s" if took < 3 else "3 to 10 s" if took < 10 else "10 s or more"}


def texts(stdout):
    """The `text` events' texts of a `--format json` run."""
    import json
    out = []
    for line in stdout.splitlines():
        try:
            ev = json.loads(line)
        except ValueError:
            continue
        if ev.get("type") == "text":
            out.append((ev.get("part") or {}).get("text"))
    return out


@scenario("run267", hold_for_title=0)
def run267_inbox_grace(ctx):
    """The run waits for its subagent; while the report's turn runs, a prompt admitted with `resume: false` lands in
    the finished child's inbox, where nothing will wake it: 2.6.7 exits 2 s after the turn instead of waiting on it
    (2.6.4 waited for good), and the item is still queued."""
    ctx.set_script([
        launch("start the review", "CHILD-R: review the notes"),
        {"match": "working in the background", "text": "Launched the review."},
        {"match": "CHILD-R: review", "text": "Review: two notes."},
        {"match": "Review: two notes", "delay": 3, "text": "Noted the review."},
        {"match": "CHILD-LATE", "text": "Late child answer."},
    ])
    ctx.make_project()
    ctx.start()
    sid = ctx.create_session(title="Inbox grace")
    child = {}

    def late():
        child["id"] = child_of(ctx, sid)
        ctx.call("child prompt resume false", "POST", f"/api/session/{child['id']}/prompt",
                 {"text": "CHILD-LATE: one more note", "resume": False})

    res = attached_run(ctx, sid, "start the review", requests=4, on_request=late)
    ctx.rec("run", {"exit": res["exit"], "took": res["took"], "texts": texts(res["stdout"]), "stderr": res["stderr"]})
    inbox = ctx.data("child inbox after", "GET", f"/api/session/{child['id']}/inbox", record=False)
    ctx.rec("child inbox after", [(i.get("payload") or {}).get("text") for i in inbox] if isinstance(inbox, list) else inbox)
    ctx.rec("model requests", len(ctx.mock.main_requests()))
