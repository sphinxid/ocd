"""opencode 2.6.4's sign-in and Go changes the server shows (batch S17 of the 2.6.4 catch-up): OpenCode Console's free
limit naming the workspace's Go is `provider.go-active` and never retried, whatever the retry hints say (#69823); a
Go refusal carrying 2.6.4's extended metadata (plan, window, funding source, Console's offered steps) still reads as
`provider.go-access`, and an empty Go balance (402) stays a quota error (#68523, #69619, #70456).

Compared against the official 2.6.4 binary. The CLI changes of the batch (`plugin add` replacing a configured version
and warning about a legacy GUI bundle, which installs from npm; the CLI config's last good copy; `service stop`'s
wait; the Windows port owner; `run` waking only on its own sessions; `auth logout` waiting for plugins and `auth
login` printing the sign-in notice, which need a sign-in) and the terminal UI's are covered by ocd's own tests: none
can run here without the network, a real service or a terminal."""
from parity.registry import scenario

FREE_LIMIT_GO_ACTIVE = {
    "type": "error",
    "error": {
        "type": "FreeLimitGoActiveError",
        "message": "Free usage limit reached. This workspace has OpenCode Go: switch to an OpenCode Go model to keep going.",
    },
    "metadata": {"workspace": "wrk_go_active", "reason": "go_active"},
}

GO_ENDED = {
    "error": {"type": "permission_error", "message": "An active OpenCode Go subscription is required."},
    "metadata": {
        "workspace": "wrk_go",
        "reason": "ended",
        "product": "go-plus",
        "limitName": "5 hour",
        "action": {"kind": "renew", "url": "https://opencode.ai/console/wrk_go/go?comeback=1"},
        "secondary": {"kind": "upgrade", "url": "https://opencode.ai/console/wrk_go/go?upgrade=1"},
    },
}

GO_EMPTY_BALANCE = {
    "type": "error",
    "error": {"type": "CreditsError", "message": "Your OpenCode Go limit is used up."},
    "metadata": {
        "workspace": "wrk_go",
        "source": "go_balance",
        "action": {"kind": "add_balance", "url": "https://opencode.ai/console/wrk_go/billing?credits=1"},
    },
}


def _refused(ctx, label):
    """One prompt the provider refuses (its script turn matches `label`): the stored messages (the error's type, message, status and
    body) and how many requests the provider got (a retried refusal asks again)."""
    before = len(ctx.mock.main_requests())
    sid = ctx.create_session(title=label)
    ctx.prompt(sid, label, timeout=60)
    ctx.call(f"{label}.messages", "GET", f"/api/session/{sid}/message")
    ctx.rec(f"{label}.requests", len(ctx.mock.main_requests()) - before)


@scenario("cli264", hold_for_title=0)
def cli264_go_refusals(ctx):
    """Console's Go-active free limit (429 with `retry-after: 3600` and `x-should-retry: true`) is
    `provider.go-active` with its own message and asked once; a Go refusal with 2.6.4's extended metadata is
    `provider.go-access`; an empty Go balance (402) is `provider.quota`."""
    ctx.set_script([
        {"match": "go-active", "status": 429, "headers": {"retry-after": "3600", "x-should-retry": "true"},
         "body": FREE_LIMIT_GO_ACTIVE},
        {"match": "go-ended", "status": 403, "body": GO_ENDED},
        {"match": "go-balance", "status": 402, "body": GO_EMPTY_BALANCE},
    ])
    ctx.make_project()
    ctx.start()
    _refused(ctx, "go-active")
    _refused(ctx, "go-ended")
    _refused(ctx, "go-balance")
    # `session.created` carries the binary's version.
    ctx.record_events(filt=lambda e: e.get("type") != "session.created")
