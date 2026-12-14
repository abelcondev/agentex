#!/usr/bin/env python3
"""A stand-in for `claude -p --input-format stream-json`, for tests.

Like the real CLI it keeps a permission mode: from `--permission-mode`, then
from `set_permission_mode` requests, which it refuses for bypassPermissions
unless started with `--allow-dangerously-skip-permissions` (or
`--dangerously-skip-permissions`). Each prompt runs one Bash call (two if
the prompt says "twice"): outside bypassPermissions it asks with a
`can_use_tool` request first.
"""
import json
import sys

args = sys.argv[1:]
mode = args[args.index("--permission-mode") + 1] if "--permission-mode" in args else "default"
bypass_ok = mode == "bypassPermissions" or any(
    a in args for a in ("--allow-dangerously-skip-permissions", "--dangerously-skip-permissions")
)
SESSION = "fake-session"
calls = 0


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)


def control_response(request_id, response=None, error=None):
    if error is None:
        body = {"subtype": "success", "request_id": request_id, "response": response or {}}
    else:
        body = {"subtype": "error", "request_id": request_id, "error": error}
    send({"type": "control_response", "response": body})


def on_control(msg):
    global mode
    req = msg["request"]
    rid = msg["request_id"]
    if req.get("subtype") == "set_permission_mode":
        if req["mode"] == "bypassPermissions" and not bypass_ok:
            control_response(rid, error="Cannot set permission mode to bypassPermissions "
                             "because the session was not launched with --dangerously-skip-permissions")
            return
        mode = req["mode"]
        control_response(rid, {"mode": mode})
        send({"type": "system", "subtype": "status", "status": None,
              "permissionMode": mode, "session_id": SESSION})
    else:
        control_response(rid)


def bash_call(key):
    tool_id = f"toolu_{key}"
    tool_input = {"command": "python3 - <<'EOF'\nprint(1)\nEOF"}
    send({"type": "assistant", "parent_tool_use_id": None, "session_id": SESSION,
          "message": {"id": f"msg_{key}", "role": "assistant", "model": "fake",
                      "content": [{"type": "tool_use", "id": tool_id, "name": "Bash",
                                   "input": tool_input}]}})
    allowed = True
    if mode != "bypassPermissions":
        rid = f"perm_{key}"
        send({"type": "control_request", "request_id": rid,
              "request": {"subtype": "can_use_tool", "tool_name": "Bash",
                          "input": tool_input, "tool_use_id": tool_id,
                          "permission_suggestions": []}})
        while True:
            reply = read()
            if reply.get("type") == "control_response" and \
                    reply["response"].get("request_id") == rid:
                allowed = reply["response"]["response"].get("behavior") == "allow"
                break
            if reply.get("type") == "control_request":
                on_control(reply)
    send({"type": "user", "parent_tool_use_id": None, "session_id": SESSION,
          "message": {"role": "user", "content": [
              {"type": "tool_result", "tool_use_id": tool_id,
               "content": f"mode={mode}" if allowed else "denied", "is_error": not allowed}]}})


def turn(msg):
    global calls
    calls += 1
    uuid = msg.get("uuid")
    send(dict(msg, session_id=SESSION))
    send({"type": "system", "subtype": "init", "session_id": SESSION, "model": "fake"})
    for n in range(2 if "twice" in json.dumps(msg.get("message")) else 1):
        bash_call(f"{calls}_{n}")
    send({"type": "assistant", "parent_tool_use_id": None, "session_id": SESSION,
          "message": {"id": f"msg_{calls}b", "role": "assistant", "model": "fake",
                      "content": [{"type": "text", "text": "done"}]}})
    send({"type": "result", "subtype": "success", "is_error": False, "session_id": SESSION,
          "result": "done", "user_message_uuids": [uuid] if uuid else [],
          "usage": {"input_tokens": 1, "output_tokens": 1}})


while True:
    msg = read()
    if msg.get("type") == "control_request":
        on_control(msg)
    elif msg.get("type") == "user":
        turn(msg)
