"""Artifacts as 2.5.1 has them (#69153, the `artifacts` flag): a provider that couldn't confirm an artifact at its
destination says so in those words, and the `artifact_publish` prompt says what goes where and how visible
(`Publish "<title>" to <destination> (<visibility>)`, with no lines), here in `mini`'s permission panel.

The providers come from the `artifact-effect-plugin` fixture, which publishes nowhere: its destinations
(`cloud:acct_1`, ...) are names, and no request leaves the machine. No scenario turns on `machines`."""
import os
import signal
import subprocess

from parity.artifact246 import ON, artifact_id, plugin_project, sql, tool
from parity.google251 import _pty_run
from parity.registry import scenario

assert ON["experimental"]["artifacts"] is True


@scenario("artifact251", hold_for_title=0, timeout=180)
def artifact251_unconfirmed(ctx):
    """An artifact never pinned to a destination, on a provider that can't read it back there: the update and the
    delete refuse with 2.5.1's "couldn't confirm" text, and the row keeps no destination."""
    plugin_project(ctx, [{"package": "./plugins/artifact-effect-plugin", "options": {"default": "cloud"}}],
                   ["artifact-effect-plugin"])
    ctx.start()
    ctx.create_session()
    ctx.settle(f"/api/experimental/artifacts/providers?directory={ctx.project}", timeout=10)
    _, doc = ctx.call("create.bucket", "POST", "/api/experimental/artifacts",
                      {"title": "Doc", "provider": "bucket", "files": {"index.html": "<h1>Doc</h1>"}})
    bucket = artifact_id(doc)
    sql(ctx, "UPDATE artifact SET destination = NULL WHERE id = ?", (bucket,))
    ctx.call("update.unconfirmed", "PATCH", f"/api/experimental/artifacts/{bucket}", {"files": {"index.html": "x"}})
    ctx.call("delete.unconfirmed", "DELETE", f"/api/experimental/artifacts/{bucket}")
    ctx.rec("destination", [r[0] for r in sql(ctx, "SELECT destination FROM artifact WHERE id = ?", (bucket,))])


def _publish_prompt(ctx, label, args):
    """`mini --prompt` in a terminal until the publish prompt shows: its title line, and the panel it is in."""
    plugin_project(ctx, [{"package": "./plugins/artifact-effect-plugin", "options": {"default": "cloud"}}],
                   ["artifact-effect-plugin"], script=[tool("create", "call_publish", args), {"text": "Published."}],
                   config_extra={"permission": {"*": "allow"}})
    process, master, screen, shown = _pty_run(ctx, ["mini", "--prompt", "publish it"], "Publish \"", cols=110, rows=40, timeout=90)
    try:
        lines = [line.strip() for line in (shown or screen.text()).splitlines()]
        start = next((i for i, line in enumerate(lines) if "Publish \"" in line), None)
        ctx.rec(label, None if start is None else lines[start])
        # The whole panel, from its header to the options: the title, then the body with no lines.
        top = next((i for i, line in enumerate(lines) if "Permission required" in line), None)
        end = next((i for i, line in enumerate(lines) if "Allow once" in line), None)
        ctx.rec(f"{label}.panel", None if top is None or end is None else lines[top:end + 1])
    finally:
        try:
            os.killpg(process.pid, signal.SIGTERM)
            process.wait(timeout=10)
        except (ProcessLookupError, subprocess.TimeoutExpired):
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=10)
        os.close(master)


@scenario("artifact251", hold_for_title=0, timeout=240)
def artifact251_publish_prompt(ctx):
    """The `artifact_publish` prompt in `mini` (a blanket `"*": "allow"` still asks): the title names the artifact,
    the provider's destination and the visibility."""
    _publish_prompt(ctx, "prompt.private", {"title": "Report", "files": {"index.html": "r"}, "provider": "cloud",
                                            "visibility": "private"})
