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
                                SendMessageW(p.list, LVM_GETTOPINDEX, 0, 0).max(0) as usize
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
        .save_to(path)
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
