mod clipboard;
use super::*;
use crate::archive;
use std::{
    sync::{mpsc, Condvar, Mutex},
    thread::{self, JoinHandle},
};
use windows_sys::Win32::System::{
    DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardOwner,
        GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
    },
    Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE},
    Ole::CF_HDROP,
};

pub(super) const DONE: u32 = WM_APP + 67;
type Files = Result<Vec<PathBuf>, String>;
#[derive(Default)]
struct Export {
    result: Mutex<Option<Files>>,
    ready: Condvar,
    published: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    render_requested: std::sync::atomic::AtomicBool,
}
impl Export {
    fn finish(&self, result: Files) {
        *self.result.lock().unwrap() = Some(result);
        self.ready.notify_all();
    }
    fn files(&self) -> Files {
        self.ready
            .wait_while(self.result.lock().unwrap(), |r| r.is_none())
            .unwrap()
            .as_ref()
            .unwrap()
            .clone()
    }
}
enum Complete {
    Export(Arc<Export>),
    Open(PathBuf),
    Added(PathBuf),
    Copied(Location),
}
struct Jobs {
    tx: mpsc::Sender<(usize, Result<Complete, String>)>,
    rx: mpsc::Receiver<(usize, Result<Complete, String>)>,
    workers: Vec<JoinHandle<()>>,
}
thread_local! {
    static JOBS:RefCell<Jobs>=RefCell::new({let (tx,rx)=mpsc::channel(); Jobs{tx,rx,workers:Vec::new()}});
}
unsafe fn start(
    hwnd: HWND,
    pane: usize,
    task: impl FnOnce() -> Result<Complete, String> + Send + 'static,
) -> Result<(), String> {
    let hwnd = hwnd as isize;
    JOBS.with_borrow_mut(|jobs| -> Result<(), String> {
        jobs.workers.retain(|w| !w.is_finished());
        let tx = jobs.tx.clone();
        jobs.workers.push(
            thread::Builder::new()
                .name("Locus archive".into())
                .spawn(move || {
                    let _ = tx.send((pane, task()));
                    PostMessageW(hwnd as _, DONE, 0, 0);
                })
                .map_err(|e| e.to_string())?,
        );
        Ok::<(), String>(())
    })?;
    state(|a| {
        a.panes[pane].archive_jobs += 1;
        a.invalidate_footer(pane);
    });
    Ok(())
}
pub(super) fn wait_for_jobs() {
    for job in JOBS.with_borrow_mut(|jobs| std::mem::take(&mut jobs.workers)) {
        let _ = job.join();
    }
    clipboard::shutdown();
}
pub(super) unsafe fn finish() {
    let replies = JOBS.with_borrow(|j| j.rx.try_iter().collect::<Vec<_>>());
    for (pane, result) in replies {
        state(|a| {
            a.panes[pane].archive_jobs = a.panes[pane].archive_jobs.saturating_sub(1);
            a.invalidate_footer(pane);
        });
        let result = match result {
            Ok(Complete::Export(export)) => clipboard::finished(&export),
            Ok(Complete::Open(path)) => {
                open_shell_file(pane, path);
                Ok(())
            }
            Ok(Complete::Copied(origin)) => {
                refresh_menu_origin(pane, &origin);
                Ok(())
            }
            Ok(Complete::Added(file)) => {
                state(|a| {
                    for i in a.visible_panes().collect::<Vec<_>>() {
                        if matches!(a.panes[i].location(),Location::Archive{file:f,..} if *f==file)
                        {
                            a.refresh(i, Refresh::Force);
                        }
                    }
                });
                Ok(())
            }
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            alert(&e);
        }
    }
}

fn clipboard_paths(sequence: u32) -> Files {
    unsafe {
        let mut opened = false;
        for _ in 0..8 {
            if OpenClipboard(null_mut()) != 0 {
                opened = true;
                break;
            }
            thread::sleep(Duration::from_millis(12));
        }
        if !opened {
            return Err("剪贴板正在被其他程序使用，请重试。".into());
        }
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                unsafe {
                    CloseClipboard();
                }
            }
        }
        let _guard = Guard;
        if sequence != 0 && sequence != GetClipboardSequenceNumber() {
            return Err("剪贴板内容已改变，请重新粘贴。".into());
        }
        let drop = GetClipboardData(CF_HDROP as _);
        if drop.is_null() {
            return Err("请从 Locus 或资源管理器复制文件后再粘贴。".into());
        }
        let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
        let mut paths = Vec::new();
        for i in 0..count {
            let len = DragQueryFileW(drop, i, null_mut(), 0);
            let mut buf = vec![0u16; len as usize + 1];
            let read = DragQueryFileW(drop, i, buf.as_mut_ptr(), len + 1);
            if read == 0 {
                return Err("无法读取剪贴板上的文件路径".into());
            }
            let path = PathBuf::from(OsString::from_wide(&buf[..read as usize]));
            if !path.is_absolute() {
                return Err("剪贴板中的文件没有完整路径".into());
            }
            paths.push(path);
        }
        Ok(paths)
    }
}

// Exercised only in the private-window-station integration test. No desktop
// clipboard or physical keyboard input is touched by this responsiveness probe.
#[cfg(test)]
pub(super) unsafe fn verify_responsive_delayed_clipboard(hwnd: HWND, root: &Path) {
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let file = root.join("clipboard-probe.txt");
    std::fs::write(&file, b"probe").unwrap();
    let export = Arc::new(Export::default());
    clipboard::advertise(export.clone()).unwrap();
    let owner = GetClipboardOwner();
    assert_ne!(
        GetWindowThreadProcessId(owner, null_mut()),
        GetWindowThreadProcessId(hwnd, null_mut())
    );
    let read = thread::spawn(|| clipboard_paths(0));
    let deadline = Instant::now() + Duration::from_secs(4);
    while !export.render_requested.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    let waiting = export.render_requested.load(Ordering::Acquire);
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
    let responsive = probe.join().unwrap();
    export.finish(Ok(vec![file.clone()]));
    assert!(
        waiting && responsive,
        "main window must reply while GetClipboardData waits for extraction"
    );
    assert_eq!(read.join().unwrap().unwrap(), vec![file.clone()]);

    let stale = Arc::new(Export::default());
    clipboard::advertise(stale.clone()).unwrap();
    shell::copy_path_text(hwnd, &file).unwrap();
    stale.finish(Ok(vec![file.clone()]));
    clipboard::finished(&stale).unwrap();
    assert_eq!(GetClipboardOwner(), hwnd);
    assert_eq!(IsClipboardFormatAvailable(CF_HDROP as _), 0);

    let last = Arc::new(Export::default());
    clipboard::advertise(last.clone()).unwrap();
    last.finish(Ok(vec![file.clone()]));
    clipboard::shutdown();
    assert_eq!(clipboard_paths(0).unwrap(), vec![file]);
}

unsafe fn copy(hwnd: HWND, i: usize, file: PathBuf, paths: Vec<PathBuf>) -> Result<(), String> {
    let export = Arc::new(Export::default());
    let worker = export.clone();
    start(hwnd, i, move || {
        let result = std::panic::catch_unwind(|| archive::extract(&file, &paths))
            .unwrap_or_else(|_| Err("解压任务意外终止".into()));
        worker.finish(result);
        Ok(Complete::Export(worker))
    })?;
    clipboard::advertise(export)
}
pub(super) unsafe fn open_path(i: usize, path: PathBuf, dir: bool) {
    let Some((hwnd, archive)) = state(|a| {
        (
            a.hwnd,
            a.panes[i]
                .archive_directory()
                .map(|(file, _)| file.to_owned()),
        )
    }) else {
        return;
    };
    if dir {
        dispatch(Action::Path(i, path));
        return;
    }
    let result = if let Some(file) = archive {
        start(hwnd, i, move || {
            let out = archive::extract(&file, &[path])?
                .pop()
                .ok_or("文件不在压缩包中")?;
            Ok(Complete::Open(out))
        })
    } else if archive::supported(&path) {
        state(|a| {
            a.navigate(
                i,
                Location::Archive {
                    file: path.clone(),
                    directory: path,
                },
            )
        });
        Ok(())
    } else {
        open_shell_file(i, path);
        Ok(())
    };
    if let Err(e) = result {
        alert(&e);
    }
}
pub(super) unsafe fn verb(
    hwnd: HWND,
    i: usize,
    file: &Path,
    dir: &Path,
    paths: &[PathBuf],
    verb: &str,
) {
    let file = file.to_owned();
    let result = match verb {
        "copy" if !paths.is_empty() => copy(hwnd, i, file, paths.to_owned()),
        "paste" if archive::writable(&file) => {
            state(|a| a.begin_file_change());
            let dir = dir.to_owned();
            let local = clipboard::current();
            // Capture normal file-drop paths before the user can change the clipboard.
            let sequence = GetClipboardSequenceNumber();
            start(hwnd, i, move || {
                let paths = if let Some(export) = local {
                    export.files()?
                } else {
                    clipboard_paths(sequence)?
                };
                archive::add(&file, &dir, &paths)?;
                Ok(Complete::Added(file))
            })
        }
        "paste" => Err("此压缩格式仅支持读取，ZIP 和 7z 支持添加文件。".into()),
        _ => return,
    };
    if let Err(e) = result {
        alert(&e);
    }
}
pub(super) unsafe fn paste_into_folder(
    hwnd: HWND,
    i: usize,
    origin: &Location,
    directory: &Path,
) -> bool {
    let owner = GetClipboardOwner();
    let mut class = [0u16; 64];
    let len = GetClassNameW(owner, class.as_mut_ptr(), class.len() as i32);
    if owner.is_null()
        || len <= 0
        || !class[..len as usize]
            .iter()
            .copied()
            .eq(clipboard::CLASS_NAME.encode_utf16())
        || IsClipboardFormatAvailable(CF_HDROP as _) == 0
    {
        return false;
    }
    let local = clipboard::current();
    let sequence = GetClipboardSequenceNumber();
    let directory = directory.to_owned();
    let origin = origin.clone();
    let owner = hwnd as isize;
    let result = start(hwnd, i, move || {
        let paths = if let Some(export) = local {
            export.files()?
        } else {
            clipboard_paths(sequence)?
        };
        copy_files(owner, &paths, &directory)?;
        Ok(Complete::Copied(origin))
    });
    if let Err(e) = result {
        alert(&e);
    }
    true
}
fn copy_files(owner: isize, paths: &[PathBuf], directory: &Path) -> Result<(), String> {
    if paths.is_empty() {
        return Err("没有可复制的文件".into());
    }
    let input: Vec<u16> = paths
        .iter()
        .flat_map(|p| p.as_os_str().encode_wide().chain(Some(0)))
        .chain(Some(0))
        .collect();
    let dest: Vec<_> = directory.as_os_str().encode_wide().chain([0, 0]).collect();
    unsafe {
        let ole = OleInitialize(null());
        let mut op = SHFILEOPSTRUCTW {
            hwnd: owner as _,
            wFunc: FO_COPY,
            pFrom: input.as_ptr(),
            pTo: dest.as_ptr(),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR) as u16,
            ..Default::default()
        };
        let status = SHFileOperationW(&mut op);
        if ole >= 0 {
            OleUninitialize();
        }
        if status != 0 && op.fAnyOperationsAborted == 0 {
            return Err(format!("复制文件失败（Windows Shell {status:#x}）"));
        }
    }
    Ok(())
}
pub(super) unsafe fn menu(i: usize, point: POINT, clicked: Option<usize>) -> bool {
    use crate::file_menu::Command;
    let Some((hwnd, file, dir, paths, item, targets, hidden, search)) = state(|a| {
        let p = &a.panes[i];
        let (file, directory) = p.archive_directory()?;
        Some((
            a.hwnd,
            file.to_owned(),
            directory.to_owned(),
            p.paths(),
            clicked.and_then(|idx| p.entries.get(idx)).cloned(),
            a.other_targets(i),
            a.settings.hidden_menu_commands,
            p.location().is_search(),
        ))
    })
    .flatten() else {
        return false;
    };
    let folder = paths.len() == 1 && item.as_ref().is_some_and(|m| m.directory);
    let mut choices = Vec::new();
    for (cmd, applies) in [
        (Command::Open, paths.len() == 1),
        (Command::OpenInNewTab, folder),
        (Command::OpenOther, folder),
        (Command::Reveal, search && paths.len() == 1),
        (Command::Copy, !paths.is_empty()),
        (
            Command::Paste,
            archive::writable(&file)
                && (paths.is_empty() || folder)
                && IsClipboardFormatAvailable(CF_HDROP as _) != 0,
        ),
        (Command::CopyPath, true),
        (Command::Refresh, paths.is_empty()),
    ] {
        if !applies || hidden & cmd.bit() != 0 {
            continue;
        }
        if cmd == Command::OpenOther {
            for target in targets {
                choices.push((cmd, Some(target), format!("在{}打开", target.label())));
            }
        } else {
            choices.push((cmd, None, cmd.label().to_owned()));
        }
    }
    let labels = choices
        .iter()
        .map(|(_, _, label)| label.clone())
        .collect::<Vec<_>>();
    if let Some((n, _)) = popup(hwnd, &labels, point) {
        match choices[n].0 {
            Command::Open => {
                if let Some(m) = item {
                    open_path(i, m.path, m.directory);
                }
            }
            Command::Reveal => {
                if let Some(m) = item {
                    state(|a| a.reveal(i, m.path));
                }
            }
            Command::OpenInNewTab | Command::OpenOther => {
                if let Some(m) = item {
                    let location = Location::Archive {
                        file,
                        directory: m.path,
                    };
                    state(|a| {
                        if let Some(target) = choices[n].1 {
                            let pane = a.open_target(target);
                            a.navigate(pane, location);
                        } else {
                            a.background_tab(i, location, None);
                        }
                    });
                }
            }
            Command::CopyPath => {
                let result = if paths.is_empty() {
                    shell::copy_path_text(hwnd, &dir)
                } else {
                    shell::copy_paths_text(hwnd, &paths)
                };
                if let Err(e) = result {
                    alert(&e);
                }
            }
            Command::Refresh => state(|a| a.refresh(i, Refresh::Force)).unwrap_or(()),
            Command::Copy => verb(hwnd, i, &file, &dir, &paths, "copy"),
            Command::Paste => verb(
                hwnd,
                i,
                &file,
                item.as_ref()
                    .filter(|m| m.directory)
                    .map(|m| m.path.as_path())
                    .unwrap_or(&dir),
                &paths,
                "paste",
            ),
            _ => {}
        }
    }
    true
}
