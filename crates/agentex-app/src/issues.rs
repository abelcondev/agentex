//! The side pane's Issues tab: the project's GitHub issues, read through
//! the user's own `gh` (so agentex keeps no GitHub token), 20 per page.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;

use super::*;
use crate::icons::Lucide;
use crate::style::Palette;

/// Issues per page.
pub(crate) const PAGE: usize = 20;

const NO_GH: &str = "The GitHub CLI (gh) isn't installed. Install it with `brew install gh`, \
     then sign in with `gh auth login` in the Terminal tab.";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum IssueState {
    #[default]
    Open,
    Closed,
}

impl IssueState {
    fn arg(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct Label {
    pub(crate) name: String,
    /// Hex without '#', as GitHub stores it.
    #[serde(default)]
    pub(crate) color: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Issue {
    pub(crate) number: u64,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) labels: Vec<Label>,
    #[serde(default)]
    pub(crate) updated_at: String,
    #[serde(default)]
    pub(crate) url: String,
}

#[derive(Deserialize)]
struct Author {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    author: Option<Author>,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    #[serde(default)]
    body: String,
    author: Option<Author>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    comments: Vec<Comment>,
}

/// An expanded issue: its text for the composer and the rendered view.
pub(crate) struct Opened {
    pub(crate) number: u64,
    /// None while loading.
    pub(crate) body: Option<String>,
    pub(crate) comments: usize,
    pub(crate) view: Option<Entity<TextViewState>>,
}

#[derive(Default)]
pub(crate) struct Issues {
    /// The folder `list` was read for.
    pub(crate) root: Option<PathBuf>,
    pub(crate) state: IssueState,
    pub(crate) label: Option<String>,
    pub(crate) search: String,
    /// Zero-based.
    pub(crate) page: usize,
    /// The first issues up to this page, plus one more when there is a
    /// next page.
    pub(crate) list: Vec<Issue>,
    pub(crate) loading: bool,
    pub(crate) error: Option<String>,
    pub(crate) opened: Option<Opened>,
    pub(crate) search_input: Option<Entity<InputState>>,
    /// Answers for an older request are dropped.
    generation: u64,
}

impl Issues {
    /// The issues on the current page.
    pub(crate) fn shown(&self) -> &[Issue] {
        let start = (self.page * PAGE).min(self.list.len());
        let end = ((self.page + 1) * PAGE).min(self.list.len());
        &self.list[start..end]
    }

    pub(crate) fn has_next(&self) -> bool {
        self.list.len() > (self.page + 1) * PAGE
    }
}

/// `gh issue list` arguments for the first `limit` issues.
pub(crate) fn list_args(
    state: IssueState,
    label: Option<&str>,
    search: &str,
    limit: usize,
) -> Vec<String> {
    let mut args: Vec<String> = ["issue", "list", "--state", state.arg()]
        .map(String::from)
        .to_vec();
    if let Some(label) = label {
        args.extend(["--label".into(), label.into()]);
    }
    if !search.trim().is_empty() {
        args.extend(["--search".into(), search.trim().into()]);
    }
    args.extend([
        "--limit".into(),
        limit.to_string(),
        "--json".into(),
        "number,title,labels,updatedAt,url".into(),
    ]);
    args
}

/// Runs `gh` in `cwd`; the error is what to show the user.
fn gh(cwd: &Path, args: &[String]) -> Result<Vec<u8>, String> {
    let out = std::process::Command::new("gh")
        .args(args)
        .current_dir(cwd)
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output();
    match out {
        Err(e) if e.kind() == ErrorKind::NotFound => Err(NO_GH.into()),
        Err(e) => Err(format!("Could not run gh: {e}")),
        Ok(o) if !o.status.success() => Err(gh_error(&String::from_utf8_lossy(&o.stderr))),
        Ok(o) => Ok(o.stdout),
    }
}

/// What to show for a failed `gh`: its message, or a hint for the usual causes.
pub(crate) fn gh_error(stderr: &str) -> String {
    let text = stderr.trim();
    let lower = text.to_lowercase();
    if lower.contains("gh auth login") || lower.contains("not logged") {
        "gh isn't signed in. Run `gh auth login` in the Terminal tab, then refresh.".into()
    } else if lower.contains("no git remote") || lower.contains("not a git repository") {
        "This folder isn't a GitHub repository.".into()
    } else if text.is_empty() {
        "gh failed without saying why.".into()
    } else {
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .take(3)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(crate) fn parse_list(json: &[u8]) -> Result<Vec<Issue>, String> {
    serde_json::from_slice(json).map_err(|e| format!("Could not read gh's answer: {e}"))
}

/// The issue's body and comments as one markdown text, and how many
/// comments it has.
fn detail_markdown(json: &[u8]) -> Result<(String, String, usize), String> {
    let d: Detail =
        serde_json::from_slice(json).map_err(|e| format!("Could not read gh's answer: {e}"))?;
    let who = |a: &Option<Author>| {
        a.as_ref()
            .map(|a| a.login.clone())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| "ghost".into())
    };
    let body = d.body.trim().to_string();
    let mut md = format!("**{}** · {}\n\n", who(&d.author), day(&d.created_at));
    md.push_str(if body.is_empty() {
        "*No description.*"
    } else {
        &body
    });
    for c in &d.comments {
        md.push_str(&format!(
            "\n\n---\n\n**{}** · {}\n\n{}",
            who(&c.author),
            day(&c.created_at),
            c.body.trim()
        ));
    }
    Ok((md, body, d.comments.len()))
}

/// "Dec 7, 2026" from an RFC 3339 time.
fn day(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|t| t.format("%b %-d, %Y").to_string())
        .unwrap_or_default()
}

/// "5m", "3h", "2d", or the day when older than a month.
pub(crate) fn age(at: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(at) else {
        return String::new();
    };
    let secs = (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match secs {
        s if s < 3600 => format!("{}m", (s / 60).max(1)),
        s if s < 86_400 => format!("{}h", s / 3600),
        s if s < 30 * 86_400 => format!("{}d", s / 86_400),
        _ => day(at),
    }
}

/// A label's GitHub color.
pub(crate) fn label_color(hex: &str) -> Option<Hsla> {
    let hex = hex.trim_start_matches('#');
    (hex.len() == 6)
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
        .map(|c| rgb(c).into())
}

/// What "Work on this" puts in the composer.
pub(crate) fn work_prompt(issue: &Issue, body: Option<&str>, comments: usize) -> String {
    let mut text = format!("Work on GitHub issue #{}: {}", issue.number, issue.title);
    match body.filter(|b| !b.is_empty()) {
        Some(body) => text.push_str(&format!("\n\n{body}")),
        None => text.push_str(&format!(
            "\n\nRead it with `gh issue view {}`.",
            issue.number
        )),
    }
    if comments > 0 {
        text.push_str(&format!(
            "\n\nIt has {comments} comment{}: `gh issue view {} --comments`.",
            if comments == 1 { "" } else { "s" },
            issue.number
        ));
    }
    text
}

impl AgentexApp {
    /// Loads the list unless it was read for this folder (or `again`).
    pub(crate) fn load_issues(&mut self, again: bool, cx: &mut Context<Self>) {
        let is = &mut self.side.issues;
        if is.root.as_deref() != Some(self.cwd.as_path()) {
            // Another project: start over.
            let input = is.search_input.take();
            *is = Issues {
                search_input: input,
                generation: is.generation,
                ..Default::default()
            };
        } else if !again {
            return;
        }
        self.fetch_issues(cx);
    }

    /// Reads enough issues for the current page and whether a next one exists.
    fn fetch_issues(&mut self, cx: &mut Context<Self>) {
        let is = &mut self.side.issues;
        is.generation += 1;
        is.loading = true;
        is.error = None;
        let generation = is.generation;
        let args = list_args(
            is.state,
            is.label.as_deref(),
            &is.search,
            (is.page + 1) * PAGE + 1,
        );
        let root = self.cwd.clone();
        let dir = root.clone();
        let task = cx
            .background_executor()
            .spawn(async move { gh(&dir, &args).and_then(|out| parse_list(&out)) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let is = &mut this.side.issues;
                if is.generation != generation || this.cwd != root {
                    return;
                }
                is.loading = false;
                is.root = Some(root);
                match result {
                    Ok(list) => {
                        is.list = list;
                        // Fewer issues than the page needs: go to the last one.
                        while is.page > 0 && is.page * PAGE >= is.list.len() {
                            is.page -= 1;
                        }
                    }
                    Err(e) => {
                        is.list.clear();
                        is.error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Back to the first page with new filters.
    fn refilter_issues(&mut self, cx: &mut Context<Self>) {
        self.side.issues.page = 0;
        self.side.issues.opened = None;
        self.fetch_issues(cx);
    }

    fn go_to_issue_page(&mut self, page: usize, cx: &mut Context<Self>) {
        let is = &mut self.side.issues;
        is.page = page;
        is.opened = None;
        // Earlier pages are already read; a later one needs more.
        if is.list.len() <= (page + 1) * PAGE {
            self.fetch_issues(cx);
        }
        cx.notify();
    }

    /// Expands `number`, or folds it when it shows.
    fn toggle_issue(&mut self, number: u64, cx: &mut Context<Self>) {
        let is = &mut self.side.issues;
        if is.opened.as_ref().is_some_and(|o| o.number == number) {
            is.opened = None;
            cx.notify();
            return;
        }
        is.opened = Some(Opened {
            number,
            body: None,
            comments: 0,
            view: None,
        });
        let args: Vec<String> = [
            "issue",
            "view",
            &number.to_string(),
            "--json",
            "body,author,createdAt,comments",
        ]
        .map(String::from)
        .to_vec();
        let dir = self.cwd.clone();
        let task = cx
            .background_executor()
            .spawn(async move { gh(&dir, &args).and_then(|out| detail_markdown(&out)) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(o) = this
                    .side
                    .issues
                    .opened
                    .as_mut()
                    .filter(|o| o.number == number)
                else {
                    return;
                };
                let md = match result {
                    Ok((md, body, comments)) => {
                        o.body = Some(body);
                        o.comments = comments;
                        md
                    }
                    Err(e) => {
                        o.body = Some(String::new());
                        e
                    }
                };
                o.view = Some(cx.new(|cx| TextViewState::markdown(&md, cx)));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Puts the issue in the composer, ready to send.
    fn work_on_issue(&mut self, issue: &Issue, window: &mut Window, cx: &mut Context<Self>) {
        let opened = self
            .side
            .issues
            .opened
            .as_ref()
            .filter(|o| o.number == issue.number);
        let text = work_prompt(
            issue,
            opened.and_then(|o| o.body.as_deref()),
            opened.map_or(0, |o| o.comments),
        );
        self.input.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.focus(window, cx);
        });
        if self.side.expanded {
            self.side.expanded = false;
        }
        cx.notify();
    }

    fn issue_search_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.side.issues.search_input {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search issues"));
        let sub = cx.subscribe_in(&input, window, |this, input, ev: &InputEvent, _, cx| {
            let value = input.read(cx).value().trim().to_string();
            let apply = match ev {
                InputEvent::PressEnter { .. } => true,
                // Cleared: show everything again.
                InputEvent::Change => value.is_empty() && !this.side.issues.search.is_empty(),
                _ => false,
            };
            if apply && value != this.side.issues.search {
                this.side.issues.search = value;
                this.refilter_issues(cx);
            }
        });
        self._subscriptions.push(sub);
        self.side.issues.search_input = Some(input.clone());
        input
    }

    pub(crate) fn render_issues(
        &mut self,
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let search = self.issue_search_input(window, cx);
        let is = &self.side.issues;
        let now = chrono::Utc::now();
        let state = is.state;
        let shown = is.shown().to_vec();
        let first = is.page * PAGE + 1;
        let (page, has_next, loading) = (is.page, is.has_next(), is.loading);
        let open_color = cx.theme().success;
        let closed_color = p.muted;

        let state_button = |s: IssueState, label: &'static str, cx: &mut Context<Self>| {
            Button::new(("issue-state", s as usize))
                .ghost()
                .xsmall()
                .label(label)
                .when(s == state, |b| b.bg(p.selected))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.side.issues.state != s {
                        this.side.issues.state = s;
                        this.refilter_issues(cx);
                    }
                }))
        };

        let header = v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_1()
                    .child(state_button(IssueState::Open, "Open", cx))
                    .child(state_button(IssueState::Closed, "Closed", cx))
                    .when(loading, |row| {
                        row.child(div().pl_2().text_xs().text_color(p.faint).child("Loading…"))
                    })
                    .child(div().flex_1())
                    .child(
                        sidebar::icon_button("issues-refresh", IconName::RefreshCw, "Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.fetch_issues(cx))),
                    ),
            )
            .child(
                Input::new(&search)
                    .small()
                    .cleanable(true)
                    .prefix(Icon::new(IconName::Search).small().text_color(p.faint)),
            )
            .when_some(is.label.clone(), |col, label| {
                col.child(
                    h_flex()
                        .gap_1()
                        .text_xs()
                        .text_color(p.muted)
                        .child("Label")
                        .child(
                            Button::new("issue-label-clear")
                                .ghost()
                                .xsmall()
                                .label(label)
                                .icon(IconName::Close)
                                .tooltip("Show every label")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.side.issues.label = None;
                                    this.refilter_issues(cx);
                                })),
                        ),
                )
            });

        let rows = shown.into_iter().enumerate().map(|(i, issue)| {
            let open = is.opened.as_ref().filter(|o| o.number == issue.number);
            let number = issue.number;
            let chips = issue.labels.iter().enumerate().map(|(j, l)| {
                let name = l.name.clone();
                h_flex()
                    .id(SharedString::from(format!("issue-label-{i}-{j}")))
                    .gap_1()
                    .px_1p5()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(p.border)
                    .cursor_pointer()
                    .hover(|c| c.bg(p.hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if this.side.issues.label.as_deref() != Some(&name) {
                            this.side.issues.label = Some(name.clone());
                            this.refilter_issues(cx);
                        }
                    }))
                    .child(
                        div()
                            .size(px(7.))
                            .rounded_full()
                            .bg(label_color(&l.color).unwrap_or(p.faint)),
                    )
                    .child(l.name.clone())
            });
            let body = open.map(|o| {
                let work = issue.clone();
                let url = issue.url.clone();
                v_flex()
                    .gap_2()
                    .ml(px(26.))
                    .mb_2()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(("issue-work", i))
                                    .primary()
                                    .xsmall()
                                    .icon(Lucide::Sparkles)
                                    .label("Work on this")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.work_on_issue(&work, window, cx)
                                    })),
                            )
                            .child(
                                Button::new(("issue-web", i))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ExternalLink)
                                    .label("Open on GitHub")
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            ),
                    )
                    .child(match &o.view {
                        Some(view) => div()
                            .px_3()
                            .py_2()
                            .rounded(px(8.))
                            .bg(p.raised)
                            .child(TextView::new(view).selectable(true))
                            .into_any_element(),
                        None => div()
                            .text_xs()
                            .text_color(p.faint)
                            .child("Loading…")
                            .into_any_element(),
                    })
            });
            v_flex()
                .child(
                    h_flex()
                        .id(("issue", i))
                        .items_start()
                        .gap_2()
                        .px_2()
                        .py_1p5()
                        .rounded(px(8.))
                        .cursor_pointer()
                        .hover(|r| r.bg(p.hover))
                        .when(open.is_some(), |r| r.bg(p.selected))
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_issue(number, cx)))
                        .child(
                            div().pt(px(3.)).child(
                                Icon::new(if state == IssueState::Open {
                                    Lucide::CircleDot
                                } else {
                                    Lucide::CircleCheck
                                })
                                .small()
                                .text_color(
                                    if state == IssueState::Open {
                                        open_color
                                    } else {
                                        closed_color
                                    },
                                ),
                            ),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(div().child(issue.title.clone()))
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(p.faint)
                                        .child(format!(
                                            "#{} · {}",
                                            issue.number,
                                            age(&issue.updated_at, now)
                                        ))
                                        .children(chips),
                                ),
                        ),
                )
                .children(body)
        });

        let empty_note = if let Some(e) = &is.error {
            Some(
                h_flex()
                    .items_start()
                    .gap_2()
                    .p_2()
                    .text_xs()
                    .text_color(p.muted)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .small()
                            .text_color(p.warning),
                    )
                    .child(div().flex_1().child(e.clone())),
            )
        } else if is.list.is_empty() && !loading && is.root.is_some() {
            Some(h_flex().p_2().text_xs().text_color(p.muted).child(
                if is.search.is_empty() && is.label.is_none() {
                    match state {
                        IssueState::Open => "No open issues",
                        IssueState::Closed => "No closed issues",
                    }
                } else {
                    "No issues match"
                },
            ))
        } else {
            None
        };

        let count = self.side.issues.shown().len();
        let pager = (page > 0 || has_next).then(|| {
            h_flex()
                .pt_1()
                .gap_1()
                .text_xs()
                .text_color(p.faint)
                .child(format!("{first}–{}", first + count - 1))
                .child(div().flex_1())
                .child(
                    Button::new("issues-prev")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ChevronLeft)
                        .label("Previous")
                        .disabled(page == 0)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.go_to_issue_page(page - 1, cx)),
                        ),
                )
                .child(
                    Button::new("issues-next")
                        .ghost()
                        .xsmall()
                        .label("Next")
                        .icon(IconName::ChevronRight)
                        .disabled(!has_next || loading)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.go_to_issue_page(page + 1, cx)),
                        ),
                )
        });

        div().id("issues").size_full().overflow_y_scroll().child(
            v_flex()
                .p_3()
                .gap_1()
                .text_sm()
                .child(div().pb_1().child(header))
                .children(empty_note)
                .children(rows)
                .children(pager),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Issue, IssueState, Issues, age, detail_markdown, gh_error, label_color, list_args,
        parse_list, work_prompt,
    };

    fn issue(n: u64) -> Issue {
        Issue {
            number: n,
            title: format!("Issue {n}"),
            labels: vec![],
            updated_at: String::new(),
            url: String::new(),
        }
    }

    #[test]
    fn list_args_ask_for_one_more_than_the_page() {
        assert_eq!(
            list_args(IssueState::Open, None, "  ", 21).join(" "),
            "issue list --state open --limit 21 --json number,title,labels,updatedAt,url"
        );
        assert_eq!(
            list_args(IssueState::Closed, Some("P1"), " crash ", 41).join(" "),
            "issue list --state closed --label P1 --search crash --limit 41 --json number,title,labels,updatedAt,url"
        );
    }

    #[test]
    fn pages_hold_twenty_and_know_when_more_follow() {
        let mut is = Issues {
            list: (1..=21).map(issue).collect(),
            ..Default::default()
        };
        assert_eq!(is.shown().len(), 20);
        assert!(is.has_next());
        is.page = 1;
        assert_eq!(
            is.shown().iter().map(|i| i.number).collect::<Vec<_>>(),
            [21]
        );
        assert!(!is.has_next());
        is.list.truncate(20);
        is.page = 0;
        assert!(!is.has_next());
    }

    #[test]
    fn parses_gh_list_output() {
        let json = br#"[{"labels":[{"id":"x","name":"P3","description":"","color":"0e8a16"}],
            "number":138,"title":"CI","updatedAt":"2026-12-07T20:54:08Z",
            "url":"https://github.com/o/r/issues/138"}]"#;
        let list = parse_list(json).unwrap();
        assert_eq!(list[0].number, 138);
        assert_eq!(list[0].labels[0].name, "P3");
        assert!(label_color(&list[0].labels[0].color).is_some());
        assert!(label_color("zz").is_none());
    }

    #[test]
    fn detail_joins_body_and_comments() {
        let json = br#"{"body":"Steps\n","author":{"login":"ana"},"createdAt":"2026-12-01T10:00:00Z",
            "comments":[{"author":{"login":"bo"},"body":"Same here","createdAt":"2026-12-02T10:00:00Z"}]}"#;
        let (md, body, comments) = detail_markdown(json).unwrap();
        assert_eq!(body, "Steps");
        assert_eq!(comments, 1);
        assert!(md.starts_with("**ana** · Dec 1, 2026\n\nSteps"));
        assert!(md.ends_with("**bo** · Dec 2, 2026\n\nSame here"));
    }

    #[test]
    fn ages_read_like_github() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-07T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(age("2026-12-07T11:59:50Z", now), "1m");
        assert_eq!(age("2026-12-07T09:00:00Z", now), "3h");
        assert_eq!(age("2026-12-05T12:00:00Z", now), "2d");
        assert_eq!(age("2026-10-01T12:00:00Z", now), "Oct 1, 2026");
        assert_eq!(age("junk", now), "");
    }

    #[test]
    fn gh_errors_point_at_the_fix() {
        assert!(
            gh_error("To get started with GitHub CLI, please run:  gh auth login")
                .contains("Terminal")
        );
        assert_eq!(
            gh_error("no git remotes found\n"),
            "This folder isn't a GitHub repository."
        );
        assert_eq!(gh_error("HTTP 502\n\nretry\nx\ny"), "HTTP 502\nretry\nx");
    }

    #[test]
    fn work_prompt_carries_the_issue() {
        let i = issue(7);
        assert_eq!(
            work_prompt(&i, Some("Fix it"), 2),
            "Work on GitHub issue #7: Issue 7\n\nFix it\n\nIt has 2 comments: `gh issue view 7 --comments`."
        );
        assert_eq!(
            work_prompt(&i, None, 0),
            "Work on GitHub issue #7: Issue 7\n\nRead it with `gh issue view 7`."
        );
    }
}
