//! claude.ai artifacts in Claude Code sessions: its own tools read a design's
//! exact source, which a browser can't. Reading runs without asking; the
//! rest is asked about outside Full access.
use serde_json::{Value, json};

/// Turns the tools on in `claude -p`, where they are off by default. Not a
/// documented variable: without it sessions just lack them. The user's
/// `CLAUDE_CODE_DISABLE_ARTIFACT` wins over it.
pub const ENV: (&str, &str) = ("CLAUDE_CODE_ARTIFACT", "1");

const TOOLS: [&str; 4] = [
    "Artifact",
    "ArtifactComments",
    "ArtifactData",
    "ArtifactCheck",
];
/// Claude Code's own MCP server for them. It connects a moment after the
/// start, despite `--strict-mcp-config`, and takes the place of [`TOOLS`].
const SERVER: &str = "mcp__claude-artifacts";

/// The `--settings` that make Claude Code ask agentex about each call, in
/// every permission mode, instead of deciding some itself.
pub fn settings() -> Value {
    let ask: Vec<&str> = TOOLS.into_iter().chain([SERVER]).collect();
    json!({ "permissions": { "ask": ask } })
}

/// The tool of [`SERVER`] that `name` is.
fn server_tool(name: &str) -> Option<&str> {
    name.strip_prefix(SERVER)?.strip_prefix("__")
}

pub fn is_tool(name: &str) -> bool {
    TOOLS.contains(&name) || server_tool(name).is_some()
}

/// Whether a call only reads. One not known to is taken as a write.
pub fn reads(name: &str, input: &Value) -> bool {
    let action = input["action"].as_str().unwrap_or("");
    match name {
        // It takes the server's names for its actions too.
        "Artifact" => matches!(action, "list" | "read") || server_reads(action),
        "ArtifactComments" => action == "read",
        "ArtifactData" => matches!(action, "get" | "list" | "query" | "profiles"),
        _ => server_tool(name).is_some_and(server_reads),
    }
}

/// The tools of [`SERVER`] it marks `readOnlyHint`.
fn server_reads(tool: &str) -> bool {
    matches!(
        tool,
        "db_get"
            | "db_list"
            | "db_profiles"
            | "db_query"
            | "db_rules_get"
            | "db_usage"
            | "db_whoami"
            | "describe_capabilities"
            | "describe_type"
            | "get_artifact"
            | "guide"
            | "list_artifacts"
            | "list_assets"
            | "list_files"
            | "list_types"
            | "read_all_comments"
            | "read_artifact"
            | "read_asset"
            | "read_comments"
            | "read_declaration"
            | "read_file"
            | "read_shared_artifact"
    )
}

/// The local paths a call writes to, when it names any: where a read saves
/// its files (Claude Code's scratchpad otherwise), and the page `edits`
/// change before it is published.
pub fn saves_to<'a>(name: &str, input: &'a Value) -> impl Iterator<Item = &'a str> {
    let edited = input.get("edits").map(|_| &input["file_path"]);
    [Some(&input["out_dir"]), edited]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(move |_| is_tool(name))
}

/// "read https://claude.ai/artifact/… project/Main.dc.html": what a call
/// does, and to what. One that writes shows the rest of its input too, as
/// the user is asked to allow it.
pub fn summarize(name: &str, input: &Value) -> String {
    let action = match server_tool(name) {
        Some(tool) => tool.replace('_', " "),
        None => {
            let action = input["action"].as_str().unwrap_or("publish");
            match name {
                "ArtifactComments" => format!("{action} comments"),
                "ArtifactData" => format!("{action} data"),
                _ => action.replace('_', " "),
            }
        }
    };
    let mut line = action;
    let mut rest = input.as_object().cloned().unwrap_or_default();
    rest.remove("action");
    for key in [
        "url",
        "slug",
        "path",
        "file_path",
        "collection",
        "doc_id",
        "out_dir",
    ] {
        if let Some(Value::String(s)) = rest.get(key) {
            line = format!("{line} {s}");
            rest.remove(key);
        }
    }
    if !reads(name, input) && !rest.is_empty() {
        line = format!("{line} {}", Value::Object(rest));
    }
    crate::provider::truncate(&line, 300).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_reads_are_reads() {
        for (name, action, expected) in [
            ("Artifact", "list", true),
            ("Artifact", "read", true),
            ("Artifact", "list_files", true),
            ("Artifact", "read_file", true),
            ("Artifact", "publish_files", false),
            ("Artifact", "publish", false),
            ("Artifact", "delete", false),
            ("Artifact", "someday", false),
            ("ArtifactComments", "read", true),
            ("ArtifactComments", "reply", false),
            ("ArtifactData", "query", true),
            ("ArtifactData", "set", false),
            ("ArtifactCheck", "", false),
            ("mcp__claude-artifacts__read_file", "", true),
            ("mcp__claude-artifacts__publish_files", "", false),
            ("mcp__claude-artifacts__delete_artifact", "read", false),
            ("mcp__claude-artifacts__someday", "", false),
            ("mcp__other__read_file", "", false),
        ] {
            let input = json!({ "action": action });
            assert_eq!(reads(name, &input), expected, "{name} {action}");
        }
        // Without an action it publishes.
        assert!(!reads("Artifact", &json!({ "file_path": "a.html" })));
        assert!(is_tool("mcp__claude-artifacts__someday"));
        assert!(!is_tool("mcp__claude-artifacts-mine__read_file"));
    }

    #[test]
    fn calls_read_as_what_they_do() {
        let url = "https://claude.ai/artifact/abc";
        for (name, input, expected) in [
            (
                "Artifact",
                json!({ "action": "read", "url": url, "path": "a.css" }),
                "read https://claude.ai/artifact/abc a.css",
            ),
            (
                "Artifact",
                json!({ "file_path": "a.html" }),
                "publish a.html",
            ),
            (
                "ArtifactComments",
                json!({ "action": "reply", "url": url, "text": "ok" }),
                r#"reply comments https://claude.ai/artifact/abc {"text":"ok"}"#,
            ),
            (
                "mcp__claude-artifacts__delete_artifact",
                json!({ "slug": "abc" }),
                "delete artifact abc",
            ),
        ] {
            assert_eq!(crate::tools::summarize(name, &input), expected);
        }
    }
}
