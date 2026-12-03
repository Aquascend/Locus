use super::file_drag;
use std::{
    fs,
    os::windows::ffi::OsStrExt,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant, SystemTime},
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{HWND, POINTL},
        System::{
            Ole::{IDropTarget, OleInitialize, OleUninitialize, DROPEFFECT_COPY},
            SystemServices::{MK_CONTROL, MK_LBUTTON},
        },
        UI::Shell::{BHID_SFObject, IShellFolder, IShellItem, SHCreateItemFromParsingName},
    },
};
use windows_sys::{core::w, Win32::UI::WindowsAndMessaging::*};

#[test]
#[ignore = "requires installed 7-Zip and the Windows Shell file drop target"]
fn archive_multi_selection_copies_to_a_native_shell_folder() {
    unsafe {
        OleInitialize(None).unwrap();
        let suffix = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "locus-archive-drag-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let source = root.join("source");
        let folder = source.join("目录");
        fs::create_dir_all(folder.join("empty")).unwrap();
        let top_file = source.join("word.txt");
        fs::write(&top_file, b"top-level bytes").unwrap();
        fs::write(folder.join("nested.txt"), b"nested bytes").unwrap();
        let archive = root.join("fixture.zip");
        let mut empty_zip = [0u8; 22];
        empty_zip[..4].copy_from_slice(b"PK\x05\x06");
        fs::write(&archive, empty_zip).unwrap();
        crate::archive::add(&archive, &archive, &[folder, top_file]).unwrap();
        let original = fs::read(&archive).unwrap();

        let destination = root.join("drop destination");
        fs::create_dir(&destination).unwrap();
        let owner = CreateWindowExW(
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
            null_mut(),
            null(),
        );
        assert!(!owner.is_null());
        let data = file_drag::archive_data(
            archive.clone(),
            vec![
                archive.join("目录"),
                archive.join("目录/nested.txt"),
                archive.join("word.txt"),
            ],
        )
        .unwrap();
        let path: Vec<_> = destination.as_os_str().encode_wide().chain([0]).collect();
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None).unwrap();
        let directory: IShellFolder = item.BindToHandler(None, &BHID_SFObject).unwrap();
        let target: IDropTarget = directory.CreateViewObject(HWND(owner)).unwrap();
        let mut effect = DROPEFFECT_COPY;
        let point = POINTL::default();
        target
            .DragEnter(&data, MK_CONTROL | MK_LBUTTON, point, &mut effect)
            .unwrap();
        assert_eq!(effect, DROPEFFECT_COPY);
        target.Drop(&data, MK_CONTROL, point, &mut effect).unwrap();
        drop(data);
        drop(target);
        drop(directory);
        drop(item);

        let deadline = Instant::now() + Duration::from_secs(10);
        let nested = destination.join("目录/nested.txt");
        let top = destination.join("word.txt");
        while !(nested.is_file() && top.is_file() && destination.join("目录/empty").is_dir()) {
            assert!(
                Instant::now() < deadline,
                "Shell did not finish copying the dropped selection"
            );
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fs::read(nested).unwrap(), b"nested bytes");
        assert_eq!(fs::read(top).unwrap(), b"top-level bytes");
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
        assert_eq!(fs::read(archive).unwrap(), original);
        DestroyWindow(owner);
        fs::remove_dir_all(root).unwrap();
        OleUninitialize();
    }
}
