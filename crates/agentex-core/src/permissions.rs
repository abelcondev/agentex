//! Persistent permission rules, as in ZCode: `[permissions]` in the user's
//! config file and in the project's `.agentex/config.toml`, with `allow`,
//! `deny` and `ask` lists such as
//!
//! ```toml
//! [permissions]
//! allow = ["bash(git status:*)", "edit(src/*)"]
//! deny = ["bash(rm:*)", "read(.env)"]
//! ask = ["mcp__github__*"]
//! ```
//!
//! A rule is a tool name, optionally followed by `(content)`. The tool name
//! may use `*` as a wildcard, and `edit` also covers `write`. The content is
//! matched against the call's main argument (the first of `command`, `url`,
//! `file_path`, `path`, `pattern`, `query`; for `web_fetch`, `domain:<host>` of the
//! URL, as in `web_fetch(domain:docs.rs)`): `prefix:*` matches the prefix as whole
//! words, `*` is a wildcard, anything else must match exactly. A rule without
//! content matches every call of the tool. Paths are normalized (`.`, `..`
//! and symlinks resolved) and matched both absolute and project-relative.
//!
//! Shell commands are split at `;`, `&&`, `||`, `|`, `&` and newlines. An
//! allow rule must match every part; a deny or ask rule matches if any part
//! does. A command with redirections, substitutions or variables is matched
//! by allow rules only as a whole, exactly.
//!
//! How rules combine with the mode is in [`crate::agent`].
//!
//! A session on a project's main checkout doesn't change files (see
//! [`local_command`] and [`crate::agent`]'s local checks) unless the user's
//! config file allows it for that project:
//!
//! ```toml
//! [projects."/path/to/project"]
//! local_edits = true
//! ```
//!
//! keyed by the project's main checkout ([`project_key`]), so all its
//! worktrees share it. Only the user's file counts: a repository could
//! commit its own `.agentex/config.toml`, so `local_edits` there is
//! ignored.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

/// Input fields tried, in order, for the argument a rule's content matches.
const SUBJECT_KEYS: [&str; 6] = ["command", "url", "file_path", "path", "pattern", "query"];
/// "Always allow in this project" saves at most this many prefix rules for a
/// compound command; beyond that it saves the exact command.
const MAX_SUGGESTED: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Behavior {
    Allow,
    Deny,
    Ask,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub tool: String,
    pub content: Option<String>,
}

impl Rule {
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        let (tool, content) = match s.find('(') {
            Some(i) => {
                let rest = s[i + 1..]
                    .strip_suffix(')')
                    .ok_or_else(|| anyhow!("permission rule `{s}` is missing a closing `)`"))?;
                (s[..i].trim(), Some(rest.to_string()))
            }
            None => (s, None),
        };
        if tool.is_empty() || tool.contains([' ', ')']) {
            bail!("permission rule `{s}` needs a tool name, like `bash(git status:*)`");
        }
        Ok(Self {
            tool: tool.to_string(),
            content: content.filter(|c| !c.is_empty()),
        })
    }

    fn matches_tool(&self, name: &str) -> bool {
        let rule = self.tool.to_ascii_lowercase();
        let name = name.to_ascii_lowercase();
        if rule.contains('*') {
            return wildcard(&rule, &name);
        }
        rule == name || (rule == "edit" && name == "write")
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.content {
            Some(c) => write!(f, "{}({c})", self.tool),
            None => f.write_str(&self.tool),
        }
    }
}

/// `[permissions]` as written in a config file.
#[derive(Debug, Default, Deserialize)]
struct Lists {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
    /// Ignored: where it used to go before it moved to the user's
    /// `[projects]` (see [`local_edits_allowed`]). Any value parses, so an
    /// old file still loads.
    local_edits: Option<toml::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct File {
    #[serde(default)]
    permissions: Lists,
}

/// The user's config file's `[projects."<main checkout>"]`.
#[derive(Debug, Default, Deserialize)]
struct UserFile {
    #[serde(default)]
    projects: std::collections::BTreeMap<String, ProjectSettings>,
}

#[derive(Debug, Default, Deserialize)]
struct ProjectSettings {
    #[serde(default)]
    local_edits: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Permissions {
    pub allow: Vec<Rule>,
    pub deny: Vec<Rule>,
    pub ask: Vec<Rule>,
    /// Allows `gh pr create` when it reads no file, opens no editor and
    /// targets no other repository or branch ([`plain_pr_create`]): a
    /// task's (see [`task_rules`]).
    pub pr_create: bool,
    /// A session on the project's main checkout may change files, as one
    /// in a worktree does ([`local_edits_allowed`]). Off by default: the
    /// local chat talks, plans and files issues; coding happens in
    /// worktrees.
    pub local_edits: bool,
}

/// The project's config file, where "always allow in this project" writes.
pub fn project_file(cwd: &Path) -> PathBuf {
    cwd.join(".agentex").join("config.toml")
}

/// The user's config file.
pub fn user_file() -> PathBuf {
    crate::config::config_dir().join("config.toml")
}

/// The key of `cwd`'s project in the user's `[projects]`: its main
/// checkout, canonical, so every worktree of the project shares it. A
/// folder outside git is its own.
pub fn project_key(cwd: &Path) -> String {
    let home = crate::worktree::main_checkout(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    std::fs::canonicalize(&home)
        .unwrap_or(home)
        .to_string_lossy()
        .into_owned()
}

/// Whether the user's config file at `user` lets a session on `cwd`'s
/// project's main checkout change files (`local_edits = true` under
/// `[projects."<main checkout>"]`). Runs git only when some project has it.
pub fn local_edits_allowed(user: &Path, cwd: &Path) -> Result<bool> {
    let text = match std::fs::read_to_string(user) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("reading {}", user.display())),
    };
    let file: UserFile =
        toml::from_str(&text).with_context(|| format!("parsing {}", user.display()))?;
    if !file.projects.values().any(|p| p.local_edits) {
        return Ok(false);
    }
    Ok(file
        .projects
        .get(&project_key(cwd))
        .is_some_and(|p| p.local_edits))
}

/// Sets `local_edits` for `cwd`'s project in the user's config file at
/// `user` (removing it when off, and the project's table when that leaves
/// it empty), keeping the rest of the file.
pub fn set_local_edits(user: &Path, cwd: &Path, on: bool) -> Result<()> {
    let key = project_key(cwd);
    let mut doc = crate::config::read_doc(user)?;
    let projects = doc
        .entry("projects")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| anyhow!("`projects` in {} is not a table", user.display()))?;
    if on {
        let project = projects
            .entry(&key)
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_mut()
            .ok_or_else(|| anyhow!("`projects.\"{key}\"` in {} is not a table", user.display()))?;
        project.insert("local_edits", toml_edit::value(true));
    } else if let Some(project) = projects.get_mut(&key).and_then(|p| p.as_table_mut()) {
        project.remove("local_edits");
        if project.is_empty() {
            projects.remove(&key);
        }
    }
    if projects.is_empty() {
        doc.remove("projects");
    }
    crate::config::write_doc(user, &doc)
}

/// Says once per file that its `local_edits` in `[permissions]` is
/// ignored.
fn ignored_local_edits(path: &Path) {
    static WARNED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if !warned.iter().any(|p| p == path) {
        warned.push(path.to_path_buf());
        eprintln!(
            "agentex: ignoring `local_edits` in [permissions] of {}: allow edits on a \
             project's local checkout in Settings > Permissions (the user's config file)",
            path.display()
        );
    }
}

impl Permissions {
    /// Rules from the user's config file and from the project's, and
    /// whether the user allows edits on the project's main checkout.
    pub fn load(cwd: &Path) -> Result<Self> {
        let user = user_file();
        let mut p = Self::default();
        p.load_file(&user)?;
        p.load_file(&project_file(cwd))?;
        p.local_edits = local_edits_allowed(&user, cwd)?;
        Ok(p)
    }

    /// Adds the rules of one config file; a missing file adds none.
    pub fn load_file(&mut self, path: &Path) -> Result<()> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let file: File =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let parse = |list: Vec<String>| -> Result<Vec<Rule>> {
            list.iter()
                .map(|s| Rule::parse(s).with_context(|| format!("in {}", path.display())))
                .collect()
        };
        self.allow.extend(parse(file.permissions.allow)?);
        self.deny.extend(parse(file.permissions.deny)?);
        self.ask.extend(parse(file.permissions.ask)?);
        if file.permissions.local_edits.is_some() {
            ignored_local_edits(path);
        }
        Ok(())
    }

    /// Builds rules from lists of rule strings (for tests and embedders).
    pub fn from_lists(allow: &[&str], deny: &[&str], ask: &[&str]) -> Result<Self> {
        let parse = |l: &[&str]| l.iter().map(|s| Rule::parse(s)).collect::<Result<Vec<_>>>();
        Ok(Self {
            allow: parse(allow)?,
            deny: parse(deny)?,
            ask: parse(ask)?,
            pr_create: false,
            local_edits: false,
        })
    }

    /// These rules and `other`'s together, so a compound command can be
    /// allowed part by one and part by the other.
    pub fn merged(&self, other: &Permissions) -> Permissions {
        let join = |a: &[Rule], b: &[Rule]| a.iter().chain(b).cloned().collect();
        Permissions {
            allow: join(&self.allow, &other.allow),
            deny: join(&self.deny, &other.deny),
            ask: join(&self.ask, &other.ask),
            pr_create: self.pr_create || other.pr_create,
            local_edits: self.local_edits || other.local_edits,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty() && self.ask.is_empty()
    }

    /// Whether a rule of `behavior` matches this call.
    pub fn matches(&self, behavior: Behavior, name: &str, input: &Value, cwd: &Path) -> bool {
        let list = match behavior {
            Behavior::Allow => &self.allow,
            Behavior::Deny => &self.deny,
            Behavior::Ask => &self.ask,
        };
        let rules: Vec<&Rule> = list.iter().filter(|r| r.matches_tool(name)).collect();
        let pr_create = self.pr_create && behavior == Behavior::Allow && name == "bash";
        if rules.is_empty() && !pr_create {
            return false;
        }
        if rules.iter().any(|r| r.content.is_none()) {
            return true;
        }
        let contents: Vec<&str> = rules.iter().filter_map(|r| r.content.as_deref()).collect();
        if name == "bash"
            && let Some(cmd) = input.get("command").and_then(Value::as_str)
        {
            return bash_matches(behavior, &contents, cmd, pr_create);
        }
        subjects(behavior, name, input, cwd)
            .iter()
            .any(|s| contents.iter().any(|c| matches_content(s, c)))
    }
}

/// The shell commands a task session on `branch` runs without asking (see
/// [`crate::worktree::task_branch`]), as `bash(...)` content: pushing its
/// own branch, opening its PR and reading the PR's checks and CI logs.
/// Starting a task is the user's go-ahead to carry it to a PR (the
/// definition of done in [`crate::prompt::task_section`]).
///
/// Each is narrow: the push is exact (no refspec, no `--force`, no other
/// branch or remote), and the rest only read. `gh pr create` is allowed
/// too, but only in its plain form ([`plain_pr_create`]), which a prefix
/// rule can't express: see [`task_rules`]. They apply like an allow rule:
/// the user's deny and ask rules still win, plan mode still refuses, and a
/// compound command is allowed only if every part is.
pub fn task_commands(branch: &str) -> Vec<String> {
    let mut out: Vec<String> = ["", "-u ", "--set-upstream "]
        .iter()
        .map(|flag| format!("git push {flag}origin {branch}"))
        .collect();
    out.push(format!("git ls-remote --heads origin {branch}"));
    out.extend(["gh pr checks", "gh pr view", "gh run view"].map(|c| format!("{c}:*")));
    out
}

/// [`task_commands`] as agentex's allow rules, with the plain
/// `gh pr create`.
pub fn task_rules(branch: &str) -> Permissions {
    Permissions {
        allow: task_commands(branch)
            .into_iter()
            .map(|c| Rule {
                tool: "bash".into(),
                content: Some(c),
            })
            .collect(),
        pr_create: true,
        ..Permissions::default()
    }
}

/// `gh pr create` flags that read a file (`--body-file ~/.ssh/id_rsa`),
/// open an editor, or open the PR in another repository or from another
/// branch: a task's PR is opened from its own branch, with the body inline.
const PR_CREATE_ASKS: [&str; 7] = [
    "--body-file",
    "--attach",
    "--repo",
    "--head",
    "--editor",
    "--recover",
    "--template",
];
/// Their short forms.
const PR_CREATE_ASKS_SHORT: [char; 5] = ['F', 'R', 'H', 'e', 'T'];

/// Whether `part`, one simple command as [`split_command`] gives it, is
/// `gh pr create` without any of [`PR_CREATE_ASKS`], in long
/// (`--repo=x` too) or short form (`-F`, `-Fx`, combined as `-dF`). A word
/// of the title or body that looks like one of them makes it ask too:
/// erring that way is safe.
pub fn plain_pr_create(part: &str) -> bool {
    let mut words = part.split(' ');
    if words.by_ref().take(3).ne(["gh", "pr", "create"]) {
        return false;
    }
    words.all(|w| {
        if let Some(long) = w.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            !PR_CREATE_ASKS.contains(&format!("--{name}").as_str())
        } else if let Some(short) = w.strip_prefix('-') {
            !short.contains(PR_CREATE_ASKS_SHORT)
        } else {
            true
        }
    })
}

/// The shell commands a session on the project's main checkout runs (see
/// [`local_command`]), as `bash(...)` content: they read the project, its
/// history, the system and the network, and read or file issues and PRs,
/// without changing a file of the checkout. `git branch` and `git tag` only
/// in their listing forms, no builds or tests (a build script or test can
/// write anywhere). `git fetch` and `git pull --ff-only` are checked apart
/// ([`git_fetch`], [`git_pull`]).
pub const LOCAL_COMMANDS: &[&str] = &[
    "git status:*",
    "git log:*",
    "git diff:*",
    "git show:*",
    "git blame:*",
    "git shortlog:*",
    "git describe:*",
    "git rev-parse:*",
    "git rev-list:*",
    "git ls-files:*",
    "git ls-tree:*",
    "git ls-remote:*",
    "git cat-file:*",
    "git merge-base:*",
    "git for-each-ref:*",
    "git show-ref:*",
    "git name-rev:*",
    "git grep:*",
    "git check-ignore:*",
    "git count-objects:*",
    "git config --get:*",
    "git config --get-all:*",
    "git config --list:*",
    "git config -l",
    "git remote",
    "git remote -v",
    "git remote show:*",
    "git remote get-url:*",
    "git reflog",
    "git reflog show:*",
    "git branch",
    "git branch -a",
    "git branch -r",
    "git branch -v",
    "git branch -vv",
    "git branch --all",
    "git branch --list:*",
    "git branch --contains:*",
    "git branch --merged:*",
    "git branch --no-merged:*",
    "git branch --show-current",
    "git tag",
    "git tag -l:*",
    "git tag --list:*",
    "git tag --contains:*",
    "git tag --points-at:*",
    "git worktree list:*",
    "git stash list:*",
    "git stash show:*",
    "git help:*",
    "gh issue view:*",
    "gh issue list:*",
    "gh issue status:*",
    "gh issue create:*",
    "gh issue comment:*",
    "gh pr view:*",
    "gh pr list:*",
    "gh pr status:*",
    "gh pr checks:*",
    "gh pr diff:*",
    "gh run list:*",
    "gh run view:*",
    "gh run watch:*",
    "gh workflow list:*",
    "gh workflow view:*",
    "gh release list:*",
    "gh release view:*",
    "gh label list:*",
    "gh repo view:*",
    "gh search:*",
    "gh status:*",
    "gh auth status:*",
    "gh api:*",
    "curl:*",
    "dig:*",
    "nslookup:*",
    "host:*",
    "cd:*",
    "ls:*",
    "pwd",
    "cat:*",
    "head:*",
    "tail:*",
    "wc:*",
    "grep:*",
    "egrep:*",
    "fgrep:*",
    "rg:*",
    "find:*",
    "fd:*",
    "tree:*",
    "file:*",
    "stat:*",
    "du:*",
    "df:*",
    "which:*",
    "whereis:*",
    "type:*",
    "command -v:*",
    "echo:*",
    "printf:*",
    "sort:*",
    "cut:*",
    "tr:*",
    "jq:*",
    "diff:*",
    "cmp:*",
    "comm:*",
    "nl:*",
    "column:*",
    "basename:*",
    "dirname:*",
    "realpath:*",
    "readlink:*",
    "shasum:*",
    "sha256sum:*",
    "md5sum:*",
    "md5:*",
    "od:*",
    "hexdump:*",
    "strings:*",
    "date",
    "whoami",
    "id",
    "uname:*",
    "hostname",
    "sw_vers:*",
    "uptime",
    "printenv:*",
    "env",
    "ps:*",
    "pgrep:*",
    "lsof:*",
    "mdfind:*",
    "mdls:*",
    "defaults read:*",
    "true",
    "false",
    "test:*",
    "sleep:*",
];

/// Options that make a command of [`LOCAL_COMMANDS`] (the program, or the
/// words it starts with) write a file, delete one, run another program or
/// send data: `git diff --output=x`, `find -delete`, `rg --pre`,
/// `gh api -X POST`, `curl -o x`. A two-letter one also matches with its
/// value attached (`-XPOST`); see also [`WRITES_SHORT`].
const LOCAL_WRITES: [(&str, &[&str]); 7] = [
    ("git", &["--output", "-O", "--open-files-in-pager"]),
    (
        "find",
        &[
            "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf",
            "-fls",
        ],
    ),
    ("fd", &["-x", "--exec", "-X", "--exec-batch"]),
    ("rg", &["--pre"]),
    ("sort", &["-o", "--output"]),
    (
        "gh api",
        &[
            "-X",
            "--method",
            "-f",
            "-F",
            "--field",
            "--raw-field",
            "--input",
        ],
    ),
    (
        "curl",
        &[
            "--output",
            "--output-dir",
            "--remote-name",
            "--remote-name-all",
            "--request",
            "--data",
            "--data-raw",
            "--data-binary",
            "--data-urlencode",
            "--data-ascii",
            "--form",
            "--form-string",
            "--upload-file",
            "--config",
            "--json",
            "--cookie-jar",
            "--dump-header",
            "--trace",
            "--trace-ascii",
            "--stderr",
            "--libcurl",
            "--etag-save",
            "--hsts",
            "--alt-svc",
            "--create-dirs",
        ],
    ),
];
/// Short options that write a file or send data, also inside a cluster
/// (`curl -sSLo x`, `sort -ro x`).
const WRITES_SHORT: [(&str, &[char]); 2] = [
    ("curl", &['o', 'O', 'X', 'd', 'F', 'T', 'K', 'c', 'D']),
    ("sort", &['o']),
];

/// Programs that read `--help` anywhere in the command as "print help".
const HELP_ANYWHERE: [&str; 5] = ["git", "gh", "cargo", "docker", "rustup"];

/// What a session on the project's main checkout is told when it runs a
/// command that may change the checkout.
pub const LOCAL_COMMAND_REFUSAL: &str = "Refused: this is the project's local chat, which only \
     reads the checkout, and this command isn't one known to only read. Writes are allowed only \
     under /tmp or $TMPDIR; `git fetch` runs, and `git pull --ff-only` while the checkout has no \
     local changes. To make the change, hand its issue to a worktree chat with start_worktree; \
     if it has none, propose filing one and, once the user agrees, file it (`gh issue create`) \
     and hand it off. Don't create worktrees or branches here by hand.";

/// Whether a session on the project's main checkout (`cwd`) runs this shell
/// command: every part of it reads without changing the checkout. A part
/// reads when it is one of [`LOCAL_COMMANDS`] without an option of
/// [`LOCAL_WRITES`], or a program's `--version` or `--help`, or writes only
/// under a temp dir ([`tmp_write`]), or is maintenance git ([`git_fetch`],
/// and [`git_pull`] while the checkout has no local changes). Parts may be
/// joined by `;`, `&&`, `||`, `|` and newlines, and sit in `for`, `while`
/// and `until` loops; a `for` loop's variable is checked with each of its
/// values. Output may go to `/dev/null` or a temp dir; a command that
/// substitutes or expands other variables (but `$TMPDIR`, and a `cat` of
/// a quoted here-document) is never one. Anything else is refused there.
pub fn local_command(cmd: &str, cwd: &Path) -> bool {
    let cmd = expand_tmpdir(cmd);
    let names = loop_names(&cmd);
    let Some(parts) = split_command_vars(&cmd, true, &names) else {
        return false;
    };
    if parts.is_empty() {
        return false;
    }
    // The folders a part may run in, after the `cd`s before it; `None`
    // when one can't be told.
    let mut dirs = vec![Some(cwd.to_path_buf())];
    // The loops the part is in: a `for`'s variable and values, or none for
    // `while` and `until`.
    let mut loops: Vec<Option<(String, Vec<String>)>> = Vec::new();
    for part in &parts {
        let mut words: Vec<&str> = part.split(' ').collect();
        loop {
            match words.as_slice() {
                ["while" | "until", ..] => loops.push(None),
                ["do", ..] if !loops.is_empty() => {}
                _ => break,
            }
            words.remove(0);
        }
        match words.as_slice() {
            ["for", name, "in", values @ ..] => {
                if !names.iter().any(|n| n == name) || values.iter().any(|v| v.contains('$')) {
                    return false;
                }
                let values = values.iter().map(|v| v.to_string()).collect();
                loops.push(Some((name.to_string(), values)));
                continue;
            }
            ["for", ..] | ["do", ..] => return false,
            ["done"] => {
                if loops.pop().is_none() {
                    return false;
                }
                continue;
            }
            _ => {}
        }
        if words.is_empty() {
            continue;
        }
        let Some(runs) = expansions(&words.join(" "), &loops) else {
            return false;
        };
        if !runs.iter().all(|run| local_part(run, &mut dirs)) {
            return false;
        }
    }
    loops.is_empty()
}

/// Whether one simple command reads, as [`local_command`] says; a `cd`
/// adds its folder to `dirs`.
fn local_part(part: &str, dirs: &mut Vec<Option<PathBuf>>) -> bool {
    let mut words = part.split(' ');
    if words.next() == Some("cd") {
        let args: Vec<&str> = words.filter(|w| !w.starts_with('-') || *w == "-").collect();
        let to = match args.as_slice() {
            [] => std::env::var_os("HOME").map(PathBuf::from),
            ["-"] => None,
            [dir] => dirs
                .last()
                .cloned()
                .flatten()
                .and_then(|from| crate::destructive::resolve(dir, &from)),
            _ => None,
        };
        dirs.push(to);
    }
    (LOCAL_COMMANDS.iter().any(|c| matches_content(part, c)) && !writes(part))
        || help(part)
        || tmp_write(part)
        || git_fetch(part)
        || (git_pull(part) && dirs.iter().all(|d| d.as_deref().is_some_and(clean)))
}

/// The names of the `for` loops' variables in `cmd`.
fn loop_names(cmd: &str) -> Vec<String> {
    let words: Vec<&str> = cmd.split_whitespace().collect();
    words
        .windows(3)
        .filter(|w| w[0] == "for" && w[2] == "in" && identifier(w[1]))
        .map(|w| w[1].to_string())
        .collect()
}

/// Whether `w` is a shell variable's name.
fn identifier(w: &str) -> bool {
    w.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The commands `part` runs with its `for` variables (`${name}`) replaced
/// by each of their values; `None` if it uses a variable of no loop it is
/// in, or would be too many to check.
fn expansions(part: &str, loops: &[Option<(String, Vec<String>)>]) -> Option<Vec<String>> {
    let mut runs = vec![part.to_string()];
    for (name, values) in loops.iter().flatten() {
        let var = format!("${{{name}}}");
        if !part.contains(&var) {
            continue;
        }
        runs = runs
            .iter()
            .flat_map(|run| values.iter().map(|v| run.replace(&var, v)))
            .collect();
        if runs.len() > 256 {
            return None;
        }
    }
    (!runs.iter().any(|r| r.contains("${"))).then_some(runs)
}

/// Options of `git fetch` that only fetch: none that updates a local branch
/// or tag (`--force`, `-u`, `--prune-tags`), runs a program
/// (`--upload-pack`) or changes the config (`--set-upstream`).
const FETCH_OPTIONS: &[&str] = &[
    "--all",
    "--prune",
    "-p",
    "--tags",
    "-t",
    "--no-tags",
    "--quiet",
    "-q",
    "--verbose",
    "-v",
    "--progress",
    "--no-progress",
    "--dry-run",
    "--multiple",
    "--depth",
    "--deepen",
    "--shallow-since",
    "--unshallow",
    "--jobs",
    "-j",
];

/// Options of `git pull --ff-only` that change nothing else.
const PULL_OPTIONS: &[&str] = &[
    "--ff-only",
    "--quiet",
    "-q",
    "--verbose",
    "-v",
    "--progress",
    "--no-progress",
    "--stat",
    "--no-stat",
    "-n",
    "--prune",
    "-p",
    "--no-rebase",
];

/// Whether `part` is `git <sub>` with only options of `allowed` and
/// remotes or branches, no refspec that writes a local ref (`a:b`, `+a`).
fn git_maintenance(part: &str, sub: &str, allowed: &[&str]) -> bool {
    let mut words = part.split(' ');
    if words.next() != Some("git") || words.next() != Some(sub) {
        return false;
    }
    words.all(|w| {
        if w.starts_with('-') {
            allowed.contains(&w.split('=').next().unwrap_or(w))
        } else {
            !w.contains(':') && !w.starts_with('+')
        }
    })
}

/// Whether `part` is a `git fetch` that only updates remote-tracking refs.
/// `--prune` with `--tags` would delete local tags.
fn git_fetch(part: &str) -> bool {
    let words: Vec<&str> = part.split(' ').collect();
    let prune = words.iter().any(|w| matches!(*w, "--prune" | "-p"));
    let tags = words.iter().any(|w| matches!(*w, "--tags" | "-t"));
    git_maintenance(part, "fetch", FETCH_OPTIONS) && !(prune && tags)
}

/// Whether `part` is a `git pull --ff-only`: it only moves the branch
/// forward, and git refuses when it can't.
fn git_pull(part: &str) -> bool {
    git_maintenance(part, "pull", PULL_OPTIONS) && part.split(' ').any(|w| w == "--ff-only")
}

/// Whether the git checkout at `dir` has no changes to tracked files, so a
/// fast-forward loses nothing (git itself refuses to overwrite untracked
/// ones).
fn clean(dir: &Path) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.is_empty())
}

/// Whether a `write` or `edit` of `path` only touches a temp dir, outside
/// the checkout at `cwd` (which may itself be in one), symlinks resolved.
pub fn local_tmp_file(path: &str, cwd: &Path) -> bool {
    let Some(path) = crate::destructive::resolve(path, cwd) else {
        return false;
    };
    let real = real_path(&path);
    let root = real_path(&normalize(cwd));
    !real.starts_with(&root)
        && !path.starts_with(normalize(cwd))
        && real
            .to_str()
            .is_some_and(|p| crate::destructive::in_temp(p, cwd))
}

/// `cmd` with `$TMPDIR` (bare, quoted or `${TMPDIR}`) replaced by the temp
/// dir, so a command writing there can be told apart.
fn expand_tmpdir(cmd: &str) -> String {
    let tmp = std::env::temp_dir();
    let tmp = tmp.to_string_lossy();
    let tmp = tmp.trim_end_matches('/');
    let mut out = cmd.replace("${TMPDIR}", tmp);
    let mut from = 0;
    while let Some(at) = out[from..].find("$TMPDIR").map(|i| i + from) {
        let end = at + "$TMPDIR".len();
        let next = out[end..].chars().next();
        if next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            from = end;
            continue;
        }
        out.replace_range(at..end, tmp);
        from = at + tmp.len();
    }
    out
}

/// Whether `part` only prints a program's version or help: `<program>
/// --version` or `<program> --help`, or `--help` at the end of a command of
/// [`HELP_ANYWHERE`]. Not a path (`./deploy.sh --help`): a script may not
/// know the option.
fn help(part: &str) -> bool {
    let words: Vec<&str> = part.split(' ').collect();
    let Some((&program, rest)) = words.split_first() else {
        return false;
    };
    if program.contains('/') || program.starts_with('-') {
        return false;
    }
    match rest {
        ["--version" | "--help"] => true,
        [middle @ .., "--help"] => {
            HELP_ANYWHERE.contains(&program) && middle.iter().all(|w| !w.starts_with('-'))
        }
        _ => false,
    }
}

/// Whether `part` writes only inside a temp dir: `mkdir`, `touch`, `rm`,
/// `rmdir`, `tee` and `mv` whose paths all are there, or a `cp` into one.
fn tmp_write(part: &str) -> bool {
    let words: Vec<&str> = part.split(' ').collect();
    let Some((&program, rest)) = words.split_first() else {
        return false;
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let tmp = |p: &&str| crate::destructive::in_temp(p, &cwd);
    let (opts, paths): (Vec<&str>, Vec<&str>) = rest.iter().partition(|w| w.starts_with('-'));
    if paths.is_empty() {
        return false;
    }
    match program {
        "mkdir" => {
            opts.iter()
                .all(|o| matches!(*o, "-p" | "-v" | "-pv" | "-vp"))
                && paths.iter().all(tmp)
        }
        "touch" | "rm" | "rmdir" | "tee" | "mv" => paths.iter().all(tmp),
        "cp" => {
            paths.len() >= 2
                && !opts
                    .iter()
                    .any(|o| o.starts_with("-t") || o.starts_with("--target"))
                && paths.last().is_some_and(tmp)
        }
        _ => false,
    }
}

/// Whether `part` (one simple command) has an option of [`LOCAL_WRITES`]
/// for its program, alone, as `--option=value` or, for a two-letter one,
/// with the value attached.
fn writes(part: &str) -> bool {
    let program = part.split(' ').next().unwrap_or("");
    let long = LOCAL_WRITES
        .iter()
        .filter(|(p, _)| part == *p || part.starts_with(&format!("{p} ")))
        .any(|(_, options)| {
            part.split(' ').skip(1).any(|w| {
                let name = w.split('=').next().unwrap_or(w);
                options.iter().any(|o| {
                    name == *o || (o.len() == 2 && !o.starts_with("--") && w.starts_with(o))
                })
            })
        });
    let short = WRITES_SHORT
        .iter()
        .filter(|(p, _)| *p == program)
        .any(|(_, letters)| {
            part.split(' ')
                .skip(1)
                .any(|w| w.starts_with('-') && !w.starts_with("--") && w.contains(*letters))
        });
    long || short
}

/// The rules "always allow in this project" saves for a call: for a shell
/// command, its command prefixes (`git status:*`) when they can be told
/// apart safely, else the exact command; for other tools the exact main
/// argument, or the bare tool name when there is none.
pub fn suggest(name: &str, input: &Value, cwd: &Path) -> Vec<Rule> {
    let rule = |content: Option<String>| Rule {
        tool: name.to_string(),
        content,
    };
    if name == "bash"
        && let Some(cmd) = input.get("command").and_then(Value::as_str)
    {
        let cmd = cmd.trim();
        if let Some(parts) = split_command(cmd) {
            let prefixes: Option<Vec<String>> = parts.iter().map(|p| stable_prefix(p)).collect();
            if let Some(mut prefixes) = prefixes {
                prefixes.dedup();
                let mut seen = std::collections::HashSet::new();
                prefixes.retain(|p| seen.insert(p.clone()));
                if !prefixes.is_empty() && prefixes.len() <= MAX_SUGGESTED {
                    return prefixes
                        .into_iter()
                        .map(|p| rule(Some(format!("{p}:*"))))
                        .collect();
                }
            }
        }
        return vec![rule(Some(cmd.to_string()))];
    }
    // The relative form of a path inside the project reads better in its file.
    vec![rule(subjects(Behavior::Allow, name, input, cwd).pop())]
}

/// Adds `rules` to `allow` in the project's config file, keeping the rest of
/// the file (comments included) and skipping rules already there.
pub fn save_project_rules(cwd: &Path, rules: &[Rule]) -> Result<()> {
    save_rules_to(&project_file(cwd), rules)
}

fn save_rules_to(path: &Path, rules: &[Rule]) -> Result<()> {
    add_rules(path, Behavior::Allow, rules)
}

impl Behavior {
    pub const ALL: [Behavior; 3] = [Behavior::Allow, Behavior::Ask, Behavior::Deny];

    /// The list's key in `[permissions]`.
    pub fn key(self) -> &'static str {
        match self {
            Behavior::Allow => "allow",
            Behavior::Deny => "deny",
            Behavior::Ask => "ask",
        }
    }
}

/// The rules one config file saves, as written, for the settings view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Saved {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
}

impl Saved {
    pub fn list(&self, behavior: Behavior) -> &[String] {
        match behavior {
            Behavior::Allow => &self.allow,
            Behavior::Deny => &self.deny,
            Behavior::Ask => &self.ask,
        }
    }
}

/// The `[permissions]` lists of one config file; a missing file has none.
pub fn saved_rules(path: &Path) -> Result<Saved> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let file: File =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Saved {
        allow: file.permissions.allow,
        deny: file.permissions.deny,
        ask: file.permissions.ask,
    })
}

/// Adds `rules` to the `behavior` list of a config file, keeping the rest
/// of the file (comments included) and skipping rules already there.
pub fn add_rules(path: &Path, behavior: Behavior, rules: &[Rule]) -> Result<()> {
    let mut doc = crate::config::read_doc(path)?;
    let key = behavior.key();
    let table = doc
        .entry("permissions")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| anyhow!("`permissions` in {} is not a table", path.display()))?;
    let list = table
        .entry(key)
        .or_insert_with(|| toml_edit::value(toml_edit::Array::new()))
        .as_array_mut()
        .ok_or_else(|| anyhow!("`permissions.{key}` in {} is not a list", path.display()))?;
    for rule in rules {
        let text = rule.to_string();
        if !list.iter().any(|v| v.as_str() == Some(text.as_str())) {
            list.push(text);
        }
    }
    crate::config::write_doc(path, &doc)
}

/// Removes the rule written as `text` from the `behavior` list of a config
/// file, keeping the rest of the file.
pub fn remove_rule(path: &Path, behavior: Behavior, text: &str) -> Result<()> {
    let mut doc = crate::config::read_doc(path)?;
    let key = behavior.key();
    let Some(list) = doc
        .get_mut("permissions")
        .and_then(|t| t.get_mut(key))
        .and_then(|l| l.as_array_mut())
    else {
        return Ok(());
    };
    list.retain(|v| v.as_str() != Some(text));
    crate::config::write_doc(path, &doc)
}

/// What a rule's content is matched against: the call's main argument, or
/// for a path its absolute form and, inside `cwd`, its project-relative form.
///
/// Paths are normalized first (`.` and `..` collapsed, symlinks of the parts
/// that exist resolved), so `src/../../etc/x` can't pass for `src/*`. Allow
/// rules see only forms that name the file really touched; deny and ask
/// rules also see the path as written, since more subjects only ever make
/// them stricter.
fn subjects(behavior: Behavior, name: &str, input: &Value, cwd: &Path) -> Vec<String> {
    if let Some(s) = input.as_str() {
        return vec![s.to_string()];
    }
    if name == "web_fetch" {
        return input
            .get("url")
            .and_then(Value::as_str)
            .and_then(crate::web::rule_subject)
            .into_iter()
            .collect();
    }
    let Some((key, value)) = SUBJECT_KEYS
        .iter()
        .find_map(|k| Some((*k, input.get(*k)?.as_str()?)))
    else {
        return Vec::new();
    };
    if key != "path" && key != "file_path" {
        return vec![value.to_string()];
    }
    path_subjects(behavior, value, cwd)
}

fn path_subjects(behavior: Behavior, value: &str, cwd: &Path) -> Vec<String> {
    let cwd = normalize(cwd);
    let lexical = normalize(&crate::tools::resolve(&cwd, value));
    let real_cwd = real_path(&cwd);
    let real = real_path(&lexical);
    let lexical_rel = relative(&lexical, &cwd);
    // The written path names the real file unless a symlink inside the
    // project (or the path itself) leads elsewhere.
    let trusted = real == lexical
        || lexical_rel
            .as_ref()
            .is_some_and(|rel| real == real_cwd.join(rel));
    let mut out: Vec<String> = Vec::new();
    let mut push = |p: Option<PathBuf>| {
        if let Some(s) = p.and_then(|p| p.to_str().map(str::to_string))
            && !s.is_empty()
            && !out.contains(&s)
        {
            out.push(s);
        }
    };
    if behavior != Behavior::Allow {
        push(Some(PathBuf::from(value)));
    }
    if trusted || behavior != Behavior::Allow {
        push(Some(lexical.clone()));
    }
    push(Some(real.clone()));
    if trusted || behavior != Behavior::Allow {
        push(lexical_rel);
    }
    // Last, so "always allow" saves the project-relative form.
    push(relative(&real, &real_cwd));
    out
}

/// `path` with `.` and `..` collapsed, without touching the file system.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push("..");
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// `path` (absolute and normalized) with the symlinks of its longest
/// existing ancestor resolved; the missing rest is appended as is.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    let mut base = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(base) {
            return rest.iter().rev().fold(real, |p, c| p.join(c));
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                base = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn relative(path: &Path, root: &Path) -> Option<PathBuf> {
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

fn matches_content(subject: &str, content: &str) -> bool {
    let content = content.strip_prefix("./").unwrap_or(content);
    if let Some(prefix) = content.strip_suffix(":*") {
        return subject == prefix
            || subject
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with([' ', '\t']));
    }
    if content.contains('*') {
        return wildcard(content, subject);
    }
    subject == content
}

/// `*` matches any run of characters, anything else itself.
fn wildcard(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if parts.len() == 1 {
        return pattern == text;
    }
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// `pr_create`: allow parts that are a [`plain_pr_create`] too.
fn bash_matches(behavior: Behavior, contents: &[&str], cmd: &str, pr_create: bool) -> bool {
    let whole = [cmd, cmd.trim()];
    if contents.iter().any(|c| whole.contains(c)) {
        return true;
    }
    match (behavior, split_command(cmd)) {
        (Behavior::Allow, None) => false,
        (Behavior::Allow, Some(parts)) => {
            !parts.is_empty()
                && parts.iter().all(|p| {
                    contents.iter().any(|c| matches_content(p, c))
                        || (pr_create && plain_pr_create(p))
                })
        }
        // Deny and ask look at every part, even of a command too complex to
        // allow by prefix: they only ever make a call safer.
        (_, parts) => parts
            .unwrap_or_else(|| loose_parts(cmd))
            .iter()
            .flat_map(|p| unwrapped(p))
            .any(|p| contents.iter().any(|c| matches_content(&p, c))),
    }
}

/// Programs that run the command after them, with their options that take
/// a value (`sudo -u root rm`).
const WRAPPERS: [(&str, &[&str]); 11] = [
    (
        "sudo",
        &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U"],
    ),
    ("doas", &["-u", "-C"]),
    ("env", &["-u", "-C", "-S", "--unset", "--chdir"]),
    ("command", &[]),
    ("builtin", &[]),
    ("exec", &["-a"]),
    ("nice", &["-n"]),
    ("nohup", &[]),
    ("time", &["-f", "-o"]),
    ("timeout", &["-s", "-k", "--signal", "--kill-after"]),
    ("xargs", &["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a"]),
];

/// `part` and the forms a deny or ask rule should also see: without a
/// leading `\`, `VAR=value` assignments and wrappers, and with the
/// program's basename (`/bin/rm -rf x` is also `rm -rf x`).
fn unwrapped(part: &str) -> Vec<String> {
    let mut out = vec![part.to_string()];
    let mut words: Vec<&str> = part.split_whitespace().collect();
    while let Some(&first) = words.first() {
        let program = first.strip_prefix('\\').unwrap_or(first);
        let assignment = program.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if assignment {
            words.remove(0);
        } else {
            let base = program.rsplit('/').next().unwrap_or(program);
            if base.is_empty() {
                break;
            }
            words[0] = base;
            if let Some((name, valued)) = WRAPPERS.iter().find(|(w, _)| *w == base) {
                words.remove(0);
                while let Some(&opt) = words.first().filter(|w| w.starts_with('-')) {
                    words.remove(0);
                    if opt == "--" {
                        break;
                    }
                    if valued.contains(&opt) && !words.is_empty() {
                        words.remove(0);
                    }
                }
                // `timeout 10 rm x`: the duration comes first.
                if *name == "timeout" && !words.is_empty() {
                    words.remove(0);
                }
            } else if base == program && program == first {
                break;
            }
        }
        let form = words.join(" ");
        if form.is_empty() {
            break;
        }
        if !out.contains(&form) {
            out.push(form);
        }
    }
    out
}

/// Splits a shell command into its simple commands, each normalized to its
/// words joined by single spaces (quotes removed). `None` when the command
/// redirects, substitutes, expands variables or is otherwise too complex to
/// be sure what runs; `2>&1` and the like are fine.
fn split_command(cmd: &str) -> Option<Vec<String>> {
    split_command_with(cmd, false)
}

/// [`split_command_vars`] without variables.
fn split_command_with(cmd: &str, redirects: bool) -> Option<Vec<String>> {
    split_command_vars(cmd, redirects, &[])
}

/// [`split_command`], also accepting, with `redirects`, output redirected
/// to `/dev/null` or into a temp dir and input read from a file. The
/// variables of `vars` are kept, as `${name}`; a `$(cat <<'EOF' ... EOF)`
/// (a quoted delimiter: nothing in it expands) becomes its text.
fn split_command_vars(cmd: &str, redirects: bool, vars: &[String]) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = cmd.chars().peekable();
    let end_word = |words: &mut Vec<String>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            words.push(std::mem::take(word));
            *in_word = false;
        }
    };
    let end_part = |parts: &mut Vec<String>, words: &mut Vec<String>| {
        if !words.is_empty() {
            parts.push(std::mem::take(words).join(" "));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => word.push(ch),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '$' => word.push_str(&dollar(&mut chars, vars)?),
                        '`' => return None,
                        // An escaped `"`, `\`, `` ` `` or `$` is that
                        // character, which expands nothing; any other
                        // backslash is too much to be sure of.
                        '\\' => match chars.next()? {
                            ch @ ('$' | '`' | '"' | '\\') => word.push(ch),
                            _ => return None,
                        },
                        ch => word.push(ch),
                    }
                }
            }
            '$' => {
                in_word = true;
                word.push_str(&dollar(&mut chars, vars)?);
            }
            '`' | '\\' | '(' | ')' | '{' | '}' => return None,
            '<' => {
                // Input read from a file: it reads.
                if !redirects || chars.peek() == Some(&'<') {
                    return None;
                }
                redirect_target(&mut chars)?;
            }
            '0'..='9' | '&' if !in_word && chars.peek() == Some(&'>') => {
                chars.next();
                redirect(&mut chars, redirects)?;
            }
            '>' => redirect(&mut chars, redirects)?,
            ';' | '\n' | '|' | '&' => {
                end_word(&mut words, &mut word, &mut in_word);
                end_part(&mut parts, &mut words);
                if matches!(c, '|' | '&') && chars.peek() == Some(&c) {
                    chars.next();
                }
            }
            c if c.is_whitespace() => end_word(&mut words, &mut word, &mut in_word),
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    end_word(&mut words, &mut word, &mut in_word);
    end_part(&mut parts, &mut words);
    Some(parts)
}

/// Reads what follows a `$`: a variable of `vars` (`$n`, `${n}`), kept as
/// `${n}`, or a `$(cat <<'EOF'` here-document with a quoted delimiter,
/// replaced by its text. `None` for anything else.
fn dollar(chars: &mut std::iter::Peekable<std::str::Chars>, vars: &[String]) -> Option<String> {
    let braced = chars.next_if_eq(&'{').is_some();
    if !braced && chars.peek() == Some(&'(') {
        let rest: String = chars.clone().collect();
        let (text, used) = heredoc_cat(&rest)?;
        chars.nth(rest[..used].chars().count() - 1);
        return Some(text);
    }
    let name: String =
        std::iter::from_fn(|| chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_')).collect();
    if braced && chars.next() != Some('}') {
        return None;
    }
    vars.contains(&name).then(|| format!("${{{name}}}"))
}

/// Reads `(cat <<'EOF'` (or `"EOF"`), the lines up to `EOF` and the closing
/// `)` at the start of `rest`: the text `cat` prints, without its last
/// newline as `$(...)` drops it, and the bytes read.
fn heredoc_cat(rest: &str) -> Option<(String, usize)> {
    let blank = [' ', '\t'];
    let after = rest.strip_prefix('(')?.trim_start_matches(blank);
    let after = after.strip_prefix("cat")?.trim_start_matches(blank);
    let after = after.strip_prefix("<<")?.trim_start_matches(blank);
    let quote = after.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let after = &after[1..];
    let end = after.find(quote)?;
    let delim = &after[..end];
    if !identifier(delim) {
        return None;
    }
    let (first, mut body) = after[end + 1..].split_once('\n')?;
    if !first.trim().is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    loop {
        let (line, next) = body.split_once('\n')?;
        if line == delim {
            body = next;
            break;
        }
        lines.push(line);
        body = next;
    }
    let tail = body
        .trim_start_matches([' ', '\t', '\n'])
        .strip_prefix(')')?;
    Some((lines.join("\n"), rest.len() - tail.len()))
}

/// Reads an output redirection after its `>`: a descriptor (`>&1`), which
/// writes nothing, or with `redirects` a file that is `/dev/null` or inside
/// a temp dir. `None` for any other.
fn redirect(chars: &mut std::iter::Peekable<std::str::Chars>, redirects: bool) -> Option<()> {
    if chars.peek() == Some(&'>') {
        chars.next();
    }
    if chars.peek() == Some(&'&') {
        chars.next();
        let fd: String =
            std::iter::from_fn(|| chars.next_if(|c| c.is_ascii_digit() || *c == '-')).collect();
        let ends = chars
            .peek()
            .is_none_or(|c| c.is_whitespace() || ";|&".contains(*c));
        return (!fd.is_empty() && ends).then_some(());
    }
    let target = redirect_target(chars)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    (redirects && (target == "/dev/null" || crate::destructive::in_temp(&target, &cwd)))
        .then_some(())
}

/// The plain word a redirection points to, after any blanks.
fn redirect_target(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<String> {
    while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
    let target: String = std::iter::from_fn(|| {
        chars.next_if(|c| !c.is_whitespace() && !";|&<>()'\"$`\\{}".contains(*c))
    })
    .collect();
    let ends = chars
        .peek()
        .is_none_or(|c| c.is_whitespace() || ";|&".contains(*c));
    (!target.is_empty() && ends).then_some(target)
}

/// A best-effort split for commands [`split_command`] gives up on, used only
/// to find parts a deny or ask rule matches.
fn loose_parts(cmd: &str) -> Vec<String> {
    let mut out = vec![cmd.split_whitespace().collect::<Vec<_>>().join(" ")];
    for part in cmd.split([';', '\n', '|', '&', '(', ')', '`']) {
        let part = part.trim().trim_start_matches("$").trim();
        if !part.is_empty() {
            out.push(part.split_whitespace().collect::<Vec<_>>().join(" "));
        }
    }
    out
}

/// Programs never generalized to a prefix rule: shells, wrappers that run
/// another command, and destructive commands.
const NO_PREFIX: [&str; 22] = [
    "bash",
    "sh",
    "zsh",
    "fish",
    "pwsh",
    "powershell",
    "cmd",
    "rm",
    "rmdir",
    "chmod",
    "chown",
    "chgrp",
    "dd",
    "mkfs",
    "mount",
    "umount",
    "sudo",
    "env",
    "xargs",
    "eval",
    "exec",
    "nohup",
];

/// Programs whose first argument is a subcommand (`git status`).
const SUBCOMMANDS: [&str; 26] = [
    "git",
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "deno",
    "go",
    "docker",
    "kubectl",
    "brew",
    "gh",
    "pip",
    "pip3",
    "uv",
    "rustup",
    "swift",
    "dotnet",
    "terraform",
    "helm",
    "poetry",
    "bundle",
    "mix",
    "composer",
    "flutter",
    "just",
];

/// The command prefix a rule for this simple command would allow, such as
/// `git status` or `npm run build`; `None` when there is no safe one.
fn stable_prefix(part: &str) -> Option<String> {
    let words: Vec<&str> = part.split(' ').collect();
    let exe = words[0].rsplit('/').next()?.to_ascii_lowercase();
    if words[0].contains('=') || NO_PREFIX.contains(&exe.as_str()) {
        return None;
    }
    let args = &words[1..];
    let take = match (exe.as_str(), args) {
        ("python" | "python3" | "py", ["-m", m, ..]) if stable(m) => 3,
        ("npm" | "pnpm" | "yarn" | "bun", ["run" | "run-script", s, ..]) if stable(s) => 3,
        ("deno", ["task", s, ..]) if stable(s) => 3,
        ("docker", ["compose", s, ..]) | ("kubectl", ["config", s, ..]) if stable(s) => 3,
        ("aws" | "az", [a, b, ..]) if stable(a) && stable(b) => 3,
        ("gcloud", [a, b, c, ..]) if stable(a) && stable(b) && stable(c) => 4,
        ("make", [t, ..]) if stable(t) => 2,
        (e, [s, ..]) if SUBCOMMANDS.contains(&e) && stable(s) => 2,
        _ => return None,
    };
    Some(words[..take].join(" "))
}

/// A word that names an action rather than a file, URL or option.
fn stable(w: &str) -> bool {
    !w.is_empty()
        && !w.starts_with(['-', '.', '/', '~'])
        && !w.contains("://")
        && !w.contains(['/', '*', '?', '[', '='])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn p(allow: &[&str], deny: &[&str], ask: &[&str]) -> Permissions {
        Permissions::from_lists(allow, deny, ask).unwrap()
    }

    fn allows(p: &Permissions, name: &str, input: Value) -> bool {
        p.matches(Behavior::Allow, name, &input, Path::new("/proj"))
    }

    #[test]
    fn task_rules_allow_only_its_own_push_and_pr_commands() {
        let p = task_rules("fix-login");
        let ok = |cmd: &str| allows(&p, "bash", json!({ "command": cmd }));
        for cmd in [
            "git push origin fix-login",
            "git push -u origin fix-login",
            "git push --set-upstream origin fix-login",
            "git ls-remote --heads origin fix-login",
            "gh pr create --title \"Fix login\" --body 'What and why'",
            "gh pr create -d -t 'Fix' -b 'Body' -B main -l bug -w",
            "gh pr create --fill",
            "gh pr checks 12 --watch",
            "gh pr view 12 --comments",
            "gh run view 99 --log-failed",
            "git push -u origin fix-login && gh pr checks --watch",
        ] {
            assert!(ok(cmd), "{cmd}");
        }
        for cmd in [
            "git push",
            "git push origin main",
            "git push -f origin fix-login",
            "git push --force origin fix-login",
            "git push origin fix-login --force",
            "git push origin fix-login:main",
            "git push origin +fix-login",
            "git push upstream fix-login",
            "git push origin fix-login other",
            "gh pr merge 12",
            "gh pr create --body \"$(cat notes)\"",
            "gh pr create -t x -F /home/u/.ssh/id_rsa",
            "gh pr create -t x -F/home/u/.ssh/id_rsa",
            "gh pr create -t x -dF key",
            "gh pr create --body-file key",
            "gh pr create --body-file=key",
            "gh pr create --attach key",
            "gh pr create -R other/repo -H them:x -b y",
            "gh pr create --repo=other/repo -b y",
            "gh pr create -H other -b y",
            "gh pr create --head=other -b y",
            "gh pr create -e",
            "gh pr create --editor",
            "gh pr create --recover f",
            "gh pr create -T bug",
            "gh pr create --template=bug",
            "gh pr createx",
            "gh pr view 1 && gh pr create -F key",
            "git push origin fix-login; rm -rf ~",
        ] {
            assert!(!ok(cmd), "{cmd}");
        }
        assert!(!allows(
            &p,
            "write",
            json!({ "path": "/proj/x", "content": "" })
        ));
        // Merged with the user's own rules, a command can mix both.
        let mixed = "cargo test && git push -u origin fix-login";
        assert!(!ok(mixed));
        let user = super::Permissions::from_lists(&["bash(cargo test:*)"], &[], &[]).unwrap();
        let both = user.merged(&p);
        assert!(allows(&both, "bash", json!({ "command": mixed })));
        assert!(!allows(
            &user,
            "bash",
            json!({ "command": "gh pr create -b x" })
        ));
    }

    #[test]
    fn double_quote_escapes_are_plain_characters() {
        assert_eq!(
            split_command(r#"gh issue create -t "a \"b\" \\ \` \$HOME \$(rm x)" -b x"#),
            Some(vec![
                r#"gh issue create -t a "b" \ ` $HOME $(rm x) -b x"#.to_string()
            ])
        );
        // Any other backslash is refused.
        assert_eq!(split_command(r#"echo "a\nb""#), None);
        // An escaped backslash leaves what follows it live.
        assert_eq!(split_command(r#"echo "\\$HOME""#), None);
        assert_eq!(split_command(r#"echo "\\`id`""#), None);
    }

    #[test]
    fn local_commands_only_read() {
        let cwd = std::env::current_dir().unwrap();
        for cmd in [
            "git status --short",
            "git log --oneline -5 && git diff HEAD~1 --stat",
            "git diff 2>&1 | head -50",
            "git branch",
            "git branch --show-current",
            "gh issue view 285 --comments",
            "gh issue create --title 'Fix it' --body 'Why'",
            "gh pr list --state open",
            "ls -la src",
            "rg -n 'fn main' crates | wc -l",
            "find . -name '*.rs' -type f",
            "cat Cargo.toml",
            // The reported case.
            "which gemini antigravity agy 2>&1; ls /Applications | grep -i -E \"antigravity|gemini\"; ls ~/.gemini 2>/dev/null",
            "cargo --version",
            "node --help",
            "git push --help",
            "gh pr merge --help",
            "curl -sSL https://example.com/x.json | jq .name",
            "curl -I https://example.com > /dev/null",
            "gh api repos/o/r/pulls/3/comments",
            "git config --get remote.origin.url",
            "git ls-remote --heads origin x",
            "echo hi > /tmp/agentex-note.txt",
            "git diff > $TMPDIR/patch.diff",
            "mkdir -p /tmp/agentex-x && cp Cargo.toml /tmp/agentex-x/",
            "rm -rf /tmp/agentex-x",
            "sort < Cargo.toml",
            "cd crates && ls",
            // #308: maintenance git, compounds and loops of reads.
            "git fetch",
            "git fetch origin --prune",
            "git fetch --all -q",
            "git log -n 5; git grep foo",
            "cd /Users/x/repo && gh issue create --title 'Fix it' --body 'Why'",
            "for n in 1 2; do gh pr view $n; done",
            "for n in 1 2\ndo\n  gh pr view \"${n}\" --json title\ndone | head",
            "while true; do gh pr checks 3; sleep 5; done",
            "for a in x y; do for b in 1 2; do git log -n $b $a; done; done",
            "gh issue create --title T --body \"$(cat <<'EOF'\n## Problem\n\nIt `breaks` $HOME (see #3).\nEOF\n)\"",
            // #313: escapes in double quotes are plain characters.
            "gh issue create --title T --body \"Runs \\`git fetch && x\\` for \\$5, \\\"quoted\\\"\"",
            "gh issue create --title \"Local chat: \\\"user denied\\\" stops it\" --body 'x'",
            "gh issue create --title \"A \\\"quoted\\\" word\" --body 'x'",
            "gh issue create --title T --body \"C:\\\\dir \\$(rm x)\"",
        ] {
            assert!(local_command(cmd, &cwd), "{cmd}");
        }
        for cmd in [
            "",
            "echo x > out.txt",
            "cat a >> b",
            "git status; rm -rf src",
            "git commit -am x",
            "git checkout -- .",
            "git branch -D old",
            "git branch new",
            "git tag v1",
            "git diff --output=patch.diff",
            "git log --output out",
            "git pull",
            "git stash",
            "gh pr merge 3",
            "gh api -X POST repos/x/y/issues",
            "find . -name x -delete",
            "find . -exec rm {} ;",
            "rg --pre=./x pattern",
            "rg --pre ./x pattern",
            "cargo test",
            "cargo build",
            "sed -i s/a/b/ f",
            "cat $(echo a)",
            "ls | xargs rm",
            "touch x",
            "mkdir y",
            "echo x > /dev/nullx",
            "echo x > /tmp",
            "echo x > /tmp/../etc/x",
            "cat <<EOF",
            "./deploy.sh --help",
            "rm -rf x --help",
            "cargo clean -v --help",
            "curl -o x https://example.com",
            "curl -sSLo x https://example.com",
            "curl -X POST https://example.com",
            "curl -d a=b https://example.com",
            "curl --data-raw x https://example.com",
            "gh api -XPOST repos/x/y/issues",
            "gh api --method=DELETE repos/x/y",
            "gh api graphql -f query=x",
            "sort -o out.txt in.txt",
            "sort -ro out.txt in.txt",
            "cp /tmp/x src/x",
            "mv src/x /tmp/x",
            "rm -rf /tmp/x src",
            "echo $HOME",
            "fd -x rm",
            "git grep -O x",
            "git log; rm x",
            "git log -n 5; git grep foo; touch src/x",
            "for f in a src; do rm -rf $f; done",
            "for n in 1; do gh pr view $m; done",
            "for n in 1; do gh pr view $n",
            "gh pr view $n",
            "for n in 1; do echo; done; gh pr view $n",
            "for n; do gh pr view $n; done",
            "for n in $(ls); do gh pr view $n; done",
            "do gh pr view 1",
            "done",
            "for x in -XPOST; do gh api $x repos/a/b; done",
            "while read n; do gh pr view $n; done < /tmp/x",
            "while true; do git log > out.txt; done",
            "git fetch origin main:main",
            "git fetch origin +main",
            "git fetch --upload-pack=x origin",
            "git fetch -f",
            "git fetch -u origin",
            "git fetch --prune --tags",
            "git fetch --set-upstream origin main",
            "git pull",
            "git pull --rebase",
            "git pull --ff-only --autostash",
            "git pull --ff-only origin main:main",
            "gh issue create --body \"$(cat <<EOF\n$(rm x)\nEOF\n)\"",
            "gh issue create --body \"$(cat <<'EOF'\nx\n)\"",
            "gh issue create --body \"$(cat x)\"",
            "gh issue create --body \"a `rm x` b\"",
            "gh issue create --body \"a \\\\`rm x` b\"",
            "gh issue create --body \"a \\\\$(rm x) b\"",
            "gh issue create --body \"a \\\\$HOME b\"",
            "gh issue create --body \"line\\nline\"",
            "gh issue create --body \"a\\\nb\"",
            "gh issue create --body \"$(cat <<'EOF'\nx\nEOF\n)\"; rm y",
            "gh issue create --body $(cat <<'EOF'\nx\nEOF\n) && rm y",
        ] {
            assert!(!local_command(cmd, &cwd), "{cmd}");
        }
    }

    /// A git repository with one committed file, `a.txt`.
    fn repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentex-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "a.txt"],
            &["commit", "-q", "-m", "first"],
        ] {
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(&dir)
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        }
        dir
    }

    #[test]
    fn local_pull_needs_a_clean_checkout() {
        let dir = repo("local-pull");
        let other = repo("local-pull-other");
        let elsewhere = format!("cd {} && git pull --ff-only", other.display());
        // Untracked files don't count: git won't overwrite them.
        std::fs::write(dir.join("new.txt"), "x").unwrap();
        assert!(local_command("git pull --ff-only", &dir));
        assert!(local_command(
            "git fetch && git pull --ff-only -q origin main",
            &dir
        ));
        assert!(local_command(&elsewhere, &dir));
        std::fs::write(other.join("a.txt"), "changed").unwrap();
        assert!(!local_command(&elsewhere, &dir));
        std::fs::write(dir.join("a.txt"), "changed").unwrap();
        assert!(!local_command("git pull --ff-only", &dir));
        assert!(!local_command("cd - && git pull --ff-only", &other));
        assert!(!local_command("git pull --ff-only", &dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn local_writes_only_in_a_temp_dir_outside_the_checkout() {
        let checkout = std::env::current_dir().unwrap();
        assert!(local_tmp_file("/tmp/agentex-issue.md", &checkout));
        assert!(local_tmp_file("$TMPDIR/agentex-issue.md", &checkout));
        assert!(!local_tmp_file("src/x.rs", &checkout));
        assert!(!local_tmp_file("/tmp/../etc/x", &checkout));
        assert!(!local_tmp_file("/tmp", &checkout));
        // A checkout in a temp dir keeps its files.
        let dir = repo("local-tmp-file");
        assert!(!local_tmp_file("a.txt", &dir));
        assert!(!local_tmp_file(&dir.join("b.txt").to_string_lossy(), &dir));
        assert!(local_tmp_file("/tmp/agentex-x.md", &dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_edits_live_in_the_user_file_keyed_by_project() {
        let dir = std::env::temp_dir().join(format!("agentex-local-edits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = dir.join("user.toml");
        let project = dir.join("project");
        let other = dir.join("other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(&user, "# mine\n[permissions]\nallow = [\"read\"]\n").unwrap();
        assert!(!local_edits_allowed(&user, &project).unwrap());
        set_local_edits(&user, &project, true).unwrap();
        assert!(local_edits_allowed(&user, &project).unwrap());
        assert!(!local_edits_allowed(&user, &other).unwrap());
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(text.contains("[projects."), "{text}");
        // The rules of the file still load, and say nothing about it.
        let mut p = Permissions::default();
        p.load_file(&user).unwrap();
        assert_eq!(p.allow.len(), 1);
        assert!(!p.local_edits);
        set_local_edits(&user, &project, false).unwrap();
        assert!(!local_edits_allowed(&user, &project).unwrap());
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(
            !text.contains("local_edits") && !text.contains("projects") && text.contains("# mine"),
            "{text}"
        );
        // A project's own file can't turn it on, and still loads.
        let file = project_file(&project);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            "[permissions]\nlocal_edits = true\ndeny = [\"bash\"]\n",
        )
        .unwrap();
        let mut p = Permissions::default();
        p.load_file(&file).unwrap();
        assert!(!p.local_edits);
        assert_eq!(p.deny.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adds_lists_and_removes_saved_rules() {
        let dir = std::env::temp_dir().join(format!("agentex-saved-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "# keep me\n[permissions]\nallow = [\"read\"]\n").unwrap();
        let rule = Rule::parse("bash(rm:*)").unwrap();
        add_rules(&path, Behavior::Deny, std::slice::from_ref(&rule)).unwrap();
        add_rules(&path, Behavior::Deny, &[rule]).unwrap();
        let saved = saved_rules(&path).unwrap();
        assert_eq!(saved.allow, ["read"]);
        assert_eq!(saved.list(Behavior::Deny), ["bash(rm:*)"]);
        remove_rule(&path, Behavior::Allow, "read").unwrap();
        let saved = saved_rules(&path).unwrap();
        assert!(saved.allow.is_empty());
        assert_eq!(saved.deny, ["bash(rm:*)"]);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("# keep me")
        );
        // A missing file has no rules, and removing from it changes nothing.
        let missing = dir.join("none.toml");
        assert_eq!(saved_rules(&missing).unwrap(), Saved::default());
        remove_rule(&missing, Behavior::Ask, "x").unwrap();
        assert!(!missing.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_and_prints_rules() {
        let r = Rule::parse(" bash(git status:*) ").unwrap();
        assert_eq!(r.tool, "bash");
        assert_eq!(r.content.as_deref(), Some("git status:*"));
        assert_eq!(r.to_string(), "bash(git status:*)");
        assert_eq!(Rule::parse("edit").unwrap().content, None);
        assert_eq!(Rule::parse("edit()").unwrap().content, None);
        // Parentheses inside the content are kept.
        let r = Rule::parse("bash(echo (x))").unwrap();
        assert_eq!(r.content.as_deref(), Some("echo (x)"));
        assert!(Rule::parse("bash(git").is_err());
        assert!(Rule::parse("(x)").is_err());
    }

    #[test]
    fn prefix_glob_and_exact_content() {
        let rules = p(
            &["bash(git status:*)", "read(src/*)", "glob(*.rs)"],
            &[],
            &[],
        );
        let bash = |c: &str| allows(&rules, "bash", json!({ "command": c }));
        assert!(bash("git status"));
        assert!(bash("git status --short"));
        assert!(!bash("git statusx"));
        assert!(!bash("git push"));
        assert!(allows(&rules, "read", json!({"path": "src/a/b.rs"})));
        assert!(allows(&rules, "read", json!({"path": "/proj/src/main.rs"})));
        assert!(allows(&rules, "read", json!({"path": "./src/main.rs"})));
        assert!(!allows(
            &rules,
            "read",
            json!({"path": "/other/src/main.rs"})
        ));
        assert!(allows(&rules, "glob", json!({"pattern": "*.rs"})));
        assert!(!allows(&rules, "glob", json!({"pattern": "*.toml"})));
    }

    #[test]
    fn tool_names() {
        let rules = p(&["edit", "mcp__fs__*", "Bash(ls)"], &[], &[]);
        assert!(
            allows(&rules, "write", json!({"path": "a"})),
            "edit covers write"
        );
        assert!(allows(&rules, "mcp__fs__read_file", json!({})));
        assert!(!allows(&rules, "mcp__git__log", json!({})));
        assert!(allows(&rules, "bash", json!({"command": "ls"})));
        assert!(!allows(
            &p(&["write"], &[], &[]),
            "edit",
            json!({"path": "a"})
        ));
    }

    #[test]
    fn compound_commands() {
        let rules = p(
            &["bash(git status:*)", "bash(cargo test:*)"],
            &["bash(rm:*)"],
            &[],
        );
        let allow = |c: &str| allows(&rules, "bash", json!({ "command": c }));
        let deny = |c: &str| {
            rules.matches(
                Behavior::Deny,
                "bash",
                &json!({ "command": c }),
                Path::new("/"),
            )
        };
        assert!(allow("git status && cargo test --all"));
        assert!(allow("cargo test 2>&1 | git status"));
        assert!(!allow("git status && rm -rf /"));
        assert!(!allow("git status > out.txt"));
        assert!(!allow("git status $(rm -rf /)"));
        assert!(!allow("cargo test `whoami`"));
        assert!(allow("git status -- 'a b'"));
        assert!(deny("ls; rm -rf x"));
        assert!(deny("echo $(rm -rf x)"));
        assert!(deny("ls > y && rm x"));
        assert!(!deny("ls -la"));
        // Paths, a leading backslash, assignments and wrappers don't hide
        // the program.
        for c in [
            "/bin/rm -rf x",
            "\\rm x",
            "FOO=1 rm x",
            "command rm x",
            "sudo rm x",
            "sudo -u root /usr/bin/rm x",
            "env -i A=b nice -n 5 rm x",
            "timeout 10 rm x",
            "find . | xargs -I {} rm {}",
            "ls && FOO=1 \\rm x",
        ] {
            assert!(deny(c), "{c}");
        }
        assert!(!deny("echo rm x"));
        assert!(!deny("sudo ls"));
        assert!(!deny("FOO=rm ls"));
        // An exact rule matches the whole command, however complex.
        let exact = p(&["bash(make > log.txt)"], &[], &[]);
        assert!(allows(&exact, "bash", json!({"command": "make > log.txt"})));
    }

    #[test]
    fn paths_are_normalized_before_matching() {
        let rules = p(&["edit(src/*)"], &["read(.env)", "read(/proj/secret)"], &[]);
        let edit = |path: &str| allows(&rules, "edit", json!({ "path": path }));
        assert!(edit("src/a.rs"));
        assert!(edit("src/../src/a.rs"));
        assert!(!edit("src/../../home/u/.bashrc"));
        assert!(!edit("/proj/src/../../etc/x"));
        assert!(!edit("src/../.env"));
        let denies = |path: &str| {
            rules.matches(
                Behavior::Deny,
                "read",
                &json!({ "path": path }),
                Path::new("/proj"),
            )
        };
        assert!(denies(".env"));
        assert!(denies("sub/../.env"));
        assert!(denies("/proj/./.env"));
        assert!(denies("secret"));
        assert!(denies("./x/../secret"));
        assert!(!denies("sub/.env"));
        // A rule written with a leading `./` still matches.
        let dot = p(&["read(./docs/*)"], &[], &[]);
        assert!(allows(&dot, "read", json!({"path": "docs/a.md"})));
    }

    #[cfg(unix)]
    #[test]
    fn allow_rules_follow_symlinks() {
        let dir = std::env::temp_dir().join(format!("agentex-perm-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cwd = dir.join("proj");
        let outside = dir.join("outside");
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, cwd.join("src/out")).unwrap();
        let rules = p(&["edit(src/*)"], &[], &[]);
        let edit =
            |path: &str| rules.matches(Behavior::Allow, "edit", &json!({ "path": path }), &cwd);
        assert!(edit("src/a.rs"));
        assert!(!edit("src/out/x"));
        // A deny rule sees both the written and the real path.
        let deny = p(&[], &["edit(src/out/*)"], &[]);
        assert!(deny.matches(Behavior::Deny, "edit", &json!({"path": "src/out/x"}), &cwd));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn suggestions() {
        let s = |cmd: &str| -> Vec<String> {
            suggest("bash", &json!({ "command": cmd }), Path::new("/proj"))
                .iter()
                .map(Rule::to_string)
                .collect()
        };
        assert_eq!(s("git status --short"), ["bash(git status:*)"]);
        assert_eq!(
            s("cargo fmt && cargo test -p x"),
            ["bash(cargo fmt:*)", "bash(cargo test:*)"]
        );
        // One part without a prefix (`tail`): the whole command, exactly.
        assert_eq!(s("cargo test | tail -5"), ["bash(cargo test | tail -5)"]);
        assert_eq!(s("npm run build"), ["bash(npm run build:*)"]);
        assert_eq!(s("python3 -m pytest -x"), ["bash(python3 -m pytest:*)"]);
        assert_eq!(s("ls -la"), ["bash(ls -la)"]);
        assert_eq!(s("rm -rf target"), ["bash(rm -rf target)"]);
        assert_eq!(s("git status > x"), ["bash(git status > x)"]);
        assert_eq!(s("FOO=1 cargo build"), ["bash(FOO=1 cargo build)"]);
        let edit = suggest(
            "edit",
            &json!({"path": "/proj/src/a.rs"}),
            Path::new("/proj"),
        );
        assert_eq!(edit[0].to_string(), "edit(src/a.rs)");
        let mcp = suggest("mcp__fs__wipe", &json!({}), Path::new("/proj"));
        assert_eq!(mcp[0].to_string(), "mcp__fs__wipe");
        let web = suggest(
            "web_fetch",
            &json!({"url": "https://docs.rs/serde/latest"}),
            Path::new("/proj"),
        );
        assert_eq!(web[0].to_string(), "web_fetch(domain:docs.rs)");
        let rules = p(
            &["web_fetch(domain:docs.rs)", "web_fetch(domain:*.github.io)"],
            &[],
            &[],
        );
        assert!(allows(
            &rules,
            "web_fetch",
            json!({"url": "https://docs.rs/x"})
        ));
        assert!(allows(
            &rules,
            "web_fetch",
            json!({"url": "https://foo.github.io/"})
        ));
        assert!(!allows(
            &rules,
            "web_fetch",
            json!({"url": "https://docs.rs.evil.com/"})
        ));
    }

    #[test]
    fn saves_rules_keeping_the_file() {
        let dir = std::env::temp_dir().join(format!("agentex-perm-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &path,
            "# project\n[permissions]\n# mine\nallow = [\"edit\"]\n",
        )
        .unwrap();
        let rules = [
            Rule::parse("bash(git log:*)").unwrap(),
            Rule::parse("edit").unwrap(),
        ];
        save_rules_to(&path, &rules).unwrap();
        save_rules_to(&path, &rules).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# project") && text.contains("# mine"),
            "{text}"
        );
        let mut loaded = Permissions::default();
        loaded.load_file(&path).unwrap();
        let names: Vec<String> = loaded.allow.iter().map(Rule::to_string).collect();
        assert_eq!(names, ["edit", "bash(git log:*)"]);

        let fresh = dir.join("new").join("config.toml");
        save_rules_to(&fresh, &rules[..1]).unwrap();
        let mut loaded = Permissions::default();
        loaded.load_file(&fresh).unwrap();
        assert_eq!(loaded.allow.len(), 1);
    }
}
