use super::*;
use std::{fs, process::Command, thread, time::Instant};
use windows_sys::Win32::System::{
    DataExchange::{
        CloseClipboard, EmptyClipboard, IsClipboardFormatAvailable,
        OpenClipboard,
    },
    Ole::CF_HDROP,
    StationsAndDesktops::*,
};

const PRIVATE_RUN: &str = "LOCUS_ARCHIVE_UI_PRIVATE_RUN";

unsafe fn pump_until(description: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        let mut msg = MSG::default();
        for _ in 0..64 {
            if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                break;
            }
            assert_ne!(msg.message, WM_QUIT);
            if !key(&msg) {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        thread::sleep(Duration::from_millis(3));
    }
}

unsafe fn row(pane: usize, path: &Path) -> (HWND, usize) {
    let find = || {
        state(|a| {
            let pane = &a.panes[pane];
            pane.entries
                .iter()
                .position(|e| e.path == path)
                .map(|index| (pane.list, index))
        })
        .flatten()
    };
    pump_until(&format!("row {}", path.display()), || find().is_some());
    find().unwrap()
}

unsafe fn double_click(pane: usize, path: &Path) {
    let (list, index) = row(pane, path);
    let mut bounds = RECT::default();
    assert_ne!(
        SendMessageW(list, LVM_GETITEMRECT, index, &mut bounds as *mut _ as _),
        0
    );
    let point = (24 | ((bounds.top + bounds.bottom) / 2 << 16)) as LPARAM;
    // ListView may run a mouse-tracking loop inside WM_LBUTTONDOWN. Queue the
    // rest of the gesture just as USER32 would, so that loop receives button-up.
    PostMessageW(list, WM_LBUTTONDOWN, 1, point);
    PostMessageW(list, WM_LBUTTONUP, 0, point);
    PostMessageW(list, WM_LBUTTONDBLCLK, 1, point);
    PostMessageW(list, WM_LBUTTONUP, 0, point);
}

unsafe fn shortcut(pane: usize, letter: u8) {
    dispatch(Action::Focus(pane));
    let list = state(|a| a.panes[pane].list).unwrap();
    assert_eq!(GetFocus(), list);
    let mut keyboard = [0u8; 256];
    keyboard[VK_CONTROL as usize] = 0x80;
    assert_ne!(SetKeyboardState(keyboard.as_ptr()), 0);
    assert!(key(&MSG {
        hwnd: list,
        message: WM_KEYDOWN,
        wParam: letter as usize,
        ..Default::default()
    }));
    keyboard[VK_CONTROL as usize] = 0;
    assert_ne!(SetKeyboardState(keyboard.as_ptr()), 0);
}

unsafe fn in_private_station(root: &Path) {
    // Desktops within WinSta0 share a clipboard. Windows assigns ordinary
    // users a separate noninteractive station for their logon; verify its flags.
    let station = CreateWindowStationW(null(), 0, GENERIC_ALL, null());
    assert!(
        !station.is_null(),
        "CreateWindowStationW: {}",
        std::io::Error::last_os_error()
    );
    let mut flags = USEROBJECTFLAGS::default();
    assert_ne!(
        GetUserObjectInformationW(
            station,
            UOI_FLAGS,
            (&mut flags as *mut USEROBJECTFLAGS).cast(),
            size_of::<USEROBJECTFLAGS>() as _,
            null_mut()
        ),
        0
    );
    assert_eq!(flags.dwFlags & WSF_VISIBLE as u32, 0);
    assert_ne!(SetProcessWindowStation(station), 0);
    let name = wide(&format!("LocusClipboardTest{}", std::process::id()));
    let desktop = CreateDesktopW(name.as_ptr(), null(), null(), 0, GENERIC_ALL, null());
    assert!(!desktop.is_null());
    assert_ne!(SetThreadDesktop(desktop), 0);
    // Recent Windows builds pre-seed a fresh station's clipboard with
    // placeholder formats. Clear them here; the private station itself keeps
    // the user's real clipboard untouched.
    assert_ne!(OpenClipboard(null_mut()), 0);
    EmptyClipboard();
    CloseClipboard();
    let zip = root.join("示例.zip");
    let folder = root.join("内部目录");
    let regular = root.join("源目录");
    let output = root.join("粘贴目标");
    for path in [&folder, &regular, &output] {
        fs::create_dir(path).unwrap();
    }
    let incoming = regular.join("添加的文件.txt");
    fs::write(&incoming, b"copied in and out intact").unwrap();
    fs::write(folder.join("existing.txt"), b"old archive member").unwrap();
    let mut empty_zip = [0u8; 22];
    empty_zip[..4].copy_from_slice(b"PK\x05\x06");
    fs::write(&zip, empty_zip).unwrap();
    crate::archive::add(&zip, &zip, std::slice::from_ref(&folder)).unwrap();

    run_window_with_session(None, Some(root.to_owned()), None, |hwnd| {
        ShowWindow(hwnd, SW_SHOWNORMAL);
        UpdateWindow(hwnd);
        archive_actions::verify_responsive_delayed_clipboard(hwnd, root);
        dispatch(Action::Path(1, regular.clone()));
        double_click(0, &zip);
        let inner = zip.join(folder.file_name().unwrap());
        double_click(0, &inner);
        row(0, &inner.join("existing.txt"));
        assert_eq!(
            state(|a| a.panes[0].location().clone()).unwrap(),
            Location::Archive {
                file: zip.clone(),
                directory: inner.clone()
            }
        );
        let (list, index) = row(1, &incoming);
        list::clear_selection(list);
        list::select(list, index);
        shortcut(1, b'C');
        assert_ne!(IsClipboardFormatAvailable(CF_HDROP as u32), 0);
        shortcut(0, b'V');
        let member = inner.join(incoming.file_name().unwrap());
        let (list, index) = row(0, &member);
        list::clear_selection(list);
        list::select(list, index);
        shortcut(0, b'C');
        assert_ne!(IsClipboardFormatAvailable(CF_HDROP as u32), 0);
        dispatch(Action::Path(1, output.clone()));
        shortcut(1, b'V');
        let saved = output.join(incoming.file_name().unwrap());
        row(1, &saved);
        assert_eq!(fs::read(&saved).unwrap(), fs::read(&incoming).unwrap());
        assert!(crate::archive::listing(&zip, &zip, true)
            .unwrap()
            .iter()
            .all(|entry| entry.name != "添加的文件.txt"));
        assert_ne!(OpenClipboard(hwnd), 0);
        EmptyClipboard();
        CloseClipboard();
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    })
    .unwrap();
}

#[test]
#[ignore = "requires installed 7-Zip and permission to create an isolated Windows window station"]
fn double_click_and_control_copy_paste_round_trip_through_an_archive() {
    if let Some(root) = std::env::var_os(PRIVATE_RUN) {
        unsafe { in_private_station(&PathBuf::from(root)) };
        return;
    }
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
    struct TestLock(HANDLE);
    impl Drop for TestLock {
        fn drop(&mut self) {
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }
    // Concurrent cargo invocations can otherwise race on the noninteractive station clipboard.
    let _lock = unsafe {
        let mutex = CreateMutexW(null(), 0, w!("Local\\Locus.Tests.ArchiveClipboard"));
        assert!(!mutex.is_null());
        assert!(matches!(
            WaitForSingleObject(mutex, 65_000),
            WAIT_OBJECT_0 | WAIT_ABANDONED
        ));
        TestLock(mutex)
    };
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("locus-ui-archive-{}-{stamp}", std::process::id()));
    let scratch = root.join("temp");
    fs::create_dir_all(&scratch).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "app::archive_ui_tests::double_click_and_control_copy_paste_round_trip_through_an_archive", "--ignored", "--nocapture"])
        .env(PRIVATE_RUN, &root).env("TEMP", &scratch).env("TMP", &scratch).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break child.wait().unwrap();
        }
        thread::sleep(Duration::from_millis(50));
    };
    let _ = fs::remove_dir_all(root);
    assert!(
        status.success(),
        "private clipboard/UI test failed: {status}"
    );
}
