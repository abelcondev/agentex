//! The composer: the prompt box, its attachments and controls.

use std::rc::Rc;

use agentex_core::breakdown::Breakdown;
use agentex_core::model_name::model_display_name;
use gpui_kit::component::{
    Side, Sizable as _, WindowExt as _,
    button::ButtonRounded,
    dialog::Dialog,
    hover_card::HoverCard,
    input::{InlineToken, InputContent, InputToken},
    menu::PopupMenu,
    progress::ProgressCircle,
};

use super::*;
use crate::icons::Lucide;
use crate::style::{IconSize, Palette, TypeExt};

/// An image waiting in the composer to go with the next prompt.
pub(crate) struct Attached {
    pub(crate) source: ImageSource,
    pub(crate) preview: Arc<Image>,
    /// File name, or "Pasted image".
    pub(crate) name: SharedString,
}

/// Prefix for inline image reference tokens (`image:1`, `image:2`, ...).
pub(crate) const IMAGE_TOKEN_PREFIX: &str = "image:";

/// The prompt text for the 1-based `num`-th attached image: `"[Image #1]"`.
pub(crate) fn image_ref_text(num: usize) -> String {
    format!("[Image #{num}]")
}

/// An inline token representing the 1-based `num`-th attached image.
pub(crate) fn image_token(num: usize) -> InlineToken {
    let text = image_ref_text(num);
    InlineToken::new(format!("{IMAGE_TOKEN_PREFIX}{num}"), text.clone()).with_label(text)
}

/// Parses a 0-based attachment index from an image token id (`"image:1"` -> `Some(0)`).
pub(crate) fn image_token_index(id: &str) -> Option<usize> {
    let num: usize = id.strip_prefix(IMAGE_TOKEN_PREFIX)?.parse().ok()?;
    num.checked_sub(1)
}

/// Finds all `[Image #N]` (1-based `N >= 1`) spans in `text` that do not
/// overlap `excluded` byte ranges (non-image inline tokens).
fn find_image_refs(
    text: &str,
    excluded: &[std::ops::Range<usize>],
) -> Vec<(std::ops::Range<usize>, usize)> {
    const PREFIX: &str = "[Image #";
    let mut matches = Vec::new();
    let mut search = 0;
    while let Some(rel) = text[search..].find(PREFIX) {
        let start = search + rel;
        let digits_start = start + PREFIX.len();
        let rest = &text[digits_start..];
        let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len > 0 && rest.as_bytes().get(digit_len) == Some(&b']') {
            let end = digits_start + digit_len + 1;
            let overlaps_excluded = excluded.iter().any(|r| start < r.end && r.start < end);
            if !overlaps_excluded
                && let Ok(num) = rest[..digit_len].parse::<usize>()
                && num >= 1
            {
                matches.push((start..end, num));
                search = end;
                continue;
            }
        }
        search = start + PREFIX.len();
    }
    matches
}

/// Removes `[Image #<removed_num>]` (and one adjacent space when appropriate)
/// and decrements every `[Image #K]` with `K > removed_num` to `[Image #(K-1)]`,
/// preserving all other inline tokens (e.g. `@file` mentions) and mapping
/// `cursor` to its updated byte offset.
pub(crate) fn remove_image_reference(
    content: &InputContent,
    removed_num: usize,
    cursor: usize,
) -> (InputContent, usize) {
    let text = content.text().as_ref();
    let non_image_ranges: Vec<std::ops::Range<usize>> = content
        .tokens()
        .iter()
        .filter(|span| !span.token().id().starts_with(IMAGE_TOKEN_PREFIX))
        .map(|span| span.range())
        .collect();

    #[derive(Debug)]
    enum Edit {
        Remove(std::ops::Range<usize>),
        Renumber {
            range: std::ops::Range<usize>,
            new_num: usize,
        },
    }

    impl Edit {
        fn range(&self) -> std::ops::Range<usize> {
            match self {
                Self::Remove(r) => r.clone(),
                Self::Renumber { range, .. } => range.clone(),
            }
        }
    }

    let refs = find_image_refs(text, &non_image_ranges);
    let mut edits: Vec<Edit> = Vec::new();
    let mut prev_end = 0usize;
    for (range, num) in refs {
        if num == removed_num {
            let bytes = text.as_bytes();
            let space_before = range.start > prev_end
                && bytes[range.start - 1] == b' '
                && !non_image_ranges
                    .iter()
                    .any(|r| r.contains(&(range.start - 1)));
            let space_after = range.end < bytes.len()
                && bytes[range.end] == b' '
                && !non_image_ranges.iter().any(|r| r.contains(&range.end));
            let del = if space_before && space_after && range.end + 1 == bytes.len() {
                (range.start - 1)..(range.end + 1)
            } else if space_after {
                range.start..(range.end + 1)
            } else if space_before {
                (range.start - 1)..range.end
            } else {
                range
            };
            prev_end = del.end;
            edits.push(Edit::Remove(del));
        } else if num > removed_num {
            prev_end = range.end;
            edits.push(Edit::Renumber {
                range,
                new_num: num - 1,
            });
        }
    }

    if edits.is_empty() {
        return (content.clone(), cursor.min(text.len()));
    }

    // Build the new string and collect new/shifted token spans.
    let mut new_text = String::with_capacity(text.len());
    let mut new_tokens: Vec<(std::ops::Range<usize>, InlineToken)> = Vec::new();
    let mut segments: Vec<(std::ops::Range<usize>, usize, usize)> = Vec::new();
    let mut pos = 0usize;

    for edit in &edits {
        let r = edit.range();
        if r.start > pos {
            let out_start = new_text.len();
            new_text.push_str(&text[pos..r.start]);
            segments.push((pos..r.start, out_start, new_text.len()));
        }
        let out_start = new_text.len();
        match edit {
            Edit::Remove(_) => {}
            Edit::Renumber { new_num, .. } => {
                let tok = image_token(*new_num);
                new_text.push_str(tok.text().as_ref());
                let out_end = new_text.len();
                new_tokens.push((out_start..out_end, tok));
            }
        }
        segments.push((r.clone(), out_start, new_text.len()));
        pos = r.end;
    }
    if pos < text.len() {
        let out_start = new_text.len();
        new_text.push_str(&text[pos..]);
        segments.push((pos..text.len(), out_start, new_text.len()));
    }

    let new_text_len = new_text.len();
    let map_offset = |old: usize| -> usize {
        for (old_r, new_start, new_end) in &segments {
            if old <= old_r.start {
                return *new_start;
            }
            if old < old_r.end {
                let len_old = old_r.end - old_r.start;
                let len_new = new_end - new_start;
                if len_old == len_new {
                    return new_start + (old - old_r.start);
                }
                return *new_end;
            }
        }
        new_text_len
    };

    // Preserve all original tokens that did not overlap any edit.
    for span in content.tokens() {
        let r = span.range();
        let overlaps = edits.iter().any(|e| {
            let er = e.range();
            r.start < er.end && er.start < r.end
        });
        if !overlaps {
            let ns = map_offset(r.start);
            let ne = map_offset(r.end);
            if ns < ne && new_text.get(ns..ne) == Some(span.token().text().as_ref()) {
                new_tokens.push((ns..ne, span.token().clone()));
            }
        }
    }

    new_tokens.sort_by_key(|(r, _)| r.start);
    let mut updated = InputContent::new(new_text);
    for (r, tok) in new_tokens {
        if let Ok(next) = updated.clone().with_token(r, tok) {
            updated = next;
        }
    }
    let new_cursor = map_offset(cursor.min(text.len())).min(updated.text().len());
    (updated, new_cursor)
}

/// Builds the lightbox preview dialog for an attachment or a local file.
fn attachment_preview_dialog(
    dialog: Dialog,
    num: Option<usize>,
    name: &SharedString,
    preview: gpui_kit::ImageSource,
    window: &Window,
    cx: &App,
) -> Dialog {
    let p = style::palette(cx);
    let viewport = window.viewport_size();
    let dialog_w = (viewport.width - px(96.)).clamp(px(360.), px(880.));
    let max_img_h = (viewport.height - px(200.)).clamp(px(220.), px(640.));
    let max_img_w = (dialog_w - px(48.)).max(px(240.));

    let header = h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .pb_2()
        .border_b_1()
        .border_color(p.hairline)
        .when_some(num, |header, num| {
            header.child(
                div()
                    .flex_none()
                    .px_1p5()
                    .py(px(2.))
                    .rounded(style::RADIUS_XS)
                    .bg(p.sunken)
                    .border_1()
                    .border_color(p.hairline_strong)
                    .font_family(cx.theme().mono_font_family.clone())
                    .type_style(style::CAPTION)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.ink_2)
                    .child(format!("#{num}")),
            )
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .type_style(style::TITLE)
                .text_color(p.ink)
                .child(name.clone()),
        )
        .child(
            sidebar::icon_button("attachment-preview-close", IconName::Close, "Close (Esc)")
                .tab_stop(false)
                .on_click(|_, window, cx| window.close_dialog(cx)),
        );

    let body = div()
        .w_full()
        .p_2()
        .rounded(style::RADIUS_MD)
        .bg(p.sunken)
        .border_1()
        .border_color(p.hairline)
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .child(
            img(preview)
                .max_w(max_img_w)
                .max_h(max_img_h)
                .rounded(style::RADIUS_SM)
                .object_fit(ObjectFit::Contain),
        );

    dialog
        .centered()
        .width(dialog_w)
        .close_button(false)
        .overlay(true)
        .overlay_closable(true)
        .keyboard(true)
        .title(header)
        .child(body)
}

impl AgentexApp {
    /// Inserts `[Image #num]` as an inline token at the composer's cursor,
    /// adding surrounding spaces only when adjacent text is not whitespace.
    pub(crate) fn insert_image_reference(
        &mut self,
        num: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let token = image_token(num);
        self.input.update(cx, |s, cx| {
            let text = s.value().to_string();
            let range = s.selected_range();
            let start = range.start.min(text.len());
            let end = range.end.min(text.len());
            let need_leading = start > 0
                && text[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_whitespace());
            let need_trailing = text[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_whitespace());

            if need_leading {
                s.replace(" ", window, cx);
            }
            if s.replace_with_token(token.clone(), window, cx).is_err() {
                s.replace(token.text().to_string(), window, cx);
            }
            if need_trailing {
                s.insert(" ", window, cx);
            }
        });
    }

    /// Removes the `index`-th attachment, removes its `[Image #N]` reference
    /// from the composer if present, and renumbers any higher references.
    pub(crate) fn remove_attachment(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.conv().attachments.len() {
            return;
        }
        self.conv_mut().attachments.remove(index);
        let removed_num = index + 1;
        let content = self.input.read(cx).content();
        let old_cursor = self.input.read(cx).selected_range().end;
        let (updated, new_cursor) = remove_image_reference(&content, removed_num, old_cursor);
        if updated != content {
            self.input.update(cx, |s, cx| {
                s.set_value(updated, window, cx);
                s.set_selected_range(new_cursor..new_cursor, cx);
            });
        }
        cx.notify();
    }

    pub(crate) fn open_image_file(
        &self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Always read again on click, even if a thumbnail is already visible.
        cx.remove_asset::<transcript::Thumbnail>(&path);
        let name = SharedString::from(
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        );
        let load = cx.background_spawn(async move { transcript::file_image(&path, 1760, 1280) });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(image) = load.await {
                let _ = this.update_in(cx, |_, window, cx| {
                    // The dialog owns the texture until its last frame is gone.
                    let image = cx.new(|cx| {
                        cx.on_release(|image: &mut Arc<RenderImage>, cx| {
                            cx.drop_image(image.clone(), None);
                        })
                        .detach();
                        image
                    });
                    window.open_dialog(cx, move |dialog, window, cx| {
                        attachment_preview_dialog(
                            dialog,
                            None,
                            &name,
                            image.read(cx).clone().into(),
                            window,
                            cx,
                        )
                    });
                });
            }
        })
        .detach();
    }

    /// Opens the click-to-enlarge lightbox modal for the `index`-th attachment.
    pub(crate) fn open_attachment_preview(
        &self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(attached) = self.conv().attachments.get(index) else {
            return;
        };
        let num = index + 1;
        let name = attached.name.clone();
        let preview = attached.preview.clone();
        window.open_dialog(cx, move |dialog, window, cx| {
            attachment_preview_dialog(dialog, Some(num), &name, preview.clone().into(), window, cx)
        });
    }

    pub(crate) fn render_attachments(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.conv().attachments.is_empty() {
            return None;
        }
        let p = style::palette(cx);
        let mono = cx.theme().mono_font_family.clone();
        Some(
            h_flex()
                .id("attachments")
                .flex_wrap()
                .gap_2p5()
                .px_2()
                .pt_1()
                .children(self.conv().attachments.iter().enumerate().map(|(i, a)| {
                    let num = i + 1;
                    let tip: SharedString = format!("{} — Click to preview", a.name).into();
                    div()
                        .relative()
                        .size(px(64.))
                        .flex_none()
                        .child(
                            div()
                                .id(("attachment", i))
                                .relative()
                                .size_full()
                                .rounded(style::RADIUS_MD)
                                .overflow_hidden()
                                .bg(p.sunken)
                                .border_1()
                                .border_color(p.hairline_strong)
                                .hover(|s| s.border_color(p.muted))
                                .cursor_pointer()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(tip.clone()).build(window, cx)
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_attachment_preview(i, window, cx);
                                }))
                                .child(
                                    img(a.preview.clone())
                                        .size_full()
                                        .object_fit(ObjectFit::Cover),
                                )
                                // `#1`, `#2`, ... badge with frosted dark scrim so it stays
                                // legible over both bright and dark images in either theme.
                                .child(
                                    div()
                                        .absolute()
                                        .bottom(px(4.))
                                        .left(px(4.))
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(style::RADIUS_XS)
                                        .bg(hsla(0., 0., 0.05, 0.72))
                                        .border_1()
                                        .border_color(hsla(0., 0., 1., 0.16))
                                        .font_family(mono.clone())
                                        .text_size(px(10.5))
                                        .line_height(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(hsla(0., 0., 1., 0.95))
                                        .child(format!("#{num}")),
                                ),
                        )
                        .child(
                            div()
                                .id(("attachment-remove", i))
                                .absolute()
                                .top(px(-6.))
                                .right(px(-6.))
                                .size(px(18.))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(p.overlay)
                                .border_1()
                                .border_color(p.hairline_strong)
                                .text_color(p.muted)
                                .hover(|s| s.bg(p.ink).text_color(p.on_primary).border_color(p.ink))
                                .cursor_pointer()
                                .tooltip(|window, cx| {
                                    Tooltip::new("Remove attachment").build(window, cx)
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.remove_attachment(i, window, cx);
                                }))
                                .child(Icon::new(Lucide::X).size(px(11.))),
                        )
                })),
        )
    }
}

fn composer_mode_info(mode: Mode, protected: bool) -> (&'static str, &'static str, Lucide) {
    let (title, description, icon) = mode_info(mode);
    let description = match (protected, mode) {
        (true, Mode::Bypass) => "Auto-approve even destructive commands.",
        (true, Mode::Plan) => "Plan changes for a worktree.",
        (true, _) => "Confirm destructive commands.",
        _ => description,
    };
    (title, description, icon)
}

fn mode_tooltip(mode: Mode, protected: bool) -> String {
    let (title, description, _) = composer_mode_info(mode, protected);
    let mut tip = format!("{title} (Shift+Tab)\n{description}");
    if protected {
        tip.push_str("\nLocal checkout protected in every mode. Use a worktree for code changes.\nProject setting in Settings > Permissions > Local checkout");
    }
    tip
}

/// How ZCode names and describes each permission mode in its menu.
pub(crate) fn mode_info(mode: Mode) -> (&'static str, &'static str, Lucide) {
    match mode {
        Mode::Plan => ("Plan mode", "Plan before editing.", Lucide::Lightbulb),
        Mode::Default => (
            "Ask before changes",
            "Ask before file changes and commands.",
            Lucide::Hand,
        ),
        Mode::AcceptEdits => (
            "Accept edits",
            "Edit files without asking; ask before commands.",
            Lucide::ShieldCheck,
        ),
        Mode::Bypass => (
            "Full access",
            "Auto-approve permitted tool calls.",
            Lucide::Shield,
        ),
    }
}

/// The order the mode menu lists them in, as ZCode does.
/// The conversation's width from which the composer's mode and model show
/// their labels; below it they are icons only.
pub(crate) const LABELS_FROM: f32 = 480.;
/// The width from which the context's tokens and share show beside its ring:
/// below it they would squeeze the project's and the branch's names.
const CONTEXT_LABEL_FROM: f32 = LABELS_FROM + 80.;
/// What the icons-only composer needs across: attach, mode, model and send,
/// under a strip with the project, its branch and two icons, with the card's
/// and the column's padding.
pub(crate) const ICONS_ONLY_MIN: f32 = 280.;

pub(crate) const MODE_MENU: [Mode; 4] =
    [Mode::Plan, Mode::Default, Mode::AcceptEdits, Mode::Bypass];

/// Height of the home screen under its greeting, in the lowest window: the
/// stack with both cards, one of them open on a row or so, and the header.
const HOME_STACK: f32 = 346.;
/// The window's height from which the home screen's greeting fits over the
/// stack's cards.
const HOME_GREETING_FROM: f32 = 640.;

/// The room left under the home screen's composer in a window `viewport`
/// tall. It depends on nothing else, so the composer never moves.
fn home_foot(viewport: Pixels) -> Pixels {
    (viewport * 0.4).min(viewport - px(HOME_STACK)).max(px(16.))
}

/// Where the slash and `@` popup goes, and how tall its list gets: over the
/// composer, or under it on the home screen while there is room.
fn popup_place(home: bool, viewport: Pixels) -> popup::Place {
    if !home {
        return popup::Place::Over(px(320.));
    }
    let foot = home_foot(viewport);
    // Under the list, its hint line and the gap to the composer.
    let most = px(240.);
    if foot >= px(200.) {
        popup::Place::Under((foot - px(44.)).min(most))
    } else {
        popup::Place::Over((viewport - foot - px(190.)).clamp(px(96.), most))
    }
}

/// The home screen's greeting for the hour of day.
pub(crate) fn greeting(hour: u32) -> &'static str {
    match hour {
        5..12 => "Morning, what are we building?",
        12..18 => "Afternoon, what's next?",
        _ => "Evening, nice work today",
    }
}

impl AgentexApp {
    /// Opens a file picker; images are attached, other files typed in.
    pub(crate) fn pick_attachments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.drop_paths(&ExternalPaths(paths.into()), window, cx)
                });
            }
        })
        .detach();
    }

    /// Switches the session's mode, at once even while a turn runs.
    pub(crate) fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        self.switch_mode(mode);
        cx.notify();
    }

    pub(crate) fn switch_mode(&mut self, mode: Mode) {
        self.conv_mut().mode = mode;
        self.conv().session.send(Command::SetMode(mode));
        // Full access answers the tool calls waiting for the user: that is
        // what switching to it means. (The session answers them too, and
        // those another mode allows; see `drop_answered_cards`.)
        if mode == Mode::Bypass {
            let mut kept = std::collections::VecDeque::new();
            for p in self.conv_mut().pending.drain(..) {
                match p.reply {
                    PermissionReply::Tool(reply) => {
                        let _ = reply.send(Decision::Allow);
                    }
                    PermissionReply::HookTrust(_) => kept.push_back(p),
                }
            }
            self.conv_mut().pending = kept;
            self.conv_mut().card_row = 0;
        }
        self.drop_answered_cards();
    }

    /// Drops the permission cards nobody waits for any more: the session
    /// answered them (a mode switch allowed the call) or stopped waiting.
    pub(crate) fn drop_answered_cards(&mut self) {
        self.conv_mut().drop_answered_cards();
    }

    /// Switches to another provider's model, as `/model <provider>` does.
    pub(crate) fn switch_model(&mut self, provider: &str, cx: &mut Context<Self>) {
        if let Ok(c) = Config::load() {
            self.config = c;
        }
        let r = slash::model(&self.config, &self.conv().provider, provider);
        if let Some(p) = r.switch {
            if let Ok(c) = Config::load() {
                self.config = c;
            }
            self.conv_mut().provider = p.clone();
            self.conv().session.send(Command::SetProvider(p));
        }
        // Only warnings are worth a line in the transcript.
        if r.text.contains("Warning") {
            self.conv_mut().items.push(Item::Notice(r.text));
        }
        cx.notify();
    }

    /// Sets the reasoning effort, as `/effort <level>` does.
    pub(crate) fn switch_effort(&mut self, level: &str, cx: &mut Context<Self>) {
        let r = slash::effort(&self.conv().provider, level);
        if let Some(p) = r.switch {
            if let Ok(c) = Config::load() {
                self.config = c;
            }
            self.conv_mut().provider = p.clone();
            self.conv().session.send(Command::SetProvider(p));
        }
        if r.text.contains("Warning") {
            self.conv_mut().items.push(Item::Notice(r.text));
        }
        cx.notify();
    }

    /// The transcript and, under it, the cards and the composer; with no
    /// messages yet, the home screen: a greeting over a centered composer.
    pub(crate) fn render_conversation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let conversation = self.conversation_width(window);
        // Below this the mode and model labels no longer fit: icons only.
        let narrow = conversation < LABELS_FROM;
        let home = self.conv().items.is_empty() && !self.conv().running;
        let placeholder = if home {
            "Ask agentex anything, / for commands"
        } else if self.conv().turn_active() {
            if self.conv().provider.api.joins_turns() {
                "Enter to send to the working agent · Esc to stop"
            } else {
                "Enter to send when the turn ends · Esc to stop"
            }
        } else {
            "Ask for follow-up changes"
        };
        if self.placeholder != placeholder {
            self.placeholder = placeholder;
            self.input
                .update(cx, |s, cx| s.set_placeholder(placeholder, window, cx));
        }
        if home {
            let viewport = window.viewport_size().height;
            return v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                // From the bottom up, so what opens over the composer, or
                // grows in it, never moves its foot.
                .justify_end()
                .px_6()
                .pb(home_foot(viewport))
                .when(
                    // An open card has the greeting's room for its list.
                    !self.has_cards() || (viewport >= px(HOME_GREETING_FROM) && !self.card_open()),
                    |d| {
                        d.child(
                            div()
                                .flex_none()
                                .pb_8()
                                .type_style(style::DISPLAY)
                                .child(greeting(chrono::Timelike::hour(&chrono::Local::now()))),
                        )
                    },
                )
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(720.))
                        .min_h_0()
                        .gap_2()
                        .children(self.render_ask(window, cx))
                        .children(self.render_worktree_status(&style::palette(cx)))
                        .child(self.render_composer(true, narrow, window, cx)),
                )
                .into_any_element();
        }
        self.sync_active_transcript();
        let p = style::palette(cx);
        let at_bottom = self.at_bottom();
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                div()
                    .relative()
                    .overflow_hidden()
                    .flex_1()
                    // In a low window an open card's list gives way first.
                    .min_h(px(if self.card_open() && !self.tight(window) {
                        64.
                    } else {
                        0.
                    }))
                    .w_full()
                    .child(
                        self.transcript_view
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    )
                    .when(!at_bottom, |area| {
                        area.child(
                            h_flex()
                                .absolute()
                                .debug_selector(|| "arrow".into())
                                .bottom_3()
                                .left_0()
                                .right_0()
                                .justify_center()
                                .child(
                                    Button::new("scroll-to-bottom")
                                        .icon(IconName::ArrowDown)
                                        .size(px(30.))
                                        .rounded(ButtonRounded::Size(px(15.)))
                                        .ghost()
                                        .bg(p.raised)
                                        .shadow(p.raised_shadow())
                                        .tooltip("Scroll to bottom")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.scroll_to_bottom();
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_h_0()
                    .max_w(style::CONTENT_WIDTH + px(64.))
                    .mx_auto()
                    .px_8()
                    .pb_4()
                    .gap_2()
                    .children(self.render_todos(cx))
                    .children(self.render_ask(window, cx))
                    // A conversation from History is only read: a note
                    // takes the composer's place.
                    .map(|col| match self.render_history_note(&p, cx) {
                        Some(note) => col.child(note),
                        None => col.child(self.render_composer(false, narrow, window, cx)),
                    }),
            )
            .into_any_element()
    }

    /// The composer: the messages that wait, then its stack of cards (see
    /// [`crate::composer_stack`]) around the prompt's field: a `raised` card
    /// (`radius-xl`, `shadow-raised`, no border; the ring lifts to
    /// `hairline-strong` while it has the keys) with the prompt and, under
    /// it, the attach button, access, model and send. On the home screen it
    /// works on the project picked in the sidebar's switcher.
    fn render_composer(
        &self,
        home: bool,
        narrow: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = style::palette(cx);
        let context_label = self.conversation_width(window) >= CONTEXT_LABEL_FROM;
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        let this = cx.entity().downgrade();
        let context = if self.popup_open() {
            format!("{COMPOSER_CONTEXT} {POPUP_CONTEXT}")
        } else {
            COMPOSER_CONTEXT.to_string()
        };
        let card = v_flex()
            .w_full()
            .rounded(style::RADIUS_XL)
            .bg(p.raised)
            .shadow(if focused {
                p.raised_focus_shadow()
            } else {
                p.raised_shadow()
            })
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.drop_paths(paths, window, cx)
            }))
            .child(
                v_flex()
                    .px_2()
                    .pt(px(14.))
                    .pb_2()
                    .gap(px(10.))
                    .children(self.render_attachments(cx))
                    .child(
                        div().px_2().text_size(px(14.)).line_height(px(22.)).child(
                            Textarea::new(&self.input)
                                .appearance(false)
                                .token(|token, _, _| {
                                    if token.token().id().starts_with(IMAGE_TOKEN_PREFIX) {
                                        InputToken::new(token).icon(Lucide::Image)
                                    } else {
                                        InputToken::new(token)
                                    }
                                })
                                .on_token_click({
                                    let this = this.clone();
                                    move |ev, window, cx| {
                                        if let Some(ix) = image_token_index(ev.token().id()) {
                                            let _ = this.update(cx, |this, cx| {
                                                this.open_attachment_preview(ix, window, cx);
                                            });
                                        }
                                    }
                                })
                                .on_paste(move |item, window, cx| {
                                    this.update(cx, |this, cx| this.paste(item, window, cx))
                                        .unwrap_or(false)
                                }),
                        ),
                    )
                    .child(self.render_composer_bar(&p, narrow, window, cx)),
            );
        let field = div()
            .key_context(context.as_str())
            .relative()
            .w_full()
            .child(card)
            .children(self.render_popup(popup_place(home, window.viewport_size().height), cx));
        v_flex()
            .w_full()
            .map(|d| match self.tight(window) {
                true => d.flex_none(),
                false => d.min_h_0(),
            })
            .gap_2()
            .children(self.render_continuations(cx))
            .children(self.render_queue(cx))
            .child(self.render_stack(field, home, narrow, context_label, window, cx))
    }

    /// The conversation's own width: the main panel, less the drawer when it
    /// sits beside it.
    pub(crate) fn conversation_width(&self, window: &Window) -> f32 {
        match self.drawer_fit(window) {
            Some(side::DrawerFit::Beside { conversation, .. }) => conversation,
            _ => self.panel_width(window),
        }
    }

    /// The row under the prompt.
    fn render_composer_bar(
        &self,
        p: &Palette,
        narrow: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let mode = self.conv().mode;
        let (title, _, icon) = mode_info(mode);
        let protected = self.local_read_only();
        let tooltip = mode_tooltip(mode, protected);
        let mode_menu = chip(Button::new("mode"))
            .child(chip_body(icon, (!narrow).then(|| title.into())))
            .when(narrow, icon_chip)
            .dropdown_caret(!narrow)
            // Tool calls run without asking: keep that in sight.
            .when(mode == Mode::Bypass, |b| b.text_color(p.ember))
            .tooltip(tooltip)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, {
                let this = this.clone();
                move |menu, _, cx| {
                    let faint = style::palette(cx).muted;
                    let mut menu = menu.check_side(Side::Right).min_w(px(300.));
                    if protected {
                        menu = menu.item(
                            PopupMenuItem::new("Local checkout protected in every mode")
                                .icon(Icon::new(Lucide::PencilOff).medium())
                                .disabled(true),
                        );
                    }
                    for m in MODE_MENU {
                        let this = this.clone();
                        let (title, description, icon) = composer_mode_info(m, protected);
                        menu = menu.item(
                            PopupMenuItem::element(move |_, _| {
                                v_flex()
                                    .w_full()
                                    .py_0p5()
                                    .child(div().text_sm().child(title))
                                    .child(div().text_xs().text_color(faint).child(description))
                            })
                            .icon(Icon::new(icon).medium().text_color(faint))
                            .checked(m == mode)
                            .on_click(move |_, _, cx| {
                                let _ = this.update(cx, |this, cx| this.set_mode(m, cx));
                            }),
                        );
                    }
                    menu
                }
            });
        let mode_menu = shrink_button(mode_menu, narrow);
        let model_label = model_label(&self.conv().provider);
        let model_name = model_display_name(&self.conv().provider, &self.conv().provider.model);
        let effort = self.conv().provider.effort.as_deref().map(effort_label);
        let viewport_width: f32 = window.viewport_size().width.into();
        let model_trigger = chip(Button::new("model"))
            .when(narrow, |b| {
                icon_chip(b.child(chip_body(Lucide::Brain, None)))
            })
            .when(!narrow, |b| {
                // The model in ink, its effort a step quieter.
                b.child(
                    h_flex()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(p.ink)
                                .child(model_name),
                        )
                        .children(effort.map(|e| div().flex_none().text_color(p.muted).child(e))),
                )
            })
            .dropdown_caret(!narrow)
            .tooltip(format!("{model_label} — Model and reasoning effort"));
        let model_menu = shrink_button(
            Popover::new("composer-model-picker")
                .anchor(Anchor::BottomRight)
                .open(self.model_picker_open)
                .p_0()
                .overflow_hidden()
                .bg(p.overlay)
                .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                    this.model_picker_open = *open;
                    if *open {
                        if let Ok(c) = Config::load() {
                            this.config = c;
                        }
                        this.model_provider_filter = None;
                        if let Some(input) = &this.model_search {
                            input.update(cx, |input, cx| {
                                input.set_value(String::new(), window, cx);
                                input.focus(window, cx);
                            });
                        }
                    }
                    cx.notify();
                }))
                .trigger(model_trigger)
                .when(self.model_picker_open, |pop| {
                    pop.child(self.render_model_picker(p, viewport_width, cx))
                }),
            narrow,
        );
        let can_send = !self.conv().stopping
            && (!self.input.read(cx).value().trim().is_empty()
                || !self.conv().attachments.is_empty());
        let active = self.conv().turn_active();
        let stop = if self.conv().stopping {
            Some(
                div()
                    .text_sm()
                    .text_color(p.muted)
                    .child("Stopping…")
                    .into_any_element(),
            )
        } else if active {
            let session = self.conv().session.clone();
            // ZCode's stop: a small filled square in the round button.
            Some(
                div()
                    .id("stop")
                    .size(style::BUTTON_HEIGHT)
                    .shadow(p.primary_shadow())
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .cursor_pointer()
                    .bg(p.primary)
                    .hover(|d| d.opacity(0.9))
                    .child(div().size(px(10.)).rounded(px(2.)).bg(p.on_primary))
                    // Read on hover: Claude Code's background tasks start and
                    // end without a redraw of the composer.
                    .tooltip(move |window, cx| {
                        Tooltip::new(stop_tooltip(&session.stop_ends())).build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                    .into_any_element(),
            )
        } else {
            None
        };
        let send = Button::new("send")
            .icon(IconName::ArrowUp)
            .rounded(ButtonRounded::Size(px(15.)))
            // Medium: a 16px arrow in the 30px round button.
            .size(style::BUTTON_HEIGHT)
            .when(can_send, |b| b.primary().shadow(p.primary_shadow()))
            .when(!can_send, |b| {
                b.ghost()
                    .disabled(true)
                    .bg(p.disabled_send_bg())
                    .text_color(p.faint)
            })
            .tooltip(if active {
                if self.conv().provider.api.joins_turns() {
                    "Send at the agent's next step (Enter)"
                } else {
                    "Send when the turn ends (Enter)"
                }
            } else {
                "Send (Enter)"
            })
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)))
            .into_any_element();
        h_flex()
            .w_full()
            .min_w_0()
            .gap(px(2.))
            .child(
                // A chip's height, with the 16px icon of a button.
                sidebar::icon_button("attach", Lucide::Paperclip, "Attach images or files")
                    .size(style::BUTTON_SM_HEIGHT)
                    .rounded(style::RADIUS_SM)
                    .on_click(cx.listener(|this, _, window, cx| this.pick_attachments(window, cx))),
            )
            .child(mode_menu)
            .child(div().flex_1().min_w_0())
            .child(model_menu)
            .children(stop)
            .when(can_send || (!active && !self.conv().stopping), |bar| {
                bar.child(send)
            })
    }

    /// How full the context is: a ring, its tokens and share beside it where
    /// they fit, and the breakdown on hover.
    pub(crate) fn render_context_usage(
        &self,
        narrow: bool,
        context_label: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let info = ContextInfo {
            used: self.conv().context_tokens,
            window: self
                .conv()
                .context_window
                .unwrap_or(self.conv().provider.context_window)
                .max(1),
            breakdown: self.conv().context_breakdown,
            usage: self.conv().usage,
        };
        let pct = info.fraction() * 100.;
        if narrow {
            div()
                .id("context-ring-trigger")
                .flex_none()
                .child(
                    Icon::new(Lucide::CircleGauge)
                        .small()
                        .text_color(if pct >= 80. { p.ember } else { p.faint }),
                )
                .tooltip(move |window, cx| {
                    Tooltip::new(format!("Context: {:.0}% used", pct)).build(window, cx)
                })
                .into_any_element()
        } else {
            HoverCard::new("context-usage")
                .anchor(Anchor::BottomRight)
                .open_delay(std::time::Duration::from_millis(100))
                .close_delay(std::time::Duration::from_millis(150))
                .trigger(
                    h_flex()
                        .id("context-ring-trigger")
                        .flex_none()
                        .px_1()
                        .gap(px(6.))
                        .child(
                            ProgressCircle::new("context-ring")
                                .value(pct)
                                .size(px(14.))
                                .color(if pct >= 80. { p.ember } else { p.faint }),
                        )
                        .children(info.label().filter(|_| context_label).map(|label| {
                            div()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .text_color(p.muted)
                                .whitespace_nowrap()
                                .child(label)
                        })),
                )
                .content(move |_, _, cx| context_card(&info, cx))
                .into_any_element()
        }
    }

    /// Two-pane model and reasoning effort popover: a compact vertical
    /// provider filter rail, a searchable model list, and a reasoning effort
    /// pane for the active model. On narrow windows, the reasoning pane stacks
    /// cleanly below the model list.
    fn render_model_picker(
        &self,
        p: &Palette,
        viewport_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let choices = model_choices(&self.config, &self.conv().provider);
        let providers = provider_tabs(&choices);
        let query = self
            .model_search
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();
        let active_provider = self
            .model_provider_filter
            .as_deref()
            .filter(|id| providers.iter().any(|tab| tab.id == *id));
        let filtered = filter_model_choices(&choices, active_provider, &query);
        let efforts = self.conv().provider.efforts();
        let current_effort = self.conv().provider.effort.clone();
        let selected_name = model_display_name(&self.conv().provider, &self.conv().provider.model);
        let wide = viewport_width >= MODEL_PICKER_WIDE_FROM;

        let rail = v_flex()
            .w(px(MODEL_RAIL_WIDTH))
            .flex_none()
            .h_full()
            .bg(p.sunken)
            .border_r_1()
            .border_color(p.hairline)
            .py_2()
            .px(px(6.))
            .gap_1()
            .items_center()
            .child(
                div()
                    .id("model-rail-all")
                    .size(style::ICON_BUTTON)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(style::RADIUS_SM)
                    .cursor_pointer()
                    .when(active_provider.is_none(), |d| {
                        d.bg(p.selected).text_color(p.ink)
                    })
                    .when(active_provider.is_some(), |d| {
                        d.text_color(p.muted)
                            .hover(|d| d.bg(p.hover).text_color(p.ink))
                    })
                    .tooltip(|window, cx| Tooltip::new("All providers").build(window, cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model_provider_filter = None;
                        cx.notify();
                    }))
                    .child(Icon::new(Lucide::Sparkles).small()),
            )
            .when(!providers.is_empty(), |rail| {
                rail.child(div().w(px(20.)).h(px(1.)).my(px(2.)).bg(p.hairline))
                    .child(
                        div()
                            .id("model-rail-providers")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .child(v_flex().w_full().items_center().gap_1().children(
                                providers.iter().enumerate().map(|(ix, tab)| {
                                    let is_selected = active_provider == Some(tab.id.as_str());
                                    let has_current = tab.id == self.conv().provider.name;
                                    let provider_id = tab.id.clone();
                                    let tip = format!(
                                        "{} ({} {})",
                                        tab.label,
                                        tab.count,
                                        if tab.count == 1 { "model" } else { "models" }
                                    );
                                    div()
                                        .id(("model-rail-provider", ix))
                                        .relative()
                                        .size(style::ICON_BUTTON)
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(style::RADIUS_SM)
                                        .cursor_pointer()
                                        .when(is_selected, |d| d.bg(p.selected).text_color(p.ink))
                                        .when(!is_selected, |d| {
                                            d.text_color(if has_current {
                                                p.ink_2
                                            } else {
                                                p.muted
                                            })
                                            .hover(|d| d.bg(p.hover).text_color(p.ink))
                                        })
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(tip.clone()).build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.model_provider_filter =
                                                if this.model_provider_filter.as_deref()
                                                    == Some(provider_id.as_str())
                                                {
                                                    None
                                                } else {
                                                    Some(provider_id.clone())
                                                };
                                            cx.notify();
                                        }))
                                        .child({
                                            let monogram = tab.monogram.clone();
                                            div()
                                                .debug_selector({
                                                    let monogram = monogram.clone();
                                                    move || {
                                                        format!("picker-tab-monogram-{monogram}")
                                                    }
                                                })
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(monogram)
                                        })
                                        .when(has_current && !is_selected, |d| {
                                            d.child(
                                                div()
                                                    .absolute()
                                                    .bottom(px(3.))
                                                    .right(px(3.))
                                                    .size(px(4.))
                                                    .rounded_full()
                                                    .bg(p.muted),
                                            )
                                        })
                                }),
                            )),
                    )
            });

        let model_pane = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                h_flex()
                    .h(px(36.))
                    .flex_none()
                    .px_2()
                    .items_center()
                    .border_b_1()
                    .border_color(p.hairline)
                    .children(self.model_search.as_ref().map(|input| {
                        Input::new(input)
                            .small()
                            .appearance(false)
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small().text_color(p.faint))
                    })),
            )
            .child(
                div()
                    .id("model-picker-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.model_scroll)
                    .vertical_scrollbar(&self.model_scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .p(px(6.))
                            .gap(px(2.))
                            .when(filtered.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .w_full()
                                        .py_6()
                                        .px_3()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .type_style(style::CAPTION)
                                                .text_color(p.faint)
                                                .child("No matching models"),
                                        )
                                        .when(active_provider.is_some(), |box_| {
                                            box_.child(
                                                Button::new("model-show-all")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Show all providers")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.model_provider_filter = None;
                                                        cx.notify();
                                                    })),
                                            )
                                        }),
                                )
                            })
                            .children(filtered.into_iter().enumerate().map(|(ix, c)| {
                                let target = c.target.clone();
                                let monogram = provider_monogram(&c.provider);
                                let tip =
                                    format!("{} · {}", c.model, provider_display_name(&c.provider));
                                h_flex()
                                    .id(("model-picker-row", ix))
                                    .w_full()
                                    .h(style::ROW_HEIGHT)
                                    .px_2()
                                    .gap_2()
                                    .items_center()
                                    .rounded(style::RADIUS_SM)
                                    .cursor_pointer()
                                    .when(c.current, |d| d.bg(p.selected))
                                    .when(!c.current, |d| d.hover(|d| d.bg(p.hover)))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(tip.clone()).build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.switch_model(&target, cx);
                                    }))
                                    .child(
                                        div()
                                            .debug_selector({
                                                let monogram = monogram.clone();
                                                move || format!("picker-monogram-{monogram}")
                                            })
                                            .size(px(18.))
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(style::RADIUS_XS)
                                            .bg(p.sunken)
                                            .border_1()
                                            .border_color(p.hairline)
                                            .text_size(px(9.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if c.current { p.ink } else { p.muted })
                                            .child(monogram),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .type_style(style::UI)
                                            .text_color(if c.current { p.ink } else { p.ink_2 })
                                            .when(c.current, |d| d.font_weight(style::EMPHASIS))
                                            .child(c.display),
                                    )
                                    .when(c.current, |d| {
                                        d.child(
                                            Icon::new(IconName::Check)
                                                .small()
                                                .text_color(p.ink)
                                                .flex_none(),
                                        )
                                    })
                            })),
                    ),
            );

        if wide {
            let reasoning_pane = v_flex()
                .w(px(REASONING_PANE_WIDTH))
                .flex_none()
                .h_full()
                .border_l_1()
                .border_color(p.hairline)
                .child(
                    h_flex()
                        .h(px(36.))
                        .flex_none()
                        .px_3()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(p.hairline)
                        .child(
                            div()
                                .flex_none()
                                .type_style(style::LABEL)
                                .text_color(p.ink)
                                .child("Reasoning"),
                        )
                        .child(div().flex_1().min_w_0())
                        .child(
                            div()
                                .min_w_0()
                                .max_w(px(96.))
                                .truncate()
                                .type_style(style::CAPTION)
                                .text_color(p.faint)
                                .child(selected_name),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .p(px(6.))
                        .gap(px(2.))
                        .when(efforts.is_empty(), |col| {
                            col.child(
                                div()
                                    .px_2()
                                    .py_2()
                                    .type_style(style::CAPTION)
                                    .text_color(p.faint)
                                    .child("Not configurable for this model."),
                            )
                        })
                        .children(efforts.iter().enumerate().map(|(ix, level)| {
                            let active = current_effort.as_deref() == Some(*level);
                            let level = *level;
                            h_flex()
                                .id(("model-effort-row", ix))
                                .w_full()
                                .h(style::ROW_HEIGHT)
                                .px_2()
                                .gap_2()
                                .items_center()
                                .rounded(style::RADIUS_SM)
                                .cursor_pointer()
                                .when(active, |d| d.bg(p.selected))
                                .when(!active, |d| d.hover(|d| d.bg(p.hover)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.switch_effort(level, cx);
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .type_style(style::UI)
                                        .text_color(if active { p.ink } else { p.ink_2 })
                                        .when(active, |d| d.font_weight(style::EMPHASIS))
                                        .child(effort_label(level)),
                                )
                                .when(active, |d| {
                                    d.child(
                                        Icon::new(IconName::Check)
                                            .small()
                                            .text_color(p.ink)
                                            .flex_none(),
                                    )
                                })
                        })),
                );
            h_flex()
                .w(px(MODEL_PICKER_WIDTH))
                .h(px(MODEL_PICKER_HEIGHT))
                .items_stretch()
                .overflow_hidden()
                .child(rail)
                .child(model_pane)
                .child(reasoning_pane)
                .into_any_element()
        } else {
            let width = (viewport_width - 24.).clamp(280., 420.);
            let reasoning_footer = v_flex()
                .w_full()
                .border_t_1()
                .border_color(p.hairline)
                .p_2()
                .gap(px(6.))
                .child(
                    h_flex()
                        .px_1()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex_none()
                                .type_style(style::LABEL)
                                .text_color(p.ink)
                                .child("Reasoning"),
                        )
                        .child(div().flex_1().min_w_0())
                        .child(
                            div()
                                .min_w_0()
                                .max_w(px(160.))
                                .truncate()
                                .type_style(style::CAPTION)
                                .text_color(p.faint)
                                .child(selected_name),
                        ),
                )
                .when(efforts.is_empty(), |col| {
                    col.child(
                        div()
                            .px_1()
                            .type_style(style::CAPTION)
                            .text_color(p.faint)
                            .child("Not configurable for this model."),
                    )
                })
                .when(!efforts.is_empty(), |col| {
                    col.child(h_flex().flex_wrap().gap_1().children(
                        efforts.iter().enumerate().map(|(ix, level)| {
                            let active = current_effort.as_deref() == Some(*level);
                            let level = *level;
                            h_flex()
                                .id(("model-effort-pill", ix))
                                .h(style::BUTTON_SM_HEIGHT)
                                .px_2()
                                .gap_1()
                                .items_center()
                                .rounded(style::RADIUS_SM)
                                .cursor_pointer()
                                .when(active, |d| d.bg(p.selected).text_color(p.ink))
                                .when(!active, |d| {
                                    d.bg(p.sunken)
                                        .text_color(p.ink_2)
                                        .hover(|d| d.bg(p.hover).text_color(p.ink))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.switch_effort(level, cx);
                                }))
                                .child(div().type_style(style::LABEL).child(effort_label(level)))
                                .when(active, |d| {
                                    d.child(Icon::new(IconName::Check).small().flex_none())
                                })
                        }),
                    ))
                });
            v_flex()
                .w(px(width))
                .overflow_hidden()
                .child(
                    h_flex()
                        .w_full()
                        .h(px(224.))
                        .items_stretch()
                        .overflow_hidden()
                        .child(rail)
                        .child(model_pane),
                )
                .child(reasoning_footer)
                .into_any_element()
        }
    }
}

/// Minimum window width for the side-by-side two-pane model popover; below
/// this the reasoning pane stacks under the model list.
const MODEL_PICKER_WIDE_FROM: f32 = 560.;
const MODEL_PICKER_WIDTH: f32 = 520.;
const MODEL_PICKER_HEIGHT: f32 = 328.;
const MODEL_RAIL_WIDTH: f32 = 42.;
const REASONING_PANE_WIDTH: f32 = 192.;

/// One provider entry in the model picker's left filter rail.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProviderTab {
    id: String,
    label: String,
    monogram: String,
    count: usize,
}

/// Unique providers in the order they appear in `choices`, with their model
/// counts, for the left filter rail.
fn provider_tabs(choices: &[ModelChoice]) -> Vec<ProviderTab> {
    let mut tabs: Vec<ProviderTab> = Vec::new();
    for c in choices {
        if let Some(tab) = tabs.iter_mut().find(|t| t.id == c.provider) {
            tab.count += 1;
        } else {
            tabs.push(ProviderTab {
                id: c.provider.clone(),
                label: provider_display_name(&c.provider),
                monogram: provider_monogram(&c.provider),
                count: 1,
            });
        }
    }
    tabs
}

/// Filters `choices` by optional provider id and case-insensitive search
/// tokens across model display name, raw model id, and provider name.
fn filter_model_choices(
    choices: &[ModelChoice],
    provider_filter: Option<&str>,
    query: &str,
) -> Vec<ModelChoice> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    choices
        .iter()
        .filter(|c| {
            if let Some(prov) = provider_filter
                && c.provider != prov
            {
                return false;
            }
            if tokens.is_empty() {
                return true;
            }
            let haystack = format!(
                "{} {} {} {}",
                c.display.to_ascii_lowercase(),
                c.model.to_ascii_lowercase(),
                c.provider.to_ascii_lowercase(),
                provider_display_name(&c.provider).to_ascii_lowercase(),
            );
            tokens.iter().all(|t| haystack.contains(t.as_str()))
        })
        .cloned()
        .collect()
}

/// A human-friendly label for a reasoning effort level ("xhigh" → "Extra High").
pub(crate) fn effort_label(level: &str) -> String {
    match level.to_ascii_lowercase().as_str() {
        "none" => "None".into(),
        "minimal" => "Minimal".into(),
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra High".into(),
        "max" => "Max".into(),
        _ => capitalize(level),
    }
}

/// A 1–2 letter monogram for a provider in the compact rail, model rows,
/// usage row/view, and Settings.
pub(crate) fn provider_monogram(provider: &str) -> String {
    match provider.to_ascii_lowercase().as_str() {
        "claude-code" | "claude code" => "CC".into(),
        "antigravity" => "AG".into(),
        "codex" => "CX".into(),
        "anthropic" => "AN".into(),
        "openai" => "OA".into(),
        "deepseek" => "DS".into(),
        "openrouter" => "OR".into(),
        "google" | "gemini" => "GM".into(),
        "zai" | "zhipu" => "ZA".into(),
        "ollama" => "OL".into(),
        "groq" => "GQ".into(),
        "mistral" => "MS".into(),
        "xai" => "XA".into(),
        other => {
            let parts: Vec<&str> = other
                .split(['-', '_', ' '])
                .filter(|s| !s.is_empty())
                .collect();
            if parts.len() >= 2 {
                let mut out = String::new();
                for part in parts.iter().take(2) {
                    if let Some(ch) = part.chars().find(|c| c.is_ascii_alphanumeric()) {
                        out.push(ch.to_ascii_uppercase());
                    }
                }
                if !out.is_empty() {
                    return out;
                }
            }
            let out: String = other
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(2)
                .map(|c| c.to_ascii_uppercase())
                .collect();
            if out.is_empty() { "?".into() } else { out }
        }
    }
}

/// A readable provider name for tooltips and search matching.
fn provider_display_name(provider: &str) -> String {
    match provider.to_ascii_lowercase().as_str() {
        "claude-code" => "Claude Code".into(),
        "antigravity" => "Antigravity".into(),
        "codex" => "Codex".into(),
        "anthropic" => "Anthropic".into(),
        "openai" => "OpenAI".into(),
        "deepseek" => "DeepSeek".into(),
        "openrouter" => "OpenRouter".into(),
        "xai" => "xAI".into(),
        "zai" => "Z.AI".into(),
        _ => provider
            .split(['-', '_'])
            .filter(|s| !s.is_empty())
            .map(capitalize)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// What picking a model does with its `provider/model`.
pub(crate) type PickModel = Rc<dyn Fn(String, &mut App)>;
/// What picking a reasoning effort does with it.
pub(crate) type PickEffort = Rc<dyn Fn(&'static str, &mut App)>;

/// One model the model picker offers.
#[derive(Clone)]
pub(crate) struct ModelChoice {
    /// "API keys" or "Subscriptions".
    group: &'static str,
    provider: String,
    model: String,
    display: String,
    /// `provider/model`, what to switch to.
    target: String,
    current: bool,
}

/// A model and its effort, as the picker's button shows them: "DeepSeek
/// Chat High".
pub(crate) fn model_label(p: &ProviderConfig) -> String {
    let name = model_display_name(p, &p.model);
    match &p.effort {
        Some(e) => format!("{name} {}", effort_label(e)),
        None => name,
    }
}

/// The models the picker offers, `current` checked: every provider's
/// enabled ones, API keys first as Settings lists them.
pub(crate) fn model_choices(config: &Config, current: &ProviderConfig) -> Vec<ModelChoice> {
    let group = |p: &ProviderConfig| {
        if p.is_subscription() {
            "Subscriptions"
        } else {
            "API keys"
        }
    };
    let mut choices: Vec<ModelChoice> = Vec::new();
    for p in config.providers.values() {
        for m in p.offered_models() {
            choices.push(ModelChoice {
                group: group(p),
                provider: p.name.clone(),
                display: model_display_name(p, &m),
                target: format!("{}/{m}", p.name),
                current: p.name == current.name && m == current.model,
                model: m,
            });
        }
    }
    // The current model, when it is not one of the enabled ones
    // (`/model provider/other-id`, or a model since turned off): shown
    // checked under its provider, so the choice in force is visible.
    if !choices.iter().any(|c| c.current) {
        choices.push(ModelChoice {
            group: group(current),
            provider: current.name.clone(),
            model: current.model.clone(),
            display: model_display_name(current, &current.model),
            target: format!("{}/{}", current.name, current.model),
            current: true,
        });
    }
    choices.sort_by_key(|c| c.group != "API keys");
    choices
}

/// The model picker's menu: the models by group, then the efforts.
pub(crate) fn model_menu(
    menu: PopupMenu,
    choices: &[ModelChoice],
    efforts: &'static [&'static str],
    current_effort: Option<&str>,
    on_model: &PickModel,
    on_effort: &PickEffort,
    cx: &App,
) -> PopupMenu {
    let faint = style::palette(cx).muted;
    let mut menu = menu
        .check_side(Side::Right)
        .min_w(px(280.))
        .max_h(px(480.))
        .scrollable(true);
    let mut group = "";
    for c in choices {
        if c.group != group {
            if !group.is_empty() {
                menu = menu.separator();
            }
            group = c.group;
            menu = menu.label(c.group);
        }
        let c = c.clone();
        let target = c.target.clone();
        let on_model = on_model.clone();
        menu = menu.item(
            PopupMenuItem::element(move |_, _| {
                v_flex()
                    .w_full()
                    .py_0p5()
                    .child(div().text_sm().truncate().child(c.display.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(faint)
                            .truncate()
                            .child(format!("{} · {}", c.model, c.provider)),
                    )
            })
            .checked(c.current)
            .on_click(move |_, _, cx| on_model(target.clone(), cx)),
        );
    }
    menu = menu.separator().label("Effort");
    for level in efforts {
        let on_effort = on_effort.clone();
        menu = menu.item(
            PopupMenuItem::new(effort_label(level))
                .checked(current_effort == Some(*level))
                .on_click(move |_, _, cx| on_effort(level, cx)),
        );
    }
    menu
}

/// A Button is intrinsically sized and never shrinks itself. Give its label
/// the remaining composer width instead: the kit already ellipsizes labels
/// inside their content row, and the trailing send/stop stays outside this
/// shrinkable area.
/// Lets a labelled button give up width (its label ellipsizes) so the send
/// button stays visible. A narrow, icon-only button keeps its full size:
/// shrinking it would clip its dropdown caret.
/// A chip in the composer's bar: a 26px ghost button, `radius-sm`, its label
/// in `label` type and `muted`. [`icon_chip`] for one with no label.
pub(crate) fn chip(button: Button) -> Button {
    button
        .ghost()
        // Extra small keeps the label at 12px; the icon goes in through
        // [`chip_body`], since the button would draw it at 12px.
        .xsmall()
        .rounded(style::RADIUS_SM)
        .h(style::BUTTON_SM_HEIGHT)
        .px_2()
        .text_size(style::LABEL.size)
        .font_weight(style::LABEL.weight)
}

/// A chip's contents: its icon at the design's chip size (14px) and, when
/// there is one, its label, which ellipsizes when the bar runs short.
pub(crate) fn chip_body(icon: impl Into<Icon>, label: Option<SharedString>) -> Div {
    h_flex()
        .min_w_0()
        .gap_1()
        .child(icon.into().small().flex_none())
        .children(label.map(|label| div().min_w_0().truncate().child(label)))
}

/// A chip showing only its icon: square, since a chip's side padding would
/// squeeze the icon out of a button sized for the icon alone.
pub(crate) fn icon_chip(button: Button) -> Button {
    button.w(style::BUTTON_SM_HEIGHT).px_0()
}

pub(crate) fn shrink_button(button: impl IntoElement, narrow: bool) -> Div {
    if narrow {
        return div().flex_none().child(button);
    }
    div().flex_shrink(1.).min_w_0().overflow_hidden().child(
        div()
            .w_full()
            .h_full()
            .min_w_0()
            .overflow_hidden()
            .child(button),
    )
}

/// What the context usage card shows.
#[derive(Clone, Copy)]
struct ContextInfo {
    used: u64,
    window: u64,
    breakdown: Breakdown,
    usage: Usage,
}

impl ContextInfo {
    fn fraction(&self) -> f32 {
        (self.used as f32 / self.window as f32).clamp(0., 1.)
    }

    /// What the composer shows beside the ring: "62k · 31%". `None` while
    /// the context's size is unknown (a new or reopened chat, a compaction)
    /// rather than a misleading 0%.
    fn label(&self) -> Option<String> {
        let tokens = match self.used {
            0 => return None,
            n @ 1..1_000 => n.to_string(),
            n @ 1_000..999_500 => format!("{:.0}k", n as f64 / 1e3),
            // Rounded first: 999_600 is "1M", not "999.6K".
            n => compact(n.next_multiple_of(1_000)),
        };
        let share = match self.fraction() * 100. {
            pct if pct < 1. => "<1%".to_string(),
            pct => format!("{pct:.0}%"),
        };
        Some(format!("{tokens} · {share}"))
    }
}

/// The usage bar's fill: ink, since chrome carries no colour.
fn chart_color(dark: bool) -> Hsla {
    style::palette_for(dark).ink_2
}

/// The color of the `i`th largest source: ink, fainter for each smaller one.
fn source_color(i: usize, dark: bool) -> Hsla {
    const MIX: [f32; 5] = [1., 0.72, 0.5, 0.34, 0.22];
    chart_color(dark).opacity(MIX[i.min(MIX.len() - 1)])
}

/// The card the context ring shows on hover, laid out like ZCode's: the
/// window's fill with a bar split by source, the sources' shares, the
/// cache hit rate, and the session's token totals.
fn context_card(info: &ContextInfo, cx: &App) -> Div {
    let p = style::palette(cx);
    let dark = cx.theme().is_dark();
    let mono = cx.theme().mono_font_family.clone();
    let shares = info.breakdown.shares();
    let fill = info.fraction();
    let row = |label: SharedString, value: String| {
        h_flex()
            .gap_3()
            .text_xs()
            .child(div().text_color(p.muted).child(label))
            .child(div().flex_1())
            .child(
                div()
                    .font_family(mono.clone())
                    .text_color(p.ink)
                    .child(value),
            )
    };
    let bar = div()
        .h(px(8.))
        .w_full()
        .rounded_full()
        .overflow_hidden()
        .bg(p.sunken)
        .child(
            h_flex()
                .h_full()
                .min_w(px(8.))
                .w(relative(fill))
                .rounded_full()
                .overflow_hidden()
                .when(shares.is_empty(), |d| d.bg(chart_color(dark)))
                .children(shares.iter().enumerate().map(|(i, (_, share))| {
                    div().h_full().w(relative(*share)).bg(source_color(i, dark))
                })),
        );
    let sources =
        v_flex()
            .gap(px(6.))
            .children(shares.iter().enumerate().map(|(i, (source, share))| {
                h_flex()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .size(px(8.))
                            .flex_none()
                            .rounded(px(2.))
                            .border_1()
                            .border_color(p.hairline)
                            .bg(source_color(i, dark)),
                    )
                    .child(div().text_color(p.muted).child(source.label()))
                    .child(div().flex_1())
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_color(p.ink)
                            .child(percent(*share)),
                    )
            }));
    let u = info.usage;
    let hit_rate = u.cache_hit_rate();
    let section = || {
        v_flex()
            .gap(px(6.))
            .pt_3()
            .border_t_1()
            .border_color(p.hairline)
    };
    // The popover adds its own 12px padding: 320px wide in all, as ZCode.
    v_flex()
        .w(px(296.))
        .gap_3()
        .child(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.ink)
                                .child("Context window"),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "{}/{} ({})",
                                    compact(info.used),
                                    compact(info.window),
                                    percent(fill)
                                )),
                        ),
                )
                .child(bar),
        )
        .when(!shares.is_empty(), |c| c.child(sources))
        .when(info.used == 0 && u == Usage::default(), |c| {
            c.child(
                div()
                    .text_xs()
                    .text_color(p.faint)
                    .child("Prompt text, tool calls, and responses all share this context window."),
            )
        })
        .when_some(hit_rate, |c, rate| {
            c.child(section().child(row("Average cache hit rate".into(), percent(rate as f32))))
        })
        .when(u != Usage::default(), |c| {
            c.child(
                section()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.ink)
                            .child("Session tokens"),
                    )
                    .child(row("Input".into(), compact(u.input_tokens)))
                    .child(row("Cache read".into(), compact(u.cache_read_tokens)))
                    .child(row("Output".into(), compact(u.output_tokens)))
                    .child(row(
                        "Total".into(),
                        compact(u.input_tokens + u.cache_read_tokens + u.output_tokens),
                    )),
            )
        })
}

/// 0.0923 → "9.2%", 0.5 → "50%".
fn percent(f: f32) -> String {
    let s = format!("{:.1}", f * 100.);
    format!("{}%", s.strip_suffix(".0").unwrap_or(&s))
}

/// 91_600 → "91.6K", 1_000_000 → "1M", as ZCode shortens token counts.
fn compact(n: u64) -> String {
    let short = |v: f64, unit: &str| {
        let s = format!("{v:.1}");
        format!("{}{unit}", s.strip_suffix(".0").unwrap_or(&s))
    };
    // 999_950 would round to "1000K": from there on it is "1M".
    match n {
        0..1_000 => n.to_string(),
        1_000..999_950 => short(n as f64 / 1e3, "K"),
        _ => short(n as f64 / 1e6, "M"),
    }
}

/// "high" → "High".
fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// The stop button's tooltip: it says which background tasks a stop ends
/// too (Claude Code's, which its interrupt ends with the turn).
fn stop_tooltip(ending: &[agentex_core::tasks::TaskInfo]) -> String {
    match ending.len() {
        0 => "Stop (Esc)".into(),
        1 => format!(
            "Stop (Esc) — also ends the background task \"{}\"",
            ending[0].title
        ),
        n => format!("Stop (Esc) — also ends {n} background tasks"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContextInfo, ModelChoice, capitalize, compact, effort_label, filter_model_choices,
        greeting, home_foot, image_token, image_token_index, percent, popup_place,
        provider_display_name, provider_monogram, provider_tabs, remove_image_reference,
        stop_tooltip,
    };
    use crate::popup::Place;
    use agentex_core::tasks::TaskInfo;
    use gpui_kit::component::input::{InlineToken, InputContent};
    use gpui_kit::px;

    #[test]
    fn checkout_protection_is_independent_of_mode() {
        for mode in super::MODE_MENU {
            let tip = super::mode_tooltip(mode, true);
            assert!(tip.contains("protected in every mode"));
            assert!(tip.contains("worktree"));
            assert!(!super::mode_tooltip(mode, false).contains("protected"));
        }
        assert!(super::mode_tooltip(super::Mode::Bypass, true).contains("Auto-approve"));
    }

    #[test]
    fn image_token_index_parses_one_based_ids() {
        assert_eq!(image_token_index("image:1"), Some(0));
        assert_eq!(image_token_index("image:3"), Some(2));
        assert_eq!(image_token_index("image:0"), None);
        assert_eq!(image_token_index("file.rs"), None);
    }

    #[test]
    fn removing_image_reference_cleans_spacing_and_renumbers() {
        // Sole token with trailing space collapses to empty.
        let c = InputContent::new("[Image #1] ")
            .with_token(0..10, image_token(1))
            .unwrap();
        let (out, cursor) = remove_image_reference(&c, 1, 11);
        assert_eq!(out.text().as_ref(), "");
        assert_eq!(out.tokens(), &[]);
        assert_eq!(cursor, 0);

        // Removing the middle token keeps single spacing and renumbers #3 -> #2.
        let c = InputContent::new("check [Image #1] [Image #2] and [Image #3]")
            .with_token(6..16, image_token(1))
            .unwrap()
            .with_token(17..27, image_token(2))
            .unwrap()
            .with_token(32..42, image_token(3))
            .unwrap();
        let (out, _) = remove_image_reference(&c, 2, 42);
        assert_eq!(out.text().as_ref(), "check [Image #1] and [Image #2]");
        assert_eq!(out.tokens().len(), 2);
        assert_eq!(out.tokens()[0].token().id().as_ref(), "image:1");
        assert_eq!(out.tokens()[1].token().id().as_ref(), "image:2");
        assert_eq!(out.tokens()[1].token().text().as_ref(), "[Image #2]");
    }

    #[test]
    fn removing_image_reference_preserves_file_mentions_and_handles_missing_token() {
        let mention = InlineToken::new("src/main.rs", "@src/main.rs").with_label("main.rs");
        let c = InputContent::new("see @src/main.rs [Image #1] [Image #2]")
            .with_token(4..16, mention.clone())
            .unwrap()
            .with_token(17..27, image_token(1))
            .unwrap()
            .with_token(28..38, image_token(2))
            .unwrap();
        let (out, _) = remove_image_reference(&c, 1, 38);
        assert_eq!(out.text().as_ref(), "see @src/main.rs [Image #1]");
        assert_eq!(out.tokens().len(), 2);
        assert_eq!(out.tokens()[0].token(), &mention);
        assert_eq!(out.tokens()[0].range(), 4..16);
        assert_eq!(out.tokens()[1].token().id().as_ref(), "image:1");

        // If user already deleted [Image #1] from text, #2 still shifts to #1.
        let c = InputContent::new("compare with [Image #2]")
            .with_token(13..23, image_token(2))
            .unwrap();
        let (out, _) = remove_image_reference(&c, 1, 23);
        assert_eq!(out.text().as_ref(), "compare with [Image #1]");
        assert_eq!(out.tokens().len(), 1);
        assert_eq!(out.tokens()[0].token().id().as_ref(), "image:1");
    }

    #[test]
    fn the_stop_tooltip_names_the_background_tasks_it_ends() {
        assert_eq!(stop_tooltip(&[]), "Stop (Esc)");
        let task = |title: &str| TaskInfo {
            title: title.into(),
            running: true,
            ..Default::default()
        };
        assert_eq!(
            stop_tooltip(&[task("spike")]),
            "Stop (Esc) — also ends the background task \"spike\""
        );
        assert_eq!(
            stop_tooltip(&[task("a"), task("b")]),
            "Stop (Esc) — also ends 2 background tasks"
        );
    }

    #[test]
    fn short_counts_and_percents() {
        assert_eq!(compact(999), "999");
        assert_eq!(compact(91_600), "91.6K");
        assert_eq!(compact(128_000), "128K");
        assert_eq!(compact(1_000_000), "1M");
        assert_eq!(compact(10_000), "10K");
        assert_eq!(compact(999_999), "1M");
        assert_eq!(compact(1_808_277), "1.8M");
        assert_eq!(percent(0.0916), "9.2%");
        assert_eq!(percent(0.5), "50%");
    }

    #[test]
    fn the_ring_label_shows_tokens_and_share() {
        let label = |used, window| {
            ContextInfo {
                used,
                window,
                breakdown: Default::default(),
                usage: Default::default(),
            }
            .label()
        };
        assert_eq!(label(0, 200_000), None);
        assert_eq!(label(62_000, 200_000).unwrap(), "62k · 31%");
        assert_eq!(label(800, 200_000).unwrap(), "800 · <1%");
        assert_eq!(label(999_600, 1_000_000).unwrap(), "1M · 100%");
        assert_eq!(label(250_000, 200_000).unwrap(), "250k · 100%");
    }

    #[test]
    fn the_home_composer_leaves_room_for_its_cards_and_its_popup() {
        // The lowest window: everything over the composer still fits.
        assert_eq!(home_foot(px(480.)), px(134.));
        assert_eq!(home_foot(px(1000.)), px(400.));
        assert_eq!(home_foot(px(300.)), px(16.));
        assert_eq!(popup_place(true, px(780.)), Place::Under(px(240.)));
        assert_eq!(popup_place(true, px(480.)), Place::Over(px(156.)));
        assert_eq!(popup_place(false, px(480.)), Place::Over(px(320.)));
    }

    #[test]
    fn greetings_follow_the_hour() {
        assert!(greeting(8).starts_with("Morning"));
        assert!(greeting(15).starts_with("Afternoon"));
        assert!(greeting(21).starts_with("Evening"));
        assert!(greeting(2).starts_with("Evening"));
        assert_eq!(capitalize("xhigh"), "Xhigh");
    }

    #[test]
    fn effort_labels_and_provider_badges() {
        assert_eq!(effort_label("low"), "Low");
        assert_eq!(effort_label("medium"), "Medium");
        assert_eq!(effort_label("high"), "High");
        assert_eq!(effort_label("xhigh"), "Extra High");
        assert_eq!(effort_label("max"), "Max");
        assert_eq!(effort_label("minimal"), "Minimal");
        assert_eq!(effort_label("none"), "None");
        assert_eq!(effort_label("custom"), "Custom");

        assert_eq!(provider_monogram("claude-code"), "CC");
        assert_eq!(provider_monogram("Claude Code"), "CC");
        assert_eq!(provider_monogram("codex"), "CX");
        assert_eq!(provider_monogram("Codex"), "CX");
        assert_eq!(provider_monogram("antigravity"), "AG");
        assert_eq!(provider_monogram("Antigravity"), "AG");
        assert_eq!(provider_monogram("openai"), "OA");
        assert_eq!(provider_monogram("deepseek"), "DS");
        assert_eq!(provider_monogram("my-proxy"), "MP");
        assert_eq!(provider_monogram("local"), "LO");
        assert_eq!(provider_monogram(""), "?");

        assert_eq!(provider_display_name("claude-code"), "Claude Code");
        assert_eq!(provider_display_name("openai"), "OpenAI");
        assert_eq!(provider_display_name("my-local_llm"), "My Local Llm");
    }

    #[test]
    fn provider_tabs_and_search_filtering() {
        let choice = |provider: &str, model: &str, display: &str, current: bool| ModelChoice {
            group: "API keys",
            provider: provider.into(),
            model: model.into(),
            display: display.into(),
            target: format!("{provider}/{model}"),
            current,
        };
        let choices = vec![
            choice("anthropic", "claude-opus-4", "Claude Opus 4", true),
            choice("anthropic", "claude-sonnet-4", "Claude Sonnet 4", false),
            choice("deepseek", "deepseek-chat", "DeepSeek Chat", false),
            choice("claude-code", "default", "Claude Code", false),
        ];

        let tabs = provider_tabs(&choices);
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[0].id, "anthropic");
        assert_eq!(tabs[0].count, 2);
        assert_eq!(tabs[1].id, "deepseek");
        assert_eq!(tabs[1].count, 1);
        assert_eq!(tabs[2].id, "claude-code");
        assert_eq!(tabs[2].monogram, "CC");

        // Multi-word query across display name and provider.
        let hits = filter_model_choices(&choices, None, "claude opus");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].model, "claude-opus-4");

        // Provider filter combined with query.
        let hits = filter_model_choices(&choices, Some("anthropic"), "sonnet");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].model, "claude-sonnet-4");

        // Query matching provider display name.
        let hits = filter_model_choices(&choices, None, "claude code");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].provider, "claude-code");

        // Provider filter excludes matches in other providers.
        let hits = filter_model_choices(&choices, Some("deepseek"), "opus");
        assert!(hits.is_empty());
    }
}
