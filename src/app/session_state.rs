use super::*;
use crate::session::{PaneSession, TabSession};

impl App {
    pub(super) unsafe fn save_session(&self) -> std::io::Result<()> {
        if floating::is_drag_window() {
            return Ok(());
        }
        let Some(path) = &self.session_path else {
            return Ok(());
        };
        self.session_snapshot().save_to(path)
    }

    fn session_snapshot(&self) -> Session {
        let panes = self
            .panes
            .iter()
            .map(|p| {
                let tabs = p
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(index, tab)| {
                        let current = p.loaded && index == p.tab;
                        let visible_rows = current && (!p.pending || tab.preview.is_some());
                        TabSession {
                            location: tab.location().clone(),
                            page: if current { p.page } else { tab.page },
                            key: if current { p.key } else { tab.key },
                            desc: if current { p.desc } else { tab.desc },
                            top: if visible_rows {
                                unsafe { SendMessageW(p.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize }
                            } else {
                                tab.top
                            },
                            selection: if visible_rows {
                                p.paths()
                            } else {
                                tab.selection.clone()
                            },
                            pending_reveal: if current {
                                &p.select_after
                            } else {
                                &tab.pending_reveal
                            }
                            .clone(),
                            preview: tab.preview.clone(),
                        }
                    })
                    .collect();
                PaneSession { tab: p.tab, tabs }
            })
            .collect();
        Session {
            count: self.count,
            active: self.active,
            pane_order: self.pane_order,
            panes,
        }
    }

    /// Poll a cheap structural signature on the existing timer. Once it stays
    /// unchanged for a moment, hand the encoded snapshot to the background
    /// writer. A force-killed process therefore loses at most ~2s of changes.
    pub(super) unsafe fn autosave_session(&mut self) {
        if floating::is_drag_window() || self.session_path.is_none() {
            return;
        }
        let signature = self.session_signature();
        if signature == self.session_saved_sig {
            self.session_pending = None;
            return;
        }
        let now = Instant::now();
        match self.session_pending {
            Some((pending, since)) if pending == signature => {
                if now.duration_since(since) >= Duration::from_millis(1200) {
                    self.session_pending = None;
                    if let Some(bytes) = self.session_snapshot().encode() {
                        let path = self.session_path.clone().unwrap();
                        self.session_saver.submit(path, bytes);
                        self.session_saved_sig = signature;
                    }
                }
            }
            _ => self.session_pending = Some((signature, now)),
        }
    }

    fn session_signature(&self) -> u64 {
        fn mix(hash: &mut u64, bytes: &[u8]) {
            for &byte in bytes {
                *hash ^= u64::from(byte);
                *hash = hash.wrapping_mul(0x100000001b3);
            }
        }
        fn number(hash: &mut u64, value: u64) {
            mix(hash, &value.to_le_bytes());
        }
        fn os(hash: &mut u64, text: &std::ffi::OsStr) {
            for unit in text.encode_wide() {
                number(hash, u64::from(unit));
            }
        }
        fn location(hash: &mut u64, location: &Location) {
            match location {
                Location::Folder(path) => {
                    number(hash, 0);
                    os(hash, path.as_os_str());
                }
                Location::LocalSearch { directory, query } => {
                    number(hash, 1);
                    os(hash, directory.as_os_str());
                    mix(hash, query.as_bytes());
                }
                Location::Search(query) => {
                    number(hash, 2);
                    mix(hash, query.as_bytes());
                }
                Location::Archive { file, directory } => {
                    number(hash, 3);
                    os(hash, file.as_os_str());
                    os(hash, directory.as_os_str());
                }
            }
        }
        let mut hash = 0xcbf29ce484222325u64;
        number(&mut hash, self.count as u64);
        number(&mut hash, self.active as u64);
        for id in self.pane_order {
            number(&mut hash, id as u64);
        }
        for (i, pane) in self.panes.iter().enumerate() {
            number(&mut hash, i as u64);
            number(&mut hash, pane.tab as u64);
            number(&mut hash, pane.tabs.len() as u64);
            for tab in &pane.tabs {
                location(&mut hash, tab.location());
                number(&mut hash, tab.page as u64);
                number(&mut hash, tab.key as u64);
                number(&mut hash, u64::from(tab.desc));
            }
            if i < self.count && pane.loaded {
                number(&mut hash, pane.page as u64);
                number(&mut hash, pane.key as u64);
                number(&mut hash, u64::from(pane.desc));
                let top = unsafe { SendMessageW(pane.list, LVM_GETTOPINDEX, 0, 0) };
                number(&mut hash, top.max(0) as u64);
                number(&mut hash, unsafe { list::selected(pane.list) }.len() as u64);
            }
        }
        hash
    }

    pub(super) fn restore_session(&mut self, saved: Session, requested: Option<PathBuf>) {
        self.count = saved.count;
        self.active = saved.active;
        self.pane_order = saved.pane_order;
        for (pane, saved) in self.panes.iter_mut().zip(saved.panes) {
            pane.tab = saved.tab;
            pane.tabs = saved
                .tabs
                .into_iter()
                .map(|saved| {
                    let mut tab = PaneTab::with_sort(saved.location, (saved.key, saved.desc));
                    tab.page = saved.page;
                    tab.top = saved.top;
                    tab.selection = saved.selection;
                    tab.pending_reveal = saved.pending_reveal;
                    tab.preview = saved.preview;
                    tab
                })
                .collect();
        }
        if let Some(path) = requested {
            // Honor an explicit launch directory before any worker starts.
            let left = self.visible_panes().next().unwrap();
            let pane = &mut self.panes[left];
            let location = Location::Folder(path);
            if pane.location() != &location {
                pane.tab = pane
                    .tabs
                    .iter()
                    .position(|tab| tab.location() == &location)
                    .unwrap_or_else(|| {
                        pane.tabs
                            .push(PaneTab::with_sort(location, self.settings.tab_sort()));
                        pane.tabs.len() - 1
                    });
            }
            self.active = left;
        }
    }
}
