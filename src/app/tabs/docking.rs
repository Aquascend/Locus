use super::*;
use windows_sys::Win32::System::{
    DataExchange::COPYDATASTRUCT,
    Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION},
};

pub(in crate::app) const PROBE: u32 = WM_APP + 31;
pub(in crate::app) const CLEAR_GAP: u32 = WM_APP + 32;
pub(in crate::app) const TAKE_SHARED: u32 = WM_APP + 33;
pub(in crate::app) const COMMIT: u32 = WM_APP + 38;
pub(in crate::app) const CLAIM: u32 = WM_APP + 39;
pub(in crate::app) const RESULT: u32 = WM_APP + 40;
const GAP_V1: usize = 0x4c470001;
const TAB_V1: usize = 0x4c540001;

pub(in crate::app) struct IncomingTab {
    owner: usize,
    pub(super) pane: usize,
    pub(super) slot: usize,
    pub(super) label: String,
    pub(super) icon: char,
    staged: Option<(usize, PaneTab)>,
    updated: std::time::Instant,
}

pub(in crate::app) struct OutgoingTab {
    ticket: usize,
    tab: usize,
    target: usize,
    thread: u32,
    started: std::time::Instant,
    claimed: bool,
    floating: Option<(floating::FloatingTab, POINT)>,
}

// Same-process transfers retain the actual cached rows and change notification.
struct Handoff {
    from: usize,
    to: usize,
    tab: PaneTab,
}
static HANDOFFS: Mutex<Vec<Handoff>> = Mutex::new(Vec::new());

unsafe fn same_process(hwnd: HWND) -> bool {
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    pid == std::process::id()
}

unsafe fn locus_window(hwnd: HWND) -> bool {
    let mut class = [0; 32];
    let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
    class[..len]
        .iter()
        .copied()
        .eq("Locus.FileBrowser".encode_utf16())
}

unsafe fn peer(source: HWND) -> bool {
    if source.is_null() || !locus_window(source) {
        return false;
    }
    if same_process(source) {
        return true;
    }
    let mut pid = 0;
    GetWindowThreadProcessId(source, &mut pid);
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return false;
    }
    let mut name = vec![0u16; 32768];
    let mut len = name.len() as u32;
    let ok = QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut len);
    CloseHandle(process);
    static EXECUTABLE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    ok != 0
        && EXECUTABLE
            .get_or_init(|| std::env::current_exe().ok())
            .as_ref()
            .is_some_and(|path| path == Path::new(&OsString::from_wide(&name[..len as usize])))
}

// WindowFromPoint is cheap for the common case. If the moving frame covers the
// pointer, walk the windows beneath it in Z order so a covered window cannot
// win over an unrelated application in front of it.
pub(super) unsafe fn window_at(point: POINT, floating: HWND) -> HWND {
    let mut hwnd = GetAncestor(WindowFromPoint(point), GA_ROOT);
    if hwnd.is_null() || hwnd != floating {
        return hwnd;
    }
    loop {
        hwnd = GetWindow(hwnd, GW_HWNDNEXT);
        if hwnd.is_null() {
            return hwnd;
        }
        if IsWindowVisible(hwnd) == 0
            || IsIconic(hwnd) != 0
            || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT != 0
        {
            continue;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r) != 0 && PtInRect(&r, point) != 0 {
            let mut cloaked = 0u32;
            windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                hwnd,
                windows_sys::Win32::Graphics::Dwm::DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            );
            if cloaked == 0 {
                return hwnd;
            }
        }
    }
}

unsafe fn send(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM, timeout: u32) -> usize {
    let mut result = 0;
    if SendMessageTimeoutW(
        hwnd,
        message,
        w,
        l,
        SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
        timeout,
        &mut result,
    ) == 0
    {
        0
    } else {
        result
    }
}

pub(super) unsafe fn probe(hwnd: HWND, screen: POINT) -> Option<(usize, usize)> {
    if !locus_window(hwnd) || IsWindowEnabled(hwnd) == 0 {
        return None;
    }
    let mut point = screen;
    ScreenToClient(hwnd, &mut point);
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    if !(0..(chrome::TOOLBAR_HEIGHT + chrome::ADDRESS_OFFSET) * dpi / 96 + 1).contains(&point.y) {
        return None;
    }
    let result = send(hwnd, PROBE, screen.x as usize, screen.y as isize, 24);
    (result > 0).then(|| ((result - 1) % 4, (result - 1) / 4))
}

unsafe fn copy_data(target: HWND, source: HWND, kind: usize, bytes: &[u8], timeout: u32) -> bool {
    let packet = COPYDATASTRUCT {
        dwData: kind,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr().cast_mut().cast(),
    };
    send(
        target,
        WM_COPYDATA,
        source as usize,
        &packet as *const _ as isize,
        timeout,
    ) != 0
}

pub(super) unsafe fn offer(
    target: HWND,
    source: HWND,
    pane: usize,
    slot: usize,
    loc: &Location,
    view: Option<PaneTab>,
) -> bool {
    if !peer(target) {
        return false;
    }
    let mut payload = Vec::new();
    payload.push(pane as u8);
    payload.extend_from_slice(&(slot as u32).to_le_bytes());
    payload.push(match loc {
        Location::Search(_) => 1,
        Location::LocalSearch { .. } => 2,
        Location::Archive { .. } => 3,
        _ => 0,
    });
    payload.extend_from_slice(title(loc).as_bytes());
    let accepted = copy_data(target, source, GAP_V1, &payload, 50);
    if accepted {
        if let Some(tab) = view {
            // Ticket zero displays the page; only a numbered ticket can commit a tab.
            prepare(target, source, 0, tab);
        }
    }
    accepted
}

pub(super) unsafe fn clear(target: HWND, source: HWND) {
    send(target, CLEAR_GAP, source as usize, 0, 30);
}

unsafe fn prepare(target: HWND, source: HWND, ticket: usize, tab: PaneTab) -> bool {
    if same_process(target) {
        HANDOFFS.lock().unwrap().push(Handoff {
            from: source as usize,
            to: target as usize,
            tab,
        });
        let ok = send(target, TAKE_SHARED, source as _, ticket as isize, 100) != 0;
        HANDOFFS
            .lock()
            .unwrap()
            .retain(|h| h.from != source as usize || h.to != target as usize);
        ok
    } else if peer(target) {
        wire::encode(&tab).is_some_and(|mut bytes| {
            bytes.extend_from_slice(&(ticket as u64).to_le_bytes());
            copy_data(target, source, TAB_V1, &bytes, 150)
        })
    } else {
        false
    }
}

impl App {
    pub(super) fn exporting_lifted(&self, id: usize) -> bool {
        self.outgoing_tabs
            .iter()
            .any(|t| t.tab == id && t.floating.is_some())
    }

    // A timed-out preparation may still finish on the other UI thread. It
    // only stages data. The separate commit must claim a live source ticket.
    pub(super) unsafe fn export_tab(&mut self, target: HWND, pane: usize, index: usize) -> bool {
        let ticket = next_id();
        let mut snapshot = self.snapshot_tab(pane, index);
        if same_process(target) {
            snapshot.id = self.panes[pane].tabs[index].id;
        }
        if !prepare(target, self.hwnd, ticket, snapshot) {
            return false;
        }
        let tab = &mut self.panes[pane].tabs[index];
        tab.detaching = Some(tab.location().clone());
        let id = tab.id;
        self.commit_export(target, ticket, id, None)
    }

    pub(super) unsafe fn export_lifted(
        &mut self,
        target: HWND,
        id: usize,
        floating: floating::FloatingTab,
        screen: POINT,
    ) -> bool {
        let ticket = next_id();
        let prepared = self
            .lifted_tabs
            .iter()
            .find(|t| t.tab.id == id)
            .is_some_and(|lift| prepare(target, self.hwnd, ticket, lift.tab.clone()));
        if !prepared {
            floating.release(screen);
            return false;
        }
        self.commit_export(target, ticket, id, Some((floating, screen)))
    }

    unsafe fn commit_export(
        &mut self,
        target: HWND,
        ticket: usize,
        id: usize,
        floating: Option<(floating::FloatingTab, POINT)>,
    ) -> bool {
        self.outgoing_tabs.push(OutgoingTab {
            ticket,
            tab: id,
            target: target as usize,
            thread: GetWindowThreadProcessId(target, null_mut()),
            started: std::time::Instant::now(),
            claimed: false,
            floating,
        });
        if PostMessageW(target, COMMIT, self.hwnd as usize, ticket as isize) == 0 {
            self.finish_export(ticket, false);
            return false;
        }
        true
    }

    unsafe fn stage(&mut self, source: usize, ticket: usize, tab: PaneTab) -> bool {
        let Some(gap) = self
            .incoming_tab
            .as_mut()
            .filter(|t| t.owner == source && t.pane < self.count)
        else {
            return false;
        };
        if ticket == 0 {
            let pane = gap.pane;
            self.show_dock_view(pane, tab);
        } else {
            gap.staged = Some((ticket, tab));
        }
        true
    }

    unsafe fn commit_tab(&mut self, source: usize, ticket: usize) -> bool {
        let Some(gap) = self.incoming_tab.as_ref().filter(|t| {
            t.owner == source && t.staged.as_ref().is_some_and(|(id, _)| *id == ticket)
        }) else {
            return false;
        };
        let pane = gap.pane;
        let gap = self.incoming_tab.take().unwrap();
        self.invalidate_tab_strip();
        if pane >= self.count
            || send(source as HWND, CLAIM, self.hwnd as _, ticket as isize, 150) == 0
        {
            self.clear_dock_view();
            return false;
        }
        let pos = gap.slot.min(self.panes[pane].tabs.len());
        self.panes[pane].first_visible_tab = self.tab_strip(pane).first;
        self.dock_tab(pane, gap.staged.unwrap().1, pos, false);
        true
    }

    unsafe fn finish_export(&mut self, ticket: usize, success: bool) {
        let Some(index) = self.outgoing_tabs.iter().position(|t| t.ticket == ticket) else {
            return;
        };
        let handoff = self.outgoing_tabs.swap_remove(index);
        let committed = success && handoff.claimed;
        if let Some((floating, point)) = handoff.floating {
            if committed {
                self.take_lifted(handoff.tab);
                // Dropping the covered window completes the move into the target.
            } else {
                floating.release(point);
            }
        } else {
            self.finish_detach(handoff.tab, committed);
        }
        if let Some(frame) = &mut self.moving_frame {
            frame.end(self.hwnd, true);
        }
        self.resume_close_after_transfer();
    }

    pub(in crate::app) unsafe fn expire_transfers(&mut self) {
        for index in (0..self.outgoing_tabs.len()).rev() {
            let t = &self.outgoing_tabs[index];
            if GetWindowThreadProcessId(t.target as HWND, null_mut()) != t.thread
                || (!t.claimed && t.started.elapsed() > Duration::from_secs(3))
            {
                self.finish_export(t.ticket, false);
            }
        }
        if self.incoming_tab.as_ref().is_some_and(|t| {
            let thread = GetWindowThreadProcessId(t.owner as HWND, null_mut());
            if thread == 0 {
                return true;
            }
            if t.updated.elapsed() < Duration::from_secs(3) {
                return false;
            }
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as _,
                ..Default::default()
            };
            GetGUIThreadInfo(thread, &mut info) == 0 || info.hwndCapture != t.owner as HWND
        }) {
            self.incoming_tab = None;
            self.clear_dock_view();
            self.invalidate_tab_strip();
        }
    }
}

pub(in crate::app) unsafe fn dock_message(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
) -> Option<LRESULT> {
    match message {
        PROBE => {
            let mut p = POINT {
                x: w as i32,
                y: l as i32,
            };
            ScreenToClient(hwnd, &mut p);
            Some(
                state(|a| {
                    a.strip_slot(p)
                        .map_or(0, |(pane, slot)| (1 + pane + slot * 4) as LRESULT)
                })
                .unwrap_or(0),
            )
        }
        CLEAR_GAP => {
            state(|a| {
                if a.incoming_tab.as_ref().is_some_and(|t| t.owner == w) {
                    a.incoming_tab = None;
                    a.clear_dock_view();
                    a.invalidate_tab_strip();
                }
            });
            Some(0)
        }
        TAKE_SHARED => {
            let tab = {
                let mut handoffs = HANDOFFS.lock().unwrap();
                let Some(index) = handoffs
                    .iter()
                    .position(|h| h.from == w && h.to == hwnd as usize)
                else {
                    return Some(0);
                };
                handoffs.swap_remove(index).tab
            };
            Some(state(|a| a.stage(w, l as usize, tab) as isize).unwrap_or(0))
        }
        COMMIT => {
            let ok = state(|a| a.commit_tab(w, l as usize)).unwrap_or(false);
            PostMessageW(
                w as HWND,
                RESULT,
                l as usize,
                if ok { hwnd as isize } else { 0 },
            );
            Some(0)
        }
        CLAIM => Some(
            state(|a| {
                let Some(t) = a
                    .outgoing_tabs
                    .iter_mut()
                    .find(|t| t.target == w && t.ticket == l as usize && !t.claimed)
                else {
                    return 0;
                };
                t.claimed = true;
                1
            })
            .unwrap_or(0),
        ),
        RESULT => {
            state(|a| {
                if a.outgoing_tabs
                    .iter()
                    .any(|t| t.ticket == w && (l == 0 || t.target == l as usize && t.claimed))
                {
                    a.finish_export(w, l != 0);
                    if l != 0 {
                        SetForegroundWindow(l as HWND);
                    }
                }
            });
            Some(0)
        }
        WM_COPYDATA if l != 0 => {
            let data = &*(l as *const COPYDATASTRUCT);
            if !matches!(data.dwData, GAP_V1 | TAB_V1) {
                return None;
            }
            if data.cbData == 0
                || data.cbData as usize > wire::LIMIT + 8
                || data.lpData.is_null()
                || !peer(w as HWND)
            {
                return Some(0);
            }
            let bytes = std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize);
            if data.dwData == TAB_V1 {
                if bytes.len() < 8 {
                    return Some(0);
                }
                let (body, ticket) = bytes.split_at(bytes.len() - 8);
                let Ok(ticket) = <[u8; 8]>::try_from(ticket) else {
                    return Some(0);
                };
                let ticket = u64::from_le_bytes(ticket) as usize;
                let accepted = state(|a| {
                    a.incoming_tab.as_ref().is_some_and(|t| t.owner == w)
                        && wire::decode(body).is_some_and(|tab| a.stage(w, ticket, tab))
                })
                .unwrap_or(false);
                return Some(accepted as isize);
            }
            if bytes.len() < 6 || bytes.len() > 131_072 {
                return Some(0);
            }
            let pane = bytes[0] as usize;
            let slot = u32::from_le_bytes(bytes[1..5].try_into().unwrap()) as usize;
            let icon = match bytes[5] {
                0 => '\u{e8b7}',
                1 => '\u{e774}',
                2 => '\u{e721}',
                3 => '\u{f012}',
                _ => return Some(0),
            };
            let Ok(label) = std::str::from_utf8(&bytes[6..]) else {
                return Some(0);
            };
            Some(
                state(|a| {
                    if pane >= a.count || slot > a.panes[pane].tabs.len() {
                        return 0;
                    }
                    a.incoming_tab = Some(IncomingTab {
                        owner: w,
                        pane,
                        slot,
                        label: label.into(),
                        icon,
                        staged: None,
                        updated: std::time::Instant::now(),
                    });
                    a.invalidate_tab_strip();
                    1
                })
                .unwrap_or(0),
            )
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_preparation_and_expired_dock_never_insert_or_remove_a_tab() {
        unsafe {
            let (source, mut app) = super::super::tests::fixture();
            let ticket = next_id();
            let id = app.panes[0].tabs[0].id;
            app.incoming_tab = Some(IncomingTab {
                owner: source as usize,
                pane: 1,
                slot: 0,
                label: "source".into(),
                icon: ' ',
                staged: None,
                updated: std::time::Instant::now(),
            });
            let staged = app.snapshot_tab(0, 0);
            assert!(app.stage(source as _, ticket, staged));
            assert_eq!(app.panes[1].tabs.len(), 1);
            assert!(!app.commit_tab(source as _, ticket + 1));
            // The source abandoned the operation while the preparatory message
            // was delayed. It cannot confirm a late commit for this ticket.
            assert!(!app.commit_tab(source as _, ticket));
            assert_eq!(app.panes[1].tabs.len(), 1);
            app.panes[0].tabs[0].detaching = Some(app.panes[0].location().clone());
            app.outgoing_tabs.push(OutgoingTab {
                ticket,
                tab: id,
                target: source as _,
                thread: GetCurrentThreadId(),
                claimed: false,
                floating: None,
                started: std::time::Instant::now() - Duration::from_secs(8),
            });
            app.expire_transfers();
            assert!(app.outgoing_tabs.is_empty());
            assert_eq!(app.panes[0].tabs[0].id, id);
            assert!(app.panes[0].tabs[0].detaching.is_none());
            DestroyWindow(source);
        }
    }
}
