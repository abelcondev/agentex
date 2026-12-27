//! gpui-base always enables dollar-delimited math. Escape dollars only in
//! ordinary GFM text, leaving literal code, link destinations and HTML alone.
//! Only the view sees the escapes. The transcript keeps the original Markdown.
use std::borrow::Cow;

use markdown::{ParseOptions, mdast::Node};

use super::{Context, TextViewState};

pub(crate) fn view(source: &str, cx: &mut Context<TextViewState>) -> TextViewState {
    TextViewState::markdown(&display(source), cx)
}

fn display(source: &str) -> Cow<'_, str> {
    if !source.contains('$') {
        return Cow::Borrowed(source);
    }
    let Ok(Ok(root)) =
        std::panic::catch_unwind(|| markdown::to_mdast(source, &ParseOptions::gfm()))
    else {
        return Cow::Borrowed(source);
    };
    let mut out = String::new();
    let mut start = 0;
    let mut pending = vec![&root];
    while let Some(node) = pending.pop() {
        // An autolink's text is also its destination. Only explicit links
        // have a separate Markdown label that can safely contain escapes.
        if let Node::Link(link) = node
            && let Some(pos) = &link.position
            && !source[pos.start.offset..].starts_with('[')
        {
            continue;
        }
        if let Some(children) = node.children() {
            pending.extend(children.iter().rev());
        }
        let Node::Text(text) = node else { continue };
        let Some(pos) = &text.position else { continue };
        for (offset, _) in source[pos.start.offset..pos.end.offset].match_indices('$') {
            let i = pos.start.offset + offset;
            let slashes = source[..i]
                .bytes()
                .rev()
                .take_while(|&b| b == b'\\')
                .count();
            if slashes.is_multiple_of(2) {
                out.push_str(&source[start..i]);
                out.push('\\');
                start = i;
            }
        }
    }
    if start == 0 {
        return Cow::Borrowed(source);
    }
    out.push_str(&source[start..]);
    Cow::Owned(out)
}

// A closing backtick can turn earlier prose into literal code. Recompute
// from the original in that case. set_text appends when the prefix matches.
pub(crate) fn append(
    state: &mut TextViewState,
    source: &str,
    delta: &str,
    cx: &mut Context<TextViewState>,
) {
    if delta.contains('$') || (delta.contains(['`', '>', ')', ']']) && source.contains('$')) {
        state.set_text(&display(source), cx);
    } else {
        state.push_str(delta, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view_options() -> ParseOptions {
        let mut options = ParseOptions::gfm();
        options.constructs.math_text = true;
        options.constructs.math_flow = true;
        options
    }

    #[test]
    fn amounts_are_separate_strong_runs_even_with_math_enabled() {
        let source = display("muestra **$043**, y debería mostrar **$7**.");
        let root = markdown::to_mdast(&source, &view_options()).unwrap();
        let paragraph = &root.children().unwrap()[0];
        let bold: Vec<_> = paragraph
            .children()
            .unwrap()
            .iter()
            .filter(|n| matches!(n, Node::Strong(_)))
            .map(ToString::to_string)
            .collect();
        assert_eq!(bold, ["$043", "$7"]);
    }

    #[test]
    fn autolinks_keep_their_text_and_destination() {
        let url = "https://example.org/$x";
        for source in [url.to_string(), format!("<{url}>")] {
            let input = display(&source);
            assert_eq!(input, source);
            let root = markdown::to_mdast(&input, &view_options()).unwrap();
            let paragraph = &root.children().unwrap()[0];
            let Node::Link(link) = &paragraph.children().unwrap()[0] else {
                panic!("expected an autolink");
            };
            assert_eq!(link.url, url);
            assert_eq!(link.children[0].to_string(), url);
        }
        assert_eq!(display("[**$5**](url)"), r"[**\$5**](url)");
    }

    #[test]
    fn literal_dollars_and_existing_escapes() {
        let source = r#"\$5 `$x` [link](https://example.org/$x)

    $foo

~~~sh
echo $bar
~~~"#;
        assert_eq!(display(source), source);
        assert_eq!(display(r"\\$5"), r"\\\$5");
    }
}
