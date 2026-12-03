use super::*;
use std::{fs, thread, time::Instant};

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
fn relative_highlights_follow_the_folder_across_pages_and_cached_tabs() {
    let epoch = SystemTime::UNIX_EPOCH;
    let unique = SystemTime::now().duration_since(epoch).unwrap().as_nanos();
    let directory = std::env::temp_dir().join(format!("locus-rank-{unique}"));
    fs::create_dir(&directory).unwrap();
    let older = directory.join("a.txt");
    let newer = directory.join("z.txt");
    for (path, day) in [(&older, 1), (&newer, 2)] {
        fs::File::create(path)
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
                    page_size: 1,
                    ..a.settings.clone()
                });
                a.refresh(0, Refresh::Navigate);
            })
            .unwrap();
            wait_for_file(0, &older);
            let scale = state(|a| {
                let p = &mut a.panes[0];
                let scale = p.recency.unwrap();
                assert_eq!(scale.strength(&p.entries[0]), 0);
                p.page = 1;
                a.refresh(0, Refresh::Navigate);
                scale
            })
            .unwrap();
            wait_for_file(0, &newer);
            state(|a| {
                let p = &a.panes[0];
                assert_eq!(p.recency, Some(scale));
                assert_eq!(scale.strength(&p.entries[0]), 5);
                a.new_tab(0, Location::Folder(directory.clone()));
                a.apply_preferences(Settings {
                    relative_recency: false,
                    ..a.settings.clone()
                });
                a.switch_tab(0, 0);
                assert_eq!(a.panes[0].recency, None);
                assert_eq!(a.panes[0].entries[0].path, newer);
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
