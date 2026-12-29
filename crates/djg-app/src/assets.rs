//! 图标来源：组件库自带的一批，加上本应用另外用到的 Lucide 图标。
//!
//! 只有这里列出的图标会被编进程序。界面里用到的每个 `IconName::X`，
//! 要么在这个列表里，要么在库自带的那一批里，否则渲染出来是空白。

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

icon_assets!(
    AppIcons,
    [
        Archive,
        ArchiveRestore,
        ArrowUp,
        AtSign,
        Bookmark,
        Box,
        Brain,
        ChevronsDownUp,
        Circle,
        CircleDot,
        CircleStop,
        Clock,
        CloudDownload,
        Coins,
        Columns2,
        CornerDownLeft,
        Crosshair,
        Database,
        Download,
        FileCode,
        FileDiff,
        FileImage,
        FilePen,
        FilePlus,
        FileSearch,
        FolderMinus,
        FolderPlus,
        FolderSearch,
        FolderTree,
        Gauge,
        GitBranch,
        GitCommitHorizontal,
        GitCompare,
        GitFork,
        Hammer,
        KeyRound,
        Layers,
        ListChecks,
        ListPlus,
        ListTodo,
        Lock,
        LockOpen,
        MessageSquare,
        MessageSquareDot,
        MessageSquarePlus,
        Monitor,
        MousePointerClick,
        OctagonX,
        Package,
        Pencil,
        Pin,
        PinOff,
        Plug,
        RotateCcw,
        Rows2,
        Send,
        Server,
        ShieldAlert,
        ShieldCheck,
        ShieldQuestionMark,
        SlidersHorizontal,
        Sparkles,
        SquareCheck,
        SquarePen,
        Timer,
        Trash,
        Upload,
        TextWrap,
        Wrench,
        X,
        Zap,
    ]
);

/// 应用的全部图标：先找自己加的，再找库自带的。
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        // 「关于」页的大图标（由 scripts/gen-icons.sh 从 assets/icons/icon.svg 生成）
        if path == "brand/icon.png" {
            return Ok(Some(Cow::Borrowed(include_bytes!("../../../assets/icons/icon-256.png"))));
        }
        if let Some(bytes) = AppIcons.load(path)? {
            return Ok(Some(bytes));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = AppIcons.list(path)?;
        all.extend(Assets.list(path)?);
        Ok(all)
    }
}
