//! The bridge that gives a Claude Code session agentex's subagents.
//!
//! When the session runs on Claude Code, Claude is the orchestrator and its
//! own `Agent` tool could only start more Claude. agentex turns that tool
//! off and passes `claude` an in-process MCP server named `agentex` instead
//! (an SDK server: `{"type": "sdk"}` in `--mcp-config`). Its JSON-RPC
//! messages arrive as `control_request`s with subtype `mcp_message` on the
//! stdin/stdout the engine already speaks, and go back as
//! `{"mcp_response": ...}`: no port, no other process.
//!
//! The server has agentex's `agent` and `send_message` tools. A call runs
//! the subagent like agentex's own `agent` tool does, on the model set for
//! its type (`[agents]` in the config), with its tool calls shown under the
//! Claude Code tool row and its permission prompts sent to the user.
//!
//! A session that has them (not one another session controls) also gets
//! agentex's session control tools ([`crate::control`]): `create_session`,
//! `wait_sessions` and the rest, run by the agentex engine's own code, with
//! agentex's permission rules and prompts.

use serde_json::{Value, json};

use crate::provider::ToolSpec;

/// The server's name, as Claude Code prefixes its tools.
pub const SERVER: &str = "agentex";
/// The tools as Claude Code names them.
pub const AGENT: &str = "mcp__agentex__agent";
pub const SEND: &str = "mcp__agentex__send_message";
/// What Claude Code puts before the server's tool names.
const PREFIX: &str = "mcp__agentex__";

/// Claude Code's name for the server's tool `name`.
pub fn claude_name(name: &str) -> String {
    format!("{PREFIX}{name}")
}

/// The session control tool Claude Code's tool `name` is, if it is one.
pub fn control_tool(name: &str) -> Option<&str> {
    name.strip_prefix(PREFIX)
        .filter(|n| crate::control::is_tool(n))
}

/// The server's tools Claude Code runs without asking (`--allowedTools`):
/// agentex asks about a session control call itself, with its own rules.
pub fn allowed() -> String {
    [AGENT.to_string(), SEND.to_string()]
        .into_iter()
        .chain(crate::control::TOOLS.iter().map(|t| claude_name(t)))
        .collect::<Vec<_>>()
        .join(",")
}

/// What to do with an `mcp_message`.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// Answer with this at once.
    Now(Value),
    /// Run tool `tool` with `input`, then answer request `id`.
    Call {
        id: Value,
        tool: String,
        input: Value,
        /// The Claude Code tool call it serves, for progress lines.
        tool_use_id: Option<String>,
    },
}

/// The answer to `message` (a JSON-RPC request or notification) from a
/// server with `tools`.
pub fn handle(message: &Value, tools: &[ToolSpec]) -> Reply {
    let id = message.get("id").cloned();
    let Some(id) = id.filter(|i| !i.is_null()) else {
        // A notification: Claude Code's SDK transport takes this as done.
        return Reply::Now(json!({ "jsonrpc": "2.0", "result": {}, "id": 0 }));
    };
    let params = &message["params"];
    match message["method"].as_str().unwrap_or("") {
        "initialize" => Reply::Now(ok(
            id,
            json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": SERVER, "version": env!("CARGO_PKG_VERSION") },
            }),
        )),
        "ping" => Reply::Now(ok(id, json!({}))),
        "tools/list" => Reply::Now(ok(id, json!({ "tools": list(tools) }))),
        "tools/call" => {
            let tool = params["name"].as_str().unwrap_or("").to_string();
            if !tools.iter().any(|t| t.name == tool) {
                return Reply::Now(result(id, &format!("unknown tool '{tool}'"), true));
            }
            Reply::Call {
                id,
                tool,
                input: params["arguments"].clone(),
                tool_use_id: params["_meta"]["claudecode/toolUseId"]
                    .as_str()
                    .map(String::from),
            }
        }
        other => Reply::Now(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {other}") },
        })),
    }
}

/// `tools` as MCP tools, always loaded: Claude Code would otherwise defer
/// them behind its tool search.
fn list(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.schema,
                "_meta": { "anthropic/alwaysLoad": true },
            })
        })
        .collect()
}

fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// A `tools/call` result with `text`.
pub fn result(id: Value, text: &str, is_error: bool) -> Value {
    ok(
        id,
        json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
    )
}

/// The `--mcp-config` entry of the server.
pub fn config() -> Value {
    json!({ "type": "sdk", "name": SERVER })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "agent".into(),
            description: "Launch an agent".into(),
            schema: json!({ "type": "object" }),
        }]
    }

    #[test]
    fn initialize_and_list() {
        let init = json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25", "capabilities": {} } });
        let Reply::Now(r) = handle(&init, &tools()) else {
            panic!()
        };
        assert_eq!(r["id"], 0);
        assert_eq!(r["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(r["result"]["serverInfo"]["name"], SERVER);
        assert!(r["result"]["capabilities"]["tools"].is_object());

        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        let Reply::Now(r) = handle(&list, &tools()) else {
            panic!()
        };
        let t = &r["result"]["tools"][0];
        assert_eq!(t["name"], "agent");
        assert_eq!(t["inputSchema"], json!({ "type": "object" }));
        assert_eq!(t["_meta"]["anthropic/alwaysLoad"], true);
    }

    #[test]
    fn names_of_the_session_tools() {
        assert_eq!(
            control_tool("mcp__agentex__create_session"),
            Some("create_session")
        );
        assert_eq!(control_tool("mcp__agentex__agent"), None);
        assert_eq!(control_tool("create_session"), None);
        let allowed = allowed();
        assert!(allowed.starts_with("mcp__agentex__agent,mcp__agentex__send_message,"));
        for t in crate::control::TOOLS {
            assert!(allowed.contains(&claude_name(t)), "{allowed}");
        }
    }

    #[test]
    fn notifications_and_unknown_methods() {
        let n = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert_eq!(
            handle(&n, &tools()),
            Reply::Now(json!({ "jsonrpc": "2.0", "result": {}, "id": 0 }))
        );
        let m = json!({ "jsonrpc": "2.0", "id": 7, "method": "resources/list" });
        let Reply::Now(r) = handle(&m, &tools()) else {
            panic!()
        };
        assert_eq!(r["id"], 7);
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn calls_carry_the_tool_use_id() {
        let call = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "agent", "arguments": { "prompt": "go" },
            "_meta": { "claudecode/toolUseId": "toolu_1", "progressToken": 2 } } });
        assert_eq!(
            handle(&call, &tools()),
            Reply::Call {
                id: json!(2),
                tool: "agent".into(),
                input: json!({ "prompt": "go" }),
                tool_use_id: Some("toolu_1".into()),
            }
        );
        let bad = json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "rm", "arguments": {} } });
        let Reply::Now(r) = handle(&bad, &tools()) else {
            panic!()
        };
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(
            result(json!(4), "done", false)["result"]["content"][0]["text"],
            "done"
        );
    }
}
