use super::*;
use std::sync::Mutex;

pub(super) const APPLY: u32 = WM_APP + 36;
pub(super) const MOVE_FRAME: u32 = WM_APP + 37;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Following,
    Docked,
    Released,
    Cancelled,
}

// A detached window containing its only tab can move directly. Making the
// frame transparent over a drop target keeps mouse capture without leaving
// a duplicate window behind the pointer or obscuring the destination strip.
pub(super) struct MovingFrame {
    original: RECT,
    maximized_placement: Option<WINDOWPLACEMENT>,
    offset: POINT,
    point: POINT,
    mode: Mode,
    transparent: bool,
    queued: bool,
}

impl MovingFrame {
    pub(super) unsafe fn new(hwnd: HWND, point: POINT, offset: POINT) -> Self {
        let mut original = RECT::default();
        GetWindowRect(hwnd, &mut original);
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        let maximized_placement = (IsZoomed(hwnd) != 0
            && GetWindowPlacement(hwnd, &mut placement) != 0)
            .then_some(placement);
        Self {
            original,
            maximized_placement,
            offset,
            point,
            mode: Mode::Following,
            transparent: false,
            queued: false,
        }
    }

    pub(super) unsafe fn follow(&mut self, hwnd: HWND, point: POINT, docked: bool) {
        self.point = point;
        self.mode = if docked {
            Mode::Docked
        } else {
            Mode::Following
        };
        self.post(hwnd);
    }
    pub(super) unsafe fn end(&mut self, hwnd: HWND, restore: bool) {
        self.mode = if restore {
            Mode::Cancelled
        } else {
            Mode::Released
        };
        self.post(hwnd);
    }
    unsafe fn post(&mut self, hwnd: HWND) {
        if !self.queued {
            self.queued = PostMessageW(hwnd, MOVE_FRAME, 0, 0) != 0;
        }
    }
}

pub(super) unsafe fn move_frame(hwnd: HWND) {
    let position = state(|a| {
        let frame = a.moving_frame.as_mut()?;
        frame.queued = false;
        let transparent = frame.mode == Mode::Docked;
        let opacity = (transparent != frame.transparent).then_some(transparent);
        frame.transparent = transparent;
        let position = (
            frame.mode,
            frame.original,
            frame.maximized_placement,
            frame.point,
            frame.offset,
            opacity,
        );
        if matches!(frame.mode, Mode::Released | Mode::Cancelled) {
            a.moving_frame = None;
        }
        Some(position)
    })
    .flatten();
    let Some((mode, original, maximized, screen, offset, opacity)) = position else {
        return;
    };
    if let Some(transparent) = opacity {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if transparent {
            SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as i32);
            SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        } else {
            SetWindowLongW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_LAYERED) as i32);
            RedrawWindow(
                hwnd,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_FRAME,
            );
        }
    }
    if mode == Mode::Docked {
        return;
    }
    if let Some(placement) = maximized {
        if mode == Mode::Cancelled {
            SetWindowPlacement(hwnd, &placement);
            return;
        }
        if IsZoomed(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
    }
    let mut actual = RECT::default();
    GetWindowRect(hwnd, &mut actual);
    let (x, y) = if mode == Mode::Cancelled {
        (original.left, original.top)
    } else {
        // Restoring can change the sidebar width and therefore the location of the tab.
        let Some(anchor) = state(|a| POINT {
            x: a.px(a.tab_strip(0).left + offset.x),
            y: a.px(a.tabs_y() + offset.y),
        }) else {
            return;
        };
        let mut origin = POINT::default();
        ClientToScreen(hwnd, &mut origin);
        (
            screen.x - anchor.x - (origin.x - actual.left),
            screen.y - anchor.y - (origin.y - actual.top),
        )
    };
    if (x, y) != (actual.left, actual.top) {
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

struct WindowState {
    hwnd: isize,
    mode: Mode,
    point: POINT,
    offset: POINT,
    queued: bool,
    failed: bool,
    promoted: bool,
    source: isize,
    source_thread: u32,
    tab: usize,
    visible: bool,
}

thread_local! {
    static FOLLOWING: RefCell<Option<Arc<Mutex<WindowState>>>> = const { RefCell::new(None) };
}

pub(super) fn is_drag_window() -> bool {
    FOLLOWING.with(|cell| cell.borrow().is_some())
}

// The window runs its ordinary message loop on a separate STA. Source mouse
// capture stays put until button-up. Only the newest pointer position matters.
pub(super) struct FloatingTab(Arc<Mutex<WindowState>>);

impl FloatingTab {
    pub(super) unsafe fn new(
        source: HWND,
        tab_id: usize,
        tab: PaneTab,
        point: POINT,
        offset: POINT,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Mutex::new(WindowState {
            hwnd: 0,
            mode: Mode::Following,
            point,
            offset,
            queued: false,
            failed: false,
            promoted: false,
            source: source as isize,
            source_thread: GetCurrentThreadId(),
            tab: tab_id,
            visible: IsWindowVisible(source) != 0,
        }));
        let worker = shared.clone();
        let task = std::thread::Builder::new()
            .name("Locus window".into())
            .spawn(move || {
                // Hidden controls are initialized before ready(). SetFocus on their
                // thread could activate the new frame and interrupt source capture.
                FOLLOWING.with(|cell| *cell.borrow_mut() = Some(worker.clone()));
                let result = run_window(Some((tab, point)), |hwnd| {
                    worker.lock().unwrap().hwnd = hwnd as isize;
                    apply(hwnd);
                });
                FOLLOWING.with(|cell| cell.borrow_mut().take());
                let mut s = worker.lock().unwrap();
                s.hwnd = 0;
                if result.is_err() || !s.promoted {
                    s.failed = true;
                    if s.mode != Mode::Cancelled {
                        acknowledge(&s, null_mut());
                    }
                }
            })?;
        tabs::track_window(task);
        Ok(Self(shared))
    }

    pub(super) fn hwnd(&self) -> HWND {
        self.0.lock().unwrap().hwnd as HWND
    }

    fn update(&self, mode: Mode, point: Option<POINT>) {
        let mut s = self.0.lock().unwrap();
        if matches!(s.mode, Mode::Cancelled | Mode::Released) {
            return;
        }
        if let Some(point) = point {
            s.point = point;
        } else if s.mode == mode {
            return;
        }
        s.mode = mode;
        unsafe {
            if s.failed && mode == Mode::Released {
                acknowledge(&s, null_mut());
            }
            if s.hwnd != 0 && !s.queued {
                s.queued = PostMessageW(s.hwnd as HWND, APPLY, 0, 0) != 0;
            }
        }
    }

    pub(super) fn follow(&self, screen: POINT) {
        self.update(Mode::Following, Some(screen));
    }
    pub(super) fn hide(&self) {
        self.update(Mode::Docked, None);
    }
    pub(super) fn release(self, screen: POINT) {
        self.update(Mode::Released, Some(screen));
    }
}

impl Drop for FloatingTab {
    fn drop(&mut self) {
        self.update(Mode::Cancelled, None);
    }
}

unsafe fn acknowledge(s: &WindowState, hwnd: HWND) {
    let mut pid = 0;
    if GetWindowThreadProcessId(s.source as HWND, &mut pid) == s.source_thread
        && pid == std::process::id()
    {
        PostMessageW(s.source as HWND, tabs::DETACHED, s.tab, hwnd as isize);
    }
}

pub(super) unsafe fn apply(hwnd: HWND) {
    let Some(shared) = FOLLOWING.with(|cell| cell.borrow().clone()) else {
        return;
    };
    let (mode, screen, offset, visible) = {
        let mut s = shared.lock().unwrap();
        s.queued = false;
        (s.mode, s.point, s.offset, s.visible)
    };
    match mode {
        Mode::Cancelled => {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        Mode::Docked => {
            if IsWindowVisible(hwnd) != 0 {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
        Mode::Following | Mode::Released => {
            let anchor = state(|a| POINT {
                x: a.px(a.tab_strip(0).left + offset.x),
                y: a.px(a.tabs_y() + offset.y),
            })
            .unwrap_or_default();
            let mut origin = POINT::default();
            ClientToScreen(hwnd, &mut origin);
            let mut frame = RECT::default();
            GetWindowRect(hwnd, &mut frame);
            let show = visible && IsWindowVisible(hwnd) == 0;
            let mut flags = SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOOWNERZORDER;
            flags |= if show { SWP_SHOWWINDOW } else { SWP_NOZORDER };
            SetWindowPos(
                hwnd,
                HWND_TOP,
                screen.x - anchor.x - (origin.x - frame.left),
                screen.y - anchor.y - (origin.y - frame.top),
                0,
                0,
                flags,
            );
            if mode == Mode::Released {
                FOLLOWING.with(|cell| cell.borrow_mut().take());
                if visible {
                    // This is the same ordinary top-level window shown during the drag.
                    SetForegroundWindow(hwnd);
                    state(|a| SetFocus(a.panes[a.active].list));
                }
                let mut state = shared.lock().unwrap();
                state.promoted = true;
                acknowledge(&state, hwnd);
            }
        }
    }
}
