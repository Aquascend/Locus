use crate::model::Location;
mod undo;
use std::{
    collections::VecDeque,
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread::{self, JoinHandle},
};
pub(crate) use undo::{MoveCandidate, UndoRecord};
use windows_sys::Win32::{
    Storage::FileSystem::MoveFileW,
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

pub const RENAMED: u32 = WM_APP + 9;

pub struct Reply {
    pub pane: usize,
    pub location: Location,
    pub source: PathBuf,
    pub destination: PathBuf,
    pub result: io::Result<()>,
    pub undo: Option<UndoRecord>,
    pub is_undo: bool,
    pub ticket: u64,
}

struct Request {
    pane: usize,
    location: Location,
    source: PathBuf,
    destination: PathBuf,
    undo: Option<UndoRecord>,
    ticket: u64,
}

struct Queue {
    hwnd: isize,
    // None means no worker; Some(empty) means it is processing its last job.
    waiting: Option<VecDeque<Request>>,
}

pub struct Renames {
    queue: Arc<Mutex<Queue>>,
    worker: Option<JoinHandle<()>>,
    replies: mpsc::Sender<Reply>,
    pub rx: mpsc::Receiver<Reply>,
}

impl Renames {
    pub fn new(hwnd: isize) -> Self {
        let (replies, rx) = mpsc::channel();
        Self {
            queue: Arc::new(Mutex::new(Queue {
                hwnd,
                waiting: None,
            })),
            worker: None,
            replies,
            rx,
        }
    }

    pub fn submit(
        &mut self,
        pane: usize,
        location: Location,
        source: PathBuf,
        destination: PathBuf,
        ticket: u64,
    ) -> io::Result<()> {
        self.enqueue(Request {
            pane,
            location,
            source,
            destination,
            undo: None,
            ticket,
        })
    }

    pub fn submit_undo(
        &mut self,
        pane: usize,
        location: Location,
        record: UndoRecord,
        ticket: u64,
    ) -> io::Result<()> {
        self.enqueue(Request {
            pane,
            location,
            source: record.destination.clone(),
            destination: record.source.clone(),
            undo: Some(record),
            ticket,
        })
    }

    fn enqueue(&mut self, request: Request) -> io::Result<()> {
        let mut queue = self.queue.lock().unwrap();
        if let Some(waiting) = &mut queue.waiting {
            waiting.push_back(request);
            return Ok(());
        }

        let shared = Arc::clone(&self.queue);
        let replies = self.replies.clone();
        self.worker = Some(thread::Builder::new().name("Locus rename".into()).spawn(
            move || {
                let mut job = request;
                loop {
                    // A disconnected SMB share can stall MoveFileW. Hold no lock
                    // during disk/network access so the UI can accept another job.
                    let is_undo = job.undo.is_some();
                    let (result, undo) = if let Some(record) = job.undo {
                        (record.undo(), None)
                    } else {
                        let candidate = MoveCandidate::capture(&job.source, &job.destination);
                        let result = rename(&job.source, &job.destination);
                        let undo = if result.is_ok() {
                            candidate.and_then(MoveCandidate::complete)
                        } else {
                            None
                        };
                        (result, undo)
                    };
                    let pane = job.pane;
                    let _ = replies.send(Reply {
                        pane,
                        location: job.location,
                        source: job.source,
                        destination: job.destination,
                        result,
                        undo,
                        is_undo,
                        ticket: job.ticket,
                    });
                    let mut queue = shared.lock().unwrap();
                    if queue.hwnd != 0 {
                        unsafe {
                            PostMessageW(queue.hwnd as _, RENAMED, pane, 0);
                        }
                    }
                    match queue.waiting.as_mut().and_then(VecDeque::pop_front) {
                        Some(next) => job = next,
                        None => {
                            queue.waiting = None;
                            return;
                        }
                    }
                }
            },
        )?);
        queue.waiting = Some(VecDeque::new());
        Ok(())
    }
}

impl Drop for Renames {
    fn drop(&mut self) {
        // App drops after its last window closes. Drain accepted work before
        // the process exits, even when the reply UI no longer exists.
        self.queue.lock().unwrap().hwnd = 0;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = path.as_os_str().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "文件路径含有空字符",
        ));
    }
    units.push(0);
    Ok(units)
}

fn rename(source: &Path, destination: &Path) -> io::Result<()> {
    let source = wide_path(source)?;
    let destination = wide_path(destination)?;
    if source == destination {
        return Ok(());
    }
    // MoveFileW atomically refuses a collision. A preliminary exists() check
    // would cost another network round trip and would race a competing writer.
    if unsafe { MoveFileW(source.as_ptr(), destination.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    pub(super) struct Fixture(pub(super) PathBuf);

    impl Fixture {
        pub(super) fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("locus-rename-{}-{stamp}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rename_refuses_collisions_and_keeps_the_ordinary_and_noop_paths() {
        let fixture = Fixture::new();
        let source = fixture.0.join("原文件.txt");
        let other = fixture.0.join("已存在.txt");
        let free = fixture.0.join("新文件🎵.txt");
        fs::write(&source, b"source").unwrap();
        fs::write(&other, b"existing").unwrap();
        let mut worker = Renames::new(0);
        let location = Location::LocalSearch {
            directory: fixture.0.clone(),
            query: "txt".into(),
        };
        for dest in [&other, &source, &free] {
            worker
                .submit(2, location.clone(), source.clone(), dest.clone(), 0)
                .unwrap();
        }
        for dest in [other.clone(), source.clone(), free.clone()] {
            let reply = worker.rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(
                (
                    reply.pane,
                    &reply.location,
                    &reply.source,
                    &reply.destination
                ),
                (2, &location, &source, &dest)
            );
            if dest == other {
                assert_eq!(
                    reply.result.unwrap_err().kind(),
                    io::ErrorKind::AlreadyExists
                );
            } else {
                reply.result.unwrap();
            }
        }
        assert_eq!(fs::read(other).unwrap(), b"existing");
        assert_eq!(fs::read(free).unwrap(), b"source");
        assert!(!source.exists());
        assert_eq!(
            wide_path(Path::new("bad\0path")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn idle_worker_exits_and_close_drains_a_serial_burst() {
        let fixture = Fixture::new();
        let file = |n| fixture.0.join(format!("{n}.txt"));
        let location = Location::Folder(fixture.0.clone());
        fs::write(file(0), b"chain").unwrap();
        let mut worker = Renames::new(0);
        assert!(worker.worker.is_none());
        worker
            .submit(0, location.clone(), file(0), file(1), 0)
            .unwrap();
        worker
            .rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .result
            .unwrap();
        // Even while the window stays open, a drained worker exits.
        worker.worker.take().unwrap().join().unwrap();
        assert!(worker.queue.lock().unwrap().waiting.is_none());
        for i in 1..64 {
            worker
                .submit(i % 3, location.clone(), file(i), file(i + 1), 0)
                .unwrap();
        }
        drop(worker);
        assert_eq!(fs::read(file(64)).unwrap(), b"chain");
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn queued_undo_restores_the_same_renamed_file_and_its_current_contents() {
        let fixture = Fixture::new();
        let original = fixture.0.join("撤回原件🎵.txt");
        let renamed = fixture.0.join("改名.txt");
        fs::write(&original, b"before").unwrap();
        let location = Location::Folder(fixture.0.clone());
        let mut worker = Renames::new(0);
        worker
            .submit(0, location.clone(), original.clone(), renamed.clone(), 17)
            .unwrap();
        let reply = worker.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        reply.result.unwrap();
        assert!(!reply.is_undo);
        assert_eq!(reply.ticket, 17);
        let record = reply.undo.expect("rename produces a verified undo record");
        fs::write(&renamed, b"after edit").unwrap();
        worker.submit_undo(0, location, record, 18).unwrap();
        let reply = worker.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        reply.result.unwrap();
        assert!(reply.is_undo);
        assert!(reply.undo.is_none());
        assert_eq!(reply.ticket, 18);
        assert_eq!(reply.source, renamed);
        assert_eq!(reply.destination, original);
        assert_eq!(fs::read(&original).unwrap(), b"after edit");
        assert!(!renamed.exists());
    }

    #[test]
    fn undo_move_preserves_folder_tree_and_refuses_replaced_parents_and_collisions() {
        let fixture = Fixture::new();
        let a = fixture.0.join("from");
        let b = fixture.0.join("to");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let source = a.join("待还原目录");
        let dest = b.join("待还原目录");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("inside"), b"original").unwrap();
        let moved = || {
            let candidate = MoveCandidate::capture(&source, &dest).unwrap();
            rename(&source, &dest).unwrap();
            candidate.complete().unwrap()
        };
        let record = moved();
        fs::create_dir(&source).unwrap();
        fs::write(source.join("other"), b"other").unwrap();
        assert!(record.undo().is_err());
        assert_eq!(fs::read(source.join("other")).unwrap(), b"other");
        assert_eq!(fs::read(dest.join("inside")).unwrap(), b"original");
        fs::rename(&source, a.join("other folder")).unwrap();
        let parked = fixture.0.join("parked");
        fs::rename(&a, &parked).unwrap();
        fs::create_dir(&a).unwrap();
        assert!(record.undo().is_err());
        assert!(!source.exists());
        assert_eq!(fs::read(dest.join("inside")).unwrap(), b"original");
        fs::remove_dir(&a).unwrap();
        fs::rename(&parked, &a).unwrap();
        record.undo().unwrap();
        assert_eq!(fs::read(source.join("inside")).unwrap(), b"original");
        assert!(!dest.exists());
    }

    #[test]
    fn moved_again_replaced_and_hardlinked_items_are_never_reversed() {
        let fixture = Fixture::new();
        let old = fixture.0.join("原始文件.txt");
        let new = fixture.0.join("new");
        let saved = fixture.0.join("saved");
        fs::write(&old, b"item").unwrap();
        let candidate = MoveCandidate::capture(&old, &new).unwrap();
        fs::rename(&old, &new).unwrap();
        let record = candidate.complete().unwrap();
        fs::rename(&new, &saved).unwrap();
        assert!(record.undo().is_err());
        fs::write(&new, b"replacement").unwrap();
        assert!(record.undo().is_err());
        assert_eq!(fs::read(&new).unwrap(), b"replacement");
        assert_eq!(fs::read(&saved).unwrap(), b"item");
        assert!(!old.exists());
        fs::hard_link(&saved, &old).unwrap();
        assert!(MoveCandidate::capture(&old, &fixture.0.join("spare")).is_none());
    }
}
