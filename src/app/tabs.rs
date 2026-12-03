use super::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};
use std::thread::JoinHandle;
mod docking;
mod wire;
pub(super) use docking::{
    dock_message, IncomingTab, OutgoingTab, CLAIM, CLEAR_GAP, COMMIT, PROBE, RESULT, TAKE_SHARED,
};

pub(super) const DETACHED: u32 = WM_APP + 28;
static WINDOW_THREADS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

pub(super) fn track_window(handle: JoinHandle<()>) {
    let mut threads = WINDOW_THREADS.lock().unwrap();
    threads.retain(|handle| !handle.is_finished());
    threads.push(handle);
}

pub(super) fn next_id() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Pane {
        pane: usize,
        slot: usize,
    },
    Other {
        hwnd: isize,
        pane: usize,
        slot: usize,
    },
    NewWindow,
    None,
}

#[derive(Clone, Copy)]
pub(super) struct TabDrag {
    pane: usize,
    index: usize,
    id: usize,
    start: POINT,
    pointer: POINT,
    grab: POINT,
    threshold: (i32, i32),
    started: bool,
    target: Destination,
}

// The detached frame owns the live tab. Keep its source position and a shared
// snapshot until a release or dock is acknowledged, so a failed frame can roll back.
pub(super) struct LiftedTab {
    tab: PaneTab,
    pane: usize,
    index: usize,
    selected: usize,
    active: usize,
    placeholder: Option<usize>,
}

struct Insertion {
    pane: usize,
    index: usize,
    slot: usize,
}

/// Strip order with an insertion slot while the pointer is over this pane.
#[derive(Default)]
pub(crate) struct TabProjection {
    removed: Option<usize>,
    inserted: Option<Insertion>,
}

impl TabProjection {
    pub fn count(&self, original: usize) -> usize {
        original - usize::from(self.removed.is_some()) + usize::from(self.inserted.is_some())
    }

    pub fn insertion(&self) -> Option<usize> {
        self.inserted.as_ref().map(|t| t.slot)
    }

    pub fn selected(&self, original: usize, count: usize) -> usize {
        self.insertion().unwrap_or_else(|| {
            (original - usize::from(self.removed.is_some_and(|n| n < original)))
                .min(count.saturating_sub(1))
        })
    }

    pub fn item(&self, pane: usize, mut slot: usize) -> (usize, usize) {
        if let Some(tab) = &self.inserted {
            if tab.slot == slot {
                return (tab.pane, tab.index);
            }
            slot -= usize::from(tab.slot < slot);
        }
        (
            pane,
            slot + usize::from(self.removed.is_some_and(|n| n <= slot)),
        )
    }
}

impl App {
    pub(crate) fn tab_strip(&self, pane: usize) -> chrome::TabStrip {
        let (left, right) = self.pane_edges(pane);
        let pane = &self.panes[pane];
        chrome::TabStrip::new(
            left + chrome::GUTTER / 2,
            right - chrome::GUTTER / 2,
            pane.tabs.len(),
            pane.tab,
            pane.first_visible_tab,
        )
    }

    // Snapshotting a visible tab must not take its rows, watcher or pending selection:
    // the source remains usable when duplicating or while a detached window starts.
    unsafe fn snapshot_tab(&self, pane: usize, index: usize) -> PaneTab {
        let p = &self.panes[pane];
        let mut tab = p.tabs[index].clone();
        tab.id = next_id();
        tab.detaching = None;
        if index == p.tab {
            tab.page = p.page;
            tab.key = p.key;
            tab.desc = p.desc;
            tab.pending_reveal = p.select_after.clone().or(tab.pending_reveal);
            tab.saved_folder = None;
            if !p.pending {
                tab.selection = p.paths();
                tab.top = SendMessageW(p.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
                tab.saved_folder = p.watch.as_ref().map(|watch| SavedFolder {
                    entries: Arc::clone(&p.entries),
                    recency: p.recency,
                    total: p.total,
                    watch: watch.clone(),
                    page_size: self.settings.page_size,
                });
            }
        }
        tab
    }

    unsafe fn remove_moved_tab(&mut self, pane: usize, index: usize) {
        if self.panes[pane].tabs.len() > 1 {
            self.close_tab(pane, index);
        } else {
            let home = std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\"));
            self.panes[pane].tabs[0] =
                PaneTab::with_sort(Location::Folder(home), self.settings.tab_sort());
            self.switch_tab(pane, 0);
        }
    }

    unsafe fn copy_tab(&mut self, source: usize, id: usize, destination: usize) {
        let Some(index) = self.panes[source].tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let duplicate = self.snapshot_tab(source, index);
        let insert_at = if source == destination {
            index + 1
        } else {
            self.panes[destination].tab + 1
        };
        self.insert_tab(destination, duplicate, insert_at);
    }

    unsafe fn insert_tab(&mut self, destination: usize, tab: PaneTab, slot: usize) {
        self.remember_view(destination);
        self.panes[destination].tabs.insert(slot, tab);
        self.activate(destination);
        self.switch_tab(destination, slot);
    }

    unsafe fn move_tab(&mut self, source: usize, id: usize, destination: usize, slot: usize) {
        let Some(index) = self.panes[source]
            .tabs
            .iter()
            .position(|tab| tab.id == id && tab.detaching.is_none())
        else {
            return;
        };
        // Keep the neighbors seen in an overflowed strip in the same viewport on drop.
        self.panes[destination].first_visible_tab = self.tab_strip(destination).first;
        if source != destination {
            self.panes[source].first_visible_tab = self.tab_strip(source).first;
        }
        if source == destination {
            let slot = slot.min(self.panes[source].tabs.len() - 1);
            let selected = self.panes[source].tab == index;
            if !selected {
                self.remember_view(source);
            }
            let pane = &mut self.panes[source];
            let tab = pane.tabs.remove(index);
            pane.tabs.insert(slot, tab);
            pane.tab = slot;
            self.activate(source);
            if selected {
                SetFocus(self.panes[source].list);
                InvalidateRect(self.hwnd, null(), 0);
            } else {
                self.switch_tab(source, slot);
            }
        } else {
            let mut tab = self.snapshot_tab(source, index);
            tab.id = id;
            self.remove_moved_tab(source, index);
            self.insert_tab(
                destination,
                tab,
                slot.min(self.panes[destination].tabs.len()),
            );
        }
    }

    pub(super) unsafe fn finish_detach(&mut self, id: usize, ready: bool) -> bool {
        if self.exporting_lifted(id) {
            // A covered frame can exit while the destination is committing.
            // Only that ticket may decide whether to restore the tab.
            return false;
        }
        if let Some(lifted) = self.take_lifted(id) {
            if !ready {
                if self.tab_drag.is_some_and(|drag| drag.id == id) {
                    self.cancel_tab_drag();
                    self.cancelled_tab_click = true;
                    if GetCapture() == self.hwnd {
                        ReleaseCapture();
                    }
                }
                self.restore_lifted(lifted);
            }
            return !ready;
        }
        for pane in 0..self.panes.len() {
            if let Some(index) = self.panes[pane].tabs.iter().position(|t| t.id == id) {
                let tab = &mut self.panes[pane].tabs[index];
                if let Some(expected) = tab.detaching.take() {
                    if ready && tab.location() == &expected {
                        self.remove_exported_tab(pane, index);
                    }
                    return !ready;
                }
            }
        }
        false
    }

    pub(super) unsafe fn resume_close_after_transfer(&mut self) {
        if self.close_after_transfer && self.lifted_tabs.is_empty() && self.outgoing_tabs.is_empty()
        {
            self.close_after_transfer = false;
            PostMessageW(self.hwnd, WM_CLOSE, 0, 0);
        }
    }

    unsafe fn remove_exported_tab(&mut self, pane: usize, index: usize) {
        if self.count == 1 && self.panes[pane].tabs.len() == 1 {
            // This window is being absorbed by its destination, not closed by the user.
            self.session_path = None;
            PostMessageW(self.hwnd, WM_CLOSE, 0, 0);
        } else {
            self.remove_moved_tab(pane, index);
        }
    }

    fn strip_slot(&self, point: POINT) -> Option<(usize, usize)> {
        let (x, y) = (self.logical(point.x), self.logical(point.y));
        if !(self.panes_top()..self.address_y()).contains(&y) {
            return None;
        }
        self.nearest_pane(x)
            .map(|pane| (pane, self.tab_strip(pane).insertion(x)))
    }

    fn nearest_pane(&self, x: i32) -> Option<usize> {
        (0..self.count).find(|&i| {
            let (l, r) = self.pane_edges(i);
            (l..r).contains(&x)
        })
    }

    pub(crate) fn dragged_tab_x(&self, pane: usize, fallback: i32, first: i32, last: i32) -> i32 {
        let Some(drag) = self.tab_drag.filter(|drag| {
            drag.started && matches!(drag.target,Destination::Pane{pane:target,..} if target==pane)
        }) else {
            return fallback;
        };
        (self.logical(drag.pointer.x) - drag.grab.x).clamp(first, last.max(first))
    }

    unsafe fn destination(
        &self,
        drag: TabDrag,
        index: Option<usize>,
        point: POINT,
        screen: POINT,
    ) -> Destination {
        let floating = if self.moving_frame.is_some() {
            self.hwnd
        } else {
            self.floating_tab.as_ref().map_or(null_mut(), |f| f.hwnd())
        };
        let hit = if IsWindowVisible(self.hwnd) != 0 {
            docking::window_at(screen, floating)
        } else {
            self.hwnd // Native test fixtures run without mapping windows to the desktop.
        };
        if !hit.is_null() && hit != self.hwnd {
            if let Some((pane, slot)) = docking::probe(hit, screen) {
                return Destination::Other {
                    hwnd: hit as isize,
                    pane,
                    slot,
                };
            }
        }
        if self.moving_frame.is_none() {
            let mut slot = if hit == self.hwnd {
                self.strip_slot(point)
            } else {
                None
            };
            // Keep the tab in the strip during small vertical hand movements.
            // Once detached, the actual strip is the magnetic re-entry zone.
            let y = self.logical(point.y);
            let near_border = y < self.panes_top() && y >= self.panes_top() - 44;
            if slot.is_none()
                && (hit == self.hwnd || near_border)
                && self.floating_tab.is_none()
                && (point.y - drag.start.y).abs() < self.px(44)
            {
                let x = self.logical(point.x);
                slot = self
                    .nearest_pane(x)
                    .map(|i| (i, self.tab_strip(i).insertion(x)));
            }
            if let Some((pane, boundary)) = slot {
                if self
                    .lifted_tabs
                    .iter()
                    .any(|t| t.tab.id == drag.id && self.lift_placeholder(t, pane))
                {
                    return Destination::Pane { pane, slot: 0 };
                }
                return Destination::Pane {
                    pane,
                    slot: boundary
                        - usize::from(pane == drag.pane && index.is_some_and(|n| n < boundary)),
                };
            }
        }
        Destination::NewWindow
    }

    unsafe fn start_floating(&mut self, drag: TabDrag, index: usize, screen: POINT) {
        if self.floating_tab.is_some() || self.moving_frame.is_some() {
            return;
        }
        let pane = drag.pane;
        let sole = self.panes[pane].tabs.len() == 1;
        if self.count == 1 && sole {
            self.moving_frame = Some(floating::MovingFrame::new(self.hwnd, screen, drag.grab));
            return;
        }
        let mut tab = self.snapshot_tab(pane, index);
        tab.id = drag.id;
        let Ok(frame) =
            floating::FloatingTab::new(self.hwnd, drag.id, tab.clone(), screen, drag.grab)
        else {
            return;
        };
        let selected = self.panes[pane].tabs[self.panes[pane].tab].id;
        self.remove_moved_tab(pane, index);
        self.lifted_tabs.push(LiftedTab {
            tab,
            pane,
            index,
            selected,
            active: self.active,
            placeholder: sole.then(|| self.panes[pane].tabs[0].id),
        });
        self.floating_tab = Some(frame);
    }

    fn take_lifted(&mut self, id: usize) -> Option<LiftedTab> {
        let index = self.lifted_tabs.iter().position(|t| t.tab.id == id)?;
        Some(self.lifted_tabs.swap_remove(index))
    }

    unsafe fn insert_lifted(&mut self, lifted: LiftedTab, pane: usize, slot: usize) {
        let replace = self.lift_placeholder(&lifted, pane);
        self.dock_tab(pane, lifted.tab, slot, replace);
    }

    unsafe fn restore_lifted(&mut self, lifted: LiftedTab) {
        let (pane, slot, selected, active) =
            (lifted.pane, lifted.index, lifted.selected, lifted.active);
        if selected != lifted.tab.id {
            // Cancelling the drag of an inactive tab should not reload the active list.
            let p = &mut self.panes[pane];
            let slot = slot.min(p.tabs.len());
            p.tabs.insert(slot, lifted.tab);
            p.tab += usize::from(slot <= p.tab);
            self.invalidate_tab_strip();
        } else {
            self.insert_lifted(lifted, pane, slot);
        }
        if self.active != active {
            self.activate(active);
            SetFocus(self.panes[active].list);
        }
    }

    fn lift_placeholder(&self, lifted: &LiftedTab, pane: usize) -> bool {
        lifted.pane == pane
            && self.panes[pane].tabs.len() == 1
            && lifted.placeholder == Some(self.panes[pane].tabs[0].id)
    }

    pub(crate) fn lifted_location(&self, pane: usize, slot: usize) -> Option<&Location> {
        let drag = self.tab_drag?;
        if !matches!(drag.target, Destination::Pane { pane: p, slot: s } if p == pane && s == slot)
        {
            return None;
        }
        self.lifted_tabs
            .iter()
            .find(|t| t.tab.id == drag.id)
            .map(|lift| lift.tab.location())
    }

    pub(crate) fn incoming_label(&self, pane: usize, slot: usize) -> Option<(&str, char)> {
        self.incoming_tab
            .as_ref()
            .filter(|tab| tab.pane == pane && tab.slot.min(self.panes[pane].tabs.len()) == slot)
            .map(|tab| (tab.label.as_str(), tab.icon))
    }

    pub(crate) fn projected_tabs(&self, pane: usize) -> TabProjection {
        if let Some(incoming) = self.incoming_tab.as_ref().filter(|t| t.pane == pane) {
            return TabProjection {
                removed: None,
                inserted: Some(Insertion {
                    pane,
                    index: self.panes[pane].tab,
                    slot: incoming.slot.min(self.panes[pane].tabs.len()),
                }),
            };
        }
        if self.moving_frame.is_some() {
            return TabProjection::default();
        }
        let Some(drag) = self
            .tab_drag
            .filter(|d| d.started && d.target != Destination::None)
        else {
            return TabProjection::default();
        };
        let index = self.dragged_index(drag);
        let replacing_placeholder = matches!(drag.target, Destination::Pane { pane: to, .. } if to == pane)
            && self
                .lifted_tabs
                .iter()
                .any(|t| t.tab.id == drag.id && self.lift_placeholder(t, pane));
        let removed = index
            .filter(|_| pane == drag.pane)
            .or(replacing_placeholder.then_some(0));
        let inserted = match drag.target {
            Destination::Pane { pane: target, slot } if target == pane => Some(Insertion {
                pane: if index.is_some() { drag.pane } else { pane },
                index: index.unwrap_or(self.panes[pane].tab),
                slot: slot.min(self.panes[pane].tabs.len() - usize::from(removed.is_some())),
            }),
            _ => None,
        };
        TabProjection { removed, inserted }
    }

    fn dragged_index(&self, drag: TabDrag) -> Option<usize> {
        if self.floating_tab.is_some() {
            return None;
        }
        let tabs = &self.panes[drag.pane].tabs;
        if tabs.get(drag.index).is_some_and(|t| t.id == drag.id) {
            Some(drag.index)
        } else {
            tabs.iter().position(|t| t.id == drag.id)
        }
    }

    pub(super) unsafe fn start_drag(&mut self, point: POINT) -> bool {
        let Some(&Action::Tab(pane, index)) = self.action_at(point) else {
            return false;
        };
        let Some(tab) = self.panes[pane].tabs.get(index) else {
            return false;
        };
        if tab.detaching.is_some() {
            return false;
        }
        let strip = self.tab_strip(pane);
        let left = strip.left + index.saturating_sub(strip.first) as i32 * strip.width;
        self.tab_drag = Some(TabDrag {
            pane,
            index,
            id: tab.id,
            start: point,
            pointer: point,
            grab: POINT {
                x: (self.logical(point.x) - left).clamp(0, strip.width),
                y: (self.logical(point.y) - self.tabs_y()).clamp(0, 32),
            },
            started: false,
            target: Destination::None,
            threshold: (
                GetSystemMetricsForDpi(SM_CXDRAG, self.dpi).max(1),
                GetSystemMetricsForDpi(SM_CYDRAG, self.dpi).max(1),
            ),
        });
        true
    }

    pub(super) unsafe fn update_drag(&mut self, point: POINT) -> bool {
        let Some(mut drag) = self.tab_drag else {
            return false;
        };
        if !drag.started {
            if (point.x - drag.start.x).abs() < drag.threshold.0
                && (point.y - drag.start.y).abs() < drag.threshold.1
            {
                return true;
            }
            drag.started = true;
            self.set_hover(None);
        }
        let mut screen = point;
        ClientToScreen(self.hwnd, &mut screen);
        let index = self.dragged_index(drag);
        if index.is_none() && self.floating_tab.is_none() {
            self.cancel_tab_drag();
            return true;
        }
        let mut target = self.destination(drag, index, point, screen);
        if drag.target != target {
            if let Destination::Other { hwnd, .. } = drag.target {
                if !matches!(target, Destination::Other { hwnd: next, .. } if next == hwnd) {
                    docking::clear(hwnd as HWND, self.hwnd);
                }
            }
            if let Destination::Other { hwnd, pane, slot } = target {
                let lifted = self.lifted_tabs.iter().find(|t| t.tab.id == drag.id);
                let location = lifted
                    .map(|t| t.tab.location())
                    .or_else(|| index.map(|n| self.panes[drag.pane].tabs[n].location()));
                let same_pane = matches!(drag.target, Destination::Other { hwnd: old, pane: p, .. } if old == hwnd && p == pane);
                let preview = if same_pane {
                    None
                } else {
                    lifted
                        .map(|t| t.tab.clone())
                        .or_else(|| index.map(|n| self.snapshot_tab(drag.pane, n)))
                };
                if !location.is_some_and(|loc| {
                    docking::offer(hwnd as HWND, self.hwnd, pane, slot, loc, preview)
                }) {
                    target = Destination::NewWindow;
                }
            }
        }
        if drag.target != target {
            match target {
                Destination::Pane { pane, .. } if self.floating_tab.is_some() => {
                    if !self.showing_dock_view(pane) {
                        if let Some(lift) = self.lifted_tabs.iter().find(|t| t.tab.id == drag.id) {
                            self.show_dock_view(pane, lift.tab.clone());
                        }
                    }
                }
                _ => self.clear_dock_view(),
            }
        }
        if target == Destination::NewWindow {
            if let Some(index) = index {
                self.start_floating(drag, index, screen);
            }
            if let Some(floating) = &self.floating_tab {
                floating.follow(screen);
            }
        } else if let Some(floating) = &self.floating_tab {
            floating.hide();
        }
        if let Some(frame) = &mut self.moving_frame {
            frame.follow(self.hwnd, screen, target != Destination::NewWindow);
        }
        if drag.target != target {
            drag.target = target;
            self.invalidate_tab_strip();
        } else if let Destination::Pane { pane, .. } = target {
            if point.x != drag.pointer.x {
                let (left, right) = self.pane_edges(pane);
                // The lifted tab may overlap either neighbor. Keep this paint
                // strictly within the tab row; the file list stays untouched.
                let dirty = RECT {
                    left: self.px(left),
                    right: self.px(right),
                    top: self.px(self.panes_top()),
                    bottom: self.px(self.address_y()),
                };
                InvalidateRect(self.hwnd, &dirty, 0);
            }
        }
        drag.pointer = point;
        SetCursor(LoadCursorW(
            null_mut(),
            match target {
                Destination::Pane { .. } | Destination::Other { .. } | Destination::NewWindow => {
                    IDC_ARROW
                }
                Destination::None => IDC_NO,
            },
        ));
        self.tab_drag = Some(drag);
        true
    }

    unsafe fn invalidate_tab_strip(&self) {
        let strip = RECT {
            left: 0,
            top: self.px(self.panes_top()),
            right: self.px(self.width),
            bottom: self.px(self.address_y()),
        };
        InvalidateRect(self.hwnd, &strip, 0);
    }

    pub(super) unsafe fn cancel_tab_drag(&mut self) -> bool {
        let Some(drag) = self.tab_drag.take() else {
            return false;
        };
        self.clear_dock_view();
        if drag.started {
            if let Destination::Other { hwnd, .. } = drag.target {
                docking::clear(hwnd as HWND, self.hwnd);
            }
            self.floating_tab = None;
            if let Some(lifted) = self.take_lifted(drag.id) {
                self.restore_lifted(lifted);
            }
            if let Some(frame) = &mut self.moving_frame {
                frame.end(self.hwnd, true);
            }
            self.invalidate_tab_strip();
        }
        true
    }
}

pub(super) unsafe fn drop_tab(hwnd: HWND, point: POINT) -> bool {
    let picked = state(|a| {
        a.update_drag(point);
        let drag = a.tab_drag.take()?;
        if GetCapture() != hwnd || !matches!(drag.target, Destination::Pane { .. }) {
            a.clear_dock_view();
        }
        if drag.started {
            a.invalidate_tab_strip();
        }
        Some((drag, a.floating_tab.take(), a.moving_frame.is_some()))
    })
    .flatten();
    let Some((drag, floating, moving)) = picked else {
        return false;
    };
    if GetCapture() != hwnd {
        state(|a| {
            if let Some(lifted) = a.take_lifted(drag.id) {
                a.restore_lifted(lifted);
            }
        });
        if moving {
            state(|a| {
                if let Some(frame) = &mut a.moving_frame {
                    frame.end(hwnd, true);
                }
            });
        }
        if let Destination::Other { hwnd: target, .. } = drag.target {
            docking::clear(target as HWND, hwnd);
        }
        return true;
    }
    ReleaseCapture();
    if !drag.started {
        let action = state(|a| {
            let action @ Action::Tab(pane, index) = a.action_at(point)? else {
                return None;
            };
            (a.panes[*pane].tabs.get(*index)?.id == drag.id).then(|| action.clone())
        })
        .flatten();
        if let Some(action) = action {
            dispatch(action);
        }
    } else {
        let mut screen = point;
        ClientToScreen(hwnd, &mut screen);
        match drag.target {
            Destination::Pane { pane, slot } => {
                state(|a| {
                    if let Some(lifted) = a.take_lifted(drag.id) {
                        a.insert_lifted(lifted, pane, slot);
                    } else {
                        a.move_tab(drag.pane, drag.id, pane, slot);
                    }
                });
            }
            Destination::Other { hwnd: target, .. } => {
                let ok = state(|a| {
                    if let Some(floating) = floating {
                        return a.export_lifted(target as HWND, drag.id, floating, screen);
                    }
                    let Some(index) = a.dragged_index(drag) else {
                        return false;
                    };
                    a.export_tab(target as HWND, drag.pane, index)
                }) == Some(true);
                if !ok {
                    docking::clear(target as HWND, hwnd);
                    if moving {
                        state(|a| {
                            if let Some(frame) = &mut a.moving_frame {
                                frame.end(hwnd, true);
                            }
                        });
                    }
                }
            }
            Destination::NewWindow => {
                if moving {
                    state(|a| {
                        if let Some(frame) = &mut a.moving_frame {
                            frame.end(hwnd, false);
                        }
                    });
                } else if let Some(floating) = floating {
                    floating.release(screen);
                } else {
                    alert("无法创建独立窗口，原标签页已保留。");
                }
            }
            Destination::None => {}
        }
    }
    true
}

impl App {
    pub(super) fn dragging_tab(&self) -> bool {
        self.tab_drag.is_some_and(|drag| drag.started) || self.incoming_tab.is_some()
    }

    // Commit an insertion without briefly switching back to the old folder
    // or restarting the directory worker that is already displaying this tab.
    unsafe fn dock_tab(&mut self, pane: usize, mut tab: PaneTab, slot: usize, replace: bool) {
        let p = &mut self.panes[pane];
        let slot = if replace { 0 } else { slot.min(p.tabs.len()) };
        let displayed = p.dock_view.as_ref().is_some_and(|view| {
            view.location() == tab.location()
                && (view.page, view.key, view.desc) == (tab.page, tab.key, tab.desc)
        });
        if displayed {
            tab.preview = p.dock_view.take().and_then(|view| view.preview);
            tab.saved_folder = None;
        } else {
            self.clear_dock_view();
            if !replace {
                self.remember_view(pane);
            }
        }
        let p = &mut self.panes[pane];
        if replace {
            p.tabs[slot] = tab;
        } else {
            p.tabs.insert(slot, tab);
        }
        p.tab = slot;
        self.activate(pane);
        if displayed {
            SetFocus(self.panes[pane].list);
            InvalidateRect(self.hwnd, null(), 0);
        } else {
            self.switch_tab(pane, slot);
        }
    }

    fn showing_dock_view(&self, pane: usize) -> bool {
        self.panes[pane].dock_view.is_some()
    }

    unsafe fn show_dock_view(&mut self, pane: usize, tab: PaneTab) {
        self.clear_dock_view();
        self.remember_view(pane);
        self.panes[pane].dock_view = Some(tab);
        self.load_dock_view(pane);
    }

    pub(super) unsafe fn clear_dock_view(&mut self) {
        if let Some(i) = self.panes.iter().position(|p| p.dock_view.is_some()) {
            self.panes[i].dock_view = None;
            self.load_dock_view(i);
        }
    }

    unsafe fn load_dock_view(&mut self, pane: usize) {
        let index = self.panes[pane].tab;
        self.prepare_tab(pane, index, None);
        self.panes[pane].breadcrumbs.set(Default::default());
        self.load_location(pane);
        self.pane_columns(pane);
        if pane == self.active {
            self.sync_search();
        }
        InvalidateRect(self.hwnd, null(), 0);
    }
}

pub(super) unsafe fn show_tab_menu(hwnd: HWND, screen: POINT) -> bool {
    let mut client = screen;
    ScreenToClient(hwnd, &mut client);
    let Some((pane, id, targets)) = state(|a| {
        let (Action::Tab(pane, index) | Action::Close(pane, index)) = a.action_at(client)? else {
            return None;
        };
        Some((
            *pane,
            a.panes[*pane].tabs.get(*index)?.id,
            a.other_targets(*pane),
        ))
    })
    .flatten() else {
        return false;
    };
    let labels = [
        "在新窗口打开".into(),
        "在本栏复制标签页".into(),
        format!("复制到{}", targets[0].label()),
        format!("复制到{}", targets[1].label()),
    ];
    let Some((choice, _)) = popup(hwnd, &labels, screen) else {
        return true;
    };
    if choice == 0 {
        let tab = state(|a| {
            let index = a.panes[pane].tabs.iter().position(|tab| tab.id == id)?;
            Some(a.snapshot_tab(pane, index))
        })
        .flatten();
        if let Some(tab) = tab {
            let thread = std::thread::Builder::new()
                .name("Locus window".into())
                .spawn(move || {
                    if let Err(err) = run_window(Some((tab, screen)), |window| {
                        present_window(window);
                        SetForegroundWindow(window);
                    }) {
                        alert(&format!("无法打开新窗口（{err}）"));
                    }
                });
            match thread {
                Ok(handle) => track_window(handle),
                Err(err) => alert(&format!("无法打开新窗口（{err}）")),
            }
        }
    } else {
        state(|a| {
            let target = if choice == 1 {
                pane
            } else {
                a.open_target(targets[choice - 2])
            };
            a.copy_tab(pane, id, target);
        });
    }
    true
}

pub(super) fn wait_for_windows() {
    loop {
        let task = WINDOW_THREADS.lock().unwrap().pop();
        let Some(task) = task else { break };
        let _ = task.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread::Builder;

    // These two tests join the same process-wide list of detached window threads.
    static WINDOW_LIFECYCLE: Mutex<()> = Mutex::new(());

    pub(super) unsafe fn fixture() -> (HWND, App) {
        InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as _,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        });
        let hwnd = CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            WS_POPUP,
            0,
            0,
            1200,
            640,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        assert!(!hwnd.is_null());
        let mut app = App::new(hwnd, std::env::temp_dir());
        app.settings.sidebar_visible = false;
        app.align();
        (hwnd, app)
    }

    fn tab_point(app: &App, pane: usize, index: usize, right: bool) -> POINT {
        let r = app
            .regions
            .iter()
            .find(|r| r.action == Action::Tab(pane, index))
            .unwrap();
        POINT {
            x: app.px(r.x + if right { r.w - 4 } else { 4 }),
            y: app.px(r.y + 10),
        }
    }

    fn ids(app: &App, pane: usize) -> Vec<usize> {
        app.panes[pane].tabs.iter().map(|tab| tab.id).collect()
    }

    fn coordinates(p: POINT) -> LPARAM {
        (p.x as u16 as LPARAM) | ((p.y as u16 as LPARAM) << 16)
    }

    #[test]
    fn hovering_a_gap_shows_the_arriving_folder_and_drop_keeps_its_live_list() {
        unsafe {
            let (hwnd, mut app) = fixture();
            let original = app.panes[1].current().clone();
            let incoming = PaneTab::new(Location::Folder(std::env::current_dir().unwrap()));
            app.show_dock_view(1, incoming.clone());
            assert_eq!(app.panes[1].location(), incoming.location());
            assert_eq!(ids(&app, 1), [original.id]);
            app.clear_dock_view();
            assert_eq!(app.panes[1].location(), original.location());
            app.show_dock_view(1, incoming.clone());
            let generation = app.panes[1].generation;
            let rows = Arc::clone(&app.panes[1].entries);
            let id = incoming.id;
            app.dock_tab(1, incoming, 0, false);
            assert_eq!(ids(&app, 1), [id, original.id]);
            assert_eq!(app.panes[1].current().id, id);
            assert_eq!(app.panes[1].generation, generation);
            assert!(Arc::ptr_eq(&rows, &app.panes[1].entries));
            assert!(!app.showing_dock_view(1));
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn reordering_shifts_neighbors_and_keeps_the_active_list_live() {
        unsafe {
            let (hwnd, mut app) = fixture();
            app.count = 1;
            for folder in ["second", "third"] {
                app.panes[0]
                    .tabs
                    .push(PaneTab::new(Location::Folder(folder.into())));
            }
            app.align();
            chrome_paint(&mut app);
            let before = ids(&app, 0);
            let start = coordinates(tab_point(&app, 0, 0, false));
            let end = coordinates(tab_point(&app, 0, 2, true));
            let generation = app.panes[0].generation;
            let rows = Arc::clone(&app.panes[0].entries);
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            window(hwnd, WM_LBUTTONDOWN, 0, start);
            window(hwnd, WM_MOUSEMOVE, 0, end);
            state(|app| {
                chrome_paint(app);
                let preview = app.projected_tabs(0);
                assert_eq!(preview.insertion(), Some(2));
                let order: Vec<_> = (0..3).map(|slot| preview.item(0, slot).1).collect();
                assert_eq!(order, [1, 2, 0]);
                assert_eq!(ids(app, 0), before);
            });
            window(hwnd, WM_MOUSEMOVE, 0, end);
            window(hwnd, WM_LBUTTONUP, 0, end);
            let mut app = APP.with(|slot| slot.borrow_mut().take().unwrap());
            assert_eq!(ids(&app, 0), [before[1], before[2], before[0]]);
            assert_eq!(app.panes[0].tab, 2);
            assert_eq!(app.panes[0].generation, generation);
            assert!(Arc::ptr_eq(&rows, &app.panes[0].entries));
            // The first boundary is also valid when moving from the right.
            chrome_paint(&mut app);
            let from = coordinates(tab_point(&app, 0, 2, false));
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            window(hwnd, WM_LBUTTONDOWN, 0, from);
            window(hwnd, WM_LBUTTONUP, 0, start);
            let app = APP.with(|slot| slot.borrow_mut().take().unwrap());
            assert_eq!(ids(&app, 0), before);
            assert_eq!(app.panes[0].tab, 0);
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn overflowed_target_previews_the_actual_gap_and_escape_restores_both_strips() {
        unsafe {
            let (hwnd, mut app) = fixture();
            for n in 1..12 {
                app.panes[1]
                    .tabs
                    .push(PaneTab::new(Location::Folder(format!("folder-{n}").into())));
            }
            app.panes[1].tab = 8;
            chrome_paint(&mut app);
            let left = ids(&app, 0);
            let right = ids(&app, 1);
            let first = app
                .regions
                .iter()
                .find_map(|r| match r.action {
                    Action::Tab(1, index) => Some(index),
                    _ => None,
                })
                .unwrap();
            assert!(first > 0 && first < 8);
            // The left edge of the second visible tab lies between two real tab IDs.
            let slot = first + 1;
            let target = coordinates(tab_point(&app, 1, slot, false));
            let start = coordinates(tab_point(&app, 0, 0, false));
            let tail = app
                .regions
                .iter()
                .find(|r| r.action == Action::New(1))
                .unwrap();
            let tail = POINT {
                x: app.px(tail.x + 4),
                y: app.px(tail.y + 5),
            };
            assert_eq!(app.strip_slot(tail), Some((1, 9)));
            APP.with(|cell| *cell.borrow_mut() = Some(app));
            window(hwnd, WM_LBUTTONDOWN, 0, start);
            window(hwnd, WM_MOUSEMOVE, 0, target);
            state(|app| {
                chrome_paint(app);
                let p = app.projected_tabs(1);
                assert_eq!(p.insertion(), Some(slot));
                assert_eq!(p.item(1, slot - 1), (1, slot - 1));
                assert_eq!(p.item(1, slot), (0, 0));
                assert_eq!(p.item(1, slot + 1), (1, slot));
            });
            assert!(key(&MSG {
                hwnd,
                message: WM_KEYDOWN,
                wParam: VK_ESCAPE as _,
                ..Default::default()
            }));
            window(hwnd, WM_LBUTTONUP, 0, target);
            state(|app| {
                assert_eq!(ids(app, 0), left);
                assert_eq!(ids(app, 1), right);
                assert!(app.projected_tabs(1).insertion().is_none());
            });
            window(hwnd, WM_LBUTTONDOWN, 0, start);
            window(hwnd, WM_MOUSEMOVE, 0, target);
            window(hwnd, WM_LBUTTONUP, 0, target);
            let app = APP.with(|cell| cell.borrow_mut().take().unwrap());
            let mut expected = right;
            expected.insert(slot, left[0]);
            assert_eq!(ids(&app, 1), expected);
            assert_eq!((app.active, app.panes[1].tab), (1, slot));
            assert_eq!(app.tab_strip(1).first, first);
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn vertical_pull_creates_a_full_window_then_redocks_in_the_same_gesture() {
        let _exclusive = WINDOW_LIFECYCLE.lock().unwrap();
        unsafe {
            let (hwnd, mut app) = fixture();
            chrome_paint(&mut app);
            let id = app.panes[0].tabs[0].id;
            let start = tab_point(&app, 0, 0, false);
            let gap = tab_point(&app, 1, 0, false);
            let below = POINT {
                x: start.x + 8,
                y: start.y + app.px(65),
            };
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            window(hwnd, WM_LBUTTONDOWN, 0, coordinates(start));
            window(
                hwnd,
                WM_MOUSEMOVE,
                0,
                coordinates(POINT {
                    x: start.x + 15,
                    y: start.y,
                }),
            );
            assert_eq!(state(|a| a.floating_tab.is_some()), Some(false));
            window(hwnd, WM_MOUSEMOVE, 0, coordinates(below));
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            let float = loop {
                let float = state(|a| a.floating_tab.as_ref().unwrap().hwnd()).unwrap();
                if !float.is_null() {
                    break float;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            };
            assert!(!GetDlgItem(float, 100).is_null());
            assert!(!FindWindowExW(float, null_mut(), w!("SysListView32"), null()).is_null());
            let mut outer = RECT::default();
            GetWindowRect(float, &mut outer);
            assert!(outer.right - outer.left > 600);
            assert!(GetWindow(float, GW_OWNER).is_null());
            assert_eq!(
                GetWindowLongW(float, GWL_EXSTYLE) as u32 & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE),
                0
            );
            assert!(state(|a| !ids(a, 0).contains(&id)).unwrap());
            assert_eq!(GetCapture(), hwnd);
            window(hwnd, WM_MOUSEMOVE, 0, coordinates(gap));
            assert_eq!(state(|a| a.projected_tabs(1).insertion()), Some(Some(0)));
            window(hwnd, WM_LBUTTONUP, 0, coordinates(gap));
            assert_eq!(state(|a| a.panes[1].tabs[0].id), Some(id));
            wait_for_windows();
            assert_eq!(IsWindow(float), 0);
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
        }
    }

    #[test]
    fn copy_and_drag_keep_tab_history_and_the_original_pane_valid() {
        unsafe {
            let (hwnd, mut app) = fixture();
            let root = std::env::current_dir().unwrap();
            let child = root.join("src");
            let mut original = PaneTab::new(Location::Folder(child.clone()));
            original.navigate(Location::Folder(root.clone()));
            original.navigate(Location::LocalSearch {
                directory: root.clone(),
                query: "*.rs".into(),
            });
            assert!(original.back());
            original.desc = true;
            original.key = SortKey::Name;
            app.panes[0].tabs.push(original);
            let id = app.panes[0].tabs[1].id;
            // Duplicate an inactive tab: opening the copy must preserve both older and newer visits.
            app.copy_tab(0, id, 0);
            assert_eq!(app.panes[0].tabs.len(), 3);
            assert_eq!(app.panes[0].current().trail(), Some(child.as_path()));
            assert!(matches!(
                app.panes[0].current().next(),
                Some(Location::LocalSearch { .. })
            ));
            assert_eq!(app.panes[0].key, SortKey::Name);
            let copy = app.panes[0].tabs[2].id;
            app.copy_tab(0, copy, 1);
            assert_eq!((app.active, app.panes[1].tabs.len()), (1, 2));
            app.close_tab(1, 0);
            chrome_paint(&mut app);
            let r = app
                .regions
                .iter()
                .find(|r| r.action == Action::Tab(1, 0))
                .unwrap();
            let start = POINT {
                x: app.px(r.x + 12),
                y: app.px(r.y + 8),
            };
            let target = POINT {
                x: app.px(app.pane_edges(0).1 - 30),
                y: app.px(app.tabs_y() + 15),
            };
            assert!(app
                .strip_slot(POINT {
                    x: start.x,
                    y: app.px(app.list_y() + 35)
                })
                .is_none());
            APP.with(|slot| *slot.borrow_mut() = Some(app));
            let packed = |p: POINT| (p.x as u16 as LPARAM) | ((p.y as u16 as LPARAM) << 16);
            window(hwnd, WM_LBUTTONDOWN, 0, packed(start));
            window(hwnd, WM_MOUSEMOVE, 0, packed(target));
            assert_eq!(state(|a| a.projected_tabs(0).insertion()), Some(Some(3)));
            window(hwnd, WM_LBUTTONUP, 0, packed(target));
            let app = APP.with(|slot| slot.borrow_mut().take().unwrap());
            assert_eq!(app.active, 0);
            assert_eq!(app.panes[0].tabs.len(), 4);
            assert_eq!(app.panes[0].current().trail(), Some(child.as_path()));
            assert!(matches!(
                app.panes[0].current().next(),
                Some(Location::LocalSearch { .. })
            ));
            assert_eq!(app.panes[1].tabs.len(), 1);
            assert_eq!(app.panes[1].current().previous(), None);
            DestroyWindow(hwnd);
        }
    }

    #[test]
    fn detached_tab_leaves_source_on_pull_and_survives_button_up() {
        let _exclusive = WINDOW_LIFECYCLE.lock().unwrap();
        unsafe {
            let (hwnd, mut source) = fixture();
            let source_tab = PaneTab::new(Location::LocalSearch {
                directory: std::env::temp_dir(),
                query: "tab-window-test".into(),
            });
            let original = source_tab.id;
            source.panes[0].tabs.push(source_tab);
            chrome_paint(&mut source);
            let r = source
                .regions
                .iter()
                .find(|r| r.action == Action::Tab(0, 1))
                .unwrap();
            let tab = POINT {
                x: source.px(r.x + 8),
                y: source.px(r.y + 8),
            };
            let outside = POINT {
                x: source.px(source.width + 80),
                y: tab.y,
            };
            APP.with(|slot| *slot.borrow_mut() = Some(source));
            let packed = |p: POINT| p.x as u16 as LPARAM | ((p.y as u16 as LPARAM) << 16);
            window(hwnd, WM_LBUTTONDOWN, 0, packed(tab));
            window(
                hwnd,
                WM_MOUSEMOVE,
                0,
                packed(POINT {
                    x: tab.x + 1,
                    y: tab.y,
                }),
            );
            window(hwnd, WM_LBUTTONUP, 0, packed(tab));
            assert_eq!(state(|a| a.panes[0].tab), Some(1));

            window(hwnd, WM_LBUTTONDBLCLK, 0, packed(tab));
            window(hwnd, WM_MOUSEMOVE, 0, packed(outside));
            assert!(state(|a| !ids(a, 0).contains(&original)).unwrap());
            assert!(key(&MSG {
                hwnd,
                message: WM_KEYDOWN,
                wParam: VK_ESCAPE as _,
                ..Default::default()
            }));
            window(hwnd, WM_LBUTTONUP, 0, packed(outside));
            assert_eq!(
                state(|a| a.panes[0].tabs[1].detaching.is_none()),
                Some(true)
            );

            window(hwnd, WM_LBUTTONDOWN, 0, packed(tab));
            window(hwnd, WM_MOUSEMOVE, 0, packed(outside));
            window(hwnd, WM_LBUTTONUP, 0, packed(outside));
            state(|a| {
                assert_eq!(a.panes[0].tabs.len(), 1);
                assert!(!ids(a, 0).contains(&original));
            })
            .unwrap();
            let mut ack = MSG::default();
            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            while PeekMessageW(&mut ack, hwnd, DETACHED, DETACHED, PM_REMOVE) == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no detached window acknowledgement"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(ack.wParam, original);
            let other = ack.lParam as HWND;
            assert!(!other.is_null());
            window(hwnd, DETACHED, ack.wParam, ack.lParam);
            assert_eq!(state(|a| a.panes[0].tabs.len()), Some(1));
            DestroyWindow(hwnd);
            APP.with(|slot| slot.borrow_mut().take());
            assert_ne!(IsWindow(other), 0);
            assert!(GetWindow(other, GW_OWNER).is_null());
            PostMessageW(other, WM_CLOSE, 0, 0);
            wait_for_windows();
            assert_eq!(IsWindow(other), 0);
        }
    }

    #[test]
    fn detached_window_keeps_a_search_tab_after_source_closes() {
        unsafe {
            let (hwnd, mut source) = fixture();
            let root = std::env::current_dir().unwrap();
            let search = Location::Search("ext:rs".into());
            let mut tab = PaneTab::new(Location::Folder(root.clone()));
            tab.navigate(search.clone());
            tab.page = 2;
            tab.key = SortKey::Size;
            tab.desc = true;
            tab.selection.push(root.join("Cargo.toml"));
            source.panes[0].tabs.push(tab);
            let id = source.panes[0].tabs[1].id;
            source.panes[0].tabs[1].detaching = Some(search.clone());
            assert!(source.finish_detach(id, false));
            assert_eq!(source.panes[0].tabs.len(), 2);
            let moved = source.snapshot_tab(0, 1);
            source.panes[0].tabs[1].detaching = Some(search.clone());
            let (tx, rx) = mpsc::channel();
            let task = Builder::new()
                .spawn(move || {
                    run_window(Some((moved, POINT { x: 90, y: 90 })), |other| {
                        let observed = state(|a| {
                            let p = &a.panes[0];
                            let tab = &p.tabs[p.tab];
                            (
                                a.count,
                                tab.location().clone(),
                                tab.previous().cloned(),
                                p.page,
                                p.key,
                                tab.selection.clone(),
                            )
                        })
                        .unwrap();
                        tx.send((other as isize, observed)).unwrap();
                    })
                })
                .unwrap();
            let (other, observed) = rx.recv_timeout(Duration::from_secs(12)).unwrap();
            assert!(!source.finish_detach(id, true));
            assert_eq!(source.panes[0].tabs.len(), 1);
            DestroyWindow(hwnd);
            drop(source);
            assert_ne!(IsWindow(other as HWND), 0);
            PostMessageW(other as HWND, WM_CLOSE, 0, 0);
            task.join().unwrap().unwrap();
            assert_eq!(
                observed,
                (
                    1,
                    search,
                    Some(Location::Folder(root.clone())),
                    2,
                    SortKey::Size,
                    vec![root.join("Cargo.toml")]
                )
            );
        }
    }
}
