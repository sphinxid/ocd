#!/usr/bin/env python3
"""Minimal stdio MCP server (legacy 2025-11-25 handshake) for parity scenarios. Its tools/list mixes valid tools
with malformed ones: opencode 2.2 drops the malformed tools and keeps the rest. With `--echo` it lists typed tools
instead and answers every call with the arguments it received (as JSON text). With `--framing` it lists `big` (an
11 MiB result, above the old SDK read buffer) and `huge` (17 MiB without a newline), and writes a line that is not
JSON after the handshake. With `--never` it lists `pick`, whose `choice` is an empty enum (no value matches it)."""
import json
import sys

TOOLS = [
    {"name": "good_one", "description": "A valid tool.", "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}},
    {"name": "bad_schema", "description": "Input schema is not an object.", "inputSchema": {"type": "string"}},
    {"name": "bad_annotations", "description": "Hint is not a boolean.", "inputSchema": {"type": "object"},
     "annotations": {"readOnlyHint": "yes"}},
    {"name": "good_two", "description": "Another valid tool.", "inputSchema": {"type": "object"}},
]

ECHO_TOOLS = [
    {"name": "typed", "description": "Echo typed arguments (closed object).", "inputSchema": {
        "type": "object",
        "properties": {"count": {"type": "integer"}, "flag": {"type": "boolean"},
                       "tags": {"type": "array", "items": {"type": "string"}},
                       "size": {"anyOf": [{"type": "number"}, {"type": "null"}]},
                       "nested": {"type": "object", "properties": {"n": {"type": "integer"}}, "additionalProperties": False}},
        "required": ["count"], "additionalProperties": False}},
    {"name": "open", "description": "Echo arguments (open object).", "inputSchema": {
        "type": "object", "properties": {"count": {"type": "integer"}}}},
]

NEVER_TOOLS = [
    {"name": "pick", "description": "A tool whose choice no value matches.", "inputSchema": {
        "type": "object", "properties": {"choice": {"enum": []}, "label": {"type": "string"}},
        "required": ["choice", "label"]}},
]

FRAMING_TOOLS = [
    {"name": "big", "description": "An 11 MiB result.", "inputSchema": {"type": "object"}},
    {"name": "huge", "description": "17 MiB without a message boundary.", "inputSchema": {"type": "object"}},
]

ECHO = "--echo" in sys.argv[1:]
# `--discover-exit`: dies on the 2026-07-28 `server/discover` probe like servers that terminate on any request before
# `initialize`; `--discover-ignore`: never answers it.
DISCOVER_EXIT = "--discover-exit" in sys.argv[1:]
DISCOVER_IGNORE = "--discover-ignore" in sys.argv[1:]
# `--start-delay=<seconds>`: a server that takes a while before it reads its first message.
for arg in sys.argv[1:]:
    if arg.startswith("--start-delay="):
        import time
        time.sleep(float(arg.split("=", 1)[1]))
FRAMING = "--framing" in sys.argv[1:]
NEVER = "--never" in sys.argv[1:]
# `--prompts`: offers `explain` (a required `topic`, an optional `depth`) answering with text, an embedded text resource
# and a blob, and refusing the topic `rejected` with a JSON-RPC error.
PROMPTS = "--prompts" in sys.argv[1:]


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if mid is None:
        continue
    if method == "server/discover" and DISCOVER_EXIT:
        sys.exit(0)
    if method == "server/discover" and DISCOVER_IGNORE:
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": msg.get("params", {}).get("protocolVersion", "2025-11-25"),
            "capabilities": {"tools": {}, "prompts": {}} if PROMPTS else {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1.0.0"}}})
        if FRAMING:
            sys.stdout.write("not json\n")
            sys.stdout.flush()
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": FRAMING_TOOLS if FRAMING else NEVER_TOOLS if NEVER else ECHO_TOOLS if ECHO else TOOLS}})
    elif method == "tools/call" and FRAMING:
        if msg.get("params", {}).get("name") == "huge":
            sys.stdout.write("x" * (17 * 1024 * 1024))
            sys.stdout.flush()
            continue
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "line\n" * (11 * 1024 * 1024 // 5)}]}})
    elif method == "prompts/list" and PROMPTS:
        send({"jsonrpc": "2.0", "id": mid, "result": {"prompts": [{
            "name": "explain", "description": "Explains a topic.",
            "arguments": [{"name": "topic", "required": True}, {"name": "depth"}]}]}})
    elif method == "prompts/get" and PROMPTS:
        args = msg.get("params", {}).get("arguments") or {}
        if args.get("topic") == "rejected":
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32602, "message": "Invalid topic"}})
            continue
        send({"jsonrpc": "2.0", "id": mid, "result": {"messages": [
            {"role": "user", "content": {"type": "text", "text": "Explain " + json.dumps(args, sort_keys=True)}},
            {"role": "user", "content": {"type": "resource",
                                         "resource": {"uri": "docs://guide", "mimeType": "text/plain", "text": "the guide"}}},
            {"role": "user", "content": {"type": "resource", "resource": {"uri": "docs://logo", "blob": "aGVsbG8="}}}]}})
    elif method == "tools/call":
        text = "received " + json.dumps(msg.get("params", {}).get("arguments")) if ECHO else "ok"
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": text}]}})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "Method not found"}})
