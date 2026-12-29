use std::{
    path::{Path, PathBuf},
    ptr::null,
    sync::OnceLock,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, POINT},
        System::{
            DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW},
            Ole::CF_HDROP,
        },
        UI::WindowsAndMessaging::*,
    },
};

// The discriminants also identify bits in the saved menu preferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Command {
    Open = 0,
    OpenInNewTab = 1,
    Reveal = 2,
    Cut = 3,
    Copy = 4,
    Paste = 5,
    CopyPath = 6,
    Rename = 7,
    Delete = 8,
    Properties = 9,
    Refresh = 10,
    System = 11,
    OpenOther = 12,
    ToggleFavorite = 13,
    OpenWith = 14,
    NewFolder = 15,
    NewFile = 16,
    OpenTerminal = 17,
    CopyName = 18,
}

pub const CUSTOMIZABLE: &[Command] = &[
    Command::Open,
    Command::OpenInNewTab,
    Command::OpenWith,
    Command::OpenOther,
    Command::Reveal,
    Command::ToggleFavorite,
    Command::Cut,
    Command::Copy,
    Command::Paste,
    Command::CopyPath,
    Command::CopyName,
    Command::NewFolder,
    Command::NewFile,
    Command::Rename,
    Command::Delete,
    Command::OpenTerminal,
    Command::Refresh,
    Command::Properties,
];

const OPEN_WITH_OTHER: usize = 199;
const OPEN_WITH_FIRST: usize = 200;

#[derive(Clone, Copy)]
pub struct Context {
    pub count: usize,
    pub single_folder: bool,
    pub single_archive: bool,
    pub can_reveal: bool,
    pub has_directory: bool,
    pub can_create: bool,
    pub favorite: bool,
    pub targets: [PanePosition; 2],
    pub all_folders: bool,
    pub all_files: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanePosition {
    Left,
    Middle,
    Right,
}

impl PanePosition {
    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "左栏",
            Self::Middle => "中栏",
            Self::Right => "右栏",
        }
    }
    pub fn command_id(self) -> usize {
        101 + self as usize
    }
}

pub enum Choice {
    Command(Command),
    OpenIn(PanePosition),
    OpenWith(Option<crate::open_with::App>),
    Extension(Result<crate::shell::InvokeCall, String>),
}

impl Command {
    pub fn bit(self) -> u32 {
        1 << self as u8
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "打开",
            Self::OpenInNewTab => "在后台新标签页中打开",
            Self::OpenWith => "打开方式",
            Self::OpenOther => "在其他栏打开",
            Self::ToggleFavorite => "添加到喜欢列表",
            Self::Reveal => "打开所在文件夹",
            Self::Cut => "剪切",
            Self::Copy => "复制",
            Self::Paste => "粘贴",
            Self::CopyPath => "复制完整路径",
            Self::CopyName => "复制名称",
            Self::NewFolder => "新建文件夹",
            Self::NewFile => "新建文件",
            Self::OpenTerminal => "在此打开终端",
            Self::Rename => "重命名",
            Self::Delete => "删除",
            Self::Properties => "属性",
            Self::Refresh => "刷新",
            Self::System => "更多系统操作…",
        }
    }

    fn shortcut(self, context: Context) -> &'static str {
        match self {
            Self::Cut => "\tCtrl+X",
            Self::Copy => "\tCtrl+C",
            Self::Paste if context.count == 0 => "\tCtrl+V",
            Self::NewFolder => "\tCtrl+Shift+N",
            Self::Rename => "\tF2",
            Self::Delete => "\tDelete",
            Self::Properties if context.count != 0 => "\tAlt+Enter",
            Self::Reveal if context.count == 1 => "\tCtrl+Enter",
            Self::Refresh => "\tF5",
            _ => "",
        }
    }

    fn applies(self, context: Context) -> bool {
        match self {
            Self::Open | Self::Rename => context.count == 1,
            Self::OpenWith => context.count == 1 && context.all_files,
            Self::OpenInNewTab | Self::OpenOther => context.single_folder || context.single_archive,
            Self::ToggleFavorite => context.single_folder,
            Self::Reveal => context.can_reveal,
            Self::Cut | Self::Copy | Self::Delete => context.count > 0,
            Self::CopyName => context.count > 0,
            Self::NewFolder | Self::NewFile | Self::OpenTerminal => {
                context.count == 0 && context.can_create
            }
            Self::Paste => context.single_folder || context.count == 0 && context.has_directory,
            Self::CopyPath | Self::Properties | Self::System => {
                context.count > 0 || context.has_directory
            }
            Self::Refresh => context.count == 0,
        }
    }

    fn group(self) -> u8 {
        match self {
            Self::Open
            | Self::OpenInNewTab
            | Self::OpenWith
            | Self::OpenOther
            | Self::Reveal
            | Self::ToggleFavorite => 0,
            Self::Cut | Self::Copy | Self::Paste | Self::CopyPath | Self::CopyName => 1,
            Self::NewFolder | Self::NewFile | Self::Rename | Self::Delete => 2,
            Self::OpenTerminal | Self::Refresh | Self::Properties => 3,
            Self::System => 4,
        }
    }
}

fn commands(context: Context, hidden: u32) -> impl Iterator<Item = Command> {
    CUSTOMIZABLE
        .iter()
        .copied()
        .filter(move |cmd| hidden & cmd.bit() == 0)
        .chain(std::iter::once(Command::System))
        .filter(move |cmd| cmd.applies(context))
}

unsafe fn can_paste_files() -> bool {
    // Check advertised formats only. OLE may render the clipboard lazily in a different process.
    static FORMATS: OnceLock<[u32; 4]> = OnceLock::new();
    FORMATS
        .get_or_init(|| {
            [
                CF_HDROP.into(),
                RegisterClipboardFormatW(w!("Shell IDList Array")),
                RegisterClipboardFormatW(w!("FileGroupDescriptorW")),
                RegisterClipboardFormatW(w!("FileGroupDescriptor")),
            ]
        })
        .iter()
        .any(|&format| format != 0 && IsClipboardFormatAvailable(format) != 0)
}

struct Popup<'a> {
    handle: HMENU,
    extensions: Vec<crate::shell::cascade::Child<'a>>,
}
impl Drop for Popup<'_> {
    fn drop(&mut self) {
        unsafe { DestroyMenu(self.handle) };
    }
}

unsafe fn build<'a>(
    context: Context,
    hidden: u32,
    extensions: &[&'a crate::extensions::Extension],
    apps: &[crate::open_with::App],
) -> Option<Popup<'a>> {
    let mut choices = commands(context, hidden).peekable();
    choices.peek()?;
    let handle = CreatePopupMenu();
    if handle.is_null() {
        return None;
    }
    let mut popup = Popup {
        handle,
        extensions: Vec::new(),
    };
    let mut last_group = None;
    for cmd in choices {
        let group = cmd.group();
        if last_group.is_some_and(|previous| previous != group) {
            AppendMenuW(handle, MF_SEPARATOR, 0, null());
        }
        last_group = Some(group);
        if cmd == Command::OpenOther {
            for pos in context.targets {
                let label = crate::app::wide(&format!("在{}打开", pos.label()));
                AppendMenuW(handle, MF_STRING, pos.command_id(), label.as_ptr());
            }
            continue;
        }
        if cmd == Command::OpenWith {
            let submenu = CreatePopupMenu();
            if submenu.is_null() {
                continue;
            }
            for (index, app) in apps.iter().enumerate() {
                let label = crate::app::wide(&app.name.replace('&', "&&"));
                AppendMenuW(submenu, MF_STRING, OPEN_WITH_FIRST + index, label.as_ptr());
            }
            if !apps.is_empty() {
                AppendMenuW(submenu, MF_SEPARATOR, 0, null());
            }
            AppendMenuW(submenu, MF_STRING, OPEN_WITH_OTHER, w!("选择其他应用…"));
            let title = crate::app::wide(Command::OpenWith.label());
            if AppendMenuW(handle, MF_POPUP, submenu as usize, title.as_ptr()) == 0 {
                DestroyMenu(submenu);
            }
            continue;
        }
        if cmd == Command::System {
            for &ext in extensions {
                let label = crate::app::wide(&ext.name.replace('&', "&&"));
                let menu = CreatePopupMenu();
                if menu.is_null() {
                    continue;
                }
                AppendMenuW(menu, MF_GRAYED, 0, w!("正在加载…"));
                if AppendMenuW(handle, MF_POPUP, menu as usize, label.as_ptr()) == 0 {
                    DestroyMenu(menu);
                    continue;
                }
                popup
                    .extensions
                    .push((windows::Win32::UI::WindowsAndMessaging::HMENU(menu), ext));
            }
        }
        let title = match cmd {
            Command::ToggleFavorite if context.favorite => "从喜欢列表移除".into(),
            _ => format!("{}{}", cmd.label(), cmd.shortcut(context)),
        };
        let label = crate::app::wide(&title);
        let flags = if cmd == Command::Paste && !can_paste_files() {
            MF_GRAYED
        } else {
            MF_STRING
        };
        if AppendMenuW(handle, flags, cmd as usize + 1, label.as_ptr()) == 0 {
            return None;
        }
    }
    Some(popup)
}

pub unsafe fn show(
    hwnd: HWND,
    at: POINT,
    context: Context,
    hidden: u32,
    enabled: &[String],
    directory: Option<&Path>,
    paths: &[PathBuf],
) -> Option<Choice> {
    let extensions: Vec<_> = crate::extensions::installed()
        .iter()
        .filter(|ext| ext.applies(context) && enabled.contains(&ext.id))
        .collect();
    let apps = if context.count == 1
        && context.all_files
        && hidden & Command::OpenWith.bit() == 0
    {
        paths
            .first()
            .map(|path| crate::open_with::apps_for(path))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let menu = build(context, hidden, &extensions, &apps)?;
    use windows::Win32::{Foundation, UI::WindowsAndMessaging as Wm};
    let chosen = match crate::shell::cascade::track(
        Foundation::HWND(hwnd),
        Wm::HMENU(menu.handle),
        Foundation::POINT { x: at.x, y: at.y },
        directory,
        paths,
        &menu.extensions,
    ) {
        crate::shell::cascade::Pick::Locus(id) => id,
        crate::shell::cascade::Pick::Extension(outcome) => return Some(Choice::Extension(outcome)),
    };
    if chosen as usize == OPEN_WITH_OTHER {
        return Some(Choice::OpenWith(None));
    }
    if let Some(app) = (chosen as usize)
        .checked_sub(OPEN_WITH_FIRST)
        .and_then(|index| apps.get(index))
    {
        return Some(Choice::OpenWith(Some(app.clone())));
    }
    if let Some(pos) = context
        .targets
        .into_iter()
        .find(|p| p.command_id() == chosen as usize)
    {
        return Some(Choice::OpenIn(pos));
    }
    commands(context, hidden)
        .find(|&cmd| cmd as u32 + 1 == chosen)
        .map(Choice::Command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_follow_selection_search_scope_and_saved_visibility() {
        let file = Context {
            count: 1,
            single_folder: false,
            single_archive: false,
            can_reveal: true,
            has_directory: false,
            can_create: false,
            favorite: false,
            targets: [PanePosition::Middle, PanePosition::Right],
            all_folders: false,
            all_files: true,
        };
        let choices = |scope, hidden| commands(scope, hidden).collect::<Vec<_>>();
        assert!(choices(file, 0).contains(&Command::Reveal));
        assert!(choices(file, 0).contains(&Command::OpenWith));
        assert!(!choices(file, 0).contains(&Command::Paste));
        assert!(!choices(file, 0).contains(&Command::OpenOther));
        assert!(!choices(file, 0).contains(&Command::ToggleFavorite));
        let folder = Context {
            single_folder: true,
            all_files: false,
            all_folders: true,
            ..file
        };
        assert!(!choices(folder, 0).contains(&Command::OpenWith));
        assert!(choices(folder, 0).contains(&Command::OpenInNewTab));
        assert!(choices(folder, 0).contains(&Command::OpenOther));
        assert!(choices(folder, 0).contains(&Command::ToggleFavorite));
        assert!(choices(folder, 0).contains(&Command::Paste));
        let multiple = Context { count: 2, ..file };
        assert!(!choices(multiple, 0).contains(&Command::Rename));
        assert!(choices(multiple, 0).contains(&Command::Copy));
        assert!(!choices(multiple, Command::Delete.bit()).contains(&Command::Delete));
        assert_eq!(choices(multiple, u32::MAX), [Command::System]);
        let empty_search = Context {
            count: 0,
            can_reveal: false,
            ..file
        };
        assert_eq!(choices(empty_search, 0), [Command::Refresh]);
        assert!(choices(
            Context {
                has_directory: true,
                ..empty_search
            },
            0
        )
        .contains(&Command::Paste));
    }

    #[test]
    fn creation_terminal_and_copy_name_follow_context() {
        let base = Context {
            count: 0,
            single_folder: false,
            single_archive: false,
            can_reveal: false,
            has_directory: true,
            can_create: true,
            favorite: false,
            targets: [PanePosition::Left, PanePosition::Right],
            all_folders: false,
            all_files: false,
        };
        let choices = |scope, hidden| commands(scope, hidden).collect::<Vec<_>>();
        let folder = choices(base, 0);
        assert!(folder.contains(&Command::NewFolder));
        assert!(folder.contains(&Command::NewFile));
        assert!(folder.contains(&Command::OpenTerminal));
        assert!(!folder.contains(&Command::CopyName));
        let archive = Context { can_create: false, ..base };
        assert!(!choices(archive, 0).contains(&Command::NewFolder));
        assert!(!choices(archive, 0).contains(&Command::OpenTerminal));
        let selected = Context { count: 2, ..base };
        assert!(choices(selected, 0).contains(&Command::CopyName));
        assert!(!choices(selected, 0).contains(&Command::NewFolder));
        assert!(!choices(base, Command::NewFolder.bit()).contains(&Command::NewFolder));
        assert!(choices(base, Command::NewFolder.bit()).contains(&Command::NewFile));
    }
}
