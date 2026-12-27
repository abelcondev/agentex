//! The composer's popup, as ZCode's: `/` at the start of the prompt lists
//! the commands and skills, `@` at the start of a word picks a project file
//! or folder to add as context. Typing filters it; arrows, Tab, Enter and
//! Esc drive it.

use std::ops::Range;
use std::path::{Path, PathBuf};

use agentex_core::mention;
use gpui_kit::component::input::InlineToken;

use super::*;
use crate::icons::Lucide;
use crate::style::IconSize;

/// Project files read for `@`.
const MAX_FILES: usize = 20_000;
/// Files and folders the `@` popup lists.
const MAX_MATCHES: usize = 50;

/// What the text before the cursor asks the popup for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// `/query` is all there is before the cursor.
    Slash(String),
    /// `@query` is the word the cursor ends; `range` covers it, `@` included.
    Mention { range: Range<usize>, query: String },
}

/// The trigger of `text` with the cursor at byte `cursor`.
pub(crate) fn trigger(text: &str, cursor: usize) -> Option<Trigger> {
    let before = text.get(..cursor)?;
    if let Some(query) = before.strip_prefix('/') {
        return (!query.contains(char::is_whitespace)).then(|| Trigger::Slash(query.into()));
    }
    let start = before.rfind(char::is_whitespace).map_or(0, |i| {
        i + before[i..].chars().next().map_or(1, char::len_utf8)
    });
    let query = before[start..].strip_prefix('@')?;
    // The rest of the word goes too, so picking inside a word replaces it.
    let end = text[cursor..]
        .find(char::is_whitespace)
        .map_or(text.len(), |i| cursor + i);
    (!query.starts_with('"')).then(|| Trigger::Mention {
        range: start..end,
        query: query.into(),
    })
}

/// How well `query` matches `candidate`, higher being better; `None` when
/// its characters don't all appear in order. Case is ignored.
pub(crate) fn score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let q = query.to_lowercase();
    let c = candidate.to_lowercase();
    let len = c.len() as i32;
    if c.starts_with(&q) {
        return Some(3000 - len);
    }
    if let Some(at) = c.find(&q) {
        return Some(2000 - at as i32 - len);
    }
    let mut gaps = 0;
    let mut chars = c.chars();
    for want in q.chars() {
        loop {
            match chars.next() {
                Some(got) if got == want => break,
                Some(_) => gaps += 1,
                None => return None,
            }
        }
    }
    Some(1000 - gaps - len)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Command,
    Skill,
    File,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) kind: Kind,
    /// The command or skill name, or the path relative to the project.
    pub(crate) value: String,
    pub(crate) detail: String,
    /// A command that takes no arguments runs when picked.
    pub(crate) runs: bool,
}

/// The commands, then the skills, that match `query`.
pub(crate) fn slash_entries(query: &str, skills: &[(String, String)]) -> Vec<Entry> {
    let mut commands: Vec<(i32, Entry)> = slash::commands(slash::Client::App)
        .filter_map(|e| {
            let best = std::iter::once(e.name)
                .chain(e.aliases.iter().copied())
                .filter_map(|n| score(query, n))
                .max()?;
            Some((
                best,
                Entry {
                    kind: Kind::Command,
                    value: e.name.into(),
                    detail: e.summary.into(),
                    runs: e.usage == format!("/{}", e.name),
                },
            ))
        })
        .collect();
    let mut skills: Vec<(i32, Entry)> = skills
        .iter()
        .filter_map(|(name, description)| {
            Some((
                score(query, name)?,
                Entry {
                    kind: Kind::Skill,
                    value: name.clone(),
                    detail: description.clone(),
                    runs: false,
                },
            ))
        })
        .collect();
    // Unfiltered, they keep their order: /help's for commands, by name for skills.
    if !query.is_empty() {
        commands.sort_by_key(|(s, _)| -s);
        skills.sort_by_key(|(s, _)| -s);
    }
    commands.into_iter().chain(skills).map(|(_, e)| e).collect()
}

/// The folders holding `files`, each once, sorted.
pub(crate) fn folders(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = files
        .iter()
        .flat_map(|f| f.ancestors().skip(1))
        .filter(|d| !d.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The files and folders that match `query`, best first: a match in the
/// name beats one elsewhere in the path.
pub(crate) fn file_entries(query: &str, files: &[PathBuf], dirs: &[PathBuf]) -> Vec<Entry> {
    let mut scored: Vec<(i32, Entry)> = files
        .iter()
        .map(|p| (p, Kind::File))
        .chain(dirs.iter().map(|p| (p, Kind::Folder)))
        .filter_map(|(path, kind)| {
            let full = path.to_string_lossy();
            let name = path.file_name().map(|n| n.to_string_lossy());
            let best = name
                .and_then(|n| score(query, &n).map(|s| s + 1000))
                .into_iter()
                .chain(score(query, &full))
                .max()?;
            let value = match kind {
                Kind::Folder => format!("{full}/"),
                _ => full.into_owned(),
            };
            Some((
                best,
                Entry {
                    kind,
                    detail: path
                        .parent()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    value,
                    runs: false,
                },
            ))
        })
        .collect();
    // Stable: equal scores keep the path order.
    scored.sort_by_key(|(s, _)| -s);
    scored.truncate(MAX_MATCHES);
    scored.into_iter().map(|(_, e)| e).collect()
}

pub(crate) struct Popup {
    pub(crate) trigger: Trigger,
    pub(crate) entries: Vec<Entry>,
    pub(crate) row: usize,
}

/// What the popup reads from disk, kept while the project stays the same.
#[derive(Default)]
pub(crate) struct PopupData {
    root: Option<PathBuf>,
    files: Arc<Vec<PathBuf>>,
    dirs: Arc<Vec<PathBuf>>,
    loading: bool,
    /// Name and description of each skill, read when `/` opens the popup.
    skills: Option<Vec<(String, String)>>,
    /// The list's, to keep the selected row in view.
    scroll: ScrollHandle,
    /// The text the popup was closed on with Esc: it stays closed until the
    /// text changes.
    dismissed: Option<String>,
}

/// Which side of the composer the popup opens on, and its list's most
/// height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Place {
    /// Over it.
    Over(Pixels),
    /// Under it: on the home screen, where it sits mid-window.
    Under(Pixels),
}

impl AgentexApp {
    /// Opens, filters or closes the popup for the composer's text.
    pub(crate) fn update_popup(&mut self, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let input = self.input.read(cx);
            (input.value().to_string(), input.cursor())
        };
        if self.popup_data.dismissed.as_deref() == Some(text.as_str()) {
            return;
        }
        self.popup_data.dismissed = None;
        let trigger = trigger(&text, cursor);
        let entries = match &trigger {
            None => {
                self.popup_data.skills = None;
                if self.popup.take().is_some() {
                    cx.notify();
                }
                return;
            }
            Some(Trigger::Slash(query)) => {
                let cwd = self.conv().cwd.clone();
                let skills = self.popup_data.skills.get_or_insert_with(|| {
                    agentex_core::skills::discover(&cwd)
                        .skills
                        .into_iter()
                        .map(|s| (s.name, s.description))
                        .collect()
                });
                slash_entries(query, skills)
            }
            Some(Trigger::Mention { query, .. }) => {
                self.load_files(cx);
                file_entries(query, &self.popup_data.files, &self.popup_data.dirs)
            }
        };
        let trigger = trigger.unwrap();
        // A new query starts at the best match; the files arriving keep the row.
        let row = match &self.popup {
            Some(p) if p.trigger == trigger => p.row.min(entries.len().saturating_sub(1)),
            _ => 0,
        };
        self.popup = Some(Popup {
            trigger,
            entries,
            row,
        });
        cx.notify();
    }

    fn load_files(&mut self, cx: &mut Context<Self>) {
        let root = self.conv().cwd.clone();
        let data = &mut self.popup_data;
        if data.loading || data.root.as_deref() == Some(root.as_path()) {
            return;
        }
        data.loading = true;
        let task = cx.background_executor().spawn(async move {
            let (files, _) = tools::project_files(&root, MAX_FILES);
            let dirs = folders(&files);
            (root, files, dirs)
        });
        cx.spawn(async move |this, cx| {
            let (root, files, dirs) = task.await;
            let _ = this.update(cx, |this, cx| {
                let data = &mut this.popup_data;
                data.loading = false;
                data.root = Some(root);
                data.files = Arc::new(files);
                data.dirs = Arc::new(dirs);
                this.update_popup(cx);
            });
        })
        .detach();
    }

    /// The project's files and skills are read again at the next `@` or `/`.
    pub(crate) fn forget_popup_files(&mut self) {
        self.popup_data.root = None;
        self.popup_data.skills = None;
    }

    pub(crate) fn popup_open(&self) -> bool {
        self.popup.as_ref().is_some_and(|p| !p.entries.is_empty())
    }

    pub(crate) fn move_popup(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.popup {
            let len = p.entries.len() as isize;
            if len > 0 {
                p.row = (p.row as isize + delta).rem_euclid(len) as usize;
                self.popup_data.scroll.scroll_to_item(p.row);
                cx.notify();
            }
        }
    }

    pub(crate) fn close_popup(&mut self, cx: &mut Context<Self>) {
        self.popup = None;
        self.popup_data.dismissed = Some(self.input.read(cx).value().to_string());
        cx.notify();
    }

    /// Puts the entry at `row` in the prompt: a command or skill as
    /// `/name `, run at once when it takes no arguments; a file or folder as
    /// an `@path` chip.
    pub(crate) fn pick_popup(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = self.popup.take() else {
            return;
        };
        let Some(entry) = popup.entries.get(row).cloned() else {
            return;
        };
        let (text, cursor) = {
            let input = self.input.read(cx);
            (input.value().to_string(), input.cursor())
        };
        match trigger(&text, cursor) {
            Some(Trigger::Slash(_)) => {
                let rest = text[cursor..].trim_start();
                let line = if rest.is_empty() {
                    format!("/{} ", entry.value)
                } else {
                    format!("/{} {rest}", entry.value)
                };
                self.input.update(cx, |s, cx| {
                    s.set_value(line.clone(), window, cx);
                    let end = entry.value.len() + 2;
                    s.set_selected_range(end..end, cx);
                });
                self.popup_data.skills = None;
                if entry.runs && rest.is_empty() {
                    self.submit(window, cx);
                }
            }
            Some(Trigger::Mention { range, .. }) => {
                let text = mention::mention(&entry.value);
                let label = Path::new(entry.value.trim_end_matches('/'))
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| entry.value.clone());
                let token = InlineToken::new(entry.value.clone(), text.clone()).with_label(
                    if entry.kind == Kind::Folder {
                        format!("{label}/")
                    } else {
                        label
                    },
                );
                self.input.update(cx, |s, cx| {
                    if s.replace_range_with_token(range.clone(), token, window, cx)
                        .is_err()
                    {
                        // A plain `@path` says the same to the model.
                        s.set_selected_range(range.clone(), cx);
                        s.replace(text.clone(), window, cx);
                    }
                    s.insert(" ", window, cx);
                });
            }
            None => {}
        }
        self.input.update(cx, |s, cx| s.focus(window, cx));
        self.popup = None;
        cx.notify();
    }

    /// The popup beside the composer, or nothing.
    pub(crate) fn render_popup(&self, place: Place, cx: &mut Context<Self>) -> Option<AnyElement> {
        let popup = self.popup.as_ref().filter(|p| !p.entries.is_empty())?;
        let p = style::palette(cx);
        let slash = matches!(popup.trigger, Trigger::Slash(_));
        let (Place::Over(tallest) | Place::Under(tallest)) = place;
        let mut list = v_flex()
            .id("composer-popup")
            .max_h(tallest)
            .overflow_y_scroll()
            .track_scroll(&self.popup_data.scroll)
            .p_1();
        let mut section = None;
        for (i, entry) in popup.entries.iter().enumerate() {
            let heading = match entry.kind {
                Kind::Command => "Commands",
                Kind::Skill => "Skills",
                Kind::File | Kind::Folder => "Files",
            };
            // Each entry is one child, its heading included, so the scroll
            // handle's item index is the entry's.
            let first = section != Some(heading);
            section = Some(heading);
            let heading = first.then(|| {
                div()
                    .px_2()
                    .pt_2()
                    .pb_1()
                    .text_xs()
                    .text_color(p.muted)
                    .child(heading)
            });
            let icon: Icon = match entry.kind {
                Kind::Command => Icon::new(Lucide::Terminal),
                Kind::Skill => Icon::new(Lucide::Sparkles),
                Kind::File => Icon::new(IconName::File),
                Kind::Folder => Icon::new(IconName::Folder),
            };
            let (name, detail) = match entry.kind {
                Kind::Command | Kind::Skill => (format!("/{}", entry.value), entry.detail.clone()),
                _ => (
                    Path::new(entry.value.trim_end_matches('/'))
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| entry.value.clone()),
                    entry.detail.clone(),
                ),
            };
            let selected = i == popup.row;
            list = list.child(
                v_flex().children(heading).child(
                    h_flex()
                        .id(("popup-row", i))
                        .gap(px(10.))
                        .px_2()
                        .h(style::ROW_HEIGHT)
                        .rounded(style::RADIUS_SM)
                        .cursor_pointer()
                        .text_color(p.ink_2)
                        .when(selected, |r| r.bg(p.hover).text_color(p.ink))
                        .hover(|r| r.bg(p.hover).text_color(p.ink))
                        .child(icon.medium().text_color(p.muted))
                        .child(div().flex_none().text_size(style::UI.size).child(name))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(p.muted)
                                .child(first_line(&detail)),
                        )
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.pick_popup(i, window, cx)),
                        ),
                ),
            );
        }
        let footer = if slash {
            "Commands and capabilities · Use @ to add context"
        } else {
            "Use @ to add context · Use / for capabilities"
        };
        Some(
            v_flex()
                .absolute()
                // The stack's cards may be under it.
                .occlude()
                .left_0()
                .right_0()
                .map(|e| match place {
                    Place::Under(_) => e.top_full().mt_2(),
                    Place::Over(_) => e.bottom_full().mb_2(),
                })
                // A menu: `overlay`, `radius-lg`, `shadow-overlay`.
                .rounded(style::RADIUS_LG)
                .bg(p.overlay)
                .shadow(p.overlay_shadow())
                .child(list)
                .child(
                    div()
                        .px_3()
                        .py_1p5()
                        .border_t_1()
                        .border_color(p.hairline)
                        .text_size(style::CAPTION.size)
                        .text_color(p.faint)
                        .child(footer),
                )
                .into_any_element(),
        )
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::{Kind, PathBuf, Trigger, file_entries, folders, score, slash_entries, trigger};

    #[test]
    fn slash_triggers_only_at_the_start_before_a_space() {
        assert_eq!(trigger("/he", 3), Some(Trigger::Slash("he".into())));
        assert_eq!(trigger("/", 1), Some(Trigger::Slash("".into())));
        assert_eq!(trigger("/help me", 8), None);
        assert_eq!(trigger("a /he", 5), None);
    }

    #[test]
    fn at_triggers_at_the_start_of_the_word_the_cursor_ends() {
        assert_eq!(
            trigger("look at @src/ma", 15),
            Some(Trigger::Mention {
                range: 8..15,
                query: "src/ma".into()
            })
        );
        // The rest of the word is replaced too.
        assert_eq!(
            trigger("@ab cd", 2),
            Some(Trigger::Mention {
                range: 0..3,
                query: "a".into()
            })
        );
        assert_eq!(trigger("me@mail", 7), None);
        assert_eq!(trigger("@x done", 7), None);
        // Multibyte whitespace before the word.
        assert_eq!(
            trigger("a\u{3000}@b", 6),
            Some(Trigger::Mention {
                range: 4..6,
                query: "b".into()
            })
        );
    }

    #[test]
    fn score_prefers_prefix_then_substring_then_subsequence() {
        let prefix = score("ma", "main.rs").unwrap();
        let inner = score("ai", "main.rs").unwrap();
        let spread = score("mrs", "main.rs").unwrap();
        assert!(prefix > inner && inner > spread);
        assert_eq!(score("zz", "main.rs"), None);
        assert_eq!(score("MA", "main.rs"), Some(prefix));
    }

    #[test]
    fn slash_lists_commands_then_skills() {
        let skills = vec![("review".to_string(), "Review code".to_string())];
        let all = slash_entries("", &skills);
        assert_eq!(all[0].value, "help");
        assert_eq!(all.last().unwrap().kind, Kind::Skill);
        // `/clear` is an alias of `/new`.
        let some = slash_entries("cle", &skills);
        assert_eq!(some[0].value, "new");
        assert!(some[0].runs);
        let model = slash_entries("model", &skills);
        assert!(!model[0].runs, "/model takes an argument");
    }

    #[test]
    fn files_rank_name_matches_first_and_list_folders() {
        let files: Vec<PathBuf> = ["a/main.rs", "main/x.rs", "src/lib.rs"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let dirs = folders(&files);
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("a"),
                PathBuf::from("main"),
                PathBuf::from("src")
            ]
        );
        let found = file_entries("main", &files, &dirs);
        assert_eq!(found[0].value, "main/");
        assert_eq!(found[0].kind, Kind::Folder);
        assert_eq!(found[1].value, "a/main.rs");
        assert_eq!(found.len(), 3);
    }
}
