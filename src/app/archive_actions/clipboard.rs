use super::*;
use std::sync::atomic::Ordering;

pub(super) const CLASS_NAME: &str = "Locus.ArchiveClipboard";
const CLASS: *const u16 = w!("Locus.ArchiveClipboard");
const READY: u32 = WM_APP + 1;
// Only one export can own the clipboard, even across independent Locus windows.
// Never hold this lock while calling USER32 or waiting for archive I/O.
static ACTIVE: Mutex<Option<(usize, Arc<Export>)>> = Mutex::new(None);
struct Host {
    hwnd: usize,
    thread: JoinHandle<()>,
}
thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
    static CLOSE_RETRIES: Cell<u32> = const { Cell::new(0) };
}

fn export_for(hwnd: HWND) -> Option<Arc<Export>> {
    ACTIVE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(h, _)| *h == hwnd as usize)
        .map(|(_, export)| export.clone())
}
pub(super) unsafe fn current() -> Option<Arc<Export>> {
    export_for(GetClipboardOwner())
}

// A render requested by GetClipboardData runs only on this dedicated owner.
// The requesting process already has the clipboard open for WM_RENDERFORMAT.
unsafe extern "system" fn window(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_RENDERFORMAT if w == CF_HDROP as usize => {
            if let Some(export) = export_for(hwnd) {
                #[cfg(test)]
                export.render_requested.store(true, Ordering::Release);
                if let Ok(paths) = export.files() {
                    export.published.store(publish(&paths), Ordering::Release);
                }
            }
            0
        }
        READY | WM_RENDERALLFORMATS => {
            flush(hwnd);
            0
        }
        WM_DESTROYCLIPBOARD | WM_NCDESTROY => {
            let mut active = ACTIVE.lock().unwrap();
            if active.as_ref().is_some_and(|(h, _)| *h == hwnd as usize) {
                *active = None;
            }
            drop(active);
            if msg == WM_NCDESTROY {
                DefWindowProcW(hwnd, msg, w, l)
            } else {
                0
            }
        }
        WM_CLOSE | WM_TIMER if msg == WM_CLOSE || w == 1 => {
            // A short-lived clipboard reader may be finishing another request.
            // Pump messages between retries; this timer is used only at shutdown.
            if !flush(hwnd) && CLOSE_RETRIES.get() < 20 && SetTimer(hwnd, 1, 50, None) != 0 {
                CLOSE_RETRIES.set(CLOSE_RETRIES.get() + 1);
            } else {
                KillTimer(hwnd, 1);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

unsafe fn flush(hwnd: HWND) -> bool {
    let Some(export) = export_for(hwnd) else {
        return true;
    };
    if export.published.load(Ordering::Acquire) || GetClipboardOwner() != hwnd {
        return true;
    }
    let Some(result) = export.result.lock().unwrap().clone() else {
        return false;
    };
    if OpenClipboard(hwnd) == 0 {
        return false;
    }
    let mut success = true;
    if GetClipboardOwner() == hwnd {
        match result {
            Ok(paths) => {
                success = publish(&paths);
                export.published.store(success, Ordering::Release);
            }
            Err(_) => {
                success = EmptyClipboard() != 0;
            }
        }
    }
    CloseClipboard();
    success
}

unsafe fn start_host() -> Result<Host, String> {
    let (tx, rx) = mpsc::sync_channel(1);
    let thread = thread::Builder::new()
        .name("Locus clipboard".into())
        .spawn(move || {
            let instance = GetModuleHandleW(null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(window),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                let _ = tx.send(Err(std::io::Error::last_os_error().to_string()));
                return;
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS,
                null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                let _ = tx.send(Err(std::io::Error::last_os_error().to_string()));
                return;
            }
            if tx.send(Ok(hwnd as usize)).is_err() {
                DestroyWindow(hwnd);
                return;
            }
            let mut message = MSG::default();
            while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        })
        .map_err(|e| e.to_string())?;
    let hwnd = rx.recv().map_err(|e| e.to_string())??;
    Ok(Host { hwnd, thread })
}
pub(super) unsafe fn advertise(export: Arc<Export>) -> Result<(), String> {
    let hwnd = HOST.with_borrow_mut(|host| -> Result<HWND, String> {
        if host.is_none() {
            *host = Some(start_host()?);
        }
        Ok(host.as_ref().unwrap().hwnd as HWND)
    })?;
    if OpenClipboard(hwnd) == 0 {
        return Err("无法打开剪贴板，请重试。".into());
    }
    if EmptyClipboard() == 0 {
        CloseClipboard();
        return Err("无法准备剪贴板".into());
    }
    *ACTIVE.lock().unwrap() = Some((hwnd as usize, export));
    SetClipboardData(CF_HDROP as _, null_mut());
    CloseClipboard();
    Ok(())
}
pub(super) unsafe fn finished(export: &Arc<Export>) -> Result<(), String> {
    let hwnd = GetClipboardOwner();
    if export_for(hwnd).is_some_and(|e| Arc::ptr_eq(&e, export)) {
        PostMessageW(hwnd, READY, 0, 0);
        if let Some(Err(error)) = export.result.lock().unwrap().as_ref() {
            return Err(error.clone());
        }
    }
    Ok(())
}
pub(super) fn shutdown() {
    if let Some(host) = HOST.with_borrow_mut(Option::take) {
        unsafe {
            PostMessageW(host.hwnd as HWND, WM_CLOSE, 0, 0);
        }
        let _ = host.thread.join();
    }
}

unsafe fn publish(paths: &[PathBuf]) -> bool {
    use windows_sys::Win32::UI::Shell::DROPFILES;
    let mut names = Vec::<u16>::new();
    for path in paths {
        names.extend(path.as_os_str().encode_wide());
        names.push(0);
    }
    names.push(0);
    let offset = size_of::<DROPFILES>();
    let block = GlobalAlloc(GMEM_MOVEABLE, offset + size_of_val(names.as_slice()));
    if block.is_null() {
        return false;
    }
    let data = GlobalLock(block) as *mut u8;
    if !data.is_null() {
        (data as *mut DROPFILES).write_unaligned(DROPFILES {
            pFiles: offset as _,
            fWide: 1,
            ..Default::default()
        });
        std::ptr::copy_nonoverlapping(names.as_ptr(), data.add(offset).cast(), names.len());
        GlobalUnlock(block);
        if !SetClipboardData(CF_HDROP as _, block).is_null() {
            return true;
        }
    }
    GlobalFree(block);
    false
}
