//! The local-only `/status` card in the chat.

use crate::transcript::StatusItem;
use agentex_core::status::StatusKind;

use gpui_kit::{InteractiveElement, base::StyledExt};

use super::*;
use crate::icons::Lucide;
use crate::style::IconSize;

pub(crate) fn render(status: &StatusItem, cx: &mut Context<AgentexApp>) -> AnyElement {
    let card_id = status.id;
    let report = &status.report;
    let p = style::palette(cx);
    let mut card = v_flex()
        .id(("status-card", card_id))
        .w_full()
        .gap_1p5()
        .p_4()
        .rounded(style::RADIUS_LG)
        .bg(p.raised)
        .shadow(p.raised_shadow());
    let mut heading = h_flex()
        .gap_2()
        .items_center()
        .child(Icon::new(Lucide::GitBranch).medium().text_color(p.muted))
        .child(div().text_sm().font_medium().child("Status"));
    heading = heading.child(
        div()
            .text_xs()
            .text_color(p.faint)
            .child(report.cwd.display().to_string()),
    );
    card = card.child(heading);
    let mut previous = None;
    for (index, row) in report.rows.iter().enumerate() {
        let section = row.kind.section();
        if previous != Some(section) {
            previous = Some(section);
            card = card.child(
                div()
                    .text_xs()
                    .text_color(p.faint)
                    .mt_1()
                    .child(section.to_string()),
            );
        }
        let icon = match row.kind {
            StatusKind::Git => Lucide::GitBranch,
            StatusKind::Worktree => Lucide::FolderGit,
            StatusKind::PullRequest => Lucide::GitPullRequest,
            StatusKind::Issue => Lucide::CircleDot,
            StatusKind::Task => Lucide::ListTodo,
            StatusKind::Note => Lucide::CircleAlert,
        };
        let text = row.text.clone();
        let detail = row.detail.clone();
        card = card.child(
            h_flex()
                .gap_2()
                .text_sm()
                .items_start()
                .child(Icon::new(icon).medium().mt_0p5().text_color(p.muted))
                .child(
                    div()
                        .id((
                            "status-detail",
                            card_id.saturating_mul(1000).saturating_add(index as u64),
                        ))
                        .min_w_0()
                        .flex_1()
                        .child(text)
                        .when(!detail.is_empty(), |d| {
                            d.tooltip(move |window, cx| {
                                Tooltip::new(detail.clone()).build(window, cx)
                            })
                        }),
                ),
        );
    }
    if let Some(note) = &report.note {
        card = card.child(
            h_flex()
                .gap_2()
                .text_xs()
                .text_color(p.muted)
                .child(Icon::new(Lucide::CircleAlert).small())
                .child(note.clone()),
        );
    }
    card.into_any_element()
}
