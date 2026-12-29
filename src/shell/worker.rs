//! Shell verbs run on a dedicated STA worker so a wedged property sheet or
//! file operation can never freeze the browser window. The UI thread only
//! captures the request and receives a posted reply.
use super::{invoke, InvokeCall};
use crate::model::Location;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, PCSTR, PCWSTR},
    Win32::{
        Foundation::{HWND, POINT},
        System::{
            Com::{IStream, StructuredStorage::CoGetInterfaceAndReleaseStream},
            Ole::{OleInitialize, OleUninitialize},
        },
        UI::Shell::IContextMenu,
    },
};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const DONE: u32 = WM_APP + 70;
const STUCK_AFTER: Duration = Duration::from_secs(20);
const MAX_WORKERS: usize = 3;

pub enum Job {
    Verb {
        directory: PathBuf,
        paths: Vec<PathBuf>,
        verb: String,
    },
    Open {
        path: PathBuf,
    },
    OpenWith {
        command: String,
        path: PathBuf,
    },
    Marshalled(InvokeCall),
}

pub struct Reply {
    pub pane: usize,
    pub origin: Location,
    pub refresh: bool,
    pub result: Result<(), String>,
}

struct Request {
    pane: usize,
    origin: Location,
    refresh: bool,
    job: Job,
    modifiers: u32,
    paste_sequence: Option<u32>,
}

struct Queue {
    hwnd: isize,
    // None means the worker has drained its queue and is exiting.
    waiting: Option<VecDeque<Request>>,
    started: Option<Instant>,
}

struct Slot {
    queue: Arc<Mutex<Queue>>,
    handle: JoinHandle<()>,
}

pub struct Worker {
    hwnd: isize,
    slots: Vec<Slot>,
}

impl Worker {
    pub fn new(hwnd: isize) -> Self {
        Self {
            hwnd,
            slots: Vec::new(),
        }
    }

    pub fn submit(
        &mut self,
        pane: usize,
        origin: Location,
        refresh: bool,
        job: Job,
        modifiers: u32,
    ) -> Result<(), String> {
        self.slots.retain(|slot| !slot.handle.is_finished());
        // The shell resolves "paste" from the live clipboard. A request can
        // wait behind another file operation for several seconds.
        let paste_sequence = matches!(&job, Job::Verb { verb, .. } if verb == "paste")
            .then(|| unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() });
        let request = Request {
            pane,
            origin,
            refresh,
            job,
            modifiers,
            paste_sequence,
        };
        for slot in &self.slots {
            let mut queue = slot.queue.lock().unwrap();
            let stuck = queue
                .started
                .is_some_and(|since| since.elapsed() >= STUCK_AFTER);
            if let Some(waiting) = &mut queue.waiting {
                if !stuck {
                    waiting.push_back(request);
                    return Ok(());
                }
            }
        }
        // A handler that stopped answering keeps its own thread; new commands
        // get a fresh apartment instead of queueing behind it forever.
        if self.slots.len() >= MAX_WORKERS {
            return Err("系统操作暂时没有响应，窗口已保持可用。请稍后再试。".into());
        }
        let queue = Arc::new(Mutex::new(Queue {
            hwnd: self.hwnd,
            waiting: Some(VecDeque::new()),
            started: None,
        }));
        let shared = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name("Locus shell".into())
            .spawn(move || serve(shared, request))
            .map_err(|e| format!("无法启动系统操作线程：{e}"))?;
        self.slots.push(Slot { queue, handle });
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        for slot in &self.slots {
            slot.queue.lock().unwrap().hwnd = 0;
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        for slot in self.slots.drain(..) {
            while !slot.handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            // A wedged handler must not hold window close hostage. Its thread
            // is detached here and ends with the process.
        }
    }
}

fn serve(queue: Arc<Mutex<Queue>>, first: Request) {
    unsafe {
        let _ = OleInitialize(None);
    }
    let mut job = first;
    loop {
        queue.lock().unwrap().started = Some(Instant::now());
        let result = unsafe { execute(&job.job, job.modifiers, job.paste_sequence) };
        let pane = job.pane;
        let reply = Box::new(Reply {
            pane,
            origin: job.origin,
            refresh: job.refresh,
            result,
        });
        let mut guard = queue.lock().unwrap();
        guard.started = None;
        if guard.hwnd != 0 {
            let pointer = Box::into_raw(reply);
            if unsafe { PostMessageW(guard.hwnd as _, DONE, pane, pointer as isize) } == 0 {
                unsafe {
                    drop(Box::from_raw(pointer));
                }
            }
        }
        match guard.waiting.as_mut().and_then(VecDeque::pop_front) {
            Some(next) => job = next,
            None => {
                guard.waiting = None;
                break;
            }
        }
    }
    unsafe {
        OleUninitialize();
    }
}

unsafe fn unmarshal(stream: isize) -> windows::core::Result<IContextMenu> {
    let stream = unsafe { IStream::from_raw(stream as *mut _) };
    // CoGetInterfaceAndReleaseStream consumes the stream even on failure.
    let stream = std::mem::ManuallyDrop::new(stream);
    unsafe { CoGetInterfaceAndReleaseStream(&*stream) }
}

unsafe fn execute(job: &Job, modifiers: u32, paste_sequence: Option<u32>) -> Result<(), String> {
    match job {
        Job::Verb {
            directory,
            paths,
            verb,
        } => unsafe { super::verb(0, directory, paths, verb, modifiers, paste_sequence) },
        Job::Open { path } => super::open(0, path),
        Job::OpenWith { command, path } => crate::open_with::launch(command, path),
        Job::Marshalled(call) => {
            let context = unsafe { unmarshal(call.stream) }
                .map_err(|e| format!("无法恢复此系统命令：{e}"))?;
            let position = call.point.map(|(x, y)| POINT { x, y });
            unsafe {
                invoke(
                    &context,
                    HWND(std::ptr::null_mut()),
                    &call.directory,
                    PCSTR(call.offset as _),
                    PCWSTR(call.offset as _),
                    position,
                    call.modifiers,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{item_menu, marshal_call};
    use std::fs;
    use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

    #[test]
    fn marshaled_commands_stay_usable_on_a_different_apartment() {
        let file = std::env::temp_dir().join(format!("locus-shell-{}.txt", std::process::id()));
        fs::write(&file, b"marshal").unwrap();
        unsafe {
            OleInitialize(None).unwrap();
            let owner = GetDesktopWindow();
            let (context, _results) = item_menu(owner, std::slice::from_ref(&file)).unwrap();
            let call = marshal_call(
                &context,
                0,
                file.parent().unwrap(),
                None,
                0,
            )
            .unwrap();
            let stream = call.stream;
            let worker = thread::spawn(move || {
                OleInitialize(None).unwrap();
                let context = unmarshal(stream).unwrap();
                // InvokeCommand is the only call the real worker makes on a
                // marshaled menu. An unknown verb with NO_UI reaches the object
                // and returns an ordinary shell error without any side effect,
                // proving the cross-apartment round-trip works.
                let verb_w: Vec<u16> = "locus-nonexistent-verb".encode_utf16().chain(Some(0)).collect();
                let info = windows::Win32::UI::Shell::CMINVOKECOMMANDINFOEX {
                    cbSize: std::mem::size_of::<windows::Win32::UI::Shell::CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: windows::Win32::UI::Shell::SEE_MASK_UNICODE
                        | windows::Win32::UI::Shell::SEE_MASK_FLAG_NO_UI,
                    lpVerb: windows::core::PCSTR(b"locus-nonexistent-verb\0".as_ptr()),
                    lpVerbW: windows::core::PCWSTR(verb_w.as_ptr()),
                    nShow: windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                let result = context.InvokeCommand((&info as *const windows::Win32::UI::Shell::CMINVOKECOMMANDINFOEX).cast());
                OleUninitialize();
                result
            });
            // The proxy calls back into this STA, so it must keep pumping
            // messages while the worker runs; a bare join would deadlock.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !worker.is_finished() {
                assert!(Instant::now() < deadline, "marshaled command never ran");
                let mut msg = windows_sys::Win32::UI::WindowsAndMessaging::MSG::default();
                while windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageW(
                    &mut msg,
                    std::ptr::null_mut(),
                    0,
                    0,
                    windows_sys::Win32::UI::WindowsAndMessaging::PM_REMOVE,
                ) != 0
                {
                    windows_sys::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
                    windows_sys::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
                }
                thread::sleep(Duration::from_millis(1));
            }
            let result = worker.join().unwrap();
            // A marshaling/disconnect failure means the proxy never reached the
            // original apartment; an ordinary shell error means it did.
            let rpc_failures = [0x8007_06F4u32, 0x8004_01FD, 0x8001_0108, 0x8007_06BA];
            let reached = match &result {
                Ok(()) => true,
                Err(e) => !rpc_failures.contains(&(e.code().0 as u32)),
            };
            assert!(reached, "marshaled menu never reached its apartment: {result:?}");
            OleUninitialize();
        }
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn failing_jobs_report_errors_and_idle_workers_exit() {
        let mut worker = Worker::new(0);
        let missing = std::env::temp_dir().join("locus-shell-missing-9f3a.txt");
        let origin = Location::Folder(std::env::temp_dir());
        worker
            .submit(
                0,
                origin.clone(),
                false,
                Job::Verb {
                    directory: std::env::temp_dir(),
                    paths: vec![missing],
                    verb: "properties".into(),
                },
                0,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while worker.slots.iter().any(|slot| !slot.handle.is_finished()) {
            assert!(Instant::now() < deadline, "shell worker never drained");
            thread::sleep(Duration::from_millis(5));
        }
        // hwnd 0 drops replies instead of posting them; the queue must reset.
        for slot in &worker.slots {
            assert!(slot.queue.lock().unwrap().waiting.is_none());
        }
    }
}
