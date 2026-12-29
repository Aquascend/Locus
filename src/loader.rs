use crate::{
    everything,
    model::{self, Entry, Location, RecencyScale, SortKey},
    settings::Settings,
};
#[path = "coverage.rs"]
mod coverage;
use coverage::ScopeIndex;
use std::{
    collections::VecDeque,
    io,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    Storage::FileSystem::*,
    System::{Threading::WaitForSingleObject, IO::CancelSynchronousIo},
    UI::WindowsAndMessaging::PostMessageW,
};

pub const READY: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 1;
pub const INDEXING: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 5;

struct Notification(HANDLE);
// Waiting on the notification is thread safe; Arc closes it after the last wait.
unsafe impl Send for Notification {}
unsafe impl Sync for Notification {}
#[derive(Clone)]
pub struct Watch(Arc<Notification>);
impl Watch {
    fn new(path: &Path) -> Option<Self> {
        let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            FindFirstChangeNotificationW(
                path.as_ptr(),
                0,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_ATTRIBUTES,
            )
        };
        (handle != INVALID_HANDLE_VALUE).then(|| Self(Arc::new(Notification(handle))))
    }
    pub fn changed(&self) -> bool {
        // The next scan installs a fresh watch before enumeration.
        unsafe { WaitForSingleObject(self.0 .0, 0) != WAIT_TIMEOUT }
    }
}
impl Drop for Notification {
    fn drop(&mut self) {
        unsafe {
            FindCloseChangeNotification(self.0);
        }
    }
}

pub struct Listing {
    pub recency: Option<RecencyScale>,
    pub archive: Option<PathBuf>,
    pub entries: Vec<Entry>,
    pub total: usize,
    pub page: usize,
    pub sort: (SortKey, bool),
    pub watch: Option<Watch>,
    pub redirected_to: Option<PathBuf>,
}
pub struct Reply {
    pub generation: u64,
    pub result: Result<Listing, String>,
}
struct Request {
    detail_fields: everything::DetailFields,
    relative_recency: bool,
    generation: u64,
    location: Location,
    key: SortKey,
    descending: bool,
    page: usize,
    per_page: usize,
    reveal: Option<PathBuf>,
    include_subfolders: bool,
    show_hidden: bool,
    force: bool,
}
pub struct Loader {
    folders: WorkQueue,
    searches: WorkQueue,
    pub rx: mpsc::Receiver<Reply>,
    shared: Arc<Shared>,
}

struct Shared {
    hwnd: isize,
    pane: usize,
    generation: AtomicU64,
    replies: mpsc::Sender<Reply>,
    cache: FolderCache,
}

struct Reader {
    busy: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

struct WorkQueue {
    tx: mpsc::Sender<Option<Request>>,
    rx: Arc<Mutex<mpsc::Receiver<Option<Request>>>>,
    workers: [OnceLock<Reader>; 2],
}

impl WorkQueue {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            workers: Default::default(),
        }
    }

    fn load(&self, request: Request, shared: &Arc<Shared>, allow_spare: bool) {
        let reader = self.workers[0].get_or_init(|| self.spawn(shared));
        if allow_spare && reader.busy.load(Ordering::Acquire) {
            // A network or removable driver may take time to acknowledge a
            // cancellation. A second reader can still open the next folder.
            self.workers[1].get_or_init(|| self.spawn(shared));
        }
        let _ = self.tx.send(Some(request));
    }

    fn release_scope(&self) {
        if self.workers[0].get().is_some() {
            let _ = self.tx.send(None);
        }
    }

    fn cancel_io(&self) {
        for reader in self.workers.iter().filter_map(OnceLock::get) {
            if reader.busy.load(Ordering::Acquire) {
                unsafe { CancelSynchronousIo(reader.thread.as_raw_handle()) };
            }
        }
    }

    fn spawn(&self, shared: &Arc<Shared>) -> Reader {
        let queue = self.rx.clone();
        let shared = shared.clone();
        let busy = Arc::new(AtomicBool::new(false));
        let running = busy.clone();
        let thread = thread::spawn(move || {
            let mut scope = ScopeIndex::default();
            let mut expires: Option<Instant> = None;
            loop {
                let work = {
                    let rx = queue.lock().unwrap();
                    let first = if let Some(deadline) = expires {
                        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                            Ok(work) => work,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                scope = ScopeIndex::default();
                                expires = None;
                                continue;
                            }
                        }
                    } else {
                        let Ok(work) = rx.recv() else { return };
                        work
                    };
                    rx.try_iter().last().unwrap_or(first)
                };
                let Some(request) = work else {
                    // Returning from a result's containing folder can reuse its
                    // completed private index. Stop a cold scan immediately.
                    if scope.is_warm() {
                        expires.get_or_insert_with(|| Instant::now() + Duration::from_secs(30));
                    } else {
                        scope = ScopeIndex::default();
                        expires = None;
                    }
                    continue;
                };
                expires = None;
                running.store(true, Ordering::Release);
                let obsolete = || shared.generation.load(Ordering::Acquire) != request.generation;
                if obsolete() {
                    running.store(false, Ordering::Release);
                    continue;
                }
                let progress = || unsafe {
                    PostMessageW(
                        shared.hwnd as _,
                        INDEXING,
                        shared.pane,
                        request.generation as isize,
                    );
                };
                let result = request.fetch(&obsolete, &shared.cache, &mut scope, &progress);
                running.store(false, Ordering::Release);
                if !obsolete() {
                    if shared
                        .replies
                        .send(Reply {
                            generation: request.generation,
                            result,
                        })
                        .is_err()
                    {
                        return;
                    }
                    unsafe {
                        PostMessageW(shared.hwnd as _, READY, shared.pane, 0);
                    }
                }
            }
        });
        Reader { busy, thread }
    }
}

fn local_page(
    entries: &[Entry],
    page: usize,
    per_page: usize,
    reveal: Option<&Path>,
) -> (Vec<Entry>, usize, usize) {
    let total = entries.len();
    let page = reveal
        .and_then(|path| entries.iter().position(|entry| entry.path == path))
        .map_or(page, |index| index / per_page)
        .min(total.saturating_sub(1) / per_page);
    let start = page * per_page;
    let rows = entries[start..start.saturating_add(per_page).min(total)].to_vec();
    (rows, total, page)
}

struct LocalSnapshot {
    recency: Option<RecencyScale>,
    show_hidden: bool,
    directory: PathBuf,
    archive: Option<PathBuf>,
    sort: (SortKey, bool),
    rows: Vec<Entry>,
    watch: Option<Watch>,
}

#[derive(Default)]
struct FolderCache {
    recent: Mutex<VecDeque<LocalSnapshot>>,
}

impl FolderCache {
    fn take(&self, path: &Path, request: &Request) -> Option<LocalSnapshot> {
        let mut recent = self.recent.lock().unwrap();
        let index = recent.iter().position(|s| s.directory == path)?;
        let snapshot = recent.remove(index)?;
        drop(recent);
        (!request.force
            && snapshot.show_hidden == request.show_hidden
            && snapshot.watch.as_ref().is_some_and(|w| !w.changed()))
        .then_some(snapshot)
    }

    fn put(&self, snapshot: LocalSnapshot) {
        if snapshot.watch.is_none() {
            return;
        }
        // Retain the current directory even if it alone exceeds the budget, so
        // large-folder paging stays cheap. Older directories share the remainder.
        let mut recent = self.recent.lock().unwrap();
        let replaced = recent
            .iter()
            .position(|s| s.directory == snapshot.directory)
            .and_then(|i| recent.remove(i));
        recent.push_front(snapshot);
        let mut rows = 0;
        let keep = recent
            .iter()
            .take(4)
            .take_while(|s| {
                rows += s.rows.len();
                rows <= 16_384
            })
            .count()
            .max(1);
        let evicted = recent.split_off(keep);
        drop(recent);
        drop((evicted, replaced));
    }
}

impl Request {
    fn fetch(
        &self,
        obsolete: &impl Fn() -> bool,
        cache: &FolderCache,
        private: &mut ScopeIndex,
        progress: &impl Fn(),
    ) -> Result<Listing, String> {
        let sort = (self.key, self.descending);
        let mut redirected_to = None;
        let indexed = match &self.location {
            Location::Folder(path) => return self.folder_page(path, obsolete, cache),
            Location::Archive { file, directory } => {
                return self.archive_page(file, directory, None, obsolete, cache)
            }
            Location::LocalSearch { directory, query } => {
                if let Some(file) = crate::archive::container(directory) {
                    return self.archive_page(file, directory, Some(query), obsolete, cache);
                }
                match private.search(self, directory, query, obsolete, progress) {
                    Err(message) if !obsolete() => {
                        // The index API reports formatted errors. Only retry when the
                        // folder itself proves it is a protected compatibility link.
                        let target = std::fs::read_dir(directory)
                            .err()
                            .and_then(|err| model::protected_directory_target(directory, &err));
                        let Some(target) = target else {
                            return Err(message);
                        };
                        let result = private.search(self, &target, query, obsolete, progress);
                        redirected_to = Some(target);
                        result
                    }
                    result => result,
                }
            }
            Location::Search(query) => {
                *private = ScopeIndex::default();
                everything::search(
                    query, self.page, self.per_page, self.detail_fields.sorted(sort), obsolete,
                )
            }
        }?;
        Ok(Listing {
            recency: None,
            archive: None,
            entries: indexed.rows.into_iter().map(model::search_entry).collect(),
            total: indexed.total,
            page: indexed.page,
            sort: indexed.sort,
            watch: None,
            redirected_to,
        })
    }

    fn archive_page(
        &self,
        file: &Path,
        directory: &Path,
        query: Option<&str>,
        obsolete: &impl Fn() -> bool,
        cache: &FolderCache,
    ) -> Result<Listing, String> {
        if query.is_none() {
            if let Some(snapshot) = cache.take(directory, self) {
                return self.snapshot_page(snapshot, directory, None, obsolete, cache);
            }
        }
        let watch = if query.is_none() {
            file.parent().and_then(Watch::new)
        } else {
            None
        };
        let mut rows = if let Some(query) = query {
            crate::archive::search(file, directory, query, self.include_subfolders, self.force)?
        } else {
            crate::archive::listing(file, directory, self.force)?
        };
        if obsolete() {
            return Err(String::new());
        }
        if !self.show_hidden {
            rows.retain(|entry| !model::is_hidden(entry));
        }
        model::sort(&mut rows, self.key, self.descending);
        let snapshot = LocalSnapshot {
            recency: None,
            show_hidden: self.show_hidden,
            archive: Some(file.into()),
            directory: directory.into(),
            sort: (self.key, self.descending),
            rows,
            watch,
        };
        self.snapshot_page(snapshot, directory, None, obsolete, cache)
    }
    fn folder_page(
        &self,
        path: &Path,
        obsolete: &impl Fn() -> bool,
        cache: &FolderCache,
    ) -> Result<Listing, String> {
        let sort = (self.key, self.descending);
        let mut redirected_to = None;
        let snapshot = match cache.take(path, self) {
            Some(snapshot) => snapshot,
            None => {
                let read = |dir: &Path| -> io::Result<LocalSnapshot> {
                    if obsolete() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    let watch = Watch::new(dir);
                    let mut rows = model::list_folder(dir, obsolete)?;
                    if obsolete() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if !self.show_hidden {
                        rows.retain(|entry| !model::is_hidden(entry));
                    }
                    model::sort(&mut rows, self.key, self.descending);
                    Ok(LocalSnapshot {
                        recency: None,
                        show_hidden: self.show_hidden,
                        directory: dir.into(),
                        archive: None,
                        sort,
                        rows,
                        watch,
                    })
                };
                match read(path) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        if obsolete() {
                            return Err(String::new());
                        }
                        let Some(target) = model::protected_directory_target(path, &error) else {
                            if let Some(file) = crate::archive::container(path) {
                                return self.archive_page(file, path, None, obsolete, cache);
                            }
                            return Err(model::folder_error(path, error));
                        };
                        let snapshot = match cache.take(&target, self) {
                            Some(snapshot) => snapshot,
                            None => read(&target).map_err(|e| model::folder_error(&target, e))?,
                        };
                        redirected_to = Some(target);
                        snapshot
                    }
                }
            }
        };
        self.snapshot_page(snapshot, path, redirected_to, obsolete, cache)
    }
    fn snapshot_page(
        &self,
        mut snapshot: LocalSnapshot,
        path: &Path,
        redirected_to: Option<PathBuf>,
        obsolete: &impl Fn() -> bool,
        cache: &FolderCache,
    ) -> Result<Listing, String> {
        let sort = (self.key, self.descending);
        if snapshot.sort != sort {
            model::sort(&mut snapshot.rows, self.key, self.descending);
            snapshot.sort = sort;
        }
        let rebased = redirected_to.as_ref().and_then(|target| {
            self.reveal
                .as_deref()?
                .strip_prefix(path)
                .ok()
                .map(|suffix| target.join(suffix))
        });
        let recency = if self.relative_recency && !self.location.is_search() {
            Some(*snapshot.recency.get_or_insert_with(|| {
                RecencyScale::from_sorted_rows(&snapshot.rows, self.key, self.descending)
            }))
        } else {
            None
        };
        let (entries, total, page) = local_page(
            &snapshot.rows,
            self.page,
            self.per_page,
            rebased.as_deref().or(self.reveal.as_deref()),
        );
        let watch = snapshot.watch.clone();
        let archive = snapshot.archive.clone();
        if !obsolete() {
            cache.put(snapshot);
        }
        Ok(Listing {
            recency,
            archive,
            entries,
            total,
            page,
            sort,
            watch,
            redirected_to,
        })
    }
}

impl Loader {
    pub fn new(hwnd: isize, pane: usize) -> Self {
        let (replies, rx) = mpsc::channel();
        Self {
            folders: WorkQueue::new(),
            searches: WorkQueue::new(),
            rx,
            shared: Arc::new(Shared {
                hwnd,
                pane,
                generation: AtomicU64::new(0),
                replies,
                cache: FolderCache::default(),
            }),
        }
    }
    fn advance(&self) -> u64 {
        let generation = self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.folders.cancel_io();
        self.searches.cancel_io();
        generation
    }
    pub fn cancel(&self) -> u64 {
        let generation = self.advance();
        self.searches.release_scope();
        generation
    }
    pub fn load(
        &self,
        location: Location,
        key: SortKey,
        descending: bool,
        page: usize,
        per_page: usize,
        reveal: Option<PathBuf>,
        settings: &Settings,
        force: bool,
    ) -> u64 {
        let generation = self.advance();
        let folder = !location.is_search();
        let queue = match location {
            Location::Folder(_) | Location::Archive { .. } => {
                self.searches.release_scope();
                &self.folders
            }
            Location::LocalSearch { .. } | Location::Search(_) => &self.searches,
        };
        queue.load(
            Request {
                generation,
                location,
                key,
                descending,
                page,
                per_page: per_page.clamp(1, 500),
                reveal,
                include_subfolders: settings.search_subfolders,
                show_hidden: settings.show_hidden_files,
                detail_fields: everything::DetailFields::new(
                    settings.show_created, settings.show_accessed, settings.show_attributes,
                ),
                relative_recency: settings.relative_recency && settings.highlight_recent_rows,
                force,
            },
            &self.shared,
            folder,
        );
        generation
    }
}
impl Drop for Loader {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_are_lazy_and_a_superseded_folder_can_use_a_spare_reader() {
        use std::time::{Duration, Instant};
        let loader = Loader::new(0, 0);
        let directory = std::env::current_dir().unwrap();
        let folder = Location::Folder(directory.clone());
        let load = |location| {
            loader.load(location, SortKey::Name, false, 0, 10, None, &Settings::default(), false)
        };
        assert!(loader.folders.workers[0].get().is_none());
        let guard = loader.shared.cache.recent.lock().unwrap();
        let first = load(folder.clone());
        let deadline = Instant::now() + Duration::from_secs(3);
        while !loader.folders.workers[0]
            .get()
            .unwrap()
            .busy
            .load(Ordering::Acquire)
        {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(loader.folders.workers[1].get().is_none());
        let latest = load(folder);
        assert!(loader.folders.workers[1].get().is_some());
        drop(guard);
        let reply = loader.rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(reply.generation, latest);
        assert_ne!(reply.generation, first);
        assert!(reply.result.is_ok());
        assert!(loader.searches.workers[0].get().is_none());
        load(Location::LocalSearch {
            directory,
            query: "ext:rs".into(),
        });
        let global = load(Location::Search("ext:rs".into()));
        assert!(loader.searches.workers[0].get().is_some());
        assert!(loader.searches.workers[1].get().is_none());
        assert!(loader.cancel() > global);
    }
    #[test]
    fn page_clamps_after_directory_changes_and_reveals_items_off_the_first_page() {
        let rows: Vec<_> = (0..7)
            .map(|n| Entry {
                details: Default::default(),
                path: format!(r"C:\Example\{n}").into(),
                name: n.to_string(),
                directory: false,
                kind: "文件".into(),
                size: None,
                modified: None,
            })
            .collect();
        let (entries, total, page) = local_page(&rows, 1, 3, None);
        assert_eq!((total, page, entries.len()), (7, 1, 3));
        assert_eq!(entries[0].name, "3");
        let (entries, _, page) = local_page(&rows, 99, 3, None);
        assert_eq!((page, entries[0].name.as_str()), (2, "6"));
        let (_, _, page) = local_page(&rows, 0, 3, Some(Path::new(r"C:\Example\4")));
        assert_eq!(page, 1);
        let (entries, total, page) = local_page(&[], usize::MAX, 2, None);
        assert_eq!((entries.len(), total, page), (0, 0, 0));
    }

    #[test]
    fn folder_pages_and_sort_order_reuse_unchanged_rows() {
        use std::{
            fs,
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };
        struct Folder(PathBuf);
        impl Drop for Folder {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = std::env::temp_dir().join(format!(
            "locus-folder-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let _cleanup = Folder(root.clone());
        let mut request = Request {
            detail_fields: Default::default(),
            relative_recency: true,
            generation: 1,
            location: Location::Folder(root.clone()),
            key: SortKey::Name,
            descending: false,
            page: 0,
            per_page: 1,
            reveal: None,
            include_subfolders: true,
            show_hidden: true,
            force: false,
        };
        // Synthetic rows keep the watched folder quiet until the invalidation check.
        let rows = [("subdir", true, 3), ("a.txt", false, 1), ("b.txt", false, 2)]
            .map(|(name, directory, seconds)| {
                model::entry(root.join(name), directory, None, Some(UNIX_EPOCH + Duration::from_secs(seconds)))
            })
            .into();
        let cache = FolderCache::default();
        cache.put(LocalSnapshot {
            recency: None,
            show_hidden: request.show_hidden,
            archive: None,
            directory: root.clone(),
            sort: (SortKey::Name, false),
            rows,
            watch: Watch::new(&root),
        });
        request.page = 2;
        let second = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(second.entries[0].path, root.join("b.txt"));
        let scale = second.recency.unwrap();
        let middle = scale.strength(&second.entries[0]);
        assert!(middle > 0 && middle < 5);
        request.page = 0;
        let folder = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(folder.recency, Some(scale));
        assert!(folder.entries[0].directory);
        assert_eq!(scale.strength(&folder.entries[0]), 5);
        request.page = 1;
        let first = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(first.recency, Some(scale));
        assert_eq!(scale.strength(&first.entries[0]), 0);
        // A visit to a different folder should not evict an unchanged back target.
        let other = std::env::current_dir().unwrap().join("res");
        request.folder_page(&other, &|| false, &cache).unwrap();
        request.page = 1;
        request.descending = true;
        let reversed = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(reversed.entries[0].name, "b.txt");
        assert_eq!(reversed.recency, Some(scale));
        request.relative_recency = false;
        assert!(request.folder_page(&root, &|| false, &cache).unwrap().recency.is_none());
        request.relative_recency = true;

        request.force = true;
        let fresh = request.folder_page(&root, &|| false, &cache).unwrap();
        assert!(
            fresh.entries.is_empty(),
            "F5 must ignore unsignaled cached rows"
        );
        request.force = false;
        fs::write(root.join("c.txt"), "new file").unwrap();
        let changed = fresh.watch.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !changed.changed() {
            assert!(Instant::now() < deadline, "expected a change notification");
            thread::sleep(Duration::from_millis(5));
        }
        request.page = 1;
        let updated = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(
            (updated.total, updated.entries[0].name.as_str()),
            (1, "c.txt")
        );
        request.page = updated.page;
        request.force = true;
        assert!(request.folder_page(&root, &|| true, &cache).is_err());
        let absent = root.join("missing");
        assert!(request.folder_page(&absent, &|| false, &cache).is_err());
    }

    #[test]
    fn hiding_hidden_and_system_items_filters_pages_and_recency() {
        use std::{fs, os::windows::ffi::OsStrExt, time::{SystemTime, UNIX_EPOCH}};
        let root = std::env::temp_dir().join(format!(
            "locus-hidden-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let _cleanup = {
            struct Folder(std::path::PathBuf);
            impl Drop for Folder {
                fn drop(&mut self) {
                    let _ = fs::remove_dir_all(&self.0);
                }
            }
            Folder(root.clone())
        };
        fs::write(root.join("visible.txt"), b"a").unwrap();
        let hidden = root.join("secret.txt");
        fs::write(&hidden, b"b").unwrap();
        let wide: Vec<u16> = hidden.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            assert_ne!(
                SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_ARCHIVE),
                0
            );
        }
        let mut request = Request {
            detail_fields: Default::default(),
            relative_recency: false,
            generation: 1,
            location: Location::Folder(root.clone()),
            key: SortKey::Name,
            descending: false,
            page: 0,
            per_page: 50,
            reveal: None,
            include_subfolders: true,
            show_hidden: false,
            force: false,
        };
        let cache = FolderCache::default();
        let filtered = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.entries[0].name, "visible.txt");
        request.show_hidden = true;
        let all = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(all.total, 2);
        request.show_hidden = false;
        let filtered = request.folder_page(&root, &|| false, &cache).unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.entries[0].name, "visible.txt");
    }
}
