#!/usr/bin/env python3
"""A stand-in for `claude -p --input-format stream-json`, for tests.

Like the real CLI it keeps a permission mode: from `--permission-mode`, then
from `set_permission_mode` requests, which it refuses for bypassPermissions
unless started with `--allow-dangerously-skip-permissions` (or
`--dangerously-skip-permissions`). Each prompt runs one Bash call (two if
the prompt says "twice"): outside bypassPermissions it asks with a
`can_use_tool` request first. A prompt that says "edit" runs a Write call
instead, asking first outside bypassPermissions and acceptEdits, as the
real CLI does, and writes the file if allowed. One that says "force-push" asks
to run a destructive command, and one that starts with "run:" the command after
it (nothing runs). One that starts with "tool:" calls the tool named after it,
with the JSON input that follows, and asks only if `--settings` has an ask rule
for it. A message that comes during a call
joins the turn after its result. The messages it gets go to `prompts.log`,
the arguments of each start to `starts.log`, what turns artifacts on to
`artifact_env.txt`, what keeps claude.ai's connectors out to
`connectors_env.txt`, and the control requests about MCP servers to `mcp.log`.
Their status is that of `mcp_status.json`, by name; an `old-cli` file makes it
a CLI that can't be given servers, and a `no-conversation` file one that ends
at once. MCP tools of theirs ask.
"""
import json
import os
import sys

args = sys.argv[1:]
mode = args[args.index("--permission-mode") + 1] if "--permission-mode" in args else "default"
bypass_ok = mode == "bypassPermissions" or any(
    a in args for a in ("--allow-dangerously-skip-permissions", "--dangerously-skip-permissions")
)
SESSION = "fake-session"
calls = 0
queued = []
with open("starts.log", "a") as f:
    f.write(json.dumps(args) + "\n")
with open("artifact_env.txt", "w") as f:
    f.write(os.environ.get("CLAUDE_CODE_ARTIFACT", ""))
with open("connectors_env.txt", "w") as f:
    f.write(os.environ.get("ENABLE_CLAUDEAI_MCP_SERVERS", ""))
if os.path.exists("no-conversation"):
    sys.exit("No conversation found")
own_servers = {}
if "--resume" in args:
    with open("resumed.txt", "w") as f:
        f.write(args[args.index("--resume") + 1])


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


def on_mcp(req, rid):
    global own_servers
    with open("mcp.log", "a") as f:
        f.write(json.dumps(req) + "\n")
    if req["subtype"] == "mcp_set_servers":
        if os.path.exists("old-cli"):
            control_response(rid, error="Unsupported control request subtype: mcp_set_servers")
            return
        own_servers = req["servers"]
        control_response(rid, {"added": list(own_servers), "removed": [], "errors": {}})
    elif req["subtype"] == "mcp_status":
        said = {}
        if os.path.exists("mcp_status.json"):
            with open("mcp_status.json") as f:
                said = json.load(f)
        control_response(rid, {"mcpServers": [
            dict({"name": n, "status": "connected", "tools": []}, **said.get(n, {}))
            for n in own_servers]})
    else:
        control_response(rid)


def on_control(msg):
    global mode
    req = msg["request"]
    rid = msg["request_id"]
    if req.get("subtype", "").startswith("mcp_"):
        on_mcp(req, rid)
        return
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


def tool_call(key, name, tool_input, skips):
    tool_id = f"toolu_{key}"
    send({"type": "assistant", "parent_tool_use_id": None, "session_id": SESSION,
          "message": {"id": f"msg_{key}", "role": "assistant", "model": "fake",
                      "content": [{"type": "tool_use", "id": tool_id, "name": name,
                                   "input": tool_input}]}})
    allowed = True
    message = "denied"
    if mode not in skips:
        rid = f"perm_{key}"
        send({"type": "control_request", "request_id": rid,
              "request": {"subtype": "can_use_tool", "tool_name": name,
                          "input": tool_input, "tool_use_id": tool_id,
                          "permission_suggestions": []}})
        while True:
            reply = read()
            if reply.get("type") == "control_response" and \
                    reply["response"].get("request_id") == rid:
                answer = reply["response"]["response"]
                allowed = answer.get("behavior") == "allow"
                message = answer.get("message", message)
                break
            if reply.get("type") == "control_request":
                on_control(reply)
            elif reply.get("type") == "user":
                queued.append(reply)
    if allowed and name == "Write":
        with open(tool_input["file_path"], "w") as f:
            f.write(tool_input["content"])
    send({"type": "user", "parent_tool_use_id": None, "session_id": SESSION,
          "message": {"role": "user", "content": [
              {"type": "tool_result", "tool_use_id": tool_id,
               "content": f"mode={mode}" if allowed else message, "is_error": not allowed}]}})
    while queued:
        joined = queued.pop(0)
        log_prompt(joined)
        send(dict(joined, session_id=SESSION))


def text_of(msg):
    content = msg["message"]["content"]
    return content if isinstance(content, str) else " ".join(b.get("text", "") for b in content)


def log_prompt(msg):
    text = text_of(msg)
    with open("prompts.log", "a") as f:
        f.write(json.dumps(text) + "\n")


def bash_call(key, command="python3 - <<'EOF'\nprint(1)\nEOF"):
    tool_call(key, "Bash", {"command": command}, ("bypassPermissions",))


def write_call(key):
    tool_call(key, "Write", {"file_path": "edited.txt", "content": "x"},
              ("bypassPermissions", "acceptEdits"))


def named_call(key, name, tool_input):
    settings = json.loads(args[args.index("--settings") + 1]) if "--settings" in args else {}
    rules = settings.get("permissions", {}).get("ask", [])
    asks = any(name == r or name.startswith(r + "__") for r in rules)
    asks = asks or any(name.startswith(f"mcp__{s}__") for s in own_servers)
    tool_call(key, name, tool_input, () if asks else (mode,))


def turn(msg):
    global calls
    calls += 1
    log_prompt(msg)
    uuid = msg.get("uuid")
    send(dict(msg, session_id=SESSION))
    send({"type": "system", "subtype": "init", "session_id": SESSION, "model": "fake"})
    text = json.dumps(msg.get("message"))
    if "suite-exit" in text:
        sys.exit(17)
    if "suite-error" in text or "slow" in text:
        if "slow" in text:
            send({"type": "stream_event", "parent_tool_use_id": None,
                  "event": {"type": "content_block_delta", "index": 0,
                            "delta": {"type": "text_delta", "text": "started"}}})
            while True:
                req = read()
                if req.get("request", {}).get("subtype") == "interrupt":
                    if "unresponsive" in text:
                        import socket, subprocess
                        channel = socket.socket(socket.AF_UNIX)
                        channel.connect("tool.sock")
                        # A tool holding its own copy of this descriptor.
                        subprocess.run(["sleep", "15"], pass_fds=[channel.fileno()])
                    control_response(req["request_id"], {"cancelled": []})
                    break
        send({"type": "result", "subtype": "error_during_execution", "is_error": True,
              "session_id": SESSION, "result": "fixture failure", "user_message_uuids": [uuid]})
        return
    for n in range(2 if "twice" in text else 1):
        if text_of(msg).startswith("run:"):
            bash_call(f"{calls}_{n}", text_of(msg).splitlines()[0][4:])
        elif text_of(msg).startswith("tool:"):
            name, tool_input = text_of(msg).splitlines()[0][5:].split(" ", 1)
            named_call(f"{calls}_{n}", name, json.loads(tool_input))
        elif "force-push" in text:
            bash_call(f"{calls}_{n}", "git push --force origin main")
        else:
            (write_call if "edit" in text else bash_call)(f"{calls}_{n}")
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
        if not text_of(msg).startswith("<system-reminder>"):
            turn(msg)
            continue
        # A reminder the turn ended without: agentex asks for it back.
        while True:
            req = read()
            if req.get("request", {}).get("subtype") == "cancel_async_message":
                control_response(req["request_id"], {"cancelled": True})
                break
            on_control(req)
