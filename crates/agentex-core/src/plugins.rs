//! Local plugins, like ZCode's: a folder with a manifest in
//! `.zcode-plugin/plugin.json` (or `.claude-plugin/plugin.json`, or
//! `.codex-plugin/plugin.json`) that bundles skills, slash commands,
//! subagents, hooks and MCP servers. No marketplace: plugins come from
//!
//! - the folders listed in the user's config file,
//!
//!   ```toml
//!   [plugins]
//!   dirs = ["~/code/my-plugin"]
//!   ```
//!
//! - and each folder in `~/.config/agentex/plugins/`;
//! - and the built-in plugins, which ship with agentex (see [`BUILTINS`]):
//!   written to `<data>/plugins/builtin/<name>/` and named `<name>@builtin`.
//!   They are off until the user turns them on.
//!
//! A local plugin's id is `<name>@inline`, as ZCode names them. Local plugins
//! are on by default; `/plugins disable <id>` writes
//! `[plugins.enabled_plugins] "<id>" = false`, and `[plugins] enabled =
//! false` turns them all off. Changes apply to new sessions.
//!
//! What a plugin brings, where ZCode looks for it:
//! - skills: `skills/` (unless the manifest's `skills` lists paths), named
//!   `<plugin>:<skill>`;
//! - commands: `commands/*.md` and the manifest's `commands` paths, run as
//!   `/<plugin>:<command>` (they load like skills);
//! - agents: `agents/*.md` and the manifest's `agents` paths, as subagent
//!   types named `<plugin>:<agent>`;
//! - hooks: `hooks/hooks.json` and the manifest's `hooks` (an object, a path
//!   or a list), in Claude Code's JSON format;
//! - MCP servers: `.mcp.json` and the manifest's `mcpServers`, named
//!   `plugin:<plugin>:<server>`.
//!
//! Hook commands and MCP servers get `CLAUDE_PLUGIN_ROOT` /
//! `ZCODE_PLUGIN_ROOT` (the plugin folder) and `CLAUDE_PLUGIN_DATA` /
//! `ZCODE_PLUGIN_DATA` (a data folder kept for it), and `${...}` of those
//! is replaced in MCP commands, arguments and environment.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

use crate::hooks::Hook;
use crate::mcp::ServerConfig;

/// Manifest locations, in the order ZCode tries them.
pub const MANIFESTS: &[&str] = &[
    ".zcode-plugin/plugin.json",
    ".claude-plugin/plugin.json",
    ".codex-plugin/plugin.json",
];
/// The marketplace of local plugins, as ZCode calls it.
pub const MARKETPLACE: &str = "inline";
/// The marketplace of the plugins that ship with agentex.
pub const BUILTIN: &str = "builtin";

/// A file of a built-in plugin.
struct File {
    /// Its path in the plugin.
    path: &'static str,
    text: &'static str,
    executable: bool,
}

macro_rules! file {
    ($plugin:literal, $path:literal) => {
        file!($plugin, $path, false)
    };
    ($plugin:literal, $path:literal, $exec:expr) => {
        File {
            path: $path,
            text: include_str!(concat!("../plugins/", $plugin, "/", $path)),
            executable: $exec,
        }
    };
}

/// The plugins that ship with agentex, by name.
const BUILTINS: &[(&str, &[File])] = &[
    (
        "chrome-devtools",
        &[
            file!("chrome-devtools", ".claude-plugin/plugin.json"),
            file!("chrome-devtools", ".mcp.json"),
            file!("chrome-devtools", "scripts/start.sh", true),
            file!("chrome-devtools", "scripts/chrome.sh", true),
            file!("chrome-devtools", "skills/verify-web-ui/SKILL.md"),
        ],
    ),
    (
        "agent-browser",
        &[
            file!("agent-browser", ".claude-plugin/plugin.json"),
            file!("agent-browser", "skills/browse-web-app/SKILL.md"),
        ],
    ),
];

/// Where the built-in plugins are written.
fn builtin_dir() -> PathBuf {
    crate::session::data_dir().join("plugins").join(BUILTIN)
}

/// Writes each built-in plugin to `dir/<name>/` unless it is there as it
/// ships (a changed one is written anew, so no stale file stays); their
/// folders. Sessions and threads may discover plugins at the same time: one
/// thread of a process writes at a time, and a plugin is written to a
/// folder of its own and then renamed into place, so another process never
/// sees half of one.
fn install_builtins(dir: &Path, warnings: &mut Vec<String>) -> Vec<PathBuf> {
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut roots = Vec::new();
    for (name, files) in BUILTINS {
        let root = dir.join(name);
        let current = |root: &Path| {
            files
                .iter()
                .all(|f| std::fs::read_to_string(root.join(f.path)).is_ok_and(|t| t == f.text))
        };
        if !current(&root)
            && let Err(e) = write_builtin(dir, name, files)
            && !current(&root)
        {
            warnings.push(format!("built-in plugin {name}: {}: {e}", root.display()));
            continue;
        }
        roots.push(root);
    }
    roots
}

/// Writes built-in plugin `name` to a scratch folder in `dir`, then puts it
/// in place of `dir/<name>`.
fn write_builtin(dir: &Path, name: &str, files: &[File]) -> std::io::Result<()> {
    let tag = format!("{}-{:?}", std::process::id(), std::thread::current().id())
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "");
    let fresh = dir.join(format!(".{name}.new-{tag}"));
    let old = dir.join(format!(".{name}.old-{tag}"));
    let _ = std::fs::remove_dir_all(&fresh);
    for f in files {
        let path = fresh.join(f.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, f.text)?;
        #[cfg(unix)]
        if f.executable {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    let root = dir.join(name);
    if root.exists() {
        std::fs::rename(&root, &old)?;
    }
    let placed = std::fs::rename(&fresh, &root);
    let _ = std::fs::remove_dir_all(&old);
    if placed.is_err() {
        let _ = std::fs::remove_dir_all(&fresh);
    }
    placed
}
/// Manifest components ZCode reports but does not run.
const UNSUPPORTED: &[&str] = &["channels", "lspServers", "outputStyles", "settings"];
pub const USAGE: &str = "Usage: /plugins [list|enable <plugin>|disable <plugin>]";

/// A plugin found on disk.
#[derive(Clone, Debug)]
pub struct Plugin {
    /// `<name>@inline`.
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub root: PathBuf,
    pub manifest_path: PathBuf,
    pub manifest: Value,
    pub enabled: bool,
    /// It ships with agentex.
    pub builtin: bool,
}

/// The plugins of the user's config, enabled or not.
#[derive(Debug, Default)]
pub struct Plugins {
    /// Built-ins first, then by id.
    pub plugins: Vec<Plugin>,
    /// Plugins that could not be loaded, and why.
    pub warnings: Vec<String>,
}

impl Plugins {
    pub fn enabled(&self) -> impl Iterator<Item = &Plugin> {
        self.plugins.iter().filter(|p| p.enabled)
    }

    /// The plugin with this id, or the only one of this name.
    pub fn find(&self, key: &str) -> Option<&Plugin> {
        self.plugins.iter().find(|p| p.id == key).or_else(|| {
            let mut named = self.plugins.iter().filter(|p| p.name == key);
            let first = named.next()?;
            named.next().is_none().then_some(first)
        })
    }
}

#[derive(Debug, Default)]
struct Settings {
    enabled: bool,
    dirs: Vec<PathBuf>,
    switches: BTreeMap<String, bool>,
}

/// Reads `[plugins]` from `config_dir/config.toml`.
fn settings(config_dir: &Path, warnings: &mut Vec<String>) -> Settings {
    let path = config_dir.join("config.toml");
    let mut s = Settings {
        enabled: true,
        ..Settings::default()
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return s;
    };
    let file: toml::Table = match toml::from_str(&text) {
        Ok(t) => t,
        // The config loader reports a broken file.
        Err(_) => return s,
    };
    let Some(section) = file.get("plugins") else {
        return s;
    };
    let Some(section) = section.as_table() else {
        warnings.push(format!("`plugins` in {} is not a table", path.display()));
        return s;
    };
    if let Some(on) = section.get("enabled").and_then(toml::Value::as_bool) {
        s.enabled = on;
    }
    for d in section
        .get("dirs")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
    {
        match d.as_str() {
            Some(d) => s.dirs.push(expand(d, config_dir)),
            None => warnings.push(format!(
                "`plugins.dirs` in {} must list paths",
                path.display()
            )),
        }
    }
    for key in ["enabled_plugins", "enabledPlugins"] {
        for (id, on) in section
            .get(key)
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            if let Some(on) = on.as_bool() {
                s.switches.insert(id.clone(), on);
            }
        }
    }
    s
}

/// `~/x` from the home folder, a relative path from the config folder.
fn expand(path: &str, config_dir: &Path) -> PathBuf {
    if let (Some(rest), Some(home)) = (path.strip_prefix("~/"), dirs::home_dir()) {
        return home.join(rest);
    }
    config_dir.join(path)
}

/// Turns a plugin on or off in the user's config file; returns its id.
/// Changes apply to new sessions.
pub fn set_plugin_enabled(key: &str, on: bool) -> Result<String> {
    set_enabled(&crate::config::config_dir(), key, on)
}

/// The plugins of the user's config.
pub fn discover() -> Plugins {
    discover_in(&crate::config::config_dir())
}

pub(crate) fn discover_in(config_dir: &Path) -> Plugins {
    // Unit tests leave the built-ins out, so they see only their own.
    let builtins = (!cfg!(test)).then(builtin_dir);
    discover_from(config_dir, builtins.as_deref())
}

/// The plugins of `config_dir`'s config, and the built-ins written to
/// `builtins`.
fn discover_from(config_dir: &Path, builtins: Option<&Path>) -> Plugins {
    let mut out = Plugins::default();
    let settings = settings(config_dir, &mut out.warnings);
    if !settings.enabled {
        return out;
    }
    if let Some(dir) = builtins {
        for root in install_builtins(dir, &mut out.warnings) {
            let manifest_path = MANIFESTS.iter().map(|m| root.join(m)).find(|p| p.is_file());
            match manifest_path.map(|m| load(&root, &m, BUILTIN)) {
                Some(Ok(mut p)) => {
                    p.enabled = settings.switches.get(&p.id).copied().unwrap_or(false);
                    p.builtin = true;
                    out.plugins.push(p);
                }
                Some(Err(e)) => out.warnings.push(format!("{}: {e:#}", root.display())),
                None => out
                    .warnings
                    .push(format!("{}: no plugin manifest", root.display())),
            }
        }
    }
    let mut roots: Vec<(PathBuf, bool)> = settings.dirs.iter().map(|d| (d.clone(), true)).collect();
    if let Ok(entries) = std::fs::read_dir(config_dir.join("plugins")) {
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        found.sort();
        roots.extend(found.into_iter().map(|p| (p, false)));
    }
    let mut seen_roots = HashSet::new();
    for (root, listed) in roots {
        let key = root.canonicalize().unwrap_or_else(|_| root.clone());
        if !seen_roots.insert(key) {
            continue;
        }
        if !root.is_dir() {
            // A folder of `plugins/` without a manifest is not reported.
            if listed {
                out.warnings
                    .push(format!("plugin folder not found: {}", root.display()));
            }
            continue;
        }
        let Some(manifest_path) = MANIFESTS.iter().map(|m| root.join(m)).find(|p| p.is_file())
        else {
            out.warnings.push(format!(
                "{}: no plugin manifest (.zcode-plugin/plugin.json, .claude-plugin/plugin.json \
                 or .codex-plugin/plugin.json)",
                root.display()
            ));
            continue;
        };
        match load(&root, &manifest_path, MARKETPLACE) {
            Ok(mut p) => {
                if out.plugins.iter().any(|q| q.id == p.id) {
                    out.warnings.push(format!(
                        "{}: duplicate plugin {} ignored",
                        root.display(),
                        p.id
                    ));
                    continue;
                }
                p.enabled = settings.switches.get(&p.id).copied().unwrap_or(true);
                out.plugins.push(p);
            }
            Err(e) => out
                .warnings
                .push(format!("{}: {e:#}", manifest_path.display())),
        }
    }
    // Built-ins first, then by id.
    out.plugins
        .sort_by(|a, b| b.builtin.cmp(&a.builtin).then_with(|| a.id.cmp(&b.id)));
    out
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.len() <= 128
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

fn load(root: &Path, manifest_path: &Path, marketplace: &str) -> Result<Plugin> {
    let text = std::fs::read_to_string(manifest_path)?;
    let manifest: Value = serde_json::from_str(&text).map_err(|e| anyhow!("invalid JSON: {e}"))?;
    if !manifest.is_object() {
        bail!("the manifest must be a JSON object");
    }
    let name = manifest["name"].as_str().unwrap_or("").trim().to_string();
    if !valid_name(&name) {
        bail!("invalid plugin name `{name}` (lowercase letters, digits, `.`, `_` and `-`)");
    }
    Ok(Plugin {
        id: format!("{name}@{marketplace}"),
        version: manifest["version"].as_str().unwrap_or("0.0.0").to_string(),
        description: manifest["description"]
            .as_str()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string),
        name,
        root: root.to_path_buf(),
        manifest_path: manifest_path.to_path_buf(),
        manifest,
        enabled: true,
        builtin: false,
    })
}

/// `path` inside `root`, or `None` when it is absolute or leaves it.
fn inside(root: &Path, path: &str) -> Option<PathBuf> {
    let rel = Path::new(path.strip_prefix("./").unwrap_or(path));
    if rel.is_absolute() {
        return None;
    }
    let mut depth = 0usize;
    for c in rel.components() {
        match c {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => depth = depth.checked_sub(1)?,
            _ => return None,
        }
    }
    Some(root.join(rel))
}

/// A manifest value that is a path or a list of paths.
fn paths(value: &Value) -> Vec<&str> {
    match value {
        Value::String(s) => vec![s.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

impl Plugin {
    /// Folder kept for the plugin's data (`CLAUDE_PLUGIN_DATA`).
    pub fn data_dir(&self) -> PathBuf {
        let safe: String = self
            .id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "_.@-".contains(c) {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        crate::session::data_dir().join("plugins").join(safe)
    }

    /// The folders of one component (`skills`, `commands` or `agents`):
    /// the default folder when it exists (for skills, only when the
    /// manifest lists none), then the manifest's paths.
    fn roots(&self, kind: &str, warnings: &mut Vec<String>) -> Vec<PathBuf> {
        let declared = &self.manifest[kind];
        let mut out = Vec::new();
        let default = self.root.join(kind);
        if (kind != "skills" || declared.is_null()) && default.is_dir() {
            out.push(default);
        }
        for p in paths(declared) {
            match inside(&self.root, p) {
                Some(dir) if !out.contains(&dir) => out.push(dir),
                Some(_) => {}
                None => warnings.push(format!(
                    "plugin {}: {kind} path escapes the plugin folder: {p}",
                    self.id
                )),
            }
        }
        out
    }

    pub fn skill_roots(&self) -> Vec<PathBuf> {
        self.roots("skills", &mut Vec::new())
    }

    pub fn command_roots(&self) -> Vec<PathBuf> {
        self.roots("commands", &mut Vec::new())
    }

    pub fn agent_roots(&self) -> Vec<PathBuf> {
        self.roots("agents", &mut Vec::new())
    }

    /// The variables hooks and MCP servers get. Creates the data folder,
    /// as ZCode does for an enabled plugin.
    fn vars(&self) -> Vec<(String, String)> {
        let root = self.root.display().to_string();
        let data_dir = self.data_dir();
        let _ = std::fs::create_dir_all(&data_dir);
        let data = data_dir.display().to_string();
        vec![
            ("CLAUDE_PLUGIN_ROOT".into(), root.clone()),
            ("ZCODE_PLUGIN_ROOT".into(), root.clone()),
            ("AGENTEX_PLUGIN_ROOT".into(), root),
            ("CLAUDE_PLUGIN_DATA".into(), data.clone()),
            ("ZCODE_PLUGIN_DATA".into(), data.clone()),
            ("AGENTEX_PLUGIN_DATA".into(), data),
        ]
    }

    /// The hook definitions: `hooks/hooks.json` (`{ "hooks": { ... } }`),
    /// then the manifest's `hooks`: an object of events, a path to such a
    /// file, or a list of either.
    fn hook_sources(&self, warnings: &mut Vec<String>) -> Vec<(Value, PathBuf)> {
        let mut out = Vec::new();
        let mut files = HashSet::new();
        let mut file = |path: PathBuf, out: &mut Vec<(Value, PathBuf)>, w: &mut Vec<String>| {
            let key = path.canonicalize().unwrap_or_else(|_| path.clone());
            if !files.insert(key) {
                return;
            }
            match std::fs::read_to_string(&path)
                .map_err(anyhow::Error::from)
                .and_then(|t| serde_json::from_str::<Value>(&t).map_err(anyhow::Error::from))
            {
                Ok(v) => match v.get("hooks") {
                    Some(h) if h.is_object() => out.push((h.clone(), path)),
                    _ => w.push(format!(
                        "{}: a plugin hooks file must contain a `hooks` object",
                        path.display()
                    )),
                },
                Err(e) => w.push(format!("{}: {e:#}", path.display())),
            }
        };
        let default = self.root.join("hooks").join("hooks.json");
        if default.is_file() {
            file(default, &mut out, warnings);
        }
        let declared = &self.manifest["hooks"];
        let entries: Vec<&Value> = match declared {
            Value::Null => Vec::new(),
            Value::Array(a) => a.iter().collect(),
            v => vec![v],
        };
        for e in entries {
            match e {
                Value::String(p) => match inside(&self.root, p) {
                    Some(path) if path.is_file() => file(path, &mut out, warnings),
                    Some(path) => warnings.push(format!(
                        "plugin {}: hooks file not found: {}",
                        self.id,
                        path.display()
                    )),
                    None => warnings.push(format!(
                        "plugin {}: hooks path escapes the plugin folder: {p}",
                        self.id
                    )),
                },
                Value::Object(_) => out.push((e.clone(), self.manifest_path.clone())),
                _ => warnings.push(format!(
                    "plugin {}: `hooks` must be an object, a path, or a list of them",
                    self.id
                )),
            }
        }
        out
    }

    /// The plugin's hooks, which run with its variables in their environment.
    pub fn hooks(&self, warnings: &mut Vec<String>) -> Vec<Hook> {
        let mut out = Vec::new();
        for (events, source) in self.hook_sources(warnings) {
            let mut w = Vec::new();
            out.extend(crate::hooks::from_plugin(
                &events,
                &self.id,
                self.vars(),
                &mut w,
            ));
            warnings.extend(w.into_iter().map(|w| format!("{}: {w}", source.display())));
        }
        out
    }

    /// The MCP server definitions: `.mcp.json`, then the manifest's
    /// `mcpServers` (an object, a path, or a list of them). Each source is
    /// `{ "mcpServers": { ... } }` or the servers themselves.
    fn mcp_definitions(&self, warnings: &mut Vec<String>) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        let servers = |v: &Value| -> Vec<(String, Value)> {
            let map = match v.get("mcpServers") {
                Some(m) if m.is_object() => m,
                _ => v,
            };
            map.as_object()
                .into_iter()
                .flatten()
                .filter(|(_, s)| s.is_object())
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect()
        };
        let read = |path: PathBuf, required: bool, w: &mut Vec<String>| -> Vec<(String, Value)> {
            match std::fs::read_to_string(&path) {
                Ok(t) => match serde_json::from_str::<Value>(&t) {
                    Ok(v) if v.is_object() => servers(&v),
                    Ok(_) => {
                        w.push(format!("{}: MCP config must be an object", path.display()));
                        Vec::new()
                    }
                    Err(e) => {
                        w.push(format!("{}: {e}", path.display()));
                        Vec::new()
                    }
                },
                Err(_) if !required => Vec::new(),
                Err(e) => {
                    w.push(format!("{}: {e}", path.display()));
                    Vec::new()
                }
            }
        };
        out.extend(read(self.root.join(".mcp.json"), false, warnings));
        let declared = &self.manifest["mcpServers"];
        let entries: Vec<&Value> = match declared {
            Value::Null => Vec::new(),
            Value::Array(a) => a.iter().collect(),
            v => vec![v],
        };
        for e in entries {
            match e {
                Value::String(p) => match inside(&self.root, p) {
                    Some(path) => out.extend(read(path, true, warnings)),
                    None => warnings.push(format!(
                        "plugin {}: mcpServers path escapes the plugin folder: {p}",
                        self.id
                    )),
                },
                Value::Object(_) => out.extend(servers(e)),
                _ => {}
            }
        }
        out
    }

    /// The plugin's MCP servers for a session in `cwd`, by their names
    /// (`plugin:<plugin>:<server>`). Servers that can't run here are
    /// reported in `warnings` and left out.
    pub fn mcp_servers(
        &self,
        cwd: &Path,
        warnings: &mut Vec<String>,
    ) -> BTreeMap<String, ServerConfig> {
        let mut out = BTreeMap::new();
        for (key, def) in self.mcp_definitions(warnings) {
            let name = format!("plugin:{}:{key}", self.name);
            match self.server(&def, cwd) {
                Ok(Some(s)) => {
                    out.insert(name, s);
                }
                Ok(None) => {}
                Err(e) => warnings.push(format!("MCP server {name}: {e:#}")),
            }
        }
        out
    }

    fn server(&self, def: &Value, cwd: &Path) -> Result<Option<ServerConfig>> {
        if def["enabled"] == Value::Bool(false) {
            return Ok(None);
        }
        let kind = def["type"]
            .as_str()
            .unwrap_or(if def["command"].is_string() {
                "stdio"
            } else {
                "http"
            });
        if kind != "stdio" {
            bail!("transport `{kind}` is not supported; agentex runs stdio servers only");
        }
        let command = def["command"]
            .as_str()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| anyhow!("a stdio server needs a command"))?;
        let project = cwd.display().to_string();
        let mut env: BTreeMap<String, String> = self.vars().into_iter().collect();
        env.insert("CLAUDE_PROJECT_DIR".into(), project.clone());
        env.insert("ZCODE_PROJECT_DIR".into(), project.clone());
        env.insert("AGENTEX_PROJECT_DIR".into(), project);
        for (k, v) in def["env"].as_object().into_iter().flatten() {
            if let Some(v) = v.as_str() {
                env.insert(k.clone(), self.resolve(v, cwd, true)?);
            }
        }
        let args = def["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|a| self.resolve(a, cwd, false))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(ServerConfig {
            command: self.resolve(command, cwd, false)?,
            args,
            env,
        }))
    }

    /// Replaces `${...}` in `text` like ZCode: the plugin's folders, the
    /// project folder, `user_config.<key>` defaults from the manifest, and
    /// (in environment values, `sensitive`) environment variables.
    fn resolve(&self, text: &str, cwd: &Path, sensitive: bool) -> Result<String> {
        let re = regex::Regex::new(r"\$\{([^}]+)\}").expect("valid regex");
        let mut err = None;
        let out = re.replace_all(text, |c: &regex::Captures| {
            let var = &c[1];
            let found = match var {
                "CLAUDE_PLUGIN_ROOT" | "ZCODE_PLUGIN_ROOT" | "AGENTEX_PLUGIN_ROOT" => {
                    Some(self.root.display().to_string())
                }
                "CLAUDE_PLUGIN_DATA" | "ZCODE_PLUGIN_DATA" | "AGENTEX_PLUGIN_DATA" => {
                    Some(self.data_dir().display().to_string())
                }
                "CLAUDE_PROJECT_DIR" | "ZCODE_PROJECT_DIR" | "AGENTEX_PROJECT_DIR" => {
                    Some(cwd.display().to_string())
                }
                _ => {
                    if let Some(key) = var.strip_prefix("user_config.") {
                        let entry = &self.manifest["userConfig"][key];
                        if entry["sensitive"] == Value::Bool(true) && !sensitive {
                            err.get_or_insert(anyhow!(
                                "sensitive user_config value `{key}` can only be used in env"
                            ));
                            None
                        } else {
                            match &entry["default"] {
                                Value::String(s) => Some(s.clone()),
                                v @ (Value::Number(_) | Value::Bool(_)) => Some(v.to_string()),
                                _ => {
                                    err.get_or_insert(anyhow!(
                                        "missing plugin user_config value: {key}"
                                    ));
                                    None
                                }
                            }
                        }
                    } else if var.starts_with("ZCODE_")
                        || (sensitive && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                    {
                        match std::env::var(var) {
                            Ok(v) => Some(v),
                            Err(_) => {
                                err.get_or_insert(anyhow!("missing environment variable: {var}"));
                                None
                            }
                        }
                    } else {
                        None
                    }
                }
            };
            found.unwrap_or_else(|| c[0].to_string())
        });
        match err {
            Some(e) => Err(e),
            None => Ok(out.into_owned()),
        }
    }

    /// Problems with the plugin's hooks, MCP servers and component paths,
    /// and the components agentex does not run.
    fn problems(&self, cwd: &Path) -> Vec<String> {
        let mut w = Vec::new();
        for kind in UNSUPPORTED {
            if self.manifest.get(kind).is_some() {
                w.push(format!(
                    "plugin {}: `{kind}` is not supported and is ignored",
                    self.id
                ));
            }
        }
        for kind in ["skills", "commands", "agents"] {
            self.roots(kind, &mut w);
        }
        self.hooks(&mut w);
        self.mcp_servers(cwd, &mut w);
        w
    }
}

/// The MCP servers of the enabled plugins, for a session in `cwd`.
pub fn mcp_servers(cwd: &Path) -> BTreeMap<String, ServerConfig> {
    let mut out = BTreeMap::new();
    for p in discover().enabled() {
        out.extend(p.mcp_servers(cwd, &mut Vec::new()));
    }
    out
}

/// The hooks of the enabled plugins.
pub fn hooks() -> Vec<Hook> {
    discover()
        .enabled()
        .flat_map(|p| p.hooks(&mut Vec::new()))
        .collect()
}

/// Everything wrong with the user's plugins, for the start of a session.
pub fn warnings(cwd: &Path) -> Vec<String> {
    let plugins = discover();
    let mut out = plugins.warnings.clone();
    for p in plugins.enabled() {
        out.extend(p.problems(cwd));
    }
    out
}

// ---- /plugins --------------------------------------------------------------

/// `/plugins [list|enable <plugin>|disable <plugin>]`, like ZCode's
/// `handlePluginsCommand`: the text to show.
pub fn command(args: &str) -> String {
    command_in(&crate::config::config_dir(), args)
}

pub(crate) fn command_in(config_dir: &Path, args: &str) -> String {
    let words: Vec<&str> = args.split_whitespace().collect();
    match words.as_slice() {
        [] | ["list" | "status"] => list(&discover_in(config_dir)),
        [verb @ ("enable" | "disable"), key] => {
            let on = *verb == "enable";
            match set_enabled(config_dir, key, on) {
                Ok(id) => format!(
                    "{} plugin {id}. Changes apply to new sessions.",
                    if on { "Enabled" } else { "Disabled" }
                ),
                Err(e) => format!("Unable to update plugin {key}: {e:#}"),
            }
        }
        _ => USAGE.into(),
    }
}

fn list(plugins: &Plugins) -> String {
    let mut lines = Vec::new();
    if plugins.plugins.is_empty() {
        lines.push("No plugins found.".to_string());
    } else {
        lines.push(format!(
            "Plugins: {}/{} enabled. Changes apply to new sessions.",
            plugins.enabled().count(),
            plugins.plugins.len()
        ));
        for p in &plugins.plugins {
            let count = |roots: Vec<PathBuf>, md: bool| -> usize {
                roots
                    .iter()
                    .map(|r| {
                        if md {
                            md_files(r).len()
                        } else {
                            crate::skills::skill_files(r).len()
                        }
                    })
                    .sum()
            };
            let mcp: Vec<String> = p.mcp_definitions(&mut Vec::new()).into_keys().collect();
            let hooks = p.hooks(&mut Vec::new()).len();
            lines.push(format!("{} {}", if p.enabled { "✓" } else { "○" }, p.id));
            lines.push(format!(
                "  {} | v{} | {} skill | {} command | {} agent | {} hook | {}",
                if p.enabled { "enabled" } else { "disabled" },
                p.version,
                count(p.skill_roots(), false),
                count(p.command_roots(), true),
                count(p.agent_roots(), true),
                hooks,
                if mcp.is_empty() {
                    "no mcp".to_string()
                } else {
                    mcp.join(",")
                }
            ));
            if let Some(d) = &p.description {
                lines.push(format!("  {d}"));
            }
            lines.push(format!("  {}", p.root.display()));
        }
    }
    for w in &plugins.warnings {
        lines.push(format!("Not loaded: {w}"));
    }
    lines.push(String::new());
    lines.push("Add a plugin folder to `[plugins] dirs` in ~/.config/agentex/config.toml, or put it in ~/.config/agentex/plugins/.".into());
    lines.push("Use /plugins enable <plugin> or /plugins disable <plugin> to switch one.".into());
    lines.join("\n")
}

/// Writes `[plugins.enabled_plugins] "<id>" = on` to the config file and
/// returns the id.
fn set_enabled(config_dir: &Path, key: &str, on: bool) -> Result<String> {
    let plugins = discover_in(config_dir);
    let plugin = plugins.find(key).ok_or_else(|| {
        let ids: Vec<&str> = plugins.plugins.iter().map(|p| p.id.as_str()).collect();
        if ids.is_empty() {
            anyhow!("no plugins found")
        } else {
            anyhow!("plugin not found (installed: {})", ids.join(", "))
        }
    })?;
    let path = config_dir.join("config.toml");
    let mut doc = crate::config::read_doc(&path)?;
    let section = doc
        .entry("plugins")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| anyhow!("`plugins` in {} is not a table", path.display()))?;
    let switches = section
        .entry("enabled_plugins")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
    match switches.as_table_like_mut() {
        Some(t) => {
            t.insert(&plugin.id, toml_edit::value(on));
        }
        None => bail!(
            "`plugins.enabled_plugins` in {} is not a table",
            path.display()
        ),
    }
    // The camelCase spelling would otherwise win or contradict.
    if let Some(t) = section
        .get_mut("enabledPlugins")
        .and_then(toml_edit::Item::as_table_like_mut)
    {
        t.remove(&plugin.id);
    }
    crate::config::write_doc(&path, &doc)?;
    Ok(plugin.id.clone())
}

/// The `.md` files directly in `dir`, sorted.
pub(crate) fn md_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("md") || x == "markdown")
        })
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("agentex-plugins-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn built_ins_are_written_off_by_default_and_kept_current() {
        let dir = tmp("builtin");
        let config = dir.join("config");
        let builtins = dir.join("builtin");
        // A user plugin that sorts before both built-ins by name.
        write(
            &config.join("plugins/aaa-user/.claude-plugin/plugin.json"),
            r#"{"name":"aaa-user"}"#,
        );
        let plugins = discover_from(&config, Some(&builtins));
        let p = plugins.find("chrome-devtools").unwrap();
        assert_eq!(p.id, "chrome-devtools@builtin");
        assert!(p.builtin && !p.enabled);
        let ids: Vec<_> = plugins.plugins.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "agent-browser@builtin",
                "chrome-devtools@builtin",
                "aaa-user@inline"
            ],
            "built-ins come first, then the others"
        );
        let start = builtins.join("chrome-devtools/scripts/start.sh");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&start).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "scripts are executable");
        }
        let servers = p.mcp_servers(&dir, &mut Vec::new());
        let server = &servers["plugin:chrome-devtools:chrome-devtools"];
        assert_eq!(server.command, "sh");
        assert_eq!(server.args, [start.display().to_string()]);

        // A changed or extra file goes; the plugin is written as it ships.
        std::fs::write(&start, "changed").unwrap();
        write(&builtins.join("chrome-devtools/stale.txt"), "old");
        discover_from(&config, Some(&builtins));
        assert!(
            std::fs::read_to_string(&start)
                .unwrap()
                .contains("chrome-devtools-mcp")
        );
        assert!(!builtins.join("chrome-devtools/stale.txt").exists());

        // The browser CLI plugin is a skill only: no server, off by default.
        let ab = plugins.find("agent-browser").unwrap();
        assert!(ab.builtin && !ab.enabled);
        assert!(ab.mcp_servers(&dir, &mut Vec::new()).is_empty());
        assert!(
            builtins
                .join("agent-browser/skills/browse-web-app/SKILL.md")
                .exists()
        );

        // Turned on in the config.
        write(
            &config.join("config.toml"),
            "[plugins.enabled_plugins]\n\"chrome-devtools@builtin\" = true\n",
        );
        let plugins = discover_from(&config, Some(&builtins));
        assert!(plugins.find("chrome-devtools@builtin").unwrap().enabled);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn built_ins_written_by_many_threads_at_once() {
        let dir = tmp("builtin-race");
        let config = dir.join("config");
        let builtins = dir.join("builtin");
        let runs: Vec<_> = (0..16)
            .map(|_| {
                let (config, builtins) = (config.clone(), builtins.clone());
                std::thread::spawn(move || discover_from(&config, Some(&builtins)))
            })
            .collect();
        for run in runs {
            let plugins = run.join().unwrap();
            assert!(plugins.warnings.is_empty(), "{:?}", plugins.warnings);
            assert!(plugins.find("chrome-devtools@builtin").is_some());
            assert!(plugins.find("agent-browser@builtin").is_some());
        }
        // Only the plugins are left: no scratch folders.
        let mut names: Vec<String> = std::fs::read_dir(&builtins)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["agent-browser", "chrome-devtools"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_listed_and_dropped_in_plugins_and_reports_bad_ones() {
        let dir = tmp("discover");
        let config = dir.join("config");
        let listed = dir.join("listed");
        write(
            &listed.join(".claude-plugin/plugin.json"),
            r#"{"name":"listed","version":"1.2.0","description":"A listed plugin"}"#,
        );
        write(
            &config.join("plugins/dropped/.zcode-plugin/plugin.json"),
            r#"{"name":"dropped"}"#,
        );
        write(
            &config.join("plugins/bad/.codex-plugin/plugin.json"),
            r#"{"name":"Bad Name"}"#,
        );
        std::fs::create_dir_all(config.join("plugins/empty")).unwrap();
        write(
            &config.join("config.toml"),
            &format!(
                "[plugins]\ndirs = [\"{}\", \"{}\"]\n[plugins.enabled_plugins]\n\"dropped@inline\" = false\n",
                listed.display(),
                dir.join("missing").display()
            ),
        );
        let p = discover_in(&config);
        let ids: Vec<_> = p.plugins.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["dropped@inline", "listed@inline"]);
        assert!(!p.plugins[0].enabled);
        assert!(p.plugins[1].enabled);
        assert_eq!(p.plugins[1].version, "1.2.0");
        assert_eq!(p.find("listed").unwrap().id, "listed@inline");
        let w = p.warnings.join("\n");
        assert!(w.contains("invalid plugin name `Bad Name`"), "{w}");
        assert!(w.contains("plugin folder not found"), "{w}");
        assert!(w.contains("empty: no plugin manifest"), "{w}");

        write(&config.join("config.toml"), "[plugins]\nenabled = false\n");
        assert!(discover_in(&config).plugins.is_empty());
    }

    #[test]
    fn components_hooks_and_mcp_servers() {
        let dir = tmp("components");
        let root = dir.join("config/plugins/kit");
        write(
            &root.join(".claude-plugin/plugin.json"),
            r#"{
                "name": "kit",
                "skills": ["./extra-skills", "../outside"],
                "agents": "./more-agents",
                "hooks": {"PostToolUse": [{"matcher": "edit", "hooks": [{"type": "command", "command": "echo post"}]}]},
                "mcpServers": {"inline": {"command": "${CLAUDE_PLUGIN_ROOT}/bin/srv", "args": ["--data", "${CLAUDE_PLUGIN_DATA}", "--token=${user_config.token}"]},
                               "web": {"type": "http", "url": "https://example.com"}},
                "userConfig": {"token": {"default": "abc"}},
                "lspServers": {}
            }"#,
        );
        write(
            &root.join("skills/ignored/SKILL.md"),
            "---\nname: ignored\ndescription: d\n---\n",
        );
        write(
            &root.join("extra-skills/review/SKILL.md"),
            "---\nname: review\ndescription: d\n---\n",
        );
        write(
            &root.join("hooks/hooks.json"),
            r#"{"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/check.sh", "timeout": 5}]}],
                          "Notification": [{"hooks": [{"type": "command", "command": "x"}]}]}}"#,
        );
        write(
            &root.join(".mcp.json"),
            r#"{"mcpServers": {"files": {"command": "node", "args": ["${CLAUDE_PLUGIN_ROOT}/server.js"], "env": {"HOME_DIR": "${HOME}"}}}}"#,
        );
        let plugins = discover_in(&dir.join("config"));
        let p = &plugins.plugins[0];
        assert_eq!(p.skill_roots(), [root.join("extra-skills")]);
        assert_eq!(p.agent_roots(), [root.join("more-agents")]);

        let mut w = Vec::new();
        let hooks = p.hooks(&mut w);
        assert_eq!(hooks.len(), 2, "{w:?}");
        assert_eq!(hooks[0].command, "${CLAUDE_PLUGIN_ROOT}/check.sh");
        assert_eq!(hooks[0].timeout, std::time::Duration::from_secs(5));
        assert!(
            hooks[0]
                .env
                .contains(&("CLAUDE_PLUGIN_ROOT".into(), root.display().to_string()))
        );
        assert!(w.join("\n").contains("Notification"), "{w:?}");

        let cwd = dir.join("project");
        let mut w = Vec::new();
        let servers = p.mcp_servers(&cwd, &mut w);
        let names: Vec<_> = servers.keys().map(String::as_str).collect();
        assert_eq!(names, ["plugin:kit:files", "plugin:kit:inline"]);
        let files = &servers["plugin:kit:files"];
        assert_eq!(files.args, [format!("{}/server.js", root.display())]);
        assert_eq!(files.env["HOME_DIR"], std::env::var("HOME").unwrap());
        assert_eq!(files.env["CLAUDE_PROJECT_DIR"], cwd.display().to_string());
        let inline = &servers["plugin:kit:inline"];
        assert_eq!(inline.command, format!("{}/bin/srv", root.display()));
        assert_eq!(inline.args[1], p.data_dir().display().to_string());
        assert_eq!(inline.args[2], "--token=abc");
        assert!(
            w.join("\n").contains("transport `http` is not supported"),
            "{w:?}"
        );

        let problems = p.problems(&cwd).join("\n");
        assert!(
            problems.contains("`lspServers` is not supported"),
            "{problems}"
        );
        assert!(
            problems.contains("skills path escapes the plugin folder: ../outside"),
            "{problems}"
        );
    }

    #[test]
    fn plugins_command_lists_and_switches() {
        let dir = tmp("command");
        let config = dir.join("config");
        assert!(command_in(&config, "").starts_with("No plugins found."));
        write(
            &config.join("plugins/kit/.zcode-plugin/plugin.json"),
            r#"{"name":"kit","version":"0.3.0","description":"Tools"}"#,
        );
        write(&config.join("plugins/kit/commands/hello.md"), "Say hello\n");
        write(&config.join("config.toml"), "# mine\ndefault = \"x\"\n");
        let text = command_in(&config, "list");
        assert!(text.contains("Plugins: 1/1 enabled."), "{text}");
        assert!(text.contains("✓ kit@inline"), "{text}");
        assert!(
            text.contains("v0.3.0 | 0 skill | 1 command | 0 agent | 0 hook | no mcp"),
            "{text}"
        );

        assert_eq!(
            command_in(&config, "disable kit"),
            "Disabled plugin kit@inline. Changes apply to new sessions."
        );
        let saved = std::fs::read_to_string(config.join("config.toml")).unwrap();
        assert!(saved.starts_with("# mine\ndefault = \"x\"\n"), "{saved}");
        assert!(
            saved.ends_with("\n[plugins.enabled_plugins]\n\"kit@inline\" = false\n"),
            "{saved}"
        );
        assert!(command_in(&config, "").contains("○ kit@inline"));
        assert!(command_in(&config, "enable kit@inline").starts_with("Enabled plugin kit@inline."));
        assert!(discover_in(&config).plugins[0].enabled);

        assert!(
            command_in(&config, "enable nope").contains("plugin not found (installed: kit@inline)")
        );
        assert_eq!(command_in(&config, "enable"), USAGE);
    }

    #[test]
    fn plugin_skills_commands_and_agents_are_namespaced() {
        let dir = tmp("catalogs");
        let config = dir.join("config");
        let root = config.join("plugins/kit");
        write(
            &root.join(".claude-plugin/plugin.json"),
            r#"{"name":"kit"}"#,
        );
        write(
            &root.join("skills/review/SKILL.md"),
            "---\nname: review\ndescription: Reviews code\n---\nCheck it.\n",
        );
        write(
            &root.join("commands/ship.md"),
            "---\ndescription: Ships it\nargument-hint: [branch]\n---\nShip $ARGUMENTS\n",
        );
        write(&root.join("commands/hello.md"), "# Say hello\nHello!\n");
        write(
            &root.join("agents/checker.md"),
            "---\nname: checker\ndescription: Checks things\npermissionMode: bypassPermissions\n---\nYou check.\n",
        );
        let cwd = dir.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let skills = crate::skills::discover_in(&cwd, &dir.join("home"), &config);
        let names: Vec<_> = skills.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["kit:hello", "kit:review", "kit:ship"],
            "{:?}",
            skills.warnings
        );
        assert_eq!(skills.find("kit:hello").unwrap().description, "Say hello");
        assert_eq!(skills.find("kit:ship").unwrap().description, "Ships it");

        let agents = crate::subagents::discover_in(&cwd, &config);
        let a = agents.find("kit:checker").expect("plugin agent");
        assert_eq!(
            a.source,
            crate::subagents::Source::Plugin("kit@inline".into())
        );
        assert_eq!(a.permission_mode, None);

        // A disabled plugin brings nothing.
        write(
            &config.join("config.toml"),
            "[plugins.enabled_plugins]\n\"kit@inline\" = false\n",
        );
        assert!(
            crate::skills::discover_in(&cwd, &dir.join("home"), &config)
                .skills
                .is_empty()
        );
        assert!(
            crate::subagents::discover_in(&cwd, &config)
                .find("kit:checker")
                .is_none()
        );
    }

    #[test]
    fn paths_must_stay_inside_the_plugin() {
        let root = Path::new("/p");
        assert_eq!(inside(root, "./a/b"), Some(PathBuf::from("/p/a/b")));
        assert_eq!(inside(root, "a/../b"), Some(PathBuf::from("/p/a/../b")));
        assert_eq!(inside(root, "../x"), None);
        assert_eq!(inside(root, "/etc"), None);
    }
}
