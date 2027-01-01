//! The app's icons: Lucide (ISC licence, see gpui-kit-assets' LICENSE-LUCIDE),
//! the component bundle plus the ones it leaves out. Every icon, the
//! component library's own included, is drawn at the design system's stroke
//! of 1.5 instead of Lucide's 2: [`AppAssets`] rewrites the stroke as it
//! loads each SVG, so the whole set stays one family. Only the permission
//! modes' icons go lighter ([`MODE_ICONS`]).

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
        FolderMinus,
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
        ArrowBigUp,
        Command,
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
        CircleGauge,
        RefreshCw,
        Maximize2,
        Minus,
        Plus,
        Scan,
        Mic,
        AudioLines,
        Pause,
        Play,
        Minimize2
    ]
);

/// The design system's icon stroke, against Lucide's 2 at 24 units.
const STROKE: &[u8] = br#"stroke-width="1.5""#;
const LUCIDE_STROKE: &[u8] = br#"stroke-width="2""#;

/// The permission modes' icons (`composer::mode_info`): solid outlines that
/// look heavier than the rest at the same stroke, so theirs is lighter.
const MODE_ICONS: [&str; 4] = [
    "icons/lightbulb.svg",
    "icons/hand.svg",
    "icons/shield-check.svg",
    "icons/shield.svg",
];
const MODE_STROKE: &[u8] = br#"stroke-width="1.25""#;

/// The stroke the icon at `path` is drawn with.
fn stroke(path: &str) -> &'static [u8] {
    if MODE_ICONS.contains(&path) {
        MODE_STROKE
    } else {
        STROKE
    }
}

/// `svg` with Lucide's stroke width swapped for `stroke`. Icons drawn with
/// another stroke, or none, are left as they are.
fn thin(svg: Cow<'static, [u8]>, stroke: &[u8]) -> Cow<'static, [u8]> {
    let Some(at) = svg
        .windows(LUCIDE_STROKE.len())
        .position(|w| w == LUCIDE_STROKE)
    else {
        return svg;
    };
    let mut out = Vec::with_capacity(svg.len());
    out.extend_from_slice(&svg[..at]);
    out.extend_from_slice(stroke);
    out.extend_from_slice(&svg[at + LUCIDE_STROKE.len()..]);
    Cow::Owned(out)
}

/// [`Assets`] with [`ExtraIcons`] added, every icon at its [`stroke`].
pub struct AppAssets;

/// GPUI's SVG renderer knows the system's fonts plus these two files, which it
/// asks the app for by name. Handing it Geist lets the text of an SVG, a
/// diagram's labels, use the app's font.
const SVG_FONTS: [(&str, &[u8]); 2] = [
    (
        "fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf",
        include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    ),
    (
        "fonts/lilex/Lilex-Regular.ttf",
        include_bytes!("../assets/fonts/Geist-SemiBold.ttf"),
    ),
];

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let logo: Option<&'static [u8]> = match path {
            "providers/codex.svg" => Some(include_bytes!("../assets/providers/codex.svg")),
            "providers/claude.svg" => Some(include_bytes!("../assets/providers/claude.svg")),
            "providers/antigravity.svg" => {
                Some(include_bytes!("../assets/providers/antigravity.svg"))
            }
            _ => None,
        };
        if let Some(bytes) = logo {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some((_, font)) = SVG_FONTS.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(font)));
        }
        let bytes = match ExtraIcons.load(path)? {
            Some(bytes) => Some(bytes),
            None => Assets.load(path)?,
        };
        Ok(bytes.map(|b| {
            if path.ends_with(".svg") {
                thin(b, stroke(path))
            } else {
                b
            }
        }))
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

    /// An icon that isn't bundled compiles and then draws nothing.
    #[test]
    fn every_icon_the_app_names_is_bundled() {
        let plain = |name: &str| name.replace('-', "").to_lowercase();
        let bundled: std::collections::HashSet<String> = AppAssets
            .list("icons/")
            .unwrap()
            .iter()
            .filter_map(|path| path.strip_prefix("icons/")?.strip_suffix(".svg").map(plain))
            .collect();
        let mut folders = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        let mut named = 0;
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                for rest in source.split("Lucide::").skip(1) {
                    let name = rest.split(|c: char| !c.is_alphanumeric()).next().unwrap();
                    if name.starts_with(char::is_uppercase) {
                        named += 1;
                        assert!(bundled.contains(&plain(name)), "{name} in {path:?}");
                    }
                }
            }
        }
        assert!(named > 100, "only {named} icons found");
    }

    #[test]
    fn provider_assets_render_as_svg() {
        let renderer = gpui_kit::SvgRenderer::new(std::sync::Arc::new(AppAssets));
        for path in [
            "providers/claude.svg",
            "providers/codex.svg",
            "providers/antigravity.svg",
        ] {
            let bytes = AppAssets.load(path).unwrap().expect(path);
            renderer.render_single_frame(&bytes, 0.25).unwrap();
        }
    }
}
