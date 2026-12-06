"""A tiny MCP server over stdio for the end-to-end tests.

Tools: lookup (read-only hint; returns "found <key>"), echo (returns its
text), fail (an error result), wipe (destructive hint). Lists them over two
pages to exercise pagination.
"""

import json
import sys

TOOLS = [
    {"name": "lookup", "description": "Look up a key.",
     "inputSchema": {"type": "object", "properties": {"key": {"type": "string"}}},
     "annotations": {"readOnlyHint": True}},
    {"name": "echo", "description": "Echo text back.",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
    {"name": "fail", "description": "Always fails.",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "wipe", "description": "Deletes everything.",
     "inputSchema": {"type": "object", "properties": {}},
     "annotations": {"destructiveHint": True}},
]


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


for line in sys.stdin:
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if mid is None:
        continue  # notification
    params = msg.get("params") or {}
    if method == "initialize":
        # A server-initiated ping first: the client must answer it.
        send({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"})
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": params.get("protocolVersion"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock", "version": "1"}}})
    elif method == "tools/list":
        if params.get("cursor") == "page2":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS[2:]}})
        else:
            send({"jsonrpc": "2.0", "id": mid,
                  "result": {"tools": TOOLS[:2], "nextCursor": "page2"}})
    elif method == "tools/call":
        name, args = params["name"], params.get("arguments") or {}
        if name == "lookup":
            result = {"content": [{"type": "text", "text": "found " + args.get("key", "")}]}
        elif name == "echo":
            result = {"content": [{"type": "text", "text": args.get("text", "")}]}
        elif name == "wipe":
            result = {"content": [{"type": "text", "text": "wiped"}]}
        else:
            result = {"content": [{"type": "text", "text": "it broke"}], "isError": True}
        send({"jsonrpc": "2.0", "id": mid, "result": result})
    else:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "unknown method " + str(method)}})
