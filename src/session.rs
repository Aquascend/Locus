use crate::model::{Location, SortKey};
pub(crate) use crate::snapshot::Preview;
use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const HEADER: &[u8] = b"LocusSession\x01";
const MAX_METADATA: usize = 32 << 20;
const PREVIEW_BUDGET: usize = 4 << 20;
pub(crate) const MAX_PREVIEW_BYTES: usize = 1 << 20;
const FRAME_HEADER: usize = 9;
const MIN_PREVIEW_BYTES: usize = 12; // page size and total count, with no rows
const MAX_TABS: usize = 65_536;

pub(crate) struct Session {
    pub count: usize,
    pub active: usize,
    pub pane_order: [usize; 3],
    pub panes: Vec<PaneSession>,
}

pub(crate) struct PaneSession {
    pub tab: usize,
    pub tabs: Vec<TabSession>,
}

pub(crate) struct TabSession {
    pub location: Location,
    pub page: usize,
    pub top: usize,
    pub key: SortKey,
    pub desc: bool,
    pub selection: Vec<PathBuf>,
    pub pending_reveal: Option<PathBuf>,
    pub preview: Option<StoredPreview>,
}

#[derive(Clone, Debug)]
pub(crate) enum StoredPreview {
    Loaded(Preview),
    Packed(Arc<[u8]>),
}

impl StoredPreview {
    pub fn resolve(&self, folder: &Path, page: usize) -> Option<Preview> {
        match self {
            Self::Packed(bytes) => Preview::decode(bytes, folder, page),
            Self::Loaded(preview) => Some(preview.clone()),
        }
    }

    fn encoded(&self, folder: &Path, page: usize) -> Option<Cow<'_, [u8]>> {
        match self {
            Self::Packed(bytes) => Some(Cow::Borrowed(bytes)),
            Self::Loaded(preview) => preview.encode(folder, page).map(Cow::Owned),
        }
    }
}

pub(crate) fn default_path() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    root.is_absolute()
        .then(|| root.join("Locus").join("session.bin"))
}

#[derive(Default)]
pub(crate) struct Writer {
    pub bytes: Vec<u8>,
}

impl Writer {
    pub fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }
    pub fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    pub fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    pub fn os_str(&mut self, value: &OsStr) -> Option<()> {
        let at = self.bytes.len();
        self.u32(0);
        self.bytes
            .extend(value.encode_wide().flat_map(u16::to_le_bytes));
        let len = u32::try_from((self.bytes.len() - at - 4) / 2).ok()?;
        self.bytes[at..at + 4].copy_from_slice(&len.to_le_bytes());
        Some(())
    }
    fn string(&mut self, text: &str) -> Option<()> {
        self.u32(text.len().try_into().ok()?);
        self.bytes.extend_from_slice(text.as_bytes());
        Some(())
    }
}

pub(crate) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (value, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(value)
    }
    pub fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }
    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }
    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
    pub fn os_string(&mut self) -> Option<OsString> {
        let len = (self.u32()? as usize).checked_mul(2)?;
        let units: Vec<_> = self
            .bytes(len)?
            .chunks_exact(2)
            .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
            .collect();
        Some(OsString::from_wide(&units))
    }
    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        Some(std::str::from_utf8(self.bytes(len)?).ok()?.to_owned())
    }
    fn boolean(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

impl Writer {
    pub(crate) fn location(&mut self, location: &Location) -> Option<()> {
        match location {
            Location::Folder(path) => {
                self.u8(0);
                self.os_str(path.as_os_str())?;
            }
            Location::LocalSearch { directory, query } => {
                self.u8(1);
                self.os_str(directory.as_os_str())?;
                self.string(query)?;
            }
            Location::Search(query) => {
                self.u8(2);
                self.string(query)?;
            }
            Location::Archive { file, directory } => {
                self.u8(3);
                self.os_str(file.as_os_str())?;
                self.os_str(directory.as_os_str())?;
            }
        }
        Some(())
    }
}

impl Reader<'_> {
    pub(crate) fn location(&mut self) -> Option<Location> {
        Some(match self.u8()? {
            0 => Location::Folder(self.os_string()?.into()),
            1 => Location::LocalSearch {
                directory: self.os_string()?.into(),
                query: self.string()?,
            },
            2 => Location::Search(self.string()?),
            3 => Location::Archive {
                file: self.os_string()?.into(),
                directory: self.os_string()?.into(),
            },
            _ => return None,
        })
    }
}

impl TabSession {
    pub(crate) fn write(&self, w: &mut Writer) -> Option<()> {
        if self.selection.len() > 500 {
            return None;
        }
        w.location(&self.location)?;
        w.u64(self.page as u64);
        w.u64(self.top as u64);
        w.u8(match self.key {
            SortKey::Name => 0,
            SortKey::Modified => 1,
            SortKey::Kind => 2,
            SortKey::Size => 3,
            SortKey::Parent => 4,
            SortKey::Extension => 5,
            SortKey::Created => 6,
            SortKey::Accessed => 7,
            SortKey::Attributes => 8,
        });
        w.u8(self.desc as u8);
        w.u32(self.selection.len().try_into().ok()?);
        for path in &self.selection {
            w.os_str(path.as_os_str())?;
        }
        w.u8(self.pending_reveal.is_some() as u8);
        if let Some(path) = &self.pending_reveal {
            w.os_str(path.as_os_str())?;
        }
        Some(())
    }

    pub(crate) fn read(r: &mut Reader<'_>) -> Option<Self> {
        let location = r.location()?;
        let page = r.u64()?.try_into().ok()?;
        let top = r.u64()?.try_into().ok()?;
        let key = match r.u8()? {
            0 => SortKey::Name,
            1 => SortKey::Modified,
            2 => SortKey::Kind,
            3 => SortKey::Size,
            4 => SortKey::Parent,
            5 => SortKey::Extension,
            6 => SortKey::Created,
            7 => SortKey::Accessed,
            8 => SortKey::Attributes,
            _ => return None,
        };
        let desc = r.boolean()?;
        let count = r.u32()? as usize;
        // All selections come from a single displayed page (maximum 500 rows).
        if count > 500 {
            return None;
        }
        let mut selection = Vec::with_capacity(count);
        for _ in 0..count {
            selection.push(r.os_string()?.into());
        }
        let pending_reveal = if r.boolean()? {
            Some(r.os_string()?.into())
        } else {
            None
        };
        Some(Self {
            location,
            page,
            top,
            key,
            desc,
            selection,
            pending_reveal,
            preview: None,
        })
    }
}

impl Session {
    fn valid_order(mut order: [usize; 3]) -> bool {
        order.sort_unstable();
        order == [0, 1, 2]
    }

    pub(crate) fn encode(&self) -> Option<Vec<u8>> {
        if !(1..=3).contains(&self.panes.len())
            || !(1..=self.panes.len()).contains(&self.count)
            || self.active >= self.count
            || !Self::valid_order(self.pane_order)
        {
            return None;
        }
        let mut w = Writer::default();
        w.bytes.extend_from_slice(HEADER);
        w.u8(self.panes.len() as u8);
        w.u8(self.count as u8);
        w.u8(self.active as u8);
        for id in self.pane_order {
            w.u8(id as u8);
        }
        for pane in &self.panes {
            if pane.tab >= pane.tabs.len() || pane.tabs.len() > MAX_TABS {
                return None;
            }
            w.u32(pane.tabs.len() as u32);
            w.u32(pane.tab as u32);
            for tab in &pane.tabs {
                tab.write(&mut w)?;
                if w.bytes.len() > MAX_METADATA {
                    return None;
                }
            }
        }

        // Complete the layout before writing optional page images. An interrupted
        // or unreadable preview cannot make the user's open tabs disappear.
        let visible = std::iter::once(self.active)
            .chain((0..self.count).filter(|&p| p != self.active))
            .map(|p| (p, self.panes[p].tab));
        let background = self.panes.iter().enumerate().flat_map(|(p, pane)| {
            (0..pane.tabs.len())
                .filter(move |&t| p >= self.count || t != pane.tab)
                .map(move |t| (p, t))
        });
        let mut budget = PREVIEW_BUDGET;
        for (p, t) in visible.chain(background) {
            if budget < FRAME_HEADER + MIN_PREVIEW_BYTES {
                break;
            }
            let tab = &self.panes[p].tabs[t];
            if let (Location::Folder(folder), Some(preview)) = (&tab.location, &tab.preview) {
                if let Some(bytes) = preview.encoded(folder, tab.page) {
                    if !(MIN_PREVIEW_BYTES..=MAX_PREVIEW_BYTES).contains(&bytes.len()) {
                        continue;
                    }
                    let frame_len = FRAME_HEADER + bytes.len();
                    if frame_len > budget {
                        break;
                    }
                    w.u8(p as u8);
                    w.u32(t as u32);
                    w.u32(bytes.len() as u32);
                    w.bytes.extend_from_slice(&bytes);
                    budget -= frame_len;
                }
            }
        }
        Some(w.bytes)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes.strip_prefix(HEADER)?);
        let n = r.u8()? as usize;
        let count = r.u8()? as usize;
        let active = r.u8()? as usize;
        let pane_order = [r.u8()? as usize, r.u8()? as usize, r.u8()? as usize];
        if !(1..=3).contains(&n)
            || !(1..=n).contains(&count)
            || active >= count
            || !Self::valid_order(pane_order)
        {
            return None;
        }
        let mut panes = Vec::with_capacity(n);
        for _ in 0..n {
            let len = r.u32()? as usize;
            let tab = r.u32()? as usize;
            if tab >= len || len > MAX_TABS {
                return None;
            }
            let mut tabs = Vec::new();
            for _ in 0..len {
                tabs.push(TabSession::read(&mut r)?);
            }
            panes.push(PaneSession { tab, tabs });
        }
        let mut budget = PREVIEW_BUDGET;
        while budget >= FRAME_HEADER + MIN_PREVIEW_BYTES && !r.is_empty() {
            let (Some(p), Some(t), Some(len)) = (r.u8(), r.u32(), r.u32()) else {
                break;
            };
            let len = len as usize;
            if len > budget - FRAME_HEADER {
                break;
            }
            budget -= FRAME_HEADER + len;
            let Some(data) = r.bytes(len) else {
                break;
            };
            if !(MIN_PREVIEW_BYTES..=MAX_PREVIEW_BYTES).contains(&len) {
                continue;
            }
            let Some(tab) = panes
                .get_mut(p as usize)
                .and_then(|p| p.tabs.get_mut(t as usize))
            else {
                continue;
            };
            if matches!(tab.location, Location::Folder(_)) {
                tab.preview = Some(StoredPreview::Packed(Arc::from(data)));
            }
        }
        Some(Self {
            count,
            active,
            pane_order,
            panes,
        })
    }

    pub fn load_from(path: &Path) -> io::Result<Option<Self>> {
        let file = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let limit = MAX_METADATA + PREVIEW_BUDGET;
        let len = file.metadata()?.len();
        if len > limit as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Locus 会话文件过大",
            ));
        }
        let mut bytes = Vec::with_capacity(len as usize);
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() <= limit {
            if let Some(session) = Self::decode(&bytes) {
                return Ok(Some(session));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Locus 会话文件无法读取",
        ))
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let bytes = self.encode().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Locus 会话数据无效或过大")
        })?;
        publish(path, &bytes)
    }
}

fn publish(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Two detached windows or processes can close at once. Each writes its
    // own file; a rename publishes one complete snapshot to the next launch.
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let next = SERIAL.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), next));
        match File::create_new(&temp) {
            Ok(f) => break (temp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Latest-wins background writer. Encoding happens on the UI thread; the
/// disk round trip never blocks it, so a force-killed process still leaves
/// a recent session file behind.
#[derive(Default)]
pub(crate) struct Saver {
    state: Arc<Mutex<SaveState>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct SaveState {
    job: Option<(PathBuf, Vec<u8>)>,
    running: bool,
}

impl Saver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn submit(&mut self, path: PathBuf, bytes: Vec<u8>) {
        let mut state = self.state.lock().unwrap();
        state.job = Some((path, bytes));
        if state.running {
            return;
        }
        state.running = true;
        let shared = Arc::clone(&self.state);
        match std::thread::Builder::new()
            .name("Locus session save".into())
            .spawn(move || loop {
                let job = {
                    let mut state = shared.lock().unwrap();
                    match state.job.take() {
                        Some(job) => job,
                        None => {
                            state.running = false;
                            return;
                        }
                    }
                };
                let _ = publish(&job.0, &job.1);
            }) {
            Ok(handle) => self.handle = Some(handle),
            Err(_) => {
                // No thread available: write inline rather than lose the save.
                state.running = false;
                if let Some((path, bytes)) = state.job.take() {
                    drop(state);
                    let _ = publish(&path, &bytes);
                }
            }
        }
    }

    /// Let in-flight writes finish before the final synchronous close save.
    pub fn drain(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let idle = {
                let state = self.state.lock().unwrap();
                state.job.is_none() && !state.running
            };
            if idle || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.handle = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn tab(location: Location) -> TabSession {
        TabSession {
            location,
            page: 0,
            top: 0,
            key: SortKey::Modified,
            desc: true,
            selection: Vec::new(),
            pending_reveal: None,
            preview: None,
        }
    }

    fn fixture() -> Session {
        let mut path: OsString = r"\\offline\设计\".into();
        path.push(OsString::from_wide(&[0xd800]));
        let folder = PathBuf::from(path);
        let mut opened = tab(Location::Folder(folder.clone()));
        opened.page = 5;
        opened.top = 13;
        opened.key = SortKey::Size;
        opened.desc = false;
        opened.selection.push(folder.join("选中项"));
        opened.pending_reveal = Some(folder.join("尚未选中"));
        Session {
            count: 2,
            active: 1,
            pane_order: [1, 2, 0],
            panes: vec![
                PaneSession {
                    tab: 1,
                    tabs: vec![tab(Location::Search("a\tb\nc".into())), opened],
                },
                PaneSession {
                    tab: 0,
                    tabs: vec![tab(Location::LocalSearch {
                        directory: folder.clone(),
                        query: "*.pdf".into(),
                    })],
                },
                PaneSession {
                    tab: 0,
                    tabs: vec![tab(Location::Archive {
                        file: folder.join("docs.zip"),
                        directory: "inner".into(),
                    })],
                },
            ],
        }
    }

    #[test]
    fn session_round_trip_preserves_order_hidden_panes_paths_and_view_state() {
        let original = fixture();
        let restored = Session::decode(&original.encode().unwrap()).unwrap();
        assert_eq!(
            (restored.count, restored.active, restored.pane_order),
            (2, 1, [1, 2, 0])
        );
        assert_eq!(restored.panes.len(), 3);
        for (actual, expected) in restored.panes.iter().zip(&original.panes) {
            assert_eq!(
                (actual.tab, actual.tabs.len()),
                (expected.tab, expected.tabs.len())
            );
            for (a, e) in actual.tabs.iter().zip(&expected.tabs) {
                assert_eq!(a.location, e.location);
                assert_eq!(
                    (a.page, a.top, a.key, a.desc),
                    (e.page, e.top, e.key, e.desc)
                );
                assert_eq!(a.selection, e.selection);
                assert_eq!(a.pending_reveal, e.pending_reveal);
            }
        }
    }

    #[test]
    fn invalid_layout_is_rejected_but_truncated_preview_preserves_tabs() {
        let mut session = fixture();
        session.pane_order = [2, 0, 2];
        assert!(session.encode().is_none());
        session.pane_order = [0, 1, 2];
        let metadata = session.encode().unwrap();
        assert!(Session::decode(&metadata[..metadata.len() - 1]).is_none());
        let mut bad_order = metadata.clone();
        bad_order[HEADER.len() + 3] = 1;
        assert!(Session::decode(&bad_order).is_none());
        let opened = &mut session.panes[0].tabs[1];
        opened.page = 0;
        opened.preview = Some(StoredPreview::Loaded(Preview {
            entries: Arc::new(vec![]),
            total: 0,
            page_size: 100,
            show_hidden: true,
            recency: None,
        }));
        let mut bytes = session.encode().unwrap();
        let restored = Session::decode(&bytes).unwrap();
        let page = &restored.panes[0].tabs[1];
        let folder = page.location.directory().unwrap();
        assert!(matches!(page.preview, Some(StoredPreview::Packed(_))));
        assert_eq!(
            page.preview
                .as_ref()
                .unwrap()
                .resolve(folder, 0)
                .unwrap()
                .page_size,
            100
        );
        assert_eq!(restored.encode().unwrap(), bytes);
        let clipped = Session::decode(&bytes[..bytes.len() - 1]).unwrap();
        assert!(clipped.panes[0].tabs[1].preview.is_none());
        assert_eq!(
            clipped.panes[0].tabs[1].location,
            session.panes[0].tabs[1].location
        );
        // Keep the complete frame but damage its declared page size.
        let start = bytes.len() - MIN_PREVIEW_BYTES;
        bytes[start..start + 4].fill(0);
        let corrupted = Session::decode(&bytes).unwrap();
        let cached = corrupted.panes[0].tabs[1].preview.as_ref().unwrap();
        assert!(cached.resolve(folder, 0).is_none());
    }

    #[test]
    fn background_saver_publishes_the_latest_snapshot_and_drains() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("locus-saver-{}-{stamp}", std::process::id()));
        let path = dir.join("session.bin");
        let mut saver = Saver::new();
        let first = fixture();
        let mut next = fixture();
        next.count = 1;
        next.active = 0;
        for _ in 0..8 {
            saver.submit(path.clone(), first.encode().unwrap());
            saver.submit(path.clone(), next.encode().unwrap());
        }
        saver.drain();
        let restored = Session::load_from(&path).unwrap().unwrap();
        assert_eq!((restored.count, restored.active), (1, 0));
        // A drained saver accepts new work instead of staying idle forever.
        saver.submit(path.clone(), first.encode().unwrap());
        saver.drain();
        assert_eq!(Session::load_from(&path).unwrap().unwrap().count, 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn independent_writers_replace_the_full_file_and_keep_the_prior_valid_session_on_error() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("locus-session-{}-{stamp}", std::process::id()));
        let path = dir.join("session.bin");
        assert!(Session::load_from(&path).unwrap().is_none());
        let original = fixture();
        original.save_to(&path).unwrap();
        let mut next = fixture();
        next.count = 1;
        next.active = 0;
        std::thread::scope(|s| {
            s.spawn(|| original.save_to(&path).unwrap());
            s.spawn(|| next.save_to(&path).unwrap());
        });
        let restored = Session::load_from(&path).unwrap().unwrap();
        assert!(matches!((restored.count, restored.active), (1, 0) | (2, 1)));
        next.save_to(&path).unwrap();
        next.panes[0].tab = 99;
        assert!(next.save_to(&path).is_err());
        let restored = Session::load_from(&path).unwrap().unwrap();
        assert_eq!(
            (restored.count, restored.active, restored.panes[0].tab),
            (1, 0, 1)
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
