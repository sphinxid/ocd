"""opencode 2.6.4's project icons, temporary directory and question texts (batch S4 of the 2.6.4 catch-up): a
project's icon is found by a bounded breadth-first walk (Icon Composer bundles composited into one SVG, `.icns`
containers, app icon directories before web icons, the shallowest web icon first), stored as a `data:` URL and cleared
when the icon is deleted; the system prompt names the server's temporary directory in its own block after the
environment; the `question` tool's description and the guidance to use it; plan mode's question wording.

Compared against the official 2.6.4 binary. No scenario turns on `all` or `machines`."""
import base64
import os
import re
import shutil
import struct
import time

from parity.registry import scenario

SVG = '<svg xmlns="http://www.w3.org/2000/svg"/>'
PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aWZkAAAAASUVORK5CYII=")


def _icns(chunks):
    body = b"".join(tag.encode() + struct.pack(">I", 8 + len(data)) + data for tag, data in chunks)
    return b"icns" + struct.pack(">I", 8 + len(body)) + body


def _write(path, content):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(content.encode() if isinstance(content, str) else content)


COMPOSER = """{
  "fill-specializations": [
    {"value": {"linear-gradient": ["display-p3:0.2,0.3,0.4,1", "srgb:0.05,0.05,0.05,1"],
               "orientation": {"start": {"x": 0.25, "y": 0}, "stop": {"x": 0.75, "y": 1}}}},
    {"appearance": "dark", "value": {"solid": "gray:0,1"}}
  ],
  "groups": [
    {"hidden": true, "layers": [{"image-name": "hidden.svg"}]},
    {"layers": [
      {"image-name": "front.svg", "fill": {"solid": "srgb:1,0.5,0,1"},
       "position": {"scale": 0.5, "translation-in-points": [64, -32]}},
      {"image-name": "hidden.svg", "hidden": true}
    ]},
    {"layers": [
      {"image-name": "raster.png"},
      {"image-name": "back.svg", "fill": {"linear-gradient": ["display-p3:0.2,0.5,1.1,1", "extended-srgb:0,0.4,1,1"]}}
    ]}
  ]
}"""

# Each fixture project: its files, written under its own folder.
FIXTURES = {
    "composer": {
        "AppIcon.icon/Assets/front.svg": '<svg xmlns="http://www.w3.org/2000/svg"><circle r="1"/></svg>',
        "AppIcon.icon/Assets/back.svg": '<svg xmlns="http://www.w3.org/2000/svg"><rect width="2" height="2"/></svg>',
        "AppIcon.icon/Assets/hidden.svg": '<svg xmlns="http://www.w3.org/2000/svg"><line x2="1"/></svg>',
        "AppIcon.icon/Assets/raster.png": PNG,
        "AppIcon.icon/icon.json": COMPOSER,
        "public/favicon.svg": SVG,
    },
    "icns": {
        "apps/desktop/assets/icon.icns": _icns([("ic04", b"ARGBpackbitsdata"), ("ic12", PNG), ("ic07", PNG)]),
        "favicon.svg": SVG,
    },
    "tauri": {"src-tauri/icons/icon.svg": '<svg xmlns="http://www.w3.org/2000/svg"><circle r="4"/></svg>',
              "favicon.svg": SVG},
    "web": {"site/public/apple-touch-icon.png": PNG, "favicon.svg": SVG},
    "keyword": {
        "AppIcon.icon/Assets/visible.svg": '<svg xmlns="http://www.w3.org/2000/svg"><circle r="3"/></svg>',
        "AppIcon.icon/icon.json": '{"fill": "system-light", "groups": [{"layers": [{"image-name": "visible.svg", '
                                  '"fill": "automatic"}]}]}',
    },
    "skipped": {"node_modules/pkg/favicon.svg": SVG, "src/components/icon.svg": SVG, ".hidden/favicon.svg": SVG},
}


def _icons(ctx, root):
    """Each fixture project's stored icon, by folder name."""
    _, listed = ctx.call("project.list", "GET", "/api/project", record=False)
    rows = listed.get("data", listed) if isinstance(listed, dict) else listed
    out = {}
    for row in rows or []:
        canonical = str(row.get("canonical", ""))
        if os.path.dirname(canonical) == root:
            out[os.path.basename(canonical)] = row.get("icon")
    return dict(sorted(out.items()))


def _resolve(ctx, directory):
    ctx.call("location", "GET", "/api/location", record=False, headers={"x-opencode-directory": directory})


def _settle(ctx, root, want, timeout=30):
    """Poll the project list until `want(icons)` holds (the icon refresh runs in the background)."""
    deadline = time.time() + timeout
    icons = _icons(ctx, root)
    while time.time() < deadline and not want(icons):
        time.sleep(0.3)
        icons = _icons(ctx, root)
    return icons


@scenario("project264", hold_for_title=0)
def project264_icons(ctx):
    """Six fixture projects resolved: a Composer bundle (a gradient fill, a hidden group, a scaled and moved layer
    with a solid fill, a raster and a layer with a gradient fill, painted back to front) beats a favicon; a deep
    `.icns`'s embedded PNG beats a root favicon; `src-tauri/icons` beats the root favicon; a root favicon beats a
    deeper touch icon; a keyword-only fill gives the plain layer; skipped and hidden folders have none. Then the
    web project's icons are deleted and a session is created there (resolving its project again): its icon is
    cleared."""
    ctx.set_script([])
    ctx.make_project()
    root = os.path.join(ctx.project, "projects")
    for name, files in FIXTURES.items():
        for rel, content in files.items():
            _write(os.path.join(root, name, rel), content)
    ctx.start()
    ctx.booted()
    for name in FIXTURES:
        _resolve(ctx, os.path.join(root, name))
    found = [n for n in FIXTURES if n != "skipped"]
    icons = _settle(ctx, root, lambda i: len(i) == len(FIXTURES) and all((i.get(n) or {}).get("url") for n in found))
    ctx.rec("icons", icons)
    shutil.rmtree(os.path.join(root, "web", "site"))
    os.remove(os.path.join(root, "web", "favicon.svg"))
    # A location is resolved once; creating a session there resolves its project again.
    ctx.call("session.web", "POST", "/api/session", {"location": {"directory": os.path.join(root, "web")}},
             record=False)
    ctx.rec("icons.after-delete", _settle(ctx, root, lambda i: not (i.get("web") or {}).get("url")).get("web"))


TEMP = re.compile(r"Prefer (\S+) over generic system temporary directories")
QUESTION = re.compile(r"[^\n]*`question` tool[^\n]*")


def _content(message):
    content = message.get("content")
    if isinstance(content, list):
        return "\n".join(p.get("text", "") for p in content if isinstance(p, dict))
    return content or ""


def _requests(ctx):
    """Each request: the temporary-directory block (its path left out) and the system block before it, the lines
    naming the `question` tool, and the `question` tool's description."""
    out = []
    for request in ctx.mock.main_requests():
        body = request.get("body") or {}
        messages = body.get("messages") or []
        system = [_content(m) for m in messages if m.get("role") == "system"]
        text = "\n\n".join(system)
        blocks = text.split("\n\n")
        temp = [i for i, b in enumerate(blocks) if TEMP.search(b)]
        tools = {t.get("function", {}).get("name"): t.get("function", {}).get("description")
                 for t in body.get("tools") or []}
        conversation = "\n".join(_content(m) for m in messages if m.get("role") != "system")
        out.append({
            "temp": [TEMP.sub("Prefer <tmp> over generic system temporary directories", blocks[i]) for i in temp],
            "temp.after": [blocks[i - 1].splitlines()[-1] if i and blocks[i - 1] else None for i in temp],
            "temp.exists": [os.path.isdir(TEMP.search(blocks[i]).group(1)) for i in temp],
            "question.system": QUESTION.findall(text),
            "question.conversation": QUESTION.findall(conversation),
            "question.tool": tools.get("question"),
        })
    return out


@scenario("project264", hold_for_title=0)
def project264_prompt(ctx):
    """A build turn and a plan turn: the temporary directory's own block after `</env>` (the path left out, and
    whether it exists), the system prompt's `question` guidance, plan mode's question wording and the `question`
    tool's description."""
    ctx.set_script([{"text": "Done."}, {"text": "Planned."}])
    ctx.make_project(config_extra={"permission": {"execute": "deny"}})
    ctx.start()
    ctx.booted()
    sid = ctx.create_session(title="Fixed")
    ctx.prompt(sid, "Hello")
    plan = ctx.create_session("plan.create", title="Fixed", agent="plan")
    ctx.prompt(plan, "Plan it")
    ctx.rec("llm", _requests(ctx))
