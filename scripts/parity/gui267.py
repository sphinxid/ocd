"""2.6.7 GUI plugin files (batch S9 of the 2.6.7 catch-up): `plugin.gui?include=files` returns a local plugin's
`./gui-experimental` folder as UTF-8 files (upstream's `readGuiFiles`: kept file types, hidden, `node_modules` and
`target` folders left out, links kept inside the folder, sorted by path) under a revision of their own that a matching
`revision` answers without files; 512 files, 2 MiB a file and 16 MiB in all are the limits, each with its own
`filesError`. The folder is watched (without its `.git`, `node_modules` and `target`), and its kept files feed the
plugin's GUI revision, so editing a GUI script announces `plugin.updated` (#73679, #73905).

Revisions hash the plugin's absolute path and modification time, so they are recorded as relations (64 hex digits;
equal to or different from another; equal to `sha256(JSON.stringify([revision, files]))` computed here), never as
values."""
import hashlib
import json
import os
import time

from parity.plugins import BUN
from parity.registry import scenario

PLUGIN_TOML = 'id = "fixture-gui"\nname = "Fixture GUI"\nversion = "0.1.0"\ncontract = "1.19"\n'


def _plugin(name):
    return {
        f"plugins/{name}/index.ts": f'export default {{ id: "fixture.{name}", setup() {{}} }}\n',
        f"plugins/{name}/plugin.toml": PLUGIN_TOML,
    }


def _boot(ctx, names, files=None, binary=None, watch=False):
    ctx.env_extra["OCD_BUN_PATH"] = BUN
    if watch:
        ctx.env_extra["OPENCODE_DISABLE_FILEWATCHER"] = "0"
    tree = {}
    for name in names:
        tree.update(_plugin(name))
    tree.update(files or {})
    ctx.set_script([])
    ctx.make_project(files=tree, config_extra={"plugins": [f"./plugins/{name}" for name in names]})
    for rel, data in (binary or {}).items():
        path = os.path.join(ctx.project, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "wb") as f:
            f.write(data)
    ctx.start()
    ctx.booted()
    ctx.settle(f"/api/plugin?directory={ctx.project}", timeout=10)


def _gui(ctx, query):
    _, body = ctx.call("gui", "GET", f"/api/plugin/gui?{query}", record=False)
    return body.get("data", body) if isinstance(body, dict) else body


def _hex(value):
    return isinstance(value, str) and len(value) == 64 and all(c in "0123456789abcdef" for c in value)


def _shape(bundle, base=None):
    """The bundle with its revision as relations: hex or not, and equal to the base bundle's or not."""
    if not isinstance(bundle, dict):
        return bundle
    out = {k: v for k, v in bundle.items() if k != "revision"}
    revision = bundle.get("revision")
    out["revision"] = "sha256 hex" if _hex(revision) else revision
    if base is not None:
        out["revision.is_base"] = revision == base.get("revision")
    return out


def _stringify(value):
    """`JSON.stringify` for strings, arrays and plain objects."""
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


@scenario("gui267", timeout=120)
def gui267_files(ctx):
    """`include=files`: the kept files (scripts, styles, JSON, HTML, WGSL, `plugin.toml`, SVG icons at most two
    folders below `icons/`) sorted by path with their contents; no `.d.ts`, other `.svg`, Markdown, hidden,
    `node_modules` or `target` folder, file that isn't UTF-8, or link out of the folder; a link inside it counts under
    its own name and a looping folder link once. The revision covers the files, a matching `revision` leaves them out,
    a stale or empty one doesn't, and `revision` without `include=files` changes nothing."""
    files = {f"plugins/kept/{rel}": f"// {rel}\n" for rel in [
        "b/z.tsx", "a.jsx", "style.css", "page.html", "shader.wgsl", "data.json", "icons/a.svg", "icons/x/y.svg",
        "icons/x/y/z.svg", "Ä.js", "B.js", "_.js"]}
    files["plugins/kept/quote.js"] = 'export const s = "\\"\u0001\u007f\u2028\U0001F600"\n'
    for rel in ["README.md", "types.d.ts", "icons/x/y/z/w.svg", "logo.svg", ".hidden/a.js", "node_modules/m/index.js",
                "target/out.js", "sub/.cache/a.js", "sub/node_modules/a.js", "sub/target/a.js", ".eslintrc.json"]:
        files[f"plugins/kept/{rel}"] = "x"
    files["plugins/outside.js"] = "outside"
    _boot(ctx, ["kept"], files=files, binary={"plugins/kept/binary.js": b"\xff\xfe\x00", "plugins/kept/latin1.css": b"caf\xe9"})
    root = os.path.join(ctx.project, "plugins", "kept")
    os.symlink(os.path.join(ctx.project, "plugins", "outside.js"), os.path.join(root, "escape.js"))
    os.symlink(os.path.join(root, "a.jsx"), os.path.join(root, "alias.js"))
    os.symlink(root, os.path.join(root, "b", "loop"))

    base = _gui(ctx, "id=fixture.kept")
    status, body = ctx.call("gui.files", "GET", "/api/plugin/gui?id=fixture.kept&include=files", record=False)
    bundle = body.get("data", body) if isinstance(body, dict) else body
    ctx.rec("gui.files", {"status": status, "body": _shape(bundle, base)})
    if isinstance(bundle, dict) and isinstance(base, dict) and isinstance(bundle.get("files"), list):
        expected = hashlib.sha256(_stringify([base.get("revision"), bundle["files"]]).encode()).hexdigest()
        ctx.rec("gui.files.revision.is_hash_of_files", bundle.get("revision") == expected)
        known = bundle.get("revision")
    else:
        known = None
    for label, query in [
        ("matching", f"revision={known}"),
        ("stale", "revision=stale"),
        ("empty", "revision="),
    ]:
        answer = _gui(ctx, f"id=fixture.kept&include=files&{query}")
        ctx.rec(f"gui.files.{label}", {**_shape(answer, base),
                                       "revision.is_files": isinstance(answer, dict) and answer.get("revision") == known,
                                       "files.same": isinstance(answer, dict) and answer.get("files") == (bundle or {}).get("files")}
                if isinstance(answer, dict) else answer)
    plain = _gui(ctx, f"id=fixture.kept&revision={known}")
    ctx.rec("gui.revision-only", {**_shape(plain, base)} if isinstance(plain, dict) else plain)


@scenario("gui267", timeout=180)
def gui267_limits(ctx):
    """The limits: 512 kept files pass and a 513th answers "plugin folder exceeds 512 file limit"; a kept file over
    2 MiB "plugin file exceeds 2 MiB limit" (a large file of another type counts for nothing); more than 16 MiB in all
    "plugin folder exceeds 16 MiB total size limit". A failure answers the bundle's own revision with `filesError` and
    no files; files that aren't kept count for none of the limits."""
    files = {}
    for i in range(510):
        files[f"plugins/count/f/{i:03}.js"] = "1"
    for i in range(40):
        files[f"plugins/count/notes/{i:03}.md"] = "1"
    for i in range(9):
        files[f"plugins/total/chunk{i}.js"] = "x" * (1900 * 1024)
    files["plugins/size/exact.js"] = "x" * (2 * 1024 * 1024)
    _boot(ctx, ["count", "size", "total"], files=files,
          binary={"plugins/size/bin/big.png": b"x" * (3 * 1024 * 1024),
                  "plugins/size/node_modules/big.js": b"x" * (3 * 1024 * 1024)})

    def check(label, plugin):
        base = _gui(ctx, f"id=fixture.{plugin}")
        answer = _gui(ctx, f"id=fixture.{plugin}&include=files")
        if isinstance(answer, dict) and isinstance(answer.get("files"), list):
            answer = {**answer, "files": {"count": len(answer["files"]),
                                          "bytes": sum(len(f.get("content", "").encode()) for f in answer["files"]),
                                          "last": answer["files"][-1].get("path") if answer["files"] else None}}
        ctx.rec(label, _shape(answer, base))

    check("count.512", "count")
    with open(os.path.join(ctx.project, "plugins", "count", "f", "510.js"), "w") as f:
        f.write("1")
    check("count.513", "count")
    check("size.exact", "size")
    with open(os.path.join(ctx.project, "plugins", "size", "over.js"), "w") as f:
        f.write("x" * (2 * 1024 * 1024 + 1))
    check("size.over", "size")
    check("total.over", "total")
    os.remove(os.path.join(ctx.project, "plugins", "total", "chunk8.js"))
    check("total.under", "total")


@scenario("gui267", timeout=180)
def gui267_watch(ctx):
    """The GUI folder is watched: editing a kept GUI script, or adding one in a new folder, changes the GUI revision
    and announces `plugin.updated`; editing a file that isn't kept, or one under the folder's `node_modules`, `.git`
    or `target`, announces nothing and leaves the revision alone."""
    _boot(ctx, ["watched"], files={
        "plugins/watched/app.js": "// one\n",
        "plugins/watched/README.md": "one\n",
        "plugins/watched/node_modules/dep/index.js": "// dep\n",
        "plugins/watched/.git/HEAD": "ref: refs/heads/main\n",
        "plugins/watched/target/out.js": "// out\n",
    }, watch=True)
    root = os.path.join(ctx.project, "plugins", "watched")
    time.sleep(1.5)

    def step(label, rel, content, expect_change):
        before = _gui(ctx, "id=fixture.watched")
        mark = len(ctx.server.events)
        path = os.path.join(root, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(content)
        seen = ctx.wait_for("plugin.updated", start=mark, timeout=20 if expect_change else 4) is not None
        deadline = time.time() + (10 if expect_change else 0)
        after = _gui(ctx, "id=fixture.watched")
        while expect_change and time.time() < deadline and isinstance(after, dict) and isinstance(before, dict) \
                and after.get("revision") == before.get("revision"):
            time.sleep(0.2)
            after = _gui(ctx, "id=fixture.watched")
        ctx.rec(label, {"plugin.updated": seen,
                        "revision.changed": isinstance(after, dict) and isinstance(before, dict)
                        and after.get("revision") != before.get("revision")})
        time.sleep(1.0)

    step("edit.script", "app.js", "// two\n", True)
    step("edit.readme", "README.md", "two\n", False)
    step("edit.node_modules", "node_modules/dep/index.js", "// dep two\n", False)
    step("edit.git", ".git/HEAD", "ref: refs/heads/other\n", False)
    step("edit.target", "target/out.js", "// out two\n", False)
    step("add.nested", "lib/deep/view.tsx", "export {}\n", True)
    files = _gui(ctx, "id=fixture.watched&include=files")
    ctx.rec("files", [f.get("path") for f in files.get("files", [])] if isinstance(files, dict) else files)
