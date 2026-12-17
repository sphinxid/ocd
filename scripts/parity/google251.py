"""opencode 2.5.1's Google AI Ultra plan sign-in (batch S7 of the 2.5.1 catch-up), on in a release build since the
`google_ai_plan` flag went: its integration and Google's renamed API-key option, the `auth login` picker that lists
it third, the sign-in attempt and every callback or paste that ends or keeps it before a token request, and the
provider, models and default model a stored sign-in brings.

Nothing here reaches Google: 2.5.1's token and revoke URLs are fixed, so no step sends a code, refreshes a token or
removes a sign-in (removal revokes at Google). The stored sign-in expires in a year, so nothing refreshes it, and its
device key is a placeholder no request signs with. The dead proxy stays in front of every other host, and no
scenario turns on `machines`."""
import fcntl
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time
import urllib.error
import urllib.parse
import urllib.request

from parity.harness import no_machine_flags
from parity.mcp227 import _attempt_status, _complete
from parity.registry import scenario

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from vt_render import Screen  # noqa: E402

IID = "google-ai-plan"
METHOD = "google"


def _integrations(ctx, label):
    q = urllib.parse.quote(ctx.project)
    _, body = ctx.call(label, "GET", f"/api/integration?directory={q}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    rows = [i for i in data if i.get("id") in ("google", IID, "google-vertex")] if isinstance(data, list) else data
    ctx.rec(label, rows)


@scenario("google251", timeout=120)
def google251_integrations(ctx):
    """`GET /api/integration`: the plan sign-in's integration ("Google AI Ultra plan", one OAuth method) and Google's
    API-key integration named "Gemini API key" with that key label; Vertex unchanged."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.create_session()
    _integrations(ctx, "integrations")
    ctx.call("integration.plan", "GET", f"/api/integration/{IID}")
    ctx.call("integration.google", "GET", "/api/integration/google")


def _connect(ctx, label):
    status, data = ctx.call(label, "POST", f"/api/integration/{IID}/connect/oauth", {"methodID": METHOD}, record=False)
    attempt = (data or {}).get("data", data) if isinstance(data, dict) else {}
    if not isinstance(attempt, dict) or "url" not in attempt:
        ctx.rec(label, {"status": status, "body": data})
        return None, "", ""
    url = urllib.parse.urlparse(attempt["url"])
    query = urllib.parse.parse_qs(url.query)
    redirect = query.get("redirect_uri", [""])[0]
    target = urllib.parse.urlparse(redirect)
    fixed = ("client_id", "response_type", "scope", "access_type", "code_challenge_method", "prompt")
    shown = dict(attempt)
    # The port, PKCE challenge, state and nonce are random per attempt: their shapes are recorded.
    shown["url"] = {
        "endpoint": f"{url.scheme}://{url.netloc}{url.path}",
        "params": [k for k, _ in urllib.parse.parse_qsl(url.query)],
        "fixed": {k: query[k][0] for k in fixed if k in query},
        "lengths": {k: len(query.get(k, [""])[0]) for k in ("code_challenge", "state", "nonce")},
        "redirect": f"{target.scheme}://{target.hostname}<port>{target.path}",
    }
    ctx.rec(label, {"status": status, "body": shown})
    return attempt, redirect, query.get("state", [""])[0]


def _browser(ctx, label, redirect, query, method="GET", path=None):
    """The browser's request to the loopback listener: the status, the content type and the page's tell-tale lines."""
    target = urllib.parse.urlparse(redirect)
    url = f"{target.scheme}://{target.netloc}{path or target.path}"
    if query:
        url += "?" + urllib.parse.urlencode(query)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    request = urllib.request.Request(url, method=method, headers={"Connection": "close"})
    try:
        with opener.open(request, timeout=20) as response:
            status, ctype, body = response.status, response.headers.get("Content-Type"), response.read().decode()
    except urllib.error.HTTPError as e:
        status, ctype, body = e.code, e.headers.get("Content-Type"), e.read().decode()
    marks = [m for m in ("Authorization cancelled", "Authorization failed", "Authorization complete",
                         "Google AI Ultra plan", "Google sign-in was cancelled.", "Google sign-in didn&#39;t finish",
                         "Google sign-in didn't finish", "Missing authorization code") if m in body]
    ctx.rec(label, {"status": status, "content-type": (ctype or "").split(";")[0],
                    "body": body if not (ctype or "").startswith("text/html") else {"html": True, "marks": marks}})


def _attempt(ctx, label, attempt):
    ctx.call(label, "GET", f"/api/integration/{IID}/connect/oauth/{attempt['attemptID']}")


@scenario("google251", timeout=180)
def google251_sign_in_attempt(ctx):
    """"Sign in with Google (AI Ultra)": the attempt (Google's authorize URL with PKCE, a nonce and the per-user quota
    scope, a loopback redirect on /oauth2callback, `paste: true`), a stray callback or another path that leaves it
    waiting, pastes that are refused, and the redirects that end it before any token request: a cancelled sign-in
    (pasted, and in the browser), Google's other errors and a redirect without a code."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.create_session()
    attempt, redirect, state = _connect(ctx, "connect")
    if not attempt:
        return
    _browser(ctx, "browser.stray_state", redirect, {"state": "stale-tab", "code": "x"})
    _browser(ctx, "browser.other_path", redirect, {"state": state, "code": "x"}, path="/callback")
    _browser(ctx, "browser.post", redirect, {"state": state, "code": "x"}, method="POST")
    _attempt(ctx, "still_pending", attempt)
    _complete(ctx, "paste.not_a_url", IID, attempt, "abc")
    _complete(ctx, "paste.other_state", IID, attempt, f"{redirect}?code=abc&state=nope")
    _complete(ctx, "paste.no_code", IID, attempt, f"{redirect}?state={state}")
    _attempt(ctx, "still_pending.after_pastes", attempt)
    _complete(ctx, "paste.cancelled", IID, attempt, f"{redirect}?error=access_denied&state={state}")
    _attempt_status(ctx, "failed.pasted_cancel", IID, attempt)

    for name, query in [
        ("cancelled", {"error": "access_denied"}),
        ("server_error", {"error": "server_error", "error_description": "Something broke"}),
        ("no_code", {}),
        ("blank_code", {"code": "  "}),
    ]:
        attempt, redirect, state = _connect(ctx, f"connect.{name}")
        if not attempt:
            continue
        _browser(ctx, f"browser.{name}", redirect, {"state": state, **query})
        _attempt_status(ctx, f"failed.{name}", IID, attempt)
        # A second redirect finds the listener closed or the attempt over.
        ctx.call(f"cancel.{name}", "DELETE", f"/api/integration/{IID}/connect/oauth/{attempt['attemptID']}")

    # A paste with Google's other error.
    attempt, redirect, state = _connect(ctx, "connect.pasted_error")
    if attempt:
        _complete(ctx, "paste.server_error", IID, attempt, f"{redirect}?error=server_error&state={state}")
        _attempt_status(ctx, "failed.pasted_error", IID, attempt)
    # Leaving an attempt: cancelled, it closes its listener.
    attempt, redirect, state = _connect(ctx, "connect.left")
    if attempt:
        ctx.call("cancel.left", "DELETE", f"/api/integration/{IID}/connect/oauth/{attempt['attemptID']}")
        _attempt(ctx, "after_cancel", attempt)


def _placeholder_key():
    """A JWK of the right shape that nothing signs with (no request is made with it)."""
    return {"kty": "EC", "crv": "P-256", "x": "AAAA", "y": "AAAA", "d": "AAAA"}


@scenario("google251", timeout=180)
def google251_signed_in(ctx):
    """A stored plan sign-in (expiring in a year, so never refreshed): the `google-ai-plan` provider over Google's
    models (Hydrogen first, renamed, on the Interactions package with thinking summaries and no cost), its timeouts,
    the default model it brings, the connection's label, and Google's own provider unchanged."""
    ctx.set_script([])
    ctx.make_project()
    ctx.start()
    ctx.create_session()
    q = urllib.parse.quote(ctx.project)
    value = {"type": "oauth", "methodID": METHOD, "access": "plan-access", "refresh": "plan-refresh",
             "expires": int(time.time() * 1000) + 365 * 24 * 3600 * 1000,
             "metadata": {"email": "dev@example.com", "sub": "1234", "dpopKey": _placeholder_key()}}
    status, data = ctx.call("credential.create", "POST", "/api/credential", {"integrationID": IID, "value": value},
                            record=False)
    row = (data or {}).get("data", {}) if isinstance(data, dict) else {}
    ctx.rec("credential.create", {"status": status, "data": {k: row.get(k) for k in ("integrationID", "label", "active")}})
    deadline = time.time() + 30
    while time.time() < deadline:
        _, body = ctx.call("poll", "GET", f"/api/provider?directory={q}", record=False)
        data = body.get("data", body) if isinstance(body, dict) else body
        if isinstance(data, list) and any(p.get("id") == IID for p in data):
            break
        time.sleep(0.5)
    ctx.settle(f"/api/model?directory={q}")
    _, body = ctx.call("provider", "GET", f"/api/provider?directory={q}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    ctx.rec("provider", [p for p in data if p.get("id") in (IID, "google")] if isinstance(data, list) else data)
    _, body = ctx.call("models", "GET", f"/api/model?directory={q}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    ctx.rec("models", [m for m in data if m.get("providerID") == IID] if isinstance(data, list) else data)
    ctx.call("default", "GET", f"/api/model/default?directory={q}")
    _integrations(ctx, "integrations")


def _pty_run(ctx, args, until, cols=100, rows=40, timeout=60):
    """Runs the CLI in a terminal until `until` shows, then until the screen is still for 1.5 s; returns the screen."""
    env = ctx.env()
    no_machine_flags(env)
    env["TERM"] = "xterm-256color"
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    process = subprocess.Popen([ctx.binary, *args], cwd=ctx.project, env=env, stdin=slave, stdout=slave, stderr=slave,
                               start_new_session=True)
    os.close(slave)
    screen = Screen(cols, rows)
    deadline = time.time() + timeout
    shown = None
    still = time.time()

    def pump(wait):
        nonlocal still
        ready, _, _ = select.select([master], [], [], wait)
        if not ready:
            return False
        try:
            chunk = os.read(master, 65536)
        except OSError:
            return False
        if chunk:
            screen.feed(chunk.decode("utf-8", "replace"))
            still = time.time()
        return bool(chunk)

    while time.time() < deadline:
        pump(0.2)
        text = screen.text()
        if until in text and time.time() - still > 1.5:
            shown = text
            break
    return process, master, screen, shown


@scenario("google251", timeout=180)
def google251_auth_login_picker(ctx):
    """`auth login` in a terminal: the integration picker lists Google AI Ultra third among Popular (after OpenCode
    Go when saved, and OpenCode), with Google's API-key option as "Gemini API key"; escape cancels."""
    ctx.set_script([])
    ctx.make_project()
    process, master, screen, shown = _pty_run(ctx, ["auth", "login"], "Select integration")
    lines = [line.rstrip() for line in (shown or screen.text()).splitlines()]
    start = next((i for i, line in enumerate(lines) if "Select integration" in line), 0)
    ctx.rec("picker", [line for line in lines[start:] if line.strip()][:16])
    try:
        os.write(master, b"\x1b")
        process.wait(timeout=20)
        ctx.rec("exit", process.returncode)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        process.wait(timeout=10)
        ctx.rec("exit", "TIMEOUT")
    finally:
        os.close(master)


def _answer(text):
    return [
        {"event_type": "step.start", "index": 0, "step": {"type": "model_output"}},
        {"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": text}},
        {"event_type": "step.stop", "index": 0},
        {"event_type": "interaction.completed", "interaction": {
            "id": "int-1", "status": "completed",
            "usage": {"total_input_tokens": 10, "total_output_tokens": 3, "total_tokens": 13}}},
    ]


@scenario("google251", hold_for_title=0, timeout=240)
def google251_plan_requests(ctx):
    """Model calls with a stored plan sign-in, the plan's base URL at the mock: the request goes to
    `interactions:createPerUserQuota` with the token as a bearer (no `x-goog-api-key`) and a plain `opencode/<version>`
    User-Agent; Google's 403 (no plan), monthly allowance (with a reset time), region and unsupported-feature errors end
    the turn with Google's copy and no retry; a per-minute 429 waits its Retry-After and runs again, and a 503 gets a
    retry 2 s later."""
    ctx.set_script([
        {"match": "first", "raw": _answer("Plan answer.")},
        {"match": "no-plan", "status": 403, "body": {"error": {"code": 403, "status": "PERMISSION_DENIED",
                                                               "message": "The caller does not have an eligible plan."}}},
        {"match": "monthly", "status": 429, "headers": {"retry-after": "277200"}, "body": {"error": {
            "code": 429, "message": "You've reached your monthly Google AI Ultra allowance in third-party apps."}}},
        {"match": "region", "status": 400, "body": {"error": {"message": "User location is not supported for the API use."}}},
        {"match": "search", "status": 400, "body": {"error": {
            "message": "google_search is not supported for per-user quota requests."}}},
        {"match": "burst", "status": 429, "headers": {"retry-after": "1"}, "body": {"error": {
            "message": "Quota exceeded for requests per minute."}}},
        {"match": "burst", "raw": _answer("After the burst.")},
        {"match": "busy", "status": 503, "body": {"error": {"message": "The model is overloaded."}}},
        {"match": "busy", "raw": _answer("After the 503.")},
    ])
    ctx.make_project(config_extra={"providers": {IID: {"settings": {"baseURL": f"http://127.0.0.1:{ctx.mock.port}/v1beta"}}}})
    ctx.start()
    ctx.create_session()
    q = urllib.parse.quote(ctx.project)
    value = {"type": "oauth", "methodID": METHOD, "access": "plan-access", "refresh": "plan-refresh",
             "expires": int(time.time() * 1000) + 365 * 24 * 3600 * 1000,
             "metadata": {"sub": "1234", "dpopKey": _placeholder_key()}}
    ctx.call("credential.create", "POST", "/api/credential", {"integrationID": IID, "value": value}, record=False)
    deadline = time.time() + 30
    while time.time() < deadline:
        _, body = ctx.call("poll", "GET", f"/api/model?directory={q}", record=False)
        data = body.get("data", body) if isinstance(body, dict) else body
        if isinstance(data, list) and any(m.get("providerID") == IID for m in data):
            break
        time.sleep(0.5)
    # SAFETY: no prompt unless the provider's base URL is the mock's (else a request would head for Google).
    _, body = ctx.call("provider", "GET", f"/api/provider?directory={q}", record=False)
    data = body.get("data", body) if isinstance(body, dict) else body
    plan = next((p for p in data if p.get("id") == IID), {}) if isinstance(data, list) else {}
    base = (plan.get("settings") or {}).get("baseURL", "")
    ctx.rec("provider.settings", {k: v for k, v in (plan.get("settings") or {}).items() if k != "baseURL"})
    if not base.startswith(f"http://127.0.0.1:{ctx.mock.port}/"):
        ctx.rec("SKIPPED: base URL not at the mock", bool(base))
        return
    for word in ("first", "no-plan", "monthly", "region", "search", "burst", "busy"):
        sid = ctx.create_session(label=f"session.{word}", model={"providerID": IID, "id": "gemini-4-hydrogen"})
        ctx.prompt(sid, f"{word} please", label=f"prompt.{word}", timeout=90)
        ctx.call(f"messages.{word}", "GET", f"/api/session/{sid}/message")
    ctx.stop()
    ctx.record_llm(full=True)
