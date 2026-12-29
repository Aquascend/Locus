mod end_space;

use crate::chrome::Palette;
use crate::model::RecencyScale;
use crate::model::{
    absolute_modified_text, modified_age, modified_text, size_text, Entry, ModifiedAge, SortKey,
};
use crate::settings::Settings;
pub use end_space::{bottom_inset, padding_window};
use end_space::{inset_rect, padding_proc, place_padding, update_end_space};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::System::{
    Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
    SystemServices::{MK_CONTROL, MK_SHIFT, SS_NOTIFY},
};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, VK_DOWN, VK_END, VK_HOME, VK_NEXT, VK_PRIOR, VK_UP,
};
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, RemoveWindowSubclass, SHGetFileInfoW, SetWindowSubclass, SHFILEINFOW,
    SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const ICONS_READY: u32 = WM_APP + 24;

thread_local! {
    static ICONS: RefCell<IconCache> = RefCell::new(unsafe { IconCache::new() });
    static TIMES: RefCell<TimeLabels> = RefCell::new(TimeLabels::default());
    static TEXT: RefCell<TextCache> = RefCell::new(TextCache::default());
    static ROW_LAYOUT: Cell<Option<RowLayout>> = const { Cell::new(None) };
    static PAGES: RefCell<HashMap<HWND, ListPage>> = RefCell::new(HashMap::new());
}

#[derive(Default, Clone)]
struct ListPage {
    rows: Arc<Vec<Entry>>,
    recency: Option<RecencyScale>,
    drop_row: Option<usize>,
    dark: bool,
    color_recent: bool,
    zebra: bool,
    end_space: bool,
    inset: i32,
    resizing: bool,
    padding_window: HWND,
}

pub unsafe fn set_rows(list: HWND, rows: &Arc<Vec<Entry>>, flags: LPARAM) {
    // Publish the immutable page before notifying the virtual control: updating
    // the count, geometry or visibility may request data before SendMessage returns.
    let busy = PAGES.with(|pages| {
        let mut pages = pages.borrow_mut();
        let page = pages.entry(list).or_default();
        page.rows = Arc::clone(rows);
        // Changing a virtual count may synchronously resize the scrollbar. Let
        // comctl32 finish updating its scroll origin before resizing the list.
        std::mem::replace(&mut page.resizing, true)
    });
    SendMessageW(list, LVM_SETITEMCOUNT, rows.len(), flags);
    PAGES.with(|pages| {
        if let Some(page) = pages.borrow_mut().get_mut(&list) {
            page.resizing = busy;
        }
    });
    update_end_space(list, false);
}

pub unsafe fn set_color_recent(list: HWND, enabled: bool) {
    PAGES.with(|pages| pages.borrow_mut().entry(list).or_default().color_recent = enabled);
    InvalidateRect(list, null(), 0);
}

pub unsafe fn set_recency_scale(list: HWND, scale: Option<RecencyScale>) {
    PAGES.with_borrow_mut(|pages| pages.entry(list).or_default().recency = scale);
    InvalidateRect(list, null(), 0);
}

pub unsafe fn highlight_drop(list: HWND, row: usize, enabled: bool) {
    // Owner-data lists only store the native selected and focused item states.
    PAGES.with_borrow_mut(|pages| {
        if let Some(page) = pages.get_mut(&list) {
            page.drop_row = enabled.then_some(row);
        }
    });
    SendMessageW(list, LVM_REDRAWITEMS, row, row as _);
}

pub unsafe fn render_notification(lp: LPARAM) -> Option<LRESULT> {
    let hdr = &*(lp as *const NMHDR);
    if !matches!(
        hdr.code,
        NM_CUSTOMDRAW | LVN_GETDISPINFOW | LVN_GETINFOTIPW | LVN_GETEMPTYMARKUP
    ) {
        return None;
    }
    // Drop the registry borrow before going back into any window procedure.
    let page = PAGES.with(|pages| pages.borrow().get(&hdr.hwndFrom).cloned())?;
    let result = match hdr.code {
        NM_CUSTOMDRAW => custom_draw(
            &mut *(lp as *mut NMLVCUSTOMDRAW),
            &page.rows,
            SystemTime::now(),
            page.dark,
            page.color_recent,
            page.zebra,
            page.recency.as_ref(),
            page.drop_row,
        ),
        LVN_GETDISPINFOW => {
            display(
                &mut *(lp as *mut NMLVDISPINFOW),
                &page.rows,
                SystemTime::now(),
            );
            0
        }
        LVN_GETINFOTIPW => {
            infotip(&mut *(lp as *mut NMLVGETINFOTIPW), &page.rows);
            0
        }
        _ => {
            // The child label owns loading, error and empty state text.
            let info = &mut *(lp as *mut NMLVEMPTYMARKUP);
            info.szMarkup[..2].copy_from_slice(&[32, 0]);
            1
        }
    };
    Some(result)
}

struct TextRun {
    wide: Vec<u16>,
    size: windows_sys::Win32::Foundation::SIZE,
}

impl TextRun {
    unsafe fn measure(dc: HDC, wide: Vec<u16>) -> Self {
        let mut size = Default::default();
        GetTextExtentPoint32W(dc, wide.as_ptr(), (wide.len() - 1) as _, &mut size);
        Self { wide, size }
    }

    unsafe fn draw(&self, dc: HDC, rect: &RECT, right: bool) {
        let x = if right {
            rect.right - self.size.cx
        } else {
            rect.left
        };
        let y = rect.top + (rect.bottom - rect.top - self.size.cy) / 2;
        ExtTextOutW(
            dc,
            x,
            y,
            ETO_CLIPPED,
            rect,
            self.wide.as_ptr(),
            (self.wide.len() - 1) as _,
            null(),
        );
    }
}

struct MeasuredLabel {
    full: TextRun,
    shortened: Option<(i32, TextRun)>,
}

#[derive(Default)]
struct TextCache {
    font: HFONT,
    labels: HashMap<String, MeasuredLabel>,
}

impl TextCache {
    unsafe fn draw(
        &mut self,
        dc: HDC,
        font: HFONT,
        value: &str,
        rect: &mut RECT,
        color: COLORREF,
        right: bool,
    ) {
        let width = rect.right - rect.left;
        if width <= 0 || value.is_empty() {
            return;
        }
        let alignment = if right { DT_RIGHT } else { DT_LEFT };
        // Keep native shaping/layout for bidi text, combining sequences,
        // emoji and unusual controls. Ordinary Latin/CJK labels dominate
        // large folder listings and are safe to draw as single GDI runs.
        if font.is_null()
            || value.len() > 1024
            || !value.chars().all(|c| {
                matches!(c, ' '..='~' | '·' | '—' | '…' | '\u{3000}'..='\u{303f}' |
                '\u{3400}'..='\u{9fff}' | '\u{ff01}'..='\u{ff60}')
            })
        {
            return text(dc, value, rect, color, alignment);
        }
        if self.font != font || self.labels.len() >= 2048 {
            self.labels.clear();
            self.font = font;
        }
        if !self.labels.contains_key(value) {
            let full = TextRun::measure(dc, value.encode_utf16().chain([0]).collect());
            self.labels.insert(
                value.to_owned(),
                MeasuredLabel {
                    full,
                    shortened: None,
                },
            );
        }
        let label = self.labels.get_mut(value).unwrap();
        SetTextColor(dc, color);
        if label.full.size.cx <= width {
            label.full.draw(dc, rect, right);
        } else if let Some((_, short)) = label.shortened.as_ref().filter(|(w, _)| *w == width) {
            short.draw(dc, rect, right);
        } else {
            // Ask User32 to choose the ellipsis and draw this first occurrence.
            // DT_MODIFYSTRING requires four spare UTF-16 units after the input.
            let mut wide = label.full.wide.clone();
            wide.extend([0; 4]);
            DrawTextW(
                dc,
                wide.as_mut_ptr(),
                (label.full.wide.len() - 1) as _,
                rect,
                DT_SINGLELINE
                    | DT_VCENTER
                    | DT_END_ELLIPSIS
                    | DT_MODIFYSTRING
                    | DT_NOPREFIX
                    | alignment,
            );
            wide.truncate(
                wide.iter()
                    .position(|&ch| ch == 0)
                    .unwrap_or(wide.len() - 1)
                    + 1,
            );
            label.shortened = Some((width, TextRun::measure(dc, wide)));
        }
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

pub fn background(dark: bool) -> COLORREF {
    Palette::new(dark).surface
}

pub fn foreground(dark: bool) -> COLORREF {
    Palette::new(dark).ink
}

pub(crate) fn recent_row_background(age: ModifiedAge, dark: bool) -> COLORREF {
    recent_row_background_styled(age, dark, crate::chrome::style())
}

pub(crate) fn recent_row_background_styled(
    age: ModifiedAge,
    dark: bool,
    style: crate::chrome::ColorStyle,
) -> COLORREF {
    let level = match age {
        ModifiedAge::LastTenMinutes => 5,
        ModifiedAge::LastHour => 3,
        ModifiedAge::LastDay => 2,
        ModifiedAge::Other => 0,
    };
    crate::chrome::recency_background(style, dark, level)
}

pub(crate) fn relative_row_background(strength: u8, dark: bool) -> COLORREF {
    relative_row_background_styled(strength, dark, crate::chrome::style())
}

pub(crate) fn relative_row_background_styled(
    strength: u8,
    dark: bool,
    style: crate::chrome::ColorStyle,
) -> COLORREF {
    crate::chrome::recency_background(style, dark, strength)
}

pub(crate) fn zebra_background(dark: bool) -> COLORREF {
    if dark {
        rgb(37, 44, 50)
    } else {
        rgb(246, 248, 250)
    }
}

unsafe fn fill(hdc: HDC, rect: RECT, color: COLORREF) {
    SetDCBrushColor(hdc, color);
    FillRect(hdc, &rect, GetStockObject(DC_BRUSH));
}

unsafe fn text(hdc: HDC, label: &str, rect: &mut RECT, color: COLORREF, alignment: u32) {
    if label.is_empty() || rect.right <= rect.left {
        return;
    }
    let label: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
    SetTextColor(hdc, color);
    DrawTextW(
        hdc,
        label.as_ptr(),
        (label.len() - 1) as _,
        rect,
        DT_NOPREFIX | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | alignment,
    );
}

const PARENT_COLUMN: usize = 4;

// HDM_GETITEMRECT takes the stable logical ID. Its rectangle follows the
// column after a drag, including when column zero is no longer leftmost.
unsafe fn column_rect(header: HWND, list: HWND, column: usize) -> RECT {
    let mut rect = RECT::default();
    if SendMessageW(header, HDM_GETITEMRECT, column, &mut rect as *mut _ as _) != 0 {
        MapWindowPoints(header, list, (&mut rect as *mut RECT).cast(), 2);
    }
    rect
}

unsafe fn draw_header(header: HWND, dc: HDC, dark: bool) {
    let saved = SaveDC(dc);
    let dpi = GetDpiForWindow(header) as i32;
    let px = |v: i32| (v * dpi + 48) / 96;
    let mut client = RECT::default();
    GetClientRect(header, &mut client);
    let colors = Palette::new(dark);
    let border = colors.muted_line;
    fill(dc, client, colors.caption);
    let mut cursor = POINT::default();
    GetCursorPos(&mut cursor);
    ScreenToClient(header, &mut cursor);
    let font = SendMessageW(header, WM_GETFONT, 0, 0);
    if font != 0 {
        SelectObject(dc, font as HFONT);
    }
    SetBkMode(dc, TRANSPARENT as _);
    for (i, key) in SortKey::ALL.iter().enumerate() {
        let mut cell = RECT::default();
        if SendMessageW(header, HDM_GETITEMRECT, i, &mut cell as *mut _ as _) == 0
            || cell.right <= cell.left
        {
            continue;
        }
        if PtInRect(&cell, cursor) != 0 {
            fill(dc, cell, colors.shelf);
        }
        fill(
            dc,
            RECT {
                left: cell.right - 1,
                top: cell.top + px(4),
                right: cell.right,
                bottom: cell.bottom - px(4),
            },
            border,
        );
        let mut flags = HDITEMW {
            mask: HDI_FORMAT,
            ..Default::default()
        };
        SendMessageW(header, HDM_GETITEMW, i, &mut flags as *mut _ as _);
        let sort = flags.fmt & (HDF_SORTUP | HDF_SORTDOWN);
        cell.left += px(6);
        cell.right -= px(6);
        if sort != 0 && cell.right - cell.left > px(18) {
            let half = px(3).max(2);
            let cy = (cell.top + cell.bottom) / 2;
            let cx = cell.right - half;
            let direction = if sort == HDF_SORTUP { 1 } else { -1 };
            SelectObject(dc, GetStockObject(DC_PEN));
            SetDCPenColor(dc, colors.accent);
            MoveToEx(dc, cx - half, cy + direction * half / 2, null_mut());
            LineTo(dc, cx, cy - direction * half / 2);
            LineTo(dc, cx + half + 1, cy + direction * half / 2);
            cell.right -= px(13);
        }
        text(
            dc,
            key.label(),
            &mut cell,
            colors.secondary,
            if i == 2 { DT_RIGHT } else { DT_LEFT },
        );
    }
    fill(
        dc,
        RECT {
            top: client.bottom - 1,
            ..client
        },
        border,
    );
    RestoreDC(dc, saved);
}

unsafe extern "system" fn header_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    dark: usize,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            draw_header(hwnd, dc, dark != 0);
            EndPaint(hwnd, &ps);
            return 0;
        }
        WM_PRINTCLIENT | WM_PRINT if wp != 0 => {
            draw_header(hwnd, wp as HDC, dark != 0);
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(header_proc), id);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

unsafe extern "system" fn theme_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    dark: usize,
) -> LRESULT {
    match msg {
        WM_WINDOWPOSCHANGED => {
            let result = DefSubclassProc(hwnd, msg, wp, lp);
            place_padding(hwnd);
            return result;
        }
        WM_MOUSEWHEEL | WM_VSCROLL | LVM_SCROLL | LVM_ENSUREVISIBLE | WM_KEYDOWN => {
            let toward_end = match msg {
                WM_MOUSEWHEEL => Some(((wp >> 16) as i16) < 0),
                WM_VSCROLL => match wp as u16 as i32 {
                    SB_TOP | SB_PAGEUP | SB_LINEUP => Some(false),
                    SB_BOTTOM | SB_PAGEDOWN | SB_LINEDOWN => Some(true),
                    SB_THUMBTRACK | SB_THUMBPOSITION => {
                        let mut scroll = SCROLLINFO {
                            cbSize: size_of::<SCROLLINFO>() as _,
                            fMask: SIF_POS | SIF_TRACKPOS,
                            ..Default::default()
                        };
                        GetScrollInfo(hwnd, SB_VERT, &mut scroll);
                        Some(scroll.nTrackPos >= scroll.nPos)
                    }
                    _ => None,
                },
                WM_KEYDOWN => match wp as u16 {
                    VK_DOWN | VK_END | VK_NEXT => Some(true),
                    VK_UP | VK_HOME | VK_PRIOR => Some(false),
                    _ => None,
                },
                LVM_SCROLL if lp != 0 => Some(lp > 0),
                LVM_ENSUREVISIBLE => Some(
                    wp.checked_add(1) == Some(SendMessageW(hwnd, LVM_GETITEMCOUNT, 0, 0) as usize),
                ),
                _ => None,
            };
            let result = DefSubclassProc(hwnd, msg, wp, lp);
            if let Some(down) = toward_end {
                update_end_space(hwnd, down);
            }
            return result;
        }
        WM_SIZE => {
            let result = DefSubclassProc(hwnd, msg, wp, lp);
            update_end_space(hwnd, false);
            return result;
        }
        ICONS_READY => {
            let lists = ICONS.with(|icons| icons.borrow_mut().collect_ready());
            for list in lists {
                invalidate_icons(list);
            }
            return 0;
        }
        WM_SETFONT | WM_FONTCHANGE => {
            TEXT.with(|cache| cache.borrow_mut().labels.clear());
            ROW_LAYOUT.with(|layout| layout.set(None));
        }
        WM_CTLCOLOREDIT => {
            let dc = wp as HDC;
            SetTextColor(dc, foreground(dark != 0));
            SetBkColor(dc, background(dark != 0));
            SetDCBrushColor(dc, background(dark != 0));
            return GetStockObject(DC_BRUSH) as LRESULT;
        }
        WM_NCDESTROY => {
            if let Some(page) = PAGES.with(|pages| pages.borrow_mut().remove(&hwnd)) {
                if !page.padding_window.is_null() {
                    DestroyWindow(page.padding_window);
                }
            }
            RemoveWindowSubclass(hwnd, Some(theme_proc), id);
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

pub unsafe fn apply_theme(list: HWND, dark: bool, color_recent: bool) {
    if list.is_null() {
        return;
    }
    SetWindowSubclass(list, Some(theme_proc), 1, dark as usize);
    PAGES.with(|pages| {
        let mut pages = pages.borrow_mut();
        let page = pages.entry(list).or_default();
        page.dark = dark;
        page.color_recent = color_recent;
    });
    if let Some(pad) = PAGES.with(|pages| {
        pages
            .borrow()
            .get(&list)
            .filter(|p| p.inset > 0)
            .map(|p| p.padding_window)
    }) {
        InvalidateRect(pad, null(), 0);
    }
    SetWindowTheme(
        list,
        if dark {
            w!("DarkMode_Explorer")
        } else {
            w!("Explorer")
        },
        null(),
    );
    SendMessageW(list, LVM_SETBKCOLOR, 0, background(dark) as _);
    SendMessageW(list, LVM_SETTEXTBKCOLOR, 0, background(dark) as _);
    SendMessageW(list, LVM_SETTEXTCOLOR, 0, foreground(dark) as _);
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    if !header.is_null() {
        SetWindowSubclass(header, Some(header_proc), 1, dark as usize);
        InvalidateRect(header, null(), 1);
    }
    let tip = SendMessageW(list, LVM_GETTOOLTIPS, 0, 0) as HWND;
    if !tip.is_null() {
        SetWindowTheme(tip, if dark { w!("") } else { null() }, null());
        SendMessageW(tip, TTM_SETTIPBKCOLOR, background(dark) as _, 0);
        SendMessageW(tip, TTM_SETTIPTEXTCOLOR, foreground(dark) as _, 0);
    }
    InvalidateRect(list, null(), 1);
}

unsafe fn shell_icon(name: *const u16, attributes: u32) -> (usize, i32) {
    let mut info = SHFILEINFOW::default();
    let images = SHGetFileInfoW(
        name,
        attributes,
        &mut info,
        size_of::<SHFILEINFOW>() as u32,
        SHGFI_SMALLICON | SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
    );
    (images, if images == 0 { I_IMAGENONE } else { info.iIcon })
}

struct IconRequest {
    kind: String,
    sample: Vec<u16>,
    notify: usize,
}

enum CachedIcon {
    Pending(Vec<HWND>),
    Ready(i32),
}

struct IconCache {
    images: usize,
    file: i32,
    folder: i32,
    by_kind: HashMap<String, CachedIcon>,
    requests: Sender<IconRequest>,
    results: Receiver<(String, i32)>,
}

impl IconCache {
    unsafe fn new() -> Self {
        let (images, file) = shell_icon(w!("file"), FILE_ATTRIBUTE_NORMAL);
        let folder = shell_icon(w!("folder"), FILE_ATTRIBUTE_DIRECTORY).1;
        let (requests, jobs) = mpsc::channel::<IconRequest>();
        let (done, results) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("locus-shell-icons".into())
            .spawn(move || {
                let initialized = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as _) >= 0;
                for job in jobs {
                    let index = if initialized {
                        shell_icon(job.sample.as_ptr(), FILE_ATTRIBUTE_NORMAL).1
                    } else {
                        I_IMAGENONE
                    };
                    if done.send((job.kind, index)).is_err() {
                        break;
                    }
                    PostMessageW(job.notify as HWND, ICONS_READY, 0, 0);
                }
                if initialized {
                    CoUninitialize();
                }
            });
        Self {
            images,
            file,
            folder,
            by_kind: HashMap::new(),
            requests,
            results,
        }
    }

    fn get(&mut self, list: HWND, entry: &Entry) -> i32 {
        if entry.directory {
            return self.folder;
        }
        if let Some(cached) = self.by_kind.get_mut(&entry.kind) {
            return match cached {
                CachedIcon::Ready(index) => *index,
                CachedIcon::Pending(windows) => {
                    if !windows.contains(&list) {
                        windows.push(list);
                    }
                    self.file
                }
            };
        }
        let Some(extension) = entry.path.extension().and_then(|s| s.to_str()) else {
            return self.file;
        };
        // Shell extensions may block even for an association queried by extension.
        // Show the stock icon immediately and notify just the lists that requested it.
        let request = IconRequest {
            kind: entry.kind.clone(),
            sample: format!("file.{extension}")
                .encode_utf16()
                .chain([0])
                .collect(),
            notify: list as usize,
        };
        let cached = if self.requests.send(request).is_ok() {
            CachedIcon::Pending(vec![list])
        } else {
            CachedIcon::Ready(self.file)
        };
        self.by_kind.insert(entry.kind.clone(), cached);
        self.file
    }

    fn collect_ready(&mut self) -> Vec<HWND> {
        let mut lists = Vec::new();
        for (kind, index) in self.results.try_iter() {
            let index = if index >= 0 { index } else { self.file };
            if let Some(CachedIcon::Pending(waiters)) =
                self.by_kind.insert(kind, CachedIcon::Ready(index))
            {
                for list in waiters {
                    if index != self.file && !lists.contains(&list) {
                        lists.push(list);
                    }
                }
            }
        }
        lists
    }
}

unsafe fn invalidate_icons(list: HWND) {
    if IsWindowVisible(list) == 0 {
        return;
    }
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    let column = column_rect(header, list, 0);
    let mut region = RECT::default();
    GetClientRect(list, &mut region);
    region.left = column.left;
    region.right = column
        .right
        .min(column.left + (40 * GetDpiForWindow(list) as i32 + 48) / 96);
    region.top = column.bottom;
    InvalidateRect(list, &region, 0);
}

pub unsafe fn create(parent: HWND, font: HFONT) -> HWND {
    let list = CreateWindowExW(
        0,
        WC_LISTVIEWW,
        w!("文件列表"),
        WS_CHILD
            | WS_CLIPCHILDREN
            | WS_VISIBLE
            | WS_TABSTOP
            | LVS_REPORT
            | LVS_OWNERDATA
            | LVS_EDITLABELS
            | LVS_SHOWSELALWAYS
            | LVS_SHAREIMAGELISTS,
        0,
        0,
        0,
        0,
        parent,
        null_mut(),
        null_mut(),
        null(),
    );
    if list.is_null() {
        return list;
    }
    SetWindowSubclass(list, Some(theme_proc), 1, 0);
    let pad = CreateWindowExW(
        0,
        w!("STATIC"),
        w!("文件列表空白区"),
        WS_CHILD | SS_NOTIFY,
        0,
        0,
        0,
        0,
        parent,
        null_mut(),
        null_mut(),
        null(),
    );
    if !pad.is_null() {
        SetWindowSubclass(pad, Some(padding_proc), 1, list as usize);
        PAGES.with(|pages| pages.borrow_mut().entry(list).or_default().padding_window = pad);
    }
    SetWindowTheme(list, w!("Explorer"), null());
    SendMessageW(list, CCM_SETUNICODEFORMAT, 1, 0);
    SendMessageW(list, WM_SETFONT, font as usize, 0);
    let flags = LVS_EX_FULLROWSELECT
        | LVS_EX_HEADERDRAGDROP
        | LVS_EX_DOUBLEBUFFER
        | LVS_EX_LABELTIP
        | LVS_EX_INFOTIP;
    SendMessageW(
        list,
        LVM_SETEXTENDEDLISTVIEWSTYLE,
        flags as usize,
        flags as isize,
    );
    let images = ICONS.with(|cache| cache.borrow().images);
    if images != 0 {
        SendMessageW(
            list,
            LVM_SETIMAGELIST,
            LVSIL_SMALL as usize,
            images as isize,
        );
    }
    for (i, key) in SortKey::ALL.iter().enumerate() {
        let mut title: Vec<_> = key.label().encode_utf16().chain([0]).collect();
        let column = LVCOLUMNW {
            mask: LVCF_FMT | LVCF_TEXT | LVCF_WIDTH | LVCF_SUBITEM,
            fmt: if i == 2 { LVCFMT_RIGHT } else { LVCFMT_LEFT },
            pszText: title.as_mut_ptr(),
            iSubItem: i as i32,
            ..Default::default()
        };
        SendMessageW(list, LVM_INSERTCOLUMNW, i, &column as *const _ as isize);
    }
    list
}

pub unsafe fn columns(
    list: HWND,
    width: i32,
    dpi: u32,
    search: bool,
    key: SortKey,
    desc: bool,
    settings: &Settings,
) {
    if list.is_null() {
        return;
    }
    let changed = PAGES.with(|pages| {
        let mut pages = pages.borrow_mut();
        let page = pages.entry(list).or_default();
        let old = std::mem::replace(&mut page.end_space, settings.list_end_space);
        let zebra_changed = std::mem::replace(&mut page.zebra, settings.zebra_rows) != settings.zebra_rows;
        if zebra_changed {
            InvalidateRect(list, null(), 0);
        }
        old != settings.list_end_space
    });
    if changed {
        update_end_space(list, settings.list_end_space);
    }
    // Remember the last layout on the window so sorting preserves a manual column resize.
    let geometry = width.clamp(0, 65535) as usize
        | ((dpi.min(32767) as usize) << 16)
        | ((search as usize) << 31);
    let visibility = 1
        | ((settings.show_modified as usize) << 1)
        | ((settings.show_size as usize) << 2)
        | ((settings.show_kind as usize) << 3)
        | ((settings.show_parent as usize) << 4)
        | ((settings.show_extension as usize) << 5)
        | ((settings.show_created as usize) << 6)
        | ((settings.show_accessed as usize) << 7)
        | ((settings.show_attributes as usize) << 8);
    if GetPropW(list, w!("Locus.ListGeometry")) as usize != geometry
        || GetPropW(list, w!("Locus.ListColumns")) as usize != visibility
    {
        SetPropW(list, w!("Locus.ListGeometry"), geometry as _);
        SetPropW(list, w!("Locus.ListColumns"), visibility as _);
        let px = |logical: i32| (logical * dpi as i32 + 48) / 96;
        let usable = (width - GetSystemMetricsForDpi(SM_CXVSCROLL, dpi)).max(0);
        let narrow = usable < px(470);
        let size = if settings.show_size {
            px(if narrow { 70 } else { 82 })
        } else {
            0
        };
        let kind = if settings.show_kind {
            px(if narrow { 72 } else { 82 })
        } else {
            0
        };
        let parent_path = if search && settings.show_parent {
            (usable / 4).max(px(200))
        } else {
            0
        };
        let name_min = (usable / 3).clamp(px(96), px(156));
        let extension = if settings.show_extension { px(80) } else { 0 };
        let created = if settings.show_created { px(152) } else { 0 };
        let accessed = if settings.show_accessed { px(152) } else { 0 };
        let attributes = if settings.show_attributes { px(144) } else { 0 };
        let detail_width = size + kind + parent_path + extension + created + accessed + attributes;
        // Let the date column give up its spare padding before forcing a
        // horizontal scrollbar when the pane is just short of the ideal width.
        let modified = if settings.show_modified {
            (usable - name_min - detail_width)
                .clamp(px(170), px(if narrow { 184 } else { 204 }))
        } else {
            0
        };
        let name = (usable - modified - detail_width).max(name_min);
        for (i, width) in [name, modified, size, kind, parent_path, extension, created, accessed, attributes]
            .into_iter()
            .enumerate()
        {
            // For a resize usually only the name column changes. Setting an
            // unchanged width still makes comctl32 lay out and redraw the control.
            if SendMessageW(list, LVM_GETCOLUMNWIDTH, i, 0) != width as isize {
                SendMessageW(list, LVM_SETCOLUMNWIDTH, i, width as isize);
            }
        }
    }
    let active = SortKey::ALL.iter().position(|&column| column == key).unwrap();
    let arrow = 1 + active * 2 + usize::from(desc);
    if GetPropW(list, w!("Locus.SortArrow")) as usize == arrow {
        return;
    }
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    for i in 0..SortKey::ALL.len() {
        let mut item = HDITEMW {
            mask: HDI_FORMAT,
            ..Default::default()
        };
        if SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as isize) == 0 {
            continue;
        }
        let mut fmt = item.fmt & !(HDF_SORTUP | HDF_SORTDOWN);
        if i == active {
            fmt |= if desc { HDF_SORTDOWN } else { HDF_SORTUP };
        }
        if item.fmt != fmt {
            item.fmt = fmt;
            SendMessageW(header, HDM_SETITEMW, i, &item as *const _ as isize);
        }
    }
    SetPropW(list, w!("Locus.SortArrow"), arrow as _);
}

pub unsafe fn display(info: &mut NMLVDISPINFOW, entries: &[Entry], now: SystemTime) {
    let item = &mut info.item;
    let entry = entries.get(item.iItem as usize);
    if item.mask & LVIF_IMAGE != 0 {
        item.iImage = entry
            .filter(|_| item.iSubItem == 0)
            .map_or(I_IMAGENONE, |e| cached_icon(info.hdr.hwndFrom, e));
    }
    if item.mask & LVIF_TEXT == 0 || item.pszText.is_null() || item.cchTextMax <= 0 {
        return;
    }
    let label = entry
        .map(|e| cell_text(e, item.iSubItem, now))
        .unwrap_or_default();
    write_label(item.pszText, item.cchTextMax, &label);
}

pub(crate) fn cached_icon(list: HWND, entry: &Entry) -> i32 {
    ICONS.with(|cache| cache.borrow_mut().get(list, entry))
}

fn cell_text(entry: &Entry, column: i32, now: SystemTime) -> Cow<'_, str> {
    let Some(&column) = SortKey::ALL.get(column as usize) else { return "".into() };
    match column {
        SortKey::Name => (&entry.name).into(),
        SortKey::Modified => TIMES
            .with(|cache| cache.borrow_mut().get(entry.modified, now))
            .into(),
        SortKey::Size if entry.directory => "".into(),
        SortKey::Size => entry.size.map(size_text).map_or("—".into(), Cow::Owned),
        SortKey::Kind => (&entry.kind).into(),
        SortKey::Parent => entry
            .path
            .parent()
            .map(|p| p.to_string_lossy())
            .unwrap_or_default(),
        SortKey::Extension => entry.extension().into(),
        SortKey::Created | SortKey::Accessed => {
            let time = if column == SortKey::Created {
                entry.details.created
            } else {
                entry.details.accessed
            };
            time.map_or("—".into(), |ticks| {
                TIMES.with(|cache| cache.borrow_mut().get_absolute(ticks.get(), now).into())
            })
        }
        SortKey::Attributes => entry.details.attributes.map_or("—".into(), crate::model::details::attribute_label),
    }
}

#[derive(Default)]
struct TimeLabels {
    interval: u64,
    labels: HashMap<Option<SystemTime>, String>,
    absolute: HashMap<u64, String>,
}

impl TimeLabels {
    fn get_absolute(&mut self, ticks: u64, now: SystemTime) -> String {
        self.update_interval(now);
        self.absolute
            .entry(ticks)
            .or_insert_with(|| absolute_modified_text(crate::model::details::from_filetime(ticks)))
            .clone()
    }
    fn update_interval(&mut self, now: SystemTime) {
        // Local timezone conversion consults Windows timezone rules. Repainted rows
        // can reuse their rendered label until the list's 20-second clock tick.
        let interval = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 20;
        if self.interval != interval || self.labels.len() + self.absolute.len() >= 4096 {
            self.interval = interval;
            self.labels.clear();
            self.absolute.clear();
        }
    }

    fn get(&mut self, modified: Option<SystemTime>, now: SystemTime) -> String {
        self.update_interval(now);
        self.labels
            .entry(modified)
            .or_insert_with(|| modified_text(modified, now))
            .clone()
    }
}

unsafe fn write_label(buffer: *mut u16, capacity: i32, label: &str) {
    if buffer.is_null() || capacity <= 0 {
        return;
    }
    let mut used = 0;
    for c in label.chars() {
        let mut units = [0; 2];
        let encoded = c.encode_utf16(&mut units);
        if used + encoded.len() >= capacity as usize {
            break;
        }
        std::ptr::copy_nonoverlapping(encoded.as_ptr(), buffer.add(used), encoded.len());
        used += encoded.len();
    }
    *buffer.add(used) = 0;
}

pub unsafe fn infotip(info: &mut NMLVGETINFOTIPW, entries: &[Entry]) {
    let Some(entry) = entries.get(info.iItem as usize) else {
        return;
    };
    let text = format!(
        "修改时间  {}\r\n{}",
        absolute_modified_text(entry.modified),
        entry.path.display()
    );
    write_label(info.pszText, info.cchTextMax, &text);
}

#[derive(Clone, Copy)]
struct RowLayout {
    list: HWND,
    client: RECT,
    columns: [RECT; SortKey::ALL.len()],
    font: HFONT,
    images: HIMAGELIST,
    icon_width: i32,
    icon_height: i32,
    gap: i32,
    focused: bool,
    show_focus: bool,
}

impl RowLayout {
    unsafe fn measure(list: HWND) -> Self {
        let mut client = RECT::default();
        GetClientRect(list, &mut client);
        let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
        let columns = std::array::from_fn(|index| column_rect(header, list, index));
        let images = SendMessageW(list, LVM_GETIMAGELIST, LVSIL_SMALL as _, 0) as HIMAGELIST;
        let (mut icon_width, mut icon_height) = (0, 0);
        if images != 0 {
            ImageList_GetIconSize(images, &mut icon_width, &mut icon_height);
        }
        let focused = GetFocus() == list;
        Self {
            list,
            client,
            columns,
            font: SendMessageW(list, WM_GETFONT, 0, 0) as HFONT,
            images,
            icon_width,
            icon_height,
            gap: (5 * GetDpiForWindow(list) as i32 + 48) / 96,
            focused,
            show_focus: focused
                && SendMessageW(list, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0,
        }
    }
}

pub unsafe fn custom_draw(
    info: &mut NMLVCUSTOMDRAW,
    entries: &[Entry],
    now: SystemTime,
    dark: bool,
    highlight_recent: bool,
    zebra: bool,
    recency: Option<&RecencyScale>,
    drop_row: Option<usize>,
) -> isize {
    let draw = &info.nmcd;
    if draw.dwDrawStage == CDDS_PREPAINT {
        ROW_LAYOUT.with(|slot| slot.set(Some(RowLayout::measure(draw.hdr.hwndFrom))));
        return (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize;
    }
    if draw.dwDrawStage == CDDS_POSTPAINT {
        // Explorer's report theme extends column separators all the way through
        // unused space. Keep the column marks in the header and clear only the
        // background below the last real file, inside the current paint clip.
        let list = draw.hdr.hwndFrom;
        let mut blank = RECT::default();
        GetClientRect(list, &mut blank);
        let mut last = RECT::default();
        if let Some(index) = entries.len().checked_sub(1) {
            if SendMessageW(list, LVM_GETITEMRECT, index, &mut last as *mut _ as _) == 0 {
                return CDRF_DODEFAULT as _;
            }
        } else {
            let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
            GetWindowRect(header, &mut last);
            MapWindowPoints(null_mut(), list, (&mut last as *mut RECT).cast(), 2);
        }
        blank.top = last.bottom;
        if blank.top < blank.bottom {
            fill(draw.hdc, blank, background(dark));
        }
        return CDRF_DODEFAULT as _;
    }
    if draw.dwDrawStage != CDDS_ITEMPREPAINT {
        return CDRF_DODEFAULT as isize;
    }
    let Some(entry) = entries.get(draw.dwItemSpec) else {
        return CDRF_DODEFAULT as isize;
    };
    let list = draw.hdr.hwndFrom;
    let dc = draw.hdc;
    let layout = ROW_LAYOUT
        .with(|slot| slot.get().filter(|r| r.list == list))
        .unwrap_or_else(|| RowLayout::measure(list));
    let state = SendMessageW(
        list,
        LVM_GETITEMSTATE,
        draw.dwItemSpec,
        (LVIS_SELECTED | LVIS_FOCUSED) as _,
    ) as u32;
    let drop_target = drop_row == Some(draw.dwItemSpec);
    let selected = state & LVIS_SELECTED != 0;
    let hot = draw.uItemState & CDIS_HOT != 0;
    let colors = Palette::new(dark);
    let row_color = if drop_target {
        colors.tint
    } else if selected {
        if layout.focused {
            colors.tint
        } else {
            colors.muted_line
        }
    } else {
        let plain = if zebra && draw.dwItemSpec % 2 == 1 {
            zebra_background(dark)
        } else {
            background(dark)
        };
        let base = if !highlight_recent {
            plain
        } else {
            let recent = if let Some(scale) = recency {
                relative_row_background(scale.strength(entry), dark)
            } else {
                recent_row_background(modified_age(entry.modified, now), dark)
            };
            // Recency keeps its own hue; stripes only fill the neutral rows.
            if recent == background(dark) {
                plain
            } else {
                recent
            }
        };
        match (hot, dark) {
            // The palette has room in each channel for these hover offsets.
            (true, true) => base + rgb(10, 12, 12),
            (true, false) => base - rgb(10, 10, 10),
            _ => base,
        }
    };
    let saved = SaveDC(dc);
    if !layout.font.is_null() {
        SelectObject(dc, layout.font);
    }
    SetBkMode(dc, TRANSPARENT as _);
    let mut row = draw.rc;
    row.left = layout.client.left;
    row.right = layout.client.right;
    fill(dc, row, row_color);
    let gap = layout.gap;
    for (col, mut cell) in layout.columns.into_iter().enumerate() {
        if cell.right <= cell.left || cell.right <= 0 || cell.left >= layout.client.right {
            continue;
        }
        cell.top = row.top;
        cell.bottom = row.bottom;
        if RectVisible(dc, &cell) == 0 {
            continue;
        }
        cell.left += gap;
        cell.right -= gap;
        if col == 0 && layout.icon_width > 0 {
            let index = ICONS.with(|c| c.borrow_mut().get(list, entry));
            if index >= 0 && cell.right - cell.left >= layout.icon_width {
                ImageList_Draw(
                    layout.images,
                    index,
                    dc,
                    cell.left,
                    cell.top + (cell.bottom - cell.top - layout.icon_height) / 2,
                    ILD_TRANSPARENT,
                );
            }
            cell.left += layout.icon_width + gap;
        }
        let ink = match col {
            PARENT_COLUMN if !selected => colors.accent,
            0 => colors.ink,
            _ => colors.secondary,
        };
        TEXT.with(|cache| {
            cache.borrow_mut().draw(
                dc,
                layout.font,
                &cell_text(entry, col as i32, now),
                &mut cell,
                ink,
                col == 2,
            );
        });
    }
    if drop_target {
        SetDCBrushColor(dc, colors.accent);
        FrameRect(dc, &row, GetStockObject(DC_BRUSH));
        fill(
            dc,
            RECT {
                right: row.left + (gap * 3 / 5).max(2),
                ..row
            },
            colors.accent,
        );
    } else if layout.show_focus && state & LVIS_FOCUSED != 0 {
        DrawFocusRect(dc, &row);
    }
    RestoreDC(dc, saved);
    CDRF_SKIPDEFAULT as isize
}

pub unsafe fn selected(list: HWND) -> Vec<usize> {
    let mut result = Vec::new();
    if list.is_null() {
        return result;
    }
    let mut index = -1;
    loop {
        index = SendMessageW(
            list,
            LVM_GETNEXTITEM,
            index as usize,
            LVNI_SELECTED as isize,
        );
        if index < 0 {
            return result;
        }
        result.push(index as usize);
    }
}

pub unsafe fn select(list: HWND, index: usize) {
    let mask = LVIS_SELECTED | LVIS_FOCUSED;
    let item = LVITEMW {
        stateMask: mask,
        state: mask,
        ..Default::default()
    };
    SendMessageW(list, LVM_SETITEMSTATE, index, &item as *const _ as isize);
    SendMessageW(list, LVM_SETSELECTIONMARK, 0, index as isize);
}

pub unsafe fn clear_selection(list: HWND) {
    let item = LVITEMW {
        stateMask: LVIS_SELECTED | LVIS_FOCUSED,
        ..Default::default()
    };
    SendMessageW(
        list,
        LVM_SETITEMSTATE,
        usize::MAX,
        &item as *const _ as isize,
    );
    SendMessageW(list, LVM_SETSELECTIONMARK, 0, -1);
}

pub unsafe fn hit(list: HWND, x: i32, y: i32) -> Option<usize> {
    if inset_rect(list).is_some_and(|r| PtInRect(&r, POINT { x, y }) != 0) {
        return None;
    }
    let mut info = LVHITTESTINFO {
        pt: POINT { x, y },
        ..Default::default()
    };
    let index = SendMessageW(list, LVM_SUBITEMHITTEST, 0, &mut info as *mut _ as isize);
    usize::try_from(index).ok()
}

pub unsafe fn is_background(list: HWND, point: POINT) -> bool {
    if inset_rect(list).is_some_and(|r| PtInRect(&r, point) != 0) {
        return true;
    }
    let mut client = RECT::default();
    GetClientRect(list, &mut client);
    if PtInRect(&client, point) == 0 || hit(list, point.x, point.y).is_some() {
        return false;
    }
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    let mut bounds = RECT::default();
    GetWindowRect(header, &mut bounds);
    let mut bottom = POINT {
        x: bounds.left,
        y: bounds.bottom,
    };
    ScreenToClient(list, &mut bottom);
    point.y >= bottom.y
}

pub unsafe fn parent_link_at(list: HWND, point: POINT, entries: &[Entry]) -> Option<usize> {
    let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
    let mut bounds = column_rect(header, list, PARENT_COLUMN);
    let gap = (5 * GetDpiForWindow(list) as i32 + 48) / 96;
    bounds.left += gap;
    bounds.right -= gap;
    if point.y < bounds.bottom || point.x < bounds.left || point.x >= bounds.right {
        return None;
    }
    let row = hit(list, point.x, point.y)?;
    let folder = entries.get(row)?.path.parent()?.to_string_lossy();
    if folder.is_empty() {
        return None;
    }
    let font = SendMessageW(list, WM_GETFONT, 0, 0) as HFONT;
    let known_width = TEXT.with(|cache| {
        let cache = cache.borrow();
        if cache.font != font {
            return None;
        }
        cache
            .labels
            .get(folder.as_ref())
            .map(|label| label.full.size.cx)
    });
    if let Some(width) = known_width {
        return (point.x < bounds.left + width).then_some(row);
    }
    let label: Vec<_> = folder.encode_utf16().collect();
    let dc = GetDC(list);
    if dc.is_null() {
        return None;
    }
    let saved = if font.is_null() {
        null_mut()
    } else {
        SelectObject(dc, font)
    };
    let mut size = windows_sys::Win32::Foundation::SIZE::default();
    let measured = GetTextExtentPoint32W(dc, label.as_ptr(), label.len() as i32, &mut size);
    if !saved.is_null() {
        SelectObject(dc, saved);
    }
    ReleaseDC(list, dc);
    (measured != 0 && point.x < bounds.left + size.cx).then_some(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "system" fn test_list_notifications(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        if msg == WM_NOTIFY {
            if let Some(result) = render_notification(lp) {
                return result;
            }
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }

    unsafe extern "system" fn observe_blank_menu(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
        _: usize,
        data: usize,
    ) -> LRESULT {
        if msg == WM_CONTEXTMENU {
            let mut point = POINT {
                x: lp as i16 as i32,
                y: (lp >> 16) as i16 as i32,
            };
            ScreenToClient(hwnd, &mut point);
            (*(data as *const Cell<bool>)).set(wp == hwnd as usize && is_background(hwnd, point));
            return 0;
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }

    #[test]
    fn scrolling_to_the_end_exposes_clickable_background_with_only_real_items() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES,
            });
            let parent = CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                WS_POPUP,
                0,
                0,
                900,
                390,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            SetWindowSubclass(parent, Some(test_list_notifications), 1, 0);
            let list = create(parent, GetStockObject(DEFAULT_GUI_FONT));
            assert!(!list.is_null());
            MoveWindow(list, 7, 9, 790, 320, 0);
            let dpi = GetDpiForWindow(list);
            let mut prefs = Settings::default();
            columns(list, 790, dpi, false, SortKey::Name, false, &prefs);
            let entries: Arc<Vec<_>> = (0..150)
                .map(|n| Entry {
                    path: format!("doc-{n}.txt").into(),
                    details: Default::default(),
                    name: format!("doc-{n}.txt"),
                    directory: false,
                    size: None,
                    modified: None,
                    kind: String::new(),
                })
                .collect::<Vec<_>>()
                .into();
            let mut bounds = RECT::default();
            GetClientRect(list, &mut bounds);
            set_rows(list, &entries, 0);
            assert_eq!(bottom_inset(list), 0);
            SendMessageW(list, WM_VSCROLL, SB_BOTTOM as _, 0);
            let blank =
                inset_rect(list).expect("a full page must reveal padding when scrolled to its end");
            assert!(blank.bottom - blank.top >= 20);
            assert_eq!(blank.bottom, bounds.bottom);
            let point = POINT {
                x: 70,
                y: (blank.top + blank.bottom) / 2,
            };
            assert!(is_background(list, point));
            assert!(hit(list, point.x, point.y).is_none());
            let mut screen = point;
            ClientToScreen(list, &mut screen);
            let hit_test = ((screen.y as u16 as LPARAM) << 16) | screen.x as u16 as LPARAM;
            let pad = PAGES.with(|pages| pages.borrow()[&list].padding_window);
            assert_eq!(
                SendMessageW(pad, WM_NCHITTEST, 0, hit_test),
                HTCLIENT as isize
            );
            let opened = Cell::new(false);
            SetWindowSubclass(list, Some(observe_blank_menu), 1, &opened as *const _ as _);
            SendMessageW(pad, WM_RBUTTONDOWN, 0, 7 | (5 << 16));
            SendMessageW(pad, WM_RBUTTONUP, 0, 7 | (5 << 16));
            assert!(opened.get());
            assert_eq!(SendMessageW(list, LVM_GETITEMCOUNT, 0, 0), 150);
            let mut last = RECT::default();
            SendMessageW(list, LVM_GETITEMRECT, 149, &mut last as *mut _ as _);
            assert!(
                last.bottom <= blank.top && last.top >= 0,
                "last {}..{}, blank {}..{}, top {}, rows/page {}",
                last.top,
                last.bottom,
                blank.top,
                blank.bottom,
                SendMessageW(list, LVM_GETTOPINDEX, 0, 0),
                SendMessageW(list, LVM_GETCOUNTPERPAGE, 0, 0)
            );
            select(list, 149);
            assert_eq!(selected(list), vec![149]);
            SendMessageW(list, WM_VSCROLL, SB_TOP as _, 0);
            assert_eq!(bottom_inset(list), 0);
            for _ in 0..60 {
                SendMessageW(
                    list,
                    WM_MOUSEWHEEL,
                    ((-120i16 as u16 as usize) << 16) as _,
                    0,
                );
                if bottom_inset(list) > 0 {
                    break;
                }
            }
            assert!(
                bottom_inset(list) > 0,
                "mouse wheel reaches the same background"
            );
            SendMessageW(list, WM_MOUSEWHEEL, 120usize << 16, 0);
            assert_eq!(bottom_inset(list), 0);
            SendMessageW(list, LVM_ENSUREVISIBLE, 149, 0);
            assert!(bottom_inset(list) > 0);
            prefs.list_end_space = false;
            columns(list, 790, dpi, false, SortKey::Name, false, &prefs);
            SendMessageW(list, WM_VSCROLL, SB_BOTTOM as _, 0);
            assert_eq!(bottom_inset(list), 0);
            assert_eq!(selected(list), vec![149]);
            prefs.list_end_space = true;
            columns(list, 790, dpi, false, SortKey::Name, false, &prefs);
            let first = Arc::new(entries[..1].to_vec());
            set_rows(list, &first, 0);
            let mut probe = RECT::default();
            SendMessageW(list, LVM_GETITEMRECT, 0, &mut probe as *mut _ as _);
            assert!(probe.top >= 0 && probe.bottom < bounds.bottom);
            assert_eq!(SendMessageW(list, LVM_GETTOPINDEX, 0, 0), 0);
            assert_eq!(bottom_inset(list), 0);
            assert!(is_background(
                list,
                POINT {
                    x: 90,
                    y: bounds.bottom - 38
                }
            ));
            let screen = GetDC(list);
            let dc = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, bounds.right, bounds.bottom);
            ReleaseDC(list, screen);
            let old = SelectObject(dc, bmp);
            for dark in [true, false] {
                apply_theme(list, dark, true);
                for rows in [&first, &Arc::new(vec![])] {
                    set_rows(list, rows, 0);
                    SendMessageW(list, WM_PRINT, dc as _, (PRF_CLIENT | PRF_ERASEBKGND) as _);
                    for x in 2..bounds.right - 2 {
                        assert_eq!(
                            GetPixel(dc, x, bounds.bottom - 38),
                            background(dark),
                            "stray column separator at x={x}, rows={}, dark={dark}",
                            rows.len()
                        );
                    }
                }
            }
            SelectObject(dc, old);
            DeleteObject(bmp);
            DeleteDC(dc);
            DestroyWindow(parent);
        }
    }

    #[test]
    fn recent_row_fill_reaches_both_edges_and_yields_to_selection() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES,
            });
            let list = CreateWindowExW(
                0,
                WC_LISTVIEWW,
                null(),
                WS_POPUP | LVS_REPORT | LVS_OWNERDATA,
                0,
                0,
                180,
                64,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!list.is_null());
            // Reorder two narrow columns, leaving visible space after the last one.
            for i in 0..2 {
                let column = LVCOLUMNW {
                    mask: LVCF_WIDTH | LVCF_SUBITEM,
                    cx: 64,
                    iSubItem: i,
                    ..Default::default()
                };
                assert_eq!(
                    SendMessageW(list, LVM_INSERTCOLUMNW, i as _, &column as *const _ as _),
                    i as isize
                );
            }
            let order = [1i32, 0];
            assert_ne!(
                SendMessageW(
                    list,
                    LVM_SETCOLUMNORDERARRAY,
                    order.len(),
                    order.as_ptr() as _
                ),
                0
            );
            let rows = [Entry {
                path: "recent.txt".into(),
                details: Default::default(),
                name: "recent.txt".into(),
                directory: false,
                size: None,
                modified: Some(UNIX_EPOCH),
                kind: String::new(),
            }];
            SendMessageW(list, LVM_SETITEMCOUNT, rows.len(), 0);
            let screen = GetDC(list);
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, 180, 24);
            ReleaseDC(list, screen);
            assert!(!bitmap.is_null());
            let original = SelectObject(dc, bitmap);
            let mut info = NMLVCUSTOMDRAW::default();
            info.nmcd.hdr.hwndFrom = list;
            info.nmcd.hdc = dc;
            // The control's item rectangle can be narrower than its client area.
            info.nmcd.rc = RECT {
                left: 12,
                top: 0,
                right: 90,
                bottom: 24,
            };
            let mut sample = |seconds, dark, hot, enabled| {
                PatBlt(dc, 0, 0, 180, 24, BLACKNESS);
                let now = UNIX_EPOCH + std::time::Duration::from_secs(seconds);
                info.nmcd.dwDrawStage = CDDS_PREPAINT;
                custom_draw(&mut info, &rows, now, dark, enabled, false, None, None);
                info.nmcd.dwDrawStage = CDDS_ITEMPREPAINT;
                info.nmcd.uItemState = if hot { CDIS_HOT } else { 0 };
                custom_draw(&mut info, &rows, now, dark, enabled, false, None, None);
                let color = GetPixel(dc, 2, 2);
                assert_eq!(GetPixel(dc, 68, 2), color);
                assert_eq!(GetPixel(dc, 177, 2), color);
                color
            };
            for dark in [false, true] {
                clear_selection(list);
                for (seconds, age) in [
                    (599, ModifiedAge::LastTenMinutes),
                    (600, ModifiedAge::LastHour),
                    (3600, ModifiedAge::LastDay),
                    (86400, ModifiedAge::Other),
                ] {
                    assert_eq!(
                        sample(seconds, dark, false, true),
                        recent_row_background(age, dark)
                    );
                }
                assert_eq!(sample(1, dark, false, false), background(dark));
                let hot_recent = sample(1, dark, true, true);
                assert_ne!(hot_recent, sample(1, dark, false, true));
                assert_ne!(hot_recent, sample(86400, dark, true, true));
                select(list, 0);
                let selected = sample(1, dark, false, true);
                assert_ne!(
                    selected,
                    recent_row_background(ModifiedAge::LastTenMinutes, dark)
                );
                assert_eq!(selected, sample(86400, dark, true, true));
            }
            clear_selection(list);
            let stamp = |value| UNIX_EPOCH + std::time::Duration::from_secs(value);
            let scale = RecencyScale {
                cutoffs: std::array::from_fn(|i| stamp(5 - i as u64)),
                oldest: Some(UNIX_EPOCH),
            };
            let mut ranked_row = rows.clone();
            for dark in [false, true] {
                let colors = Palette::new(dark);
                let now = UNIX_EPOCH + std::time::Duration::from_secs(10 * 86_400);
                info.nmcd.uItemState = 0;
                for level in 0..=5 {
                    ranked_row[0].modified = Some(stamp(level));
                    for is_folder in [false, true] {
                        ranked_row[0].directory = is_folder;
                        custom_draw(&mut info, &ranked_row, now, dark, true, false, Some(&scale), None);
                        assert_eq!(GetPixel(dc, 177, 2), relative_row_background(level as u8, dark));
                    }
                }
                select(list, 0);
                custom_draw(&mut info, &ranked_row, now, dark, true, false, Some(&scale), None);
                assert_ne!(GetPixel(dc, 177, 2), relative_row_background(5, dark));
                clear_selection(list);
                custom_draw(&mut info, &ranked_row, now, dark, true, false, Some(&scale), Some(0));
                assert_eq!(GetPixel(dc, 1, 12), colors.accent);
                assert_eq!(GetPixel(dc, 177, 2), colors.tint);
                assert!(selected(list).is_empty());
                custom_draw(&mut info, &rows, UNIX_EPOCH, dark, true, false, None, None);
                assert_ne!(GetPixel(dc, 1, 12), colors.accent);
            }
            ROW_LAYOUT.with(|layout| layout.set(None));
            SelectObject(dc, original);
            DeleteObject(bitmap);
            DeleteDC(dc);
            DestroyWindow(list);
        }
    }

    #[test]
    fn zebra_shades_alternate_neutral_rows_and_yields_to_recency_and_selection() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES,
            });
            let list = CreateWindowExW(
                0,
                WC_LISTVIEWW,
                null(),
                WS_POPUP | LVS_REPORT | LVS_OWNERDATA,
                0,
                0,
                180,
                64,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            );
            assert!(!list.is_null());
            let column = LVCOLUMNW {
                mask: LVCF_WIDTH | LVCF_SUBITEM,
                cx: 160,
                iSubItem: 0,
                ..Default::default()
            };
            SendMessageW(list, LVM_INSERTCOLUMNW, 0, &column as *const _ as _);
            let old = UNIX_EPOCH;
            let rows: Vec<Entry> = (0..2)
                .map(|n| Entry {
                    path: format!("row{n}.txt").into(),
                    details: Default::default(),
                    name: format!("row{n}.txt"),
                    directory: false,
                    size: None,
                    modified: Some(old),
                    kind: String::new(),
                })
                .collect();
            SendMessageW(list, LVM_SETITEMCOUNT, rows.len(), 0);
            let screen = GetDC(list);
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, 180, 24);
            ReleaseDC(list, screen);
            let original = SelectObject(dc, bitmap);
            let mut info = NMLVCUSTOMDRAW::default();
            info.nmcd.hdr.hwndFrom = list;
            info.nmcd.hdc = dc;
            info.nmcd.rc = RECT { left: 0, top: 0, right: 180, bottom: 24 };
            let now = UNIX_EPOCH + std::time::Duration::from_secs(10 * 86_400);
            let paint = |info: &mut NMLVCUSTOMDRAW, index: usize, zebra: bool, highlight: bool| {
                PatBlt(dc, 0, 0, 180, 24, BLACKNESS);
                info.nmcd.dwItemSpec = index;
                info.nmcd.uItemState = 0;
                info.nmcd.dwDrawStage = CDDS_PREPAINT;
                custom_draw(info, &rows, now, false, highlight, zebra, None, None);
                info.nmcd.dwDrawStage = CDDS_ITEMPREPAINT;
                custom_draw(info, &rows, now, false, highlight, zebra, None, None);
                GetPixel(dc, 90, 12)
            };
            clear_selection(list);
            for dark in [false, true] {
                assert_ne!(zebra_background(dark), background(dark));
            }
            assert_eq!(paint(&mut info, 0, true, false), background(false));
            assert_eq!(paint(&mut info, 1, true, false), zebra_background(false));
            assert_eq!(paint(&mut info, 0, false, false), background(false));
            assert_eq!(paint(&mut info, 1, false, false), background(false));
            // A freshly modified row keeps its recency hue instead of the stripe.
            let mut fresh = rows.clone();
            fresh[1].modified = Some(now);
            info.nmcd.dwItemSpec = 1;
            info.nmcd.dwDrawStage = CDDS_ITEMPREPAINT;
            PatBlt(dc, 0, 0, 180, 24, BLACKNESS);
            custom_draw(&mut info, &fresh, now, false, true, true, None, None);
            assert_eq!(
                GetPixel(dc, 90, 12),
                recent_row_background(ModifiedAge::LastTenMinutes, false)
            );
            // Selection overrides the stripe entirely.
            select(list, 1);
            assert_ne!(paint(&mut info, 1, true, false), zebra_background(false));
            clear_selection(list);
            ROW_LAYOUT.with(|layout| layout.set(None));
            SelectObject(dc, original);
            DeleteObject(bitmap);
            DeleteDC(dc);
            DestroyWindow(list);
        }
    }

    #[test]
    fn cached_cell_text_matches_native_pixels_across_widths_and_palettes() {
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as _,
                    biWidth: 350,
                    biHeight: -36,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = null_mut();
            let bitmap = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut pixels, null_mut(), 0);
            assert!(!bitmap.is_null());
            let old_bitmap = SelectObject(dc, bitmap);
            let fonts = crate::chrome::Fonts::new(96);
            let old_font = SelectObject(dc, fonts.body);
            SetBkMode(dc, TRANSPARENT as _);
            let mut cache = TextCache::default();
            for value in [
                "Document_42.txt",
                "更新 · 35 分钟前",
                "123.4 KiB",
                "cafe\u{301} 📁.txt",
                "مجلد — 01",
            ] {
                for width in [4, 28, 73, 280, 28] {
                    for (right, ink) in [(false, rgb(0, 111, 58)), (true, rgb(87, 39, 140))] {
                        let mut rect = RECT {
                            left: 5,
                            top: 1,
                            right: 5 + width,
                            bottom: 32,
                        };
                        let snapshot = || {
                            GdiFlush();
                            std::slice::from_raw_parts(pixels.cast::<u32>(), 350 * 36).to_vec()
                        };
                        PatBlt(dc, 0, 0, 350, 36, WHITENESS);
                        text(
                            dc,
                            value,
                            &mut rect,
                            ink,
                            if right { DT_RIGHT } else { DT_LEFT },
                        );
                        let expected = snapshot();
                        // The second draw also covers the cached ellipsis path.
                        for _ in 0..2 {
                            PatBlt(dc, 0, 0, 350, 36, WHITENESS);
                            cache.draw(dc, fonts.body, value, &mut rect, ink, right);
                            let actual = snapshot();
                            assert!(
                                expected == actual,
                                "unequal pixels for {value:?}, width={width}, right={right}"
                            );
                        }
                    }
                }
            }
            SelectObject(dc, old_font);
            SelectObject(dc, old_bitmap);
            DeleteObject(bitmap);
            DeleteDC(dc);
        }
    }

    #[test]
    fn native_column_order_survives_visibility_changes_and_moves_parent_link_hits() {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
                dwICC: ICC_LISTVIEW_CLASSES,
            });
            let parent = CreateWindowExW(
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
                null_mut(),
                null(),
            );
            assert!(!parent.is_null());
            struct Window(HWND);
            impl Drop for Window {
                fn drop(&mut self) {
                    unsafe {
                        DestroyWindow(self.0);
                    }
                }
            }
            let _window = Window(parent);
            let list = create(parent, GetStockObject(DEFAULT_GUI_FONT) as HFONT);
            assert!(!list.is_null());
            MoveWindow(list, 0, 0, 1100, 250, 0);
            let dpi = GetDpiForWindow(list);
            let mut settings = Settings {
                show_size: true,
                show_parent: true,
                ..Settings::default()
            };
            // This double-pane width used to overflow as soon as a vertical scrollbar appeared.
            let pane_width = 520 * dpi as i32 / 96;
            columns(list, pane_width, dpi, false, SortKey::Name, false, &settings);
            let occupied: i32 = (0..SortKey::ALL.len())
                .map(|column| SendMessageW(list, LVM_GETCOLUMNWIDTH, column, 0) as i32)
                .sum();
            assert!(occupied <= pane_width - GetSystemMetricsForDpi(SM_CXVSCROLL, dpi));
            columns(list, 1100, dpi, true, SortKey::Name, false, &settings);
            let header = SendMessageW(list, LVM_GETHEADER, 0, 0) as HWND;
            assert_ne!(
                GetWindowLongPtrW(header, GWL_STYLE) as u32 & HDS_DRAGDROP,
                0
            );
            let start_name_drag = NMHEADERW {
                hdr: NMHDR {
                    hwndFrom: header,
                    idFrom: GetDlgCtrlID(header) as _,
                    code: HDN_BEGINDRAG,
                },
                iItem: 0,
                ..Default::default()
            };
            assert_eq!(
                SendMessageW(
                    list,
                    WM_NOTIFY,
                    start_name_drag.hdr.idFrom,
                    &start_name_drag as *const _ as _
                ),
                0
            );
            let order = [4i32, 2, 0, 3, 1, 8, 5, 7, 6];
            assert_ne!(
                SendMessageW(
                    list,
                    LVM_SETCOLUMNORDERARRAY,
                    order.len(),
                    order.as_ptr() as _
                ),
                0
            );
            let name = column_rect(header, list, 0);
            assert!(name.left > column_rect(header, list, 2).left);
            let rows = [Entry {
                path: r"C:\x\file.txt".into(),
                details: Default::default(),
                name: "file.txt".into(),
                directory: false,
                size: Some(1),
                modified: None,
                kind: "TXT".into(),
            }];
            SendMessageW(list, LVM_SETITEMCOUNT, rows.len(), 0);
            let mut rect = RECT::default();
            assert_ne!(
                SendMessageW(list, LVM_GETITEMRECT, 0, &mut rect as *mut _ as _),
                0
            );
            let parent_col = column_rect(header, list, PARENT_COLUMN);
            let gap = (5 * dpi as i32 + 48) / 96;
            let point = POINT {
                x: parent_col.left + gap + 1,
                y: (rect.top + rect.bottom) / 2,
            };
            assert_eq!(parent_link_at(list, point, &rows), Some(0));
            assert_eq!(
                parent_link_at(
                    list,
                    POINT {
                        x: name.left + gap,
                        ..point
                    },
                    &rows
                ),
                None
            );
            assert_eq!(
                parent_link_at(
                    list,
                    POINT {
                        x: parent_col.right - gap - 1,
                        ..point
                    },
                    &rows
                ),
                None
            );
            assert_eq!(
                parent_link_at(
                    list,
                    POINT {
                        y: rect.bottom + 8,
                        ..point
                    },
                    &rows
                ),
                None
            );

            settings.show_parent = false;
            columns(list, 1100, dpi, true, SortKey::Size, true, &settings);
            assert_eq!(parent_link_at(list, point, &rows), None);
            settings.show_parent = true;
            columns(list, 1100, dpi, true, SortKey::Size, true, &settings);
            assert_eq!(parent_link_at(list, point, &rows), Some(0));
            let mut current = [0i32; SortKey::ALL.len()];
            assert_ne!(
                SendMessageW(
                    list,
                    LVM_GETCOLUMNORDERARRAY,
                    current.len(),
                    current.as_mut_ptr() as _
                ),
                0
            );
            assert_eq!(current, order);
            settings.show_extension = true;
            settings.show_created = true;
            settings.show_accessed = true;
            settings.show_attributes = true;
            columns(list, 1100, dpi, true, SortKey::Created, true, &settings);
            for i in 5..SortKey::ALL.len() {
                assert!(SendMessageW(list, LVM_GETCOLUMNWIDTH, i, 0) > 0);
                let mut item = HDITEMW { mask: HDI_FORMAT, ..Default::default() };
                SendMessageW(header, HDM_GETITEMW, i, &mut item as *mut _ as _);
                assert_eq!(item.fmt & (HDF_SORTUP | HDF_SORTDOWN), if i == 6 { HDF_SORTDOWN } else { 0 });
            }
            let mut file = crate::model::entry(r"C:\docs\example.txt".into(), false, None, None);
            let now = SystemTime::now();
            assert_eq!(cell_text(&file, 5, now), "txt");
            assert_eq!(cell_text(&file, 7, now), "—");
            file.details.created = crate::model::details::to_filetime(UNIX_EPOCH);
            file.details.attributes = Some(33);
            assert_eq!(cell_text(&file, 6, now), absolute_modified_text(Some(UNIX_EPOCH)));
            assert_eq!(cell_text(&file, 8, now), "只读 · 存档");
        }
    }

    #[test]
    fn icon_misses_share_one_lookup_and_notify_only_interested_panes() {
        let (requests, jobs) = mpsc::channel();
        let (done, results) = mpsc::channel();
        let mut cache = IconCache {
            images: 0,
            file: 3,
            folder: 4,
            by_kind: HashMap::new(),
            requests,
            results,
        };
        let file = Entry {
            path: "map.txt".into(),
            details: Default::default(),
            name: "map.txt".into(),
            directory: false,
            size: None,
            modified: None,
            kind: "TXT 文件".into(),
        };
        let first = 1usize as HWND;
        let second = 2usize as HWND;
        assert_eq!(cache.get(first, &file), 3);
        assert_eq!(cache.get(second, &file), 3);
        assert_eq!(cache.get(first, &file), 3);
        let job = jobs.try_recv().unwrap();
        assert_eq!(job.notify, first as usize);
        assert!(jobs.try_recv().is_err());
        done.send((job.kind, 42)).unwrap();
        assert_eq!(cache.collect_ready(), [first, second]);
        assert!(cache.collect_ready().is_empty());
        assert_eq!(cache.get(first, &file), 42);
        assert!(jobs.try_recv().is_err());
    }

    #[test]
    fn cached_time_labels_follow_the_relative_clock() {
        let mut cache = TimeLabels::default();
        let timestamp = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        assert!(cache.get(Some(timestamp), timestamp).contains("刚刚"));
        let minute = timestamp + std::time::Duration::from_secs(60);
        assert!(cache.get(Some(timestamp), minute).contains("1 分钟前"));
    }

    #[test]
    fn virtual_labels_respect_the_windows_buffer_without_splitting_a_surrogate_pair() {
        let entry = Entry {
            path: "a📁b".into(),
            details: Default::default(),
            name: "a📁b".into(),
            directory: true,
            size: None,
            modified: None,
            kind: "文件夹".into(),
        };
        let mut buffer = [u16::MAX; 6];
        let mut info = NMLVDISPINFOW::default();
        info.item.mask = LVIF_TEXT;
        info.item.pszText = buffer.as_mut_ptr();
        for (capacity, expected) in [(1, ""), (3, "a"), (4, "a📁"), (5, "a📁b")] {
            buffer.fill(u16::MAX);
            info.item.cchTextMax = capacity;
            unsafe { display(&mut info, std::slice::from_ref(&entry), SystemTime::now()) };
            let end = buffer.iter().position(|c| *c == 0).unwrap();
            assert_eq!(String::from_utf16(&buffer[..end]).unwrap(), expected);
            assert_eq!(buffer[capacity as usize], u16::MAX);
        }
    }
}
