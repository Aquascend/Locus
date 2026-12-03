use super::*;
use crate::session::{Reader, TabSession, Writer};

// Between processes, transfer the same lossless path and view metadata as a
// saved session, plus both directions of the tab's live navigation history.
pub(super) const LIMIT: usize = 16 * 1024 * 1024;

pub(super) fn encode(tab: &PaneTab) -> Option<Vec<u8>> {
    let mut w = Writer::default();
    TabSession {
        location: tab.location().clone(),
        page: tab.page,
        top: tab.top,
        key: tab.key,
        desc: tab.desc,
        selection: tab.selection.clone(),
        pending_reveal: tab.pending_reveal.clone(),
        preview: None,
    }
    .write(&mut w)?;
    let (current, visits) = tab.visits();
    w.u32(current.try_into().ok()?);
    w.u32(visits.len().try_into().ok()?);
    for (loc, trail) in visits {
        w.location(loc)?;
        w.u8(trail.is_some() as u8);
        if let Some(path) = trail {
            w.os_str(path.as_os_str())?;
        }
        if w.bytes.len() > LIMIT {
            return None;
        }
    }
    Some(w.bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Option<PaneTab> {
    if bytes.len() > LIMIT {
        return None;
    }
    let mut r = Reader::new(bytes);
    let view = TabSession::read(&mut r)?;
    let current = r.u32()? as usize;
    let count = r.u32()?;
    let mut visits = Vec::new();
    for _ in 0..count {
        let loc = r.location()?;
        let trail = match r.u8()? {
            0 => None,
            1 => Some(PathBuf::from(r.os_string()?)),
            _ => return None,
        };
        visits.push((loc, trail));
    }
    let history = Tab::from_visits(visits, current)?;
    if !r.is_empty() || history.location() != &view.location {
        return None;
    }
    let mut tab = PaneTab::with_sort(view.location, (view.key, view.desc));
    tab.history = history;
    tab.page = view.page;
    tab.top = view.top;
    tab.selection = view.selection;
    tab.pending_reveal = view.pending_reveal;
    Some(tab)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_tab_preserves_navigation_sort_selection_and_archive_paths() {
        let archive = PathBuf::from(r"C:\工程\数据.zip");
        let inside = archive.join("模型");
        let mut tab = PaneTab::new(Location::Folder(PathBuf::from(r"C:\工程")));
        tab.navigate(Location::Archive {
            file: archive.clone(),
            directory: inside.clone(),
        });
        tab.navigate(Location::Search("ext:obj".into()));
        tab.back();
        tab.key = SortKey::Size;
        tab.page = 5;
        tab.top = 17;
        tab.selection = vec![inside.join("椅子.obj")];
        let packet = encode(&tab).unwrap();
        let copy = decode(&packet).unwrap();
        assert_eq!(copy.location(), tab.location());
        assert_eq!(copy.previous(), tab.previous());
        assert_eq!(copy.next(), tab.next());
        assert_eq!(
            (copy.key, copy.page, copy.top, copy.selection),
            (SortKey::Size, 5, 17, tab.selection)
        );
        assert!(decode(&packet[..packet.len() - 1]).is_none());
    }
}
