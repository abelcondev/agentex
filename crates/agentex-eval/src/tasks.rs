//! The task set: a TOML file (see `evals/tasks.toml`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskFile {
    /// The commit every task starts from, unless the task names its own.
    pub commit: String,
    /// Run once per commit, untimed, before the first task on it (fills the
    /// shared cargo target dir so the first run isn't charged for it).
    #[serde(default)]
    pub warmup: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Put before every task's prompt.
    #[serde(default)]
    pub prompt_prefix: String,
    /// USD per million tokens, keyed by model id or provider name.
    #[serde(default)]
    pub prices: BTreeMap<String, Price>,
    #[serde(rename = "task", default)]
    pub tasks: Vec<Task>,
    /// Cross-session groups: several tickets run at once, one session per
    /// ticket, then merged (see [`Group`]).
    #[serde(rename = "group", default)]
    pub groups: Vec<Group>,
    /// The folder of the file: checks find helper files there.
    #[serde(skip)]
    pub dir: PathBuf,
}

fn default_timeout() -> u64 {
    900
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// Prompt tokens not read from the cache.
    pub input: f64,
    pub cache_read: f64,
    pub output: f64,
}

impl Price {
    pub fn cost(&self, input: u64, cache_read: u64, output: u64) -> f64 {
        (input as f64 * self.input
            + cache_read as f64 * self.cache_read
            + output as f64 * self.output)
            / 1_000_000.0
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    /// bug, feature, refactor, investigation, no-act, parallel...
    pub kind: String,
    pub prompt: String,
    /// Shell command run in the worktree after the agent; exit 0 = success.
    pub check: String,
    /// Shell command run in the fresh worktree before the agent; what it
    /// changes is committed, so the agent starts from a clean tree.
    #[serde(default)]
    pub setup: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Tickets worked on at the same time by separate task sessions, each in
/// its own worktree of a scratch clone, then merged in order (issue #228).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub id: String,
    /// The commit every ticket starts from; the file's `commit` when unset.
    #[serde(default)]
    pub commit: Option<String>,
    /// Put before every ticket's prompt.
    #[serde(default)]
    pub prompt_prefix: String,
    /// Run in the clone once every branch that merges cleanly is merged;
    /// exit 0 = the tickets work together.
    pub merge_check: String,
    /// A regex for added lines that show a branch wrote the helper the
    /// tickets share (duplicated work when more than one branch has it).
    #[serde(default)]
    pub duplicate_pattern: Option<String>,
    /// Deadline of each ticket's session.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(rename = "ticket", default)]
    pub tickets: Vec<Ticket>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    /// Also the ticket's branch name.
    pub id: String,
    pub prompt: String,
    /// Run in the ticket's worktree on its committed branch; exit 0 = done.
    pub check: String,
}

fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

impl TaskFile {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut file: TaskFile =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let path = path.canonicalize()?;
        file.dir = path.parent().expect("file has a folder").to_path_buf();
        let mut seen = std::collections::HashSet::new();
        for t in &file.tasks {
            if !seen.insert(&t.id) {
                bail!("task id {} appears twice", t.id);
            }
            if !plain_id(&t.id) {
                bail!("task id {:?}: use letters, digits and '-'", t.id);
            }
        }
        let mut groups = std::collections::HashSet::new();
        for g in &file.groups {
            if !groups.insert(&g.id) || !plain_id(&g.id) {
                bail!("group id {:?}: use letters, digits and '-', once", g.id);
            }
            if g.tickets.len() < 2 {
                bail!("group {}: needs two tickets or more", g.id);
            }
            let mut tickets = std::collections::HashSet::new();
            for t in &g.tickets {
                // The id is a branch name and a folder suffix.
                if !tickets.insert(&t.id) || !plain_id(&t.id) || t.id.starts_with('-') {
                    bail!(
                        "group {}: ticket id {:?}: use letters, digits and '-', once",
                        g.id,
                        t.id
                    );
                }
            }
            if let Some(p) = &g.duplicate_pattern {
                regex::Regex::new(p)
                    .with_context(|| format!("group {}: duplicate_pattern", g.id))?;
            }
        }
        Ok(file)
    }

    /// The tasks named in `only` (all when empty), in file order.
    pub fn select(&self, only: &[String]) -> Result<Vec<&Task>> {
        for id in only {
            if !self.tasks.iter().any(|t| &t.id == id) {
                bail!("no task {id}");
            }
        }
        Ok(self
            .tasks
            .iter()
            .filter(|t| only.is_empty() || only.contains(&t.id))
            .collect())
    }

    /// The groups named in `only` (all when empty), in file order.
    pub fn select_groups(&self, only: &[String]) -> Result<Vec<&Group>> {
        for id in only {
            if !self.groups.iter().any(|g| &g.id == id) {
                bail!("no group {id}");
            }
        }
        Ok(self
            .groups
            .iter()
            .filter(|g| only.is_empty() || only.contains(&g.id))
            .collect())
    }

    pub fn group_commit(&self, group: &Group) -> String {
        group.commit.clone().unwrap_or(self.commit.clone())
    }

    pub fn price(&self, model: &str, provider: &str) -> Option<Price> {
        self.prices
            .get(model)
            .or_else(|| self.prices.get(provider))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repo_task_file_parses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/tasks.toml");
        let file = TaskFile::load(&path).unwrap();
        assert!(file.tasks.len() >= 10);
        for kind in [
            "bug",
            "feature",
            "refactor",
            "investigation",
            "no-act",
            "parallel",
        ] {
            assert!(file.tasks.iter().any(|t| t.kind == kind), "no {kind} task");
        }
        assert!(file.price("deepseek-flash", "deepseek").is_some());
        for t in &file.tasks {
            let scripts = format!("{} {}", t.check, t.setup.as_deref().unwrap_or(""));
            for word in scripts.split_whitespace() {
                if let Some(rest) = word.strip_prefix("\"$EVAL_TASKS_DIR/") {
                    let rel = rest.trim_end_matches(['"', ';']);
                    assert!(file.dir.join(rel).exists(), "{}: missing {rel}", t.id);
                }
            }
        }
        assert!(!file.groups.is_empty());
        for g in &file.groups {
            let scripts = g
                .tickets
                .iter()
                .map(|t| t.check.as_str())
                .chain([g.merge_check.as_str()])
                .collect::<Vec<_>>()
                .join(" ");
            for word in scripts.split_whitespace() {
                if let Some(rest) = word.strip_prefix("\"$EVAL_TASKS_DIR/") {
                    let rel = rest.trim_end_matches(['"', ';']);
                    assert!(file.dir.join(rel).exists(), "{}: missing {rel}", g.id);
                }
            }
        }
    }

    #[test]
    fn groups_need_plain_ids_and_two_tickets() {
        let dir = std::env::temp_dir().join(format!("agentex-eval-groups-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.toml");
        let ticket = |id: &str| {
            format!("[[group.ticket]]\nid = \"{id}\"\nprompt = \"p\"\ncheck = \"true\"\n")
        };
        let head = "commit = \"abc\"\n[[group]]\nid = \"g\"\nmerge_check = \"true\"\n";
        std::fs::write(&path, format!("{head}{}{}", ticket("a"), ticket("b"))).unwrap();
        let file = TaskFile::load(&path).unwrap();
        assert_eq!(file.groups[0].tickets.len(), 2);
        assert_eq!(file.group_commit(&file.groups[0]), "abc");
        assert!(file.select_groups(&["nope".into()]).is_err());
        for bad in [
            format!("{head}{}", ticket("a")),
            format!("{head}{}{}", ticket("a"), ticket("a")),
            format!("{head}{}{}", ticket("a"), ticket("b/c")),
            format!(
                "{head}duplicate_pattern = \"(\"\n{}{}",
                ticket("a"),
                ticket("b")
            ),
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(TaskFile::load(&path).is_err());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn price_is_per_million() {
        let p = Price {
            input: 1.0,
            cache_read: 0.1,
            output: 2.0,
        };
        assert!((p.cost(1_000_000, 1_000_000, 500_000) - 2.1).abs() < 1e-9);
    }
}
