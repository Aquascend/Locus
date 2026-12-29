mod archive_actions;
mod file_drop;
mod file_drag;
#[cfg(test)]
mod archive_drag_tests;
#[cfg(test)]
mod archive_ui_tests;
mod floating;
mod session_state;
#[cfg(test)]
mod startup_tests;
#[cfg(test)]
mod undo_tests;
mod tabs;

use crate::{
    chrome::{self, Action, Fonts, Region},
    file_actions::{self, Renames},
    file_menu::PanePosition,
    list,
    loader::{self, Loader, Watch},
    model::{Entry, Location, RecencyScale, SortKey, Tab},
    session::{self, Preview, Session, StoredPreview},
    settings::{self, Settings},
    shell,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use windows_sys::{
    core::{w, GUID},
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        Storage::FileSystem::*,
        System::{
            Com::CoTaskMemFree,
            LibraryLoader::GetModuleHandleW,
            Ole::{OleInitialize, OleUninitialize},
            SystemServices::{MK_CONTROL, MK_SHIFT, SS_CENTER, SS_NOPREFIX},
            Threading::GetCurrentThreadId,
        },
        UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
pub fn title(loc: &Location) -> String {
    match loc {
        Location::Folder(p) | Location::Archive { directory: p, .. } => p
            .file_name()
            .unwrap_or(p.as_os_str())
            .to_string_lossy()
            .into_owned(),
        Location::Search(q) => format!("搜索 · {q}"),
        Location::LocalSearch { query, .. } => format!("目录搜索 · {query}"),
    }
}
pub fn full(loc: &Location) -> String {
    match loc {
        Location::Folder(p) | Location::Archive { directory: p, .. } => p.display().to_string(),
        Location::Search(q) => format!("Everything · {q}"),
        Location::LocalSearch { directory, query } => format!("{} · {query}", directory.display()),
    }
}
unsafe fn known(id: &GUID) -> Option<PathBuf> {
    let mut ptr = null_mut();
    if SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as _, null_mut(), &mut ptr) < 0 {
        return None;
    }
    let path = PathBuf::from(os_from_ptr(ptr));
    CoTaskMemFree(ptr.cast());
    Some(path)
}
unsafe fn os_from_ptr(ptr: *const u16) -> OsString {
    if ptr.is_null() {
        return OsString::new();
    }
    let mut n = 0;
    while *ptr.add(n) != 0 {
        n += 1;
    }
    OsString::from_wide(std::slice::from_raw_parts(ptr, n))
}
pub struct Place {
    pub label: String,
    pub path: PathBuf,
    pub icon: char,
    pub drive: bool,
}
#[derive(Clone)]
pub struct PaneTab {
    id: usize,
    detaching: Option<Location>,
    history: Tab,
    page: usize,
    top: usize,
    selection: Vec<PathBuf>,
    pending_reveal: Option<PathBuf>,
    key: SortKey,
    desc: bool,
    saved_folder: Option<SavedFolder>,
    preview: Option<StoredPreview>,
}
#[derive(Clone)]
struct SavedFolder {
    entries: Arc<Vec<Entry>>,
    recency: Option<RecencyScale>,
    total: usize,
    watch: Watch,
    page_size: usize,
}
impl PaneTab {
    #[cfg(test)]
    fn new(location: Location) -> Self {
        Self::with_sort(location, Settings::default().tab_sort())
    }

    fn with_sort(location: Location, (key, desc): (SortKey, bool)) -> Self {
        Self {
            id: tabs::next_id(),
            detaching: None,
            history: Tab::new(location),
            page: 0,
            top: 0,
            selection: vec![],
            pending_reveal: None,
            key,
            desc,
            saved_folder: None,
            preview: None,
        }
    }
}
impl std::ops::Deref for PaneTab {
    type Target = Tab;
    fn deref(&self) -> &Tab {
        &self.history
    }
}
impl std::ops::DerefMut for PaneTab {
    fn deref_mut(&mut self) -> &mut Tab {
        &mut self.history
    }
}
pub struct Pane {
    pub list: HWND,
    // Display the arriving tab while the pointer is in an insertion slot. The
    // selected tab and its position remain intact until the drop commits.
    dock_view: Option<PaneTab>,
    pub(crate) breadcrumbs: Cell<chrome::BreadcrumbScroll>,
    pub tabs: Vec<PaneTab>,
    pub tab: usize,
    pub first_visible_tab: usize,
    pub entries: Arc<Vec<Entry>>,
    recency: Option<RecencyScale>,
    pub total: usize,
    pub page: usize,
    pub pending: bool,
    pub indexing: bool,
    pub renaming: usize,
    pub archive_jobs: usize,
    archive_source: Option<PathBuf>,
    pub error: Option<String>,
    pub key: SortKey,
    pub desc: bool,
    worker: Loader,
    generation: u64,
    watch: Option<Watch>,
    select_after: Option<PathBuf>,
    restore_view: bool,
    loaded: bool,
    empty: HWND,
    middle_target: Option<(PathBuf, Option<PathBuf>)>,
}
impl Pane {
    pub fn current(&self) -> &PaneTab {
        self.dock_view.as_ref().unwrap_or(&self.tabs[self.tab])
    }
    fn current_mut(&mut self) -> &mut PaneTab {
        self.dock_view.as_mut().unwrap_or(&mut self.tabs[self.tab])
    }
    pub fn location(&self) -> &Location {
        self.current().location()
    }
    fn archive_directory(&self) -> Option<(&Path, &Path)> {
        match self.location() {
            Location::Archive { file, directory } => Some((file, directory)),
            Location::LocalSearch { directory, .. } => {
                Some((self.archive_source.as_deref()?, directory))
            }
            _ => None,
        }
    }
    fn paths(&self) -> Vec<PathBuf> {
        unsafe { list::selected(self.list) }
            .into_iter()
            .filter_map(|i| self.entries.get(i).map(|e| e.path.clone()))
            .collect()
    }
    unsafe fn reset_list(&mut self) {
        list::clear_selection(self.list);
        self.entries = Arc::default();
        self.set_recency(None);
        list::set_rows(self.list, &self.entries, 0);
        SendMessageW(self.list, LVM_SCROLL, 0, -i32::MAX as isize);
    }

    unsafe fn set_recency(&mut self, scale: Option<RecencyScale>) {
        if self.recency != scale {
            self.recency = scale;
            list::set_recency_scale(self.list, scale);
        }
    }

    unsafe fn show_rows(&mut self, mut selected: HashSet<PathBuf>) {
        let restore = std::mem::take(&mut self.restore_view);
        if restore {
            selected.extend(self.current().selection.iter().cloned());
        }
        let target = self.select_after.take();
        if let Some(path) = &target {
            selected.clear();
            selected.insert(path.clone());
        }
        list::clear_selection(self.list);
        list::set_rows(self.list, &self.entries, LVSICF_NOSCROLL as _);
        self.update_empty();
        if !selected.is_empty() {
            for (n, e) in self.entries.iter().enumerate() {
                if selected.contains(&e.path) {
                    list::select(self.list, n);
                    if target.is_some() {
                        SendMessageW(self.list, LVM_ENSUREVISIBLE, n, 0);
                    }
                }
            }
        }
        if restore && target.is_none() && !self.entries.is_empty() {
            let top = self.current().top.min(self.entries.len() - 1);
            if top > 0 {
                let mut rc = RECT::default();
                SendMessageW(self.list, LVM_GETITEMRECT, 0, &mut rc as *mut _ as _);
                SendMessageW(
                    self.list,
                    LVM_SCROLL,
                    0,
                    top as isize * (rc.bottom - rc.top) as isize,
                );
            }
        }
        InvalidateRect(self.list, null(), 0);
    }
    unsafe fn update_empty(&self) {
        if !self.entries.is_empty() {
            if GetWindowLongW(self.empty, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
                ShowWindow(self.empty, SW_HIDE);
            }
            return;
        }
        let text = if self.pending && self.indexing {
            "Everything 正在为此目录建立索引…"
        } else if self.pending && self.location().is_search() {
            "正在查询 Everything 索引…"
        } else if self.pending && self.current().preview.is_none() {
            "正在读取…"
        } else if let Some(error) = &self.error {
            error
        } else if self.location().is_search() {
            if self.total > 0 {
                "本页结果没有可定位的完整路径。"
            } else if matches!(self.location(), Location::LocalSearch { .. }) {
                "此目录没有匹配项"
            } else {
                "Everything 索引中没有匹配项"
            }
        } else {
            "此文件夹为空"
        };
        SetWindowTextW(self.empty, wide(text).as_ptr());
        self.position_empty();
        ShowWindow(self.empty, SW_SHOWNA);
    }
    unsafe fn position_empty(&self) {
        let mut rc = RECT::default();
        GetClientRect(self.list, &mut rc);
        let dpi = GetDpiForWindow(self.list).max(96) as i32;
        let px = |v| (v * dpi + 48) / 96;
        let left = px(14);
        let top = (rc.bottom / 2 - px(12)).max(px(34));
        if let Some(change) = Placement::for_child(
            self.list,
            self.empty,
            Some((left, top, (rc.right - 2 * left).max(1), px(75))),
            false,
        ) {
            change.apply();
        }
    }
}

struct Placement {
    hwnd: HWND,
    bounds: (i32, i32, i32, i32),
    flags: SET_WINDOW_POS_FLAGS,
}

impl Placement {
    // A None rectangle hides the child. Keep visibility separate from geometry
    // for the empty-state label, which is shown only when there are no rows.
    unsafe fn for_child(
        parent: HWND,
        hwnd: HWND,
        bounds: Option<(i32, i32, i32, i32)>,
        show: bool,
    ) -> Option<Self> {
        let visible = GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_VISIBLE != 0;
        let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let Some((x, y, w, h)) = bounds else {
            return visible.then_some(Self {
                hwnd,
                bounds: (0, 0, 0, 0),
                flags: flags | SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE,
            });
        };
        let mut rc = RECT::default();
        GetWindowRect(hwnd, &mut rc);
        MapWindowPoints(null_mut(), parent, (&mut rc as *mut RECT).cast(), 2);
        if (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top) == (x, y, w, h) {
            if !show || visible {
                return None;
            }
            flags |= SWP_NOMOVE | SWP_NOSIZE;
        } else {
            flags |= SWP_NOCOPYBITS;
        }
        if show && !visible {
            flags |= SWP_SHOWWINDOW;
        }
        Some(Self {
            hwnd,
            bounds: (x, y, w, h),
            flags,
        })
    }
    unsafe fn apply(&self) {
        let (x, y, w, h) = self.bounds;
        SetWindowPos(self.hwnd, null_mut(), x, y, w, h, self.flags);
    }
    unsafe fn apply_batch(changes: &[Self]) {
        if changes.is_empty() {
            return;
        }
        let mut group = BeginDeferWindowPos(changes.len() as _);
        for change in changes {
            if group.is_null() {
                break;
            }
            let (x, y, w, h) = change.bounds;
            group = DeferWindowPos(group, change.hwnd, null_mut(), x, y, w, h, change.flags);
        }
        if group.is_null() || EndDeferWindowPos(group) == 0 {
            for change in changes {
                change.apply();
            }
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
enum MiddleAction {
    Open(usize, Location, Option<PathBuf>),
    Close(usize, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Navigate,
    Update,
    Force,
}

pub struct App {
    session_path: Option<PathBuf>,
    pub settings: Settings,
    pub dark: bool,
    pub global_search: bool,
    pub hwnd: HWND,
    pub dpi: u32,
    pub fonts: Fonts,
    pub panes: Vec<Pane>,
    pub count: usize,
    pub active: usize,
    // Pane IDs stay attached to their native list and asynchronous loader.
    // Layout changes only move the panes on screen.
    pane_order: [usize; 3],
    pub places: Vec<Place>,
    pub favorites: crate::favorites::Favorites,
    pub sidebar_offset: i32,
    pub search: HWND,
    pub address: HWND,
    caption_buttons: [HWND; 3],
    maximized: bool,
    pub editing: Option<usize>,
    pub regions: Vec<Region>,
    pub hover: Option<Action>,
    pub(crate) file_drop_target: Option<Action>,
    middle_pressed: Option<MiddleAction>,
    undo_pressed: Option<u64>,
    tab_drag: Option<tabs::TabDrag>,
    floating_tab: Option<floating::FloatingTab>,
    lifted_tabs: Vec<tabs::LiftedTab>,
    close_after_transfer: bool,
    moving_frame: Option<floating::MovingFrame>,
    incoming_tab: Option<tabs::IncomingTab>,
    outgoing_tabs: Vec<tabs::OutgoingTab>,
    cancelled_tab_click: bool,
    tracking_mouse: bool,
    clicked_parent: Option<(usize, PathBuf)>,
    menu_rename: Option<(usize, Location, PathBuf)>,
    last_parent_click: Option<(usize, u32)>,
    last_clock: SystemTime,
    pub width: i32,
    pub height: i32,
    tips: HWND,
    tips_dpi: u32,
    renames: Renames,
    shell_worker: shell::worker::Worker,
    session_saver: session::Saver,
    session_saved_sig: u64,
    session_pending: Option<(u64, Instant)>,
    file_change_ticket: u64,
    undo_record: Option<file_actions::UndoRecord>,
    tip_text: Vec<u16>,
}
thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static CHROME_REPAINT: Cell<bool> = const { Cell::new(false) };
    static NATIVE_DARK: Cell<bool> = const { Cell::new(false) };
}
fn state<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|slot| {
        let mut guard = slot.try_borrow_mut().ok()?;
        let app = guard.as_mut()?;
        let hwnd = app.hwnd;
        let result = f(app);
        drop(guard);
        if CHROME_REPAINT.replace(false) {
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
        }
        Some(result)
    })
}
const OPEN_ITEM: u32 = WM_APP + 2;
const RENAME_ITEM: u32 = WM_APP + 3;
const FOCUS_PANE: u32 = WM_APP + 4;
const OPEN_PARENT: u32 = WM_APP + 6;
const PREFERENCES_CHANGED: u32 = WM_APP + 29;

unsafe fn notify_other_windows(owner: HWND, message: u32) {
    let mut previous = null_mut();
    loop {
        let hwnd = FindWindowExW(null_mut(), previous, w!("Locus.FileBrowser"), null());
        if hwnd.is_null() {
            break;
        }
        if hwnd != owner {
            PostMessageW(hwnd, message, 0, 0);
        }
        previous = hwnd;
    }
}

impl App {
    unsafe fn new(hwnd: HWND, initial: PathBuf) -> Self {
        let settings = Settings::load();
        let dark = settings.is_dark();
        crate::chrome::set_style(settings.style);
        let dpi = GetDpiForWindow(hwnd).max(96);
        let fonts = Fonts::new(dpi);
        let mut places = Vec::new();
        for (id, label, icon) in [
            (FOLDERID_Profile, "主目录", '\u{e80f}'),
            (FOLDERID_Desktop, "桌面", '\u{e7f4}'),
            (FOLDERID_Downloads, "下载", '\u{e896}'),
            (FOLDERID_Documents, "文档", '\u{e8a5}'),
            (FOLDERID_Pictures, "图片", '\u{eb9f}'),
        ] {
            if let Some(path) = known(&id) {
                places.push(Place {
                    label: label.into(),
                    path,
                    icon,
                    drive: false,
                });
            }
        }
        let drives = GetLogicalDrives();
        for i in 0..26 {
            if drives & (1 << i) != 0 {
                let ch = (b'A' + i) as char;
                places.push(Place {
                    label: format!("磁盘 {ch}:"),
                    path: format!("{ch}:\\").into(),
                    icon: '\u{eda2}',
                    drive: true,
                });
            }
        }
        let mut panes = Vec::new();
        for i in 0..3 {
            let lv = list::create(hwnd, fonts.body);
            SetWindowSubclass(lv, Some(list_proc), 1, i);
            let empty = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_CHILD | SS_CENTER | SS_NOPREFIX,
                0,
                0,
                0,
                0,
                lv,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            SendMessageW(empty, WM_SETFONT, fonts.body as _, 0);
            let start = if i == 1 {
                known(&FOLDERID_Downloads).unwrap_or_else(|| initial.clone())
            } else {
                initial.clone()
            };
            panes.push(Pane {
                dock_view: None,
                breadcrumbs: Cell::default(),
                list: lv,
                tabs: vec![PaneTab::with_sort(Location::Folder(start), settings.tab_sort())],
                tab: 0,
                first_visible_tab: 0,
                entries: Arc::default(),
                recency: None,
                total: 0,
                page: 0,
                pending: false,
                indexing: false,
                renaming: 0,
                archive_jobs: 0,
                archive_source: None,
                error: None,
                key: settings.default_sort,
                desc: settings.default_sort_desc,
                worker: Loader::new(hwnd as isize, i),
                generation: 0,
                watch: None,
                select_after: None,
                restore_view: false,
                loaded: false,
                empty,
                middle_target: None,
            });
        }
        let edit = |id: usize| {
            let h = CreateWindowExW(
                0,
                w!("EDIT"),
                null(),
                WS_CHILD | ES_AUTOHSCROLL as u32 | WS_TABSTOP,
                0,
                0,
                0,
                0,
                hwnd,
                id as _,
                GetModuleHandleW(null()),
                null(),
            );
            SendMessageW(h, WM_SETFONT, fonts.body as _, 0);
            h
        };
        let search = edit(100);
        let address = edit(101);
        let caption_buttons = crate::frame::create_buttons(hwnd, fonts.icon);
        let tips = CreateWindowExW(
            WS_EX_TOPMOST,
            TOOLTIPS_CLASSW,
            null(),
            WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
            0,
            0,
            0,
            0,
            hwnd,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        SendMessageW(tips, TTM_SETMAXTIPWIDTH, 0, 620);
        ShowWindow(search, SW_SHOWNA);
        Self {
            settings,
            session_path: None,
            dark,
            global_search: false,
            hwnd,
            dpi,
            fonts,
            panes,
            count: 2,
            active: 0,
            pane_order: [0, 1, 2],
            places,
            favorites: crate::favorites::Favorites::new(
                crate::favorites::load().unwrap_or_default(),
            ),
            sidebar_offset: 0,
            search,
            address,
            caption_buttons,
            maximized: false,
            editing: None,
            regions: vec![],
            hover: None,
            file_drop_target: None,
            middle_pressed: None,
            undo_pressed: None,
            tab_drag: None,
            floating_tab: None,
            lifted_tabs: Vec::new(),
            close_after_transfer: false,
            moving_frame: None,
            incoming_tab: None,
            outgoing_tabs: Vec::new(),
            cancelled_tab_click: false,
            tracking_mouse: false,
            clicked_parent: None,
            menu_rename: None,
            last_parent_click: None,
            last_clock: SystemTime::now(),
            width: 0,
            height: 0,
            tips,
            tips_dpi: dpi,
            renames: Renames::new(hwnd as isize),
            shell_worker: shell::worker::Worker::new(hwnd as isize),
            session_saver: session::Saver::new(),
            session_saved_sig: 0,
            session_pending: None,
            file_change_ticket: 0,
            undo_record: None,
            tip_text: vec![],
        }
    }
    fn action_at(&self, point: POINT) -> Option<&Action> {
        let x = self.logical(point.x);
        let y = self.logical(point.y);
        self.regions
            .iter()
            .rev()
            .find(|r| r.contains(x, y))
            .map(|r| &r.action)
    }

    fn address_target(&self, point: POINT) -> Option<(usize, &Path)> {
        match self.action_at(point)? {
            Action::Path(i, path) => Some((*i, path)),
            Action::Address(i) => Some((*i, self.panes[*i].location().directory()?)),
            _ => None,
        }
    }

    fn middle_action(&self, action: &Action) -> Option<MiddleAction> {
        Some(match action {
            Action::Tab(i, n) | Action::Close(i, n) => MiddleAction::Close(*i, *n),
            Action::Place(n) => MiddleAction::Open(
                self.active,
                Location::Folder(self.places.get(*n)?.path.clone()),
                None,
            ),
            Action::Favorite(path) => {
                MiddleAction::Open(self.active, Location::Folder(path.clone()), None)
            }
            Action::Path(i, path) => MiddleAction::Open(*i, Location::Folder(path.clone()), None),
            Action::Back(i) | Action::Forward(i) => {
                let tab = self.panes[*i].current();
                let destination = if matches!(action, Action::Back(_)) {
                    tab.previous()?
                } else {
                    tab.next()?
                };
                MiddleAction::Open(*i, destination.clone(), None)
            }
            Action::Up(i) => {
                let folder = self.panes[*i].location().directory()?;
                MiddleAction::Open(
                    *i,
                    Location::Folder(folder.parent()?.into()),
                    Some(folder.into()),
                )
            }
            Action::ClearLocal(i) => {
                let folder = self.panes[*i].location().directory()?;
                MiddleAction::Open(*i, Location::Folder(folder.into()), None)
            }
            _ => return None,
        })
    }

    unsafe fn apply_middle(&mut self, action: MiddleAction) {
        match action {
            MiddleAction::Open(i, location, reveal) => self.background_tab(i, location, reveal),
            MiddleAction::Close(i, n) => self.close_tab(i, n),
        }
    }

    pub unsafe fn set_regions(&mut self, regions: Vec<Region>) {
        if self.tips_dpi == self.dpi && self.regions == regions {
            return;
        }
        let same_tools = self.regions.len() == regions.len()
            && self
                .regions
                .iter()
                .zip(&regions)
                .all(|(old, new)| old.action == new.action);
        for (message, items) in [
            (TTM_DELTOOLW, &self.regions),
            (
                if same_tools {
                    TTM_NEWTOOLRECTW
                } else {
                    TTM_ADDTOOLW
                },
                &regions,
            ),
        ] {
            if same_tools && message == TTM_DELTOOLW {
                continue;
            }
            for (n, r) in items.iter().enumerate().rev() {
                if matches!(r.action, Action::Focus(_))
                    || (same_tools && self.tips_dpi == self.dpi && self.regions[n] == *r)
                {
                    continue;
                }
                let tool = TTTOOLINFOW {
                    cbSize: size_of::<TTTOOLINFOW>() as _,
                    uFlags: TTF_SUBCLASS,
                    hwnd: self.hwnd,
                    uId: n + 1,
                    rect: RECT {
                        left: self.px(r.x),
                        top: self.px(r.y),
                        right: self.px(r.x + r.w),
                        bottom: self.px(r.y + r.h),
                    },
                    lpszText: usize::MAX as _,
                    ..Default::default()
                };
                SendMessageW(self.tips, message, 0, &tool as *const _ as _);
            }
        }
        self.regions = regions;
        self.tips_dpi = self.dpi;
    }
    fn hint(&self, action: &Action) -> String {
        match action {
            Action::Back(i) | Action::Forward(i) => {
                let back = matches!(action, Action::Back(_));
                let tab = self.panes[*i].current();
                let label = if back { "返回" } else { "前进" };
                let target = if back { tab.previous() } else { tab.next() };
                format!(
                    "{label}  {}  ({})",
                    target.map(full).unwrap_or_default(),
                    if back { "Alt+←" } else { "Alt+→" }
                )
            }
            Action::Path(_, p) => p.display().to_string(),
            Action::Favorite(path) => path.display().to_string(),
            Action::SidebarScroll(down) => if *down {
                "向下滚动侧栏"
            } else {
                "向上滚动侧栏"
            }
            .into(),
            Action::Place(n) => format!(
                "{}   {}",
                self.places[*n].label,
                self.places[*n].path.display()
            ),
            Action::Tab(i, n) => self.panes[*i]
                .tabs
                .get(*n)
                .map(|tab| full(tab.location()))
                .unwrap_or_default(),
            Action::New(_) => "新建标签页  (Ctrl+T)".into(),
            Action::Close(_, _) => "关闭标签页  (Ctrl+W)".into(),
            Action::Address(_) => "编辑地址  (Ctrl+L)".into(),
            Action::Up(_) => "上一级文件夹  (Alt+↑)".into(),
            Action::Refresh(_) => "刷新  (F5)".into(),
            Action::Search => "用 Everything 搜索当前文件夹  (Ctrl+F)".into(),
            Action::GlobalSearch => "全局搜索 Everything，新标签显示  (Ctrl+Shift+F)".into(),
            Action::Settings => "设置  (Ctrl+,)".into(),
            Action::Undo => match (&self.undo_record, self.undo_label()) {
                (Some(record), Some(label)) => format!(
                    "{label}  (Ctrl+Z)\n{} → {}",
                    record.destination.display(), record.source.display()
                ),
                _ => "暂无可撤回的文件操作".into(),
            },
            Action::Sidebar => "折叠或展开快速访问  (Ctrl+B)".into(),
            Action::Page(_, forward) => if *forward {
                "下一页  (Ctrl+PgDn)"
            } else {
                "上一页  (Ctrl+PgUp)"
            }
            .into(),
            Action::ClearLocal(_) => "返回文件夹，清除搜索".into(),
            Action::TabMenu(_) => "所有标签页".into(),
            Action::Ancestors(_) => "展开完整目录路径".into(),
            Action::Count(n) => format!("切换为 {n} 栏  (Ctrl+{n})"),
            Action::Focus(_) => String::new(),
        }
    }
    pub fn px(&self, v: i32) -> i32 {
        (v * self.dpi as i32 + 48) / 96
    }
    pub fn logical(&self, v: i32) -> i32 {
        v * 96 / self.dpi as i32
    }
    pub fn toolbar_y(&self) -> i32 {
        if self.settings.toolbar_at_bottom {
            self.height - chrome::TOOLBAR_HEIGHT
        } else {
            0
        }
    }
    unsafe fn set_toolbar_position(&mut self, bottom: bool) {
        self.settings.toolbar_at_bottom = bottom;
        crate::frame::set_toolbar_position(self.hwnd, bottom);
        self.set_hover(None);
    }
    pub fn panes_top(&self) -> i32 {
        if self.settings.toolbar_at_bottom {
            0
        } else {
            chrome::TOOLBAR_HEIGHT
        }
    }
    pub fn panes_bottom(&self) -> i32 {
        self.height - chrome::TOOLBAR_HEIGHT + self.panes_top()
    }
    pub fn tabs_y(&self) -> i32 {
        self.panes_top() + 6
    }
    pub fn address_y(&self) -> i32 {
        self.panes_top() + chrome::ADDRESS_OFFSET
    }
    pub fn list_y(&self) -> i32 {
        self.address_y() + 59
    }
    pub fn sidebar(&self) -> i32 {
        if !self.settings.sidebar_visible {
            0
        } else if self.width < 890 {
            60
        } else {
            168
        }
    }
    pub fn is_favorite(&self, path: &Path) -> bool {
        self.favorites.contains(path)
    }
    pub unsafe fn set_favorite(&mut self, path: &Path, wanted: bool) -> Result<(), String> {
        self.favorites = crate::favorites::Favorites::new(
            crate::favorites::set(path, wanted).map_err(|e| format!("无法保存喜欢列表（{e}）"))?,
        );
        self.sidebar_offset = self
            .sidebar_offset
            .min(chrome::SidebarLayout::new(self).max_scroll);
        self.invalidate_sidebar();
        notify_other_windows(self.hwnd, crate::favorites::CHANGED);
        Ok(())
    }
    unsafe fn invalidate_sidebar(&self) {
        if self.sidebar() > 0 {
            let rect = RECT {
                left: 0,
                top: self.px(self.panes_top()),
                right: self.px(self.sidebar()),
                bottom: self.px(self.panes_bottom()),
            };
            InvalidateRect(self.hwnd, &rect, 0);
        }
    }
    unsafe fn scroll_sidebar(&mut self, delta: i32) {
        let limit = chrome::SidebarLayout::new(self).max_scroll;
        let next = (self.sidebar_offset.min(limit) + delta).clamp(0, limit);
        if next != self.sidebar_offset {
            self.sidebar_offset = next;
            self.invalidate_sidebar();
        }
    }
    pub fn pane_edges(&self, i: usize) -> (i32, i32) {
        let side = self.sidebar();
        let space = self.width - side;
        let i = self.visible_panes().position(|id| id == i).unwrap_or(i);
        (
            side + space * i as i32 / self.count as i32,
            side + space * (i + 1) as i32 / self.count as i32,
        )
    }
    pub fn search_edges(&self) -> (i32, i32) {
        chrome::ToolbarLayout::new(self.width, self.sidebar(), self.settings.toolbar_at_bottom)
            .search
    }
    pub(crate) fn undo_label(&self) -> Option<&'static str> {
        self.undo_record.as_ref().map(|record| {
            if record.source.parent() == record.destination.parent() {
                "撤回重命名"
            } else {
                "撤回移动"
            }
        })
    }
    // The Shell can pump messages while dropping files, and rename replies arrive
    // asynchronously. An earlier operation must never replace a later undo entry.
    fn begin_file_change(&mut self) -> u64 {
        self.file_change_ticket = self.file_change_ticket.wrapping_add(1);
        self.finish_file_change(self.file_change_ticket, None);
        self.file_change_ticket
    }
    fn finish_file_change(&mut self, ticket: u64, record: Option<file_actions::UndoRecord>) {
        if ticket == self.file_change_ticket {
            let redraw = self.undo_record.is_some() || record.is_some();
            self.undo_record = record;
            if redraw {
                CHROME_REPAINT.set(true);
            }
        }
    }
    unsafe fn refresh(&mut self, i: usize, mode: Refresh) {
        if mode == Refresh::Navigate
            && self
                .menu_rename
                .as_ref()
                .is_some_and(|(pane, _, _)| *pane == i)
        {
            self.menu_rename = None;
        }
        let p = &mut self.panes[i];
        let sort_page = (p.page, p.key, p.desc);
        let tab = p.current_mut();
        if mode == Refresh::Navigate || sort_page != (tab.page, tab.key, tab.desc) {
            tab.preview = None;
        }
        (tab.page, tab.key, tab.desc) = sort_page;
        if mode == Refresh::Navigate {
            p.archive_source = None;
            p.total = 0;
            p.reset_list();
        }
        p.watch = None;
        p.pending = true;
        p.indexing = false;
        p.error = None;
        p.loaded = true;
        p.generation = p.worker.load(
            p.location().clone(),
            p.key,
            p.desc,
            p.page,
            self.settings.page_size,
            p.select_after.clone(),
            &self.settings,
            mode == Refresh::Force,
        );
        p.update_empty();
        self.invalidate_footer(i);
    }
    unsafe fn finish(&mut self, i: usize) {
        let p = &mut self.panes[i];
        let mut applied = false;
        let mut redirected = false;
        while let Ok(reply) = p.worker.rx.try_recv() {
            if reply.generation != p.generation {
                continue;
            }
            p.pending = false;
            p.indexing = false;
            let mut keep_rows = false;
            let selected = p.paths().into_iter().collect();
            match reply.result {
                Ok(list) => {
                    if let Some(file) = &list.archive {
                        if matches!(p.location(), Location::Folder(_)) {
                            p.current_mut().recognize_archive(file);
                            redirected = true;
                        }
                    }
                    p.archive_source = list.archive;
                    p.set_recency(if self.settings.relative_recency && self.settings.highlight_recent_rows {
                        list.recency
                    } else {
                        None
                    });
                    if let Some(target) = list.redirected_to {
                        let old = p.location().directory();
                        if let Some(suffix) = p
                            .select_after
                            .as_ref()
                            .and_then(|file| file.strip_prefix(old?).ok())
                        {
                            p.select_after = Some(target.join(suffix));
                        }
                        p.current_mut().redirect_directory(target);
                        p.breadcrumbs.set(Default::default());
                        redirected = true;
                    }
                    p.page = list.page;
                    (p.key, p.desc) = list.sort;
                    keep_rows = !p.restore_view
                        && p.select_after.is_none()
                        && p.entries.as_ref() == &list.entries;
                    if !keep_rows {
                        p.entries = Arc::new(list.entries);
                    }
                    p.total = list.total;
                    p.watch = list.watch;
                    p.error = None;
                    let preview = matches!(p.location(), Location::Folder(_)).then(|| {
                        StoredPreview::Loaded(Preview {
                            entries: Arc::clone(&p.entries),
                            recency: p.recency,
                            total: p.total,
                            page_size: self.settings.page_size,
                            show_hidden: self.settings.show_hidden_files,
                        })
                    });
                    let tab = p.current_mut();
                    (tab.page, tab.key, tab.desc) = (list.page, list.sort.0, list.sort.1);
                    tab.preview = preview;
                }
                Err(msg) => {
                    p.set_recency(None);
                    p.current_mut().preview = None;
                    p.entries = Arc::default();
                    p.total = 0;
                    p.error = Some(msg);
                }
            }
            if keep_rows {
                p.update_empty();
            } else {
                p.show_rows(selected);
            }
            applied = true;
        }
        if applied && i < self.count {
            self.pane_columns(i);
            self.invalidate_footer(i);
            if redirected {
                InvalidateRect(self.hwnd, null(), 0);
            }
            // A freshly created item only enters the list once this load lands;
            // defer its edit-label until the row actually exists.
            if let Some((pane, location, path)) = &self.menu_rename {
                if *pane == i
                    && self.panes[i].location() == location
                    && self.panes[i].entries.iter().any(|e| &e.path == path)
                {
                    PostMessageW(self.hwnd, RENAME_ITEM, 0, 0);
                }
            }
        }
    }
    unsafe fn pane_columns(&self, i: usize) {
        let (l, r) = self.pane_edges(i);
        let p = &self.panes[i];
        list::columns(
            p.list,
            self.px(r - l - chrome::GUTTER),
            self.dpi,
            p.location().is_search(),
            p.key,
            p.desc,
            &self.settings,
        );
    }
    unsafe fn invalidate_footer(&self, i: usize) {
        let (left, right) = self.pane_edges(i);
        let rect = RECT {
            left: self.px(left),
            top: self.px(self.panes_bottom() - 34),
            right: self.px(right),
            bottom: self.px(self.panes_bottom()),
        };
        InvalidateRect(self.hwnd, &rect, 0);
    }
    unsafe fn tick_timestamps(&mut self) {
        let now = SystemTime::now();
        let previous = self.last_clock;
        if now
            .duration_since(previous)
            .is_ok_and(|d| d < Duration::from_secs(20))
        {
            return;
        }
        self.last_clock = now;
        if !self.settings.show_modified && !self.settings.highlight_recent_rows {
            return;
        }
        let day = |t| chrono::DateTime::<chrono::Local>::from(t).date_naive();
        let new_day = day(now) != day(previous);
        for p in self.panes.iter().take(self.count) {
            if !self.settings.show_modified && p.recency.is_some() {
                continue;
            }
            let top = SendMessageW(p.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
            let visible = SendMessageW(p.list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
            for (i, entry) in p.entries.iter().enumerate().skip(top).take(visible) {
                let Some(modified) = entry.modified else {
                    continue;
                };
                // Minutes change the label only during the first hour. After that
                // only the calendar day and the 24-hour color boundary matter.
                let age = |t: SystemTime| {
                    t.duration_since(modified).ok().map(|d| {
                        if d.as_secs() < 86_400 {
                            (d.as_secs() / 60).min(60)
                        } else {
                            61
                        }
                    })
                };
                let changed = if self.settings.show_modified {
                    new_day || age(now) != age(previous)
                } else {
                    crate::model::modified_age(Some(modified), now)
                        != crate::model::modified_age(Some(modified), previous)
                };
                if changed {
                    SendMessageW(p.list, LVM_REDRAWITEMS, i, i as isize);
                }
            }
        }
    }
    unsafe fn set_hover(&mut self, hit: Option<Action>) {
        if self.hover == hit {
            return;
        }
        for action in self.hover.iter().chain(hit.iter()) {
            if matches!(action, Action::Focus(_)) {
                continue;
            }
            self.invalidate_action(action);
        }
        self.hover = hit;
    }
    unsafe fn invalidate_action(&self, action: &Action) {
        for r in self.regions.iter().filter(|r| &r.action == action) {
            let rect = RECT {
                left: self.px(r.x) - 1,
                top: self.px(r.y) - 1,
                right: self.px(r.x + r.w) + 1,
                bottom: self.px(r.y + r.h) + 1,
            };
            InvalidateRect(self.hwnd, &rect, 0);
        }
    }
    unsafe fn set_file_drop_target(&mut self, target: Option<Action>) {
        if self.file_drop_target == target {
            return;
        }
        let old = std::mem::replace(&mut self.file_drop_target, target);
        for action in old.iter().chain(self.file_drop_target.iter()) {
            let (pane, top, bottom) = match action {
                Action::Focus(i) => (*i, self.panes_top(), self.panes_bottom()),
                Action::Address(i) => (*i, self.address_y(), self.address_y() + 28),
                _ => {
                    self.invalidate_action(action);
                    continue;
                }
            };
            let (left, right) = self.pane_edges(pane);
            let bounds = RECT {
                left: self.px(left),
                top: self.px(top),
                right: self.px(right),
                bottom: self.px(bottom),
            };
            InvalidateRect(self.hwnd, &bounds, 0);
        }
    }
    unsafe fn align(&mut self) {
        let mut rc = RECT::default();
        GetClientRect(self.hwnd, &mut rc);
        self.width = self.logical(rc.right);
        self.height = self.logical(rc.bottom);
        let maximized = IsZoomed(self.hwnd) != 0;
        if self.maximized != maximized {
            self.maximized = maximized;
            SetWindowTextW(
                self.caption_buttons[1],
                if maximized {
                    w!("还原")
                } else {
                    w!("最大化")
                },
            );
            InvalidateRect(self.caption_buttons[1], null(), 0);
        }
        let mut changes = Vec::with_capacity(self.panes.len() + 5);
        let mut place = |child: HWND, rect: Option<(i32, i32, i32, i32)>| {
            let rect = rect.map(|(x, y, w, h)| {
                (
                    self.px(x),
                    self.px(y),
                    self.px(w.max(1)),
                    (self.px(h) - list::bottom_inset(child)).max(1),
                )
            });
            if let Some(change) = Placement::for_child(self.hwnd, child, rect, true) {
                changes.push(change);
            }
        };
        for (i, button) in self.caption_buttons.iter().enumerate() {
            let w = crate::frame::BUTTON_WIDTH;
            let x = self.width - (3 - i as i32) * w;
            let bounds = self.settings.toolbar_at_bottom.then_some((
                x,
                self.toolbar_y() + 1,
                w,
                chrome::TOOLBAR_HEIGHT - 1,
            ));
            place(*button, bounds);
        }
        let (sx, ex) = self.search_edges();
        place(
            self.search,
            Some((sx + 92, self.toolbar_y() + 12, (ex - sx - 102).max(10), 23)),
        );
        for (i, p) in self.panes.iter().enumerate() {
            if i >= self.count {
                place(p.list, None);
                continue;
            }
            let (l, r) = self.pane_edges(i);
            place(
                p.list,
                Some((
                    l + chrome::GUTTER / 2,
                    self.list_y(),
                    r - l - chrome::GUTTER,
                    self.panes_bottom() - self.list_y() - 34,
                )),
            );
            if self.editing == Some(i) {
                place(
                    self.address,
                    Some((l + 10, self.address_y() + 3, r - l - 20, 24)),
                );
            }
        }
        Placement::apply_batch(&changes);
        for (i, p) in self.panes.iter().take(self.count).enumerate() {
            self.pane_columns(i);
            if p.entries.is_empty() {
                p.position_empty();
            }
        }
        InvalidateRect(self.hwnd, null(), 0);
    }
    unsafe fn sync_search(&mut self) {
        let query = match self.panes[self.active].location() {
            Location::Search(q) => {
                self.global_search = true;
                q.as_str()
            }
            Location::LocalSearch { query, .. } => {
                self.global_search = false;
                query.as_str()
            }
            _ => {
                self.global_search = false;
                ""
            }
        };
        SetWindowTextW(self.search, wide(query).as_ptr());
        self.search_hint();
    }
    unsafe fn search_hint(&self) {
        let hint = if self.global_search {
            w!("在新标签页中搜索")
        } else if self.panes[self.active].archive_directory().is_some() {
            w!("搜索包内条目")
        } else {
            w!("搜索文件或文件夹")
        };
        SendMessageW(self.search, EM_SETCUEBANNER, 0, hint as _);
        InvalidateRect(self.hwnd, null(), 0);
    }
    unsafe fn apply_preferences(&mut self, next: Settings) {
        if self.settings == next {
            return;
        }
        let size_changed = next.page_size != self.settings.page_size;
        let scope_changed = next.search_subfolders != self.settings.search_subfolders;
        let hidden_changed = next.show_hidden_files != self.settings.show_hidden_files;
        let colors_changed = next.highlight_recent_rows != self.settings.highlight_recent_rows;
        let style_changed = next.style != self.settings.style;
        let ranked = next.highlight_recent_rows && next.relative_recency;
        let rank_changed =
            ranked != (self.settings.highlight_recent_rows && self.settings.relative_recency);
        let search_fields_added = (next.show_created && !self.settings.show_created)
            || (next.show_accessed && !self.settings.show_accessed)
            || (next.show_attributes && !self.settings.show_attributes);
        if next.toolbar_at_bottom != self.settings.toolbar_at_bottom {
            self.set_toolbar_position(next.toolbar_at_bottom);
        }
        self.settings = next;
        if self.settings.is_dark() != self.dark || style_changed {
            self.apply_theme();
        } else if colors_changed {
            for p in &self.panes {
                list::set_color_recent(p.list, self.settings.highlight_recent_rows);
            }
        }
        self.align();
        for i in 0..self.panes.len() {
            let pane = &mut self.panes[i];
            if hidden_changed {
                // Background tabs can restore watched rows without asking the loader.
                for tab in pane.tabs.iter_mut().chain(pane.dock_view.iter_mut()) {
                    tab.saved_folder = None;
                    tab.preview = None;
                }
            }
            let rank_folder = rank_changed && !pane.location().is_search();
            if rank_folder {
                pane.set_recency(ranked.then(RecencyScale::default));
            }
            let reset_page = size_changed
                || (scope_changed && matches!(pane.location(), Location::LocalSearch { .. }));
            if reset_page {
                pane.page = 0;
            }
            let hidden_reload = hidden_changed
                && (!pane.location().is_search()
                    || pane.archive_source.is_some()
                    || (pane.pending && matches!(pane.location(), Location::LocalSearch { .. })));
            let reload = reset_page
                || (rank_folder && ranked)
                || (search_fields_added && pane.location().is_search())
                || hidden_reload;
            if reload {
                if i < self.count {
                    let mode = if reset_page {
                        Refresh::Navigate
                    } else if hidden_reload {
                        Refresh::Force
                    } else {
                        Refresh::Update
                    };
                    self.refresh(i, mode);
                } else {
                    if hidden_reload && pane.pending {
                        pane.generation = pane.worker.cancel();
                        pane.pending = false;
                    }
                    let tab = &mut pane.tabs[pane.tab];
                    tab.page = pane.page;
                    tab.preview = None;
                    tab.saved_folder = None;
                    pane.loaded = false;
                }
            }
        }
    }
    unsafe fn apply_theme(&mut self) {
        self.dark = self.settings.is_dark();
        NATIVE_DARK.set(self.dark);
        crate::chrome::set_style(self.settings.style);
        settings::set_titlebar_dark(self.hwnd, self.dark);
        let theme = if self.dark {
            w!("DarkMode_Explorer")
        } else {
            w!("Explorer")
        };
        for button in self.caption_buttons {
            InvalidateRect(button, null(), 0);
        }
        for edit in [self.search, self.address, self.tips] {
            SetWindowTheme(edit, theme, null());
        }
        for p in &self.panes {
            list::apply_theme(p.list, self.dark, self.settings.highlight_recent_rows);
            InvalidateRect(p.empty, null(), 1);
        }
        InvalidateRect(self.hwnd, null(), 1);
    }
    unsafe fn activate(&mut self, i: usize) {
        if i >= self.count {
            return;
        }
        if self.active != i {
            self.end_edit();
            self.active = i;
            self.sync_search();
        }
    }
    fn visible_panes(&self) -> impl Iterator<Item = usize> + '_ {
        self.pane_order
            .iter()
            .copied()
            .filter(|&id| id < self.count)
    }
    fn other_targets(&self, source: usize) -> [PanePosition; 2] {
        use PanePosition::{Left, Middle, Right};
        match (self.count, self.visible_panes().position(|id| id == source)) {
            (1, _) | (3, Some(1)) => [Left, Right],
            (2, Some(0)) => [Right, Middle],
            (_, Some(0)) => [Middle, Right],
            _ => [Left, Middle],
        }
    }
    unsafe fn open_target(&mut self, target: PanePosition) -> usize {
        use PanePosition::{Left, Middle, Right};
        match (self.count, target) {
            (1, Left | Right) => {
                self.pane_order = if target == Left { [1, 0, 2] } else { [0, 1, 2] };
                self.layout_count(2);
                1
            }
            (2, Middle) => {
                let left = self.visible_panes().next().unwrap();
                self.pane_order = [left, 2, 1 - left];
                self.layout_count(3);
                2
            }
            (_, Left) => self.visible_panes().next().unwrap(),
            (_, Right) => self.visible_panes().last().unwrap(),
            (_, Middle) => self.pane_order[1],
        }
    }
    unsafe fn end_edit(&mut self) {
        self.editing = None;
        ShowWindow(self.address, SW_HIDE);
    }
    unsafe fn takes_parent_link_double_click(&mut self, pane: usize) -> bool {
        self.last_parent_click
            .take()
            .is_some_and(|(link_pane, time)| {
                link_pane == pane
                    && (GetMessageTime() as u32).wrapping_sub(time) <= GetDoubleClickTime()
            })
    }
    unsafe fn location_changed(&mut self, i: usize) {
        self.panes[i].page = 0;
        self.panes[i].restore_view = false;
        self.show_location(i);
    }
    unsafe fn show_location(&mut self, i: usize) {
        self.panes[i].breadcrumbs.set(Default::default());
        if self.editing == Some(i) {
            self.end_edit();
        }
        self.load_location(i);
        self.pane_columns(i);
        if i == self.active {
            self.sync_search();
            if !floating::is_drag_window() {
                SetFocus(self.panes[i].list);
            }
        } else {
            InvalidateRect(self.hwnd, null(), 0);
        }
    }

    unsafe fn load_location(&mut self, i: usize) {
        let p = &mut self.panes[i];
        let ranked = self.settings.relative_recency
            && self.settings.highlight_recent_rows
            && !p.location().is_search();
        let saved = p.current_mut().saved_folder.take().filter(|view| {
            p.restore_view
                && view.page_size == self.settings.page_size
                && (!ranked || view.recency.is_some())
                && !view.watch.changed()
                && p.select_after
                    .as_ref()
                    .is_none_or(|file| view.entries.iter().any(|entry| &entry.path == file))
        });
        if let Some(view) = saved {
            p.generation = p.worker.cancel();
            p.loaded = true;
            p.reset_list();
            p.entries = view.entries;
            p.set_recency(if ranked { view.recency } else { None });
            p.total = view.total;
            p.watch = Some(view.watch);
            p.pending = false;
            p.indexing = false;
            p.error = None;
            p.show_rows(HashSet::new());
        } else if let Some(preview) = p
            .current()
            .preview
            .as_ref()
            .filter(|_| p.restore_view)
            .and_then(|preview| preview.resolve(p.location().directory()?, p.page))
            .filter(|view| {
                view.page_size == self.settings.page_size
                    && view.show_hidden == self.settings.show_hidden_files
                    && p.select_after
                        .as_ref()
                        .is_none_or(|path| view.entries.iter().any(|e| &e.path == path))
            })
        {
            // The page is immediately usable. A fresh watch and enumeration belong
            // to the worker, especially when the restored path is on a network share.
            let reveal = p.select_after.clone();
            p.reset_list();
            p.entries = preview.entries;
            p.set_recency(ranked.then(|| preview.recency.unwrap_or_default()));
            p.total = preview.total;
            p.pending = false;
            p.error = None;
            p.show_rows(HashSet::new());
            p.select_after = reveal;
            self.refresh(i, Refresh::Update);
        } else {
            self.refresh(i, Refresh::Navigate);
        }
    }
    unsafe fn remember_view(&mut self, i: usize) {
        let p = &mut self.panes[i];
        let selected = p.paths();
        let t = &mut p.tabs[p.tab];
        t.page = p.page;
        t.key = p.key;
        t.desc = p.desc;
        t.pending_reveal = p.select_after.take();
        if !p.pending || t.preview.is_some() {
            t.selection = selected;
            t.top = SendMessageW(p.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
            if let Some(watch) = p.watch.take() {
                t.saved_folder = Some(SavedFolder {
                    entries: std::mem::take(&mut p.entries),
                    recency: p.recency,
                    total: p.total,
                    watch,
                    page_size: self.settings.page_size,
                });
            }
        }
    }
    unsafe fn switch_tab(&mut self, i: usize, n: usize) {
        self.switch_tab_select(i, n, None);
    }
    unsafe fn close_tab(&mut self, i: usize, n: usize) {
        let pane = &mut self.panes[i];
        if pane.tabs.len() == 1 || n >= pane.tabs.len() {
            return;
        }
        let current = pane.tab;
        pane.tabs.remove(n);
        if current == n {
            let next = n.min(pane.tabs.len() - 1);
            self.switch_tab(i, next);
        } else {
            if n < current {
                pane.tab -= 1;
            }
            InvalidateRect(self.hwnd, null(), 0);
        }
    }
    unsafe fn switch_tab_select(&mut self, i: usize, n: usize, reveal: Option<PathBuf>) {
        self.prepare_tab(i, n, reveal);
        self.show_location(i);
    }
    fn prepare_tab(&mut self, i: usize, n: usize, reveal: Option<PathBuf>) {
        let p = &mut self.panes[i];
        p.tab = n;
        let t = p.dock_view.as_mut().unwrap_or(&mut p.tabs[n]);
        p.page = t.page;
        p.key = t.key;
        p.desc = t.desc;
        p.restore_view = true;
        p.select_after = reveal.or(t.pending_reveal.take());
    }
    unsafe fn reveal(&mut self, i: usize, path: PathBuf) {
        let Some(parent) = path.parent().map(Path::to_owned) else {
            return;
        };
        self.activate(i);
        if !self.panes[i].location().is_search() {
            self.navigate_select(i, Location::Folder(parent), Some(path));
            return;
        }
        let destination = self.resolve_archive_path(i, Location::Folder(parent));
        self.remember_view(i);
        let p = &mut self.panes[i];
        let n = if let Some(n) = p.tabs.iter().position(|t| t.location() == &destination) {
            n
        } else {
            p.tabs.push(PaneTab::with_sort(destination, self.settings.tab_sort()));
            p.tabs.len() - 1
        };
        self.switch_tab_select(i, n, Some(path));
    }
    unsafe fn background_tab(&mut self, i: usize, location: Location, reveal: Option<PathBuf>) {
        let location = self.resolve_archive_path(i, location);
        let mut tab = PaneTab::with_sort(location, self.settings.tab_sort());
        tab.pending_reveal = reveal;
        self.panes[i].tabs.push(tab);
        InvalidateRect(self.hwnd, null(), 0);
    }

    unsafe fn new_tab(&mut self, i: usize, location: Location) {
        self.remember_view(i);
        let p = &mut self.panes[i];
        p.tabs.push(PaneTab::with_sort(location, self.settings.tab_sort()));
        let n = p.tabs.len() - 1;
        self.switch_tab(i, n);
    }
    unsafe fn choose_search(&mut self, global: bool) {
        if !global && self.panes[self.active].location().directory().is_none() {
            // A global results page has no directory. Prefer the folder tab the user came from.
            let i = self.active;
            let p = &self.panes[i];
            if let Some(n) = (0..p.tabs.len())
                .rev()
                .find(|&n| p.tabs[n].location().directory().is_some())
            {
                self.remember_view(i);
                self.switch_tab(i, n);
            } else {
                let home = known(&FOLDERID_Profile).unwrap_or_else(|| PathBuf::from("C:\\"));
                self.new_tab(i, Location::Folder(home));
            }
        }
        self.global_search = global;
        self.search_hint();
        self.focus_search();
    }
    unsafe fn submit_search(&mut self, i: usize, query: String) {
        if self.global_search {
            if !query.is_empty() {
                self.new_tab(i, Location::Search(query));
            }
        } else if let Some(path) = self.panes[i].location().directory().map(Path::to_owned) {
            let destination = if query.is_empty() {
                Location::Folder(path)
            } else {
                Location::LocalSearch {
                    directory: path,
                    query,
                }
            };
            self.navigate(i, destination);
        }
    }
    unsafe fn navigate(&mut self, i: usize, to: Location) {
        self.navigate_select(i, to, None);
    }
    unsafe fn navigate_select(&mut self, i: usize, to: Location, reveal: Option<PathBuf>) {
        let to = self.resolve_archive_path(i, to);
        self.activate(i);
        let p = &mut self.panes[i];
        p.select_after = reveal;
        p.tabs[p.tab].navigate(to);
        self.location_changed(i);
    }
    fn resolve_archive_path(&self, i: usize, to: Location) -> Location {
        if let Location::Folder(path) = to {
            if let Some((file, _)) = self.panes[i].archive_directory() {
                if path.starts_with(file) {
                    return Location::Archive {
                        file: file.into(),
                        directory: path,
                    };
                }
            }
            let tab = self.panes[i].current();
            for visit in [Some(tab.location()), tab.previous(), tab.next()]
                .into_iter()
                .flatten()
            {
                if let Location::Archive { file, .. } = visit {
                    if path.starts_with(file) {
                        return visit.at_path(path);
                    }
                }
            }
            Location::Folder(path)
        } else {
            to
        }
    }
    unsafe fn edit_address(&mut self, i: usize) {
        self.activate(i);
        self.editing = Some(i);
        self.align();
        let tab = self.panes[i].current();
        let path = tab
            .location()
            .directory()
            .or_else(|| tab.previous().and_then(Location::directory))
            .unwrap_or(Path::new(""));
        let s: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        SetWindowTextW(self.address, s.as_ptr());
        ShowWindow(self.address, SW_SHOW);
        SetFocus(self.address);
        SendMessageW(self.address, EM_SETSEL, 0, -1);
    }
    unsafe fn focus_search(&self) {
        SetFocus(self.search);
        SendMessageW(self.search, EM_SETSEL, 0, -1);
    }
    unsafe fn layout_count(&mut self, n: usize) {
        let previous = self.count;
        let active = self.active;
        let first_layout = !self.panes[active].loaded;
        if n == previous && !first_layout && self.width > 0 {
            return;
        }
        let keep_search_focus = GetFocus() == self.search && active < n;
        self.end_edit();
        self.count = n;
        self.active = self.active.min(n - 1);
        // Give the native lists their final viewport before restoring scroll and selection.
        self.align();
        for i in 0..n {
            if !self.panes[i].loaded {
                self.prepare_tab(i, self.panes[i].tab, None);
                self.load_location(i);
            } else if i >= previous
                && !self.panes[i].pending
                && self.panes[i].watch.as_ref().is_some_and(Watch::changed)
            {
                self.refresh(i, Refresh::Update);
            }
        }
        if first_layout || active != self.active {
            self.sync_search();
        }
        if !keep_search_focus {
            SetFocus(self.panes[self.active].list);
        }
    }
}

unsafe fn editor_text(h: HWND) -> OsString {
    let mut s = vec![0; GetWindowTextLengthW(h) as usize + 1];
    let n = GetWindowTextW(h, s.as_mut_ptr(), s.len() as _);
    OsString::from_wide(&s[..n as usize])
}
fn ancestors(path: &Path) -> Vec<PathBuf> {
    let mut paths = path.ancestors().map(Path::to_owned).collect::<Vec<_>>();
    paths.reverse();
    paths
}
#[derive(Clone, Copy)]
struct PopupMouse {
    menu: HMENU,
    pressed: Option<usize>,
    chosen: Option<usize>,
}
thread_local! { static POPUP_MOUSE: Cell<Option<PopupMouse>> = const { Cell::new(None) }; }

// TrackPopupMenu runs its own message loop. Filter only this UI thread and
// only while the tab or breadcrumb menu is open.
unsafe extern "system" fn popup_filter(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == MSGF_MENU as i32 {
        let msg = &*(l as *const MSG);
        if matches!(msg.message, WM_MBUTTONDOWN | WM_MBUTTONUP) {
            if let Some(mut mouse) = POPUP_MOUSE.get() {
                let hit = MenuItemFromPoint(null_mut(), mouse.menu, msg.pt);
                let index = (hit >= 0)
                    .then(|| GetMenuItemID(mouse.menu, hit))
                    .and_then(|id| id.checked_sub(1))
                    .map(|n| n as usize);
                if msg.message == WM_MBUTTONDOWN {
                    mouse.pressed = index;
                } else if mouse.pressed.take() == index {
                    mouse.chosen = index;
                }
                POPUP_MOUSE.set(Some(mouse));
                if mouse.chosen.is_some() {
                    EndMenu();
                }
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, w, l)
}

unsafe fn popup(hwnd: HWND, labels: &[String], at: POINT) -> Option<(usize, bool)> {
    let m = CreatePopupMenu();
    if m.is_null() {
        return None;
    }
    for (i, label) in labels.iter().enumerate() {
        AppendMenuW(
            m,
            MF_STRING,
            i + 1,
            wide(&label.replace('&', "&&")).as_ptr(),
        );
    }
    let previous = POPUP_MOUSE.replace(Some(PopupMouse {
        menu: m,
        pressed: None,
        chosen: None,
    }));
    let hook = SetWindowsHookExW(
        WH_MSGFILTER,
        Some(popup_filter),
        null_mut(),
        GetCurrentThreadId(),
    );
    let id = TrackPopupMenu(
        m,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        at.x,
        at.y,
        0,
        hwnd,
        null(),
    );
    if !hook.is_null() {
        UnhookWindowsHookEx(hook);
    }
    let chosen = POPUP_MOUSE.replace(previous).and_then(|mouse| mouse.chosen);
    DestroyMenu(m);
    chosen
        .map(|n| (n, true))
        .or_else(|| (id > 0).then(|| (id as usize - 1, false)))
}

#[cfg(test)]
mod popup_tests {
    use super::*;

    #[test]
    fn create_unique_names_folders_and_files_without_clobbering() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let root = std::env::temp_dir().join(format!(
            "locus-create-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());

        let first = create_unique(&root, true).unwrap();
        assert!(first.is_dir());
        assert_eq!(first.file_name().unwrap(), "新建文件夹");
        let second = create_unique(&root, true).unwrap();
        assert_eq!(second.file_name().unwrap(), "新建文件夹 (1)");
        assert_ne!(first, second);

        let file = create_unique(&root, false).unwrap();
        assert!(file.is_file());
        assert_eq!(file.file_name().unwrap(), "新建文本文档.txt");
        std::fs::write(&file, b"keep").unwrap();
        let file2 = create_unique(&root, false).unwrap();
        assert_eq!(file2.file_name().unwrap(), "新建文本文档 (1).txt");
        assert_eq!(std::fs::read(&file).unwrap(), b"keep");
    }

    // Posted test messages normally get the user's real cursor position.
    // Give just those two messages the menu item's screen point as they leave the queue.
    unsafe extern "system" fn position_click(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
        if code >= 0 {
            let msg = &mut *(l as *mut MSG);
            if matches!(msg.message, WM_MBUTTONDOWN | WM_MBUTTONUP) && msg.lParam == 987654 {
                if let Some(mouse) = POPUP_MOUSE.get() {
                    let mut rect = RECT::default();
                    if GetMenuItemRect(null_mut(), mouse.menu, 1, &mut rect) != 0 {
                        msg.pt.x = (rect.left + rect.right) / 2;
                        msg.pt.y = (rect.top + rect.bottom) / 2;
                    }
                }
            }
        }
        CallNextHookEx(null_mut(), code, w, l)
    }
    unsafe extern "system" fn click_second_item(hwnd: HWND, _: u32, timer: usize, _: u32) {
        KillTimer(hwnd, timer);
        PostMessageW(hwnd, WM_MBUTTONDOWN, 0, 987654);
        PostMessageW(hwnd, WM_MBUTTONUP, 0, 987654);
    }
    unsafe extern "system" fn cancel_menu(hwnd: HWND, _: u32, timer: usize, _: u32) {
        KillTimer(hwnd, timer);
        EndMenu();
    }

    #[test]
    fn file_menu_opens_the_clicked_folder_after_rows_reorder() {
        use crate::file_menu::Command;
        unsafe extern "system" fn choose_command(
            hwnd: HWND,
            msg: u32,
            w: WPARAM,
            l: LPARAM,
            _: usize,
            command_id: usize,
        ) -> LRESULT {
            // Give this test menu an unambiguous mnemonic independent of the current cursor.
            if msg == WM_MENUCHAR && w as u16 == b'z' as u16 {
                let menu = l as HMENU;
                if let Some(index) = (0..GetMenuItemCount(menu))
                    .find(|&n| GetMenuItemID(menu, n) == command_id as u32)
                {
                    return ((MNC_EXECUTE as LRESULT) << 16) | index as LRESULT;
                }
                return (MNC_CLOSE as LRESULT) << 16;
            }
            DefSubclassProc(hwnd, msg, w, l)
        }
        unsafe extern "system" fn reorder_and_choose(hwnd: HWND, _: u32, timer: usize, _: u32) {
            KillTimer(hwnd, timer);
            state(|a| {
                let pane = &mut a.panes[1];
                Arc::make_mut(&mut pane.entries).swap(0, 1);
                pane.show_rows(HashSet::new());
                list::select(pane.list, 0);
            });
            PostMessageW(hwnd, WM_CHAR, b'z' as _, 0);
        }
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1000,
                400,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let mut app = App::new(hwnd, std::env::temp_dir());
            app.settings.hidden_menu_commands = 0;
            let pane = &mut app.panes[1];
            let project = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let wanted = project.join("src");
            let other = project.join("res");
            pane.entries = [wanted.clone(), other.clone()]
                .into_iter()
                .map(|path| {
                    crate::model::search_entry(crate::everything::SearchRow {
                        path,
                        is_dir: true,
                        details: Default::default(),
                        size: None,
                        modified: None,
                    })
                })
                .collect::<Vec<_>>()
                .into();
            let list = pane.list;
            MoveWindow(list, 0, 0, 700, 200, 0);
            list::columns(
                list,
                700,
                app.dpi,
                false,
                pane.key,
                pane.desc,
                &app.settings,
            );
            pane.show_rows(HashSet::new());
            list::select(list, 1);
            let mut row = RECT::default();
            assert_ne!(
                SendMessageW(list, LVM_GETITEMRECT, 0, &mut row as *mut _ as _),
                0
            );
            let mut at = POINT {
                x: 15,
                y: (row.top + row.bottom) / 2,
            };
            assert_eq!(list::hit(list, at.x, at.y), Some(0));
            assert_ne!(ClientToScreen(list, &mut at), 0);
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            let screen = (at.x as u16 as LPARAM) | ((at.y as u16 as LPARAM) << 16);
            for id in [
                Command::OpenInNewTab as usize + 1,
                PanePosition::Left.command_id(),
            ] {
                SetWindowSubclass(hwnd, Some(choose_command), 1, id);
                assert_ne!(SetTimer(hwnd, 1, 30, Some(reorder_and_choose)), 0);
                assert_ne!(SetTimer(hwnd, 2, 1000, Some(cancel_menu)), 0);
                SendMessageW(list, WM_CONTEXTMENU, list as _, screen);
                KillTimer(hwnd, 1);
                KillTimer(hwnd, 2);
            }
            let app = APP.with(|slot| slot.borrow_mut().take().unwrap());
            DestroyWindow(hwnd);
            assert_eq!(app.panes[1].entries[0].path, wanted);
            assert_eq!(app.active, 0);
            assert_eq!(app.panes[0].location(), &Location::Folder(other));
            assert_eq!(app.panes[0].tabs.len(), 1);
            assert_eq!(app.panes[1].tab, 0);
            assert_eq!(app.panes[1].tabs.len(), 2);
            assert_eq!(app.panes[1].tabs[1].location(), &Location::Folder(wanted));
        }
    }

    #[test]
    fn native_popup_returns_middle_clicked_item() {
        unsafe {
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                100,
                100,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let hook = SetWindowsHookExW(
                WH_GETMESSAGE,
                Some(position_click),
                null_mut(),
                GetCurrentThreadId(),
            );
            assert!(!hook.is_null());
            assert_ne!(SetTimer(hwnd, 1, 30, Some(click_second_item)), 0);
            assert_ne!(SetTimer(hwnd, 2, 1000, Some(cancel_menu)), 0);
            let choice = popup(
                hwnd,
                &["first".into(), "second".into()],
                POINT { x: 50, y: 50 },
            );
            KillTimer(hwnd, 1);
            KillTimer(hwnd, 2);
            UnhookWindowsHookEx(hook);
            DestroyWindow(hwnd);
            assert_eq!(choice, Some((1, true)));
            assert!(POPUP_MOUSE.get().is_none());
        }
    }

    #[test]
    fn address_bar_edits_its_pane_and_opens_the_clicked_gray_directory() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1400,
                400,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let current = PathBuf::from(r"C:\资料");
            let child = current.join("灰色");
            let mut app = App::new(hwnd, PathBuf::from(r"C:\左栏"));
            app.settings.sidebar_visible = false;
            app.panes[1].tabs[0] = PaneTab::new(Location::Folder(child.clone()));
            app.panes[1].tabs[0].navigate(Location::Folder(current.clone()));
            app.align();
            chrome_paint(&mut app);

            let region_center = |r: &chrome::Region| POINT {
                x: app.px(r.x + r.w / 2),
                y: app.px(r.y + r.h / 2),
            };
            let gray = app
                .regions
                .iter()
                .find(|r| r.action == Action::Path(1, child.clone()))
                .unwrap();
            let gray = region_center(gray);
            let blank = app
                .regions
                .iter()
                .find(|r| r.action == Action::Address(1) && r.y == app.address_y())
                .unwrap();
            let blank = region_center(blank);
            assert_eq!(app.address_target(gray), Some((1, child.as_path())));
            assert_eq!(app.address_target(blank), Some((1, current.as_path())));
            APP.with(|slot| *slot.borrow_mut() = Some(app));

            let packed = |p: POINT| (p.x as u16 as LPARAM) | ((p.y as u16 as LPARAM) << 16);
            let mut screen = gray;
            assert_ne!(ClientToScreen(hwnd, &mut screen), 0);
            let hook = SetWindowsHookExW(
                WH_GETMESSAGE,
                Some(position_click),
                null_mut(),
                GetCurrentThreadId(),
            );
            assert!(!hook.is_null());
            assert_ne!(SetTimer(hwnd, 1, 30, Some(click_second_item)), 0);
            assert_ne!(SetTimer(hwnd, 2, 1000, Some(cancel_menu)), 0);
            window(hwnd, WM_CONTEXTMENU, hwnd as _, packed(screen));
            KillTimer(hwnd, 1);
            KillTimer(hwnd, 2);
            UnhookWindowsHookEx(hook);
            state(|a| {
                assert_eq!(a.active, 0);
                assert_eq!(a.panes[0].tabs.len(), 1);
                assert_eq!(a.panes[1].tabs.len(), 2);
                assert_eq!(a.panes[1].location().directory(), Some(current.as_path()));
                assert_eq!(
                    a.panes[1].tabs[1].location().directory(),
                    Some(child.as_path())
                );
            })
            .unwrap();

            window(hwnd, WM_LBUTTONUP, 0, packed(blank));
            state(|a| {
                assert_eq!(a.active, 1);
                assert_eq!(a.editing, Some(1));
                assert_eq!(GetFocus(), a.address);
                assert_eq!(editor_text(a.address), current.as_os_str());
                let selection = SendMessageW(a.address, EM_GETSEL, 0, 0) as u32;
                assert_eq!(selection & 0xffff, 0);
                assert_eq!(selection >> 16, GetWindowTextLengthW(a.address) as u32);
            })
            .unwrap();
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
        }
    }
}
unsafe fn alert(msg: &str) {
    let hwnd = state(|a| a.hwnd).unwrap_or(null_mut());
    MessageBoxW(hwnd, wide(msg).as_ptr(), w!("Locus"), MB_ICONINFORMATION);
}
unsafe fn dispatch_middle(action: Action) {
    state(|a| {
        if let Some(target) = a.middle_action(&action) {
            a.apply_middle(target);
        }
    });
}

unsafe fn show_address_menu(hwnd: HWND, screen: POINT) -> bool {
    let mut client = screen;
    if ScreenToClient(hwnd, &mut client) == 0 {
        return false;
    }
    let Some((pane, path)) = state(|a| {
        a.address_target(client)
            .map(|(i, path)| (i, path.to_owned()))
    })
    .flatten() else {
        return false;
    };
    let commands = [
        "打开".into(),
        "在后台新标签页中打开".into(),
        "复制完整路径".into(),
    ];
    match popup(hwnd, &commands, screen) {
        Some((0, false)) => dispatch(Action::Path(pane, path)),
        Some((0, true) | (1, _)) => dispatch_middle(Action::Path(pane, path)),
        Some((2, _)) => {
            if let Err(error) = shell::copy_path_text(hwnd, &path) {
                alert(&error);
            }
        }
        _ => {}
    }
    true
}

unsafe fn show_sidebar_folder_menu(hwnd: HWND, screen: POINT) -> bool {
    let mut client = screen;
    if ScreenToClient(hwnd, &mut client) == 0 {
        return false;
    }
    let Some((pane, path, favorite, targets)) = state(|a| {
        let path = match a.action_at(client)? {
            Action::Favorite(path) => path,
            Action::Place(n) => &a.places.get(*n)?.path,
            _ => return None,
        };
        Some((
            a.active,
            path.clone(),
            a.is_favorite(path),
            a.other_targets(a.active),
        ))
    })
    .flatten() else {
        return false;
    };
    let labels = [
        "打开".into(),
        "在后台新标签页中打开".into(),
        format!("在{}打开", targets[0].label()),
        format!("在{}打开", targets[1].label()),
        if favorite {
            "从喜欢列表移除"
        } else {
            "添加到喜欢列表"
        }
        .into(),
    ];
    match popup(hwnd, &labels, screen) {
        Some((0, false)) => dispatch(Action::Path(pane, path)),
        Some((0, true) | (1, _)) => dispatch_middle(Action::Path(pane, path)),
        Some((choice @ 2..=3, _)) => {
            state(|a| {
                let other = a.open_target(targets[choice - 2]);
                a.navigate(other, Location::Folder(path));
            });
        }
        Some((4, _)) => {
            if let Some(Err(error)) = state(|a| a.set_favorite(&path, !favorite)) {
                alert(&error);
            }
        }
        _ => {}
    }
    true
}

unsafe fn chrome_wheel(message: u32, w: WPARAM, l: LPARAM) -> bool {
    let delta = (w >> 16) as i16 as i32;
    let mut client = message_point(l);
    let mut repaint = null_mut();
    let handled = state(|a| {
        if ScreenToClient(a.hwnd, &mut client) == 0 {
            return false;
        }
        if message == WM_MOUSEWHEEL
            && (0..a.px(a.sidebar())).contains(&client.x)
            && (a.px(a.panes_top())..a.px(a.panes_bottom())).contains(&client.y)
        {
            a.scroll_sidebar(-delta * 111 / 120);
            return true;
        }
        let y = a.address_y();
        if !(a.px(y)..a.px(y + 28)).contains(&client.y) {
            return false;
        }
        let x = a.logical(client.x);
        let Some(i) = (0..a.count).find(|&i| {
            a.editing != Some(i) && a.panes[i].breadcrumbs.get().scrollable_at(x)
        }) else {
            return false;
        };
        let mut scroll = a.panes[i].breadcrumbs.get();
        let changed = scroll.scroll(if message == WM_MOUSEHWHEEL { delta } else { -delta });
        a.panes[i].breadcrumbs.set(scroll);
        if changed {
            let (left, right) = a.pane_edges(i);
            let rect = RECT { left: a.px(left), right: a.px(right), top: a.px(y), bottom: a.px(y + 28) };
            InvalidateRect(a.hwnd, &rect, 0);
            repaint = a.hwnd;
        }
        true
    }).unwrap_or(false);
    if !repaint.is_null() {
        // Refresh the same path hit regions used by clicks, tooltips and drops
        // before another input message can target the newly visible component.
        UpdateWindow(repaint);
        state(|a| a.set_hover(a.action_at(client).cloned()));
    }
    handled
}

unsafe fn dispatch(action: Action) {
    if action == Action::Undo {
        let queued = state(|a| {
            let record = a.undo_record.take()?;
            CHROME_REPAINT.set(true);
            let ticket = a.begin_file_change();
            let pane = a.active;
            let location = a.panes[pane].location().clone();
            Some(a.renames.submit_undo(pane, location, record, ticket))
        }).flatten();
        if let Some(Err(error)) = queued {
            alert(&format!("无法开始撤回（{error}）"));
        }
        return;
    }
    if action == Action::Settings {
        let Some((hwnd, current)) = state(|a| (a.hwnd, a.settings.clone())) else {
            return;
        };
        if let Some(edited) = settings::show_settings(hwnd, &current) {
            let next = Settings::load().merge_edits(&current, edited);
            if let Err(message) = next.save() {
                alert(&message);
                return;
            }
            state(|a| {
                a.apply_preferences(next);
                notify_other_windows(a.hwnd, PREFERENCES_CHANGED);
            });
        }
        return;
    }
    if action == Action::Sidebar {
        let outcome = state(|a| {
            a.settings.sidebar_visible = !a.settings.sidebar_visible;
            a.align();
            Settings {
                sidebar_visible: a.settings.sidebar_visible,
                ..Settings::load()
            }
            .save()
        });
        if let Some(Err(e)) = outcome {
            alert(&e);
        }
        return;
    }
    if let Action::TabMenu(i) | Action::Ancestors(i) = &action {
        let i = *i;
        let Some((hwnd, labels, items, mut point)) = state(|a| {
            a.activate(i);
            let p = &a.panes[i];
            let items = if let Some(path) = p.current().trail() {
                ancestors(path)
            } else {
                vec![]
            };
            let labels = if matches!(action, Action::TabMenu(_)) {
                p.tabs
                    .iter()
                    .map(|t| full(t.location()))
                    .collect::<Vec<_>>()
            } else {
                items.iter().map(|p| p.display().to_string()).collect()
            };
            let region = a.regions.iter().find(|r| r.action == action);
            let point = region
                .map(|r| POINT {
                    x: a.px(r.x),
                    y: a.px(r.y + r.h),
                })
                .unwrap_or_default();
            (a.hwnd, labels, items, point)
        }) else {
            return;
        };
        ClientToScreen(hwnd, &mut point);
        if let Some((n, middle)) = popup(hwnd, &labels, point) {
            let target = if matches!(action, Action::TabMenu(_)) {
                Action::Tab(i, n)
            } else if let Some(p) = items.get(n) {
                Action::Path(i, p.clone())
            } else {
                return;
            };
            if middle {
                dispatch_middle(target);
            } else {
                dispatch(target);
            }
        }
        return;
    }
    state(|a| match action {
        Action::Count(n) => a.layout_count(n),
        Action::Search => a.choose_search(false),
        Action::GlobalSearch => a.choose_search(true),
        Action::ClearLocal(i) => {
            if let Some(path) = a.panes[i].location().directory().map(Path::to_owned) {
                a.navigate(i, Location::Folder(path));
            }
        }
        Action::Page(i, next) => {
            a.activate(i);
            let p = &mut a.panes[i];
            let pages = p.total.div_ceil(a.settings.page_size);
            let page = if next {
                p.page.saturating_add(1)
            } else {
                p.page.saturating_sub(1)
            };
            if page != p.page && page < pages {
                p.page = page;
                p.select_after = None;
                p.restore_view = false;
                a.refresh(i, Refresh::Update);
            }
        }
        Action::Place(n) => {
            let p = a.places[n].path.clone();
            a.navigate(a.active, Location::Folder(p));
        }
        Action::Favorite(path) => a.navigate(a.active, Location::Folder(path)),
        Action::SidebarScroll(down) => {
            let page = (a.panes_bottom() - a.panes_top() - 70).max(37);
            a.scroll_sidebar(if down { page } else { -page });
        }
        Action::Path(i, p) => a.navigate(i, Location::Folder(p)),
        Action::Focus(i) => {
            a.activate(i);
            SetFocus(a.panes[i].list);
        }
        Action::Address(i) => a.edit_address(i),
        Action::Refresh(i) => {
            a.activate(i);
            a.refresh(i, Refresh::Force);
        }
        Action::Back(i) | Action::Forward(i) => {
            a.activate(i);
            let p = &mut a.panes[i];
            let t = &mut p.tabs[p.tab];
            let changed = if matches!(action, Action::Back(_)) {
                t.back()
            } else {
                t.forward()
            };
            if changed {
                p.select_after = None;
                a.location_changed(i);
            }
        }
        Action::Up(i) => {
            if let Some(path) = a.panes[i].location().directory() {
                if let Some(parent) = path.parent() {
                    a.navigate_select(i, Location::Folder(parent.into()), Some(path.to_owned()));
                }
            }
        }
        Action::Tab(i, n) => {
            a.activate(i);
            if n < a.panes[i].tabs.len() && n != a.panes[i].tab {
                a.remember_view(i);
                a.switch_tab(i, n);
            }
        }
        Action::New(i) => {
            a.activate(i);
            a.new_tab(i, a.panes[i].location().clone());
        }
        Action::Close(i, n) => {
            a.activate(i);
            a.close_tab(i, n);
        }
        _ => {}
    });
}

unsafe fn open_item(i: usize, index: Option<usize>, reveal: bool) {
    let selected = state(|a| {
        let p = &a.panes[i];
        let index = index.or_else(|| list::selected(p.list).first().copied())?;
        let entry = p.entries.get(index)?;
        Some((entry.path.clone(), entry.directory))
    })
    .flatten();
    let Some((path, dir)) = selected else {
        return;
    };
    if reveal {
        state(|a| a.reveal(i, path));
    } else {
        archive_actions::open_path(i, path, dir);
    }
}

fn create_unique(directory: &Path, folder: bool) -> std::io::Result<PathBuf> {
    let (base, ext) = if folder {
        ("新建文件夹", "")
    } else {
        ("新建文本文档", ".txt")
    };
    for n in 0..1000u32 {
        let name = if n == 0 {
            format!("{base}{ext}")
        } else {
            format!("{base} ({n}){ext}")
        };
        let path = directory.join(name);
        let result = if folder {
            std::fs::create_dir(&path)
        } else {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map(|_| ())
        };
        match result {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "无法生成唯一的名称",
    ))
}

unsafe fn new_item(i: usize, folder: bool) {
    let Some((directory, location)) = state(|a| {
        let p = &a.panes[i];
        let directory = match p.location() {
            Location::Folder(dir) => Some(dir.clone()),
            _ => None,
        }?;
        Some((directory, p.location().clone()))
    })
    .flatten() else {
        return;
    };
    match create_unique(&directory, folder) {
        Ok(path) => {
            state(|a| {
                a.panes[i].select_after = Some(path.clone());
                a.menu_rename = Some((i, location, path));
                a.refresh(i, Refresh::Force);
            });
        }
        Err(error) => alert(&format!(
            "无法新建{}（{error}）",
            if folder { "文件夹" } else { "文件" }
        )),
    }
}

unsafe fn begin_rename(i: usize) {
    if state(|a| a.panes[i].archive_directory().is_some()) == Some(true) {
        return;
    }
    let item = state(|a| {
        let p = &a.panes[i];
        let ids = list::selected(p.list);
        (ids.len() == 1).then(|| (p.list, ids[0]))
    })
    .flatten();
    if let Some((list, id)) = item {
        SetFocus(list);
        SendMessageW(list, LVM_EDITLABELW, id, 0);
    }
}
unsafe fn rename(i: usize, info: &NMLVDISPINFOW) -> bool {
    if state(|a| a.panes[i].archive_directory().is_some()) == Some(true) {
        return false;
    }
    if info.item.pszText.is_null() {
        return false;
    }
    let name = os_from_ptr(info.item.pszText);
    let Some(old) = state(|a| {
        a.panes[i]
            .entries
            .get(info.item.iItem as usize)
            .map(|e| e.path.clone())
    })
    .flatten() else {
        return false;
    };
    let filename = Path::new(&name);
    let name_str = name.to_string_lossy();
    if filename.file_name() != Some(name.as_os_str())
        || name_str.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        || name_str.chars().any(|c| c.is_control())
        || name_str.ends_with(['.', ' '])
    {
        alert("请输入有效的文件名。");
        return false;
    }
    let destination = old.with_file_name(name);
    if old == destination {
        return false;
    }
    let queued = state(|a| {
        let location = a.panes[i].location().clone();
        let ticket = a.begin_file_change();
        let result = a.renames.submit(i, location, old, destination, ticket);
        if result.is_ok() {
            a.panes[i].renaming += 1;
            a.invalidate_footer(i);
        }
        result
    });
    if let Some(Err(error)) = queued {
        alert(&format!("无法开始重命名（{error}）"));
    }
    // The owner-data list publishes the new name when the actual move succeeds.
    false
}

unsafe fn finish_renames() {
    let replies = state(|a| a.renames.rx.try_iter().collect::<Vec<_>>()).unwrap_or_default();
    for reply in replies {
        state(|a| {
            if !reply.is_undo {
                a.panes[reply.pane].renaming = a.panes[reply.pane].renaming.saturating_sub(1);
            }
            if reply.pane < a.count {
                a.invalidate_footer(reply.pane);
            }
        });
        if let Err(error) = reply.result {
            let action = if reply.is_undo { "无法撤回" } else { "无法重命名" };
            alert(&format!("{action} {}（{error}）", reply.source.display()));
            continue;
        }
        state(|a| {
            a.finish_file_change(reply.ticket, reply.undo);
            for i in 0..a.count {
                let p = &mut a.panes[i];
                let origin = !reply.is_undo && i == reply.pane && p.location() == &reply.location;
                let folder = match p.location() {
                    Location::Folder(dir) => Some(dir.as_path()),
                    _ => None,
                };
                let restored_here = folder.is_some() && folder == reply.destination.parent();
                let affected_folder = restored_here || (folder.is_some() && folder == reply.source.parent());
                if reply.ticket == a.file_change_ticket && (origin || (reply.is_undo && restored_here && i == a.active)) {
                    let selected = p.paths();
                    if selected.is_empty() || selected.contains(&reply.source) {
                        p.select_after = Some(reply.destination.clone());
                    }
                }
                if origin || affected_folder || (reply.is_undo && p.location().is_search())
                    || p.entries.iter().any(|e| e.path == reply.source)
                {
                    a.refresh(i, Refresh::Force);
                }
            }
        });
    }
}

fn shell_directory<'a>(location: &'a Location, paths: &'a [PathBuf]) -> Option<&'a Path> {
    location.directory().or_else(|| {
        let path = paths.first()?.as_path();
        Some(path.parent().unwrap_or(path))
    })
}

unsafe fn run_shell_verb(
    i: usize,
    hwnd: HWND,
    origin: &Location,
    directory: &Path,
    paths: &[PathBuf],
    verb: &str,
) {
    if verb == "paste" && archive_actions::paste_into_folder(hwnd, i, origin, directory) {
        return;
    }
    // Clipboard verbs must land before an immediate paste reads the clipboard;
    // they only advertise data and never block on a dialog.
    if matches!(verb, "copy" | "cut") {
        let modifiers = shell::modifier_mask();
        if let Err(e) = shell::verb(hwnd as isize, directory, paths, verb, modifiers, None) {
            alert(&e);
        }
        return;
    }
    submit_shell(
        i,
        origin,
        matches!(verb, "paste" | "delete"),
        shell::worker::Job::Verb {
            directory: directory.to_owned(),
            paths: paths.to_vec(),
            verb: verb.into(),
        },
    );
}

/// Hand a Shell command to the worker apartment. The window never waits on
/// ShellExecute, property sheets, or third-party handlers.
unsafe fn submit_shell(i: usize, origin: &Location, refresh: bool, job: shell::worker::Job) {
    let modifiers = shell::modifier_mask();
    let result = state(|a| {
        if refresh {
            a.begin_file_change();
        }
        a.shell_worker
            .submit(i, origin.clone(), refresh, job, modifiers)
    });
    if let Some(Err(error)) = result {
        alert(&error);
    }
}

unsafe fn open_shell_file(i: usize, path: PathBuf) {
    let Some(origin) = state(|a| a.panes[i].location().clone()) else {
        return;
    };
    submit_shell(i, &origin, false, shell::worker::Job::Open { path });
}

unsafe fn refresh_menu_origin(i: usize, origin: &Location) {
    state(|a| {
        if i < a.count && a.panes[i].location() == origin {
            a.refresh(i, Refresh::Force);
        }
    });
}

unsafe fn shortcut_verb(i: usize, verb: &str) {
    let Some((hwnd, location, paths)) = state(|a| {
        let p = &a.panes[i];
        let paths = if verb == "paste" {
            Vec::new()
        } else {
            p.paths()
        };
        (a.hwnd, p.location().clone(), paths)
    }) else {
        return;
    };
    if paths.is_empty() && verb != "paste" {
        return;
    }
    if let Some((file, directory)) = state(|a| {
        a.panes[i]
            .archive_directory()
            .map(|(f, d)| (f.to_owned(), d.to_owned()))
    })
    .flatten()
    {
        archive_actions::verb(hwnd, i, &file, &directory, &paths, verb);
        return;
    }
    if let Some(dir) = shell_directory(&location, &paths) {
        run_shell_verb(i, hwnd, &location, dir, &paths, verb);
    }
}

unsafe fn menu_click(list: HWND, point: &mut POINT) -> Option<usize> {
    if point.x == -1 && point.y == -1 {
        let focused = SendMessageW(
            list,
            LVM_GETNEXTITEM,
            usize::MAX,
            (LVNI_FOCUSED | LVNI_SELECTED) as _,
        );
        let index = if focused >= 0 {
            focused
        } else {
            SendMessageW(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as _)
        };
        let mut rect = RECT::default();
        if index >= 0 {
            SendMessageW(
                list,
                LVM_GETITEMRECT,
                index as usize,
                &mut rect as *mut _ as _,
            );
        }
        *point = POINT {
            x: rect.left + 24,
            y: rect.top.max(22) + 8,
        };
        ClientToScreen(list, point);
        return usize::try_from(index).ok();
    }
    let mut client = *point;
    ScreenToClient(list, &mut client);
    let hit = list::hit(list, client.x, client.y);
    if let Some(index) = hit {
        if SendMessageW(list, LVM_GETITEMSTATE, index, LVIS_SELECTED as _) == 0 {
            list::clear_selection(list);
            list::select(list, index);
        }
    } else {
        list::clear_selection(list);
    }
    hit
}

unsafe fn file_context_menu(i: usize, mut point: POINT) {
    use crate::file_menu::{self, Command};
    let Some((hwnd, list)) = state(|a| {
        a.activate(i);
        (a.hwnd, a.panes[i].list)
    }) else {
        return;
    };
    let clicked = menu_click(list, &mut point);
    if archive_actions::menu(i, point, clicked) {
        return;
    }
    // TrackPopupMenu dispatches messages. Capture actual paths before a file notification can reorder rows.
    let Some((location, paths, reveal, context, hidden, enabled)) = state(|a| {
        let p = &a.panes[i];
        let item = clicked.and_then(|index| p.entries.get(index));
        let selected = list::selected(p.list);
        let rows: Vec<_> = selected.iter().filter_map(|&n| p.entries.get(n)).collect();
        let paths: Vec<_> = rows.iter().map(|e| e.path.clone()).collect();
        let single_folder = paths.len() == 1 && item.is_some_and(|e| e.directory);
        let reveal = item
            .filter(|e| !matches!(p.location(), Location::Folder(_)) && e.path.parent().is_some())
            .map(|e| e.path.clone());
        let context = file_menu::Context {
            count: paths.len(),
            single_folder,
            single_archive: paths.len() == 1
                && !single_folder
                && crate::archive::supported(&paths[0]),
            can_reveal: reveal.is_some(),
            has_directory: p.location().directory().is_some(),
            can_create: matches!(p.location(), Location::Folder(_)),
            favorite: single_folder && a.is_favorite(&paths[0]),
            targets: a.other_targets(i),
            all_folders: !rows.is_empty() && rows.iter().all(|e| e.directory),
            all_files: !rows.is_empty() && rows.iter().all(|e| !e.directory),
        };
        (
            p.location().clone(),
            paths,
            reveal,
            context,
            a.settings.hidden_menu_commands,
            a.settings.menu_extensions.clone(),
        )
    }) else {
        return;
    };
    let Some(choice) = file_menu::show(
        hwnd,
        point,
        context,
        hidden,
        &enabled,
        shell_directory(&location, &paths),
        &paths,
    ) else {
        return;
    };
    let command = match choice {
        file_menu::Choice::Command(cmd) => cmd,
        file_menu::Choice::OpenIn(target) => {
            if let [path] = paths.as_slice() {
                state(|a| {
                    let destination = a.open_target(target);
                    a.navigate(destination, Location::Folder(path.clone()));
                });
            }
            return;
        }
        file_menu::Choice::OpenWith(app) => {
            if let [path] = paths.as_slice() {
                match app {
                    Some(app) => submit_shell(
                        i,
                        &location,
                        false,
                        shell::worker::Job::OpenWith {
                            command: app.command,
                            path: path.clone(),
                        },
                    ),
                    None => {
                        if let Some(directory) = shell_directory(&location, &paths) {
                            submit_shell(
                                i,
                                &location,
                                false,
                                shell::worker::Job::Verb {
                                    directory: directory.to_owned(),
                                    paths: paths.clone(),
                                    verb: "openas".into(),
                                },
                            );
                        }
                    }
                }
            }
            return;
        }
        file_menu::Choice::Extension(Ok(call)) => {
            submit_shell(i, &location, true, shell::worker::Job::Marshalled(call));
            return;
        }
        file_menu::Choice::Extension(Err(error)) => {
            alert(&error);
            return;
        }
    };
    if command == Command::Refresh {
        refresh_menu_origin(i, &location);
        return;
    }
    let Some(directory) = shell_directory(&location, &paths) else {
        return;
    };
    let command = if command == Command::System {
        match shell::context_menu(
            hwnd as isize,
            directory,
            &paths,
            context.can_reveal,
            point.x,
            point.y,
        ) {
            Ok(shell::MenuAction::Reveal) => Command::Reveal,
            // The Shell confirmed that this is a directory. An Everything result's
            // cached type can be older than the file currently at the same path.
            Ok(shell::MenuAction::Open) => {
                if let [folder] = paths.as_slice() {
                    dispatch(Action::Path(i, folder.clone()));
                }
                return;
            }
            Ok(shell::MenuAction::Rename) => Command::Rename,
            Ok(shell::MenuAction::Invoke(call)) => {
                submit_shell(i, &location, true, shell::worker::Job::Marshalled(call));
                return;
            }
            Ok(shell::MenuAction::Changed) => {
                state(|a| a.begin_file_change());
                refresh_menu_origin(i, &location);
                return;
            }
            Ok(shell::MenuAction::None) => return,
            Err(error) => {
                alert(&error);
                return;
            }
        }
    } else {
        command
    };
    match command {
        Command::Reveal => {
            if let Some(path) = reveal {
                state(|a| a.reveal(i, path));
            }
        }
        Command::Open => {
            if let [path] = paths.as_slice() {
                archive_actions::open_path(i, path.clone(), context.single_folder);
            }
        }
        Command::OpenInNewTab => {
            if let [path] = paths.as_slice() {
                state(|a| a.background_tab(i, Location::Folder(path.clone()), None));
            }
        }
        Command::ToggleFavorite => {
            if let [path] = paths.as_slice() {
                if let Some(Err(error)) = state(|a| a.set_favorite(path, !context.favorite)) {
                    alert(&error);
                }
            }
        }
        Command::Rename => {
            if let [path] = paths.as_slice() {
                state(|a| a.menu_rename = Some((i, location, path.clone())));
                PostMessageW(hwnd, RENAME_ITEM, 0, 0);
            }
        }
        Command::CopyPath => {
            let result = if paths.is_empty() {
                shell::copy_path_text(hwnd, directory)
            } else {
                shell::copy_paths_text(hwnd, &paths)
            };
            if let Err(error) = result {
                alert(&error);
            }
        }
        Command::Paste => {
            let destination = if context.single_folder {
                paths[0].as_path()
            } else {
                directory
            };
            run_shell_verb(i, hwnd, &location, destination, &[], "paste");
        }
        Command::Properties if paths.is_empty() => {
            let folder = directory.to_owned();
            run_shell_verb(
                i,
                hwnd,
                &location,
                directory,
                std::slice::from_ref(&folder),
                "properties",
            );
        }
        Command::Cut | Command::Copy | Command::Delete | Command::Properties => {
            let verb = match command {
                Command::Cut => "cut",
                Command::Copy => "copy",
                Command::Delete => "delete",
                _ => "properties",
            };
            run_shell_verb(i, hwnd, &location, directory, &paths, verb);
        }
        Command::NewFolder => new_item(i, true),
        Command::NewFile => new_item(i, false),
        Command::CopyName => {
            if let Err(error) = shell::copy_names_text(hwnd, &paths) {
                alert(&error);
            }
        }
        Command::OpenTerminal => {
            if let Err(error) = shell::open_terminal(directory) {
                alert(&error);
            }
        }
        Command::Refresh | Command::System | Command::OpenOther | Command::OpenWith => {}
    }
}

fn message_point(l: LPARAM) -> POINT {
    POINT {
        x: l as i16 as i32,
        y: (l >> 16) as i16 as i32,
    }
}

unsafe fn list_tab_target(pane: &Pane, l: LPARAM) -> Option<(PathBuf, Option<PathBuf>)> {
    let point = message_point(l);
    let mut bounds = RECT::default();
    GetClientRect(pane.list, &mut bounds);
    if PtInRect(&bounds, point) == 0 {
        return None;
    }
    let row = list::hit(pane.list, point.x, point.y)?;
    let entry = pane.entries.get(row)?;
    let browsable = entry.directory
        || (pane.archive_directory().is_none() && crate::archive::supported(&entry.path));
    if browsable
        && (!pane.location().is_search()
            || list::parent_link_at(pane.list, point, &pane.entries).is_none())
    {
        Some((entry.path.clone(), None))
    } else {
        Some((entry.path.parent()?.to_owned(), Some(entry.path.clone())))
    }
}

unsafe extern "system" fn list_proc(
    h: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _id: usize,
    i: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL if chrome_wheel(msg, w, l) => return 0,
        WM_LBUTTONDBLCLK
            if w & (MK_SHIFT | MK_CONTROL) as usize == 0 && GetKeyState(VK_MENU as _) >= 0 =>
        {
            let point = message_point(l);
            if list::is_background(h, point) {
                // A single click on a search result's parent link may already have changed tabs.
                if state(|a| a.takes_parent_link_double_click(i)) == Some(false) {
                    dispatch(Action::Up(i));
                }
                return 0;
            }
        }
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => {
            let pressed = state(|a| {
                let p = &mut a.panes[i];
                p.middle_target = list_tab_target(p, l);
                p.middle_target.is_some()
            });
            if pressed == Some(true) {
                SetCapture(h);
            }
            return 0;
        }
        WM_MBUTTONUP => {
            let pressed = state(|a| a.panes[i].middle_target.take()).flatten();
            if let Some(pressed) = pressed.filter(|_| GetCapture() == h) {
                ReleaseCapture();
                state(|a| {
                    if i < a.count && list_tab_target(&a.panes[i], l).as_ref() == Some(&pressed) {
                        let (folder, reveal) = pressed;
                        a.background_tab(i, Location::Folder(folder), reveal);
                    }
                });
            }
            return 0;
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            let pressed = state(|a| a.panes[i].middle_target.take().is_some());
            if msg == WM_CANCELMODE && pressed == Some(true) && GetCapture() == h {
                ReleaseCapture();
            }
        }
        WM_SETCURSOR if w == h as usize && l as u16 == HTCLIENT as u16 => {
            let link = state(|a| {
                let p = &a.panes[i];
                if !p.location().is_search() {
                    return false;
                }
                let mut point = POINT::default();
                GetCursorPos(&mut point);
                ScreenToClient(h, &mut point);
                list::parent_link_at(h, point, &p.entries).is_some()
            })
            .unwrap_or(false);
            if link {
                SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                return 1;
            }
        }
        WM_CTLCOLORSTATIC => {
            let dark = NATIVE_DARK.get();
            let dc = w as HDC;
            let bg = list::background(dark);
            SetBkColor(dc, bg);
            SetTextColor(dc, list::foreground(dark));
            SetDCBrushColor(dc, bg);
            return GetStockObject(DC_BRUSH) as isize;
        }
        WM_CONTEXTMENU
            if w as HWND == h || state(|a| a.panes[i].empty == w as HWND) == Some(true) =>
        {
            file_context_menu(i, message_point(l));
            return 0;
        }
        WM_SETFOCUS => {
            if let Some(parent) = state(|a| a.hwnd) {
                PostMessageW(parent, FOCUS_PANE, i, 0);
            }
        }
        WM_XBUTTONUP => {
            dispatch(if (w >> 16) == 1 {
                Action::Back(i)
            } else {
                Action::Forward(i)
            });
            return 1;
        }
        _ => {}
    }
    DefSubclassProc(h, msg, w, l)
}

unsafe fn notify(lp: LPARAM) -> LRESULT {
    if let Some(result) = list::render_notification(lp) {
        return result;
    }
    let hdr = &*(lp as *const NMHDR);
    if hdr.code == TTN_GETDISPINFOW {
        state(|a| {
            if hdr.hwndFrom == a.tips {
                if let Some(region) = hdr.idFrom.checked_sub(1).and_then(|id| a.regions.get(id)) {
                    a.tip_text = wide(&a.hint(&region.action));
                    (*(lp as *mut NMTTDISPINFOW)).lpszText = a.tip_text.as_mut_ptr();
                }
            }
        });
        return 0;
    }
    let Some(i) = state(|a| a.panes.iter().position(|p| p.list == hdr.hwndFrom)).flatten() else {
        return 0;
    };
    match hdr.code {
        LVN_BEGINDRAG => {
            let row = (*(lp as *const NMLISTVIEW)).iItem;
            let source = state(|a| {
                let pane = &a.panes[i];
                let n = usize::try_from(row).ok()?;
                let entry = pane.entries.get(n)?;
                let paths = if SendMessageW(pane.list, LVM_GETITEMSTATE, n, LVIS_SELECTED as _) != 0 {
                    pane.paths()
                } else {
                    vec![entry.path.clone()]
                };
                let archive = pane.archive_directory().map(|(file, _)| file.to_owned());
                let picture = file_drag::DragPicture::new(pane.list, entry, paths.len(), a.dark);
                Some((pane.list, paths, archive, picture, pane.location().clone(), a.file_change_ticket))
            }).flatten();
            if let Some((hwnd, paths, archive, picture, origin, previous_ticket)) = source {
                let ordinary = archive.is_none();
                match file_drag::begin(hwnd, paths, archive, picture) {
                    Ok(true) => {
                        state(|a| {
                            if a.file_change_ticket == previous_ticket {
                                a.begin_file_change();
                            }
                        });
                        if ordinary {
                            refresh_menu_origin(i, &origin);
                        }
                    }
                    Err(e) => alert(&e),
                    _ => {}
                }
            }
            0
        }
        NM_CLICK => {
            let item = &*(lp as *const NMITEMACTIVATE);
            if item.uKeyFlags & (LVKF_ALT | LVKF_SHIFT | LVKF_CONTROL) == 0 {
                state(|a| {
                    let p = &a.panes[i];
                    if p.location().is_search() {
                        if let Some(n) = list::parent_link_at(p.list, item.ptAction, &p.entries) {
                            a.clicked_parent = Some((i, p.entries[n].path.clone()));
                            a.last_parent_click = Some((i, GetMessageTime() as u32));
                            PostMessageW(a.hwnd, OPEN_PARENT, 0, 0);
                        }
                    }
                });
            }
            0
        }
        NM_DBLCLK => {
            let item = &*(lp as *const NMITEMACTIVATE);
            let link_double_click = state(|a| a.takes_parent_link_double_click(i)).unwrap_or(false);
            if item.iItem >= 0 && !link_double_click {
                PostMessageW(GetParent(hdr.hwndFrom), OPEN_ITEM, i, item.iItem as _);
            }
            0
        }
        LVN_COLUMNCLICK => {
            let col = (*(lp as *const NMLISTVIEW)).iSubItem;
            if let Some(key) = SortKey::ALL.get(col as usize).copied() {
                state(|a| {
                    a.activate(i);
                    let p = &mut a.panes[i];
                    p.desc = if p.key == key {
                        !p.desc
                    } else {
                        matches!(key, SortKey::Size | SortKey::Modified | SortKey::Created | SortKey::Accessed)
                    };
                    p.key = key;
                    p.page = 0;
                    a.refresh(i, Refresh::Update);
                    a.pane_columns(i);
                });
            }
            0
        }
        LVN_ITEMCHANGED | LVN_ODSTATECHANGED => {
            state(|a| a.invalidate_footer(i));
            0
        }
        LVN_ENDLABELEDITW => rename(i, &*(lp as *const NMLVDISPINFOW)) as _,
        LVN_ODFINDITEMW => {
            let f = &*(lp as *const NMLVFINDITEMW);
            if f.lvfi.psz.is_null() {
                return -1;
            }
            let prefix = os_from_ptr(f.lvfi.psz).to_string_lossy().to_lowercase();
            state(|a| {
                let entries = &a.panes[i].entries;
                let start = (f.iStart.max(0) as usize).min(entries.len());
                (start..entries.len())
                    .chain(0..start)
                    .find(|&n| entries[n].name.to_lowercase().starts_with(&prefix))
                    .map_or(-1, |n| n as isize)
            })
            .unwrap_or(-1)
        }
        _ => 0,
    }
}
unsafe fn key(msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    if msg.wParam == VK_ESCAPE as usize
        && state(|a| {
            if !a.cancel_tab_drag() {
                return false;
            }
            a.cancelled_tab_click = true;
            true
        }) == Some(true)
    {
        ReleaseCapture();
        return true;
    }
    if state(|a| a.dragging_tab()) == Some(true) {
        // The gesture owns ordinary input. Windows still handles system keys such as Alt+F4.
        return msg.message == WM_KEYDOWN;
    }
    let Some((i, search, address, list, tab, ntabs)) = state(|a| {
        let p = &a.panes[a.active];
        (a.active, a.search, a.address, p.list, p.tab, p.tabs.len())
    }) else {
        return false;
    };
    let k = msg.wParam as u16;
    let focus = GetFocus();
    let ctrl = GetKeyState(VK_CONTROL as _) < 0;
    let alt = GetKeyState(VK_MENU as _) < 0;
    let shift = GetKeyState(VK_SHIFT as _) < 0;
    if SendMessageW(list, LVM_GETEDITCONTROL, 0, 0) as HWND == focus && !focus.is_null() {
        return false;
    }
    if ctrl {
        match k {
            0x4c => dispatch(Action::Address(i)),
            0x46 => dispatch(if shift {
                Action::GlobalSearch
            } else {
                Action::Search
            }),
            0x42 => dispatch(Action::Sidebar),
            VK_OEM_COMMA => dispatch(Action::Settings),
            0x5a if !alt && !shift && focus != search && focus != address => dispatch(Action::Undo),
            VK_PRIOR | VK_NEXT => dispatch(Action::Page(i, k == VK_NEXT)),
            0x54 => dispatch(Action::New(i)),
            0x57 => dispatch(Action::Close(i, tab)),
            VK_TAB => dispatch(Action::Tab(
                i,
                (tab + if shift { ntabs - 1 } else { 1 }) % ntabs,
            )),
            0x31..=0x33 => dispatch(Action::Count((k - 0x30) as usize)),
            VK_RETURN if focus == list => open_item(i, None, true),
            0x41 if focus == list => {
                let item = LVITEMW {
                    stateMask: LVIS_SELECTED,
                    state: LVIS_SELECTED,
                    ..Default::default()
                };
                SendMessageW(list, LVM_SETITEMSTATE, usize::MAX, &item as *const _ as _);
            }
            0x43 if shift && focus == list => {
                if let Some((hwnd, paths)) = state(|a| (a.hwnd, a.panes[i].paths())) {
                    if !paths.is_empty() {
                        if let Err(error) = shell::copy_paths_text(hwnd, &paths) {
                            alert(&error);
                        }
                    }
                }
            }
            0x4e if shift && focus == list => new_item(i, true),
            0x43 | 0x58 | 0x56 if focus == list => shortcut_verb(
                i,
                match k {
                    0x43 => "copy",
                    0x58 => "cut",
                    _ => "paste",
                },
            ),
            _ => return false,
        }
        return true;
    }
    if alt {
        match k {
            VK_LEFT => dispatch(Action::Back(i)),
            VK_RIGHT => dispatch(Action::Forward(i)),
            VK_UP => dispatch(Action::Up(i)),
            VK_RETURN if focus == list => shortcut_verb(i, "properties"),
            _ => return false,
        }
        return true;
    }
    if focus == search || focus == address {
        match k {
            VK_RETURN => {
                let value = editor_text(focus);
                if focus == search {
                    let query = value.to_string_lossy().trim().to_owned();
                    state(|a| a.submit_search(i, query));
                } else if !value.is_empty() {
                    let mut path = PathBuf::from(value);
                    if !path.is_absolute() {
                        if let Some(dir) =
                            state(|a| a.panes[i].location().directory().map(Path::to_owned))
                                .flatten()
                        {
                            path = dir.join(path);
                        }
                    }
                    match std::path::absolute(path) {
                        Ok(path) => dispatch(Action::Path(i, path)),
                        Err(error) => alert(&error.to_string()),
                    }
                }
                true
            }
            VK_ESCAPE | VK_TAB => {
                state(|a| {
                    a.end_edit();
                    a.sync_search();
                    SetFocus(list);
                });
                true
            }
            _ => false,
        }
    } else {
        match k {
            VK_RETURN if focus == list => open_item(i, None, false),
            VK_F5 => dispatch(Action::Refresh(i)),
            VK_BACK => dispatch(Action::Back(i)),
            VK_F2 if focus == list => begin_rename(i),
            VK_DELETE if focus == list => shortcut_verb(i, "delete"),
            VK_TAB | VK_F6 => {
                if let Some(next) = state(|a| {
                    let pos = a.visible_panes().position(|id| id == i).unwrap_or(0);
                    let next = (pos + if shift { a.count - 1 } else { 1 }) % a.count;
                    a.visible_panes().nth(next).unwrap_or(i)
                }) {
                    dispatch(Action::Focus(next));
                }
            }
            _ => return false,
        }
        true
    }
}
unsafe extern "system" fn window(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    if msg == archive_actions::DONE {
        archive_actions::finish();
        return 0;
    }
    if msg == WM_NOTIFY {
        return notify(l);
    }
    if let Some(result) = crate::frame::handle(hwnd, msg, w, l, |x, y| {
        state(|a| {
            let (x, y) = (a.logical(x), a.logical(y));
            a.regions
                .iter()
                .any(|r| r.contains(x, y) && !matches!(r.action, Action::Focus(_)))
        })
        .unwrap_or(false)
    }) {
        return result;
    }
    match msg {
        PREFERENCES_CHANGED => {
            state(|a| a.apply_preferences(Settings::load()));
            return 0;
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => {
            state(|a| {
                if a.settings.is_dark() != a.dark {
                    a.apply_theme();
                    a.align();
                }
            });
        }
        WM_DRAWITEM
            if l != 0
                && crate::frame::draw_button(
                    hwnd,
                    &*(l as *const DRAWITEMSTRUCT),
                    NATIVE_DARK.get(),
                ) =>
        {
            return 1
        }
        WM_COMMAND if crate::frame::button_command(hwnd, w, l as HWND) => return 0,
        WM_CTLCOLOREDIT => {
            let dark = NATIVE_DARK.get();
            let dc = w as HDC;
            let bg = chrome::input_background(dark);
            SetBkColor(dc, bg);
            SetTextColor(dc, chrome::text_color(dark));
            SetDCBrushColor(dc, bg);
            return GetStockObject(DC_BRUSH) as isize;
        }
        WM_PAINT => {
            if state(chrome_paint).is_none() {
                // Some native controls synchronously paint their parent during
                // layout. Replay the invalidation after the outer state change.
                ValidateRect(hwnd, null());
                CHROME_REPAINT.set(true);
            }
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_SIZE => {
            if w != SIZE_MINIMIZED as usize {
                state(|a| a.align());
            }
            return 0;
        }
        WM_COMMAND if (w as u32 >> 16) == EN_KILLFOCUS && w as u16 == 101 => {
            state(|a| a.end_edit());
            return 0;
        }
        WM_DPICHANGED => {
            state(|a| {
                a.dpi = (w & 0xffff) as u32;
                let new = Fonts::new(a.dpi);
                for child in [a.search, a.address]
                    .into_iter()
                    .chain(a.panes.iter().flat_map(|p| [p.list, p.empty]))
                {
                    SendMessageW(child, WM_SETFONT, new.body as _, 1);
                }
                for button in a.caption_buttons {
                    SendMessageW(button, WM_SETFONT, new.icon as _, 1);
                }
                a.fonts = new;
            });
            let q = &*(l as *const RECT);
            SetWindowPos(
                hwnd,
                null_mut(),
                q.left,
                q.top,
                q.right - q.left,
                q.bottom - q.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            return 0;
        }
        WM_GETMINMAXINFO => {
            let scale = GetDpiForWindow(hwnd).max(96) as i32;
            let data = &mut *(l as *mut MINMAXINFO);
            data.ptMinTrackSize = POINT {
                x: 760 * scale / 96,
                y: 430 * scale / 96,
            };
            return 0;
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if state(|a| {
                a.cancelled_tab_click = false;
                a.undo_pressed = None;
                if a.action_at(message_point(l)) == Some(&Action::Undo) && a.undo_record.is_some() {
                    a.undo_pressed = Some(a.file_change_ticket);
                    return true;
                }
                a.start_drag(message_point(l))
            }) == Some(true)
            {
                SetCapture(hwnd);
                return 0;
            }
        }
        WM_LBUTTONUP => {
            let undo_press = state(|a| {
                let ticket = a.undo_pressed.take()?;
                Some(ticket == a.file_change_ticket && a.action_at(message_point(l)) == Some(&Action::Undo))
            }).flatten();
            if let Some(invoke) = undo_press {
                if GetCapture() == hwnd {
                    ReleaseCapture();
                }
                if invoke {
                    dispatch(Action::Undo);
                }
                return 0;
            }
            if tabs::drop_tab(hwnd, message_point(l))
                || state(|a| std::mem::take(&mut a.cancelled_tab_click)) == Some(true)
            {
                return 0;
            }
            if let Some(action) = state(|a| a.action_at(message_point(l)).cloned()).flatten() {
                if action != Action::Undo {
                    dispatch(action);
                }
            }
            return 0;
        }
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => {
            let pressed = state(|a| {
                a.middle_pressed = a
                    .action_at(message_point(l))
                    .and_then(|hit| a.middle_action(hit));
                a.middle_pressed.is_some()
            });
            if pressed == Some(true) {
                SetCapture(hwnd);
            }
            return 0;
        }
        WM_MBUTTONUP => {
            let target = state(|a| {
                let pressed = a.middle_pressed.take()?;
                let released = a
                    .action_at(message_point(l))
                    .and_then(|hit| a.middle_action(hit));
                (released.as_ref() == Some(&pressed)).then_some(pressed)
            })
            .flatten();
            if GetCapture() == hwnd {
                ReleaseCapture();
                if let Some(target) = target {
                    state(|a| a.apply_middle(target));
                }
            }
            return 0;
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            state(|a| {
                a.middle_pressed = None;
                a.undo_pressed = None;
                if a.cancel_tab_drag() {
                    a.cancelled_tab_click = true;
                }
            });
        }
        WM_XBUTTONUP => {
            if let Some(i) = state(|a| a.active) {
                dispatch(if w >> 16 == 1 {
                    Action::Back(i)
                } else {
                    Action::Forward(i)
                })
            }
            return 1;
        }
        WM_MOUSEMOVE => {
            state(|a| {
                if a.update_drag(message_point(l)) {
                    return;
                }
                let hit = a.action_at(message_point(l)).cloned();
                a.set_hover(hit);
                if a.hover.is_some() && !matches!(a.hover, Some(Action::Focus(_))) {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                }
                if !a.tracking_mouse {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as _,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    a.tracking_mouse = TrackMouseEvent(&mut track) != 0;
                }
            });
            return 0;
        }
        0x02a3 => {
            state(|a| {
                a.tracking_mouse = false;
                a.set_hover(None);
            });
            return 0;
        }
        WM_CONTEXTMENU => {
            let screen = message_point(l);
            if w as HWND == hwnd && l != -1 && show_sidebar_folder_menu(hwnd, screen) {
                return 0;
            }
            if w as HWND == hwnd
                && l != -1
                && (tabs::show_tab_menu(hwnd, screen) || show_address_menu(hwnd, screen))
            {
                return 0;
            }
            if let Some(i) = state(|a| a.panes.iter().position(|p| p.list == w as HWND)).flatten() {
                file_context_menu(i, screen);
                return 0;
            }
        }
        WM_TIMER => {
            state(|a| a.expire_transfers());
            state(|a| a.autosave_session());
            if IsIconic(hwnd) != 0 {
                return 0;
            }
            state(|a| {
                for i in 0..a.count {
                    let p = &a.panes[i];
                    if !p.pending
                        && p.watch.as_ref().is_some_and(Watch::changed)
                        && SendMessageW(p.list, LVM_GETEDITCONTROL, 0, 0) == 0
                    {
                        a.refresh(i, Refresh::Update);
                    }
                }
                a.tick_timestamps();
            });
            return 0;
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL if chrome_wheel(msg, w, l) => return 0,
        crate::favorites::CHANGED => {
            if let Ok(folders) = crate::favorites::load() {
                state(|a| {
                    if folders != a.favorites.paths {
                        a.favorites = crate::favorites::Favorites::new(folders);
                        a.sidebar_offset = a
                            .sidebar_offset
                            .min(chrome::SidebarLayout::new(a).max_scroll);
                        a.invalidate_sidebar();
                    }
                });
            }
            return 0;
        }
        loader::READY => {
            state(|a| a.finish(w));
            return 0;
        }
        file_actions::RENAMED => {
            finish_renames();
            return 0;
        }
        shell::worker::DONE => {
            let reply = unsafe { Box::from_raw(l as *mut shell::worker::Reply) };
            match reply.result {
                Err(error) => alert(&error),
                Ok(()) if reply.refresh => refresh_menu_origin(reply.pane, &reply.origin),
                Ok(()) => {}
            }
            return 0;
        }
        loader::INDEXING => {
            state(|a| {
                if let Some(p) = a.panes.get_mut(w) {
                    if p.pending && p.generation == l as u64 {
                        p.indexing = true;
                        p.update_empty();
                        if w < a.count {
                            a.invalidate_footer(w);
                        }
                    }
                }
            });
            return 0;
        }
        OPEN_ITEM => {
            open_item(w, Some(l as usize), false);
            return 0;
        }
        OPEN_PARENT => {
            state(|a| {
                if let Some((pane, path)) = a.clicked_parent.take() {
                    a.reveal(pane, path);
                }
            });
            return 0;
        }
        RENAME_ITEM => {
            let target = state(|a| {
                let (i, location, path) = a.menu_rename.take()?;
                let pane = &a.panes[i];
                if i >= a.count || pane.location() != &location {
                    return None;
                }
                let index = pane.entries.iter().position(|entry| entry.path == path)?;
                Some((pane.list, index))
            })
            .flatten();
            if let Some((list, index)) = target {
                SetFocus(list);
                list::clear_selection(list);
                list::select(list, index);
                SendMessageW(list, LVM_EDITLABELW, index, 0);
            }
            return 0;
        }
        FOCUS_PANE => {
            state(|a| {
                if a.panes[w].list == GetFocus() {
                    a.activate(w);
                }
            });
            return 0;
        }
        tabs::DETACHED => {
            if state(|a| {
                let failed = a.finish_detach(w, l != 0);
                a.resume_close_after_transfer();
                failed
            }) == Some(true) {
                alert("无法创建独立窗口，原标签页已保留。");
            }
            return 0;
        }
        floating::APPLY => {
            floating::apply(hwnd);
            return 0;
        }
        floating::MOVE_FRAME => {
            floating::move_frame(hwnd);
            return 0;
        }
        tabs::PROBE
        | tabs::CLEAR_GAP
        | tabs::TAKE_SHARED
        | tabs::COMMIT
        | tabs::CLAIM
        | tabs::RESULT
        | WM_COPYDATA => {
            if let Some(result) = tabs::dock_message(hwnd, msg, w, l) {
                return result;
            }
        }
        WM_CLOSE => {
            let waiting = state(|a| {
                a.clear_dock_view();
                a.cancel_tab_drag();
                a.close_after_transfer = !a.lifted_tabs.is_empty() || !a.outgoing_tabs.is_empty();
                a.close_after_transfer
            });
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            if waiting == Some(true) {
                return 0;
            }
            if let Some(Err(error)) = state(|a| {
                a.session_saver.drain();
                a.save_session()
            }) {
                alert(&format!("无法保存本次打开的标签页（{error}）"));
            }
        }
        WM_ENDSESSION if w != 0 => {
            state(|a| {
                a.clear_dock_view();
                a.cancel_tab_drag();
                a.session_saver.drain();
                a.save_session()
            });
            return 0;
        }
        WM_DESTROY => {
            state(|a| file_drop::revoke(a));
            state(|a| a.cancel_tab_drag());
            KillTimer(hwnd, 1);
            PostQuitMessage(0);
            return 0;
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, w, l)
}
fn chrome_paint(app: &mut App) {
    unsafe {
        chrome::paint(app);
    }
}

pub unsafe fn run() -> Result<(), String> {
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let _ = std::thread::Builder::new()
        .name("Locus menu discovery".into())
        .spawn(crate::extensions::installed);
    let result = run_window(None, |hwnd| present_window(hwnd));
    tabs::wait_for_windows();
    result
}

unsafe fn present_window(hwnd: HWND) {
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    state(|a| SetFocus(a.panes[a.active].list));
}

unsafe fn run_window(
    detached: Option<(PaneTab, POINT)>,
    ready: impl FnOnce(HWND),
) -> Result<(), String> {
    let requested = if detached.is_none() && !cfg!(test) {
        std::env::args_os()
            .nth(1)
            .and_then(|p| std::path::absolute(p).ok())
    } else {
        None
    };
    // Tests that exercise persistence pass a private path to the same window lifecycle.
    let path = if cfg!(test) {
        None
    } else {
        session::default_path()
    };
    run_window_with_session(detached, requested, path, ready)
}

unsafe fn run_window_with_session(
    detached: Option<(PaneTab, POINT)>,
    requested: Option<PathBuf>,
    session_path: Option<PathBuf>,
    ready: impl FnOnce(HWND),
) -> Result<(), String> {
    let ole = OleInitialize(null());
    if ole < 0 {
        return Err(format!("无法初始化 Windows Shell（0x{:08X}）", ole as u32));
    }
    struct Ole;
    impl Drop for Ole {
        fn drop(&mut self) {
            unsafe {
                OleUninitialize();
            }
        }
    }
    let _ole = Ole;
    InitCommonControlsEx(&INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
        dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
    });
    let instance = GetModuleHandleW(null());
    let class = w!("Locus.FileBrowser");
    let wc = WNDCLASSW {
        style: CS_DBLCLKS,
        lpfnWndProc: Some(window),
        hInstance: instance,
        lpszClassName: class,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hIcon: LoadIconW(instance, 2usize as _),
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let mut area = RECT::default();
    if let Some((_, point)) = detached.as_ref() {
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as _,
            ..Default::default()
        };
        if GetMonitorInfoW(
            MonitorFromPoint(*point, MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        ) != 0
        {
            area = monitor.rcWork;
        }
    }
    if area.right <= area.left {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0);
    }
    let scale = GetDpiForSystem().max(96) as i32;
    let width =
        ((if detached.is_some() { 1000 } else { 1370 }) * scale / 96).min(area.right - area.left);
    let height = (845 * scale / 96).min(area.bottom - area.top);
    let (x, y) = if let Some((_, point)) = detached.as_ref() {
        (
            (point.x - 72 * scale / 96).clamp(area.left, area.right - width),
            (point.y - 36 * scale / 96).clamp(area.top, area.bottom - height),
        )
    } else {
        (
            area.left + (area.right - area.left - width) / 2,
            area.top + (area.bottom - area.top - height) / 2,
        )
    };
    let hwnd = CreateWindowExW(
        0,
        class,
        w!("Locus · 文件浏览器"),
        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        x,
        y,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if hwnd.is_null() {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let initial = match detached.as_ref() {
        Some((tab, _)) => tab.location().directory().map(Path::to_owned),
        None => requested.clone(),
    }
    .or_else(|| known(&FOLDERID_Profile))
    .unwrap_or_else(|| PathBuf::from("C:\\"));
    let mut app = App::new(hwnd, initial);
    if app.panes.iter().any(|p| p.list.is_null())
        || app.search.is_null()
        || app.address.is_null()
        || app.caption_buttons.iter().any(|h| h.is_null())
    {
        DestroyWindow(hwnd);
        return Err("无法创建原生窗口控件".into());
    }
    if detached.is_none() {
        if let Some(saved) = session_path
            .as_deref()
            .and_then(|path| Session::load_from(path).ok().flatten())
        {
            app.restore_session(saved, requested);
        }
    }
    app.session_path = session_path;
    if let Err(e) = file_drop::register(&app) {
        DestroyWindow(hwnd);
        return Err(format!("无法启用文件拖放（{e}）"));
    }
    let bottom = app.settings.toolbar_at_bottom;
    APP.with(|slot| *slot.borrow_mut() = Some(app));
    crate::frame::set_toolbar_position(hwnd, bottom);
    state(|a| {
        a.apply_theme();
        if let Some((tab, _)) = detached {
            a.count = 1;
            a.panes[0].tabs[0] = tab;
            a.align();
            a.switch_tab(0, 0);
        } else {
            a.layout_count(a.count);
        }
    });
    SetTimer(hwnd, 1, 750, None);
    ready(hwnd);
    let mut message = MSG::default();
    loop {
        let result = GetMessageW(&mut message, null_mut(), 0, 0);
        if result <= 0 {
            break;
        }
        if !key(&message) {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    archive_actions::wait_for_jobs();
    APP.with(|slot| slot.borrow_mut().take());
    Ok(())
}

#[cfg(test)]
mod tab_tests {
    use super::*;

    #[test]
    fn address_wheel_scrolls_only_the_hovered_pane_and_updates_path_hits() {
        unsafe {
            run_window(None, |hwnd| {
                let folder = (0..15).fold(PathBuf::from(r"C:\"), |p, n| {
                    p.join(format!("long-directory-name-{n}"))
                });
                let (list, mut point) = state(|a| {
                    a.settings.sidebar_visible = false;
                    a.layout_count(2);
                    for i in 0..2 {
                        a.navigate(i, Location::Folder(folder.clone()));
                    }
                    a.activate(0);
                    chrome_paint(a);
                    let (left, right) = a.pane_edges(1);
                    (a.panes[0].list, POINT {
                        x: a.px((left + right) / 2),
                        y: a.px(a.address_y() + 14),
                    })
                }).unwrap();
                ClientToScreen(hwnd, &mut point);
                let screen = (point.x as u16 as LPARAM) | ((point.y as u16 as LPARAM) << 16);
                let visible = |pane| state(|a| {
                    chrome_paint(a);
                    a.regions.iter().filter_map(|r| match &r.action {
                        Action::Path(i, path) if *i == pane => Some(path.clone()),
                        _ => None,
                    }).collect::<Vec<_>>()
                }).unwrap();
                let left = visible(0);
                let right = visible(1);
                assert_eq!(right.last(), Some(&folder));
                assert_ne!(right[0], Path::new(r"C:\"));
                // Windows can send wheel messages to the focused list in the other pane.
                SendMessageW(list, WM_MOUSEWHEEL, (2400u32 << 16) as WPARAM, screen);
                assert_eq!(visible(1)[0], Path::new(r"C:\"));
                assert_eq!(visible(0), left);
                state(|a| {
                    let root = PathBuf::from(r"C:\");
                    let r = a.regions.iter().find(|r| r.action == Action::Path(1, root.clone())).unwrap();
                    let at = POINT { x: a.px(r.x + r.w / 2), y: a.px(r.y + r.h / 2) };
                    assert_eq!(a.address_target(at), Some((1, root.as_path())));
                    assert_eq!(a.middle_action(a.action_at(at).unwrap()), Some(MiddleAction::Open(1, Location::Folder(root), None)));
                    assert_eq!(a.active, 0);
                    assert_eq!(a.panes[1].location(), &Location::Folder(folder.clone()));
                }).unwrap();
                SendMessageW(hwnd, WM_MOUSEHWHEEL, (2400u32 << 16) as WPARAM, screen);
                assert_eq!(visible(1), right);
                SendMessageW(hwnd, WM_MOUSEWHEEL, (2400u32 << 16) as WPARAM, screen);
                state(|a| a.new_tab(1, Location::Folder(folder.clone())));
                assert_eq!(visible(1), right);
                DestroyWindow(hwnd);
            }).unwrap();
        }
    }

    #[test]
    fn creating_a_left_or_middle_pane_preserves_live_views_in_their_physical_positions() {
        use PanePosition::{Left, Middle, Right};
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1200,
                600,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let mut app = App::new(hwnd, std::env::current_dir().unwrap());
            app.layout_count(1);
            let original = app.panes[0].list;
            let tab = app.panes[0].tabs[app.panes[0].tab].id;
            for target in [Left, Right] {
                assert_eq!(app.other_targets(0), [Left, Right]);
                let new = app.open_target(target);
                assert_eq!(new, 1);
                let left = usize::from(target == Left);
                let right = 1 - left;
                assert_eq!(app.visible_panes().collect::<Vec<_>>(), [left, right]);
                assert_eq!(app.other_targets(left), [Right, Middle]);
                assert_eq!(app.other_targets(right), [Left, Middle]);
                assert_eq!(app.open_target(Middle), 2);
                assert_eq!(app.visible_panes().collect::<Vec<_>>(), [left, 2, right]);
                assert_eq!(app.other_targets(left), [Middle, Right]);
                assert_eq!(app.other_targets(2), [Left, Right]);
                assert_eq!(app.other_targets(right), [Left, Middle]);
                assert_eq!(app.open_target(Left), left);
                assert_eq!(app.open_target(Right), right);
                assert_eq!(app.pane_edges(left).1, app.pane_edges(2).0);
                assert_eq!(app.pane_edges(2).1, app.pane_edges(right).0);
                assert_eq!(
                    (app.panes[0].list, app.panes[0].tabs[app.panes[0].tab].id),
                    (original, tab)
                );
                app.layout_count(1);
            }
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn toolbar_docks_native_controls_and_preserves_tab_hit_testing() {
        unsafe {
            run_window(None, |hwnd| {
                let hit = |mut point: POINT| {
                    assert_ne!(ClientToScreen(hwnd, &mut point), 0);
                    let packed = (point.x as u16 as LPARAM) | ((point.y as u16 as LPARAM) << 16);
                    SendMessageW(hwnd, WM_NCHITTEST, 0, packed)
                };
                let bounds = |child| {
                    let mut rect = RECT::default();
                    GetWindowRect(child, &mut rect);
                    MapWindowPoints(null_mut(), hwnd, (&mut rect as *mut RECT).cast(), 2);
                    rect
                };
                for width in [1000, 780] {
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        0,
                        0,
                        width,
                        500,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
                    );
                    for bottom in [true, false, true] {
                        state(|a| a.settings.toolbar_at_bottom = bottom);
                        crate::frame::set_toolbar_position(hwnd, bottom);
                        let (tab, search, blank, buttons, list) = state(|a| {
                            a.editing = Some(1);
                            a.align();
                            chrome_paint(a);
                            let region = a
                                .regions
                                .iter()
                                .find(|r| r.action == Action::Tab(0, 0))
                                .unwrap();
                            let tab = POINT {
                                x: a.px(region.x + region.w / 2),
                                y: a.px(region.y + region.h / 2),
                            };
                            let list = bounds(a.panes[1].list);
                            assert_eq!(list.top, a.px(a.list_y()));
                            assert!((list.bottom - a.px(a.panes_bottom() - 34)).abs() <= 1);
                            assert_eq!(bounds(a.address).top, a.px(a.address_y() + 3));
                            let search = bounds(a.search);
                            assert_eq!(search.top, a.px(a.toolbar_y() + 12));
                            let search = POINT {
                                x: search.left + 5,
                                y: search.top + 5,
                            };
                            let blank = POINT {
                                x: a.px((a.search_edges().1 + chrome::ToolbarLayout::new(a.width, a.sidebar(), bottom).undo_x) / 2),
                                y: a.px(a.toolbar_y() + 20),
                            };
                            (tab, search, blank, a.caption_buttons, list)
                        })
                        .unwrap();
                        assert!(list.bottom > list.top);
                        assert_eq!(hit(tab), HTCLIENT as LRESULT);
                        assert_eq!(hit(search), HTCLIENT as LRESULT);
                        assert_eq!(hit(blank), HTCAPTION as LRESULT);
                        let caption = GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CAPTION;
                        assert_eq!(caption, if bottom { 0 } else { WS_CAPTION });
                        for (button, command) in
                            buttons
                                .into_iter()
                                .zip([SC_MINIMIZE, SC_MAXIMIZE, SC_CLOSE])
                        {
                            let visible =
                                GetWindowLongW(button, GWL_STYLE) as u32 & WS_VISIBLE != 0;
                            assert_eq!(visible, bottom);
                            if bottom {
                                let r = bounds(button);
                                assert!(r.top >= list.bottom && r.right > r.left);
                                assert_eq!(
                                    hit(POINT {
                                        x: (r.left + r.right) / 2,
                                        y: (r.top + r.bottom) / 2
                                    }),
                                    HTCLIENT as LRESULT
                                );
                                SendMessageW(button, BM_CLICK, 0, 0);
                                let mut msg = MSG::default();
                                assert_ne!(
                                    PeekMessageW(
                                        &mut msg,
                                        hwnd,
                                        WM_SYSCOMMAND,
                                        WM_SYSCOMMAND,
                                        PM_REMOVE
                                    ),
                                    0
                                );
                                assert_eq!(msg.wParam, command as WPARAM);
                            }
                        }
                    }
                }
                // Mark the hidden test window maximized so the topmost pixel is a
                // tab target without bringing a window onto the user's desktop.
                let style = GetWindowLongW(hwnd, GWL_STYLE);
                SetWindowLongW(hwnd, GWL_STYLE, style | WS_MAXIMIZE as i32);
                assert_ne!(IsZoomed(hwnd), 0);
                let (top_tab, zoom) = state(|a| {
                    a.align();
                    chrome_paint(a);
                    let tab = a
                        .regions
                        .iter()
                        .find(|r| r.action == Action::Tab(0, 0))
                        .unwrap();
                    let top = POINT {
                        x: a.px(tab.x + tab.w / 2),
                        y: 0,
                    };
                    assert!(matches!(a.action_at(top), Some(Action::Tab(0, 0))));
                    (top, a.caption_buttons[1])
                })
                .unwrap();
                assert_eq!(hit(top_tab), HTCLIENT as LRESULT);
                SendMessageW(zoom, BM_CLICK, 0, 0);
                let mut restore = MSG::default();
                assert_ne!(
                    PeekMessageW(&mut restore, hwnd, WM_SYSCOMMAND, WM_SYSCOMMAND, PM_REMOVE),
                    0
                );
                assert_eq!(restore.wParam, SC_RESTORE as WPARAM);
                SetWindowLongW(hwnd, GWL_STYLE, style);
                DestroyWindow(hwnd);
            })
            .unwrap();
        }
    }

    #[test]
    fn double_clicking_list_background_goes_up_in_the_clicked_pane() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                900,
                450,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let child = root.join("src");
            let mut app = App::new(hwnd, root.clone());
            app.panes[1].tabs[0] = PaneTab::new(Location::Folder(child.clone()));
            app.align();
            let p = &app.panes[1];
            let list = p.list;
            p.update_empty();
            let y = 64;
            let x = 18;
            let blank = ((y << 16) | x) as LPARAM;
            assert!(list::is_background(list, POINT { x, y }));
            assert!(!list::is_background(list, POINT { x, y: 1 }));
            assert!(!list::is_background(list, POINT { x: -1, y }));
            let mut label_bounds = RECT::default();
            GetWindowRect(p.empty, &mut label_bounds);
            let label_point = ((label_bounds.top + 2) << 16) | ((label_bounds.left + 2) & 0xffff);
            assert_eq!(
                SendMessageW(p.empty, WM_NCHITTEST, 0, label_point as LPARAM),
                HTTRANSPARENT as LRESULT
            );
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            SendMessageW(list, WM_LBUTTONDBLCLK, MK_CONTROL as _, blank);
            assert_eq!(
                state(|a| a.panes[1].location().clone()),
                Some(Location::Folder(child.clone()))
            );
            SendMessageW(list, WM_LBUTTONDBLCLK, 0, blank);
            state(|a| {
                assert_eq!(a.active, 1);
                assert_eq!(a.panes[0].location(), &Location::Folder(root.clone()));
                assert_eq!(a.panes[1].location(), &Location::Folder(root));
                assert_eq!(a.panes[1].select_after, Some(child));
            })
            .unwrap();
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
        }
    }

    #[test]
    fn sidebar_places_open_in_the_active_pane_at_both_widths() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1200,
                700,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let mut app = App::new(hwnd, std::env::temp_dir());
            app.active = 1;
            app.settings.sidebar_visible = true;
            app.favorites = crate::favorites::Favorites::new(vec![]);
            assert!(!app.places.is_empty());
            for width in [1200, 800] {
                app.width = width;
                app.height = 700;
                chrome_paint(&mut app);
                for (n, place) in app.places.iter().enumerate() {
                    let r = app
                        .regions
                        .iter()
                        .find(|r| r.action == Action::Place(n))
                        .unwrap();
                    let hit = app
                        .regions
                        .iter()
                        .rev()
                        .find(|other| other.contains(r.x + r.w / 2, r.y + r.h / 2))
                        .unwrap();
                    assert_eq!(
                        app.middle_action(&hit.action),
                        Some(MiddleAction::Open(
                            1,
                            Location::Folder(place.path.clone()),
                            None
                        )),
                    );
                }
            }
            let favorites: Vec<_> = (0..48)
                .map(|n| PathBuf::from(format!(r"D:\收藏\项目 {n}")))
                .collect();
            app.favorites = crate::favorites::Favorites::new(favorites.clone());
            for width in [1200, 800] {
                app.width = width;
                app.sidebar_offset = 0;
                let mut reached = HashSet::new();
                loop {
                    chrome_paint(&mut app);
                    for region in &app.regions {
                        if let Action::Favorite(path) = &region.action {
                            assert!(
                                region.y >= app.panes_top()
                                    && region.y + region.h <= app.panes_bottom()
                            );
                            assert_eq!(
                                app.middle_action(&region.action),
                                Some(MiddleAction::Open(1, Location::Folder(path.clone()), None))
                            );
                            reached.insert(path.clone());
                        }
                    }
                    let old = app.sidebar_offset;
                    app.scroll_sidebar(400);
                    if old == app.sidebar_offset {
                        break;
                    }
                }
                assert_eq!(reached.len(), favorites.len());
                assert!(app
                    .regions
                    .iter()
                    .any(|r| r.action == Action::SidebarScroll(false)));
            }
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn background_tab_reveals_its_item_across_pages_and_tab_switches() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1370,
                600,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let child = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
            let mut app = App::new(hwnd, child.clone());
            app.settings.page_size = 1;

            let target = app.middle_action(&Action::Up(0)).unwrap();
            app.apply_middle(target);
            assert_eq!(app.panes[0].tab, 0);
            assert_eq!(app.panes[0].location(), &Location::Folder(child.clone()));
            app.panes[0].tabs[1].key = SortKey::Name;
            app.panes[0].tabs[1].desc = false;
            app.switch_tab(0, 1);
            // Leave while the first load is pending, then revisit the background tab.
            app.remember_view(0);
            app.switch_tab(0, 0);
            app.remember_view(0);
            app.switch_tab(0, 1);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while app.panes[0].pending {
                assert!(
                    std::time::Instant::now() < deadline,
                    "directory load timed out"
                );
                app.finish(0);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(app.panes[0].page > 0);
            assert_eq!(app.panes[0].paths(), vec![child]);
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn closing_tabs_in_another_pane_preserves_focus_and_the_last_tab() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                800,
                600,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            let directory = std::env::current_dir().unwrap();
            let current = Location::Folder(directory.clone());
            let next = Location::Folder(directory.join("src"));
            let mut app = App::new(hwnd, directory);
            app.panes[1].tabs.push(PaneTab::new(current.clone()));
            app.panes[1].tabs.push(PaneTab::new(next.clone()));
            app.panes[1].tab = 1;
            app.edit_address(0);
            let focus = GetFocus();
            assert_eq!(focus, app.address);
            APP.with(|slot| *slot.borrow_mut() = Some(app));

            let click = |press, release| {
                let (down, up) = state(|a| {
                    chrome_paint(a);
                    let point = |action| {
                        let r = a.regions.iter().find(|r| r.action == action).unwrap();
                        let x = a.px(r.x + r.w / 2);
                        let y = a.px(r.y + r.h / 2);
                        ((y << 16) | x) as LPARAM
                    };
                    (point(press), point(release))
                })
                .unwrap();
                window(hwnd, WM_MBUTTONDOWN, 0, down);
                window(hwnd, WM_MBUTTONUP, 0, up);
            };
            click(Action::Tab(1, 0), Action::Tab(1, 1));
            assert_eq!(state(|a| a.panes[1].tabs.len()), Some(3));
            click(Action::Tab(1, 0), Action::Tab(1, 0));
            state(|a| {
                assert_eq!(a.panes[1].tab, 0);
                assert_eq!(a.panes[1].location(), &current);
            })
            .unwrap();
            click(Action::Close(1, 0), Action::Close(1, 0));
            click(Action::Tab(1, 0), Action::Tab(1, 0));
            state(|a| {
                assert_eq!(a.panes[1].tabs.len(), 1);
                assert_eq!(a.panes[1].location(), &next);
                assert_eq!(a.active, 0);
                assert_eq!(a.editing, Some(0));
                assert_eq!(GetFocus(), focus);
            })
            .unwrap();
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
        }
    }
}

#[cfg(test)]
mod paint_tests {
    use super::*;

    // Model the paint that a report control can request synchronously inside
    // ShowWindow, SetWindowPos or a column-width change. No mouse messages.
    unsafe extern "system" fn parent_proc(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        if msg == WM_NOTIFY {
            return notify(lp);
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }

    unsafe fn name_has_ink(list: HWND, row: usize) -> bool {
        let mut rect = RECT::default();
        SendMessageW(list, LVM_GETITEMRECT, row, &mut rect as *mut _ as _);
        let screen = GetDC(list);
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, 180, rect.bottom + 1);
        ReleaseDC(list, screen);
        let old = SelectObject(dc, bitmap);
        SendMessageW(list, WM_PRINT, dc as _, (PRF_CLIENT | PRF_ERASEBKGND) as _);
        let background = GetPixel(dc, 48, rect.top + 1);
        let ink = (rect.top + 3..rect.bottom - 2)
            .any(|y| (40..120).any(|x| GetPixel(dc, x, y) != background));
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        ink
    }

    #[test]
    fn middle_click_uses_the_hit_row_or_parent_link_in_its_own_pane() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                1100,
                250,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            SetWindowSubclass(hwnd, Some(parent_proc), 1, 0);
            let mut app = App::new(hwnd, std::env::temp_dir());
            let pane = &mut app.panes[1];
            let folder = PathBuf::from(r"C:\results\child");
            let file = folder.join("sample.txt");
            pane.tabs[0] = PaneTab::new(Location::Search("sample".into()));
            pane.entries = [(folder.clone(), true), (file.clone(), false)]
                .into_iter()
                .map(|(path, is_dir)| {
                    crate::model::search_entry(crate::everything::SearchRow {
                        path,
                        is_dir,
                        details: Default::default(),
                        size: None,
                        modified: None,
                    })
                })
                .collect::<Vec<_>>()
                .into();
            let list = pane.list;
            let dpi = GetDpiForWindow(list);
            MoveWindow(list, 0, 0, 1100, 250, 0);
            list::columns(
                list,
                1100,
                dpi,
                true,
                pane.key,
                pane.desc,
                &Settings::default(),
            );
            pane.show_rows(HashSet::new());
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            let point = |row, x| {
                let mut rc = RECT::default();
                assert_ne!(
                    SendMessageW(list, LVM_GETITEMRECT, row, &mut rc as *mut _ as _),
                    0
                );
                (((rc.top + rc.bottom) / 2) as isize) << 16 | x as isize
            };
            let folder_name = point(0, 30);
            let file_name = point(1, 30);
            let parent_left: i32 = (0..4)
                .map(|n| SendMessageW(list, LVM_GETCOLUMNWIDTH, n, 0) as i32)
                .sum();
            let parent_link = point(0, parent_left + (5 * dpi as i32 + 48) / 96 + 1);
            list::select(list, 1);
            for (at, directory, reveal) in [
                (folder_name, folder.clone(), None),
                (file_name, folder.clone(), Some(file)),
                (
                    parent_link,
                    folder.parent().unwrap().to_owned(),
                    Some(folder),
                ),
            ] {
                SendMessageW(list, WM_MBUTTONDOWN, 0, at);
                SendMessageW(list, WM_MBUTTONUP, 0, at);
                state(|a| {
                    assert_eq!(a.active, 0);
                    assert_eq!(a.panes[1].tab, 0);
                    let opened = a.panes[1].tabs.last().unwrap();
                    assert_eq!(opened.location(), &Location::Folder(directory));
                    assert_eq!(opened.pending_reveal, reveal);
                })
                .unwrap();
            }
            SendMessageW(list, WM_MBUTTONDOWN, 0, folder_name);
            SendMessageW(list, WM_MBUTTONUP, 0, file_name);
            SendMessageW(list, WM_MBUTTONDOWN, 0, folder_name);
            SendMessageW(list, WM_CANCELMODE, 0, 0);
            SendMessageW(list, WM_MBUTTONUP, 0, folder_name);
            assert_eq!(state(|a| a.panes[1].tabs.len()), Some(4));
            assert_eq!(list::selected(list), vec![1]);
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
        }
    }

    #[test]
    fn pane_layout_paints_existing_rows_while_app_is_borrowed() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
            });
            let hwnd = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                1260,
                550,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            );
            assert!(!hwnd.is_null());
            SetWindowSubclass(hwnd, Some(parent_proc), 1, 0);
            let mut app = App::new(hwnd, std::env::temp_dir());
            for (i, p) in app.panes.iter_mut().enumerate() {
                p.loaded = true;
                let rows: Vec<_> = (0..4)
                    .map(|row| {
                        let name = format!("visible-file-{i}-{row}.txt");
                        Entry {
                            path: PathBuf::from(&name),
                            details: Default::default(),
                            name,
                            kind: "TXT".into(),
                            directory: false,
                            size: Some(1),
                            modified: None,
                        }
                    })
                    .collect();
                p.total = rows.len();
                p.entries = rows.into();
            }
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            state(|a| {
                a.apply_theme();
                for p in &mut a.panes {
                    p.show_rows(HashSet::new());
                }
            });
            for count in [2, 1, 3, 2, 3, 1] {
                let visible = state(|a| {
                    a.layout_count(count);
                    a.panes[..count].iter().map(|p| p.list).collect::<Vec<_>>()
                })
                .unwrap();
                for (i, list) in visible.into_iter().enumerate() {
                    assert!(
                        name_has_ink(list, 2),
                        "baseline missed pane {i} at {count} panes"
                    );
                    let painted = state(|_| name_has_ink(list, 2)).unwrap();
                    assert!(painted, "reentrant paint lost pane {i} at {count} panes");
                }
            }
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
        }
    }
}
