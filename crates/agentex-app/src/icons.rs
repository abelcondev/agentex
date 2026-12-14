//! The app's icons: the component bundle plus the Lucide icons ZCode's
//! layout uses that the bundle leaves out.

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
        Archive
    ]
);

/// [`Assets`] with [`ExtraIcons`] added.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
