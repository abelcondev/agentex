//! Each chat's unsent prompt. The app has one composer, so leaving a chat
//! takes what is in it (text with its `@` chips, and images) and opening
//! another puts back what was left there. A chat that still works keeps its
//! draft with it in `parked`; the others' wait here, in memory only.

use std::path::PathBuf;

use gpui_kit::component::input::InputContent;

use super::*;

/// An unsent prompt.
#[derive(Default)]
pub(crate) struct Draft {
    pub(crate) content: Option<InputContent>,
    pub(crate) images: Vec<Attached>,
    /// The issue a "New worktree" prompt is for (see `WorktreeDraft::issue`).
    issue: Option<task_worktree::IssueDraft>,
}

impl Draft {
    pub(crate) fn background(content: Option<InputContent>, images: Vec<Attached>) -> Self {
        Self {
            content,
            images,
            issue: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.images.is_empty() && self.content.as_ref().is_none_or(|c| c.text().is_empty())
    }
}

/// Whose draft it is. A fresh chat gets another session id each time it is
/// opened, so it goes by its folder, and by whether it is the project's
/// local chat or its "New worktree" one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DraftKey {
    Chat(String),
    Local(PathBuf),
    NewWorktree(PathBuf),
}

pub(crate) type Drafts = std::collections::HashMap<DraftKey, Draft>;

impl AgentexApp {
    /// The open chat's key.
    pub(crate) fn draft_key(&self) -> DraftKey {
        if !self.is_empty_new_task() {
            return DraftKey::Chat(self.conv().session_id.clone());
        }
        let folder = worktree::path_key(&self.conv().cwd);
        if self.worktree_draft().is_some() {
            DraftKey::NewWorktree(folder)
        } else {
            DraftKey::Local(folder)
        }
    }

    /// What the composer holds: what render is about to put in it, else
    /// what is typed.
    pub(crate) fn composer_content(&self, cx: &App) -> InputContent {
        self.conv()
            .restore_input
            .clone()
            .unwrap_or_else(|| self.input.read(cx).content())
    }

    /// Takes the composer's draft, leaving it empty.
    pub(crate) fn take_draft(&mut self, cx: &App) -> Draft {
        let content = self.composer_content(cx);
        self.conv_mut().restore_input = Some("".into());
        Draft {
            content: Some(content),
            images: std::mem::take(&mut self.conv_mut().attachments),
            issue: self.worktree_draft().and_then(|d| d.issue.clone()),
        }
    }

    /// Puts a draft in the composer, at the next render.
    pub(crate) fn show_draft(&mut self, draft: Draft) {
        self.conv_mut().restore_input = Some(draft.content.unwrap_or_else(|| "".into()));
        self.conv_mut().attachments = draft.images;
        if let Some(d) = self.worktree_draft_mut() {
            d.issue = draft.issue;
        }
    }

    pub(crate) fn keep_draft(&mut self, key: DraftKey, draft: Draft) {
        if !draft.is_empty() {
            self.drafts.insert(key, draft);
        }
    }

    /// Puts the composer's draft away as the open chat's.
    pub(crate) fn stash_draft(&mut self, cx: &App) {
        let key = self.draft_key();
        let draft = self.take_draft(cx);
        self.keep_draft(key, draft);
    }

    /// Puts the open chat's draft back in the composer, empty without one.
    pub(crate) fn load_draft(&mut self) {
        let draft = self.drafts.remove(&self.draft_key()).unwrap_or_default();
        self.show_draft(draft);
    }

    /// Goes to the open fresh task as the "New worktree" chat (`worktree`)
    /// or the local one: each has its own draft. The composer's own switch
    /// between them (`set_worktree_mode`) keeps what is typed instead.
    pub(crate) fn go_to_fresh(&mut self, worktree: bool, cx: &mut Context<Self>) {
        self.session_io.cancel_open();
        if self.worktree_draft().is_some() == worktree {
            return;
        }
        self.stash_draft(cx);
        self.set_worktree_mode(worktree, cx);
        self.load_draft();
    }

    /// Sets the composer's content now, with the cursor at its end.
    pub(crate) fn set_composer(
        &mut self,
        content: impl Into<InputContent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.conv_mut().restore_input = None;
        // The list was for the text that goes.
        self.popup = None;
        let content = content.into();
        let end = content.text().len();
        self.input.update(cx, |s, cx| {
            s.set_value(content, window, cx);
            s.set_selected_range(end..end, cx);
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    mod activity;
    mod continuation;
    mod empty;
    mod follow_up;
    mod isolation;
    mod local_checkout;
    mod project_activity;
    mod project_switcher;
    mod retention;
    mod scroll;
    mod sounds;
    mod usage;
    mod workspace_notifications;
    use std::path::PathBuf;

    use agentex_core::{
        Agent, Config, Followup, followup, image as images, message::Message, session,
    };
    use gpui_kit::component::input::{InlineToken, InputContent};
    use gpui_kit::{Entity, TestAppContext, VisualTestContext};

    use super::{AgentexApp, DraftKey};

    /// One pixel.
    const PNG: &[u8] = b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x00\x00\x00\x00:~\x9bU\x00\x00\x00\x0aIDATx\x9cc`\x00\x00\x00\x02\x00\x01H\xaf\xa4q\x00\x00\x00\x00IEND\xaeB`\x82";

    /// Keeps the app off the user's config and sessions. One directory for
    /// the whole test binary: tests run in parallel.
    pub(crate) fn test_home() -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("agentex-app-test-{}", session::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("config.toml"),
                "default = \"mock\"\ncheck_updates = false\n\n[providers.mock]\napi = \"openai\"\n\
                 base_url = \"http://127.0.0.1:1\"\nmodel = \"m\"\nimages = true\n\
                 api_key_cmd = \"echo t\"\n",
            )
            .unwrap();
            // SAFETY: set once, before any test here reads them.
            unsafe {
                std::env::set_var("AGENTEX_CONFIG_DIR", &dir);
                std::env::set_var("AGENTEX_DATA_DIR", dir.join("data"));
                std::env::set_var("AGENTEX_EGO_BROWSER", "");
            }
            dir
        })
        .clone()
    }

    /// The app in a test window, and what its runtime needs to stay alive.
    pub(crate) struct Fixture {
        pub(crate) app: Entity<AgentexApp>,
        home: PathBuf,
        _rt: tokio::runtime::Runtime,
    }

    impl Fixture {
        pub(crate) fn open(cx: &mut TestAppContext) -> (Self, &mut VisualTestContext) {
            Self::open_in(cx, folder(&test_home()), None)
        }

        fn open_in(
            cx: &mut TestAppContext,
            cwd: PathBuf,
            prompt: Option<String>,
        ) -> (Self, &mut VisualTestContext) {
            // Git runs on real threads.
            cx.executor().allow_parking();
            let home = test_home();

            let rt = tokio::runtime::Runtime::new().unwrap();
            let handle = rt.handle().clone();
            cx.update(|cx| {
                gpui_kit::init(cx);
                cx.set_global(crate::Look(Default::default()));
            });
            let (app, cx) =
                cx.add_window_view(|window, cx| AgentexApp::new(handle, cwd, prompt, window, cx));
            let fixture = Self { app, home, _rt: rt };
            (fixture, cx)
        }

        /// A saved chat in a folder of its own.
        pub(crate) fn saved_chat(&self, cx: &mut VisualTestContext) -> String {
            let id = Self::save(folder(&self.home));
            self.app.update(cx, |app, cx| app.refresh_sessions(cx));
            id
        }

        pub(crate) fn save(cwd: PathBuf) -> String {
            let provider = Config::load().unwrap().provider(None).unwrap();
            let agent = Agent::new(provider.clone(), cwd);
            let saved = session::Session {
                id: agent.session_id.clone(),
                cwd: agent.cwd.clone(),
                title: "A chat".into(),
                custom_title: None,
                provider: provider.name.clone(),
                model: provider.model.clone(),
                effort: None,
                migrated_from: None,
                created_at: session::now_ms(),
                updated_at: session::now_ms(),
                usage: Default::default(),
                history: vec![Message::user_text("hello")],
                checkpoints: Vec::new(),
                rewind_notices: Vec::new(),
                todos: Vec::new(),
                engine_session: None,
            };
            saved.save().unwrap();
            saved.id
        }

        pub(crate) fn go(&self, id: &str, cx: &mut VisualTestContext) {
            self.app.update(cx, |app, cx| app.open_from_list(id, cx));
            self.draw(cx);
            assert_eq!(
                self.app
                    .read_with(cx, |app, _| app.conv().session_id.clone()),
                id
            );
        }

        pub(crate) fn draw(&self, cx: &mut VisualTestContext) {
            self.app.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
        }

        pub(crate) fn write(&self, content: impl Into<InputContent>, cx: &mut VisualTestContext) {
            let content = content.into();
            self.app.update_in(cx, |app, window, cx| {
                app.set_composer(content, window, cx);
            });
        }

        fn attach(&self, name: &str, cx: &mut VisualTestContext) {
            self.app.update_in(cx, |app, window, cx| {
                app.attach(images::from_bytes(PNG.to_vec()), name.into(), window, cx);
            });
        }

        /// The composer's text and the names of its images.
        pub(crate) fn composer(&self, cx: &mut VisualTestContext) -> (String, Vec<String>) {
            self.app.read_with(cx, |app, cx| {
                (
                    app.input.read(cx).value().to_string(),
                    app.conv()
                        .attachments
                        .iter()
                        .map(|a| a.name.to_string())
                        .collect(),
                )
            })
        }
    }

    pub(crate) fn folder(home: &std::path::Path) -> PathBuf {
        let dir = home.join(format!("project-{}", session::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn held(text: &str, images: &[&str]) -> (String, Vec<String>) {
        (text.into(), images.iter().map(|s| s.to_string()).collect())
    }

    #[gpui_kit::test]
    fn startup_resumes_the_folder_before_handling_the_launch_command(cx: &mut TestAppContext) {
        let cwd = folder(&test_home());
        let id = Fixture::save(cwd.clone());
        let (t, cx) = Fixture::open_in(cx, cwd, Some("/resume".into()));
        t.draw(cx);
        t.app.read_with(cx, |app, _| {
            assert_eq!(app.conv().session_id, id);
            assert!(app.workspace.worktrees().info(&app.conv().cwd).is_some());
            assert!(matches!(app.conv().items.last(), Some(crate::Item::Notice(s)) if s.contains("Pick a task")));
        });
    }

    #[gpui_kit::test]
    fn newer_selection_beats_startup_and_late_history_errors(cx: &mut TestAppContext) {
        let cwd = folder(&test_home());
        let startup = Fixture::save(cwd.clone());
        let (t, cx) = Fixture::open_in(cx, cwd, None);
        let other = t.saved_chat(cx);
        t.app.update(cx, |app, cx| {
            app.open_from_list("missing", cx);
            app.open_from_list(&other, cx);
            assert_ne!(app.conv().session_id, other);
        });
        t.draw(cx);
        t.app.read_with(cx, |app, _| {
            assert_eq!(app.conv().session_id, other);
            assert!(app.is_saved(&startup));
            assert!(
                !app.conv()
                    .items
                    .iter()
                    .any(|item| matches!(item, crate::Item::Error(_)))
            );
        });
        t.write("unsent", cx);
        t.app.update(cx, |app, cx| {
            app.open_from_list(&startup, cx);
            app.open_from_list(&other, cx);
        });
        t.draw(cx);
        assert_eq!(t.composer(cx), held("unsent", &[]));
        t.app
            .update(cx, |app, cx| app.open_from_list("missing", cx));
        t.draw(cx);
        t.app.read_with(cx, |app, _| {
            assert_eq!(app.conv().session_id, other);
            assert!(matches!(
                app.conv().items.last(),
                Some(crate::Item::Error(_))
            ));
        });
        assert_eq!(t.composer(cx), held("unsent", &[]));
    }

    #[gpui_kit::test]
    fn refresh_burst_keeps_first_turn_and_pending_title(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let saved = t.saved_chat(cx);
        t.draw(cx);
        t.app.update(cx, |app, cx| {
            app.refresh_sessions(cx);
            app.workspace.begin_rename(&saved, "renamed");
            app.conv_mut().running = true;
            for _ in 0..10 {
                app.refresh_sessions(cx);
            }
            assert!(app.is_saved(&app.conv().session_id));
        });
        t.draw(cx);
        t.app.read_with(cx, |app, _| {
            assert_eq!(
                app.workspace
                    .sessions()
                    .iter()
                    .filter(|m| m.id == app.conv().session_id)
                    .count(),
                1
            );
            assert_eq!(app.workspace.session(&saved).unwrap().title, "renamed");
        });
    }

    #[gpui_kit::test]
    fn continue_respects_edits_while_the_scan_runs(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        t.draw(cx);
        let cwd = t.app.read_with(cx, |app, _| app.conv().cwd.clone());
        let saved = Fixture::save(cwd);
        t.app.update_in(cx, |app, window, cx| {
            app.set_composer("/continue", window, cx);
            app.submit(window, cx);
            app.set_composer("changed", window, cx);
        });
        t.draw(cx);
        assert_eq!(t.composer(cx), held("changed", &[]));
        t.app.update_in(cx, |app, window, cx| {
            app.set_composer("/continue", window, cx);
            app.submit(window, cx);
        });
        t.draw(cx);
        t.app
            .read_with(cx, |app, _| assert_eq!(app.conv().session_id, saved));
    }

    #[gpui_kit::test]
    fn each_chat_gets_its_text_and_images_back(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
        t.go(&a, cx);
        let mention = InputContent::new("read @a.rs")
            .with_token(5..10, InlineToken::new("a.rs", "@a.rs").with_label("a.rs"))
            .unwrap();
        t.write(mention.clone(), cx);
        t.attach("a.png", cx);

        t.go(&b, cx);
        assert_eq!(t.composer(cx), held("", &[]));
        t.write("for b", cx);
        t.attach("b.png", cx);

        t.go(&a, cx);
        let expected_a = InputContent::new("read @a.rs [Image #1] ")
            .with_token(5..10, InlineToken::new("a.rs", "@a.rs").with_label("a.rs"))
            .unwrap()
            .with_token(11..21, crate::composer::image_token(1))
            .unwrap();
        assert_eq!(t.composer(cx), held("read @a.rs [Image #1] ", &["a.png"]));
        t.app.read_with(cx, |app, cx| {
            let input = app.input.read(cx);
            // Both `@` and `[Image #1]` chips are back, and the cursor is at the end.
            assert_eq!(input.content(), expected_a);
            assert_eq!(input.selected_range(), 22..22);
        });
        t.go(&b, cx);
        assert_eq!(t.composer(cx), held("for b [Image #1] ", &["b.png"]));
    }

    #[gpui_kit::test]
    fn switching_twice_before_a_frame_mixes_nothing(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
        t.go(&a, cx);
        t.write("for a", cx);
        t.app.update(cx, |app, cx| {
            app.open_from_list(&b, cx);
            app.open_from_list(&a, cx);
            app.open_from_list(&b, cx);
        });
        t.draw(cx);
        assert_eq!(t.composer(cx), held("", &[]));
        t.go(&a, cx);
        assert_eq!(t.composer(cx), held("for a", &[]));
    }

    #[gpui_kit::test]
    fn a_parked_batch_keeps_its_text_notification_and_approval(cx: &mut TestAppContext) {
        use agentex_core::{AgentEvent::*, Decision};
        let (t, cx) = Fixture::open(cx);
        let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
        t.go(&a, cx);
        t.app.update(cx, |app, _| app.conv_mut().running = true);
        t.go(&b, cx);

        let (reply, mut answer) = tokio::sync::oneshot::channel();
        t.app.update(cx, |app, cx| {
            let token = app.parked(&a).unwrap().token;
            app.dispatch_batch(
                token,
                vec![
                    TextDelta("final text".into()),
                    PermissionRequest {
                        tool: "bash".into(),
                        summary: "test".into(),
                        diff: None,
                        allow_always: false,
                        project_rules: vec![],
                        reply,
                    },
                ],
                cx,
            );
            assert!(app.conv().pending.is_empty());
            assert_eq!(
                app.notifications.unread(&a),
                Some(crate::attention::Status::Question)
            );
        });
        t.go(&a, cx);
        t.app.update_in(cx, |app, window, cx| {
            assert!(matches!(app.conv().items.last(), Some(crate::Item::Assistant { text, .. }) if text == "final text"));
            assert!(!app.conv().pending.front().unwrap().allow_always);
            app.respond(Decision::Allow, window, cx);
        });
        assert_eq!(answer.try_recv().unwrap(), Decision::Allow);
    }

    #[gpui_kit::test]
    fn queue_edits_and_stop_preserve_each_draft(cx: &mut TestAppContext) {
        use agentex_core::{AgentEvent, SessionHandle};
        let (t, cx) = Fixture::open(cx);
        let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
        t.go(&a, cx);
        // Hold the session loop until all actions have been submitted.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (token, mut events) = t.app.update(cx, |app, _| {
            let conv = app.conv_mut();
            let agent = Agent::new(conv.provider.clone(), conv.cwd.clone());
            let (session, events) = SessionHandle::spawn(rt.handle(), agent);
            conv.session = session;
            conv.running = true;
            (conv.token, events)
        });
        for text in ["first", "second", "third"] {
            t.write(text, cx);
            if text == "first" {
                t.attach("first.png", cx);
            }
            t.app
                .update_in(cx, |app, window, cx| app.submit(window, cx));
        }
        t.draw(cx);
        t.app.update_in(cx, |app, window, cx| {
            let pending = app.conv().session.pending();
            assert_eq!(pending.len(), 3);
            // Enter sends into the running turn, images included.
            assert!(pending.iter().all(|p| p.mode == Followup::Guide));
            app.remove_queued(pending[1].id, cx);
            app.edit_queued(pending[0].id, window, cx);
            app.cancel_edit(cx);
            assert!(app.conv().editing.is_none());
            app.edit_queued(pending[0].id, window, cx);
            app.conv()
                .editing
                .as_ref()
                .unwrap()
                .1
                .update(cx, |s, cx| s.set_value("edited [Image #1]", window, cx));
            app.save_queued(cx);
            let pending = app.conv().session.pending();
            assert_eq!(pending[0].prompt.images.len(), 1);
            assert_eq!(pending[0].prompt.text, "edited [Image #1]");
            assert_eq!(pending[1].prompt.text, "third");
        });
        t.write("draft", cx);
        t.attach("draft.png", cx);
        t.app.update_in(cx, |app, window, cx| {
            crate::bind_keys(cx);
            app.input.update(cx, |input, cx| input.focus(window, cx));
        });
        t.draw(cx);
        cx.simulate_keystrokes("escape");
        t.app.update(cx, |app, cx| {
            assert!(app.conv().stopping && app.conv().running);
            app.dispatch(token, AgentEvent::TurnEnded, cx);
            assert!(app.conv().stopping);
        });
        t.go(&b, cx);
        t.write("other", cx);
        let batch = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let mut batch = Vec::new();
                loop {
                    let ev = events.recv().await.unwrap();
                    let done = matches!(ev, AgentEvent::CancelConfirmed);
                    batch.push(ev);
                    if done {
                        return batch;
                    }
                }
            })
            .await
            .unwrap()
        });
        t.app
            .update(cx, |app, cx| app.dispatch_batch(token, batch, cx));
        t.draw(cx);
        assert_eq!(t.composer(cx), held("other", &[]));
        t.go(&a, cx);
        assert_eq!(t.composer(cx), held("draft [Image #1] ", &["draft.png"]));
        t.app.update(cx, |app, cx| {
            assert!(!app.conv().stopping);
            assert_eq!(app.conv().recovered.len(), 2);
            assert!(app.conv().session.pending().is_empty());
            app.recover_prompt(0, cx);
        });
        t.draw(cx);
        assert_eq!(t.composer(cx), held("edited [Image #1]", &["first.png"]));
        t.app.update(cx, |app, cx| app.recover_prompt(0, cx));
        t.draw(cx);
        assert_eq!(t.composer(cx), held("draft [Image #1] ", &["draft.png"]));
    }

    /// A message the agent takes mid-turn moves from the pending rows to the
    /// transcript, with its images; one it gives back just goes.
    #[gpui_kit::test]
    fn a_message_joins_the_transcript_when_the_agent_takes_it(cx: &mut TestAppContext) {
        use agentex_core::AgentEvent;
        let (t, cx) = Fixture::open(cx);
        let a = t.saved_chat(cx);
        t.go(&a, cx);
        let draft = |text: &str, images| super::Draft::background(Some(text.into()), images);
        t.write("look", cx);
        t.attach("look.png", cx);
        t.app.update_in(cx, |app, window, cx| {
            let images = std::mem::take(&mut app.conv_mut().attachments);
            let conv = app.conv_mut();
            conv.running = true;
            conv.items
                .push(crate::Item::user("start".into(), Vec::new()));
            conv.turn_started = Some(std::time::Instant::now());
            conv.pending_attachments = vec![(1, draft("look", images)), (2, draft("no", vec![]))];
            let token = conv.token;
            // The session has neither: the agent took them already.
            app.edit_queued(1, window, cx);
            assert!(app.conv().editing.is_none(), "too late to edit");
            app.remove_queued(2, cx);
            assert_eq!(app.conv().pending_attachments.len(), 2);

            app.dispatch(token, AgentEvent::FollowupRemoved { id: 2 }, cx);
            let sent = AgentEvent::FollowupSent {
                reply_language: None,
                id: 1,
                text: "look".into(),
                guided: true,
            };
            app.dispatch(token, sent, cx);
            let conv = app.conv();
            assert!(conv.pending_attachments.is_empty() && conv.running);
            let [.., before, last] = &conv.items[..] else {
                panic!("two messages");
            };
            assert!(matches!(
                before,
                crate::Item::User {
                    elapsed: Some(_),
                    ..
                }
            ));
            assert!(
                matches!(last, crate::Item::User { text, images, elapsed: None, .. }
                    if text == "look" && images.len() == 1)
            );
        });
    }

    #[gpui_kit::test]
    fn a_parked_chat_keeps_its_draft(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
        t.go(&a, cx);
        t.write("for a", cx);
        t.attach("a.png", cx);
        t.app.update(cx, |app, _| app.conv_mut().running = true);
        t.go(&b, cx);
        t.write("for b", cx);

        // A message it had waiting comes back to it, not to the open chat.
        let token = t.app.read_with(cx, |app, _| app.parked(&a).unwrap().token);
        t.app.update(cx, |app, cx| {
            let dropped = agentex_core::AgentEvent::FollowupsDropped(vec![followup::Pending {
                id: 1,
                prompt: "waiting".to_string().into(),
                mode: Followup::Queue,
            }]);
            app.dispatch(token, dropped, cx);
        });
        t.draw(cx);
        assert_eq!(t.composer(cx), held("for b", &[]));
        t.go(&a, cx);
        assert_eq!(t.composer(cx), held("for a [Image #1] ", &["a.png"]));
        t.go(&b, cx);
        assert_eq!(t.composer(cx), held("for b", &[]));
    }

    #[gpui_kit::test]
    fn fresh_chats_keep_theirs_by_folder_and_kind(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let saved = t.saved_chat(cx);
        let project = t.app.read_with(cx, |app, _| app.conv().cwd.clone());
        t.write("local", cx);
        let new_worktree = |cx: &mut VisualTestContext| {
            t.app.update_in(cx, |app, window, cx| {
                app.new_worktree_task(Some(project.clone()), window, cx)
            });
            t.draw(cx);
        };
        new_worktree(cx);
        assert_eq!(t.composer(cx), held("", &[]));
        t.write("worktree", cx);
        t.attach("w.png", cx);

        t.go(&saved, cx);
        assert_eq!(t.composer(cx), held("", &[]));
        new_worktree(cx);
        assert_eq!(t.composer(cx), held("worktree [Image #1] ", &["w.png"]));
        t.app.update_in(cx, |app, window, cx| {
            app.new_task_in(Some(project.clone()), window, cx)
        });
        t.draw(cx);
        assert_eq!(t.composer(cx), held("local", &[]));
        // The composer's own switch is about the prompt being written.
        t.app.update(cx, |app, cx| app.set_worktree_mode(true, cx));
        t.draw(cx);
        assert_eq!(t.composer(cx), held("local", &[]));
    }

    #[gpui_kit::test]
    fn sending_clears_only_that_chats_draft(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let (a, b) = (t.saved_chat(cx), t.saved_chat(cx));
        t.go(&a, cx);
        t.write("for a", cx);
        t.go(&b, cx);
        t.write("for b", cx);
        t.attach("b.png", cx);
        t.app
            .update_in(cx, |app, window, cx| app.submit(window, cx));
        assert_eq!(t.composer(cx), held("", &[]));
        t.go(&a, cx);
        assert_eq!(t.composer(cx), held("for a", &[]));
        t.go(&b, cx);
        assert_eq!(t.composer(cx), held("", &[]));
    }

    #[gpui_kit::test]
    fn attaching_and_removing_images_inserts_and_renumbers_inline_refs(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let chat = t.saved_chat(cx);
        t.go(&chat, cx);

        // Attach two images into an empty composer.
        t.attach("one.png", cx);
        t.attach("two.png", cx);
        assert_eq!(
            t.composer(cx),
            held("[Image #1] [Image #2] ", &["one.png", "two.png"])
        );

        // Attach a third after some text.
        t.app.update_in(cx, |app, window, cx| {
            app.input
                .update(cx, |s, cx| s.insert("compare with", window, cx));
        });
        t.attach("three.png", cx);
        assert_eq!(
            t.composer(cx),
            held(
                "[Image #1] [Image #2] compare with [Image #3] ",
                &["one.png", "two.png", "three.png"],
            )
        );

        // Remove the first attachment: `[Image #1]` is removed and #2/#3 shift down.
        t.app.update_in(cx, |app, window, cx| {
            app.remove_attachment(0, window, cx);
        });
        assert_eq!(
            t.composer(cx),
            held(
                "[Image #1] compare with [Image #2] ",
                &["two.png", "three.png"],
            )
        );
        t.app.read_with(cx, |app, cx| {
            let tokens: Vec<_> = app
                .input
                .read(cx)
                .content()
                .tokens()
                .iter()
                .map(|s| (s.token().id().to_string(), s.token().text().to_string()))
                .collect();
            assert_eq!(
                tokens,
                vec![
                    ("image:1".to_string(), "[Image #1]".to_string()),
                    ("image:2".to_string(), "[Image #2]".to_string()),
                ]
            );
        });

        // Render a frame with attachments present to exercise thumbnail layout.
        t.draw(cx);

        // Removing the remaining attachments clears their tokens too.
        t.app.update_in(cx, |app, window, cx| {
            app.remove_attachment(1, window, cx);
            app.remove_attachment(0, window, cx);
        });
        assert_eq!(t.composer(cx), held("compare with", &[]));
    }

    #[gpui_kit::test]
    fn a_deleted_chat_takes_its_draft_along(cx: &mut TestAppContext) {
        let (t, cx) = Fixture::open(cx);
        let a = t.saved_chat(cx);
        t.go(&a, cx);
        t.write("for a", cx);
        t.app.update(cx, |app, cx| app.delete_session(&a, cx));
        t.draw(cx);
        assert_eq!(t.composer(cx), held("", &[]));
        t.app.read_with(cx, |app, _| {
            assert!(!app.drafts.contains_key(&DraftKey::Chat(a.clone())));
        });
    }
}
