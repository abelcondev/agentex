//! Exercise the actual sidebar routes, transcript layout and input events.
use super::{Fixture, Message, session, test_home};
use crate::{AgentEvent, worktree::fixtures};
use agentex_core::{
    message::Role,
    tasks::{TaskInfo, TaskKind},
    tools::Todo,
};
use gpui_kit::{
    ListState, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px,
    size,
};

fn running_activity_task() -> TaskInfo {
    TaskInfo {
        id: "bg-1".into(),
        title: "Background task".into(),
        command: "cargo test --locked".into(),
        kind: TaskKind::Shell,
        running: true,
        started_ms: crate::session::now_ms(),
        ..Default::default()
    }
}

fn long_chat(cwd: std::path::PathBuf) -> String {
    let id = Fixture::save(cwd);
    let mut saved = session::Session::load(&id).unwrap();
    saved.history = (0..32)
        .flat_map(|i| {
            let mut reply = Message::user_text(format!(
                "Reply {i}\n\nA longer paragraph with **markdown** formatting so wrapping and layout height vary across narrow and wide windows."
            ));
            reply.role = Role::Assistant;
            [Message::user_text(format!("Question {i}")), reply]
        })
        .collect();
    saved.save().unwrap();
    id
}

fn bottom(t: &Fixture, cx: &mut VisualTestContext) -> ListState {
    let scroll = t.app.read_with(cx, |app, _| app.scroll.clone());
    assert!(scroll.max_offset_for_scrollbar().y > px(500.));
    assert_eq!(
        -scroll.scroll_px_offset_for_scrollbar().y,
        scroll.max_offset_for_scrollbar().y
    );
    assert!(t.app.read_with(cx, |app, _| app.at_bottom()));
    scroll
}

fn read_earlier(scroll: &ListState, cx: &mut VisualTestContext) {
    cx.simulate_event(ScrollEvent {
        position: scroll.viewport_bounds().center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(300.))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert!(
        -scroll.scroll_px_offset_for_scrollbar().y < scroll.max_offset_for_scrollbar().y - px(100.)
    );
}

fn click_down_arrow(scroll: &ListState, cx: &mut VisualTestContext) {
    let bounds = scroll.viewport_bounds();
    cx.simulate_click(
        point(bounds.center().x, bounds.bottom() - px(26.)),
        Modifiers::default(),
    );
}

#[gpui_kit::test]
fn local_chat_follows_after_disk_and_parked_switches(cx: &mut TestAppContext) {
    test_home();
    let (main, tree, _) = fixtures::nested_worktrees("scroll");
    let local = long_chat(main.clone());
    let task = long_chat(tree.clone());
    let (t, cx) = Fixture::open_in(cx, tree, None);
    cx.simulate_resize(size(px(720.), px(650.)));
    t.draw(cx);
    let token = t.app.update(cx, |app, cx| {
        assert_eq!(app.conv().session_id, task);
        app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx);
        app.conv().token
    });
    for (parked, start) in [(false, false), (false, true), (true, false)] {
        read_earlier(&bottom(&t, cx), cx);
        t.app.update_in(cx, |app, window, cx| {
            assert_eq!(app.parked(&local).is_some(), parked);
            app.open_local_chat(window, cx);
        });
        t.draw(cx);
        let scroll = bottom(&t, cx);
        let height = scroll.viewport_bounds().size.height;

        // Multiline composer growth and shrink preserve follow-at-bottom.
        t.write("one\ntwo\nthree\nfour\nfive\nsix", cx);
        cx.run_until_parked();
        assert!(scroll.viewport_bounds().size.height < height);
        bottom(&t, cx);
        t.write("", cx);
        cx.run_until_parked();
        assert_eq!(scroll.viewport_bounds().size.height, height);
        bottom(&t, cx);

        // Background card and todo panel visibility preserve follow-at-bottom when pinned.
        t.app.update(cx, |app, cx| {
            app.activity.tasks = vec![running_activity_task()];
            app.dispatch(
                app.conv().token,
                AgentEvent::Todos(vec![Todo {
                    content: "Check scroll".into(),
                    status: "in_progress".into(),
                }]),
                cx,
            );
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("background-header").is_some());
        assert!(scroll.viewport_bounds().size.height < height);
        bottom(&t, cx);
        t.app.update(cx, |app, cx| {
            app.activity.tasks.clear();
            app.dispatch(app.conv().token, AgentEvent::Todos(Vec::new()), cx);
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("background-header").is_none());
        assert_eq!(scroll.viewport_bounds().size.height, height);
        bottom(&t, cx);

        // Manual scroll up: composer height changes preserve reading position.
        read_earlier(&scroll, cx);
        assert!(!t.app.read_with(cx, |app, _| app.at_bottom()));
        let reading = scroll.logical_scroll_top();
        t.write("one\ntwo\nthree\nfour\nfive\nsix", cx);
        cx.run_until_parked();
        assert!(scroll.viewport_bounds().size.height < height);
        assert_eq!(scroll.logical_scroll_top(), reading);
        t.write("", cx);
        cx.run_until_parked();
        assert_eq!(scroll.viewport_bounds().size.height, height);
        assert_eq!(scroll.logical_scroll_top(), reading);

        // Streaming, updates in other chats, and activity badge / todo
        // visibility changes must not pull a reader down.
        t.app.update(cx, |app, cx| {
            assert_eq!(app.conv().session_id, local);
            app.dispatch(token, AgentEvent::TextDelta("background".into()), cx);
            if parked {
                app.dispatch(app.conv().token, AgentEvent::TextDelta("stream".into()), cx);
            }
            app.activity.tasks = vec![running_activity_task()];
            app.dispatch(
                app.conv().token,
                AgentEvent::Todos(vec![Todo {
                    content: "Background task".into(),
                    status: "in_progress".into(),
                }]),
                cx,
            );
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("background-header").is_some());
        assert!(scroll.viewport_bounds().size.height < height);
        assert_eq!(scroll.logical_scroll_top(), reading);
        t.app.update(cx, |app, cx| {
            app.dispatch(app.conv().token, AgentEvent::Todos(Vec::new()), cx);
            app.activity.tasks.clear();
            cx.notify();
        });
        t.draw(cx);
        assert!(cx.debug_bounds("background-header").is_none());
        assert_eq!(scroll.viewport_bounds().size.height, height);
        assert_eq!(scroll.logical_scroll_top(), reading);

        // Down arrow returns to bottom and clears the scrolled-up state.
        click_down_arrow(&scroll, cx);
        t.draw(cx);
        bottom(&t, cx);

        if start {
            t.app.update(cx, |app, cx| {
                app.dispatch(app.conv().token, AgentEvent::TurnStarted, cx)
            });
        }
        if parked {
            // Switch twice more before GPUI lays out the next frame.
            t.app.update_in(cx, |app, window, cx| {
                app.open_from_list(&task, cx);
                app.open_local_chat(window, cx);
            });
            t.draw(cx);
            assert_eq!(
                t.app.read_with(cx, |app, _| app.conv().session_id.clone()),
                local
            );
            bottom(&t, cx);
        }
        t.go(&task, cx);
    }
    fixtures::cleanup(&main);
}

#[gpui_kit::test]
fn stale_load_cannot_move_the_current_reader(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let id = long_chat(super::folder(&t.home));
    let stale = t.saved_chat(cx);
    t.go(&id, cx);
    let scroll = bottom(&t, cx);
    read_earlier(&scroll, cx);
    let reading = scroll.logical_scroll_top();
    t.app.update(cx, |app, cx| {
        app.open_from_list(&stale, cx);
        app.open_from_list(&id, cx);
    });
    t.draw(cx);
    assert_eq!(
        t.app.read_with(cx, |app, _| app.conv().session_id.clone()),
        id
    );
    assert_eq!(scroll.logical_scroll_top(), reading);
}

#[gpui_kit::test]
fn narrow_window_and_multiline_composer_preserve_scroll_behavior(cx: &mut TestAppContext) {
    test_home();
    let (main, tree, _) = fixtures::nested_worktrees("scroll-narrow");
    let local = long_chat(main.clone());
    let _task = long_chat(tree.clone());
    let (t, cx) = Fixture::open_in(cx, tree, None);
    cx.simulate_resize(size(px(460.), px(560.)));
    t.draw(cx);

    t.app.update_in(cx, |app, window, cx| {
        app.open_local_chat(window, cx);
    });
    t.draw(cx);
    assert_eq!(
        t.app.read_with(cx, |app, _| app.conv().session_id.clone()),
        local
    );
    let scroll = bottom(&t, cx);
    let height = scroll.viewport_bounds().size.height;

    // Multiline composer growth and shrink in a narrow window keep bottom pinned.
    t.write("line 1\nline 2\nline 3\nline 4\nline 5", cx);
    cx.run_until_parked();
    assert!(scroll.viewport_bounds().size.height < height);
    bottom(&t, cx);

    // Manual scroll up + composer shrink preserves reading position.
    read_earlier(&scroll, cx);
    let reading = scroll.logical_scroll_top();
    t.write("", cx);
    cx.run_until_parked();
    assert_eq!(scroll.viewport_bounds().size.height, height);
    assert_eq!(scroll.logical_scroll_top(), reading);

    // Down arrow works in a narrow window.
    click_down_arrow(&scroll, cx);
    t.draw(cx);
    bottom(&t, cx);

    fixtures::cleanup(&main);
}

#[gpui_kit::test]
fn mixed_heights_virtualize_and_preserve_folding_images_cards_and_scroll_anchor(
    cx: &mut TestAppContext,
) {
    use crate::transcript::{DisplayRow, Item, Row};
    use gpui_kit::{
        AppContext as _, Image, ImageFormat, ListOffset, component::text::TextViewState,
    };
    use std::sync::Arc;

    const PNG: &[u8] = b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x00\x00\x00\x00:~\x9bU\x00\x00\x00\x0aIDATx\x9cc`\x00\x00\x00\x02\x00\x01H\xaf\xa4q\x00\x00\x00\x00IEND\xaeB`\x82";

    let (t, cx) = Fixture::open(cx);
    let chat = t.saved_chat(cx);
    t.go(&chat, cx);
    cx.simulate_resize(size(px(720.), px(640.)));

    let started_json = serde_json::to_string(&agentex_core::start_worktree::Started {
        issue: 356,
        title: "Virtualize long transcripts".into(),
        branch: "virtualize-356".into(),
        path: std::path::PathBuf::from("/tmp/wt-356"),
        session_id: "sess-wt-356".into(),
        existing: false,
        model: None,
        effort: None,
        reason: None,
        continuation: None,
        warning: None,
    })
    .unwrap();

    // Seed 120 mixed-height turns (~600 items): short prompts, image prompts,
    // folded work with tools & thinking, a worktree card, and long markdown answers.
    let (image_user_ix, work_user_ix, wt_tool_ix) = t.app.update(cx, |app, cx| {
        let mut items = Vec::new();
        let mut image_user_ix = 0;
        let mut work_user_ix = 0;
        let mut wt_tool_ix = 0;
        for turn in 0..120usize {
            let images = if turn == 60 {
                image_user_ix = items.len();
                vec![Arc::new(Image::from_bytes(ImageFormat::Png, PNG.to_vec()))]
            } else {
                Vec::new()
            };
            let user_ix = items.len();
            if turn == 61 {
                work_user_ix = user_ix;
            }
            items.push(Item::user(format!("Prompt for turn {turn}"), images));
            items.push(Item::Thinking {
                text: format!("Reasoning step for turn {turn}\nSecond line of thought."),
                expanded: false,
            });
            let tool_name = if turn == 61 {
                wt_tool_ix = items.len();
                agentex_core::start_worktree::TOOL
            } else {
                "bash"
            };
            let tool_out = if turn == 61 {
                started_json.clone()
            } else {
                (0..15)
                    .map(|l| format!("output line {l} for turn {turn}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            items.push(Item::Tool {
                id: format!("call-{turn}"),
                name: tool_name.into(),
                summary: format!("cmd {turn}"),
                diff: Box::new(None),
                output: Some((tool_out.clone(), false)),
                output_view: Box::new(Some((tool_out, 15))),
                output_expanded: false,
                full_output: None,
                output_total: None,
                full_text: None,
                full_shown_lines: None,
                full_load_pending: false,
                live: String::new(),
                expanded: false,
            });
            let md = if turn % 3 == 0 {
                format!(
                    "## Heading {turn}\n\n{}\n\n```rust\nfn f_{turn}() {{}}\n```",
                    "Long paragraph text with **bold** and `code`. ".repeat(8)
                )
            } else {
                format!("Short reply {turn}.")
            };
            let view = cx.new(|cx| TextViewState::markdown(&md, cx));
            items.push(Item::Assistant { view, text: md });
        }
        let conv = app.conv_mut();
        conv.items = items;
        conv.transcript.invalidate_all();
        app.sync_active_transcript();
        cx.notify();
        (image_user_ix, work_user_ix, wt_tool_ix)
    });
    t.draw(cx);

    let scroll = bottom(&t, cx);
    let total_rows = t
        .app
        .read_with(cx, |app, _| app.conv().transcript.row_count());
    assert!(
        total_rows > 300,
        "expected >300 display rows, got {total_rows}"
    );

    // Virtualization: only a small subset of rows near the viewport are laid out.
    let measured_visible = (0..total_rows)
        .filter(|&ix| scroll.bounds_for_item(ix).is_some())
        .count();
    assert!(
        measured_visible > 0 && measured_visible < 40,
        "expected virtualized window (<40 rows), got {measured_visible} of {total_rows}"
    );

    // Worktree card stays present in DisplayRows even while turn 61's work is folded.
    let (image_row_ix, work_row_ix, card_row_ix) = t.app.read_with(cx, |app, _| {
        let rows = app.conv().transcript.rows();
        let img_row = rows
            .iter()
            .position(|r| matches!(r, DisplayRow::Row(Row::Item(ix)) if *ix == image_user_ix))
            .expect("image prompt row");
        let wk_row = rows
            .iter()
            .position(
                |r| matches!(r, DisplayRow::Row(Row::Work { user, .. }) if *user == work_user_ix),
            )
            .expect("folded work row");
        let card_row = rows
            .iter()
            .position(|r| matches!(r, DisplayRow::WorktreeCard(ix) if *ix == wt_tool_ix))
            .expect("worktree card row");
        (img_row, wk_row, card_row)
    });
    assert!(card_row_ix > work_row_ix);

    // Jump to the middle (showing the image prompt, folded work row, and worktree card).
    t.app.update(cx, |app, cx| {
        app.scroll.scroll_to(ListOffset {
            item_ix: image_row_ix,
            offset_in_item: px(0.),
        });
        cx.notify();
    });
    t.draw(cx);
    assert!(!t.app.read_with(cx, |app, _| app.at_bottom()));
    let anchor_before = scroll.logical_scroll_top();
    let img_bounds = scroll
        .bounds_for_item(image_row_ix)
        .expect("image prompt should be visible");
    assert!(img_bounds.size.height > px(30.));
    let work_height_folded = scroll
        .bounds_for_item(work_row_ix)
        .expect("work row should be visible")
        .size
        .height;

    // Expand Row::Work: height grows, scroll anchor stays pinned, and we stay scrolled up.
    t.app.update(cx, |app, cx| {
        let conv = app.conv_mut();
        if let Some(Item::User { show_work, .. }) = conv.items.get_mut(work_user_ix) {
            *show_work = true;
        }
        conv.transcript.mark_work_changed(work_user_ix);
        cx.notify();
    });
    t.draw(cx);
    assert_eq!(scroll.logical_scroll_top(), anchor_before);
    assert!(!t.app.read_with(cx, |app, _| app.at_bottom()));
    let work_height_open = scroll
        .bounds_for_item(work_row_ix)
        .expect("expanded work row should be visible")
        .size
        .height;
    assert!(
        work_height_open > work_height_folded,
        "expanding Row::Work should increase row height ({work_height_open:?} vs {work_height_folded:?})"
    );

    // Collapse Row::Work back: height shrinks and anchor still holds.
    t.app.update(cx, |app, cx| {
        let conv = app.conv_mut();
        if let Some(Item::User { show_work, .. }) = conv.items.get_mut(work_user_ix) {
            *show_work = false;
        }
        conv.transcript.mark_work_changed(work_user_ix);
        cx.notify();
    });
    t.draw(cx);
    assert_eq!(scroll.logical_scroll_top(), anchor_before);
    assert_eq!(
        scroll
            .bounds_for_item(work_row_ix)
            .expect("refolded work row")
            .size
            .height,
        work_height_folded
    );
}

#[gpui_kit::test]
fn streaming_mixed_heights_follows_at_bottom_and_holds_anchor_when_scrolled_up(
    cx: &mut TestAppContext,
) {
    use crate::transcript::Item;

    let (t, cx) = Fixture::open(cx);
    let id = long_chat(super::folder(&t.home));
    t.go(&id, cx);
    cx.simulate_resize(size(px(720.), px(640.)));
    t.draw(cx);
    let scroll = bottom(&t, cx);

    // Start a streaming turn while pinned at bottom.
    let token = t.app.update(cx, |app, cx| {
        let token = app.conv().token;
        app.conv_mut()
            .items
            .push(Item::user("Stream test".into(), Vec::new()));
        app.dispatch(token, AgentEvent::TurnStarted, cx);
        app.dispatch(token, AgentEvent::ThinkingDelta("Considering ".into()), cx);
        app.dispatch(
            token,
            AgentEvent::ToolCall {
                id: "t-stream".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "cargo test"}),
                summary: "cargo test".into(),
                diff: None,
            },
            cx,
        );
        app.dispatch(
            token,
            AgentEvent::ToolOutput {
                id: "t-stream".into(),
                text: "running 10 tests\nok\n".into(),
            },
            cx,
        );
        app.dispatch(
            token,
            AgentEvent::ToolResult {
                id: "t-stream".into(),
                content: "ok".into(),
                is_error: false,
                full_output: None,
                total_lines: None,
            },
            cx,
        );
        app.dispatch(token, AgentEvent::TextDelta("First line.\n\n".into()), cx);
        token
    });
    t.draw(cx);
    bottom(&t, cx);

    // Capture the Entity<TextViewState> identity so we verify selection state is
    // preserved in place rather than recreated on deltas.
    let view_id = t.app.read_with(cx, |app, _| match app.conv().items.last() {
        Some(Item::Assistant { view, .. }) => view.entity_id(),
        _ => panic!("expected trailing assistant item"),
    });

    // Stream more markdown deltas while pinned: stays at bottom and keeps same TextViewState.
    for i in 0..8 {
        t.app.update(cx, |app, cx| {
            app.dispatch(
                token,
                AgentEvent::TextDelta(format!("Paragraph {i} with **markdown** and `code`.\n\n")),
                cx,
            );
        });
        t.draw(cx);
        bottom(&t, cx);
    }
    let view_id_after = t.app.read_with(cx, |app, _| match app.conv().items.last() {
        Some(Item::Assistant { view, .. }) => view.entity_id(),
        _ => panic!("expected trailing assistant item"),
    });
    assert_eq!(
        view_id, view_id_after,
        "TextViewState must be preserved across deltas"
    );

    // Scroll up: streaming deltas and TurnEnded must NOT pull the reader down.
    read_earlier(&scroll, cx);
    let reading = scroll.logical_scroll_top();
    assert!(!t.app.read_with(cx, |app, _| app.at_bottom()));

    t.app.update(cx, |app, cx| {
        app.dispatch(
            token,
            AgentEvent::TextDelta("More streamed text.\n\n".into()),
            cx,
        );
        app.dispatch(token, AgentEvent::TurnEnded, cx);
    });
    t.draw(cx);
    assert_eq!(scroll.logical_scroll_top(), reading);
    assert!(!t.app.read_with(cx, |app, _| app.at_bottom()));

    // Clicking the down-arrow jumps back to bottom and resumes following.
    click_down_arrow(&scroll, cx);
    t.draw(cx);
    bottom(&t, cx);
}

#[gpui_kit::test]
fn dollar_amounts_in_complete_and_streamed_replies(cx: &mut TestAppContext) {
    use crate::transcript::Item;

    let (t, cx) = Fixture::open(cx);
    let chat = t.saved_chat(cx);
    t.go(&chat, cx);
    const REPLY: &str = "muestra **$043**, y debería mostrar **$7**.";
    let cases: &[(&[&str], &str)] = &[
        (&[REPLY], "muestra $043, y debería mostrar $7."),
        (
            &[
                "muestra *",
                "*",
                "$",
                "043*",
                "*, y debería mostrar *",
                "*$",
                "7*",
                "*.",
            ],
            "muestra $043, y debería mostrar $7.",
        ),
        (&["A lone $"], "A lone $"),
        (
            &["`$a $b", "`\n\n```sh\n", "echo $a $b\n```"],
            "$a $b\necho $a $b",
        ),
    ];
    let mut check = |chunks: &[&str], plain: &str| {
        let token = t.app.update(cx, |app, cx| {
            let token = app.conv().token;
            app.conv_mut()
                .items
                .push(Item::user("Test".into(), Vec::new()));
            app.dispatch(token, AgentEvent::TurnStarted, cx);
            token
        });
        for chunk in chunks {
            t.app.update(cx, |app, cx| {
                app.dispatch(token, AgentEvent::TextDelta((*chunk).into()), cx);
            });
            t.draw(cx);
        }
        let view = t.app.read_with(cx, |app, _| {
            let Some(Item::Assistant { view, text }) = app.conv().items.last() else {
                panic!("expected assistant reply");
            };
            assert_eq!(text, &chunks.concat());
            view.clone()
        });
        t.draw(cx);
        view.update(cx, |state, cx| {
            assert_eq!(state.rendered_text().as_str().trim(), plain);
            state.select_all(cx);
            assert_eq!(state.selected_text().trim(), plain);
        });
        t.app
            .update(cx, |app, cx| app.dispatch(token, AgentEvent::TurnEnded, cx));
        view.read_with(cx, |state, _| state.rendered_text().source().to_owned())
    };
    for &(chunks, plain) in cases {
        check(chunks, plain);
    }

    for (prefix, suffix, url) in [
        (
            "https://example.org/a/",
            "LATEST",
            "https://example.org/a/$LATEST",
        ),
        ("<https://example.org/", "x>", "https://example.org/$x"),
    ] {
        for price in [false, true] {
            let mut chunks = vec!["see ", prefix, "$", suffix, " now"];
            let mut plain = format!("see {url} now");
            if price {
                chunks.extend([" *", "*", "$", "5*", "*"]);
                plain.push_str(" $5");
            }
            let whole = chunks.concat();
            for input in [check(&[&whole], &plain), check(&chunks, &plain)] {
                assert_autolink(&input, url, price);
            }
        }
    }
}

// The view exposes plain text, so also inspect the actual view input using
// gpui-base's math settings to check the destination and the bold run.
fn assert_autolink(input: &str, url: &str, price: bool) {
    use markdown::{ParseOptions, mdast::Node};
    let mut options = ParseOptions::gfm();
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    let root = markdown::to_mdast(input, &options).unwrap();
    let paragraph = &root.children().unwrap()[0];
    let children = paragraph.children().unwrap();
    let Node::Link(link) = &children[1] else {
        panic!("expected an autolink in {input}");
    };
    assert_eq!(link.url, url);
    assert_eq!(link.children[0].to_string(), url);
    if price {
        let last = children.last().unwrap();
        assert!(matches!(last, Node::Strong(_)));
        assert_eq!(last.to_string(), "$5");
    }
}
