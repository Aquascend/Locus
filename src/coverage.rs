//! A private Everything folder index for directories missing from the user's usual index.
use super::{Request, Watch};
use crate::everything::{self, SearchResults};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{BufWriter, Write},
    os::windows::{
        ffi::OsStringExt,
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    ptr::{null, null_mut},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::HWND,
        System::{
            JobObjects::*,
            Registry::*,
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, CREATE_NO_WINDOW,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::WindowsAndMessaging::{
            FindWindowW, GetWindowThreadProcessId, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_USER,
        },
    },
};

#[derive(Default)]
pub(super) struct ScopeIndex {
    private: Option<PrivateIndex>,
    verified: Option<(PathBuf, usize, Watch)>,
}

impl ScopeIndex {
    pub(super) fn is_warm(&self) -> bool {
        self.private
            .as_ref()
            .is_some_and(|index| index.config.is_none())
    }

    pub(super) fn search(
        &mut self,
        request: &Request,
        directory: &Path,
        query: &str,
        obsolete: &impl Fn() -> bool,
        progress: &impl Fn(),
    ) -> Result<SearchResults, String> {
        let details = request.detail_fields.needed_for(request.key);
        let known_gap = self
            .private
            .as_ref()
            .is_some_and(|index| index.directory == directory);
        if self.private.as_ref().is_some_and(|index| {
            !index.covers(directory, request.include_subfolders) || !index.details.covers(details)
        }) {
            self.private = None;
        }
        let sort = request
            .detail_fields
            .sorted((request.key, request.descending));
        if self.private.is_none() && !known_gap && everything::default_server().is_some() {
            let primary = everything::search_in(
                directory,
                query,
                request.include_subfolders,
                request.page,
                request.per_page,
                sort,
                obsolete,
            )?;
            if primary.total != 0 {
                return Ok(primary);
            }
            // An empty query result does not indicate whether the index covers this
            // directory. Check the immediate children only, never traverse subfolders.
            let indexed = everything::indexed_child_count(directory, obsolete)?;
            let covered = self.verified.as_ref().is_some_and(|(path, count, watch)| {
                path == directory && *count == indexed && !watch.changed()
            });
            if covered {
                return Ok(primary);
            }
            let watch = Watch::new(directory);
            let incomplete = missing_children(directory, indexed, obsolete)?;
            if !incomplete {
                self.verified = watch.map(|w| (directory.to_owned(), indexed, w));
                return Ok(primary);
            }
        }
        if obsolete() {
            return Err(String::new());
        }
        if self.private.is_none() {
            // Produce a filesystem error (rather than a misleading empty result)
            // for a directory that was removed, disconnected or became inaccessible.
            fs::read_dir(directory)
                .map_err(|e| format!("无法读取 {}（{e}）", directory.display()))?;
            progress();
            self.private = Some(PrivateIndex::start(
                directory,
                request.include_subfolders,
                details,
                obsolete,
            )?);
        }
        let index = self.private.as_mut().unwrap();
        let server = match index.wait_ready(obsolete, progress) {
            Ok(server) => server,
            Err(error) => {
                if !obsolete() {
                    self.private = None;
                }
                return Err(error);
            }
        };
        everything::search_in_server(
            server,
            directory,
            query,
            request.include_subfolders,
            request.page,
            request.per_page,
            sort,
            obsolete,
        )
    }
}

fn missing_children(
    path: &Path,
    indexed: usize,
    obsolete: &impl Fn() -> bool,
) -> Result<bool, String> {
    let describe = |e| format!("无法读取 {}（{e}）", path.display());
    for (n, item) in fs::read_dir(path).map_err(describe)?.enumerate() {
        if obsolete() {
            return Err(String::new());
        }
        item.map_err(describe)?;
        if n >= indexed {
            return Ok(true);
        }
    }
    Ok(false)
}

fn executable() -> Option<PathBuf> {
    // Prefer the running binary, including an already-running portable installation.
    let process_path = everything::default_server().and_then(|hwnd| unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let handle = OwnedHandle::from_raw_handle(handle);
        let mut path = vec![0u16; 32_768];
        let mut length = path.len() as u32;
        (QueryFullProcessImageNameW(handle.as_raw_handle(), 0, path.as_mut_ptr(), &mut length) != 0)
            .then(|| PathBuf::from(OsString::from_wide(&path[..length as usize])))
    });
    if let Some(path) = process_path.filter(|path| {
        path.is_absolute()
            && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                ["Everything.exe", "Everything64.exe", "Everything32.exe"]
                    .iter()
                    .any(|&name| name.eq_ignore_ascii_case(n))
            })
    }) {
        return Some(path);
    }
    // The user's primary Everything can be elevated, hiding its image path from us.
    for key in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let mut path = vec![0u16; 32_768];
        let mut bytes = (path.len() * 2) as u32;
        if unsafe {
            RegGetValueW(
                key,
                w!("SOFTWARE\\voidtools\\Everything"),
                w!("InstallLocation"),
                RRF_RT_REG_SZ,
                null_mut(),
                path.as_mut_ptr().cast(),
                &mut bytes,
            )
        } == 0
        {
            let len = path.iter().position(|&n| n == 0).unwrap_or(path.len());
            let exe = PathBuf::from(OsString::from_wide(&path[..len])).join("Everything.exe");
            if exe.is_absolute() && exe.is_file() {
                return Some(exe);
            }
        }
    }
    ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .flat_map(|base| {
            [
                PathBuf::from(&base).join("Everything/Everything.exe"),
                PathBuf::from(&base).join("Everything 1.5a/Everything64.exe"),
            ]
        })
        .find(|exe| exe.is_absolute() && exe.is_file())
}

fn process_job() -> std::io::Result<OwnedHandle> {
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

struct InputFile(PathBuf);
impl Drop for InputFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// The documented EFU format lets Everything apply exactly the same syntax and
// sorting to this single directory. Windows supplies all metadata in read_dir.
fn write_children(
    directory: &Path,
    destination: &Path,
    with_access_time: bool,
    obsolete: &impl Fn() -> bool,
) -> Result<InputFile, String> {
    let describe = |e| format!("无法为 {} 创建文件列表（{e}）", directory.display());
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(describe)?;
    let input = InputFile(destination.to_owned());
    let mut out = BufWriter::new(file);
    let extra = if with_access_time {
        ",Date Accessed"
    } else {
        ""
    };
    writeln!(
        out,
        "Filename,Size,Date Modified,Date Created,Attributes{extra}"
    )
    .map_err(describe)?;
    let index_path = everything::index_path(directory)?;
    for item in fs::read_dir(directory).map_err(describe)? {
        if obsolete() {
            return Err(String::new());
        }
        let item = item.map_err(describe)?;
        let meta = match item.metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(describe(error)),
        };
        let path = index_path.join(item.file_name());
        let path = path.to_str().ok_or("Everything 文件列表无法表示此文件名")?;
        let path = if path.contains('"') {
            std::borrow::Cow::Owned(path.replace('"', "\"\""))
        } else {
            std::borrow::Cow::Borrowed(path)
        };
        write!(out, "\"{path}\",").map_err(describe)?;
        if meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY
            == 0
        {
            write!(out, "{}", meta.file_size()).map_err(describe)?;
        }
        write!(
            out,
            ",{},{},{}",
            meta.last_write_time(),
            meta.creation_time(),
            meta.file_attributes()
        )
        .map_err(describe)?;
        if with_access_time {
            write!(out, ",{}", meta.last_access_time()).map_err(describe)?;
        }
        writeln!(out).map_err(describe)?;
    }
    out.flush().map_err(describe)?;
    Ok(input)
}

enum Scope {
    Subtree,
    Children(Option<Watch>),
}

struct PrivateIndex {
    details: everything::DetailFields,
    directory: PathBuf,
    scope: Scope,
    class: Vec<u16>,
    child: Child,
    _job: OwnedHandle,
    config: Option<InputFile>,
    file_list: Option<InputFile>,
}

impl PrivateIndex {
    fn covers(&self, directory: &Path, recursive: bool) -> bool {
        match &self.scope {
            Scope::Subtree => directory.starts_with(&self.directory),
            Scope::Children(watch) => {
                !recursive
                    && directory == self.directory
                    && watch.as_ref().is_some_and(|watch| !watch.changed())
            }
        }
    }

    fn start(
        directory: &Path,
        recursive: bool,
        details: everything::DetailFields,
        obsolete: &impl Fn() -> bool,
    ) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let exe = executable().ok_or("请安装 Everything 1.4.1 或更高版本，再搜索此目录")?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let instance = format!(
            "LocusFolder-{}-{stamp:x}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        // Keep generated inputs outside the directory being watched, including
        // when the user searches the top level of TEMP itself.
        let scratch = std::env::temp_dir().join("Locus Index");
        let scratch = if directory == scratch {
            std::env::temp_dir()
        } else {
            scratch
        };
        let describe = |e| format!("无法启动此目录的 Everything 索引（{e}）");
        fs::create_dir_all(&scratch).map_err(describe)?;
        let config_path = scratch.join(format!("{instance}.ini"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&config_path)
            .map_err(describe)?;
        let config = InputFile(config_path);
        let (scope, file_list) = if recursive {
            (Scope::Subtree, None)
        } else {
            let watch = Watch::new(directory);
            let file = write_children(
                directory,
                &scratch.join(format!("{instance}.efu")),
                details.includes_access_time(),
                obsolete,
            )?;
            (Scope::Children(watch), Some(file))
        };
        let (source, index_setting) = match &file_list {
            Some(list) => (list.0.as_path(), "filelists"),
            None => (directory, "folders"),
        };
        let path = source.to_str().ok_or("Everything 配置无法表示此目录名称")?;
        if path.contains(['"', '\r', '\n']) {
            return Err("Everything 配置无法表示此目录名称".into());
        }
        let escaped = path.replace('\\', "\\\\");
        // Everything.ini stores its folder list as UTF-8 with quoted, escaped paths.
        // No volumes, servers, DB, histories or shell registrations in this instance.
        let settings = r#"[Everything]
app_data=0
run_as_admin=0
run_in_background=1
show_tray_icon=0
show_in_taskbar=0
auto_include_fixed_volumes=0
auto_include_removable_volumes=0
auto_include_fixed_refs_volumes=0
auto_include_removable_refs_volumes=0
search_history_enabled=0
run_history_enabled=0
exclude_hidden_files_and_folders=0
exclude_system_files_and_folders=0
http_server_enabled=0
etp_server_enabled=0
folder_monitor_changes=1
filelist_monitor_changes=0
"#;
        writeln!(file, "{settings}{index_setting}=\"{escaped}\"").map_err(describe)?;
        for (property, enabled) in details.index_settings() {
            if enabled {
                writeln!(file, "index_{property}=1").map_err(describe)?;
                writeln!(file, "fast_{property}_sort=1").map_err(describe)?;
            }
        }
        drop(file);
        if obsolete() {
            return Err(String::new());
        }
        let job = process_job().map_err(describe)?;
        let mut child = Command::new(exe)
            .args(["-instance", &instance, "-config"])
            .arg(&config.0)
            .args(["-nodb", "-startup"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(describe)?;
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            let err = std::io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(describe(err));
        }
        let class = format!("EVERYTHING_TASKBAR_NOTIFICATION_({instance})")
            .encode_utf16()
            .chain([0])
            .collect();
        Ok(Self {
            details,
            directory: directory.to_owned(),
            scope,
            class,
            child,
            _job: job,
            config: Some(config),
            file_list,
        })
    }

    fn wait_ready(
        &mut self,
        obsolete: &impl Fn() -> bool,
        progress: &impl Fn(),
    ) -> Result<HWND, String> {
        let mut announced = false;
        let start = Instant::now();
        loop {
            if obsolete() {
                return Err(String::new());
            }
            if self.child.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Err("此目录的 Everything 索引进程已退出，请重新搜索".into());
            }
            let server = unsafe { FindWindowW(self.class.as_ptr(), null()) };
            if !server.is_null() {
                let mut pid = 0;
                let mut loaded = 0;
                unsafe {
                    GetWindowThreadProcessId(server, &mut pid);
                }
                // EVERYTHING_IPC_IS_DB_LOADED, supported since Everything 1.4.1.
                if pid == self.child.id()
                    && unsafe {
                        SendMessageTimeoutW(
                            server,
                            WM_USER,
                            401,
                            0,
                            SMTO_ABORTIFHUNG,
                            100,
                            &mut loaded,
                        )
                    } != 0
                    && loaded != 0
                {
                    self.config.take();
                    self.file_list.take();
                    return Ok(server);
                }
            } else if start.elapsed() > Duration::from_secs(15) {
                return Err("无法连接此目录的 Everything 索引".into());
            }
            if !announced {
                progress();
                announced = true;
            }
            thread::sleep(Duration::from_millis(35));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Location, SortKey};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let id = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("Locus 初始,索引-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn count_probe_detects_missing_partial_empty_and_absent_directories() {
        let dir = Fixture::new();
        assert!(!missing_children(&dir.0, 0, &|| false).unwrap());
        assert!(missing_children(&dir.0.join("missing"), 0, &|| false).is_err());
        fs::write(dir.0.join("one"), b"").unwrap();
        fs::create_dir(dir.0.join("two")).unwrap();
        assert!(missing_children(&dir.0, 1, &|| false).unwrap());
        assert!(!missing_children(&dir.0, 2, &|| false).unwrap());
    }

    #[test]
    #[ignore = "requires locally installed Everything and an interactive Windows desktop"]
    fn direct_cold_index_contains_only_children_and_refreshes_metadata_and_membership() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let sub = root.join("folder");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("nested-only.txt"), b"nested").unwrap();
        let file = root.join("visible,直接.txt");
        fs::write(&file, b"direct").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_accessed(UNIX_EPOCH + Duration::from_secs(946_684_800)))
            .unwrap();
        let request = Request {
            detail_fields: everything::DetailFields::new(true, true, true),
            relative_recency: false,
            generation: 1,
            location: Location::Folder(root.clone()),
            key: SortKey::Name,
            descending: false,
            page: 0,
            per_page: 20,
            reveal: None,
            force: false,
            include_subfolders: false,
            show_hidden: true,
        };
        let index = PrivateIndex::start(root, false, request.detail_fields, &|| false).unwrap();
        let config = index.config.as_ref().unwrap().0.clone();
        let efu = index.file_list.as_ref().unwrap().0.clone();
        let mut state = ScopeIndex {
            private: Some(index),
            verified: None,
        };
        let result = state
            .search(&request, root, "ext:txt", &|| false, &|| ())
            .unwrap();
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].path, file);
        assert_eq!(result.rows[0].size, Some(6));
        let metadata = fs::metadata(&file).unwrap();
        assert_eq!(
            result.rows[0].details.attributes,
            Some(metadata.file_attributes())
        );
        assert_eq!(
            result.rows[0].details.created,
            crate::model::details::file_ticks(metadata.creation_time())
        );
        assert_eq!(
            result.rows[0].details.accessed,
            crate::model::details::file_ticks(metadata.last_access_time())
        );
        let direct = crate::model::list_folder(root, &|| false)
            .unwrap()
            .into_iter()
            .find(|row| row.path == file)
            .unwrap();
        assert_eq!(direct.details, result.rows[0].details);
        assert_eq!(
            result.rows[0].modified,
            Some(fs::metadata(&file).unwrap().modified().unwrap())
        );
        assert!(!config.exists() && !efu.exists());
        let server = state
            .private
            .as_mut()
            .unwrap()
            .wait_ready(&|| false, &|| ())
            .unwrap();
        let all = everything::search_in_server(
            server,
            root,
            "",
            true,
            0,
            100,
            (SortKey::Name, false),
            &|| false,
        )
        .unwrap();
        assert_eq!(
            all.rows.len(),
            2,
            "raw recursive query must not find any grandchild in a direct-only index"
        );
        assert!(all.rows.iter().any(|r| r.path == sub && r.is_dir));
        for key in [SortKey::Created, SortKey::Accessed, SortKey::Attributes] {
            let options = request.detail_fields.sorted((key, true));
            let first =
                everything::search_in_server(server, root, "", false, 0, 1, options, &|| false)
                    .unwrap();
            let second =
                everything::search_in_server(server, root, "", false, 1, 1, options, &|| false)
                    .unwrap();
            assert_eq!(first.sort, (key, true));
            assert_eq!(second.sort, (key, true));
            assert_eq!((first.page, second.page), (0, 1));
            assert_ne!(first.rows[0].path, second.rows[0].path);
        }
        fs::remove_file(file).unwrap();
        let new = root.join("new.txt");
        fs::write(&new, b"replacement file").unwrap();
        let start = Instant::now();
        while state.private.as_ref().unwrap().covers(root, false) {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(10));
        }
        let refreshed = state
            .search(&request, root, "ext:txt", &|| false, &|| ())
            .unwrap();
        assert_eq!(refreshed.rows.len(), 1);
        assert_eq!(refreshed.rows[0].path, new);
        assert_eq!(refreshed.rows[0].size, Some(16));
        let recursive = Request {
            include_subfolders: true,
            ..request
        };
        let upgraded = state
            .search(&recursive, root, "nested-only", &|| false, &|| ())
            .unwrap();
        assert_eq!(upgraded.rows[0].path, sub.join("nested-only.txt"));
    }

    #[test]
    #[ignore = "requires locally installed Everything and an interactive Windows desktop"]
    fn private_folder_index_handles_plain_glob_syntax_scopes_and_warm_reuse() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let subfolder = root.join("子目录");
        fs::create_dir(&subfolder).unwrap();
        fs::write(root.join("blue-note.txt"), b"direct").unwrap();
        fs::write(subfolder.join("green-note.txt"), b"nested").unwrap();
        let mut request = Request {
            detail_fields: Default::default(),
            relative_recency: false,
            generation: 1,
            location: Location::Folder(root.clone()),
            key: SortKey::Name,
            descending: false,
            page: 0,
            per_page: 20,
            reveal: None,
            force: false,
            include_subfolders: true,
            show_hidden: true,
        };
        let mut state = ScopeIndex::default();
        let cold = Instant::now();
        let first = state
            .search(&request, root, "blue-note", &|| false, &|| ())
            .unwrap();
        assert_eq!(
            first.rows.len(),
            1,
            "known top-level file is searchable through normal routing"
        );
        assert_eq!(first.rows[0].path, root.join("blue-note.txt"));
        eprintln!(
            "cold scoped search {:.2?}, private fallback {}",
            cold.elapsed(),
            state.private.is_some()
        );
        if state.private.is_none() {
            // Also exercise the private path if this machine's primary index already covers TEMP.
            state.private =
                Some(PrivateIndex::start(root, true, request.detail_fields, &|| false).unwrap());
        }
        let child_id = state.private.as_ref().unwrap().child.id();
        for (scope, query, recursive, expected) in [
            (root.as_path(), "*.txt", true, 2),
            (root.as_path(), "ext:txt", false, 1),
            (root.as_path(), "green-note", false, 0),
            (subfolder.as_path(), "green-note", true, 1),
            (root.as_path(), "absent-token", true, 0),
        ] {
            request.include_subfolders = recursive;
            let start = Instant::now();
            let result = state
                .search(&request, scope, query, &|| false, &|| ())
                .unwrap();
            eprintln!(
                "{query}: {:.2?}, rows={}",
                start.elapsed(),
                result.rows.len()
            );
            assert_eq!(result.rows.len(), expected, "{query} in {scope:?}");
            assert_eq!(state.private.as_ref().unwrap().child.id(), child_id);
        }
        let named_class = state.private.as_ref().unwrap().class.clone();
        drop(state);
        let start = Instant::now();
        while unsafe { !FindWindowW(named_class.as_ptr(), null()).is_null() } {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "private child should exit"
            );
            thread::sleep(Duration::from_millis(15));
        }
    }
}
