//! Skills, like ZCode's: packaged instructions in `SKILL.md` files. The system
//! prompt lists them (name and one line); the `skill` tool, or the user typing
//! `/<name>`, loads one's instructions into the turn.
//!
//! Skill roots, in priority order (the first skill of a name wins):
//! - the user's `~/.config/agentex/skills` and `~/.agents/skills`,
//! - `.agentex/skills` and `.agents/skills` in the working directory and each
//!   parent up to the git root.
//!
//! - then the enabled plugins' skills and commands, named
//!   `<plugin>:<name>` (see [`crate::plugins`]).
//!
//! A root holds a skill itself (`<root>/SKILL.md`) or one per subdirectory
//! (`<root>/<dir>/SKILL.md`). The frontmatter gives `name` and `description`
//! (and optionally `when_to_use`); a file without frontmatter is named after
//! its directory.
//!
//! A skill named [`VERIFY`] is the project's way to check a change end to
//! end (start the app, exercise the change). The listing points it out, so
//! the model loads it before calling a change finished; nothing forces it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::provider::ToolSpec;

pub const TOOL: &str = "skill";
const FILE: &str = "SKILL.md";
/// Directories never scanned for skills.
const EXCLUDED: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    "out",
    "target",
    "vendor",
    "coverage",
    ".cache",
    ".next",
    ".turbo",
    ".venv",
    "__pycache__",
];
const MAX_DESCRIPTION: usize = 1024;
/// Longest skill body loaded, in bytes; longer ones are cut.
const MAX_BYTES: usize = 100_000;
/// The session context lists descriptions while the listing fits in this.
const LISTING_BUDGET: usize = 20_000;
const LINE_CHARS: usize = 250;
const HEADER: &str = "The following skills are available for use with the skill tool:";
/// The skill that says how to check a change end to end.
pub const VERIFY: &str = "verify";
const VERIFY_NOTE: &str = "The `verify` skill is this project's way to check a change end to end. Before you call a change finished, load it if the change is one it covers.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    /// The SKILL.md file.
    pub path: PathBuf,
}

impl Skill {
    pub fn directory(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }
}

#[derive(Debug, Default)]
pub struct Catalog {
    /// Sorted by name.
    pub skills: Vec<Skill>,
    /// Skills that could not be loaded, and why.
    pub warnings: Vec<String>,
}

impl Catalog {
    /// The skill of this name (the one from the highest-priority root).
    pub fn find(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.name == name)
    }
}

/// Finds the skills for a session in `cwd`.
pub fn discover(cwd: &Path) -> Catalog {
    match dirs::home_dir() {
        Some(home) => discover_in(cwd, &home, &crate::config::config_dir()),
        None => discover_in(cwd, Path::new("/nonexistent"), Path::new("/nonexistent")),
    }
}

fn roots(cwd: &Path, home: &Path, config_dir: &Path) -> Vec<PathBuf> {
    let mut roots = vec![
        config_dir.join("skills"),
        home.join(".agents").join("skills"),
    ];
    // The working directory and its parents up to the git root (just the
    // working directory outside a repository).
    let mut dirs = Vec::new();
    let git_root = cwd.ancestors().find(|d| d.join(".git").exists());
    match git_root {
        None => dirs.push(cwd),
        Some(top) => {
            for d in cwd.ancestors() {
                dirs.push(d);
                if d == top {
                    break;
                }
            }
        }
    }
    for d in dirs {
        roots.push(d.join(".agentex").join("skills"));
        roots.push(d.join(".agents").join("skills"));
    }
    roots
}

pub(crate) fn discover_in(cwd: &Path, home: &Path, config_dir: &Path) -> Catalog {
    let mut catalog = Catalog::default();
    let mut seen = HashSet::new();
    for root in roots(cwd, home, config_dir) {
        for file in skill_files(&root) {
            if !seen.insert(file.clone()) {
                continue;
            }
            match parse(&file) {
                Ok(skill) => catalog.skills.push(skill),
                Err(e) => catalog.warnings.push(format!("{}: {e:#}", file.display())),
            }
        }
    }
    for plugin in crate::plugins::discover_in(config_dir).enabled() {
        for root in plugin.skill_roots() {
            for file in skill_files(&root) {
                if !seen.insert(file.clone()) {
                    continue;
                }
                match parse(&file) {
                    Ok(mut skill) => {
                        skill.name = format!("{}:{}", plugin.name, skill.name);
                        catalog.skills.push(skill);
                    }
                    Err(e) => catalog.warnings.push(format!("{}: {e:#}", file.display())),
                }
            }
        }
        for root in plugin.command_roots() {
            for file in crate::plugins::md_files(&root) {
                if !seen.insert(file.clone()) {
                    continue;
                }
                match parse_command(&file, &plugin.name) {
                    Ok(skill) => catalog.skills.push(skill),
                    Err(e) => catalog.warnings.push(format!("{}: {e:#}", file.display())),
                }
            }
        }
    }
    // Stable: among skills of the same name, the higher-priority root stays first.
    catalog.skills.sort_by(|a, b| a.name.cmp(&b.name));
    catalog
}

fn walk(name: &str) -> bool {
    if EXCLUDED.contains(&name) {
        return false;
    }
    !name.starts_with('.') || name == ".system"
}

/// `<root>/SKILL.md` and `<root>/<dir>/SKILL.md` (symlinks followed).
pub(crate) fn skill_files(root: &Path) -> Vec<PathBuf> {
    if !root.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    if root.join(FILE).is_file() {
        files.push(root.join(FILE));
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return files;
    };
    let mut children: Vec<_> = entries
        .flatten()
        .filter(|e| e.path().is_dir() && walk(&e.file_name().to_string_lossy()))
        .map(|e| e.path().join(FILE))
        .filter(|f| f.is_file())
        .collect();
    children.sort();
    files.extend(children);
    files
}

fn parse(file: &Path) -> Result<Skill> {
    let text = std::fs::read_to_string(file)?;
    let front = frontmatter(&text);
    let values = front.as_deref().map(fields).unwrap_or_default();
    let get = |key: &str| {
        values
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| scalar(v))
    };
    let name = match (get("name"), &front) {
        (Some(n), _) => n,
        (None, None) => file
            .parent()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| anyhow!("skill has no name"))?,
        (None, Some(_)) => bail!("skill frontmatter must include a name"),
    };
    let description = match get("description") {
        Some(d) => d,
        None if front.is_some() => bail!("skill frontmatter must include a description"),
        None => String::new(),
    };
    if description.chars().count() > MAX_DESCRIPTION {
        bail!("skill description of {name} is too long (max {MAX_DESCRIPTION} chars)");
    }
    Ok(Skill {
        name,
        description,
        when_to_use: get("when_to_use"),
        path: file.to_path_buf(),
    })
}

/// A plugin's slash command (`commands/<name>.md`), loaded like a skill:
/// its description comes from the frontmatter or the first line of text,
/// as in ZCode's custom commands.
fn parse_command(file: &Path, plugin: &str) -> Result<Skill> {
    let text = std::fs::read_to_string(file)?;
    let stem = file
        .file_stem()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if stem.is_empty() || stem.contains(char::is_whitespace) {
        bail!("invalid command name `{stem}`");
    }
    let front = frontmatter(&text);
    let values = front.as_deref().map(fields).unwrap_or_default();
    let description = values
        .iter()
        .find(|(k, _)| k == "description")
        .and_then(|(_, v)| scalar(v))
        .or_else(|| {
            body(&text)
                .lines()
                .map(|l| {
                    l.trim_start_matches('#')
                        .trim_start_matches(['-', '*'])
                        .trim()
                })
                .find(|l| !l.is_empty())
                .map(str::to_string)
        })
        .ok_or_else(|| anyhow!("a command needs a description or some text"))?;
    Ok(Skill {
        name: format!("{plugin}:{stem}"),
        description: description.chars().take(MAX_DESCRIPTION).collect(),
        when_to_use: None,
        path: file.to_path_buf(),
    })
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// The lines between the opening and closing `---`, if any.
pub(crate) fn frontmatter(text: &str) -> Option<String> {
    let mut lines = strip_bom(text).lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut out = Vec::new();
    for line in lines {
        if line.trim() == "---" {
            return Some(out.join("\n"));
        }
        out.push(line);
    }
    None
}

/// The text after the frontmatter (all of it when there is none).
pub(crate) fn body(text: &str) -> &str {
    let t = strip_bom(text);
    if !t.starts_with("---") || frontmatter(t).is_none() {
        return text;
    }
    let mut rest = t;
    // Skip the opening line, then up to and including the closing one.
    let mut first = true;
    while let Some(i) = rest.find('\n') {
        let line = &rest[..i];
        rest = &rest[i + 1..];
        if !first && line.trim() == "---" {
            return rest;
        }
        first = false;
    }
    ""
}

/// Flat `key: value` pairs, with `|` and `>` block scalars.
pub(crate) fn fields(front: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = front.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.trim().is_empty()
            || line.trim().starts_with('#')
            || line.starts_with(char::is_whitespace)
        {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim().to_string(), value.trim());
        let style = match value {
            "|" | "|-" | "|+" => Some(false),
            ">" | ">-" | ">+" => Some(true),
            _ => None,
        };
        let Some(folded) = style else {
            out.push((key, value.to_string()));
            continue;
        };
        let start = i;
        while i < lines.len()
            && (lines[i].trim().is_empty() || lines[i].starts_with(char::is_whitespace))
        {
            i += 1;
        }
        let block = &lines[start..i];
        let indent = block
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.len() - l.trim_start().len())
            .min()
            .unwrap_or(0);
        let block: Vec<&str> = block
            .iter()
            .map(|l| {
                if l.trim().is_empty() {
                    ""
                } else {
                    // `indent` counts bytes; a line indented with wider
                    // Unicode whitespace (NBSP, U+3000) has no boundary there.
                    l.get(indent..).unwrap_or_else(|| l.trim_start())
                }
            })
            .collect();
        let value = if folded {
            block
                .split(|l| l.is_empty())
                .filter(|p| !p.is_empty())
                .map(|p| p.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            block.join("\n").trim().to_string()
        };
        out.push((key, value));
    }
    out
}

/// A trimmed value without surrounding quotes; `None` when empty.
pub(crate) fn scalar(v: &str) -> Option<String> {
    let t = v.trim();
    let t = if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].trim()
    } else {
        t
    };
    (!t.is_empty()).then(|| t.to_string())
}

fn line(skill: &Skill) -> String {
    let text = match &skill.when_to_use {
        Some(w) => format!("{} - {w}", skill.description),
        None => skill.description.clone(),
    };
    let text = if text.chars().count() > LINE_CHARS {
        format!(
            "{}...",
            text.chars().take(LINE_CHARS - 1).collect::<String>()
        )
    } else {
        text
    };
    format!("- {}: {text} (file: {})", skill.name, skill.path.display())
}

/// The skills listing for the session context; `None` without skills.
pub fn listing(catalog: &Catalog) -> Option<String> {
    let mut skills: Vec<&Skill> = Vec::new();
    for s in &catalog.skills {
        // Shadowed duplicates can't be loaded by name.
        if !skills.iter().any(|k| k.name == s.name) {
            skills.push(s);
        }
    }
    if skills.is_empty() {
        return None;
    }
    let note = if skills.iter().any(|s| s.name == VERIFY) {
        format!("\n\n{VERIFY_NOTE}")
    } else {
        String::new()
    };
    let full: Vec<String> = skills.iter().map(|s| line(s)).collect();
    let text = format!("{HEADER}\n\n{}{note}", full.join("\n"));
    if text.len() <= LISTING_BUDGET {
        return Some(text);
    }
    let short: Vec<String> = skills
        .iter()
        .map(|s| format!("- {} (file: {})", s.name, s.path.display()))
        .collect();
    Some(format!("{HEADER}\n\n{}{note}", short.join("\n")))
}

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.into(),
        description: "\
Invoke a skill.

A skill is a packaged set of instructions the user or project has set up for a particular kind of task (deploy steps, a review checklist, a repo-specific workflow). Available skills are listed in the context at the start of the conversation with one-line descriptions. When the task at hand is one a listed skill covers, call this tool first: the skill's instructions load into the turn for you to follow in place of your default approach. Users may also ask for one by name (`/<name>`, or \"slash command\"); that's a request to invoke it.

- `skill`: exact name from the listing, no leading slash.
- `args`: optional arguments to pass through.

Only names from the listing (or that the user typed explicitly) are valid. Built-in commands (`/clear`, `/compact`, ...) aren't skills. If a `<command-name>` block is already present this turn, the skill is loaded: follow it directly rather than calling again."
            .into(),
        schema: json!({
            "type": "object",
            "properties": {
                "skill": { "type": "string", "description": "The skill name, e.g. \"deploy\"." },
                "args": { "type": "string", "description": "Optional arguments for the skill." }
            },
            "required": ["skill"],
            "additionalProperties": false
        }),
    }
}

/// Runs the skill tool: the named skill's instructions.
pub fn run(input: &Value, cwd: &Path) -> Result<String> {
    let name = input["skill"]
        .as_str()
        .ok_or_else(|| anyhow!("missing or invalid string argument 'skill'"))?
        .trim();
    let name = name.strip_prefix('/').unwrap_or(name);
    if name.is_empty() {
        bail!("Invalid skill format: {name}");
    }
    let catalog = discover(cwd);
    let skill = catalog.find(name).ok_or_else(|| unknown(name, &catalog))?;
    let mut text = content(skill)?;
    if let Some(args) = input["args"].as_str().filter(|a| !a.trim().is_empty()) {
        text.push_str(&format!("\n\nARGUMENTS: {args}"));
    }
    Ok(text)
}

fn unknown(name: &str, catalog: &Catalog) -> anyhow::Error {
    let best = catalog
        .skills
        .iter()
        .map(|s| s.name.as_str())
        .filter(|n| n.chars().count().abs_diff(name.chars().count()) <= 2)
        .map(|n| (distance(name, n), n))
        .filter(|(d, _)| *d <= 2)
        .min();
    match best {
        Some((_, n)) => anyhow!("Unknown skill: {name}. Did you mean {n}?"),
        None => anyhow!("Unknown skill: {name}"),
    }
}

/// Levenshtein distance.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The skill's instructions, as the tool returns them.
pub fn content(skill: &Skill) -> Result<String> {
    let bytes = std::fs::read(&skill.path)?;
    let truncated = bytes.len() > MAX_BYTES;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BYTES)]).into_owned();
    let dir = skill.directory().display().to_string();
    let body = body(&text)
        .trim()
        .replace("${AGENTEX_SKILL_DIR}", &dir)
        .replace("${ZCODE_SKILL_DIR}", &dir)
        .replace("${CLAUDE_SKILL_DIR}", &dir);
    let mut parts = vec![
        format!("<skill_content name=\"{}\">", skill.name),
        format!("# Skill: {}", skill.name),
        String::new(),
        body,
        String::new(),
        format!("Base directory for this skill: {dir}"),
        "Relative paths in this skill are relative to this base directory.".into(),
    ];
    if truncated {
        parts.push("[Skill content truncated]".into());
    }
    parts.push("</skill_content>".into());
    Ok(parts.join("\n"))
}

/// For a prompt `/skill <name> [task]`: the text that makes the model load
/// that skill with the skill tool before the task, like ZCode's
/// `buildManualSkillPrompt`. The name is not checked: the tool says when
/// there is no such skill. Other prompts (and `/skill` alone) give `None`.
pub fn manual(prompt: &str) -> Option<String> {
    let rest = prompt.trim().strip_prefix("/skill")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim();
    let (name, task) = match rest.split_once(char::is_whitespace) {
        Some((n, t)) => (n, t.trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    let request = if task.is_empty() {
        "No additional user request was provided. Load the skill and respond according to its instructions.".to_string()
    } else {
        format!("User request:\n{task}")
    };
    Some(
        [
            format!("Use the skill named `{name}` for this turn."),
            format!("First call the `{TOOL}` tool with name `{name}` before doing the task."),
            "After the skill content is loaded, follow its instructions and continue.".into(),
            String::new(),
            request,
        ]
        .join("\n"),
    )
}

/// For a prompt `/<name> [args]` naming a skill: the skill's name and the
/// text that loads it into the turn. Other prompts give `None`.
pub fn command(prompt: &str, cwd: &Path) -> Option<(String, Result<String>)> {
    let rest = prompt.trim().strip_prefix('/')?;
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    let catalog = discover(cwd);
    let skill = catalog.find(name)?;
    let text = content(skill).map(|c| {
        let mut out = format!("<command-name>/{name}</command-name>\n");
        if !args.is_empty() {
            out.push_str(&format!("<command-args>{args}</command-args>\n"));
        }
        out.push_str(&c);
        out
    });
    Some((skill.name.clone(), text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("agentex-skills-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn block_scalar_with_unicode_indent_does_not_panic() {
        let f = fields("description: |\n a\n\u{a0}b\n");
        assert_eq!(f[0].0, "description");
        assert_eq!(f[0].1, "a\nb");
    }

    #[test]
    fn discovers_user_and_project_skills_up_to_git_root() {
        let t = tmp("discover");
        let home = t.join("home");
        let cfg = home.join(".config/agentex");
        let repo = t.join("repo");
        let cwd = repo.join("sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        write(
            &cfg.join("skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Ship it\n---\nUser deploy",
        );
        write(
            &repo.join(".agents/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Project deploy\n---\nProject deploy",
        );
        write(
            &cwd.join(".agentex/skills/review/SKILL.md"),
            "---\nname: review\ndescription: >\n  Review the\n  diff\nwhen_to_use: \"before a PR\"\n---\nBody",
        );
        // No frontmatter: named after the directory.
        write(&home.join(".agents/skills/plain/SKILL.md"), "Just do it");
        // Excluded and hidden directories are not scanned.
        write(&home.join(".agents/skills/node_modules/SKILL.md"), "x");
        write(&home.join(".agents/skills/.hidden/SKILL.md"), "x");
        // Above the git root: ignored.
        write(&t.join(".agents/skills/outside/SKILL.md"), "x");
        // Broken: missing description.
        write(
            &repo.join(".agentex/skills/bad/SKILL.md"),
            "---\nname: bad\n---\n",
        );

        let c = discover_in(&cwd, &home, &cfg);
        let names: Vec<_> = c.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["deploy", "deploy", "plain", "review"]);
        assert_eq!(c.find("deploy").unwrap().description, "Ship it");
        let review = c.find("review").unwrap();
        assert_eq!(review.description, "Review the diff");
        assert_eq!(review.when_to_use.as_deref(), Some("before a PR"));
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings[0].contains("description"));

        let list = listing(&c).unwrap();
        assert!(list.starts_with(HEADER));
        assert_eq!(list.matches("- deploy:").count(), 1);
        assert!(list.contains("- review: Review the diff - before a PR (file: "));

        let text = content(c.find("plain").unwrap()).unwrap();
        assert!(text.starts_with("<skill_content name=\"plain\">\n# Skill: plain\n\nJust do it\n"));
        assert!(text.ends_with("</skill_content>"));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn a_verify_skill_is_pointed_out() {
        let skill = |name: &str| Skill {
            name: name.into(),
            description: "d".into(),
            when_to_use: None,
            path: PathBuf::from(format!("/p/{name}/SKILL.md")),
        };
        let mut c = Catalog {
            skills: vec![skill("deploy")],
            ..Catalog::default()
        };
        assert!(!listing(&c).unwrap().contains(VERIFY_NOTE));
        c.skills.push(skill(VERIFY));
        let list = listing(&c).unwrap();
        assert!(list.contains("- verify: d (file: /p/verify/SKILL.md)"));
        assert!(list.ends_with(VERIFY_NOTE));
    }

    #[test]
    fn content_strips_frontmatter_and_expands_dir() {
        let t = tmp("content");
        let f = t.join("s/SKILL.md");
        write(
            &f,
            "---\nname: s\ndescription: d\n---\nRun ${AGENTEX_SKILL_DIR}/x.sh\n",
        );
        let skill = parse(&f).unwrap();
        let text = content(&skill).unwrap();
        assert!(text.contains(&format!("Run {}/x.sh", t.join("s").display())));
        assert!(!text.contains("description: d"));
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn manual_prompt_forces_the_skill_tool() {
        assert_eq!(manual("/skill"), None);
        assert_eq!(manual("/skill   "), None);
        assert_eq!(manual("/skills x"), None);
        assert_eq!(manual("deploy"), None);
        let text = manual("/skill deploy").unwrap();
        assert!(text.starts_with("Use the skill named `deploy` for this turn.\nFirst call the `skill` tool with name `deploy`"));
        assert!(text.ends_with("\n\nNo additional user request was provided. Load the skill and respond according to its instructions."));
        let text = manual(" /skill  deploy   to staging now ").unwrap();
        assert!(
            text.ends_with("\n\nUser request:\nto staging now"),
            "{text}"
        );
    }

    #[test]
    fn suggests_close_names() {
        let c = Catalog {
            skills: vec![Skill {
                name: "deploy".into(),
                description: String::new(),
                when_to_use: None,
                path: PathBuf::from("/x/SKILL.md"),
            }],
            warnings: Vec::new(),
        };
        assert_eq!(
            unknown("deplyo", &c).to_string(),
            "Unknown skill: deplyo. Did you mean deploy?"
        );
        assert_eq!(unknown("lint", &c).to_string(), "Unknown skill: lint");
    }
}
