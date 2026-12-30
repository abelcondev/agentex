#!/usr/bin/env python3
"""A stand-in for `codex app-server` (v2 JSON-RPC 2.0 over stdio), for tests.

Also handles `--version` and `login status` so `codex::status` can be tested.
Every JSON-RPC message received is appended to `calls.jsonl` in the working
directory. Threads are `th1`, `th2`...; `thread/resume` of `gone` fails, and
a `signed-out` file makes `account/read` report no account.

The MCP servers of its own are those of `codex_mcp.json`: `read` is the answer
to `config/read`, `status` what each does when a thread starts it, `marks` the
annotations of a tool, by its name. A `no-config-read` file makes it a CLI that
doesn't know `config/read`.
"""
import json
import os
import sys
import time

if len(sys.argv) >= 2 and sys.argv[1] == "--version":
    print("codex-cli 0.178.0")
    sys.exit(0)

if len(sys.argv) >= 3 and sys.argv[1] == "login" and sys.argv[2] == "status":
    if os.path.exists("signed-out"):
        print("Not logged in")
        sys.exit(1)
    print("Logged in using ChatGPT")
    sys.exit(0)

threads = 0
turns = 0
req_counter = 0
total_in = 0
total_out = 0
total_cached = 0


def log(msg):
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "calls.jsonl")
    with open(path, "a") as f:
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


def notify(method, params):
    send({"method": method, "params": params})


def server_request(method, params):
    global req_counter
    req_counter += 1
    rid = f"srv-{req_counter}"
    send({"id": rid, "method": method, "params": params})
    while True:
        msg = read()
        if msg.get("id") == rid and "method" not in msg:
            return msg.get("result", {})


def run_command(tid, turn_id, item_id, cmd):
    item = {
        "id": item_id,
        "type": "commandExecution",
        "command": cmd,
        "cwd": os.getcwd(),
        "status": "inProgress",
        "commandActions": [],
    }
    notify("item/started", {"threadId": tid, "turnId": turn_id, "startedAtMs": 1, "item": item})
    res = server_request("item/commandExecution/requestApproval", {
        "threadId": tid,
        "turnId": turn_id,
        "itemId": item_id,
        "command": cmd,
        "cwd": os.getcwd(),
        "startedAtMs": 1,
    })
    decision = res.get("decision", "decline")
    approved = decision in ("accept", "acceptForSession")
    if approved:
        notify("item/commandExecution/outputDelta", {
            "threadId": tid, "turnId": turn_id, "itemId": item_id, "delta": f"ran {cmd}\n",
        })
        done = dict(item, status="completed", exitCode=0, aggregatedOutput=f"ran {cmd}")
    else:
        done = dict(item, status="declined", exitCode=1, aggregatedOutput="")
    notify("item/completed", {"threadId": tid, "turnId": turn_id, "completedAtMs": 2, "item": done})


def run_file_change(tid, turn_id, item_id, path="notes.txt"):
    changes = [{
        "path": path,
        "kind": {"type": "update", "move_path": None},
        "diff": f"--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n",
    }]
    item = {
        "id": item_id,
        "type": "fileChange",
        "changes": changes,
        "status": "inProgress",
    }
    notify("item/started", {"threadId": tid, "turnId": turn_id, "startedAtMs": 1, "item": item})
    res = server_request("item/fileChange/requestApproval", {
        "threadId": tid,
        "turnId": turn_id,
        "itemId": item_id,
        "startedAtMs": 1,
    })
    decision = res.get("decision", "decline")
    approved = decision in ("accept", "acceptForSession")
    if approved:
        notify("item/fileChange/outputDelta", {
            "threadId": tid, "turnId": turn_id, "itemId": item_id, "delta": f"patched {path}\n",
        })
        done = dict(item, status="completed")
    else:
        done = dict(item, status="declined")
    notify("item/completed", {"threadId": tid, "turnId": turn_id, "completedAtMs": 2, "item": done})


def emit_usage(tid, turn_id):
    global total_in, total_out, total_cached
    total_in += 10
    total_out += 5
    total_cached += 90
    notify("thread/tokenUsage/updated", {
        "threadId": tid,
        "turnId": turn_id,
        "tokenUsage": {
            "modelContextWindow": 400000,
            "last": {
                "inputTokens": 1234,
                "cachedInputTokens": 90,
                "outputTokens": 5,
                "reasoningOutputTokens": 0,
                "totalTokens": 1239,
            },
            "total": {
                "inputTokens": total_in,
                "cachedInputTokens": total_cached,
                "outputTokens": total_out,
                "reasoningOutputTokens": 0,
                "totalTokens": total_in + total_out,
            },
        },
    })


bg_terminals = {}


def handle_bg_rpc(method, rid, params):
    if method == "thread/backgroundTerminals/list":
        if os.path.exists("no-bg-terminals"):
            send({"id": rid, "error": {"code": -32601, "message": "method not found"}})
            return True
        tid = params.get("threadId", "")
        items = list(bg_terminals.get(tid, []))
        cursor = params.get("cursor")
        if len(items) > 1 and not cursor:
            send({"id": rid, "result": {"data": items[:1], "nextCursor": "p2"}})
        elif len(items) > 1 and cursor == "p2":
            send({"id": rid, "result": {"data": items[1:], "nextCursor": None}})
        else:
            send({"id": rid, "result": {"data": items, "nextCursor": None}})
        return True
    if method == "thread/backgroundTerminals/terminate":
        if os.path.exists("no-bg-terminals"):
            send({"id": rid, "error": {"code": -32601, "message": "method not found"}})
            return True
        tid = params.get("threadId", "")
        pid = params.get("processId", "")
        items = bg_terminals.get(tid, [])
        before = len(items)
        bg_terminals[tid] = [t for t in items if t["processId"] != pid]
        send({"id": rid, "result": {"terminated": len(bg_terminals[tid]) < before}})
        return True
    return False


def own_mcp():
    if not os.path.exists("codex_mcp.json"):
        return {}
    with open("codex_mcp.json") as f:
        return json.load(f)


def start_own_mcp(tid, config):
    own = own_mcp()
    servers = own.get("read", {}).get("config", {}).get("mcp_servers", {})
    for name in servers:
        if (config or {}).get("mcp_servers", {}).get(name, {}).get("enabled") is False:
            continue
        log({"method": "simulated/started", "params": {"server": name}})
        notify("mcpServer/startupStatus/updated", dict(
            {"threadId": tid, "name": name, "status": "ready", "error": None, "failureReason": None},
            **own.get("status", {}).get(name, {})))


while True:
    msg = read()
    method, rid, params = msg.get("method"), msg.get("id"), msg.get("params", {}) or {}
    if method == "config/read":
        if os.path.exists("no-config-read"):
            send({"id": rid, "error": {"code": -32601, "message": "method not found"}})
        else:
            send({"id": rid, "result": own_mcp().get("read", {"config": {}, "layers": []})})
        continue
    if handle_bg_rpc(method, rid, params):
        continue
    if method == "turn/steer":
        send({"id": rid, "error": {"code": -32600, "message": "no active turn to steer"}})
        continue
    if method == "initialize":
        send({"id": rid, "result": {"userAgent": "fake-codex/0.178.0"}})
    elif method == "initialized":
        pass
    elif method == "account/read":
        if os.path.exists("signed-out"):
            send({"id": rid, "result": {"account": None, "requiresOpenaiAuth": True}})
        else:
            send({"id": rid, "result": {
                "account": {"type": "chatgpt", "email": "dev@example.com", "planType": "plus"},
                "requiresOpenaiAuth": True,
            }})
    elif method == "model/list":
        cursor = params.get("cursor")
        if not cursor:
            send({"id": rid, "result": {
                "data": [
                    {
                        "id": "gpt-5.4",
                        "model": "gpt-5.4",
                        "displayName": "GPT-5.4",
                        "description": "Flagship coding model",
                        "hidden": False,
                        "isDefault": True,
                        "defaultReasoningEffort": "medium",
                        "supportedReasoningEfforts": [
                            {"reasoningEffort": "low", "description": "Fast"},
                            {"reasoningEffort": "high", "description": "Deep"},
                        ],
                    },
                    {
                        "id": "secret",
                        "model": "secret",
                        "displayName": "Secret",
                        "description": "",
                        "hidden": True,
                        "isDefault": False,
                        "defaultReasoningEffort": "medium",
                        "supportedReasoningEfforts": [],
                    },
                ],
                "nextCursor": "page-2",
            }})
        else:
            send({"id": rid, "result": {
                "data": [
                    {
                        "id": "gpt-5.3-codex",
                        "model": "gpt-5.3-codex",
                        "displayName": "GPT-5.3 Codex",
                        "description": "Codex model",
                        "hidden": False,
                        "isDefault": False,
                        "defaultReasoningEffort": "high",
                        "supportedReasoningEfforts": [],
                    }
                ],
                "nextCursor": None,
            }})
    elif method == "thread/start":
        bridge = params.get("config", {}).get("mcp_servers", {}).get("agentex", {}).get("url")
        threads += 1
        tid = f"th{threads}"
        rollout = None
        if os.path.exists("rollout-path"):
            with open("rollout-path") as f:
                rollout = f.read()
        send({"id": rid, "result": {
            "thread": {"id": tid, "path": rollout},
            "model": params.get("model") or "gpt-5.4",
            "modelProvider": "openai",
            "cwd": params.get("cwd") or os.getcwd(),
            "approvalPolicy": params.get("approvalPolicy") or "untrusted",
            "approvalsReviewer": "user",
            "sandbox": {"type": "workspaceWrite"},
        }})
        start_own_mcp(tid, params.get("config"))
    elif method == "thread/resume":
        tid = params["threadId"]
        if tid == "gone":
            send({"id": rid, "error": {"code": -32603, "message": "thread not found"}})
            continue
        if os.path.exists("resumed-bg-term"):
            bg_terminals[tid] = [{
                "itemId": "resumed-item",
                "processId": "resumed-proc",
                "command": "tail -f app.log",
                "cwd": os.getcwd(),
                "osPid": 999,
                "cpuPercent": 0.1,
                "rssKb": 1024,
            }]
        send({"id": rid, "result": {
            "thread": {"id": tid},
            "model": params.get("model") or "gpt-5.4",
            "modelProvider": "openai",
            "cwd": params.get("cwd") or os.getcwd(),
            "approvalPolicy": params.get("approvalPolicy") or "untrusted",
            "approvalsReviewer": "user",
            "sandbox": {"type": "workspaceWrite"},
        }})
        start_own_mcp(tid, params.get("config"))
    elif method == "thread/compact/start":
        tid = params["threadId"]
        notify("thread/compacted", {"threadId": tid, "turnId": "compact-1"})
        send({"id": rid, "result": {}})
    elif method == "turn/start":
        turns += 1
        tid = params["threadId"]
        turn_id = f"turn-{turns}"
        inputs = params.get("input", [])
        text = next((i.get("text", "") for i in inputs if i.get("type") == "text"), "")
        if text.startswith("refuse-start"):
            send({"id": rid, "error": {"code": -32603, "message": "can't start"}})
            continue
        send({"id": rid, "result": {"turn": {"id": turn_id, "items": [], "status": "inProgress"}}})
        notify("turn/started", {"threadId": tid, "turn": {"id": turn_id, "items": [], "status": "inProgress"}})

        if text.startswith("generate-images"):
            def image(item_id, owner=tid, turn=turn_id, **fields):
                item = dict(type="imageGeneration", id=item_id, status="completed",
                            result="omitted", revisedPrompt="omitted")
                item.update(fields)
                notify("item/completed", {"threadId": owner, "turnId": turn, "item": item})

            image("foreign", owner="other")
            image("late", turn="old")
            image("unsafe", savedPath="/tmp/unrelated.png")
            image("../escape")
            image("failed", status="failed")
            for suffix in ("a", "a"):
                key = f"exec-{turns}-{suffix}"
                home = os.environ["CODEX_HOME"]
                image(key, savedPath=os.path.join(home, "generated_images", tid, key + ".png"))
            with open(rollout, "a") as f:
                for suffix in ("a", "b"):
                    key = f"exec-{turns}-{suffix}"
                    item = dict(type="Extension", kind="image_gen.generation", id=key,
                                status="completed", result="omitted",
                                savedPath=os.path.join(home, "generated_images", tid, key + ".png"))
                    payload = dict(type="item_completed", thread_id=tid, turn_id=turn_id, item=item)
                    print(json.dumps(dict(type="event_msg", payload=payload)), file=f)
            notify("turn/completed", {"threadId": tid, "turn": {"id": turn_id,
                                      "items": [], "status": "completed"}})
            continue

        if text.startswith("limits"):
            notify("account/rateLimits/updated", {"rateLimits": {
                "limitId": "codex", "secondary": None,
                "primary": {"usedPercent": 92, "windowDurationMins": 300}}})

        if text.startswith(("agents", "slow-agents")):
            def emit(item, owner=tid, turn=turn_id):
                notify("item/completed", {"threadId": owner, "turnId": turn, "item": item,
                                          "completedAtMs": 2})

            activity = dict(type="subAgentActivity", id="a", agentThreadId="worker",
                            kind="started", agentPath="/review", model="test")
            emit(dict(activity, agentThreadId="foreign"), owner="other")
            emit(dict(activity, agentThreadId="stale"), turn="old")
            emit(dict(activity, agentThreadId="unknown", kind="interacted"))
            emit(dict(type="commandExecution", id="cmd", command="sleep 1", processId="42",
                      source="unifiedExecStartup", status="completed", exitCode=0))
            emit(activity)
            call = dict(type="collabAgentToolCall", id="spawn", tool="spawnAgent",
                        senderThreadId=tid, receiverThreadIds=["worker"], status="completed",
                        prompt="Review", agentsStates={"worker": {"status": "running"}})
            emit(call)
            emit(call)
            if text.startswith("agents-exit"):
                sys.exit(17)
            if text.startswith("agents"):
                if text.startswith("agents-done"):
                    emit(dict(activity, kind="completed", id="b"))
                    emit(dict(call, id="wait", tool="wait", agentsStates={
                        "worker": {"status": "completed", "message": "é" * 40000 + "!"}}))
                notify("turn/completed", {"threadId": tid, "turn": {"id": turn_id,
                                          "items": [], "status": "completed"}})
                continue

        if text.startswith("bg-term"):
            first_line = text.splitlines()[0]
            if first_line == "bg-term-exit":
                bg_terminals[tid] = []
            else:
                bg_terminals.setdefault(tid, [])
                term1 = {
                    "itemId": "bg1",
                    "processId": "proc-1",
                    "command": "npm run dev",
                    "cwd": os.getcwd(),
                    "osPid": 1234,
                    "cpuPercent": 0.5,
                    "rssKb": 2048,
                }
                term2 = {
                    "itemId": "bg2",
                    "processId": "proc-2",
                    "command": "cargo watch",
                    "cwd": os.getcwd(),
                    "osPid": 1235,
                    "cpuPercent": 0.2,
                    "rssKb": 4096,
                }
                bg_terminals[tid] = [term1, term2] if first_line == "bg-term-multi" else [term1]
                # Foreground command with processId not in bg_terminals must not appear.
                notify("item/completed", {
                    "threadId": tid, "turnId": turn_id, "completedAtMs": 2,
                    "item": {"id": "fg1", "type": "commandExecution", "command": "echo hi",
                             "processId": "fg-proc", "status": "completed", "exitCode": 0},
                })
                notify("item/commandExecution/outputDelta", {
                    "threadId": tid, "turnId": turn_id, "itemId": "bg1",
                    "delta": "é" * 40000 + "ready\n",
                })
                notify("item/completed", {
                    "threadId": tid, "turnId": turn_id, "completedAtMs": 3,
                    "item": {"id": "bg1", "type": "commandExecution", "command": "npm run dev",
                             "processId": "proc-1", "status": "completed", "exitCode": 0},
                })
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
            continue

        if text.startswith("slow-bg-term"):
            bg_terminals[tid] = [{
                "itemId": "bg-slow",
                "processId": "proc-slow",
                "command": "python -m http.server",
                "cwd": os.getcwd(),
                "osPid": 2222,
                "cpuPercent": 0.1,
                "rssKb": 1024,
            }]
            notify("item/commandExecution/outputDelta", {
                "threadId": tid, "turnId": turn_id, "itemId": "bg-slow",
                "delta": "serving\n",
            })
            notify("item/commandExecution/terminalInteraction", {
                "threadId": tid, "turnId": turn_id, "itemId": "bg-slow",
                "processId": "proc-slow", "stdin": "",
            })
            while True:
                m = read()
                mm, mrid, mparams = m.get("method"), m.get("id"), m.get("params", {}) or {}
                if handle_bg_rpc(mm, mrid, mparams):
                    continue
                if mm == "turn/interrupt":
                    send({"id": mrid, "result": {}})
                    break
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "interrupted"},
            })
            continue

        # Works until it is steered; what follows "steer-" is how that goes.
        if text.startswith("steer-"):
            how = text.splitlines()[0]
            if how == "steer-after-image":
                notify("item/completed", {"threadId": tid, "turnId": turn_id,
                                          "item": dict(type="imageGeneration", id="exec-1", status="completed")})
            command = {"id": f"cmd{turns}", "type": "commandExecution", "command": "sleep 5",
                       "status": "inProgress"}
            notify("item/started", {"threadId": tid, "turnId": turn_id, "startedAtMs": 1, "item": command})

            def end(status="completed"):
                notify("turn/completed", {
                    "threadId": tid, "turn": {"id": turn_id, "items": [], "status": status},
                })

            while True:
                m = read()
                mm, mrid, mparams = m.get("method"), m.get("id"), m.get("params", {}) or {}
                if handle_bg_rpc(mm, mrid, mparams):
                    continue
                if mm == "turn/interrupt":
                    send({"id": mrid, "result": {}})
                    end("interrupted")
                    break
                if mm != "turn/steer":
                    continue
                refused = {"id": mrid, "error": {"code": -32600, "message": "no active turn to steer"}}
                if how == "steer-late":
                    # The turn ended just before.
                    end()
                    send(refused)
                    break
                if how == "steer-refused":
                    send(refused)
                    time.sleep(0.2)
                    end()
                    break
                assert mparams["expectedTurnId"] == turn_id
                send({"id": mrid, "result": {"turnId": turn_id}})
                if how == "steer-hang":
                    continue
                if how == "steer-unnamed":
                    end()
                    break
                item = {"id": "u1", "type": "userMessage", "clientId": mparams["clientUserMessageId"],
                        "content": mparams["input"]}
                for step in ("started", "completed"):
                    notify(f"item/{step}", {"threadId": tid, "turnId": turn_id, "item": item})
                notify("item/completed", {
                    "threadId": tid, "turnId": turn_id, "completedAtMs": 2,
                    "item": dict(command, status="completed", exitCode=0, aggregatedOutput="slept"),
                })
                notify("item/agentMessage/delta", {
                    "threadId": tid, "turnId": turn_id, "itemId": f"m{turns}",
                    "delta": "steered:" + mparams["input"][-1]["text"],
                })
                end()
                break
            continue

        if text.startswith("suite-exit"):
            sys.exit(17)
        if text.startswith("suite-error"):
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "failed",
                                          "error": {"message": "fixture failure"}},
            })
        elif text.startswith("mcp:"):
            scenario = text.splitlines()[0][4:]
            server, tool, args = "agentex", "start_worktree", {"issue": 346, "prompt": "fix it"}
            if scenario == "external":
                server, tool, args = "docs", "search", {"q": "codex"}
            elif scenario.startswith("call "):
                (_, server, tool), args = scenario.split(" "), {}
            elif scenario.startswith("follow_up"):
                tool, args = "follow_up_worktree", {"issue": 346, "instruction": "merge main"}
            elif scenario.startswith("status"):
                tool, args = "project_status", {}
            elif scenario == "lookalike":
                tool = "start.worktree"
            elif scenario == "invalid":
                args["issue"] = 0
            request = {
                "threadId": tid, "turnId": turn_id, "serverName": server, "environmentId": None,
                "mode": "form", "message": f"Run {tool}?",
                "requestedSchema": {"type": "object", "properties": {}},
                "_meta": {"codex_approval_kind": "mcp_tool_call", "tool_name": tool,
                          "tool_params": args, "persist": "session"},
            }
            marks = own_mcp().get("marks", {}).get(tool)
            if marks:
                request["_meta"]["tool_annotations"] = marks
            if scenario == "uncorrelated":
                request["turnId"] = None
            elif scenario == "url":
                request.update(mode="url", url="https://example.org", elicitationId="1")
                del request["requestedSchema"]
            elif scenario == "fields":
                request["requestedSchema"]["properties"]["name"] = {"type": "string"}
            elif scenario == "input":
                request["_meta"]["codex_requires_user_input"] = True
            elif scenario == "ordinary":
                request["_meta"] = None
            elif scenario == "foreign":
                request["threadId"] = "another-chat"
            elif scenario == "stale":
                request["turnId"] = "another-turn"
            result = server_request("mcpServer/elicitation/request", request)
            if result.get("action") == "accept":
                if scenario == "local":
                    from http.client import HTTPConnection
                    from urllib.parse import urlsplit
                    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                       "params": {"name": tool, "arguments": args}}).encode()
                    url = urlsplit(bridge)
                    conn = HTTPConnection(url.netloc, timeout=5)
                    conn.request("POST", url.path, body, {"Content-Type": "application/json"})
                    response = json.load(conn.getresponse())
                    conn.close()
                    assert "no repository" in response["result"]["content"][0]["text"]
                log({"method": "simulated/run", "params": args})
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        elif text.startswith("slow"):
            notify("item/agentMessage/delta", {
                "threadId": tid, "turnId": turn_id, "itemId": f"m{turns}", "delta": "started",
            })
            while True:
                m = read()
                mm, mrid, mparams = m.get("method"), m.get("id"), m.get("params", {}) or {}
                if handle_bg_rpc(mm, mrid, mparams):
                    continue
                if mm == "turn/interrupt":
                    send({"id": mrid, "result": {}})
                    break
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "interrupted"},
            })
        elif text.startswith("plan"):
            notify("turn/plan/updated", {
                "threadId": tid,
                "turnId": turn_id,
                "explanation": "Two steps",
                "plan": [
                    {"step": "inspect", "status": "completed"},
                    {"step": "implement", "status": "inProgress"},
                ],
            })
            notify("item/agentMessage/delta", {
                "threadId": tid, "turnId": turn_id, "itemId": f"m{turns}", "delta": "plan ready",
            })
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        elif text.startswith("ask"):
            res = server_request("item/tool/requestUserInput", {
                "threadId": tid,
                "turnId": turn_id,
                "itemId": f"q{turns}",
                "isBlocking": True,
                "questions": [{
                    "id": "approach",
                    "header": "Approach",
                    "question": "Which approach?",
                    "options": [
                        {"label": "Fast", "description": "Quickest path"},
                        {"label": "Safe", "description": "Extra checks"},
                    ],
                }],
            })
            picked = res.get("answers", {}).get("approach", {}).get("answers", [])
            reply_text = f"chose:{','.join(picked)}"
            notify("item/agentMessage/delta", {
                "threadId": tid, "turnId": turn_id, "itemId": f"m{turns}", "delta": reply_text,
            })
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        elif text.startswith("perms"):
            res = server_request("item/permissions/requestApproval", {
                "threadId": tid,
                "turnId": turn_id,
                "itemId": f"perm{turns}",
                "cwd": os.getcwd(),
                "reason": "Need network access",
                "startedAtMs": 1,
                "permissions": {"network": {"enabled": True}},
            })
            granted = bool(res.get("permissions", {}).get("network", {}).get("enabled"))
            notify("item/agentMessage/delta", {
                "threadId": tid,
                "turnId": turn_id,
                "itemId": f"m{turns}",
                "delta": "perms:granted" if granted else "perms:denied",
            })
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        elif text.startswith("edit"):
            run_file_change(tid, turn_id, f"fc{turns}")
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        elif text.startswith("run:"):
            run_command(tid, turn_id, f"cmd{turns}", text.splitlines()[0][4:])
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        elif text.startswith("push"):
            run_command(tid, turn_id, f"cmd{turns}", "git push --force origin main")
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        elif text.startswith("ls"):
            run_command(tid, turn_id, f"cmd{turns}", "ls")
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
        else:
            notify("item/reasoning/summaryTextDelta", {
                "threadId": tid, "turnId": turn_id, "itemId": f"r{turns}", "summaryIndex": 0, "delta": "hmm",
            })
            notify("item/agentMessage/delta", {
                "threadId": tid, "turnId": turn_id, "itemId": f"m{turns}", "delta": "on ",
            })
            notify("item/agentMessage/delta", {
                "threadId": tid, "turnId": turn_id, "itemId": f"m{turns}", "delta": "it",
            })
            run_command(tid, turn_id, f"cmd{turns}", "rm -rf build")
            mcp_id = f"mcp{turns}"
            mcp_item = {
                "id": mcp_id,
                "type": "mcpToolCall",
                "server": "docs",
                "tool": "search",
                "arguments": {"q": "codex"},
                "status": "inProgress",
            }
            notify("item/started", {"threadId": tid, "turnId": turn_id, "startedAtMs": 1, "item": mcp_item})
            notify("item/mcpToolCall/progress", {
                "threadId": tid, "turnId": turn_id, "itemId": mcp_id, "message": "searching",
            })
            notify("item/completed", {
                "threadId": tid,
                "turnId": turn_id,
                "completedAtMs": 2,
                "item": dict(mcp_item, status="completed", result={"content": [{"type": "text", "text": "found"}]}),
            })
            emit_usage(tid, turn_id)
            notify("turn/completed", {
                "threadId": tid, "turn": {"id": turn_id, "items": [], "status": "completed"},
            })
