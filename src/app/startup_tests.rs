use super::*;
use std::{fs, thread, time::Instant};

#[test]
fn properties_dialog_never_freezes_or_disables_the_browser_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_STYLE, WS_DISABLED};
    let id = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!("locus-properties-{id}"));
    fs::create_dir(&directory).unwrap();
    let file = directory.join("sample.txt");
    fs::write(&file, b"properties").unwrap();
    unsafe {
        run_window_with_session(None, Some(directory.clone()), None, |hwnd| {
            wait_for_file(0, &file);
            // Alt+Enter routes the sheet through the worker apartment. The
            // browser must keep answering messages and stay enabled meanwhile.
            state(|a| {
                a.shell_worker.submit(
                    0,
                    a.panes[0].location().clone(),
                    false,
                    crate::shell::worker::Job::Verb {
                        directory: directory.clone(),
                        paths: vec![file.clone()],
                        verb: "properties".into(),
                    },
                    0,
                )
            })
            .unwrap()
            .unwrap();
            let class = wide("#32770");
            let pid = windows_sys::Win32::System::Threading::GetCurrentProcessId();
            let find_sheet = || {
                let mut after = null_mut();
                loop {
                    let found = FindWindowExW(null_mut(), after, class.as_ptr(), null());
                    if found.is_null() {
                        return null_mut();
                    }
                    let mut owner = 0u32;
                    GetWindowThreadProcessId(found, &mut owner);
                    if owner == pid {
                        return found;
                    }
                    after = found;
                }
            };
            let mut sheet = null_mut();
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                sheet = find_sheet();
                if !sheet.is_null() {
                    break;
                }
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                thread::sleep(Duration::from_millis(2));
            }
            assert!(!sheet.is_null(), "property sheet never appeared");
            assert_eq!(
                GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_DISABLED,
                0,
                "property sheet disabled the browser window"
            );
            let main = hwnd as usize;
            let probe = thread::spawn(move || {
                let mut reply = 0;
                SendMessageTimeoutW(
                    main as HWND,
                    WM_NULL,
                    0,
                    0,
                    SMTO_BLOCK | SMTO_ABORTIFHUNG,
                    750,
                    &mut reply,
                ) != 0
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !probe.is_finished() && Instant::now() < deadline {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                thread::sleep(Duration::from_millis(1));
            }
            assert!(
                probe.join().unwrap(),
                "browser window hung while the property sheet was open"
            );
            PostMessageW(sheet, WM_CLOSE, 0, 0);
            PostMessageW(sheet, WM_COMMAND, 2, 0);
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if find_sheet().is_null() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        })
        .unwrap();
    }
    fs::remove_dir_all(directory).unwrap();
}

pub(super) unsafe fn wait_for_file(pane: usize, file: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if state(|a| a.panes[pane].entries.iter().any(|entry| entry.path == file)) == Some(true) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "pane {pane} never showed {file:?}"
        );
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            assert_ne!(msg.message, WM_QUIT);
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn hiding_files_invalidates_watched_background_tabs() {
    let id = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("locus-hidden-tab-{id}"));
    let other = root.join("other");
    let marker = other.join("visible.txt");
    let hidden = root.join("hidden.txt");
    fs::create_dir_all(&other).unwrap();
    fs::write(&marker, b"visible").unwrap();
    fs::write(&hidden, b"hidden").unwrap();
    unsafe {
        let path: Vec<_> = hidden.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(SetFileAttributesW(path.as_ptr(), FILE_ATTRIBUTE_HIDDEN), 0);
        run_window_with_session(None, Some(root.clone()), None, |hwnd| {
            state(|a| {
                a.apply_preferences(Settings {
                    show_hidden_files: true,
                    page_size: 100,
                    ..a.settings.clone()
                });
            })
            .unwrap();
            wait_for_file(0, &hidden);
            state(|a| a.new_tab(0, Location::Folder(other.clone()))).unwrap();
            wait_for_file(0, &marker);
            state(|a| {
                a.apply_preferences(Settings {
                    show_hidden_files: false,
                    ..a.settings.clone()
                });
                a.switch_tab(0, 0);
                assert!(a.panes[0].entries.iter().all(|e| e.path != hidden));
            })
            .unwrap();
            wait_for_file(0, &other);
            assert_eq!(state(|a| a.panes[0].total), Some(1));
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        })
        .unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn new_tabs_use_the_saved_sort_without_reordering_open_tabs() {
    let id = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!("locus-default-sort-{id}"));
    fs::create_dir(&directory).unwrap();
    let first_by_name = directory.join("a.zzz");
    let first_by_extension = directory.join("z.aaa");
    fs::write(&first_by_name, b"z").unwrap();
    fs::write(&first_by_extension, b"a").unwrap();
    unsafe {
        run_window_with_session(None, Some(directory.clone()), None, |hwnd| {
            let folder = Location::Folder(directory.clone());
            state(|a| {
                a.panes[0].key = SortKey::Name;
                a.panes[0].desc = false;
                a.apply_preferences(Settings {
                    page_size: 1,
                    default_sort: SortKey::Extension,
                    default_sort_desc: false,
                    ..a.settings.clone()
                });
                a.refresh(0, Refresh::Update);
            })
            .unwrap();
            wait_for_file(0, &first_by_name);
            state(|a| {
                a.background_tab(0, folder.clone(), None);
                let background = a.panes[0].tabs.last().unwrap();
                assert_eq!(
                    (background.key, background.desc),
                    (SortKey::Extension, false)
                );
                a.new_tab(0, folder.clone());
            })
            .unwrap();
            wait_for_file(0, &first_by_extension);
            state(|a| {
                assert_eq!(a.panes[0].total, 2);
                a.remember_view(0);
                a.switch_tab(0, 0);
                assert_eq!((a.panes[0].key, a.panes[0].desc), (SortKey::Name, false));
            })
            .unwrap();
            wait_for_file(0, &first_by_name);
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        })
        .unwrap();
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn open_tabs_reach_the_session_file_without_a_graceful_close() {
    let id = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!("locus-autosave-{id}"));
    fs::create_dir(&directory).unwrap();
    let session = directory.join("session.bin");
    let extra = directory.join("extra");
    fs::create_dir(&extra).unwrap();
    unsafe {
        run_window_with_session(None, Some(directory.clone()), Some(session.clone()), |hwnd| {
            state(|a| {
                a.new_tab(0, Location::Folder(extra.clone()));
            })
            .unwrap();
            // A force kill never delivers WM_CLOSE. The timer-driven autosave
            // must publish the new tab while the window is still running.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(Some(saved)) = Session::load_from(&session) {
                    if saved.panes[0].tabs.len() == 2 {
                        break;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "autosave never published the new tab"
                );
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    assert_ne!(msg.message, WM_QUIT);
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                thread::sleep(Duration::from_millis(10));
            }
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        })
        .unwrap();
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn relative_highlights_follow_the_folder_across_pages_and_cached_tabs() {
    use std::{collections::BTreeMap, os::windows::fs::OpenOptionsExt};

    unsafe fn painted_rows(pane: &Pane, dark: bool) -> Vec<(String, u8)> {
        let scale = pane.recency.unwrap();
        let mut bounds = RECT::default();
        GetClientRect(pane.list, &mut bounds);
        let screen = GetDC(pane.list);
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, 4, bounds.bottom);
        ReleaseDC(pane.list, screen);
        let original = SelectObject(dc, bitmap);
        SendMessageW(
            pane.list,
            WM_PRINT,
            dc as _,
            (PRF_CLIENT | PRF_ERASEBKGND) as _,
        );
        let rows = pane
            .entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let mut rect = RECT::default();
                assert_ne!(
                    SendMessageW(pane.list, LVM_GETITEMRECT, i, &mut rect as *mut _ as _),
                    0
                );
                let rank = scale.strength(entry);
                let pixel = GetPixel(dc, 2, (rect.top + rect.bottom) / 2);
                assert_eq!(
                    pixel,
                    list::relative_row_background(rank, dark),
                    "row {}",
                    entry.name
                );
                (entry.name.clone(), rank)
            })
            .collect();
        SelectObject(dc, original);
        DeleteObject(bitmap);
        DeleteDC(dc);
        rows
    }

    let epoch = SystemTime::UNIX_EPOCH;
    let unique = SystemTime::now().duration_since(epoch).unwrap().as_nanos();
    let directory = std::env::temp_dir().join(format!("locus-rank-{unique}"));
    fs::create_dir(&directory).unwrap();
    for (name, folder, day) in [
        ("a-dir", true, 4),
        ("b-dir", true, 1),
        ("c-dir", true, 3),
        ("a.txt", false, 1),
        ("b.txt", false, 2),
        ("c.txt", false, 3),
        ("d.txt", false, 5),
        ("z.txt", false, 20_000),
    ] {
        let path = directory.join(name);
        if folder {
            fs::create_dir(&path).unwrap();
        } else {
            fs::File::create(&path).unwrap();
        }
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
            .set_modified(epoch + Duration::from_secs(day * 86_400))
            .unwrap();
    }
    unsafe {
        run_window_with_session(None, Some(directory.clone()), None, |hwnd| {
            state(|a| {
                a.panes[0].key = SortKey::Name;
                a.panes[0].desc = false;
                a.apply_preferences(Settings {
                    relative_recency: true,
                    highlight_recent_rows: true,
                    page_size: 2,
                    ..a.settings.clone()
                });
                a.refresh(0, Refresh::Navigate);
            })
            .unwrap();
            let mut ranks = BTreeMap::new();
            for (page, first_name) in ["a-dir", "c-dir", "b.txt", "d.txt"].into_iter().enumerate() {
                if page > 0 {
                    dispatch(Action::Page(0, true));
                }
                wait_for_file(0, &directory.join(first_name));
                ranks.extend(state(|a| painted_rows(&a.panes[0], a.dark)).unwrap());
            }
            let newest_first = [
                "z.txt", "d.txt", "a-dir", "c-dir", "c.txt", "b.txt", "b-dir", "a.txt",
            ];
            assert_eq!(ranks.len(), newest_first.len());
            assert_eq!(newest_first.map(|name| ranks[name]), [5, 4, 3, 2, 2, 1, 0, 0]);
            let scale = state(|a| {
                let p = &mut a.panes[0];
                let saved = p.recency.unwrap();
                p.key = SortKey::Modified;
                p.desc = true;
                p.page = 0;
                a.refresh(0, Refresh::Force);
                saved
            })
            .unwrap();
            wait_for_file(0, &directory.join("a-dir"));
            state(|a| {
                let p = &a.panes[0];
                assert_eq!(p.recency, Some(scale));
                for (name, level) in painted_rows(p, a.dark) {
                    assert_eq!(level, ranks[&name]);
                }
                a.new_tab(0, Location::Folder(directory.clone()));
                a.apply_preferences(Settings {
                    relative_recency: false,
                    ..a.settings.clone()
                });
                a.switch_tab(0, 0);
                assert_eq!(a.panes[0].recency, None);
                assert_eq!(a.panes[0].entries[0].path, directory.join("a-dir"));
            })
            .unwrap();
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        })
        .unwrap();
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn restored_tabs_have_rows_before_first_paint_and_refresh_in_place() {
    unsafe {
        const SEED_DIR: &str = "LOCUS_TEST_STARTUP_SEED_DIR";
        let seed_directory = std::env::var_os(SEED_DIR);
        let temp = seed_directory
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let unique = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let path = std::env::temp_dir()
                    .join(format!("locus-startup-{}-{unique}", std::process::id()));
                fs::create_dir(&path).unwrap();
                path
            });
        let session = temp.join("session.bin");
        let directory = |name: &str| {
            let path = temp.join(name);
            fs::create_dir_all(&path).unwrap();
            path
        };
        let first = directory("first");
        let selected = directory("selected");
        let right = directory("right");
        let requested = directory("from command line");
        let old_file = selected.join("old.txt");
        let new_file = selected.join("new.txt");
        let right_file = right.join("right.txt");
        let mut left = vec![
            Location::Folder(first.clone()),
            Location::Folder(selected.clone()),
        ];
        for i in 0..5 {
            left.push(Location::Folder(directory(&format!("background-{i}"))));
        }
        left.push(Location::Search("unopened global search".into()));
        left.push(Location::LocalSearch {
            directory: selected.clone(),
            query: "unopened local search".into(),
        });

        if seed_directory.is_some() {
            fs::write(&old_file, b"before").unwrap();
            fs::write(&right_file, b"right").unwrap();
            run_window_with_session(None, None, Some(session.clone()), |hwnd| {
                state(|a| {
                    a.navigate(0, left[0].clone());
                    a.new_tab(0, left[1].clone());
                    for location in &left[2..] {
                        a.background_tab(0, location.clone(), None);
                    }
                    a.navigate(1, Location::Folder(right.clone()));
                })
                .unwrap();
                wait_for_file(0, &old_file);
                wait_for_file(1, &right_file);
                // Focus notifications posted during setup can run while waiting for the rows.
                dispatch(Action::Focus(1));
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            })
            .unwrap();
            return;
        }
        // Seed the session in a separate process so that restoration cannot
        // accidentally depend on a process-global cache or a live directory watch.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("app::startup_tests::restored_tabs_have_rows_before_first_paint_and_refresh_in_place")
            .env(SEED_DIR, &temp)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(session.is_file());

        fs::rename(&old_file, &new_file).unwrap();
        run_window_with_session(None, None, Some(session.clone()), |hwnd| {
            // No messages have been pumped in this window. The native list controls
            // must already advertise their rows when the first frame is presented.
            state(|a| {
                assert_eq!((a.count, a.active), (2, 1));
                let pane = &a.panes[0];
                let locations: Vec<_> =
                    pane.tabs.iter().map(|tab| tab.location().clone()).collect();
                assert_eq!(locations, left);
                assert_eq!(pane.tab, 1);
                assert_eq!(a.panes[1].location(), &Location::Folder(right.clone()));
                for visible in &a.panes[..2] {
                    assert_eq!(SendMessageW(visible.list, LVM_GETITEMCOUNT, 0, 0), 1);
                }
                assert!(pane
                    .entries
                    .iter()
                    .any(|e| e.path == old_file || e.path == new_file));
                assert_eq!(a.panes[1].entries[0].path, right_file);
                // Loading all nine restored tabs would advance this pane's worker
                // generation per tab. Only its displayed location needs a refresh.
                assert!(
                    pane.generation <= 2,
                    "unexpected startup loads: {}",
                    pane.generation
                );
                assert!(!a.panes[2].loaded);
                assert_eq!(a.panes[2].generation, 0);
            })
            .unwrap();
            wait_for_file(0, &new_file);
            state(|a| {
                assert!(a.panes[0]
                    .entries
                    .iter()
                    .all(|entry| entry.path != old_file));
            })
            .unwrap();
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        })
        .unwrap();

        // An explicit path reuses a matching left tab or appends one while
        // retaining the restored tabs and the other pane's current location.
        for path in [&first, &requested] {
            let mut expected = left.clone();
            let target = Location::Folder(path.clone());
            let index = expected
                .iter()
                .position(|loc| loc == &target)
                .unwrap_or_else(|| {
                    expected.push(target);
                    expected.len() - 1
                });
            run_window_with_session(None, Some(path.clone()), Some(session.clone()), |hwnd| {
                state(|a| {
                    let pane = &a.panes[0];
                    let locations: Vec<_> =
                        pane.tabs.iter().map(|tab| tab.location().clone()).collect();
                    assert_eq!(locations, expected);
                    assert_eq!((a.active, pane.tab), (0, index));
                    assert_eq!(a.panes[1].location(), &Location::Folder(right.clone()));
                })
                .unwrap();
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            })
            .unwrap();
        }
        fs::remove_dir_all(&temp).unwrap();
    }
}
