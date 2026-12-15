//! The app's icons: Lucide (ISC licence, see gpui-kit-assets' LICENSE-LUCIDE),
//! the component bundle plus the ones it leaves out. Every icon, the
//! component library's own included, is drawn at the design system's stroke
//! of 1.5 instead of Lucide's 2: [`AppAssets`] rewrites the stroke as it
//! loads each SVG, so the whole set stays one family.

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

pub use gpui_kit::assets::IconName as Lucide;

icon_assets!(
    ExtraIcons,
    [
        CirclePlus,
        SquarePen,
        Terminal,
        Shield,
        ShieldCheck,
        ShieldAlert,
        Hand,
        Lightbulb,
        GitBranch,
        GitFork,
        GitPullRequest,
        FolderGit,
        FolderGit2,
        Braces,
        FileCode,
        Pencil,
        PencilOff,
        Trash,
        ListFilter,
        Paperclip,
        Brain,
        Sparkles,
        FilePen,
        FileSearch,
        Hash,
        Image,
        Keyboard,
        ListTodo,
        Circle,
        CircleDot,
        CircleDashed,
        CircleSlash,
        Server,
        Puzzle,
        Webhook,
        Monitor,
        GitCompare,
        CornerDownRight,
        Download,
        CircleArrowUp,
        Send,
        Bell,
        BellOff,
        BellRing,
        Volume2,
        Users,
        MessageCircleQuestionMark,
        ClipboardList,
        CircleAlert,
        GitMerge,
        Archive,
        X,
        CircleGauge
    ]
);

/// The design system's icon stroke, against Lucide's 2 at 24 units.
const STROKE: &[u8] = br#"stroke-width="1.5""#;
const LUCIDE_STROKE: &[u8] = br#"stroke-width="2""#;

/// `svg` with Lucide's stroke width swapped for [`STROKE`]. Icons drawn with
/// another stroke, or none, are left as they are.
fn thin(svg: Cow<'static, [u8]>) -> Cow<'static, [u8]> {
    let Some(at) = svg
        .windows(LUCIDE_STROKE.len())
        .position(|w| w == LUCIDE_STROKE)
    else {
        return svg;
    };
    let mut out = Vec::with_capacity(svg.len());
    out.extend_from_slice(&svg[..at]);
    out.extend_from_slice(STROKE);
    out.extend_from_slice(&svg[at + LUCIDE_STROKE.len()..]);
    Cow::Owned(out)
}

/// [`Assets`] with [`ExtraIcons`] added, every icon at a 1.5 stroke.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let bytes = match ExtraIcons.load(path)? {
            Some(bytes) => Some(bytes),
            None => Assets.load(path)?,
        };
        Ok(bytes.map(|b| if path.ends_with(".svg") { thin(b) } else { b }))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_loads_at_the_thin_stroke() {
        for path in ["icons/git-pull-request.svg", "icons/check.svg"] {
            let svg = AppAssets.load(path).unwrap().expect(path);
            let svg = String::from_utf8(svg.into_owned()).unwrap();
            assert!(svg.contains(r#"stroke-width="1.5""#), "{path}: {svg}");
            assert!(!svg.contains(r#"stroke-width="2""#), "{path}");
        }
    }
}
