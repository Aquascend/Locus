//! Everything 1.4.1+ Unicode IPC. The database and query language belong to Everything.
//! Protocol: https://www.voidtools.com/support/everything/sdk/
use crate::model::{
    details::{file_ticks, from_filetime},
    FileDetails, SortKey,
};
use std::{
    cell::Cell,
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicU32, AtomicUsize, Ordering},
        OnceLock,
    },
    time::{Duration, Instant, SystemTime},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WAIT_FAILED, WPARAM},
        System::{DataExchange::COPYDATASTRUCT, LibraryLoader::GetModuleHandleW},
        UI::WindowsAndMessaging::*,
    },
};

const MAX_RESULTS: u32 = 500;
const QUERY2W: usize = 18;
const FULL_PATH_AND_NAME: u32 = 4;
const SIZE: u32 = 0x10;
const DATE_CREATED: u32 = 0x20;
const DATE_MODIFIED: u32 = 0x40;
const DATE_ACCESSED: u32 = 0x80;
const ATTRIBUTES: u32 = 0x100;
const FILE_LIST_NAME: u32 = 0x200;
const FIELDS: u32 = FULL_PATH_AND_NAME | SIZE | DATE_MODIFIED | FILE_LIST_NAME;

#[derive(Default, Clone, Copy)]
pub struct DetailFields(u32);

impl DetailFields {
    pub fn includes_access_time(self) -> bool {
        self.0 & DATE_ACCESSED != 0
    }
    pub fn needed_for(self, sort: SortKey) -> Self {
        Self(
            self.0
                | match sort {
                    SortKey::Created => DATE_CREATED,
                    SortKey::Accessed => DATE_ACCESSED,
                    SortKey::Attributes => ATTRIBUTES,
                    _ => 0,
                },
        )
    }

    pub fn covers(self, required: Self) -> bool {
        self.0 & required.0 == required.0
    }

    pub fn index_settings(self) -> [(&'static str, bool); 3] {
        [
            ("date_created", self.0 & DATE_CREATED != 0),
            ("date_accessed", self.0 & DATE_ACCESSED != 0),
            ("attributes", self.0 & ATTRIBUTES != 0),
        ]
    }

    pub fn new(created: bool, accessed: bool, attributes: bool) -> Self {
        Self(
            u32::from(created) * DATE_CREATED
                | u32::from(accessed) * DATE_ACCESSED
                | u32::from(attributes) * ATTRIBUTES,
        )
    }

    pub fn sorted(self, sort: (SortKey, bool)) -> SearchOptions {
        SearchOptions {
            sort,
            fields: FIELDS | self.0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct SearchOptions {
    sort: (SortKey, bool),
    fields: u32,
}

impl From<(SortKey, bool)> for SearchOptions {
    fn from(sort: (SortKey, bool)) -> Self {
        DetailFields::default().sorted(sort)
    }
}

impl SearchOptions {
    fn confirmed_sort(&self, actual: (SortKey, bool)) -> (SortKey, bool) {
        // Locus derives its type labels from extensions. Keep that header when
        // Everything confirms the requested extension-based type ordering.
        if self.sort.0 == SortKey::Kind && actual.0 == SortKey::Extension {
            (SortKey::Kind, actual.1)
        } else {
            actual
        }
    }
}
const TIMEOUT: Duration = Duration::from_secs(5);
const RECEIVER_CLASS: *const u16 = w!("Locus.Everything.Reply");
const INVALID_REPLY: &str = "Everything 返回了无效的搜索结果";
// Some indexes contain orphaned relative names with no originating EFU.
// Only apply this extra predicate after the server actually returns such rows.
const ADDRESSABLE: &str = r#"<path:":"|path:"\\"|filelistfilename:?*>"#;
static FILTERED_SERVER: AtomicUsize = AtomicUsize::new(0);

pub struct SearchResults {
    pub rows: Vec<SearchRow>,
    pub total: usize,
    pub page: usize,
    pub sort: (SortKey, bool),
    skipped: bool,
}

pub struct SearchRow {
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub details: FileDetails,
}

pub fn search(
    query: &str,
    page: usize,
    per_page: usize,
    options: impl Into<SearchOptions>,
    obsolete: &impl Fn() -> bool,
) -> Result<SearchResults, String> {
    let server = find_server(obsolete)?;
    let options = options.into();
    let id = server as usize;
    if FILTERED_SERVER.load(Ordering::Acquire) != id {
        let result = search_server(server, OsStr::new(query), page, per_page, options, obsolete)?;
        if result.skipped {
            FILTERED_SERVER.store(id, Ordering::Release);
        } else if FILTERED_SERVER.load(Ordering::Acquire) != id {
            return Ok(result);
        }
    }
    let expression = addressable_query(query);
    let result = search_server(
        server,
        OsStr::new(&expression),
        page,
        per_page,
        options,
        obsolete,
    )?;
    if result.skipped {
        // A malformed expression or source list can still supply relative
        // paths. Don't display a misleading total or guess a working directory.
        return Err("Everything 返回了无法定位的路径，请检查搜索表达式或文件列表".into());
    }
    Ok(result)
}

fn addressable_query(query: &str) -> String {
    let query = query.trim();
    if query.is_empty() {
        return ADDRESSABLE.to_owned();
    }
    // Group alternatives before applying the filter, regardless of the
    // precedence set in Everything. Complete a phrase still being typed.
    let quote = if query.bytes().filter(|&b| b == b'"').count() % 2 == 1 {
        "\""
    } else {
        ""
    };
    format!("<{query}{quote}> {ADDRESSABLE}")
}

pub fn search_in(
    directory: &Path,
    query: &str,
    recursive: bool,
    page: usize,
    per_page: usize,
    options: impl Into<SearchOptions>,
    obsolete: &impl Fn() -> bool,
) -> Result<SearchResults, String> {
    search_in_server(
        find_server(obsolete)?,
        directory,
        query,
        recursive,
        page,
        per_page,
        options,
        obsolete,
    )
}

/// A root or folder node alone can survive while its children are unindexed.
pub(crate) fn indexed_child_count(
    directory: &Path,
    obsolete: &impl Fn() -> bool,
) -> Result<usize, String> {
    let result = search_in(directory, "", false, 0, 1, (SortKey::Name, false), obsolete)?;
    Ok(result.total)
}

pub(crate) fn search_in_server(
    server: HWND,
    directory: &Path,
    query: &str,
    recursive: bool,
    page: usize,
    per_page: usize,
    options: impl Into<SearchOptions>,
    obsolete: &impl Fn() -> bool,
) -> Result<SearchResults, String> {
    let directory = index_path(directory)?;
    let scoped = scoped_query(&directory, query, recursive);
    let result = search_server(server, &scoped, page, per_page, options, obsolete)?;
    // Keep even malformed groups and user-defined Everything macros scoped.
    // Most paths have identical spelling; reserve case folding for a manually
    // entered path that differs from the indexed spelling.
    let mut prefix = directory.clone();
    prefix.push("");
    let prefix: Vec<_> = prefix.as_os_str().encode_wide().chain([0]).collect();
    let len = prefix.len() - 1;
    for row in &result.rows {
        if row.path.parent().is_some_and(|parent| {
            parent == directory || recursive && parent.starts_with(&directory)
        }) {
            continue;
        }
        let path: Vec<_> = row.path.as_os_str().encode_wide().chain([0]).collect();
        if path.len() <= prefix.len()
            || unsafe {
                windows_sys::Win32::UI::Shell::StrCmpNIW(prefix.as_ptr(), path.as_ptr(), len as i32)
            } != 0
            || (!recursive && path[len..].contains(&u16::from(b'\\')))
        {
            return Err("搜索条件超出了当前目录，请检查分组符号 < >".into());
        }
    }
    Ok(result)
}

pub(crate) fn index_path(directory: &Path) -> Result<PathBuf, String> {
    let mut components = directory.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err("目录搜索需要完整的驱动器或网络共享路径".into());
    };
    // Everything stores ordinary DOS/UNC paths, even when Explorer uses the
    // extended-length spelling. Preserve the original UTF-16 directory names.
    let mut path = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) if directory.is_absolute() => {
            PathBuf::from(format!("{}:\\", char::from(letter)))
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            let mut unc = OsString::from(r"\\");
            unc.push(server);
            unc.push(r"\");
            unc.push(share);
            PathBuf::from(unc)
        }
        _ => return Err("Everything 不支持此目录的路径格式".into()),
    };
    for component in components {
        match component {
            Component::Normal(part) => path.push(part),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                path.pop();
            }
            Component::Prefix(_) => unreachable!(),
        }
    }
    if path
        .as_os_str()
        .encode_wide()
        .any(|unit| matches!(unit, 0 | 34 | 42 | 63))
    {
        return Err("目录名称含有 Everything 无法解析的字符".into());
    }
    Ok(path)
}

fn scoped_query(directory: &Path, query: &str, recursive: bool) -> OsString {
    let mut path = directory.to_owned();
    let mut term = OsString::from(if recursive {
        "diacritics:path:\""
    } else {
        "diacritics:parent:\""
    });
    if recursive {
        path.push("");
    }
    term.push(path.as_os_str());
    term.push("\"");
    // Preserve OR and nested expressions under either Everything precedence.
    let query = query.trim();
    if !query.is_empty() {
        term.push(" <");
        term.push(query);
        term.push(">");
    }
    term
}

fn find_server(obsolete: &impl Fn() -> bool) -> Result<HWND, String> {
    if obsolete() {
        return Err(String::new());
    }
    default_server().ok_or_else(|| "请先启动 Everything，然后重新搜索".to_owned())
}

pub(crate) fn default_server() -> Option<HWND> {
    let server = unsafe {
        let default = FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION"), null());
        if default.is_null() {
            FindWindowW(w!("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)"), null())
        } else {
            default
        }
    };
    (!server.is_null()).then_some(server)
}

fn sort_code((key, descending): (SortKey, bool)) -> u32 {
    let ascending = match key {
        SortKey::Name => 1,
        SortKey::Parent => 3,
        SortKey::Size => 5,
        SortKey::Kind | SortKey::Extension => 7,
        SortKey::Created => 11,
        SortKey::Modified => 13,
        SortKey::Attributes => 15,
        SortKey::Accessed => 23,
    };
    ascending + u32::from(descending)
}

fn sort_from_code(code: u32) -> Option<(SortKey, bool)> {
    let key = match code {
        1 | 2 => SortKey::Name,
        3 | 4 => SortKey::Parent,
        5 | 6 => SortKey::Size,
        7 | 8 => SortKey::Extension,
        9 | 10 => SortKey::Kind,
        11 | 12 => SortKey::Created,
        13 | 14 => SortKey::Modified,
        15 | 16 => SortKey::Attributes,
        23 | 24 => SortKey::Accessed,
        _ => return None,
    };
    Some((key, code % 2 == 0))
}

struct Reply {
    id: u32,
    bytes: Cell<Option<Result<Vec<u8>, String>>>,
}

struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

unsafe extern "system" fn receive(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA && lp != 0 {
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Reply;
        let data = &*(lp as *const COPYDATASTRUCT);
        if let Some(state) = state.as_ref() {
            if data.dwData == state.id as usize {
                let size = data.cbData as usize;
                // Full path and source file-list name can each occupy 32,767 UTF-16 units.
                let bytes = if data.lpData.is_null() || size > MAX_RESULTS as usize * 131_120 + 20 {
                    Err(INVALID_REPLY.to_owned())
                } else {
                    Ok(std::slice::from_raw_parts(data.lpData.cast::<u8>(), size).to_vec())
                };
                state.bytes.set(Some(bytes));
                return 1;
            }
        }
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn search_server(
    server: HWND,
    query: &OsStr,
    page: usize,
    per_page: usize,
    options: impl Into<SearchOptions>,
    obsolete: &impl Fn() -> bool,
) -> Result<SearchResults, String> {
    static CLASS: OnceLock<Result<(), String>> = OnceLock::new();
    static NEXT_REPLY: AtomicU32 = AtomicU32::new(1);
    if query.encode_wide().any(|unit| unit == 0) {
        return Err("搜索内容不能包含空字符".into());
    }
    let instance = unsafe { GetModuleHandleW(null()) };
    CLASS
        .get_or_init(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(receive),
                hInstance: instance,
                lpszClassName: RECEIVER_CLASS,
                ..Default::default()
            };
            if unsafe { RegisterClassW(&class) } == 0 {
                return Err(format!(
                    "无法创建 Everything 搜索通道（{}）",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        })
        .clone()?;

    // The window is destroyed before the reply state leaves this thread's stack.
    let reply = Reply {
        id: NEXT_REPLY.fetch_add(1, Ordering::Relaxed),
        bytes: Cell::new(None),
    };
    let window = Window(unsafe {
        CreateWindowExW(
            0,
            RECEIVER_CLASS,
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        )
    });
    if window.0.is_null() {
        return Err("无法打开 Everything 搜索通道".into());
    }
    unsafe { SetWindowLongPtrW(window.0, GWLP_USERDATA, &reply as *const Reply as isize) };

    // Everything specifies a 32-bit reply HWND on both 32-bit and 64-bit Windows.
    let per_page = per_page.clamp(1, MAX_RESULTS as usize);
    let mut page = page.min(u32::MAX as usize / per_page);
    let options = options.into();
    let header = [
        window.0 as usize as u32,
        reply.id,
        0,
        0,
        per_page as u32,
        options.fields,
        sort_code(options.sort),
    ];
    let mut packet: Vec<u8> = header.into_iter().flat_map(u32::to_le_bytes).collect();
    packet.extend(
        query
            .encode_wide()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes),
    );
    let deadline = Instant::now() + TIMEOUT;
    // Offsets always address the full sorted index, including offline entries.
    // A live index can shrink while a user is looking at its last page.
    loop {
        let offset = (page * per_page) as u32;
        packet[12..16].copy_from_slice(&offset.to_le_bytes());
        let bytes = query_page(server, window.0, &reply, &mut packet, deadline, obsolete)?;
        let mut results =
            parse_reply(&bytes, offset, per_page).ok_or_else(|| INVALID_REPLY.to_owned())?;
        results.sort = options.confirmed_sort(results.sort);
        let last_page = results.total.saturating_sub(1) / per_page;
        if results.total == 0 || page <= last_page {
            results.page = page.min(last_page);
            return Ok(results);
        }
        page = last_page;
    }
}

fn query_page(
    server: HWND,
    window: HWND,
    reply: &Reply,
    packet: &mut [u8],
    deadline: Instant,
    obsolete: &impl Fn() -> bool,
) -> Result<Vec<u8>, String> {
    if obsolete() {
        return Err(String::new());
    }
    let data = COPYDATASTRUCT {
        dwData: QUERY2W,
        cbData: packet.len().try_into().map_err(|_| "搜索内容过长")?,
        lpData: packet.as_mut_ptr().cast(),
    };
    let mut accepted = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            server,
            WM_COPYDATA,
            window as usize,
            &data as *const _ as isize,
            SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .max(1) as u32,
            &mut accepted,
        )
    };
    if sent == 0 || accepted == 0 {
        return Err("无法连接 Everything，请确认 Everything 1.4.1 或更高版本正在运行".into());
    }
    loop {
        if obsolete() {
            return Err(String::new());
        }
        // PeekMessage dispatches incoming cross-thread SendMessage calls, including WM_COPYDATA.
        unsafe { PeekMessageW(&mut MSG::default(), window, 0, 0, PM_NOREMOVE) };
        if let Some(bytes) = reply.bytes.take() {
            return bytes;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Everything 搜索超时，请稍后重试".into());
        }
        if unsafe {
            MsgWaitForMultipleObjectsEx(
                0,
                null(),
                remaining.as_millis().clamp(1, 80) as u32,
                QS_SENDMESSAGE,
                MWMO_INPUTAVAILABLE,
            )
        } == WAIT_FAILED
        {
            return Err("等待 Everything 搜索结果时出错".into());
        }
    }
}

fn dword(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..)?.get(..4)?.try_into().ok()?,
    ))
}

// The wire format is packed. Take bytes instead of dereferencing unaligned integers.
fn take_u64(record: &mut &[u8]) -> Option<u64> {
    let (value, rest) = record.split_at_checked(8)?;
    *record = rest;
    Some(u64::from_le_bytes(value.try_into().ok()?))
}

fn take_path(record: &mut &[u8]) -> Option<PathBuf> {
    let units = dword(record, 0)? as usize;
    if units > 32_767 {
        return None;
    }
    let (text, rest) = record.get(4..)?.split_at_checked(units * 2)?;
    *record = rest.strip_prefix(&[0, 0])?;
    let mut wide: Vec<_> = text
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    if wide.contains(&0) {
        return None;
    }
    // Everything can represent a drive root as "C:"; Windows treats that as drive-relative.
    if wide.len() == 2 && wide[1] == b':' as u16 {
        wide.push(b'\\' as u16);
    }
    Some(PathBuf::from(OsString::from_wide(&wide)))
}

fn parse_reply(
    bytes: &[u8],
    requested_offset: u32,
    requested_count: usize,
) -> Option<SearchResults> {
    const HEADER: usize = 20;
    const ITEM: usize = 8;
    let total = dword(bytes, 0)? as usize;
    let count = dword(bytes, 4)? as usize;
    let fields = dword(bytes, 12)?;
    if bytes.len() < HEADER
        || count > requested_count
        || total < count
        || (count != 0 && dword(bytes, 8)? != requested_offset)
        || fields & FULL_PATH_AND_NAME == 0
        || fields & !(FIELDS | DATE_CREATED | DATE_ACCESSED | ATTRIBUTES) != 0
    {
        return None;
    }
    let table_end = HEADER + count * ITEM;
    if table_end > bytes.len() {
        return None;
    }
    let mut rows = Vec::with_capacity(count);
    for index in 0..count {
        let flags = dword(bytes, HEADER + index * ITEM)?;
        let offset = dword(bytes, HEADER + index * ITEM + 4)? as usize;
        if offset < table_end {
            return None;
        }
        let mut record = bytes.get(offset..)?;
        let mut path = take_path(&mut record)?;
        let size = if fields & SIZE != 0 {
            let n = take_u64(&mut record)?;
            (n <= i64::MAX as u64).then_some(n)
        } else {
            None
        };
        let created = if fields & DATE_CREATED != 0 {
            file_ticks(take_u64(&mut record)?)
        } else {
            None
        };
        let modified = if fields & DATE_MODIFIED != 0 {
            from_filetime(take_u64(&mut record)?)
        } else {
            None
        };
        let accessed = if fields & DATE_ACCESSED != 0 {
            file_ticks(take_u64(&mut record)?)
        } else {
            None
        };
        let attributes = if fields & ATTRIBUTES != 0 {
            let bits = dword(record, 0)?;
            record = &record[4..];
            // An unindexed field can be present in the packet as a zero mask.
            // GetFileAttributes reports an ordinary file as FILE_ATTRIBUTE_NORMAL.
            (bits != 0 && bits != u32::MAX).then_some(bits)
        } else {
            None
        };
        if fields & FILE_LIST_NAME != 0 {
            let list = take_path(&mut record)?;
            if !path.is_absolute() && !path.as_os_str().is_empty() && list.is_absolute() {
                if let Some(parent) = list.parent() {
                    path = parent.join(path);
                }
            }
        }
        // Offline or orphaned index entries can have a relative path with no source
        // file list. It would be incorrect to resolve those against the app's own cwd.
        if path.is_absolute() {
            rows.push(SearchRow {
                path,
                is_dir: flags & 1 != 0,
                size,
                modified,
                details: FileDetails {
                    created,
                    accessed,
                    attributes,
                },
            });
        }
    }
    let sort = sort_from_code(dword(bytes, 16)?)?;
    Some(SearchResults {
        skipped: rows.len() != count,
        rows,
        total,
        page: 0,
        sort,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn optional_fields_keep_query2_record_offsets_and_requested_headers() {
        let options = DetailFields::new(true, true, true).sorted((SortKey::Created, true));
        let ticks = 116_444_736_010_000_000u64;
        let name = r"C:\docs\report.txt";
        let mut bytes: Vec<u8> = [1u32, 1, 0, options.fields, 12, 0, 28]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        bytes.extend((name.encode_utf16().count() as u32).to_le_bytes());
        bytes.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        for value in [25, ticks, ticks + 5, ticks + 10] {
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend(33u32.to_le_bytes()); // read-only and archived
        bytes.extend([0u8; 6]); // empty file-list name
        let parsed = parse_reply(&bytes, 0, 10).unwrap();
        assert_eq!(parsed.sort, (SortKey::Created, true));
        let row = &parsed.rows[0];
        assert_eq!(row.size, Some(25));
        assert_eq!(row.details.created, file_ticks(ticks));
        assert_eq!(row.modified, from_filetime(ticks + 5));
        assert_eq!(row.details.accessed, file_ticks(ticks + 10));
        assert_eq!(row.details.attributes, Some(33));
        for key in SortKey::ALL {
            for descending in [false, true] {
                let sort = (key, descending);
                let options: SearchOptions = sort.into();
                assert_eq!(options.fields, FIELDS);
                assert_eq!(
                    options.confirmed_sort(sort_from_code(sort_code(sort)).unwrap()),
                    sort
                );
                assert_eq!(
                    options.confirmed_sort((SortKey::Name, false)),
                    (SortKey::Name, false)
                );
            }
        }
    }

    #[test]
    fn global_address_filter_preserves_alternatives_and_partial_phrases() {
        assert_eq!(addressable_query(" "), ADDRESSABLE);
        assert_eq!(
            addressable_query("*.rs | ext:md"),
            format!("<*.rs | ext:md> {ADDRESSABLE}")
        );
        assert_eq!(
            addressable_query(r#""my file"#),
            format!(r#"<"my file"> {ADDRESSABLE}"#)
        );
    }

    #[test]
    #[ignore = "requires a running Everything instance"]
    fn global_pages_on_live_index() {
        let server = find_server(&|| false).unwrap();
        let query = "ext:txt";
        let sort = (SortKey::Modified, true);
        let count = 100;
        let raw = search_server(server, OsStr::new(query), 0, count, sort, &|| false).unwrap();
        let first = search(query, 0, count, sort, &|| false).unwrap();
        let filtered = FILTERED_SERVER.load(Ordering::Acquire) == server as usize;
        assert!(!raw.skipped || filtered);
        let native = if filtered {
            addressable_query(query)
        } else {
            query.to_owned()
        };
        let end = first.total.saturating_sub(1) / count;
        for page in [0, end, end + 1] {
            let actual = search(query, page, count, sort, &|| false).unwrap();
            let expected =
                search_server(server, OsStr::new(&native), page, count, sort, &|| false).unwrap();
            assert_eq!(actual.total, expected.total);
            assert_eq!(actual.page, expected.page);
            assert_eq!(actual.sort, expected.sort);
            assert_eq!(
                actual.rows.len(),
                count.min(actual.total.saturating_sub(actual.page * count))
            );
            assert!(actual
                .rows
                .iter()
                .map(|r| &r.path)
                .eq(expected.rows.iter().map(|r| &r.path)));
        }
        eprintln!("global ext:txt: raw index={}, first raw page={}, displayed total={}, first page={}, pages={}",
            raw.total,raw.rows.len(),first.total,first.rows.len(),end + 1);
    }

    #[test]
    fn directory_scopes_preserve_boundaries_roots_unicode_and_query_operators() {
        for (path, recursive, expected) in [
            (
                r"C:\My Photos\夏!",
                true,
                r#"diacritics:path:"C:\My Photos\夏!\""#,
            ),
            (
                r"C:\My Photos\夏!\",
                false,
                r#"diacritics:parent:"C:\My Photos\夏!""#,
            ),
            (r"C:\", true, r#"diacritics:path:"C:\""#),
            (r"C:\", false, r#"diacritics:parent:"C:\""#),
            (r"\\?\C:\目标", true, r#"diacritics:path:"C:\目标\""#),
            (
                r"\\?\UNC\host\share\A & B",
                false,
                r#"diacritics:parent:"\\host\share\A & B""#,
            ),
        ] {
            let expression = r#"<ext:png|ext:jpg> size:>20kb "a > b""#;
            let path = index_path(Path::new(path)).unwrap();
            let query = scoped_query(&path, expression, recursive);
            assert_eq!(query, OsString::from(format!("{expected} <{expression}>")));
        }
        assert!(index_path(Path::new("relative")).is_err());
    }

    #[test]
    #[ignore = "requires a running Everything instance with an indexed text file in a subfolder"]
    fn scoped_search_on_live_index() {
        let sort = (SortKey::Modified, true);
        let candidates = search("ext:txt", 0, 100, sort, &|| false).unwrap();
        let hit = candidates
            .rows
            .iter()
            .find(|r| r.path.ancestors().nth(2).is_some())
            .expect("an indexed text file below a root");
        let parent = hit.path.parent().unwrap();
        let grandparent = parent.parent().unwrap();
        assert!(indexed_child_count(parent, &|| false).unwrap() > 0);
        assert_eq!(
            indexed_child_count(
                &parent.join(format!("locus-absent-fixture-{}", std::process::id())),
                &|| false
            )
            .unwrap(),
            0
        );
        let expression = format!(
            r#"wfn:"{}"|ext:locus-scoped-test"#,
            hit.path.file_name().unwrap().to_string_lossy()
        );
        for (directory, recursive, includes_hit) in [
            (parent, false, true),
            (grandparent, false, false),
            (grandparent, true, true),
        ] {
            let mut durations = Vec::new();
            for _ in 0..5 {
                let start = Instant::now();
                let result =
                    search_in(directory, &expression, recursive, 0, 100, sort, &|| false).unwrap();
                durations.push(start.elapsed());
                assert_eq!(
                    result.rows.iter().any(|r| r.path == hit.path),
                    includes_hit,
                    "directory={directory:?} query={expression:?} total={}",
                    result.total
                );
                for row in result.rows {
                    assert!(row.path.starts_with(directory));
                    if !recursive {
                        assert_eq!(row.path.parent(), Some(directory));
                    }
                }
            }
            eprintln!("recursive={recursive}, indexed query and decode: {durations:?}");
        }
        search_in(parent, "ext:txt size:>0", false, 0, 100, sort, &|| false).unwrap();
        if let Ok(result) = search_in(
            parent,
            "ext:locus-no-hit> | ext:txt",
            false,
            0,
            100,
            sort,
            &|| false,
        ) {
            assert!(result.rows.iter().all(|r| r.path.parent() == Some(parent)));
        }
    }

    #[test]
    fn decodes_utf16_paths_and_preserves_uncapped_total() {
        let name = r"D:\中文\报告🟢.txt";
        let mut bytes: Vec<u8> = [701u32, 1, 0, FULL_PATH_AND_NAME, 1, 0, 28]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        bytes.extend((name.encode_utf16().count() as u32).to_le_bytes());
        bytes.extend(
            name.encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes),
        );
        let results = parse_reply(&bytes, 0, 25).unwrap();
        assert_eq!(results.rows.len(), 1);
        assert_eq!(results.rows[0].path, PathBuf::from(name));
        assert_eq!(results.total, 701);
        bytes.pop();
        assert!(parse_reply(&bytes, 0, 25).is_none());
        bytes[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_reply(&bytes, 0, 25).is_none());
    }

    #[test]
    fn resolves_relative_file_list_paths_and_preserves_missing_metadata() {
        let mut bytes: Vec<u8> = [3u32, 1, 1, FIELDS, 1, 0, 28]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let push_path = |packet: &mut Vec<u8>, path: &str| {
            packet.extend((path.encode_utf16().count() as u32).to_le_bytes());
            packet.extend(
                path.encode_utf16()
                    .chain(Some(0))
                    .flat_map(u16::to_le_bytes),
            );
        };
        push_path(&mut bytes, r"归档\报告.txt");
        bytes.extend(u64::MAX.to_le_bytes());
        bytes.extend(116_444_736_010_000_000u64.to_le_bytes());
        let list_at = bytes.len();
        push_path(&mut bytes, r"E:\目录\索引.efu");
        let row = parse_reply(&bytes, 1, 25).unwrap().rows.pop().unwrap();
        assert_eq!(row.path, PathBuf::from(r"E:\目录\归档\报告.txt"));
        assert_eq!(row.size, None);
        assert_eq!(row.modified, UNIX_EPOCH.checked_add(Duration::from_secs(1)));
        bytes.truncate(list_at);
        push_path(&mut bytes, "");
        let result = parse_reply(&bytes, 1, 25).unwrap();
        assert!(result.rows.is_empty() && result.skipped);
    }

    #[test]
    fn replies_must_correspond_to_the_requested_page_and_advertise_real_sort_order() {
        let mut bytes: Vec<u8> = [2300u32, 1, 750, FULL_PATH_AND_NAME, 14, 0, 28]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let name = r"D:\items\document.txt";
        bytes.extend((name.encode_utf16().count() as u32).to_le_bytes());
        bytes.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        let results = parse_reply(&bytes, 750, 25).unwrap();
        assert_eq!(
            (results.total, results.sort),
            (2300, (SortKey::Modified, true))
        );
        assert!(parse_reply(&bytes, 0, 25).is_none());
        assert!(parse_reply(&bytes, 750, 0).is_none());
        assert_eq!(sort_code((SortKey::Size, false)), 5);
    }
}
