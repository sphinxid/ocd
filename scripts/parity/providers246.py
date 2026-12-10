"""opencode 2.4.6 provider changes seen at the mock: Responses replays send tool calls with `status: "completed"`
(#68992), a WebSocket continuation survives a changed `max_output_tokens` (#68610), choice options without a
description go out with `""` on the OpenAI decisions route and in System One criteria (#68743), and the loopback
servers of the provider sign-ins answer the browser as before (#68640: 404 on other paths, the checks' order, 409 on
a second callback, the callback pages). Sign-ins never reach their providers: the token exchange goes to the dead
proxy (ChatGPT, OpenAI, Poe) or to a local token endpoint (GitLab on a local instance)."""
import http.client
import http.server
import json
import threading
import time
import urllib.parse

from parity.image import boot_global, config as media_config, record_media
from parity.mcp227 import _attempt_status
from parity.registry import scenario
from parity.websocket import config as ws_config, finish as ws_finish


def _responses(ctx, transport="http"):
    return {"model": "mockr/m1", "providers": {"mockr": {
        "name": "Mock Responses", "package": "@opencode/ai/providers/openai",
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test", "transport": transport},
        "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 4096}}}}}}


@scenario("providers246")
def providers246_responses_tool_status(ctx):
    """A read tool round trip over HTTP Responses: the replayed `function_call` carries `status: "completed"` (after
    `arguments`), next to its output."""
    ctx.set_script([
        {"tools": [{"name": "read", "args": {"path": "$PROJECT/hello.txt"}, "id": "call_1"}]},
        {"text": "The file says hi."},
        {"text": "Still hi."},
    ])
    ctx.make_project(files={"hello.txt": "hi there\n"}, config_extra=_responses(ctx))
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "what is in hello.txt?")
    ctx.prompt(sid, "and again?")
    ctx.call("messages", "GET", f"/api/session/{sid}/message")
    ctx.stop()
    ctx.record_llm(full=True)


@scenario("providers246")
def providers246_ws_budget_change(ctx):
    """On the Responses WebSocket, a step whose output budget changed (the context left after the last answer's
    70 000 input tokens is smaller than the model's 32 000 output tokens) still continues the chain: the frame has
    `previous_response_id`, only the new input and the new `max_output_tokens` (2.4.5 sent the whole conversation)."""
    ctx.set_script([
        {"tools": [{"name": "read", "args": {"path": "$PROJECT/hello.txt"}, "id": "call_1"}]},
        {"text": "The file says hi.", "usage": {"prompt_tokens": 70000, "completion_tokens": 4}},
        {"text": "Second answer.", "usage": {"prompt_tokens": 71000, "completion_tokens": 4}},
        {"text": "Third answer.", "usage": {"prompt_tokens": 72000, "completion_tokens": 4}},
    ])
    extra = {"providers": {"mockws": {
        "name": "Mock WS", "package": "@opencode/ai/providers/openai",
        "settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1", "apiKey": "test", "transport": "websocket"},
        "models": {"m1": {"name": "Mock One", "limit": {"context": 100000, "output": 32000}}}}}}
    ctx.make_project(files={"hello.txt": "hi there\n", "opencode.json": ws_config(ctx, extra)})
    ctx.start()
    sid = ctx.create_session()
    ctx.prompt(sid, "what is in hello.txt?")
    ctx.prompt(sid, "and again?")
    ctx.prompt(sid, "third")
    ws_finish(ctx, sid)


@scenario("providers246", hold_for_title=0)
def providers246_decision_descriptions(ctx):
    """POST /generate/decisions with a choice option that has no description: the OpenAI decisions route sends it
    with `description: ""` (Parallel rejects it otherwise), System One sends `""` as its criterion (was null)."""
    port = ctx.mock.port
    openai = {"oai": {"name": "OAI", "package": "@opencode/ai/providers/vercel-ai-gateway/decisions",
                      "settings": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "test"},
                      "models": {"luna": {"name": "Luna", "type": "decision"}}}}
    cfg = media_config(port, decision_models={"jev": {"name": "Jev", "type": "decision"}}, extra=openai)
    ctx.mock.media = [
        {"match": '"jev"', "json": {"model": "jev-1.13", "answers": {
            "department": {"type": "choice", "choice": "technical", "probabilities": {"technical": 0.7, "billing": 0.3},
                           "confidence": 0.7},
            "greeting": {"type": "choice", "choice": "true", "probabilities": {"true": 0.9, "false": 0.1},
                         "confidence": 0.9}},
            "usage": {"input_tokens": 12, "output_tokens": 2}}},
        {"match": '"luna"', "json": {"model": "luna-1", "answers": [
            {"type": "choice", "name": "department", "choice": "technical",
             "probabilities": [{"value": "billing", "probability": 0.3}, {"value": "technical", "probability": 0.7}],
             "confidence": 0.7}],
            "usage": {"input_tokens": 10, "output_tokens": 1, "total_tokens": 11}}},
    ]
    boot_global(ctx, cfg)
    url = "/api/experimental/generate/decisions"
    department = {"name": "department", "type": "choice", "instructions": "Which team?",
                  "choices": [{"value": "billing", "description": "Payments"}, {"value": "technical"}]}
    greeting = {"name": "greeting", "type": "choice", "instructions": "Is this a greeting?",
                "choices": [{"value": True}, {"value": False}]}
    parts = [{"type": "text", "text": "The app crashes on start."}]
    ctx.call("decisions.system-one", "POST", url,
             {"model": {"providerID": "deciders", "id": "jev"}, "input": parts, "questions": [department, greeting]})
    ctx.call("decisions.openai", "POST", url,
             {"model": {"providerID": "oai", "id": "luna"}, "input": parts, "questions": [department]})
    record_media(ctx)


class _TokenEndpoint:
    """A local GitLab instance's token endpoint that refuses every grant (`invalid_grant`) after 2 s, so a second
    callback arrives while the first is held, and the held one is answered with the sign-in's own failure page."""

    def __init__(self):
        self.requests = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):  # noqa: N802
                length = int(self.headers.get("content-length") or 0)
                body = urllib.parse.parse_qs(self.rfile.read(length).decode())
                time.sleep(2)
                outer.requests.append({"path": self.path, "grant_type": body.get("grant_type"),
                                       "code": body.get("code")})
                data = json.dumps({"error": "invalid_grant", "error_description": "The provided authorization grant is invalid."}).encode()
                self.send_response(400)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def _get(port, path, method="GET"):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    try:
        conn.request(method, path)
        response = conn.getresponse()
        return {"status": response.status, "content-type": response.getheader("content-type"),
                "body": response.read().decode("utf-8", "replace")}
    except OSError as error:
        return {"error": type(error).__name__}
    finally:
        conn.close()


def _connect(ctx, label, iid, method, answer=None):
    body = {"methodID": method}
    if answer is not None:
        body["answer"] = answer
    status, data = ctx.call(label, "POST", f"/api/integration/{iid}/connect/oauth", body, record=False)
    attempt = (data or {}).get("data", data) if isinstance(data, dict) else {}
    if not isinstance(attempt, dict) or "url" not in attempt:
        ctx.rec(label, {"status": status, "body": data})
        return None, None, "", ""
    query = urllib.parse.parse_qs(urllib.parse.urlparse(attempt["url"]).query)
    redirect = urllib.parse.urlparse(query.get("redirect_uri", [""])[0])
    ctx.rec(label, {"status": status, "redirect": f"{redirect.scheme}://{redirect.hostname}<port>{redirect.path}"})
    return attempt, redirect.port, redirect.path, query.get("state", [""])[0]


def _status(ctx, label, iid, attempt, mask=False):
    """The attempt's outcome; `mask` keeps only the status of a token exchange that met the dead proxy (Bun's and
    reqwest's connection errors differ)."""
    if not mask:
        _attempt_status(ctx, label, iid, attempt)
        return
    deadline = time.time() + 20
    while True:
        _, data = ctx.call(label, "GET", f"/api/integration/{iid}/connect/oauth/{attempt['attemptID']}", record=False)
        data = (data or {}).get("data", data) if isinstance(data, dict) else data
        status = data.get("status") if isinstance(data, dict) else data
        if status != "pending" or time.time() > deadline:
            break
        time.sleep(0.2)
    ctx.rec(label, {"status": status})


@scenario("providers246", timeout=300)
def providers246_oauth_loopback_answers(ctx):
    """What each provider sign-in's loopback server answers: another path, a POST, a redirect with the wrong state
    and an error, one without a code, a declined one, and a good one whose duplicate gets 409 while the first waits
    for the token exchange (OpenAI's Codex browser login answers at once and takes no second one). Each probe that
    ends a sign-in starts the next one."""
    token = _TokenEndpoint()
    ctx.env_extra["GITLAB_OAUTH_CLIENT_ID"] = "local-gitlab-app"
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.create_session()
    gitlab = {"instanceUrl": f"http://127.0.0.1:{token.port}"}
    signins = [
        ("poe", "browser", None),
        ("openai", "chatgpt-browser", None),
        ("openai", "chatgpt-token-sharing", None),
        ("gitlab", "pkce", gitlab),
    ]
    try:
        for iid, method, answer in signins:
            label = f"{iid}.{method}"
            # Poe's and OpenAI's browser exchanges meet the dead proxy: Bun's and reqwest's errors differ.
            dead_proxy = iid == "poe" or method == "chatgpt-browser"
            # 1: another path and a POST, then the wrong state with an error.
            attempt, port, path, state = _connect(ctx, f"{label}.connect.1", iid, method, answer)
            if not attempt:
                continue
            ctx.rec(f"{label}.other_path", _get(port, "/nope?code=abc&state=" + urllib.parse.quote(state)))
            post = _get(port, f"{path}?code=abc&state={urllib.parse.quote(state)}", "POST")
            ctx.rec(f"{label}.post", post)
            if post.get("status") != 404:
                # OpenAI's handlers take any method, so the POST ended the sign-in: the next probe gets its own.
                _status(ctx, f"{label}.status.post", iid, attempt, mask=dead_proxy)
                attempt, port, path, state = _connect(ctx, f"{label}.connect.1b", iid, method, answer)
            ctx.rec(f"{label}.wrong_state", _get(port, f"{path}?error=access_denied&state=nope"))
            _status(ctx, f"{label}.status.1", iid, attempt)
            # 2: no code.
            attempt, port, path, state = _connect(ctx, f"{label}.connect.2", iid, method, answer)
            ctx.rec(f"{label}.no_code", _get(port, f"{path}?state={urllib.parse.quote(state)}"))
            _status(ctx, f"{label}.status.2", iid, attempt)
            # 3: declined.
            attempt, port, path, state = _connect(ctx, f"{label}.connect.3", iid, method, answer)
            ctx.rec(f"{label}.declined",
                    _get(port, f"{path}?error=access_denied&error_description=User%20said%20no&state={urllib.parse.quote(state)}"))
            _status(ctx, f"{label}.status.3", iid, attempt)
            # 4: a good redirect. GitLab's exchange (the local endpoint) waits 2 s, so a second callback meanwhile
            # gets 409; the other exchanges end at once (the dead proxy, or no client ID), so only the answer is kept.
            attempt, port, path, state = _connect(ctx, f"{label}.connect.4", iid, method, answer)
            good = f"{path}?code=abc&state={urllib.parse.quote(state)}"
            held = {}
            thread = threading.Thread(target=lambda: held.update(_get(port, good)))
            thread.start()
            if iid == "gitlab":
                time.sleep(1.0)
                ctx.rec(f"{label}.duplicate", _get(port, good))
            thread.join(30)
            # Poe's exchange met the dead proxy: Bun's and reqwest's connection errors differ, so only the status.
            masked = iid == "poe"
            ctx.rec(f"{label}.good", {"status": held.get("status"), "content-type": held.get("content-type")}
                    if masked else held)
            _status(ctx, f"{label}.status.4", iid, attempt, mask=dead_proxy)
        ctx.rec("gitlab.token.requests", token.requests)
    finally:
        token.close()
    ctx.stop()
