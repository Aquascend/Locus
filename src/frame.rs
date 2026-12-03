use std::{
    cell::Cell,
    ptr::{null, null_mut},
};
use windows_sys::core::w;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    UI::{
        Controls::{DRAWITEMSTRUCT, MARGINS, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED, ODT_BUTTON},
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT},
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

use crate::chrome::{ADDRESS_OFFSET, TOOLBAR_HEIGHT};

thread_local! {
    // Each top-level Locus window owns one UI thread. This stays readable during
    // reentrant frame messages while App is applying a layout.
    static BOTTOM: Cell<bool> = const { Cell::new(false) };
}
pub const BUTTON_WIDTH: i32 = 46;
const MINIMIZE: u32 = 120;
const ZOOM: u32 = 121;
const CLOSE: u32 = 122;

pub unsafe fn create_buttons(parent: HWND, font: HFONT) -> [HWND; 3] {
    [
        (MINIMIZE, w!("最小化")),
        (ZOOM, w!("最大化")),
        (CLOSE, w!("关闭")),
    ]
    .map(|(id, text)| {
        let hwnd = CreateWindowExW(
            0,
            w!("BUTTON"),
            text,
            WS_CHILD | BS_OWNERDRAW as u32,
            0,
            0,
            0,
            0,
            parent,
            id as usize as _,
            null_mut(),
            null(),
        );
        if !hwnd.is_null() {
            SendMessageW(hwnd, WM_SETFONT, font as _, 0);
            SetWindowSubclass(hwnd, Some(caption_button), 1, 0);
        }
        hwnd
    })
}

unsafe extern "system" fn caption_button(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    inside: usize,
) -> LRESULT {
    if msg == WM_MOUSEMOVE && inside == 0 {
        let mut track = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as _,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            ..Default::default()
        };
        if TrackMouseEvent(&mut track) != 0 {
            SetWindowSubclass(hwnd, Some(caption_button), id, 1);
            InvalidateRect(hwnd, null(), 0);
        }
    } else if msg == 0x02a3 {
        // WM_MOUSELEAVE
        SetWindowSubclass(hwnd, Some(caption_button), id, 0);
        InvalidateRect(hwnd, null(), 0);
    }
    DefSubclassProc(hwnd, msg, w, l)
}

pub unsafe fn draw_button(parent: HWND, item: &DRAWITEMSTRUCT, dark: bool) -> bool {
    if item.CtlType != ODT_BUTTON {
        return false;
    }
    let glyph = match item.CtlID {
        MINIMIZE => 0xe921u16,
        ZOOM if IsZoomed(parent) != 0 => 0xe923,
        ZOOM => 0xe922,
        CLOSE => 0xe8bb,
        _ => return false,
    };
    let mut point = POINT::default();
    let hot = GetCursorPos(&mut point) != 0
        && ScreenToClient(item.hwndItem, &mut point) != 0
        && PtInRect(&item.rcItem, point) != 0;
    let (fg, bg) = crate::chrome::caption_button_colors(
        dark,
        hot,
        item.itemState & ODS_SELECTED != 0,
        item.CtlID == CLOSE,
    );
    let saved = SaveDC(item.hDC);
    SetDCBrushColor(item.hDC, bg);
    FillRect(item.hDC, &item.rcItem, GetStockObject(DC_BRUSH) as _);
    SetBkMode(item.hDC, TRANSPARENT as i32);
    SetTextColor(item.hDC, fg);
    SelectObject(item.hDC, SendMessageW(item.hwndItem, WM_GETFONT, 0, 0) as _);
    let mut rect = item.rcItem;
    DrawTextW(
        item.hDC,
        &glyph,
        1,
        &mut rect,
        DT_SINGLELINE | DT_CENTER | DT_VCENTER,
    );
    if item.itemState & (ODS_FOCUS | ODS_NOFOCUSRECT) == ODS_FOCUS {
        InflateRect(&mut rect, -3, -3);
        DrawFocusRect(item.hDC, &rect);
    }
    RestoreDC(item.hDC, saved);
    true
}

pub unsafe fn button_command(parent: HWND, w: WPARAM, child: HWND) -> bool {
    if child.is_null() || w >> 16 != BN_CLICKED as usize {
        return false;
    }
    let command = match w as u16 as u32 {
        MINIMIZE => SC_MINIMIZE,
        ZOOM if IsZoomed(parent) != 0 => SC_RESTORE,
        ZOOM => SC_MAXIMIZE,
        CLOSE => SC_CLOSE,
        _ => return false,
    };
    PostMessageW(parent, WM_SYSCOMMAND, command as _, 0);
    true
}

unsafe fn extend(hwnd: HWND) {
    let dpi = GetDpiForWindow(hwnd).max(96);
    let margins = MARGINS {
        cyTopHeight: if BOTTOM.get() {
            0
        } else {
            (TOOLBAR_HEIGHT * dpi as i32 + 48) / 96
        },
        ..Default::default()
    };
    DwmExtendFrameIntoClientArea(hwnd, &margins);
}

pub unsafe fn set_toolbar_position(hwnd: HWND, bottom: bool) {
    BOTTOM.set(bottom);
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    let wanted = if bottom {
        style & !WS_CAPTION
    } else {
        style | WS_CAPTION
    };
    if wanted != style {
        SetWindowLongW(hwnd, GWL_STYLE, wanted as i32);
    }
    extend(hwnd);
    SetWindowPos(
        hwnd,
        null_mut(),
        0,
        0,
        0,
        0,
        SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
    );
}

unsafe fn client_bounds(hwnd: HWND, w: WPARAM, l: LPARAM) -> isize {
    // The first field is the proposed window RECT with either WM_NCCALCSIZE form.
    let bounds = l as *mut RECT;
    let window_top = (*bounds).top;
    DefWindowProcW(hwnd, WM_NCCALCSIZE, w, l);
    // Keep DefWindowProc's system-managed side and bottom sizing borders.
    (*bounds).top = if IsZoomed(hwnd) != 0 {
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            &mut monitor,
        ) != 0
        {
            window_top.max(monitor.rcWork.top)
        } else {
            window_top + GetSystemMetricsForDpi(SM_CYSIZEFRAME, GetDpiForWindow(hwnd))
        }
    } else {
        window_top
    };
    0
}

unsafe fn hit_test(
    hwnd: HWND,
    w: WPARAM,
    l: LPARAM,
    interactive: impl Fn(i32, i32) -> bool,
) -> isize {
    let screen = POINT {
        x: l as i16 as i32,
        y: (l >> 16) as i16 as i32,
    };
    let mut window = RECT::default();
    GetWindowRect(hwnd, &mut window);
    let mut client = screen;
    ScreenToClient(hwnd, &mut client);
    let dpi = GetDpiForWindow(hwnd).max(96);
    let logical_y = client.y * 96 / dpi as i32;
    let in_header = if BOTTOM.get() {
        let mut bounds = RECT::default();
        GetClientRect(hwnd, &mut bounds);
        (0..ADDRESS_OFFSET).contains(&logical_y)
            || (client.y < bounds.bottom
                && logical_y >= bounds.bottom * 96 / dpi as i32 - TOOLBAR_HEIGHT)
    } else {
        (0..TOOLBAR_HEIGHT).contains(&logical_y)
    };
    if !BOTTOM.get() && in_header && screen.x >= window.right - 168 * dpi as i32 / 96 {
        // DWM may decline hit testing while the frame is transitioning between
        // monitors or maximize states. The accessible title bar still reports
        // each actual system button's bounds in screen coordinates.
        let mut bar = TITLEBARINFOEX {
            cbSize: size_of::<TITLEBARINFOEX>() as u32,
            ..Default::default()
        };
        SendMessageW(
            hwnd,
            WM_GETTITLEBARINFOEX,
            0,
            (&mut bar as *mut TITLEBARINFOEX) as isize,
        );
        for (index, hit) in [(2, HTMINBUTTON), (3, HTMAXBUTTON), (5, HTCLOSE)] {
            let rect = bar.rgrect[index];
            if screen.x >= rect.left
                && screen.x < rect.right
                && screen.y >= rect.top
                && screen.y < rect.bottom
            {
                return hit as isize;
            }
        }
    }
    let padded = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
    let edge_x = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + padded;
    let edge_y = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + padded;
    let resizable = IsZoomed(hwnd) == 0;
    if resizable && screen.y < window.top + edge_y {
        if screen.x < window.left + edge_x {
            return HTTOPLEFT as isize;
        }
        if screen.x >= window.right - edge_x {
            return HTTOPRIGHT as isize;
        }
        return HTTOP as isize;
    }
    let native = DefWindowProcW(hwnd, WM_NCHITTEST, w, l);
    if resizable && (HTLEFT as isize..=HTBOTTOMRIGHT as isize).contains(&native) {
        return native;
    }
    if in_header {
        let child = ChildWindowFromPointEx(hwnd, client, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT);
        if (child.is_null() || child == hwnd) && !interactive(client.x, client.y) {
            return HTCAPTION as isize;
        }
    }
    HTCLIENT as isize
}

unsafe fn system_menu(hwnd: HWND, point: LPARAM) {
    let menu = GetSystemMenu(hwnd, 0);
    if menu.is_null() {
        return;
    }
    let maximized = IsZoomed(hwnd) != 0;
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    for (command, enabled) in [
        (SC_RESTORE, maximized),
        (SC_MOVE, !maximized),
        (SC_SIZE, !maximized && style & WS_THICKFRAME != 0),
        (SC_MAXIMIZE, !maximized && style & WS_MAXIMIZEBOX != 0),
        (SC_MINIMIZE, style & WS_MINIMIZEBOX != 0),
    ] {
        EnableMenuItem(
            menu,
            command,
            MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED },
        );
    }
    let command = TrackPopupMenuEx(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        point as i16 as i32,
        (point >> 16) as i16 as i32,
        hwnd,
        std::ptr::null(),
    );
    if command != 0 {
        PostMessageW(hwnd, WM_SYSCOMMAND, command as usize, 0);
    }
}

pub unsafe fn handle(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    interactive: impl Fn(i32, i32) -> bool,
) -> Option<LRESULT> {
    if msg == WM_NCCALCSIZE && l != 0 {
        return Some(client_bounds(hwnd, w, l));
    }
    if msg == WM_NCRBUTTONUP && w == HTCAPTION as usize {
        system_menu(hwnd, l);
        return Some(0);
    }
    let mut result = 0;
    if !BOTTOM.get() && DwmDefWindowProc(hwnd, msg, w, l, &mut result) != 0 {
        return Some(result);
    }
    match msg {
        WM_NCHITTEST => Some(hit_test(hwnd, w, l, interactive)),
        WM_ACTIVATE | WM_DWMCOMPOSITIONCHANGED | WM_DPICHANGED => {
            extend(hwnd);
            None
        }
        _ => None,
    }
}
