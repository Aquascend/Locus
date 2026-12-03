use crate::{file_menu::CUSTOMIZABLE, list, model::{ModifiedAge, SortKey}};
use std::{
    cell::Cell,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{LibraryLoader::GetModuleHandleW, Registry::*},
        UI::{
            Controls::*,
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{GetFocus, SetFocus},
            WindowsAndMessaging::*,
        },
    },
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub theme: ThemeMode,
    pub toolbar_at_bottom: bool,
    pub page_size: usize,
    pub list_end_space: bool,
    pub search_subfolders: bool,
    pub sidebar_visible: bool,
    pub highlight_recent_rows: bool,
    pub relative_recency: bool,
    pub default_sort: SortKey,
    pub default_sort_desc: bool,
    pub hidden_menu_commands: u32,
    pub menu_extensions: Vec<String>,
    pub show_modified: bool,
    pub show_size: bool,
    pub show_kind: bool,
    pub show_parent: bool,
    pub show_extension: bool,
    pub show_created: bool,
    pub show_accessed: bool,
    pub show_attributes: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::System,
            toolbar_at_bottom: true,
            page_size: 100,
            list_end_space: true,
            search_subfolders: true,
            sidebar_visible: false,
            highlight_recent_rows: true,
            relative_recency: false,
            default_sort: SortKey::Modified,
            default_sort_desc: true,
            hidden_menu_commands: 0,
            menu_extensions: vec![crate::extensions::SEVEN_ZIP.into()],
            show_modified: true,
            show_size: true,
            show_kind: true,
            show_parent: true,
            show_extension: false,
            show_created: false,
            show_accessed: false,
            show_attributes: false,
        }
    }
}

const KEY: *const u16 = w!("Software\\Locus");
const VALUE: *const u16 = w!("Preferences");
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

impl Settings {
    pub fn tab_sort(&self) -> (SortKey, bool) {
        (self.default_sort, self.default_sort_desc)
    }

    // A settings dialog can stay open while a second Locus window saves changes.
    pub fn merge_edits(mut self, original: &Self, edited: Self) -> Self {
        if edited.tab_sort() != original.tab_sort() {
            (self.default_sort, self.default_sort_desc) = edited.tab_sort();
        }
        let highlight = (edited.highlight_recent_rows, edited.relative_recency);
        if highlight != (original.highlight_recent_rows, original.relative_recency) {
            (self.highlight_recent_rows, self.relative_recency) = highlight;
        }
        macro_rules! apply_changed {
            ($($field:ident),+) => {
                $(if edited.$field != original.$field { self.$field = edited.$field; })+
            };
        }
        apply_changed!(
            theme, toolbar_at_bottom, page_size, list_end_space, search_subfolders,
            sidebar_visible, hidden_menu_commands, menu_extensions,
            show_modified, show_size, show_kind, show_parent, show_extension,
            show_created, show_accessed, show_attributes
        );
        self
    }

    pub fn load() -> Self {
        let mut buffer = vec![0u16; 1024];
        loop {
            let mut bytes = size_of_val(buffer.as_slice()) as u32;
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    KEY,
                    VALUE,
                    RRF_RT_REG_SZ,
                    null_mut(),
                    buffer.as_mut_ptr().cast(),
                    &mut bytes,
                )
            };
            match status {
                ERROR_SUCCESS => break,
                ERROR_MORE_DATA => {
                    buffer.resize((bytes as usize).div_ceil(2).max(buffer.len() + 1), 0)
                }
                _ => return Self::default(),
            }
        }
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        Self::decode(&String::from_utf16_lossy(&buffer[..len]))
    }

    pub fn save(&self) -> Result<(), String> {
        let value = wide(&self.encode());
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                KEY,
                VALUE,
                REG_SZ,
                value.as_ptr().cast(),
                size_of_val(value.as_slice()) as u32,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!(
                "无法保存 Locus 设置（{}）",
                std::io::Error::from_raw_os_error(status as i32)
            ))
        }
    }

    pub fn is_dark(&self) -> bool {
        self.theme.is_dark()
    }

    fn encode(&self) -> String {
        let mode = match self.theme {
            ThemeMode::System => "system",
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        };
        let existing = format!("theme={mode}\ntoolbar_at_bottom={}\npage_size={}\nsidebar={}\ncolor_recent={}\nmodified={}\nsize={}\nkind={}\nparent={}\nsearch_subfolders={}\nmenu_hidden={}\nlist_end_space={}\nmenu_extensions={}",
            self.toolbar_at_bottom, self.page_size, self.sidebar_visible, self.highlight_recent_rows, self.show_modified,
            self.show_size, self.show_kind, self.show_parent, self.search_subfolders, self.hidden_menu_commands, self.list_end_space, self.menu_extensions.join(","));
        format!("{existing}\nrelative_recency={}\ndefault_sort={}\ndefault_sort_desc={}\nextension={}\ncreated={}\naccessed={}\nattributes={}",
            self.relative_recency, self.default_sort.preference_name(), self.default_sort_desc,
            self.show_extension, self.show_created, self.show_accessed, self.show_attributes)
    }

    fn decode(text: &str) -> Self {
        let mut prefs = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            match key {
                "theme" => {
                    prefs.theme = match value {
                        "dark" => ThemeMode::Dark,
                        "light" => ThemeMode::Light,
                        _ => ThemeMode::System,
                    }
                }
                "page_size" => {
                    if let Some(n) = page_size(value) {
                        prefs.page_size = n;
                    }
                }
                "default_sort" => {
                    if let Some(key) = SortKey::ALL.into_iter().find(|key| key.preference_name() == value) {
                        prefs.default_sort = key;
                    }
                }
                "menu_hidden" => {
                    if let Ok(bits) = value.parse() {
                        prefs.hidden_menu_commands = bits;
                    }
                }
                "menu_extensions" => {
                    prefs.menu_extensions = value
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(str::to_ascii_uppercase)
                        .collect();
                }
                name => {
                    let setting = match name {
                        "toolbar_at_bottom" => &mut prefs.toolbar_at_bottom,
                        "sidebar" => &mut prefs.sidebar_visible,
                        "list_end_space" => &mut prefs.list_end_space,
                        "color_recent" => &mut prefs.highlight_recent_rows,
                        "relative_recency" => &mut prefs.relative_recency,
                        "default_sort_desc" => &mut prefs.default_sort_desc,
                        "modified" => &mut prefs.show_modified,
                        "size" => &mut prefs.show_size,
                        "kind" => &mut prefs.show_kind,
                        "parent" => &mut prefs.show_parent,
                        "extension" => &mut prefs.show_extension,
                        "created" => &mut prefs.show_created,
                        "accessed" => &mut prefs.show_accessed,
                        "attributes" => &mut prefs.show_attributes,
                        "search_subfolders" => &mut prefs.search_subfolders,
                        _ => continue,
                    };
                    if let Ok(b) = value.parse() {
                        *setting = b;
                    }
                }
            }
        }
        prefs
    }
}

fn page_size(value: &str) -> Option<usize> {
    value.parse().ok().filter(|n| (1..=500).contains(n))
}

impl ThemeMode {
    fn is_dark(self) -> bool {
        match self {
            Self::System => system_dark(),
            Self::Light => false,
            Self::Dark => true,
        }
    }
}

pub fn system_dark() -> bool {
    let mut light = 1u32;
    let mut bytes = size_of::<u32>() as u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut light as *mut u32).cast(),
            &mut bytes,
        ) == ERROR_SUCCESS
            && light == 0
    }
}

pub unsafe fn set_titlebar_dark(hwnd: HWND, dark: bool) {
    let dark = dark as i32;
    DwmSetWindowAttribute(
        hwnd,
        DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
        (&dark as *const i32).cast(),
        size_of::<i32>() as u32,
    );
}

const SETTINGS_DIALOG: usize = 200;
const APPEARANCE: i32 = 101;
const SHORTCUTS: i32 = 102;
const FILE_MENU: i32 = 103;
const LIST_SETTINGS: i32 = 104;
const THEME_SYSTEM: i32 = 111;
const THEME_LIGHT: i32 = 112;
const THEME_DARK: i32 = 113;
const SIDEBAR: i32 = 114;
const PAGE_SIZE: i32 = 117;
const MODIFIED: i32 = 120;
const SIZE: i32 = 121;
const KIND: i32 = 122;
const PARENT: i32 = 123;
const SEARCH_SUBFOLDERS: i32 = 124;
const TOOLBAR_BOTTOM: i32 = 145;
const TOOLBAR_TOP: i32 = 146;
const LIST_END_SPACE: i32 = 147;
const KEY_LIST: i32 = 132;
const MENU_LIST: i32 = 141;
const EXTENSIONS_HEADING: i32 = 152;
const EXTENSIONS_LIST: i32 = 153;
const EXTENSION: i32 = 160;
const CREATED: i32 = 161;
const ACCESSED: i32 = 162;
const ATTRIBUTES: i32 = 163;
const SORT_HEADING: i32 = 164;
const SORT_NOTE: i32 = 165;
const SORT_BY: i32 = 166;
const ASCENDING: i32 = 167;
const DESCENDING: i32 = 168;
const HIGHLIGHT_HEADING: i32 = 169;
const HIGHLIGHT_OFF: i32 = 170;
const HIGHLIGHT_TIME: i32 = 171;
const HIGHLIGHT_RANK: i32 = 172;
const HIGHLIGHT_NOTE: i32 = 173;
const SECTION_HEADINGS: &[i32] = &[110, 119, 143, 133, 140, EXTENSIONS_HEADING, SORT_HEADING, HIGHLIGHT_HEADING];
const APPEARANCE_CONTROLS: &[i32] = &[110, 118, THEME_SYSTEM, THEME_LIGHT, THEME_DARK, 144,
    TOOLBAR_BOTTOM, TOOLBAR_TOP, 143, SIDEBAR, SEARCH_SUBFOLDERS];
const LIST_CONTROLS: &[i32] = &[119, 129, MODIFIED, SIZE, KIND, PARENT, EXTENSION, CREATED, ACCESSED,
    ATTRIBUTES, 116, PAGE_SIZE, 128, LIST_END_SPACE, SORT_HEADING, SORT_NOTE, SORT_BY, ASCENDING, DESCENDING,
    HIGHLIGHT_HEADING, HIGHLIGHT_OFF, HIGHLIGHT_TIME, HIGHLIGHT_RANK, 125, 126, 127, HIGHLIGHT_NOTE];
const UPDATE_METRICS: u32 = WM_APP + 1;
const SHORTCUT_ROWS: &[(&str, &str)] = &[
    ("搜索当前目录", "Ctrl+F"),
    ("全局搜索 · 新标签页", "Ctrl+Shift+F"),
    ("编辑地址", "Ctrl+L"),
    ("展开或折叠侧边栏", "Ctrl+B"),
    ("打开设置", "Ctrl+,"),
    ("后退 / 前进", "Alt+← / Alt+→"),
    ("上级目录", "Alt+↑"),
    ("新建标签 / 关闭标签", "Ctrl+T / Ctrl+W"),
    ("下一个 / 上一个标签", "Ctrl+Tab / Ctrl+Shift+Tab"),
    ("上页 / 下页", "Ctrl+Page Up / Ctrl+Page Down"),
    ("切换窗格", "Tab / F6"),
    ("单栏 / 双栏 / 三栏", "Ctrl+1 / Ctrl+2 / Ctrl+3"),
    ("定位选中项", "Ctrl+Enter"),
    ("重命名 / 刷新", "F2 / F5"),
    ("撤回上一次移动或重命名", "Ctrl+Z"),
    ("剪切 / 复制 / 粘贴", "Ctrl+X / Ctrl+C / Ctrl+V"),
    ("全选", "Ctrl+A"),
    ("属性", "Alt+Enter"),
    ("打开右键菜单", "Shift+F10"),
];

struct Palette {
    paper: u32,
    surface: u32,
    rail: u32,
    ink: u32,
    muted: u32,
    line: u32,
    control_edge: u32,
    selection: u32,
    accent: u32,
}
impl Palette {
    const fn new(dark: bool) -> Self {
        let theme = crate::chrome::Palette::new(dark);
        Self {
            paper: theme.caption,
            surface: theme.surface,
            rail: theme.rail,
            ink: theme.ink,
            muted: theme.secondary,
            line: theme.muted_line,
            control_edge: theme.ghost,
            selection: theme.tint,
            accent: theme.accent,
        }
    }
}
const LIGHT: Palette = Palette::new(false);
const DARK: Palette = Palette::new(true);

struct Brushes {
    paper: HBRUSH,
    surface: HBRUSH,
}
impl Brushes {
    unsafe fn new(colors: &Palette) -> Self {
        Self {
            paper: CreateSolidBrush(colors.paper),
            surface: CreateSolidBrush(colors.surface),
        }
    }
}
impl Drop for Brushes {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.paper);
            DeleteObject(self.surface);
        }
    }
}

struct Dialog {
    original: Settings,
    result: Cell<Option<Settings>>,
    page: Cell<i32>,
    dark: Cell<bool>,
    heading: Cell<HFONT>,
    light_brushes: Brushes,
    dark_brushes: Brushes,
}
impl Dialog {
    unsafe fn new(current: &Settings) -> Self {
        Self {
            original: current.clone(),
            result: Cell::new(None),
            page: Cell::new(APPEARANCE),
            dark: Cell::new(current.is_dark()),
            heading: Cell::new(null_mut()),
            light_brushes: Brushes::new(&LIGHT),
            dark_brushes: Brushes::new(&DARK),
        }
    }
    fn palette(&self) -> &Palette {
        if self.dark.get() {
            &DARK
        } else {
            &LIGHT
        }
    }
    fn brushes(&self) -> &Brushes {
        if self.dark.get() {
            &self.dark_brushes
        } else {
            &self.light_brushes
        }
    }
}
impl Drop for Dialog {
    fn drop(&mut self) {
        if !self.heading.get().is_null() {
            unsafe { DeleteObject(self.heading.get()) };
        }
    }
}

unsafe fn get_text(hwnd: HWND) -> String {
    let mut text = vec![0u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
    let len = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&text[..len])
}

unsafe fn checked(hwnd: HWND, id: i32) -> bool {
    IsDlgButtonChecked(hwnd, id) == BST_CHECKED
}
unsafe fn theme_choice(hwnd: HWND) -> ThemeMode {
    if checked(hwnd, THEME_DARK) {
        ThemeMode::Dark
    } else if checked(hwnd, THEME_LIGHT) {
        ThemeMode::Light
    } else {
        ThemeMode::System
    }
}

unsafe fn redraw(hwnd: HWND) {
    RedrawWindow(
        hwnd,
        null(),
        null_mut(),
        RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
    );
}

unsafe fn apply_theme(hwnd: HWND, dialog: &Dialog) {
    let dark = theme_choice(hwnd).is_dark();
    dialog.dark.set(dark);
    set_titlebar_dark(hwnd, dark);
    for id in [PAGE_SIZE, KEY_LIST, MENU_LIST, EXTENSIONS_LIST, SORT_BY] {
        SetWindowTheme(
            GetDlgItem(hwnd, id),
            if dark && id == SORT_BY {
                w!("DarkMode_CFD")
            } else if dark {
                w!("DarkMode_Explorer")
            } else {
                w!("Explorer")
            },
            null(),
        );
    }
    let colors = dialog.palette();
    for id in [MENU_LIST, EXTENSIONS_LIST] {
        let menu = GetDlgItem(hwnd, id);
        SendMessageW(menu, LVM_SETBKCOLOR, 0, colors.surface as _);
        SendMessageW(menu, LVM_SETTEXTBKCOLOR, 0, colors.surface as _);
        SendMessageW(menu, LVM_SETTEXTCOLOR, 0, colors.ink as _);
    }
    redraw(hwnd);
}

unsafe fn change_page(hwnd: HWND, dialog: &Dialog, page: i32) {
    dialog.page.set(page);
    CheckRadioButton(hwnd, APPEARANCE, LIST_SETTINGS, page);
    for (tab, controls) in [
        (APPEARANCE, APPEARANCE_CONTROLS),
        (LIST_SETTINGS, LIST_CONTROLS),
        (SHORTCUTS, &[130, 131, KEY_LIST, 133][..]),
        (FILE_MENU, &[140, MENU_LIST, 142, EXTENSIONS_HEADING, EXTENSIONS_LIST][..]),
    ] {
        let show = if page == tab { SW_SHOWNA } else { SW_HIDE };
        for &id in controls {
            ShowWindow(GetDlgItem(hwnd, id), show);
        }
    }
    if page == LIST_SETTINGS {
        update_highlight_preview(hwnd);
    }
    redraw(hwnd);
}

unsafe fn update_highlight_preview(hwnd: HWND) {
    let ranked = checked(hwnd, HIGHLIGHT_RANK);
    let labels = if ranked {
        ["最新一批", "稍早", "较早"]
    } else {
        ["10 分钟内", "10–60 分钟", "1–24 小时"]
    };
    let note = if ranked {
        "按本目录内文件的修改时间排名，同一时间同色。搜索结果按经过时间显示。"
    } else {
        "越接近现在，行底色越明显。超过 24 小时后恢复普通底色。"
    };
    let show = if checked(hwnd, HIGHLIGHT_OFF) { SW_HIDE } else { SW_SHOWNA };
    for (id, label) in (125..=127).zip(labels).chain([(HIGHLIGHT_NOTE, note)]) {
        let control = GetDlgItem(hwnd, id);
        SetWindowTextW(control, wide(label).as_ptr());
        ShowWindow(control, show);
        InvalidateRect(control, null(), 1);
    }
}

unsafe fn sort_choice(hwnd: HWND) -> SortKey {
    let index = SendDlgItemMessageW(hwnd, SORT_BY, CB_GETCURSEL, 0, 0);
    SortKey::ALL.get(index as usize).copied().unwrap_or(SortKey::Name)
}

unsafe fn update_sort_direction(hwnd: HWND) {
    let (ascending, descending) = match sort_choice(hwnd) {
        SortKey::Modified | SortKey::Created | SortKey::Accessed => ("从旧到新", "从新到旧"),
        SortKey::Size => ("从小到大", "从大到小"),
        _ => ("升序", "降序"),
    };
    SetDlgItemTextW(hwnd, ASCENDING, wide(ascending).as_ptr());
    SetDlgItemTextW(hwnd, DESCENDING, wide(descending).as_ptr());
}

unsafe fn update_metrics(hwnd: HWND, dialog: &Dialog) {
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let body = SendDlgItemMessageW(hwnd, THEME_SYSTEM, WM_GETFONT, 0, 0) as HFONT;
    let mut font = LOGFONTW::default();
    if GetObjectW(
        body,
        size_of::<LOGFONTW>() as _,
        (&mut font as *mut LOGFONTW).cast(),
    ) != 0
    {
        font.lfHeight = (font.lfHeight * 5) / 4;
        font.lfWeight = FW_SEMIBOLD as i32;
        let heading = CreateFontIndirectW(&font);
        if !heading.is_null() {
            for &id in SECTION_HEADINGS {
                SendDlgItemMessageW(hwnd, id, WM_SETFONT, heading as _, 1);
            }
            let old = dialog.heading.replace(heading);
            if !old.is_null() {
                DeleteObject(old);
            }
        }
    }
    SendDlgItemMessageW(hwnd, KEY_LIST, LB_SETITEMHEIGHT, 0, (27 * dpi / 96) as _);
    let mut field = RECT { bottom: 11, ..Default::default() };
    MapDialogRect(hwnd, &mut field);
    for item in [-1isize, 0] {
        SendDlgItemMessageW(hwnd, SORT_BY, CB_SETITEMHEIGHT, item as _, field.bottom as _);
    }
    for id in [MENU_LIST, EXTENSIONS_LIST] {
        SendDlgItemMessageW(
            hwnd,
            id,
            LVM_SETCOLUMNWIDTH,
            0,
            LVSCW_AUTOSIZE_USEHEADER as _,
        );
    }
}

unsafe fn fill_checklist<'a>(menu: HWND, options: impl Iterator<Item = (&'a str, bool)>) {
    let styles = LVS_EX_CHECKBOXES | LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
    SendMessageW(menu, LVM_SETEXTENDEDLISTVIEWSTYLE, styles as _, styles as _);
    let column = LVCOLUMNW {
        mask: LVCF_WIDTH,
        ..Default::default()
    };
    SendMessageW(menu, LVM_INSERTCOLUMNW, 0, &column as *const _ as _);
    for (index, (name, checked)) in options.enumerate() {
        let mut label = wide(name);
        let item = LVITEMW {
            mask: LVIF_TEXT,
            iItem: index as _,
            pszText: label.as_mut_ptr(),
            ..Default::default()
        };
        SendMessageW(menu, LVM_INSERTITEMW, 0, &item as *const _ as _);
        let state = LVITEMW {
            stateMask: LVIS_STATEIMAGEMASK,
            state: (if checked { 2 } else { 1 }) << 12,
            ..Default::default()
        };
        SendMessageW(menu, LVM_SETITEMSTATE, index, &state as *const _ as _);
    }
}

unsafe fn fill_settings(hwnd: HWND, dialog: &Dialog) {
    let prefs = &dialog.original;
    let theme = match prefs.theme {
        ThemeMode::System => THEME_SYSTEM,
        ThemeMode::Light => THEME_LIGHT,
        ThemeMode::Dark => THEME_DARK,
    };
    CheckRadioButton(hwnd, THEME_SYSTEM, THEME_DARK, theme);
    CheckRadioButton(
        hwnd,
        TOOLBAR_BOTTOM,
        TOOLBAR_TOP,
        if prefs.toolbar_at_bottom {
            TOOLBAR_BOTTOM
        } else {
            TOOLBAR_TOP
        },
    );
    for (id, on) in [
        (SIDEBAR, prefs.sidebar_visible),
        (LIST_END_SPACE, prefs.list_end_space),
        (MODIFIED, prefs.show_modified),
        (SIZE, prefs.show_size),
        (KIND, prefs.show_kind),
        (PARENT, prefs.show_parent),
        (EXTENSION, prefs.show_extension),
        (CREATED, prefs.show_created),
        (ACCESSED, prefs.show_accessed),
        (ATTRIBUTES, prefs.show_attributes),
        (SEARCH_SUBFOLDERS, prefs.search_subfolders),
    ] {
        CheckDlgButton(hwnd, id, if on { BST_CHECKED } else { BST_UNCHECKED });
    }
    let highlight = if !prefs.highlight_recent_rows {
        HIGHLIGHT_OFF
    } else if prefs.relative_recency {
        HIGHLIGHT_RANK
    } else {
        HIGHLIGHT_TIME
    };
    CheckRadioButton(hwnd, HIGHLIGHT_OFF, HIGHLIGHT_RANK, highlight);
    for (index, &key) in SortKey::ALL.iter().enumerate() {
        SendDlgItemMessageW(hwnd, SORT_BY, CB_ADDSTRING, 0, wide(key.label()).as_ptr() as _);
        if key == prefs.default_sort {
            SendDlgItemMessageW(hwnd, SORT_BY, CB_SETCURSEL, index, 0);
        }
    }
    CheckRadioButton(hwnd, ASCENDING, DESCENDING, if prefs.default_sort_desc { DESCENDING } else { ASCENDING });
    update_sort_direction(hwnd);
    SetDlgItemInt(hwnd, PAGE_SIZE, prefs.page_size as u32, 0);
    SendDlgItemMessageW(hwnd, PAGE_SIZE, EM_SETLIMITTEXT, 4, 0);
    for (action, chord) in SHORTCUT_ROWS {
        SendDlgItemMessageW(
            hwnd,
            KEY_LIST,
            LB_ADDSTRING,
            0,
            wide(&format!("{action}    {chord}")).as_ptr() as _,
        );
    }
    fill_checklist(
        GetDlgItem(hwnd, MENU_LIST),
        CUSTOMIZABLE
            .iter()
            .map(|cmd| (cmd.label(), prefs.hidden_menu_commands & cmd.bit() == 0)),
    );
    fill_checklist(
        GetDlgItem(hwnd, EXTENSIONS_LIST),
        crate::extensions::installed()
            .iter()
            .map(|ext| (ext.name.as_str(), prefs.menu_extensions.contains(&ext.id))),
    );
    update_metrics(hwnd, dialog);
    change_page(hwnd, dialog, APPEARANCE);
    apply_theme(hwnd, dialog);
}

unsafe fn capture_settings(hwnd: HWND, dialog: &Dialog) -> Option<Settings> {
    let text = get_text(GetDlgItem(hwnd, PAGE_SIZE));
    let Some(page_size) = page_size(&text) else {
        change_page(hwnd, dialog, LIST_SETTINGS);
        MessageBoxW(
            hwnd,
            w!("每页显示条数须为 1 至 500 之间的整数。"),
            w!("Locus 设置"),
            MB_ICONINFORMATION | MB_OK,
        );
        SetFocus(GetDlgItem(hwnd, PAGE_SIZE));
        SendDlgItemMessageW(hwnd, PAGE_SIZE, EM_SETSEL, 0, -1);
        return None;
    };
    let menu = GetDlgItem(hwnd, MENU_LIST);
    let mut hidden = dialog.original.hidden_menu_commands;
    for (index, command) in CUSTOMIZABLE.iter().enumerate() {
        match SendMessageW(menu, LVM_GETITEMSTATE, index, LVIS_STATEIMAGEMASK as _) >> 12 {
            1 => hidden |= command.bit(),
            2 => hidden &= !command.bit(),
            _ => {}
        }
    }
    Some(Settings {
        menu_extensions: {
            let list = GetDlgItem(hwnd, EXTENSIONS_LIST);
            let mut enabled = dialog.original.menu_extensions.clone();
            for (index, ext) in crate::extensions::installed().iter().enumerate() {
                match SendMessageW(list, LVM_GETITEMSTATE, index, LVIS_STATEIMAGEMASK as _) >> 12 {
                    1 => enabled.retain(|id| id != &ext.id),
                    2 if !enabled.contains(&ext.id) => enabled.push(ext.id.clone()),
                    _ => {}
                }
            }
            enabled
        },
        theme: theme_choice(hwnd),
        toolbar_at_bottom: checked(hwnd, TOOLBAR_BOTTOM),
        page_size,
        search_subfolders: checked(hwnd, SEARCH_SUBFOLDERS),
        sidebar_visible: checked(hwnd, SIDEBAR),
        list_end_space: checked(hwnd, LIST_END_SPACE),
        highlight_recent_rows: !checked(hwnd, HIGHLIGHT_OFF),
        relative_recency: checked(hwnd, HIGHLIGHT_RANK)
            || (checked(hwnd, HIGHLIGHT_OFF) && dialog.original.relative_recency),
        hidden_menu_commands: hidden,
        show_modified: checked(hwnd, MODIFIED),
        show_size: checked(hwnd, SIZE),
        show_kind: checked(hwnd, KIND),
        show_parent: checked(hwnd, PARENT),
        show_extension: checked(hwnd, EXTENSION),
        show_created: checked(hwnd, CREATED),
        show_accessed: checked(hwnd, ACCESSED),
        show_attributes: checked(hwnd, ATTRIBUTES),
        default_sort: sort_choice(hwnd),
        default_sort_desc: checked(hwnd, DESCENDING),
    })
}

unsafe fn solid(dc: HDC, rect: &RECT, color: u32) {
    SetDCBrushColor(dc, color);
    FillRect(dc, rect, GetStockObject(DC_BRUSH));
}

unsafe fn control_rect(hwnd: HWND, id: i32) -> RECT {
    let mut rect = RECT::default();
    GetWindowRect(GetDlgItem(hwnd, id), &mut rect);
    MapWindowPoints(null_mut(), hwnd, (&mut rect as *mut RECT).cast(), 2);
    rect
}

unsafe fn paint_background(hwnd: HWND, dc: HDC, colors: &Palette) {
    let mut client = RECT::default();
    GetClientRect(hwnd, &mut client);
    solid(dc, &client, colors.paper);
    let nav = control_rect(hwnd, APPEARANCE);
    let footer = control_rect(hwnd, IDOK);
    let rail_end = nav.right + nav.left;
    let footer_top = footer.top - (client.bottom - footer.bottom);
    solid(
        dc,
        &RECT {
            right: rail_end,
            ..client
        },
        colors.rail,
    );
    solid(
        dc,
        &RECT {
            left: rail_end,
            right: rail_end + 1,
            ..client
        },
        colors.line,
    );
    let edit = GetDlgItem(hwnd, PAGE_SIZE);
    if GetWindowLongW(edit, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
        let mut edge = control_rect(hwnd, PAGE_SIZE);
        InflateRect(&mut edge, 1, 1);
        SetDCBrushColor(
            dc,
            if GetFocus() == edit {
                colors.accent
            } else {
                colors.control_edge
            },
        );
        FrameRect(dc, &edge, GetStockObject(DC_BRUSH));
    }
    solid(
        dc,
        &RECT {
            left: rail_end + 1,
            top: footer_top,
            bottom: footer_top + 1,
            ..client
        },
        colors.line,
    );
}

unsafe fn draw_button(hwnd: HWND, id: i32, draw: &NMCUSTOMDRAW, dialog: &Dialog) {
    let colors = dialog.palette();
    let dc = draw.hdc;
    let mut rect = draw.rc;
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let scale = |v: i32| (v * dpi + 48) / 96;
    let button = draw.hdr.hwndFrom;
    let state = SaveDC(dc);
    let font = SendMessageW(button, WM_GETFONT, 0, 0);
    if font != 0 {
        SelectObject(dc, font as _);
    }
    let navigation = matches!(id, APPEARANCE..=LIST_SETTINGS);
    solid(
        dc,
        &rect,
        if navigation {
            colors.rail
        } else {
            colors.paper
        },
    );
    SetBkMode(dc, TRANSPARENT as i32);
    let radio = matches!(id, THEME_SYSTEM..=THEME_DARK | TOOLBAR_BOTTOM..=TOOLBAR_TOP
        | ASCENDING..=DESCENDING | HIGHLIGHT_OFF..=HIGHLIGHT_RANK);
    let check = radio
        || matches!(
            id,
            SIDEBAR | LIST_END_SPACE | MODIFIED..=SEARCH_SUBFOLDERS | EXTENSION..=ATTRIBUTES
        );
    let hot = draw.uItemState & (CDIS_HOT | CDIS_SELECTED) != 0;
    let selected = id == IDOK || id == dialog.page.get();
    let ink = if id == IDOK {
        colors.paper
    } else if selected {
        colors.accent
    } else {
        colors.ink
    };
    SetTextColor(dc, ink);
    if check {
        let top = (rect.top + rect.bottom - scale(14)) / 2;
        let x = rect.left + scale(2);
        let size = scale(14);
        let active = checked(hwnd, id);
        SelectObject(dc, GetStockObject(DC_PEN));
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SetDCPenColor(
            dc,
            if active || hot {
                colors.accent
            } else {
                colors.control_edge
            },
        );
        SetDCBrushColor(
            dc,
            if active {
                colors.accent
            } else {
                colors.surface
            },
        );
        if radio {
            Ellipse(dc, x, top, x + size, top + size);
            if active {
                SetDCPenColor(dc, colors.surface);
                SetDCBrushColor(dc, colors.surface);
                let inset = scale(4);
                Ellipse(
                    dc,
                    x + inset,
                    top + inset,
                    x + size - inset,
                    top + size - inset,
                );
            }
        } else {
            RoundRect(dc, x, top, x + size, top + size, scale(4), scale(4));
            if active {
                SetDCPenColor(dc, colors.surface);
                MoveToEx(dc, x + scale(3), top + scale(7), null_mut());
                LineTo(dc, x + scale(6), top + scale(10));
                LineTo(dc, x + scale(11), top + scale(4));
            }
        }
        rect.left += scale(23);
    } else if navigation {
        if selected || hot {
            SelectObject(dc, GetStockObject(NULL_PEN));
            SelectObject(dc, GetStockObject(DC_BRUSH));
            SetDCBrushColor(dc, colors.selection);
            RoundRect(
                dc,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                scale(8),
                scale(8),
            );
        }
        if selected {
            let bar = RECT {
                left: rect.left + scale(2),
                right: rect.left + scale(5),
                top: rect.top + scale(7),
                bottom: rect.bottom - scale(7),
            };
            solid(dc, &bar, colors.accent);
        }
        rect.left += scale(15);
    } else {
        SelectObject(dc, GetStockObject(DC_PEN));
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SetDCPenColor(dc, if selected { colors.accent } else { colors.line });
        SetDCBrushColor(
            dc,
            if id == IDOK {
                colors.accent
            } else if hot {
                colors.selection
            } else {
                colors.surface
            },
        );
        RoundRect(
            dc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            scale(8),
            scale(8),
        );
    }
    let label = wide(&get_text(button));
    let align = if check || navigation {
        DT_LEFT
    } else {
        DT_CENTER
    };
    DrawTextW(
        dc,
        label.as_ptr(),
        -1,
        &mut rect,
        DT_SINGLELINE | DT_VCENTER | align | DT_NOPREFIX,
    );
    if draw.uItemState & CDIS_FOCUS != 0 {
        let mut focus = draw.rc;
        InflateRect(&mut focus, -scale(3), -scale(3));
        DrawFocusRect(dc, &focus);
    }
    RestoreDC(dc, state);
}

unsafe fn draw_shortcut(row: &DRAWITEMSTRUCT, dialog: &Dialog) {
    let Some(&(action, chord)) = SHORTCUT_ROWS.get(row.itemID as usize) else {
        return;
    };
    let colors = dialog.palette();
    let dc = row.hDC;
    let state = SaveDC(dc);
    solid(
        dc,
        &row.rcItem,
        if row.itemState & ODS_SELECTED != 0 {
            colors.selection
        } else {
            colors.surface
        },
    );
    SetTextColor(dc, colors.ink);
    SetBkMode(dc, TRANSPARENT as i32);
    let font = SendMessageW(row.hwndItem, WM_GETFONT, 0, 0);
    if font != 0 {
        SelectObject(dc, font as _);
    }
    let mut left = row.rcItem;
    let mut right = row.rcItem;
    let split = left.left + (left.right - left.left) * 53 / 100;
    left.left += 8;
    left.right = split - 5;
    right.left = split;
    right.right -= 5;
    let flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
    DrawTextW(dc, wide(action).as_ptr(), -1, &mut left, flags);
    DrawTextW(dc, wide(chord).as_ptr(), -1, &mut right, flags);
    if row.itemState & ODS_FOCUS != 0 {
        DrawFocusRect(dc, &row.rcItem);
    }
    RestoreDC(dc, state);
}

unsafe fn draw_sort_choice(row: &DRAWITEMSTRUCT, dialog: &Dialog) {
    let colors = dialog.palette();
    let dc = row.hDC;
    let saved = SaveDC(dc);
    let selected = row.itemState & ODS_SELECTED != 0;
    solid(dc, &row.rcItem, if selected { colors.selection } else { colors.surface });
    if let Some(key) = SortKey::ALL.get(row.itemID as usize) {
        let font = SendMessageW(row.hwndItem, WM_GETFONT, 0, 0);
        if font != 0 {
            SelectObject(dc, font as _);
        }
        SetTextColor(dc, colors.ink);
        SetBkMode(dc, TRANSPARENT as _);
        let mut rect = row.rcItem;
        rect.left += (5 * GetDpiForWindow(row.hwndItem).max(96) / 96) as i32;
        DrawTextW(dc, wide(key.label()).as_ptr(), -1, &mut rect, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
    }
    if row.itemState & ODS_FOCUS != 0 {
        DrawFocusRect(dc, &row.rcItem);
    }
    RestoreDC(dc, saved);
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    if msg == WM_INITDIALOG {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp);
        fill_settings(hwnd, &*(lp as *const Dialog));
        return 1;
    }
    let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Dialog;
    let Some(dialog) = pointer.as_ref() else {
        return 0;
    };
    match msg {
        WM_ERASEBKGND => {
            paint_background(hwnd, wp as HDC, dialog.palette());
            SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, 1);
            1
        }
        WM_DPICHANGED => {
            // Let the native dialog manager resize and re-font its controls first.
            PostMessageW(hwnd, UPDATE_METRICS, 0, 0);
            0
        }
        UPDATE_METRICS => {
            update_metrics(hwnd, dialog);
            redraw(hwnd);
            1
        }
        WM_COMMAND => {
            let id = (wp as u16) as i32;
            match id {
                APPEARANCE..=LIST_SETTINGS => change_page(hwnd, dialog, id),
                THEME_SYSTEM..=THEME_DARK => apply_theme(hwnd, dialog),
                PAGE_SIZE if matches!((wp >> 16) as u32, EN_SETFOCUS | EN_KILLFOCUS) => {
                    let mut edge = control_rect(hwnd, PAGE_SIZE);
                    InflateRect(&mut edge, 1, 1);
                    InvalidateRect(hwnd, &edge, 1);
                }
                HIGHLIGHT_OFF..=HIGHLIGHT_RANK => update_highlight_preview(hwnd),
                SORT_BY if (wp >> 16) as u32 == CBN_SELCHANGE => update_sort_direction(hwnd),
                IDOK => {
                    if let Some(settings) = capture_settings(hwnd, dialog) {
                        dialog.result.set(Some(settings));
                        EndDialog(hwnd, IDOK as isize);
                    }
                }
                IDCANCEL => {
                    EndDialog(hwnd, IDCANCEL as isize);
                }
                _ => return 0,
            }
            1
        }
        WM_CLOSE => {
            EndDialog(hwnd, IDCANCEL as isize);
            1
        }
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
            apply_theme(hwnd, dialog);
            1
        }
        WM_CTLCOLORDLG => dialog.brushes().paper as isize,
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORBTN => {
            let surface = msg == WM_CTLCOLOREDIT || msg == WM_CTLCOLORLISTBOX;
            let dc = wp as HDC;
            let colors = dialog.palette();
            let id = GetDlgCtrlID(lp as HWND);
            let age = match id {
                125 => Some(ModifiedAge::LastTenMinutes),
                126 => Some(ModifiedAge::LastHour),
                127 => Some(ModifiedAge::LastDay),
                _ => None,
            };
            if let Some(age) = age {
                let dark = dialog.dark.get();
                let bg = if checked(hwnd, HIGHLIGHT_OFF) {
                    list::background(dark)
                } else if checked(hwnd, HIGHLIGHT_RANK) {
                    list::relative_row_background([5, 3, 0][(id - 125) as usize], dark)
                } else {
                    list::recent_row_background(age, dark)
                };
                SetTextColor(dc, list::foreground(dark));
                SetBkColor(dc, bg);
                SetDCBrushColor(dc, bg);
                return GetStockObject(DC_BRUSH) as isize;
            }
            SetTextColor(
                dc,
                if matches!(id, 128..=131 | 142 | SORT_NOTE | HIGHLIGHT_NOTE) {
                    colors.muted
                } else {
                    colors.ink
                },
            );
            SetBkColor(
                dc,
                if surface {
                    colors.surface
                } else {
                    colors.paper
                },
            );
            if surface {
                dialog.brushes().surface as isize
            } else {
                dialog.brushes().paper as isize
            }
        }
        WM_NOTIFY => {
            let notification = &*(lp as *const NMHDR);
            if notification.code != NM_CUSTOMDRAW {
                return 0;
            }
            let draw = &*(lp as *const NMCUSTOMDRAW);
            let id = notification.idFrom as i32;
            if draw.dwDrawStage != CDDS_PREPAINT
                || !matches!(id, IDOK | IDCANCEL | APPEARANCE..=LIST_SETTINGS | THEME_SYSTEM..=SIDEBAR
                    | MODIFIED..=SEARCH_SUBFOLDERS | TOOLBAR_BOTTOM..=LIST_END_SPACE
                    | EXTENSION..=ATTRIBUTES | ASCENDING..=DESCENDING | HIGHLIGHT_OFF..=HIGHLIGHT_RANK)
            {
                return 0;
            }
            draw_button(hwnd, id, draw, dialog);
            SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, CDRF_SKIPDEFAULT as isize);
            1
        }
        WM_DRAWITEM if wp as i32 == KEY_LIST => {
            draw_shortcut(&*(lp as *const DRAWITEMSTRUCT), dialog);
            1
        }
        WM_DRAWITEM if wp as i32 == SORT_BY => {
            draw_sort_choice(&*(lp as *const DRAWITEMSTRUCT), dialog);
            1
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            0
        }
        _ => 0,
    }
}

pub unsafe fn show_settings(owner: HWND, current: &Settings) -> Option<Settings> {
    let dialog = Dialog::new(current);
    let result = DialogBoxParamW(
        GetModuleHandleW(null()),
        SETTINGS_DIALOG as _,
        owner,
        Some(dialog_proc),
        &dialog as *const Dialog as isize,
    );
    if result == -1 {
        let message = format!("无法打开设置窗口（{}）", std::io::Error::last_os_error());
        MessageBoxW(
            owner,
            wide(&message).as_ptr(),
            w!("Locus"),
            MB_ICONERROR | MB_OK,
        );
    }
    dialog.result.take()
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn assert_page_layout(hwnd: HWND) {
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client);
        let mut visible = Vec::new();
        for id in (APPEARANCE..=HIGHLIGHT_NOTE).chain([IDOK, IDCANCEL]) {
            let control = GetDlgItem(hwnd, id);
            if control.is_null() || GetWindowLongW(control, GWL_STYLE) as u32 & WS_VISIBLE == 0 {
                continue;
            }
            let rect = control_rect(hwnd, id);
            assert!(
                rect.left >= 0
                    && rect.top >= 0
                    && rect.right <= client.right
                    && rect.bottom <= client.bottom,
                "control {id} extends outside the client area"
            );
            for (other_id, other) in &visible {
                let mut intersection = RECT::default();
                assert_eq!(
                    IntersectRect(&mut intersection, &rect, other),
                    0,
                    "controls {id} and {other_id} overlap"
                );
            }
            visible.push((id, rect));
        }
    }

    #[test]
    fn menu_checkboxes_round_trip_and_preview_tracks_live_preferences() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let first = CUSTOMIZABLE[0];
            let original = Settings {
                theme: ThemeMode::Dark,
                hidden_menu_commands: first.bit(),
                ..Settings::default()
            };
            let dialog = Dialog::new(&original);
            let hwnd = CreateDialogParamW(
                GetModuleHandleW(null()),
                SETTINGS_DIALOG as _,
                null_mut(),
                Some(dialog_proc),
                &dialog as *const Dialog as isize,
            );
            assert!(!hwnd.is_null());
            let get = |id| GetDlgItem(hwnd, id);
            let visible = |id| GetWindowLongW(get(id), GWL_STYLE) as u32 & WS_VISIBLE != 0;
            for page in [APPEARANCE, LIST_SETTINGS, SHORTCUTS, FILE_MENU] {
                SendMessageW(hwnd, WM_COMMAND, page as _, get(page) as _);
                assert!(checked(hwnd, page));
                assert_page_layout(hwnd);
            }
            assert_eq!(
                GetNextDlgGroupItem(hwnd, get(APPEARANCE), 0),
                get(LIST_SETTINGS)
            );
            SendMessageW(hwnd, WM_COMMAND, FILE_MENU as _, get(FILE_MENU) as _);
            assert!(visible(MENU_LIST) && !visible(KEY_LIST) && !visible(HIGHLIGHT_RANK));
            assert_eq!(
                SendMessageW(get(MENU_LIST), LVM_GETITEMCOUNT, 0, 0) as usize,
                CUSTOMIZABLE.len()
            );
            assert_eq!(capture_settings(hwnd, &dialog).unwrap(), original);
            let check = LVITEMW {
                stateMask: LVIS_STATEIMAGEMASK,
                state: 2 << 12,
                ..Default::default()
            };
            SendMessageW(get(MENU_LIST), LVM_SETITEMSTATE, 0, &check as *const _ as _);
            assert_eq!(
                capture_settings(hwnd, &dialog)
                    .unwrap()
                    .hidden_menu_commands,
                0
            );
            SendMessageW(hwnd, WM_COMMAND, APPEARANCE as _, get(APPEARANCE) as _);
            assert!(!visible(HIGHLIGHT_RANK) && !visible(MENU_LIST));
            assert!(visible(TOOLBAR_TOP) && checked(hwnd, TOOLBAR_BOTTOM));
            SendMessageW(get(TOOLBAR_TOP), BM_CLICK, 0, 0);
            assert!(!capture_settings(hwnd, &dialog).unwrap().toolbar_at_bottom);
            assert!(checked(hwnd, THEME_DARK));
            SendMessageW(get(TOOLBAR_BOTTOM), BM_CLICK, 0, 0);
            assert!(capture_settings(hwnd, &dialog).unwrap().toolbar_at_bottom);
            SendMessageW(get(LIST_SETTINGS), BM_CLICK, 0, 0);
            assert!(visible(HIGHLIGHT_RANK) && !visible(TOOLBAR_BOTTOM));
            assert!(visible(LIST_END_SPACE) && checked(hwnd, LIST_END_SPACE));
            SendMessageW(get(LIST_END_SPACE), BM_CLICK, 0, 0);
            assert!(!capture_settings(hwnd, &dialog).unwrap().list_end_space);
            for id in [EXTENSION, CREATED, ACCESSED, ATTRIBUTES] {
                SendMessageW(get(id), BM_CLICK, 0, 0);
            }
            let columns = capture_settings(hwnd, &dialog).unwrap();
            assert!(columns.show_extension && columns.show_created && columns.show_accessed && columns.show_attributes);
            assert_eq!(SendMessageW(get(SORT_BY), CB_GETCOUNT, 0, 0) as usize, SortKey::ALL.len());
            let modified = SortKey::ALL.iter().position(|&key| key == SortKey::Modified).unwrap();
            SendMessageW(get(SORT_BY), CB_SETCURSEL, modified, 0);
            SendMessageW(hwnd, WM_COMMAND, SORT_BY as usize | ((CBN_SELCHANGE as usize) << 16), get(SORT_BY) as _);
            assert_eq!(get_text(get(DESCENDING)), "从新到旧");
            SendMessageW(get(DESCENDING), BM_CLICK, 0, 0);
            let sort = capture_settings(hwnd, &dialog).unwrap();
            assert_eq!(sort.default_sort, SortKey::Modified);
            assert!(sort.default_sort_desc);
            let dc = CreateCompatibleDC(null_mut());
            for dark in [true, false] {
                SendMessageW(get(APPEARANCE), BM_CLICK, 0, 0);
                SendMessageW(get(if dark { THEME_DARK } else { THEME_LIGHT }), BM_CLICK, 0, 0);
                SendMessageW(get(LIST_SETTINGS), BM_CLICK, 0, 0);
                for mode in [HIGHLIGHT_TIME, HIGHLIGHT_RANK, HIGHLIGHT_OFF] {
                    SendMessageW(get(mode), BM_CLICK, 0, 0);
                    let next = capture_settings(hwnd, &dialog).unwrap();
                    assert_eq!(next.relative_recency, mode == HIGHLIGHT_RANK);
                    assert_eq!(next.highlight_recent_rows, mode != HIGHLIGHT_OFF);
                    assert_eq!(visible(125), mode != HIGHLIGHT_OFF);
                    SendMessageW(hwnd, WM_CTLCOLORSTATIC, dc as _, get(125) as _);
                    let expected = match mode {
                        HIGHLIGHT_TIME => list::recent_row_background(ModifiedAge::LastTenMinutes, dark),
                        HIGHLIGHT_RANK => list::relative_row_background(5, dark),
                        _ => list::background(dark),
                    };
                    assert_eq!(GetBkColor(dc), expected);
                    assert_eq!(GetTextColor(dc), list::foreground(dark));
                    assert_page_layout(hwnd);
                }
            }
            DeleteDC(dc);
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn saved_preferences_round_trip_and_recover_independently_from_bad_entries() {
        let prefs = Settings {
            theme: ThemeMode::Dark,
            toolbar_at_bottom: false,
            page_size: 27,
            list_end_space: false,
            search_subfolders: false,
            sidebar_visible: false,
            highlight_recent_rows: false,
            relative_recency: true,
            default_sort: SortKey::Extension,
            default_sort_desc: false,
            hidden_menu_commands: 13,
            menu_extensions: vec![],
            show_modified: false,
            show_size: false,
            show_kind: false,
            show_parent: false,
            show_extension: true,
            show_created: true,
            show_accessed: true,
            show_attributes: true,
        };
        assert_eq!(Settings::decode(&prefs.encode()), prefs);
        for key in SortKey::ALL {
            let choice = Settings { default_sort: key, ..prefs.clone() };
            assert_eq!(Settings::decode(&choice.encode()).tab_sort(), (key, false));
        }
        let old_defaults = Settings::decode("default_sort=unknown\nrelative_recency=oops");
        assert_eq!(old_defaults.tab_sort(), (SortKey::Modified, true));
        assert!(!old_defaults.relative_recency);
        let another_window = Settings { default_sort: SortKey::Size, ..Settings::default() };
        let edited = Settings { show_created: true, ..Settings::default() };
        let merged = another_window.merge_edits(&Settings::default(), edited);
        assert!(merged.show_created);
        assert_eq!(merged.tab_sort(), (SortKey::Size, true));
        assert!(!Settings::decode("color_recent=false").highlight_recent_rows);
        assert_eq!(
            Settings::decode("menu_hidden=invalid").hidden_menu_commands,
            0
        );
        let old = Settings::decode("theme=light\npage_size=0\nsidebar=false\nsize=x\nfuture=v2");
        assert!(old.toolbar_at_bottom);
        assert_eq!(
            old,
            Settings {
                theme: ThemeMode::Light,
                sidebar_visible: false,
                ..Settings::default()
            }
        );
        assert_eq!(page_size("1"), Some(1));
        assert_eq!(page_size("500"), Some(500));
        assert_eq!(page_size("501"), None);
    }
}
