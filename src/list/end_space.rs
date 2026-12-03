use super::*;

pub fn bottom_inset(list: HWND) -> i32 {
    PAGES.with(|pages| pages.borrow().get(&list).map_or(0, |page| page.inset))
}

pub fn padding_window(list: HWND) -> HWND {
    PAGES.with(|pages| {
        pages
            .borrow()
            .get(&list)
            .map_or(null_mut(), |page| page.padding_window)
    })
}

pub(super) unsafe fn update_end_space(list: HWND, toward_end: bool) {
    let Some((enabled, inset, count)) = PAGES.with(|pages| {
        let pages = pages.borrow();
        let page = pages.get(&list)?;
        (!page.resizing && !page.padding_window.is_null() && (page.end_space || page.inset != 0))
            .then_some((page.end_space, page.inset, page.rows.len()))
    }) else {
        return;
    };
    if inset == 0 && !toward_end {
        return;
    }
    let mut client = RECT::default();
    GetClientRect(list, &mut client);
    let mut last = RECT::default();
    let valid =
        count > 0 && SendMessageW(list, LVM_GETITEMRECT, count - 1, &mut last as *mut _ as _) != 0;
    let needed = ((last.bottom - last.top) * 3).min((client.bottom + inset) / 4);
    let next = if !enabled || !valid || needed <= 0 {
        0
    } else if inset == 0 {
        if last.bottom > client.bottom || client.bottom - last.bottom >= needed {
            return;
        }
        needed
    } else if (!toward_end && last.bottom > client.bottom) || client.bottom - last.bottom >= needed
    {
        0
    } else {
        return;
    };
    if next == inset {
        return;
    }
    // Shrink the actual list viewport at its scroll limit. The exposed area is
    // real background, so UI Automation, selection and End still see only files.
    PAGES.with(|pages| {
        if let Some(page) = pages.borrow_mut().get_mut(&list) {
            page.inset = next;
            page.resizing = true;
        }
    });
    let mut old = RECT::default();
    GetWindowRect(list, &mut old);
    SetWindowPos(
        list,
        null_mut(),
        0,
        0,
        old.right - old.left,
        (old.bottom - old.top + inset - next).max(1),
        SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER,
    );
    if next > 0 {
        SendMessageW(list, LVM_ENSUREVISIBLE, count - 1, 0);
    }
    PAGES.with(|pages| {
        if let Some(page) = pages.borrow_mut().get_mut(&list) {
            page.resizing = false;
        }
    });
}

pub(super) unsafe fn inset_rect(list: HWND) -> Option<RECT> {
    let pad = PAGES.with(|pages| {
        pages
            .borrow()
            .get(&list)
            .filter(|page| page.inset > 0)
            .map(|page| page.padding_window)
    })?;
    let mut rect = RECT::default();
    GetWindowRect(pad, &mut rect);
    MapWindowPoints(null_mut(), list, (&mut rect as *mut RECT).cast(), 2);
    Some(rect)
}

pub(super) unsafe fn place_padding(list: HWND) {
    let Some((pad, inset)) = PAGES.with(|pages| {
        pages
            .borrow()
            .get(&list)
            .map(|page| (page.padding_window, page.inset))
    }) else {
        return;
    };
    if pad.is_null() {
        return;
    }
    if inset == 0 || GetWindowLongW(list, GWL_STYLE) as u32 & WS_VISIBLE == 0 {
        if GetWindowLongW(pad, GWL_STYLE) as u32 & WS_VISIBLE != 0 {
            ShowWindow(pad, SW_HIDE);
        }
        return;
    }
    let mut window = RECT::default();
    GetWindowRect(list, &mut window);
    MapWindowPoints(
        null_mut(),
        GetParent(list),
        (&mut window as *mut RECT).cast(),
        2,
    );
    SetWindowPos(
        pad,
        null_mut(),
        window.left,
        window.bottom,
        window.right - window.left,
        inset,
        SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
    );
}

pub(super) unsafe extern "system" fn padding_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let list = data as HWND;
    match msg {
        WM_PAINT | WM_PRINTCLIENT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = if msg == WM_PAINT {
                BeginPaint(hwnd, &mut ps)
            } else {
                wp as HDC
            };
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect);
            let dark = PAGES.with(|p| p.borrow().get(&list).is_some_and(|v| v.dark));
            fill(dc, rect, background(dark));
            if msg == WM_PAINT {
                EndPaint(hwnd, &ps);
            }
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => return SendMessageW(list, msg, wp, lp),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(list);
            if wp & (MK_SHIFT | MK_CONTROL) as usize == 0 {
                clear_selection(list);
            }
            return 0;
        }
        WM_LBUTTONDBLCLK => {
            let mut point = POINT {
                x: lp as i16 as i32,
                y: (lp >> 16) as i16 as i32,
            };
            MapWindowPoints(hwnd, list, &mut point, 1);
            return SendMessageW(
                list,
                msg,
                wp,
                (point.x as u16 as LPARAM) | ((point.y as u16 as LPARAM) << 16),
            );
        }
        WM_RBUTTONUP => {
            let mut point = POINT {
                x: lp as i16 as i32,
                y: (lp >> 16) as i16 as i32,
            };
            ClientToScreen(hwnd, &mut point);
            return SendMessageW(
                list,
                WM_CONTEXTMENU,
                list as usize,
                (point.x as u16 as LPARAM) | ((point.y as u16 as LPARAM) << 16),
            );
        }
        WM_CONTEXTMENU => return SendMessageW(list, WM_CONTEXTMENU, list as usize, lp),
        WM_NCDESTROY => {
            PAGES.with(|pages| {
                if let Some(page) = pages.borrow_mut().get_mut(&list) {
                    page.padding_window = null_mut();
                    page.inset = 0;
                }
            });
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}
