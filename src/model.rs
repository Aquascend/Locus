mod recency;
pub(crate) use recency::RecencyScale;

pub mod details;
pub use details::FileDetails;
use chrono::{DateTime, Local};
use std::cmp::Ordering;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Folder(PathBuf),
    Archive { file: PathBuf, directory: PathBuf },
    LocalSearch { directory: PathBuf, query: String },
    Search(String),
}

impl Location {
    pub fn directory(&self) -> Option<&Path> {
        match self {
            Self::Folder(path)
            | Self::Archive {
                directory: path, ..
            }
            | Self::LocalSearch {
                directory: path, ..
            } => Some(path),
            Self::Search(_) => None,
        }
    }
    pub fn is_search(&self) -> bool {
        matches!(self, Self::LocalSearch { .. } | Self::Search(_))
    }
    pub fn at_path(&self, path: PathBuf) -> Self {
        if let Self::Archive { file, .. } = self {
            if path.starts_with(file) {
                return Self::Archive {
                    file: file.clone(),
                    directory: path,
                };
            }
        }
        Self::Folder(path)
    }
}

#[derive(Clone, Debug)]
struct Visit {
    location: Location,
    // Only a deeper breadcrumb needs separate storage.
    descendant: Option<PathBuf>,
}

impl Visit {
    fn remember(&mut self, path: Option<&Path>) {
        if let (Some(directory), Some(path)) = (self.location.directory(), path) {
            if path != directory && path.starts_with(directory) {
                self.descendant = Some(path.to_owned());
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Tab {
    history: Vec<Visit>,
    current: usize,
}

impl Tab {
    pub(crate) fn visits(
        &self,
    ) -> (
        usize,
        impl ExactSizeIterator<Item = (&Location, Option<&Path>)>,
    ) {
        (
            self.current,
            self.history
                .iter()
                .map(|visit| (&visit.location, visit.descendant.as_deref())),
        )
    }

    pub(crate) fn from_visits(
        visits: Vec<(Location, Option<PathBuf>)>,
        current: usize,
    ) -> Option<Self> {
        if current >= visits.len() {
            return None;
        }
        let history = visits
            .into_iter()
            .map(|(location, trail)| {
                let mut visit = Visit {
                    location,
                    descendant: None,
                };
                visit.remember(trail.as_deref());
                visit
            })
            .collect();
        Some(Self { history, current })
    }
    pub fn new(location: Location) -> Self {
        Self {
            history: vec![Visit {
                location,
                descendant: None,
            }],
            current: 0,
        }
    }

    pub fn location(&self) -> &Location {
        &self.history[self.current].location
    }

    pub fn trail(&self) -> Option<&Path> {
        let visit = &self.history[self.current];
        visit
            .descendant
            .as_deref()
            .or_else(|| visit.location.directory())
    }

    pub fn navigate(&mut self, location: Location) {
        if self.location() != &location {
            let mut visit = Visit {
                location,
                descendant: None,
            };
            visit.remember(self.trail());
            self.history.truncate(self.current + 1);
            self.history.push(visit);
            self.current += 1;
        }
    }

    /// Replace the compatibility junction in this visit with the directory that
    /// was actually opened. Keep the search, forward history and gray trail.
    pub fn redirect_directory(&mut self, target: PathBuf) {
        let visit = &mut self.history[self.current];
        let directory = match &mut visit.location {
            Location::Folder(path)
            | Location::LocalSearch {
                directory: path, ..
            } => path,
            Location::Search(_) | Location::Archive { .. } => return,
        };
        visit.descendant = visit.descendant.as_ref().and_then(|old| {
            old.strip_prefix(&*directory)
                .ok()
                .map(|suffix| target.join(suffix))
        });
        *directory = target;
    }

    pub fn recognize_archive(&mut self, file: &Path) {
        let visit = &mut self.history[self.current];
        if let Location::Folder(directory) = &visit.location {
            visit.location = Location::Archive {
                file: file.into(),
                directory: directory.clone(),
            };
        }
    }
    pub fn previous(&self) -> Option<&Location> {
        self.current
            .checked_sub(1)
            .map(|i| &self.history[i].location)
    }

    pub fn next(&self) -> Option<&Location> {
        self.history
            .get(self.current + 1)
            .map(|visit| &visit.location)
    }

    pub fn back(&mut self) -> bool {
        if self.previous().is_none() {
            return false;
        }
        let trail = self.trail().map(Path::to_owned);
        self.current -= 1;
        self.history[self.current].remember(trail.as_deref());
        true
    }

    pub fn forward(&mut self) -> bool {
        if self.next().is_none() {
            return false;
        }
        let trail = self.trail().map(Path::to_owned);
        self.current += 1;
        self.history[self.current].remember(trail.as_deref());
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub kind: String,
    pub details: FileDetails,
}

impl Entry {
    pub fn extension(&self) -> &str {
        if self.directory {
            return "";
        }
        Path::new(&self.name)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
    }
}

/// Hidden and protected operating-system items share the same opt-out toggle.
pub fn is_hidden(entry: &Entry) -> bool {
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    entry
        .details
        .attributes
        .is_some_and(|attributes| attributes & (HIDDEN | SYSTEM) != 0)
}

fn directory_attribute(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Directory junctions and directory symlinks retain this attribute.
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_dir()
    }
}

pub(crate) fn entry(
    path: PathBuf,
    directory: bool,
    size: Option<u64>,
    modified: Option<SystemTime>,
) -> Entry {
    let name = path
        .file_name()
        .unwrap_or_else(|| path.as_os_str())
        .to_string_lossy()
        .into_owned();
    let kind = if directory {
        "文件夹".into()
    } else {
        match path.extension().and_then(|ext| ext.to_str()) {
            None | Some("") => "文件".into(),
            Some(ext) if ext.eq_ignore_ascii_case("lnk") => "快捷方式".into(),
            Some(ext) if ext.eq_ignore_ascii_case("url") => "互联网快捷方式".into(),
            Some(ext) if ext.eq_ignore_ascii_case("exe") => "应用程序".into(),
            Some(ext) => format!("{} 文件", ext.to_uppercase()),
        }
    };
    Entry {
        path,
        name,
        directory,
        size: if directory { None } else { size },
        modified,
        kind,
        details: FileDetails::default(),
    }
}

pub fn list_folder(path: &Path, obsolete: &impl Fn() -> bool) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(path)? {
        if obsolete() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let item = item?;
        // On Windows DirEntry already carries the attributes from enumeration.
        let metadata = item.metadata().ok();
        let mut row = entry(
            item.path(),
            metadata.as_ref().is_some_and(directory_attribute),
            metadata.as_ref().map(Metadata::len),
            metadata.as_ref().and_then(|m| m.modified().ok()),
        );
        if let Some(meta) = metadata {
            use std::os::windows::fs::MetadataExt;
            row.details = FileDetails {
                created: details::file_ticks(meta.creation_time()),
                accessed: details::file_ticks(meta.last_access_time()),
                attributes: Some(meta.file_attributes()),
            };
        }
        entries.push(row);
    }
    Ok(entries)
}

pub fn folder_error(path: &Path, error: io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => format!("当前账户无权读取此文件夹\n{}", path.display()),
        io::ErrorKind::NotFound => format!("找不到此文件夹\n{}", path.display()),
        _ => format!("无法读取 {}（{}）", path.display(), error),
    }
}

/// Windows marks its backward-compatibility junctions hidden and system, and
/// denies directory enumeration on the link. Only inspect reparse tags after
/// access was denied. The resolved directory is opened with normal user rights.
pub fn protected_directory_target(path: &Path, cause: &io::Error) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            FindClose, FindFirstFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, WIN32_FIND_DATAW,
        },
        System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT,
    };
    if cause.kind() != io::ErrorKind::PermissionDenied {
        return None;
    }
    const ATTRIBUTES: u32 = FILE_ATTRIBUTE_DIRECTORY
        | FILE_ATTRIBUTE_HIDDEN
        | FILE_ATTRIBUTE_SYSTEM
        | FILE_ATTRIBUTE_REPARSE_POINT;
    for part in path.ancestors().filter(|p| p.file_name().is_some()) {
        let name: Vec<u16> = part.as_os_str().encode_wide().chain([0]).collect();
        let mut data = WIN32_FIND_DATAW::default();
        unsafe {
            let handle = FindFirstFileW(name.as_ptr(), &mut data);
            if handle == INVALID_HANDLE_VALUE {
                continue;
            }
            FindClose(handle);
        }
        if data.dwFileAttributes & ATTRIBUTES == ATTRIBUTES
            && data.dwReserved0 == IO_REPARSE_TAG_MOUNT_POINT
        {
            let target = fs::read_link(part).ok()?;
            if target.is_absolute() {
                let suffix = path.strip_prefix(part).ok()?;
                return Some(if suffix.as_os_str().is_empty() {
                    target
                } else {
                    target.join(suffix)
                });
            }
        }
    }
    None
}

pub fn search_entry(row: crate::everything::SearchRow) -> Entry {
    Entry {
        details: row.details,
        ..entry(row.path, row.is_dir, row.size, row.modified)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Modified,
    Kind,
    Size,
    Parent,
    Extension,
    Created,
    Accessed,
    Attributes,
}

impl SortKey {
    // Native list subitem IDs, also used by the settings picker.
    pub const ALL: [Self; 9] = [
        Self::Name, Self::Modified, Self::Size, Self::Kind, Self::Parent,
        Self::Extension, Self::Created, Self::Accessed, Self::Attributes,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "名称",
            Self::Modified => "修改时间",
            Self::Size => "大小",
            Self::Kind => "类型",
            Self::Parent => "所在文件夹",
            Self::Extension => "扩展名",
            Self::Created => "创建时间",
            Self::Accessed => "访问时间",
            Self::Attributes => "属性",
        }
    }

    pub fn preference_name(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Modified => "modified",
            Self::Size => "size",
            Self::Kind => "kind",
            Self::Parent => "parent",
            Self::Extension => "extension",
            Self::Created => "created",
            Self::Accessed => "accessed",
            Self::Attributes => "attributes",
        }
    }
}

fn digit_run(value: &str) -> (&str, &str) {
    let end = value
        .bytes()
        .position(|c| !c.is_ascii_digit())
        .unwrap_or(value.len());
    value.split_at(end)
}

fn natural_cmp(mut a: &str, mut b: &str) -> Ordering {
    // Build outputs and camera images often share long prefixes. Compare one
    // machine word at a time, but never split a Unicode character or a number.
    const WORD: usize = size_of::<usize>();
    let mut prefix = a
        .as_bytes()
        .chunks_exact(WORD)
        .zip(b.as_bytes().chunks_exact(WORD))
        .take_while(|(x, y)| x == y)
        .count()
        * WORD;
    if prefix != 0 {
        while !a.is_char_boundary(prefix) {
            prefix -= 1;
        }
        if a.as_bytes().get(prefix).is_some_and(u8::is_ascii_digit)
            || b.as_bytes().get(prefix).is_some_and(u8::is_ascii_digit)
        {
            while prefix > 0 && a.as_bytes()[prefix - 1].is_ascii_digit() {
                prefix -= 1;
            }
        }
        a = &a[prefix..];
        b = &b[prefix..];
    }
    while !a.is_empty() && !b.is_empty() {
        let (left_byte, right_byte) = (a.as_bytes()[0], b.as_bytes()[0]);
        if left_byte.is_ascii_digit() && right_byte.is_ascii_digit() {
            let (left, remaining_a) = digit_run(a);
            let (right, remaining_b) = digit_run(b);
            let (x, y) = (left.trim_start_matches('0'), right.trim_start_matches('0'));
            let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if order != Ordering::Equal {
                return order;
            }
            a = remaining_a;
            b = remaining_b;
        } else if left_byte.is_ascii() && right_byte.is_ascii() {
            let order = left_byte
                .to_ascii_lowercase()
                .cmp(&right_byte.to_ascii_lowercase());
            if order != Ordering::Equal {
                return order;
            }
            a = &a[1..];
            b = &b[1..];
        } else {
            let x = a.chars().next().unwrap();
            let y = b.chars().next().unwrap();
            if x != y {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
            }
            a = &a[x.len_utf8()..];
            b = &b[y.len_utf8()..];
        }
    }
    a.len().cmp(&b.len())
}

pub fn sort(entries: &mut [Entry], key: SortKey, descending: bool) {
    let directed = |order: Ordering| if descending { order.reverse() } else { order };
    entries.sort_unstable_by(|a, b| {
        let folders_first = b.directory.cmp(&a.directory);
        folders_first.then_with(|| {
            let (missing_last, order) = match key {
                SortKey::Name => (Ordering::Equal, Ordering::Equal),
                SortKey::Kind => (Ordering::Equal, natural_cmp(&a.kind, &b.kind)),
                SortKey::Parent => {
                    let (x, y) = (a.path.parent(), b.path.parent());
                    let order = match (x.and_then(Path::to_str), y.and_then(Path::to_str)) {
                        (Some(x), Some(y)) => natural_cmp(x, y),
                        _ => x.cmp(&y),
                    };
                    (Ordering::Equal, order)
                }
                SortKey::Extension => (Ordering::Equal, natural_cmp(a.extension(), b.extension())),
                SortKey::Created | SortKey::Accessed => {
                    let (x, y) = if key == SortKey::Created {
                        (a.details.created, b.details.created)
                    } else {
                        (a.details.accessed, b.details.accessed)
                    };
                    (x.is_none().cmp(&y.is_none()), x.cmp(&y))
                }
                SortKey::Attributes => {
                    let (x, y) = (a.details.attributes, b.details.attributes);
                    (x.is_none().cmp(&y.is_none()), x.cmp(&y))
                }
                SortKey::Size => (a.size.is_none().cmp(&b.size.is_none()), a.size.cmp(&b.size)),
                SortKey::Modified => (
                    a.modified.is_none().cmp(&b.modified.is_none()),
                    a.modified.cmp(&b.modified),
                ),
            };
            missing_last.then_with(|| {
                directed(
                    order
                        .then_with(|| natural_cmp(&a.name, &b.name))
                        .then_with(|| a.path.cmp(&b.path)),
                )
            })
        })
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModifiedAge {
    LastTenMinutes,
    LastHour,
    LastDay,
    Other,
}

pub fn modified_age(time: Option<SystemTime>, now: SystemTime) -> ModifiedAge {
    match time
        .and_then(|t| now.duration_since(t).ok())
        .map(|age| age.as_secs())
    {
        Some(0..600) => ModifiedAge::LastTenMinutes,
        Some(600..3600) => ModifiedAge::LastHour,
        Some(3600..86400) => ModifiedAge::LastDay,
        _ => ModifiedAge::Other,
    }
}

pub fn modified_text(time: Option<SystemTime>, now: SystemTime) -> String {
    let Some(time) = time else {
        return "—".into();
    };
    let local = DateTime::<Local>::from(time);
    let full = || local.format("%Y-%m-%d %H:%M:%S").to_string();
    let Ok(age) = now.duration_since(time) else {
        return full();
    };
    let date = local.date_naive();
    let today = DateTime::<Local>::from(now).date_naive();
    let day = if date == today {
        "今天"
    } else if Some(date) == today.pred_opt() {
        "昨天"
    } else {
        return full();
    };
    let clock = local.format("%H:%M:%S");
    match age.as_secs() {
        seconds @ 0..3600 => {
            let relative = if seconds < 60 {
                "刚刚".into()
            } else {
                format!("{} 分钟前", seconds / 60)
            };
            // A recent change can belong to yesterday even when it was seconds ago.
            let prefix = if date == today { "" } else { "昨天 " };
            format!("{relative} · {prefix}{clock}")
        }
        _ => format!("{day} {clock}"),
    }
}

pub fn absolute_modified_text(time: Option<SystemTime>) -> String {
    time.map(|t| {
        DateTime::<Local>::from(t)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    })
    .unwrap_or_else(|| "—".into())
}

pub fn size_text(size: u64) -> String {
    if size < 1024 {
        return format!("{size} B");
    }
    let mut value = size as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        value /= 1024.0;
        unit = next;
        if value < 1024.0 {
            break;
        }
    }
    format!("{value:.1} {unit}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn folder(name: &str) -> Location {
        Location::Folder(name.into())
    }

    #[test]
    fn history_previews_exact_destinations_and_branches_per_tab() {
        let mut a = Tab::new(folder("first"));
        let search = Location::Search("ext:rs".into());
        a.navigate(search.clone());
        a.navigate(folder("second"));
        assert_eq!(a.previous(), Some(&search));
        let mut b = a.clone();
        assert!(a.back());
        a.navigate(search.clone());
        assert_eq!(a.next(), Some(&folder("second")));
        assert!(a.back());
        assert!(!a.back());
        a.navigate(folder("third"));
        assert!(!a.forward());
        assert_eq!(b.location(), &folder("second"));
        assert!(b.back());
        assert!(b.forward());
        assert_eq!(b.previous(), Some(&search));
    }

    #[test]
    fn redirected_visit_preserves_history_scope_and_descendant_trail() {
        let alias = Path::new(r"C:\Users\Example\Documents\My Music");
        let real = Path::new(r"D:\音乐收藏");
        let deep = Location::Folder(alias.join("live"));
        let mut tab = Tab::new(folder("before"));
        tab.navigate(Location::LocalSearch {
            directory: alias.into(),
            query: "*.flac".into(),
        });
        tab.navigate(deep.clone());
        assert!(tab.back());
        tab.redirect_directory(real.into());
        assert_eq!(
            tab.location(),
            &Location::LocalSearch {
                directory: real.into(),
                query: "*.flac".into()
            }
        );
        assert_eq!(tab.previous(), Some(&folder("before")));
        assert_eq!(tab.next(), Some(&deep));
        assert_eq!(tab.trail(), Some(real.join("live").as_path()));
    }

    #[test]
    fn ordinary_directories_and_errors_never_redirect_by_name() {
        let dir = std::env::current_dir().unwrap();
        assert!(list_folder(&dir, &|| false).is_ok());
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(protected_directory_target(&dir, &denied), None);
        assert_eq!(
            protected_directory_target(&dir.join("My Music"), &denied),
            None
        );
        assert_eq!(
            protected_directory_target(&dir, &io::Error::from(io::ErrorKind::NotFound)),
            None
        );
        assert!(folder_error(&dir, denied).contains("无权"));
    }

    #[test]
    #[ignore = "requires a Windows profile containing the standard Documents compatibility junctions"]
    fn windows_protected_music_junction_opens_its_real_target_with_normal_permissions() {
        let profile = PathBuf::from(std::env::var_os("USERPROFILE").unwrap());
        let alias = profile.join(r"Documents\My Music");
        let denied = list_folder(&alias, &|| false).unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
        let target = protected_directory_target(&alias, &denied).unwrap();
        assert_eq!(target, fs::read_link(&alias).unwrap());
        let entries = list_folder(&target, &|| false).unwrap();
        assert!(entries
            .iter()
            .all(|entry| entry.path.parent() == Some(target.as_path())));
        assert_eq!(
            protected_directory_target(&alias.join("album"), &denied),
            Some(target.join("album"))
        );

        let system_volume = profile
            .ancestors()
            .last()
            .unwrap()
            .join("System Volume Information");
        if let Err(err) = list_folder(&system_volume, &|| false) {
            assert_eq!(protected_directory_target(&system_volume, &err), None);
        }
    }

    #[test]
    fn breadcrumb_keeps_every_remaining_component_after_ancestor_clicks() {
        let leaf = Path::new(r"C:\x\y\z\t");
        let mut tab = Tab::new(Location::Folder(leaf.into()));
        tab.navigate(folder(r"C:\x"));
        assert_eq!(tab.trail(), Some(leaf));
        assert!(tab.next().is_none());
        tab.navigate(folder(r"C:\x\y\z"));
        assert_eq!(tab.trail(), Some(leaf));
        tab.navigate(folder(r"D:\other"));
        assert_eq!(tab.trail(), Some(Path::new(r"D:\other")));
        assert!(tab.back());
        assert_eq!(tab.trail(), Some(leaf));
        tab.navigate(folder(r"C:\x\y\z\new_branch"));
        assert_eq!(tab.trail(), Some(Path::new(r"C:\x\y\z\new_branch")));
    }

    #[test]
    fn backing_up_a_branch_keeps_its_deepest_visited_directory() {
        let leaf = Path::new(r"C:\x\y\z");
        let mut tab = Tab::new(folder(r"C:\x"));
        tab.navigate(folder(r"C:\x\y"));
        tab.navigate(Location::Folder(leaf.into()));
        assert!(tab.back());
        assert!(tab.back());
        assert_eq!(tab.trail(), Some(leaf));
        assert!(tab.forward());
        assert_eq!(tab.trail(), Some(leaf));
        tab.navigate(Location::LocalSearch {
            directory: r"C:\x\y".into(),
            query: "*.rs".into(),
        });
        assert_eq!(tab.trail(), Some(leaf));
        tab.navigate(Location::Search("ext:rs".into()));
        assert_eq!(tab.trail(), None);
        assert!(tab.back());
        assert_eq!(tab.trail(), Some(leaf));
    }

    #[test]
    fn hidden_and_system_items_are_flagged_while_normal_and_unknown_stay_visible() {
        let mut normal = entry("normal.txt".into(), false, None, None);
        assert!(!is_hidden(&normal));
        normal.details.attributes = Some(0x20);
        assert!(!is_hidden(&normal));
        normal.details.attributes = Some(0x2);
        assert!(is_hidden(&normal));
        normal.details.attributes = Some(0x4);
        assert!(is_hidden(&normal));
        normal.details.attributes = Some(0x2 | 0x4 | 0x10);
        assert!(is_hidden(&normal));
    }

    #[test]
    fn numeric_unicode_names_sort_with_folders_first_in_both_directions() {
        let mut entries: Vec<_> = ["图10", "图2", "文件夹"]
            .map(|name| entry(name.into(), false, None, None))
            .into();
        entries[2].directory = true;
        sort(&mut entries, SortKey::Name, false);
        assert_eq!(entries[0].name, "文件夹");
        assert_eq!(entries[1].name, "图2");
        sort(&mut entries, SortKey::Name, true);
        assert_eq!(entries[0].name, "文件夹");
        assert_eq!(entries[1].name, "图10");
        assert!(natural_cmp("v99999999999999999999", "v100000000000000000000").is_lt());
        // The common prefix can end in the middle of a number or a UTF-8 character.
        assert!(natural_cmp("图2026-10a", "图2026-100").is_lt());
        assert!(natural_cmp("Äpfel2", "äPFEL10").is_lt());
        assert_eq!(natural_cmp("IMG_00003.jpg", "img_3.JPG"), Ordering::Equal);
        assert!(natural_cmp("文档_2026", "文档_2026版").is_lt());
    }

    #[test]
    fn modification_labels_distinguish_recent_unknown_and_future() {
        use chrono::TimeZone;
        let now = SystemTime::from(Local.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap());
        use ModifiedAge::*;
        for (age, label, band) in [
            (0, "刚刚 · 12:00:00", LastTenMinutes),
            (59, "刚刚 · 11:59:01", LastTenMinutes),
            (60, "1 分钟前 · 11:59:00", LastTenMinutes),
            (599, "9 分钟前 · 11:50:01", LastTenMinutes),
            (600, "10 分钟前 · 11:50:00", LastHour),
            (3599, "59 分钟前 · 11:00:01", LastHour),
            (3600, "今天 11:00:00", LastDay),
            (86399, "昨天 12:00:01", LastDay),
            (86400, "昨天 12:00:00", Other),
        ] {
            let time = Some(now - Duration::from_secs(age));
            assert_eq!(modified_text(time, now), label);
            assert_eq!(modified_age(time, now), band);
        }
        let future = Some(now + Duration::from_secs(120));
        assert_eq!(modified_text(future, now), "2026-11-27 12:02:00");
        assert_eq!(modified_age(future, now), Other);
        assert_eq!(modified_age(None, now), Other);
        assert_eq!(modified_text(None, now), "—");
    }

    #[test]
    fn optional_metadata_sorts_naturally_and_missing_dates_remain_last() {
        let mut text = entry(r"C:\base2\z.Txt".into(), false, None, None);
        let mut pdf = entry(r"C:\base10\a.pdf".into(), false, None, None);
        let folder = entry(r"C:\base2\directory.v1".into(), true, None, None);
        let missing = entry(r"C:\base2\.gitignore".into(), false, None, None);
        text.details = FileDetails { created: details::file_ticks(1), accessed: details::file_ticks(2), attributes: Some(32) };
        pdf.details = FileDetails { created: details::file_ticks(2), accessed: details::file_ticks(1), attributes: Some(1) };
        assert_eq!((text.extension(), folder.extension(), missing.extension()), ("Txt", "", ""));
        let mut entries = vec![text, folder, pdf, missing];
        for (key, first) in [(SortKey::Created, "z.Txt"), (SortKey::Accessed, "a.pdf"), (SortKey::Attributes, "a.pdf")] {
            sort(&mut entries, key, false);
            assert_eq!(entries[0].name, "directory.v1");
            assert_eq!(entries[1].name, first);
            assert_eq!(entries[3].name, ".gitignore");
            sort(&mut entries, key, true);
            assert_ne!(entries[1].name, first);
            assert_eq!(entries[3].name, ".gitignore");
        }
        sort(&mut entries, SortKey::Parent, false);
        assert_eq!(entries[3].name, "a.pdf");
        sort(&mut entries, SortKey::Extension, false);
        assert_eq!(entries[3].name, "z.Txt");
    }

    #[test]
    fn midnight_uses_the_local_calendar_for_labels_and_uses_absolute_dates_for_older_files() {
        use chrono::TimeZone;
        let now = SystemTime::from(Local.with_ymd_and_hms(2026, 12, 1, 0, 10, 0).unwrap());
        let before_midnight = Some(now - Duration::from_secs(12 * 60));
        assert_eq!(
            modified_text(before_midnight, now),
            "12 分钟前 · 昨天 23:58:00"
        );
        assert_eq!(
            absolute_modified_text(before_midnight),
            "2026-11-30 23:58:00"
        );
        let yesterday = Some(SystemTime::from(
            Local.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap(),
        ));
        assert_eq!(modified_text(yesterday, now), "昨天 00:00:00");
        let older = Some(SystemTime::from(
            Local.with_ymd_and_hms(2026, 11, 29, 23, 59, 59).unwrap(),
        ));
        assert_eq!(modified_text(older, now), "2026-11-29 23:59:59");
    }

    #[test]
    fn unknown_timestamp_stays_last_and_units_use_binary_multiples() {
        let old = entry("old".into(), false, None, None);
        let mut fresh = entry("new".into(), false, Some(0), None);
        fresh.modified = Some(UNIX_EPOCH);
        let mut entries = [old, fresh];
        for descending in [true, false] {
            sort(&mut entries, SortKey::Modified, descending);
            assert_eq!(entries[1].name, "old");
            sort(&mut entries, SortKey::Size, descending);
            assert_eq!(entries[1].name, "old");
        }
        assert_eq!(size_text(1023), "1023 B");
        assert_eq!(size_text(1536), "1.5 KiB");
    }
}
