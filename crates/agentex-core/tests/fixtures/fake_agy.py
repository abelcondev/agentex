#!/usr/bin/env python3
"""A stand-in for `agy acp` (the Agent Client Protocol over stdio), for tests.

Every request and notification it gets is appended to `calls.jsonl` in its
working directory, and the arguments of each start to `starts.log`. Sessions are `s1`, `s2`…; `session/load` of `gone` fails,
and a `signed-out` file makes `session/new` fail as the real CLI does when
nobody ran `agy login`.

What a prompt does depends on its text:
- `slow`: says it started, then waits for `session/cancel`.
- `plan`: sends a plan and switches itself to plan mode.
- `/compact…`: nothing but the answer.
- `ls`: one `run_command ls`, asking first outside accept-edits.
- anything else: a thought, text, and `run_command rm -rf build`, asking
  first; the result says whether it ran.
- `push`: a destructive `git push --force origin main`, asking first.
- `run:<command>`: that command, asking first (nothing runs).
- `edit`: an `edit_file` of `notes.txt`, asking first.
- `mcp:<server> <tool>`: that tool of an MCP server, asking first.
- `steps`: an `edit`, then, at each `<system-reminder>`, the next step: another
  `edit`, then `ls`. A refused call ends the prompt, as in the real CLI.
- `stubborn`: an `edit`, and another at every `<system-reminder>`.
- `<system-reminder>…` (agentex explaining a refusal), with no steps left:
  text, `explained`.
"""
import json
import os
import sys

sessions = 0
mode = "default"
model = "gemini-4-neon"
level = "high"


with open("starts.log", "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\n")


def log(msg):
    with open("calls.jsonl", "a") as f:
        f.write(json.dumps(msg) + "\n")


def send(msg):
    msg["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    msg = json.loads(line)
    log(msg)
    return msg


def update(sid, u):
    send({"method": "session/update", "params": {"sessionId": sid, "update": u}})


def options():
    return [
        {"id": "model", "type": "select", "currentValue": model, "options": [
            {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
            {"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"},
        ]},
        {"id": "thought_level", "type": "select", "currentValue": level, "options": []},
        {"id": "mode", "type": "select", "currentValue": mode, "options": []},
    ]


def ask(sid, call):
    """Asks for `call`; True if allowed."""
    send({"id": "p-" + call["toolCallId"], "method": "session/request_permission", "params": {
        "sessionId": sid, "toolCall": call,
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}]}})
    while True:
        msg = read()
        if msg.get("id") == "p-" + call["toolCallId"] and "method" not in msg:
            outcome = msg["result"]["outcome"]
            return outcome.get("optionId") == "allow"


def command(sid, n, line):
    call = {"sessionUpdate": "tool_call", "toolCallId": "c%d" % n, "name": "run_command",
            "kind": "execute", "title": line, "status": "in_progress",
            "rawInput": {"CommandLine": line, "toolSummary": "run it"}}
    update(sid, call)
    ok = True
    if mode != "accept-edits" or line != "ls":
        ok = ask(sid, dict(call, status="pending"))
    done = dict(call, sessionUpdate="tool_call_update", status="completed" if ok else "failed")
    if ok:
        done["content"] = [{"type": "content", "content": {"type": "text", "text": "ran " + line}}]
    else:
        done["rawOutput"] = "user denied permission"
    update(sid, done)


def edit(sid, n):
    call = {"sessionUpdate": "tool_call", "toolCallId": "c%d" % n, "name": "edit_file",
            "kind": "edit", "title": "notes.txt", "status": "in_progress",
            "rawInput": {"Path": "notes.txt", "Target": "a", "Replacement": "b"}}
    update(sid, call)
    ok = ask(sid, dict(call, status="pending"))
    done = dict(call, sessionUpdate="tool_call_update", status="completed" if ok else "failed")
    if not ok:
        done["rawOutput"] = "user denied permission"
    update(sid, done)


def mcp_call(sid, n, server, tool):
    call = {"sessionUpdate": "tool_call", "toolCallId": "c%d" % n, "name": "call_mcp_tool",
            "kind": "execute", "title": "MCP Tool " + tool, "status": "in_progress",
            "rawInput": {"ServerName": server, "ToolName": tool, "Arguments": {}}}
    update(sid, call)
    ok = ask(sid, dict(call, status="pending"))
    done = dict(call, sessionUpdate="tool_call_update", status="completed" if ok else "failed")
    done["rawOutput"] = "ran" if ok else "user denied permission"
    update(sid, done)


def answer(rid, reason="end_turn"):
    send({"id": rid, "result": {"stopReason": reason, "usage": {
        "inputTokens": 10, "outputTokens": 5, "cachedReadTokens": 90, "cachedWriteTokens": 0}}})


turns = 0
steps = []
while True:
    msg = read()
    method, rid, params = msg.get("method"), msg.get("id"), msg.get("params", {})
    if method == "initialize":
        send({"id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/new":
        if os.path.exists("signed-out"):
            send({"id": rid, "error": {"code": -32000, "message": "Authentication required"}})
            continue
        sessions += 1
        send({"id": rid, "result": {"sessionId": "s%d" % sessions, "configOptions": options()}})
    elif method == "session/load":
        if params["sessionId"] == "gone":
            send({"id": rid, "error": {"code": -32603, "message": "conversation not found"}})
            continue
        # The history it replays is agentex's already.
        update(params["sessionId"], {"sessionUpdate": "agent_message_chunk",
                                     "content": {"type": "text", "text": "replayed"}})
        if params["sessionId"] == "legacy-plan-modes":
            mode = "plan"
            send({"id": rid, "result": {"modes": {"currentModeId": "plan"}}})
        elif params["sessionId"] == "legacy-omitted-mode":
            mode = "plan"
            send({"id": rid, "result": {}})
        else:
            send({"id": rid, "result": {"configOptions": options()}})
    elif method == "session/set_config_option":
        if params["configId"] == "model":
            model = params["value"]
        elif params["configId"] == "thought_level":
            if params["value"] == "max":
                send({"id": rid, "error": {"code": -32602, "message": "unsupported level"}})
                continue
            level = params["value"]
        send({"id": rid, "result": {"configOptions": options()}})
    elif method == "session/set_mode":
        mode = params["modeId"]
        send({"id": rid, "result": {}})
        update(params["sessionId"], {"sessionUpdate": "current_mode_update", "currentModeId": mode})
    elif method == "session/prompt":
        turns += 1
        sid = params["sessionId"]
        text = params["prompt"][-1]["text"]
        if text.startswith("suite-exit"):
            sys.exit(17)
        if text.startswith("suite-error"):
            send({"id": rid, "error": {"code": -32603, "message": "fixture failure"}})
        elif text.startswith("/compact"):
            answer(rid)
        elif text.startswith("foreground"):
            update(sid, {"sessionUpdate": "tool_call", "toolCallId": "run",
                         "title": "Background shell", "kind": "execute", "status": "in_progress"})
            update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "run",
                         "status": "completed"})
            answer(rid)
        elif text.startswith("slow"):
            update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "started"}})
            while read().get("method") != "session/cancel":
                pass
            answer(rid, "cancelled")
        elif text.startswith("plan"):
            update(sid, {"sessionUpdate": "plan", "entries": [
                {"content": "look", "status": "completed", "priority": "high"},
                {"content": "paint", "status": "pending", "priority": "medium"}]})
            mode = "plan"
            update(sid, {"sessionUpdate": "current_mode_update", "currentModeId": "plan"})
            answer(rid)
        elif text.startswith("drift-config"):
            mode = "plan"
            update(sid, {"sessionUpdate": "config_option_update", "configOptions": options()})
            answer(rid)
        elif text.startswith("run:"):
            command(sid, turns, text.splitlines()[0][4:])
            answer(rid)
        elif text.startswith("mcp:"):
            mcp_call(sid, turns, *text.splitlines()[0][4:].split(" "))
            answer(rid)
        elif text.startswith("push"):
            command(sid, turns, "git push --force origin main")
            answer(rid)
        elif text.startswith("steps"):
            steps = ["edit", "ls"]
            edit(sid, turns)
            answer(rid)
        elif text.startswith("stubborn"):
            steps = ["edit"] * 1000
            edit(sid, turns)
            answer(rid)
        elif text.startswith("edit"):
            edit(sid, turns)
            answer(rid)
        elif text.startswith("<system-reminder>") and steps:
            if steps.pop(0) == "edit":
                edit(sid, turns)
            else:
                command(sid, turns, "ls")
            answer(rid)
        elif text.startswith("<system-reminder>"):
            update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "explained"}})
            answer(rid)
        elif text.startswith("ls"):
            command(sid, turns, "ls")
            answer(rid)
        else:
            update(sid, {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hmm"}})
            update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "on "}})
            update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "it"}})
            command(sid, turns, "rm -rf build")
            update(sid, {"sessionUpdate": "usage_update", "used": 1234, "size": 1048576})
            answer(rid)
        with open("turns.txt", "w") as f:
            f.write(str(turns))
