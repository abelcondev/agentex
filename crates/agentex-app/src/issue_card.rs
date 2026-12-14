//! The cards for the issues a chat filed: when a `gh issue create` call's
//! output has the new issue's link, the conversation shows the issue with a
//! "Work on it in a worktree" button, one card per issue when a command
//! files several. The button makes a task worktree on a
//! branch named after the issue and starts its agent with the issue as the
//! first prompt; when the project already has a worktree for the issue, it
//! opens that one instead. The card is read from the saved tool call, so it
//! is back when the session is reopened.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::*;
use crate::icons::Lucide;
use crate::transcript::Item;

/// An issue a `gh issue create` call filed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FiledIssue {
    pub(crate) url: String,
    pub(crate) number: u64,
    /// From the call's `--title`; `None` when it isn't a plain word.
    pub(crate) title: Option<String>,
}

/// The issues a tool call filed, in order: a `bash` call (agentex's, or
/// Claude Code's Bash) running `gh issue create`, once or more, that
/// succeeded with the issues' links in its output.
pub(crate) fn filed_by(item: &Item) -> Vec<FiledIssue> {
    match item {
        Item::Tool {
            name,
            summary,
            output: Some((output, false)),
            ..
        } if name == "bash" => filed_issues(summary, output),
        _ => Vec::new(),
    }
}

/// The issues `command` filed, from its `output`: one per `gh issue create`
/// whose link is there. The links are the last ones in the output (an
/// earlier one may be an issue the body mentions). Each gets its call's
/// `--title` only when every call printed a link: with fewer links, which
/// call failed can't be told, so the titles are left to `gh issue view`.
pub(crate) fn filed_issues(command: &str, output: &str) -> Vec<FiledIssue> {
    let titles = create_titles(command);
    let links = issue_urls(output);
    let links = &links[links.len().saturating_sub(titles.len())..];
    let paired = links.len() == titles.len();
    links
        .iter()
        .zip(titles)
        .map(|((url, number), title)| FiledIssue {
            url: url.clone(),
            number: *number,
            title: title.filter(|_| paired),
        })
        .collect()
}

/// The `--title` of each `gh issue create` in `command` (also with flags
/// before `issue`, such as `gh -R owner/repo issue create`), in order.
fn create_titles(command: &str) -> Vec<Option<String>> {
    let words = shell_words(command);
    let starts: Vec<usize> = (0..words.len())
        .filter(|&i| {
            words[i] == "gh"
                && words[i + 1..]
                    .windows(2)
                    .take(4)
                    .any(|pair| pair == ["issue", "create"])
        })
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(k, &start)| {
            let end = starts.get(k + 1).copied().unwrap_or(words.len());
            title_in(&words[start..end])
        })
        .collect()
}

/// Every GitHub issue link in `output`
/// (`https://<host>/<owner>/<repo>/issues/<n>`, as `gh issue create` prints
/// it), with its number, in order and each once.
pub(crate) fn issue_urls(output: &str) -> Vec<(String, u64)> {
    let mut links: Vec<(String, u64)> = Vec::new();
    let found = output
        .split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | '"' | '\''))
        .filter_map(|token| {
            let token = token.trim_end_matches(['.', ',', ';', ':']);
            let rest = token.strip_prefix("https://")?;
            let parts: Vec<&str> = rest.split('/').collect();
            match parts[..] {
                [host, owner, repo, "issues", n]
                    if !host.is_empty() && !owner.is_empty() && !repo.is_empty() =>
                {
                    let number = n.parse().ok().filter(|n| *n > 0)?;
                    Some((token.to_string(), number))
                }
                _ => None,
            }
        });
    for link in found {
        if !links.contains(&link) {
            links.push(link);
        }
    }
    links
}

/// The first `--title`/`-t` in the words of a `gh issue create` command,
/// unquoted; `None` when missing or not plain text (a substitution, a
/// variable).
fn title_in(words: &[String]) -> Option<String> {
    let mut rest = words.iter();
    while let Some(word) = rest.next() {
        let value = match word.as_str() {
            "--title" | "-t" => rest.next().cloned(),
            w => w.strip_prefix("--title=").map(str::to_string),
        };
        if let Some(title) = value {
            let title = title.trim();
            let plain = !title.is_empty() && !title.contains("$(") && !title.contains('`');
            return plain.then(|| title.to_string());
        }
    }
    None
}

/// A shell command's words, with quotes removed: enough for reading an
/// argument back, not for running anything.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for ch in chars.by_ref() {
                    if ch == '\'' {
                        break;
                    }
                    word.push(ch);
                }
            }
            '"' => {
                in_word = true;
                while let Some(ch) = chars.next() {
                    match ch {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some(e @ ('"' | '\\' | '$' | '`')) => word.push(e),
                            Some(e) => {
                                word.push('\\');
                                word.push(e);
                            }
                            None => {}
                        },
                        ch => word.push(ch),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(ch) = chars.next() {
                    word.push(ch);
                }
            }
            c if c.is_whitespace() || matches!(c, ';' | '|' | '&') => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// The branch an issue's worktree gets: its title's slug, then its number
/// (`fix-the-login-bug-287`), which the sidebar reads back as the issue.
pub(crate) fn issue_branch(number: u64, title: &str) -> String {
    let name = if title.split_whitespace().next().is_some() {
        agentex_core::worktree::slug(title)
    } else {
        "issue".into()
    };
    format!("{name}-{number}")
}

/// Whether a worktree's agent (its session `title` and `branch`) is for
/// issue `number`: the issue the sidebar shows for it.
fn names_issue(title: &str, branch: &str, number: u64) -> bool {
    sidebar::issue_number(title, branch) == Some(number)
}

/// The first of `rows` (session id, title, branch) whose worktree is for
/// issue `number`.
pub(crate) fn worktree_for<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
    number: u64,
) -> Option<&'a str> {
    rows.into_iter()
        .find(|(_, title, branch)| names_issue(title, branch, number))
        .map(|(id, ..)| id)
}

/// The icon, label and tooltip of the button that works on an issue in a
/// worktree: opening the issue's `existing` one, or making one.
pub(crate) fn work_button(existing: bool) -> (Lucide, &'static str, &'static str) {
    if existing {
        (
            Lucide::FolderGit,
            "Open its worktree",
            "This issue already has a worktree: open its chat",
        )
    } else {
        (
            Lucide::GitBranch,
            "Work on it in a worktree",
            "A new worktree and branch for this issue, with the issue as its first prompt",
        )
    }
}

/// What `gh issue view --json title,body,comments` answers.
#[derive(Deserialize)]
struct Viewed {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    comments: Vec<serde_json::Value>,
}

impl AgentexApp {
    /// The project the open chat belongs to: its main checkout, and that
    /// checkout's identity.
    pub(crate) fn chat_project(&self) -> (PathBuf, PathBuf) {
        match self.worktrees.info(&self.cwd) {
            Some(f) => (f.project_cwd.clone(), f.project_key.clone()),
            None => (self.cwd.clone(), crate::worktree::path_key(&self.cwd)),
        }
    }

    /// The agent of the project's worktree for issue `number`, if it has
    /// one still on disk.
    pub(crate) fn issue_worktree(&self, project_key: &Path, number: u64) -> Option<String> {
        self.with_all_sections(false, |s| {
            let rows = s
                .worktrees
                .iter()
                .filter(|g| g.key == project_key)
                .flat_map(|g| &g.rows)
                .filter(|r| !r.placeholder)
                .filter_map(|r| {
                    let linked = self.worktrees.info(&r.meta.cwd)?.linked.as_ref()?;
                    linked.exists.then_some((
                        r.meta.id.as_str(),
                        r.meta.title.as_str(),
                        linked.branch.as_str(),
                    ))
                });
            worktree_for(rows, number).map(str::to_string)
        })
    }

    /// Opens the chat of the project's worktree for issue `number`, if it
    /// has one; whether it did.
    pub(crate) fn open_issue_worktree(&mut self, number: u64, cx: &mut Context<Self>) -> bool {
        let (_, key) = self.chat_project();
        match self.issue_worktree(&key, number) {
            Some(id) => {
                self.open_from_list(&id, cx);
                true
            }
            None => false,
        }
    }

    /// Makes a task worktree in `project` on issue `number`'s branch (named
    /// after its `title`) and starts its agent with `prompt`; opens the
    /// issue's worktree instead when one was made meanwhile.
    pub(crate) fn make_issue_worktree(
        &mut self,
        project: PathBuf,
        number: u64,
        title: &str,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_issue_worktree(number, cx) {
            return;
        }
        self.new_worktree_task(Some(project), window, cx);
        if let Some(draft) = self.worktree_draft_mut() {
            draft.issue = Some((issue_branch(number, title), prompt.clone()));
        }
        self.create_task_worktree(prompt, window, cx);
    }

    /// "Work on it in a worktree": opens the issue's worktree, or makes one
    /// with the issue as its first prompt.
    fn work_on_filed_issue(
        &mut self,
        issue: FiledIssue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_issue_worktree(issue.number, cx) {
            return;
        }
        let (project, _) = self.chat_project();
        if self.issue_starting.is_some() {
            return;
        }
        self.issue_starting = Some(issue.url.clone());
        cx.notify();
        let args: Vec<String> = [
            "issue",
            "view",
            issue.url.as_str(),
            "--json",
            "title,body,comments",
        ]
        .map(String::from)
        .to_vec();
        let dir = project.clone();
        let viewed = cx.background_executor().spawn(async move {
            issues::gh(&dir, &args).and_then(|out| {
                serde_json::from_slice::<Viewed>(&out)
                    .map_err(|e| format!("Could not read gh's answer: {e}"))
            })
        });
        let session = self.session_id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let viewed = viewed.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.issue_starting = None;
                cx.notify();
                // Gone to another chat meanwhile: don't pull the user away.
                if this.session_id != session {
                    return;
                }
                // Without gh's answer, the agent reads the issue itself.
                let (title, body, comments) = match viewed {
                    Ok(v) if !v.title.trim().is_empty() => {
                        (v.title, Some(v.body), v.comments.len())
                    }
                    _ => (issue.title.clone().unwrap_or_default(), None, 0),
                };
                let prompt = issues::work_prompt(
                    issue.number,
                    title.trim(),
                    body.as_deref().map(str::trim),
                    comments,
                );
                this.make_issue_worktree(project, issue.number, &title, prompt, window, cx);
            });
        })
        .detach();
    }

    /// The card for the `k`th issue item `ix` filed.
    pub(crate) fn render_issue_card(
        &self,
        ix: usize,
        k: usize,
        issue: FiledIssue,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = style::palette(cx);
        let (_, key) = self.chat_project();
        let existing = self.issue_worktree(&key, issue.number).is_some();
        let starting = self.issue_starting.as_deref() == Some(issue.url.as_str());
        let url = issue.url.clone();
        let title = issue.title.clone().unwrap_or_else(|| {
            // "owner/repo" when the title can't be read back from the call.
            url.split('/').skip(3).take(2).collect::<Vec<_>>().join("/")
        });
        let (icon, label, tooltip) = work_button(existing);
        v_flex()
            .id(ElementId::NamedInteger(
                format!("issue-card-{ix}").into(),
                k as u64,
            ))
            .w_full()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(p.faint)
                    .child(Icon::new(Lucide::CircleDot).xsmall().text_color(p.success))
                    .child("Issue created"),
            )
            .child(
                h_flex()
                    .id(("issue-card-title", ix))
                    .gap_2()
                    .min_w_0()
                    .text_sm()
                    .cursor_pointer()
                    .hover(|d| d.underline())
                    .tooltip(|window, cx| Tooltip::new("Open on GitHub").build(window, cx))
                    .on_click(move |_, _, cx| cx.open_url(&url))
                    .child(
                        div()
                            .flex_none()
                            .text_color(p.muted)
                            .child(format!("#{}", issue.number)),
                    )
                    .child(div().min_w_0().truncate().child(title)),
            )
            .child(
                h_flex().child(
                    Button::new(("issue-card-work", ix))
                        .outline()
                        .small()
                        .icon(icon)
                        .label(label)
                        .tooltip(tooltip)
                        .loading(starting)
                        .disabled(starting)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.work_on_filed_issue(issue.clone(), window, cx)
                        })),
                ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{create_titles, filed_issues, issue_branch, issue_urls, worktree_for};
    use crate::sidebar;

    const OUT: &str = "\nCreating issue in abelcondev/agentex\n\nhttps://github.com/abelcondev/agentex/issues/287\n";

    /// The title of a command's only `gh issue create`.
    fn title_arg(command: &str) -> Option<String> {
        create_titles(command).into_iter().next().flatten()
    }

    #[test]
    fn the_issue_links_and_numbers_come_from_the_output() {
        assert_eq!(
            issue_urls(OUT),
            [(
                "https://github.com/abelcondev/agentex/issues/287".to_string(),
                287
            )]
        );
        // Trailing punctuation is not part of a link; each link once.
        assert_eq!(
            issue_urls(
                "see https://github.com/o/r/issues/1, made https://ghe.example.com/o/r/issues/42. \
                 https://github.com/o/r/issues/1"
            )
            .iter()
            .map(|(_, n)| *n)
            .collect::<Vec<_>>(),
            [1, 42]
        );
        assert!(issue_urls("https://github.com/o/r/pull/12").is_empty());
        assert!(issue_urls("https://github.com/o/r/issues/new").is_empty());
        assert!(issue_urls("nothing here").is_empty());
    }

    #[test]
    fn only_gh_issue_create_files_an_issue() {
        let filed = filed_issues("gh issue create --title 'Fix it' --body 'Why'", OUT);
        assert_eq!(filed.len(), 1);
        assert_eq!(filed[0].number, 287);
        assert_eq!(filed[0].title.as_deref(), Some("Fix it"));
        assert_eq!(
            filed_issues("gh -R o/r issue create -t x -b y", OUT).len(),
            1
        );
        assert_eq!(
            filed_issues("cd repo && gh issue create -t x -b y", OUT).len(),
            1
        );
        assert!(filed_issues("gh issue view 287", OUT).is_empty());
        assert!(filed_issues("echo gh issue list", OUT).is_empty());
        assert!(filed_issues("echo 'gh issue create'", OUT).is_empty());
        assert!(filed_issues("gh issue create -t x", "could not create").is_empty());
        // The new issue's link is the last one: the body may mention others.
        let filed = filed_issues(
            "gh issue create -t x",
            "see https://github.com/o/r/issues/1\nhttps://github.com/o/r/issues/42\n",
        );
        assert_eq!(filed.iter().map(|i| i.number).collect::<Vec<_>>(), [42]);
    }

    #[test]
    fn one_command_files_several_issues() {
        let command = "gh issue create --title \"First\" --body \"$(cat <<'EOF'\nSee #1\nEOF\n)\" && \
                       gh issue create -t 'Second: two' -b y && \
                       gh -R abelcondev/agentex issue create --title=Third --body z";
        let output = "https://github.com/abelcondev/agentex/issues/297\n\
                      https://github.com/abelcondev/agentex/issues/298\n\
                      https://github.com/abelcondev/agentex/issues/299\n";
        let filed = filed_issues(command, output);
        assert_eq!(
            filed
                .iter()
                .map(|i| (i.number, i.title.as_deref()))
                .collect::<Vec<_>>(),
            [
                (297, Some("First")),
                (298, Some("Second: two")),
                (299, Some("Third"))
            ]
        );
        assert_eq!(
            filed[2].url,
            "https://github.com/abelcondev/agentex/issues/299"
        );
        // A call failed: which one can't be told, so no title is guessed.
        let filed = filed_issues(
            command,
            "https://github.com/abelcondev/agentex/issues/297\n",
        );
        assert_eq!(
            filed
                .iter()
                .map(|i| (i.number, i.title.as_deref()))
                .collect::<Vec<_>>(),
            [(297, None)]
        );
        let filed = filed_issues(
            "gh issue create -t A -b x; gh issue create -t B -b y",
            "could not create\nhttps://github.com/o/r/issues/42\n",
        );
        assert_eq!(
            filed
                .iter()
                .map(|i| (i.number, i.title.as_deref()))
                .collect::<Vec<_>>(),
            [(42, None)]
        );
    }

    #[test]
    fn the_title_is_read_from_the_command() {
        assert_eq!(
            title_arg(r#"gh issue create --title "Don't \"crash\" on delete" --body x"#).as_deref(),
            Some(r#"Don't "crash" on delete"#)
        );
        assert_eq!(
            title_arg("gh issue create -t 'Sidebar: Worktrees' -b y").as_deref(),
            Some("Sidebar: Worktrees")
        );
        assert_eq!(
            title_arg("gh issue create --title=Plain --body y").as_deref(),
            Some("Plain")
        );
        // A heredoc body after the title does not get in the way.
        let heredoc = "gh issue create --title \"Fix it\" --body \"$(cat <<'EOF'\nWhy\nEOF\n)\"";
        assert_eq!(title_arg(heredoc).as_deref(), Some("Fix it"));
        assert_eq!(title_arg("gh issue create --title \"$(cat t)\""), None);
        assert_eq!(title_arg("gh issue create --body x"), None);
    }

    #[test]
    fn the_branch_is_named_after_the_issue() {
        assert_eq!(
            issue_branch(287, "Work on an issue in a worktree from the local chat"),
            "work-on-an-issue-in-a-287"
        );
        assert_eq!(issue_branch(9, "  "), "issue-9");
        // The sidebar reads the number back from the branch.
        assert_eq!(
            sidebar::issue_number("", &issue_branch(287, "Fix it")),
            Some(287)
        );
    }

    #[test]
    fn an_existing_worktree_for_the_issue_is_found() {
        let rows = [
            ("a", "Fix the sidebar", "fix-the-sidebar"),
            ("b", "Work on GitHub issue #12: Other", "other-12"),
            ("c", "Something", "fix-it-287"),
            ("d", "Work on GitHub issue #287: Fix it", "fix-it-287-2"),
        ];
        assert_eq!(worktree_for(rows, 287), Some("c"));
        assert_eq!(worktree_for(rows, 12), Some("b"));
        // Named by its first prompt, whatever its branch.
        assert_eq!(
            worktree_for([("e", "Work on GitHub issue #5: x", "custom")], 5),
            Some("e")
        );
        assert_eq!(worktree_for(rows, 99), None);
        // A number inside a word is no issue.
        assert_eq!(worktree_for([("f", "v2 release", "release-2x")], 2), None);
    }
}
