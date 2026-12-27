//! The local chat's start_worktree tool, on the app's side: it does what
//! the Issues pane's "Work on it in a worktree" does, with the prompt the
//! local chat's agent wrote. The issue's worktree chat is found, or a task
//! worktree is made on the issue's branch and its chat starts with the
//! prompt, in the background: the local chat stays open. Fire and forget:
//! from then on the user talks to that chat, or has the local chat send it a
//! follow-up ([`crate::follow_up`]), unless they asked for work after it
//! ([`crate::continuation`]). The call's result says where
//! the chat is, and the local chat shows it in a card with a button to open
//! it; the card is read from the saved result, so it is back when the
//! session is reopened.

use std::path::PathBuf;

use agentex_core::continuation::{Plan, Request};
use agentex_core::model_name::{format_model_id, model_display_name};
use agentex_core::start_worktree::{self as start, Started};

use super::*;
use crate::cards;
use crate::icons::Lucide;
use crate::transcript::Item;
use crate::worktree::IssueKey;

/// Where a call waits to hear of the worktree chat it asked for.
pub(crate) type StartReply = oneshot::Sender<Result<Started, String>>;

/// Only a new chat gets a first message. Supply the issue independently of
/// how much the caller wrote, without copying its body into the conversation.
fn first_message(
    issue: u64,
    prompt: String,
    existing: Option<Started>,
    reply: StartReply,
) -> Option<(String, StartReply)> {
    if let Some(started) = existing {
        let _ = reply.send(Ok(started));
        return None;
    }
    let message = format!(
        "{prompt} Read the issue with `gh issue view {issue}`. Keep private chat context out of GitHub."
    );
    Some((message, reply))
}

/// The worktree chat a start_worktree call started or found, from its
/// result: the call succeeded and its result reads as [`Started`].
pub(crate) fn started_by(item: &Item) -> Option<Started> {
    match item {
        Item::Tool {
            name,
            output: Some((output, false)),
            ..
        } if name == start::TOOL => start::parse_result(output),
        _ => None,
    }
}

/// What the card's header says.
pub(crate) fn card_header(started: &Started) -> &'static str {
    if started.existing {
        "Already in a worktree chat"
    } else {
        "Delegated to a worktree chat"
    }
}

/// Why no worktree was made, as the call's result says it.
fn for_the_model(error: String) -> String {
    if error == crate::publish::NOT_APPROVED {
        format!(
            "{error} The user was asked and did not approve it: don't publish or push it yourself, and don't call this again until they ask."
        )
    } else {
        error
    }
}

/// The issue's title from `gh issue view --json title`'s output.
pub(crate) fn read_title(json: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    v["title"].as_str().map(|t| t.trim().to_string())
}

impl AgentexApp {
    fn existing_issue_chat(&self, key: &IssueKey) -> Option<Started> {
        self.issue_worktree_at(&key.project, key.number)
            .map(|(session_id, path, branch)| {
                let (model, effort) = self.session_model(&session_id);
                Started {
                    issue: key.number,
                    title: String::new(),
                    branch,
                    path,
                    session_id,
                    existing: true,
                    model,
                    effort,
                    reason: None,
                    continuation: None,
                    warning: None,
                }
            })
    }

    /// Only the request that reserved the issue sends a prompt. Everyone
    /// else gets the same chat (or the same creation error).
    pub(crate) fn finish_issue_start(&mut self, key: &IssueKey, result: Result<(), String>) {
        let Some(waiting) = self.issue_starts.remove(key).filter(|w| !w.is_empty()) else {
            return;
        };
        let result = result.and_then(|()| {
            self.existing_issue_chat(key)
                .ok_or_else(|| "The issue chat did not start.".to_owned())
        });
        for reply in waiting {
            let _ = reply.send(result.clone());
        }
    }

    /// The Issues pane joined an in-flight tool call. Open the chat only
    /// if the user hasn't switched away in the meantime.
    pub(crate) fn join_issue_start(&mut self, key: &IssueKey, cx: &mut Context<Self>) -> bool {
        let Some(waiting) = self.issue_starts.get_mut(key) else {
            return false;
        };
        let (reply, answer) = oneshot::channel();
        waiting.push(reply);
        let token = self.active;
        cx.spawn(async move |this, cx| {
            if let Ok(result) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    if this.is_active(token) {
                        match result {
                            Ok(chat) => this.open_from_list(&chat.session_id, cx),
                            Err(error) => this.conv_mut().items.push(Item::Error(error)),
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
        true
    }

    /// Answers a start_worktree call of conversation `token`: the worktree
    /// chat of issue `issue` in that conversation's project, found or started
    /// with `prompt`, on the `model` and `effort` the call names (else the
    /// model last used). A model or effort that isn't available fails the call
    /// before anything is made. `reason` is why the chat chose them, kept
    /// for the card only when they are applied. `then` is what the user asked
    /// for after it ([`crate::continuation`]): without their words for it, the
    /// call fails too; a chat found, not started, continues nothing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_issue_chat(
        &mut self,
        token: u64,
        issue: u64,
        prompt: String,
        (model, effort, reason): (Option<String>, Option<String>, Option<String>),
        then: Option<Plan>,
        reply: StartReply,
        cx: &mut Context<Self>,
    ) {
        let Some((cwd, fallback_provider, origin, asked)) =
            self.conversations.get(&token).map(|c| {
                (
                    c.cwd.clone(),
                    c.provider.clone(),
                    c.session_id.clone(),
                    c.asked,
                )
            })
        else {
            return;
        };
        let called = std::time::Instant::now();
        let provider = match self.worktree_provider_for(
            &fallback_provider,
            model.as_deref(),
            effort.as_deref(),
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = reply.send(Err(format!("{e:#}")));
                return;
            }
        };
        if let Some(Err(e)) = then.as_ref().map(|t| self.check_plan(token, t, None)) {
            let _ = reply.send(Err(e));
            return;
        }
        let (project, key) = self.chat_project_for(&cwd);
        // One agent per worktree: the issue's, if it has one.
        let slot = IssueKey {
            project: key,
            number: issue,
        };
        let existing = self.existing_issue_chat(&slot);
        let Some((prompt, reply)) = first_message(issue, prompt, existing, reply) else {
            return;
        };
        // Being made for an earlier call: this one hears of it too.
        if let Some(waiting) = self.issue_starts.get_mut(&slot) {
            waiting.push(reply);
            return;
        }
        self.issue_starts.insert(slot.clone(), Vec::new());
        #[cfg(test)]
        let gh = self.side.issues.mock_gh.clone().expect("supply a fake gh");
        #[cfg(not(test))]
        let gh = issues::gh;
        let dir = project.clone();
        let named = cx.background_executor().spawn(async move {
            // The issue must exist: its title names the branch.
            let n = issue.to_string();
            let json = gh(
                &dir,
                &issues::args(&["issue", "view", &n, "--json", "title"]),
            )
            .map_err(|e| format!("could not read issue #{issue}: {e}"))?;
            let title = read_title(&json).unwrap_or_default();
            Ok::<_, String>((issues::issue_branch(issue, &title), title))
        });
        cx.spawn(async move |this, cx| {
            let made = match named.await {
                Ok((branch, title)) => {
                    // The app has one window; an empty origin is asked about
                    // there, whichever chat is open.
                    let window = cx.update(|cx| cx.windows().first().copied());
                    crate::publish::make_worktree(
                        project,
                        branch,
                        Some(slot.clone()),
                        window,
                        |_, _| true,
                        cx,
                    )
                    .await
                    .map(|made| (made, title))
                    .map_err(for_the_model)
                }
                Err(e) => Err(e),
            };
            let _ = this.update(cx, |this, cx| {
                let result = made.map(|(made, title)| {
                    this.workspace.add_issue_task(&made, &slot);
                    let mut notice = format!(
                        "Working in {} on the new branch {}, from {}.",
                        sidebar::folder_name(&made.path),
                        made.branch,
                        made.base
                    );
                    if let Some(note) = &made.note {
                        notice = format!("{notice} {note}");
                    }
                    let model = Some(model_display_name(&provider, &provider.model));
                    let effort = provider.effort.clone();
                    let warning = this
                        .usage
                        .board
                        .warning(&provider, agentex_core::usage::now());
                    let session_id =
                        this.start_parked(made.path.clone(), provider, prompt, notice, cx);
                    // Only the call that sent the prompt may continue, and
                    // only if its turn is still asking for the result.
                    let continuation = then
                        .filter(|_| {
                            !reply.is_closed() && !this.call_over(token, &origin, asked, called)
                        })
                        .and_then(|plan| {
                            this.register_continuation(
                                token,
                                plan,
                                &session_id,
                                (Some(slot.number), &made.branch),
                                Request::Running,
                            )
                        });
                    Started {
                        issue,
                        title,
                        branch: made.branch,
                        path: made.path,
                        session_id,
                        existing: false,
                        model,
                        effort,
                        reason,
                        continuation,
                        warning,
                    }
                });
                this.finish_issue_start(&slot, result.as_ref().map(|_| ()).map_err(Clone::clone));
                let _ = reply.send(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// The model (display name) and effort chat `session_id` is on: an open
    /// chat's own, else the saved session's model, without its effort.
    pub(crate) fn session_model(&self, session_id: &str) -> (Option<String>, Option<String>) {
        if let Some(c) = self
            .conversations
            .values()
            .find(|c| c.session_id == session_id)
        {
            let p = &c.provider;
            return (Some(model_display_name(p, &p.model)), p.effort.clone());
        }
        let Some(meta) = self.workspace.session(session_id) else {
            return (None, None);
        };
        let name = match self.config.providers.get(&meta.provider) {
            Some(p) => model_display_name(p, &meta.model),
            None => format_model_id(&meta.model),
        };
        (Some(name).filter(|n| !n.is_empty()), None)
    }

    /// The provider a worktree chat started from an issue runs on: the
    /// model last used, as a new chat's, unless `model` or `effort` name
    /// another ([`start::choose`]).
    pub(crate) fn worktree_provider(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> anyhow::Result<ProviderConfig> {
        self.worktree_provider_for(&self.conv().provider, model, effort)
    }

    fn worktree_provider_for(
        &self,
        fallback: &ProviderConfig,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> anyhow::Result<ProviderConfig> {
        let config = Config::load().unwrap_or_else(|_| self.config.clone());
        let last = config.provider(None).unwrap_or_else(|_| fallback.clone());
        start::choose(&config, &last, model, effort)
    }

    /// Starts a chat in `cwd` on `provider` that sends `prompt` at once,
    /// without opening it: it works parked, as a chat left while it works,
    /// and shows in the sidebar. Its id.
    fn start_parked(
        &mut self,
        cwd: PathBuf,
        provider: ProviderConfig,
        prompt: String,
        notice: String,
        cx: &mut Context<Self>,
    ) -> String {
        // As a new chat: the saved default mode.
        let mut agent = Agent::new(provider.clone(), cwd.clone());
        agent.set_mode(self.config.default_mode);
        let session_id = agent.session_id.clone();
        self.unhide_project(&cwd, cx);
        let token = self.park(agent, provider, vec![Item::Notice(notice)], cx);
        if let Some(conv) = self.conversations.get_mut(&token) {
            conv.items.push(Item::user(prompt.clone(), Vec::new()));
            conv.session.send(Command::Prompt(prompt.into()));
            conv.running = true;
            conv.turn_started = Some(std::time::Instant::now());
        }
        // In the sidebar at once, and found by the next call for the issue.
        self.refresh_sessions(cx);
        session_id
    }

    /// Runs `agent` in a conversation that isn't opened, showing `items`,
    /// with the permission rules, hooks and MCP servers of its folder. Its
    /// token.
    pub(crate) fn park(
        &mut self,
        agent: Agent,
        provider: ProviderConfig,
        mut items: Vec<Item>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let cwd = agent.cwd.clone();
        let mcp = self.mcp_for(&cwd);
        let (permissions, rules_error) = load_permissions(&cwd);
        let (hooks, hooks_error) = load_hooks(&cwd);
        let agent = agent
            .with_mcp(mcp.clone())
            .with_web_search(self.config.web_search.clone())
            .with_memory(self.config.memory)
            .with_usage(self.usage.board.clone())
            .with_permissions(permissions)
            .with_hooks(hooks);
        items.extend(rules_error.into_iter().chain(hooks_error).map(Item::Error));
        let (session_id, mode) = (agent.session_id.clone(), agent.mode);
        self.next_token += 1;
        let token = self.next_token;
        let (session, events) = Self::start_session(&self.rt, agent, token, cx);
        let conv = Conversation::new(
            token, session, events, session_id, provider, cwd, mcp, mode, items,
        );
        self.conversations.insert(token, conv);
        token
    }

    /// The card under a start_worktree call (item `ix`): the issue, its
    /// worktree's branch, and a button that opens its chat.
    pub(crate) fn render_worktree_card(
        &self,
        ix: usize,
        started: Started,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = style::palette(cx);
        // Its chat, unless it was deleted (with its worktree) since.
        let live = self.workspace.is_saved(&started.session_id);
        let id = started.session_id.clone();
        let name = if started.title.is_empty() {
            started.branch.clone()
        } else {
            started.title.clone()
        };
        let mut button = Button::new(("worktree-card-open", ix))
            .outline()
            .small()
            .icon(Lucide::FolderGit)
            .label(if live {
                "Open its worktree"
            } else {
                "Worktree removed"
            })
            .disabled(!live);
        if live {
            button = button
                .tooltip(started.path.display().to_string())
                .on_click(cx.listener(move |this, _, _, cx| this.open_from_list(&id, cx)));
        }
        v_flex()
            .id(("worktree-card", ix))
            .w_full()
            .gap_2()
            .py(px(10.))
            .pl(px(14.))
            .pr(px(10.))
            .rounded(style::RADIUS_LG)
            .bg(p.raised)
            .shadow(p.raised_shadow())
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(p.faint)
                    .child(Icon::new(Lucide::GitBranch).small().text_color(p.success))
                    .child(card_header(&started)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .text_sm()
                    .child(
                        div()
                            .flex_none()
                            .text_color(p.muted)
                            .child(format!("#{}", started.issue)),
                    )
                    .child(div().min_w_0().truncate().child(name)),
            )
            // The branch, unless it already stands in for the title.
            .when(!started.title.is_empty(), |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(p.faint)
                        .truncate()
                        .child(started.branch.clone()),
                )
            })
            // The model its chat started on, and its effort.
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(button)
                    .when_some(started.model_label(), |d, label| {
                        d.child(cards::badge(&label, &p))
                    }),
            )
            // Why the chat chose them, whole: it wraps.
            .when_some(started.shown_reason().map(String::from), |d, reason| {
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_xs()
                        .text_color(p.muted)
                        .child(reason),
                )
            })
            .children(
                started
                    .continuation
                    .as_deref()
                    .and_then(|id| self.render_card_continuation(id, &p)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Item, Started, read_title, start, started_by};

    #[test]
    fn a_new_chat_gets_the_issue_and_the_callers_context_once() {
        for prompt in [
            "Fix login.",
            "Fix login.\nKeep cookie names stable for existing sessions. Reproduce by restarting. Verify the user stays signed in.",
        ] {
            let request =
                start::parse(&serde_json::json!({"issue": 12, "prompt": prompt})).unwrap();
            let (reply, _rx) = super::oneshot::channel();
            let (message, _) =
                super::first_message(request.issue, request.prompt, None, reply).unwrap();
            assert_eq!(
                message,
                format!(
                    "{prompt} Read the issue with `gh issue view 12`. Keep private chat context out of GitHub."
                )
            );
        }
    }

    #[test]
    fn an_existing_chat_answers_without_a_message_to_send() {
        let existing = Started {
            issue: 12,
            title: String::new(),
            branch: "login-12".into(),
            path: "/w/login-12".into(),
            session_id: "saved".into(),
            existing: true,
            model: None,
            effort: None,
            reason: None,
            continuation: None,
            warning: None,
        };
        let (reply, mut rx) = super::oneshot::channel();
        assert!(
            super::first_message(12, "Try again".into(), Some(existing.clone()), reply).is_none()
        );
        assert_eq!(rx.try_recv().unwrap().unwrap(), existing);
    }

    #[test]
    fn the_card_comes_from_a_successful_result_only() {
        let s = Started {
            issue: 4,
            title: "Fix it".into(),
            branch: "fix-it-4".into(),
            path: "/w/fix-it-4".into(),
            session_id: "s".into(),
            existing: false,
            model: Some("GPT-6.3 Astra".into()),
            effort: Some("high".into()),
            reason: Some("Well-defined, with tests.".into()),
            continuation: Some("then-1".into()),
            warning: None,
        };
        let tool = |name: &str, output: Option<(String, bool)>| Item::Tool {
            id: "c".into(),
            name: name.into(),
            summary: "#4".into(),
            diff: Box::new(None),
            output,
            output_view: Box::new(None),
            output_expanded: false,
            full_output: None,
            output_total: None,
            full_text: None,
            full_shown_lines: None,
            full_load_pending: false,
            live: String::new(),
            expanded: false,
        };
        let ok = Some((start::result_text(&s, true), false));
        assert_eq!(started_by(&tool("start_worktree", ok.clone())), Some(s));
        assert_eq!(started_by(&tool("bash", ok)), None);
        let failed = Some(("could not read issue #4".into(), true));
        assert_eq!(started_by(&tool("start_worktree", failed)), None);
        assert_eq!(started_by(&tool("start_worktree", None)), None);
    }

    #[test]
    fn reads_the_title_gh_gives() {
        assert_eq!(
            read_title(br#"{"title":" Fix login "}"#).as_deref(),
            Some("Fix login")
        );
        assert_eq!(read_title(b"nope"), None);
    }
}
