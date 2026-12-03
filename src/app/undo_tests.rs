use super::*;
use std::fs;

unsafe extern "system" fn dismiss_error(owner: HWND, _: u32, _: usize, _: u32) {
    let dialog = GetLastActivePopup(owner);
    if dialog != owner && GetWindow(dialog, GW_OWNER) == owner {
        PostMessageW(dialog, WM_CLOSE, 0, 0);
    }
}

// Change only the hidden window's input queue, without injecting desktop events.
unsafe fn ctrl_z(focus: HWND) -> bool {
    SetFocus(focus);
    assert_eq!(GetFocus(), focus);
    let mut saved = [0; 256];
    assert_ne!(GetKeyboardState(saved.as_mut_ptr()), 0);
    let mut pressed = [0; 256];
    pressed[VK_CONTROL as usize] = 0x80;
    assert_ne!(SetKeyboardState(pressed.as_ptr()), 0);
    let handled = key(&MSG {
        hwnd: focus,
        message: WM_KEYDOWN,
        wParam: b'Z' as usize,
        ..Default::default()
    });
    assert_ne!(SetKeyboardState(saved.as_ptr()), 0);
    handled
}

#[test]
fn rename_undo_shortcut_restores_the_file_and_leaves_text_undo_to_editors() {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let folder = std::env::temp_dir().join(format!("locus-undo-ui-{}-{stamp}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let original = folder.join("原名.txt");
    let renamed = folder.join("新名.txt");
    fs::write(&original, b"same contents").unwrap();
    unsafe {
        run_window_with_session(None, Some(folder.clone()), None, |hwnd| {
            // A failed file operation opens a modal dialog. Keep this hidden test
            // bounded so its file/row assertions can report the failure.
            assert_ne!(SetTimer(hwnd, 92, 100, Some(dismiss_error)), 0);
            startup_tests::wait_for_file(0, &original);
            let (list, search, address, index) = state(|a| {
                let pane = &a.panes[0];
                (
                    pane.list,
                    a.search,
                    a.address,
                    pane.entries
                        .iter()
                        .position(|e| e.path == original)
                        .unwrap(),
                )
            })
            .unwrap();
            let mut name = wide("新名.txt");
            let mut info = NMLVDISPINFOW::default();
            info.hdr.hwndFrom = list;
            info.hdr.code = LVN_ENDLABELEDITW;
            info.item.iItem = index as _;
            info.item.pszText = name.as_mut_ptr();
            SendMessageW(hwnd, WM_NOTIFY, 0, &info as *const _ as _);
            startup_tests::wait_for_file(0, &renamed);
            assert_eq!(state(|a| a.undo_label()), Some(Some("撤回重命名")));
            let undo_point = state(|a| {
                chrome_paint(a);
                let button = a.regions.iter().find(|r| r.action == Action::Undo).unwrap();
                let x = a.px(button.x + button.w / 2);
                let y = a.px(button.y + button.h / 2);
                ((y << 16) | (x & 0xffff)) as LPARAM
            }).unwrap();
            SendMessageW(hwnd, WM_LBUTTONUP, 0, undo_point);
            assert_eq!(state(|a| a.undo_label()), Some(Some("撤回重命名")));
            assert!(!ctrl_z(search));
            dispatch(Action::Address(0));
            assert!(!ctrl_z(address));
            state(|a| a.end_edit());
            let row = state(|a| a.panes[0].entries.iter().position(|e| e.path == renamed))
                .flatten()
                .unwrap();
            list::select(list, row);
            begin_rename(0);
            let editor = SendMessageW(list, LVM_GETEDITCONTROL, 0, 0) as HWND;
            assert!(!editor.is_null());
            assert!(!ctrl_z(editor));
            SendMessageW(list, LVM_CANCELEDITLABEL, 0, 0);
            assert!(ctrl_z(list));
            startup_tests::wait_for_file(0, &original);
            assert_eq!(fs::read(&original).unwrap(), b"same contents");
            assert!(!renamed.exists());
            assert_eq!(state(|a| a.undo_label()), Some(None));
            SendMessageW(hwnd, WM_NOTIFY, 0, &info as *const _ as _);
            startup_tests::wait_for_file(0, &renamed);
            state(chrome_paint);
            SendMessageW(hwnd, WM_LBUTTONDOWN, 1, undo_point);
            SendMessageW(hwnd, WM_LBUTTONUP, 0, undo_point);
            startup_tests::wait_for_file(0, &original);
            assert_eq!(fs::read(&original).unwrap(), b"same contents");
            // A later, untracked operation invalidates a rename reply that is
            // already queued but has not yet been delivered to this window.
            SendMessageW(hwnd, WM_NOTIFY, 0, &info as *const _ as _);
            state(|a| a.begin_file_change());
            startup_tests::wait_for_file(0, &renamed);
            assert_eq!(state(|a| a.undo_label()), Some(None));
            KillTimer(hwnd, 92);
            DestroyWindow(hwnd);
        })
        .unwrap();
    }
    fs::remove_dir_all(folder).unwrap();
}
