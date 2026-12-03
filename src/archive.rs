use crate::model::{self, Entry};
use chrono::{Local, NaiveDateTime, TimeZone};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Storage::FileSystem::{
            MoveFileW, ReplaceFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ,
        },
        System::{Com::CoCreateGuid, Registry::*, Threading::CREATE_NO_WINDOW},
    },
};

pub fn supported(file: &Path) -> bool {
    writable(file) || extension(file, &["rar", "tar"])
}
pub fn writable(file: &Path) -> bool {
    extension(file, &["zip", "7z"])
}
fn extension(file: &Path, extensions: &[&str]) -> bool {
    file.extension()
        .and_then(|v| v.to_str())
        .is_some_and(|v| extensions.iter().any(|ext| v.eq_ignore_ascii_case(ext)))
}

fn engine() -> Result<PathBuf, String> {
    static FOUND: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = FOUND.get() {
        return Ok(path.clone());
    }
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    let registered = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\7-Zip"),
            w!("Path"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let install = (registered == ERROR_SUCCESS).then(|| {
        PathBuf::from(OsString::from_wide(
            &buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())],
        ))
    });
    let path = install
        .into_iter()
        .chain(
            ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(|p| PathBuf::from(p).join("7-Zip")),
        )
        .map(|p| p.join("7z.exe"))
        .find(|p| p.is_absolute() && p.is_file())
        .ok_or("请先安装 Windows 版 7-Zip，再打开压缩包。")?;
    let _ = FOUND.set(path.clone());
    Ok(path)
}
fn seven(verb: &str) -> Result<Command, String> {
    let mut cmd = Command::new(engine()?);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .arg(verb)
        .args(["-sccUTF-8", "-bd", "-spd", "-ssc"]);
    Ok(cmd)
}
fn run(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let reply = cmd.output().map_err(|e| e.to_string())?;
    if reply.status.success() {
        return Ok(reply.stdout);
    }
    let text = String::from_utf8_lossy(&reply.stderr);
    let detail = text.trim();
    Err(if detail.is_empty() {
        format!(
            "7-Zip 无法完成操作（{}）。请检查压缩包是否损坏或需要密码。",
            reply.status
        )
    } else {
        format!(
            "7-Zip 无法完成操作\n{}",
            detail.chars().take(800).collect::<String>()
        )
    })
}

// Every output path is constructed by Locus. Archive names never become extraction destinations in 7-Zip.
fn safe_relative(raw: &str) -> Option<PathBuf> {
    let mut result = PathBuf::new();
    let mut text = raw.trim_end_matches(['\\', '/']);
    while let Some(s) = text.strip_prefix("./").or_else(|| text.strip_prefix(".\\")) {
        text = s;
    }
    if text.is_empty() {
        return None;
    }
    for part in text.split(['\\', '/']) {
        let stem = part.split('.').next()?.trim_end().to_uppercase();
        let device = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|digit| {
                digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit()
                    || matches!(digit, "¹" | "²" | "³")
            })
        });
        if part.is_empty()
            || part.ends_with([' ', '.'])
            || device
            || part
                .chars()
                .any(|c| c.is_control() || "<>:\"|?*".contains(c))
        {
            return None;
        }
        result.push(part);
    }
    Some(result)
}

#[derive(Clone)]
struct Member {
    path: PathBuf,
    raw: String,
    directory: bool,
    size: Option<u64>,
    modified: Option<SystemTime>,
    details: model::FileDetails,
    link: bool,
}

impl Member {
    fn entry(&self, archive: &Path) -> Entry {
        Entry {
            details: self.details,
            ..model::entry(
                archive.join(&self.path),
                self.directory,
                self.size,
                self.modified,
            )
        }
    }
}

fn archive_time(value: &str) -> Option<SystemTime> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .and_then(|time| Local.from_local_datetime(&time).earliest())
        .map(Into::into)
}

fn windows_attributes(value: &str) -> Option<u32> {
    // 7-Zip prints the Windows flag letters first, then any Unix mode. A
    // Unix-only mode or an absent field supplies no Windows attribute mask.
    let flags = value.split_whitespace().next()?.trim_end_matches('_');
    if flags.is_empty() || flags.contains('.') {
        return None;
    }
    let alphabet = b"RHS8DAdNTsLCOIEVvX.PU.M......B";
    flags.bytes().try_fold(0, |bits, letter| {
        alphabet
            .iter()
            .position(|&ch| ch == letter)
            .map(|i| bits | (1 << i))
    })
}
struct Index {
    members: Vec<Member>,
    by_path: HashMap<PathBuf, usize>,
    children: HashMap<PathBuf, Vec<usize>>,
    encrypted: bool,
}
impl Index {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "无法识别压缩包中的文件名编码")?;
        let text = text.replace("\r\n", "\n");
        let mut members = Vec::new();
        let mut by_path = HashMap::new();
        let mut encrypted = false;
        for record in text.split("\n\n") {
            let mut attrs = "";
            let mut raw = None;
            let mut size = None;
            let mut modified = None;
            let mut details = model::FileDetails::default();
            let mut folder = false;
            let mut link = false;
            for (key, val) in record.lines().filter_map(|l| l.split_once(" = ")) {
                match key {
                    "Path" if raw.is_none() => raw = Some(val),
                    "Folder" => folder = val == "+",
                    "Size" => size = val.parse().ok(),
                    "Attributes" => attrs = val,
                    "Encrypted" => encrypted |= val == "+",
                    "Modified" => modified = archive_time(val),
                    "Created" => {
                        details.created = archive_time(val).and_then(model::details::to_filetime)
                    }
                    "Accessed" => {
                        details.accessed = archive_time(val).and_then(model::details::to_filetime)
                    }
                    "Symbolic Link" | "Hard Link" | "Alternate Stream" | "Reparse" => {
                        link |= !matches!(val, "" | "-")
                    }
                    _ => {}
                }
            }
            let Some(raw) = raw else { continue };
            if raw.trim_matches(['\\', '/']) == "." {
                continue;
            }
            let path = safe_relative(raw)
                .ok_or_else(|| format!("包含无法在 Windows 中安全表示的路径：{raw}"))?;
            if by_path.insert(path.clone(), members.len()).is_some() {
                return Err(format!("压缩包中有重复路径：{raw}"));
            }
            folder |=
                attrs.starts_with('D') || attrs.split_whitespace().any(|a| a.starts_with("dr"));
            link |= attrs
                .split_whitespace()
                .any(|a| a.starts_with('l') || a.contains('L'));
            details.attributes = windows_attributes(attrs);
            members.push(Member {
                path,
                raw: raw.into(),
                directory: folder,
                size,
                modified,
                details,
                link,
            });
        }
        // Some ZIP writers omit directory records. Visit each immediate parent
        // once, including the parents synthesized by this loop.
        let mut i = 0;
        while i < members.len() {
            if let Some(parent) = members[i]
                .path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                if let Some(&id) = by_path.get(parent) {
                    if !members[id].directory {
                        return Err(format!("包内路径同时是文件和目录：{}", parent.display()));
                    }
                } else {
                    let path = parent.to_owned();
                    by_path.insert(path.clone(), members.len());
                    members.push(Member {
                        raw: path.to_string_lossy().into_owned(),
                        path,
                        directory: true,
                        size: None,
                        modified: None,
                        details: model::FileDetails::default(),
                        link: false,
                    });
                }
            }
            i += 1;
        }
        let mut children = HashMap::<PathBuf, Vec<usize>>::new();
        for (i, member) in members.iter().enumerate() {
            children
                .entry(member.path.parent().unwrap_or(Path::new("")).into())
                .or_default()
                .push(i);
        }
        Ok(Self {
            members,
            by_path,
            children,
            encrypted,
        })
    }
    fn contains_directory(&self, path: &Path) -> bool {
        path.as_os_str().is_empty()
            || self
                .by_path
                .get(path)
                .is_some_and(|&id| self.members[id].directory)
    }
}
struct Cache {
    file: PathBuf,
    stamp: (u64, SystemTime),
    index: Arc<Index>,
}
static INDEXES: Mutex<Vec<Cache>> = Mutex::new(Vec::new());
fn index(file: &Path, force: bool) -> Result<Arc<Index>, String> {
    // Deny concurrent writes during listing; the cache key changes after a successful archive replacement.
    let handle = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(file)
        .map_err(|e| e.to_string())?;
    let meta = handle.metadata().map_err(|e| e.to_string())?;
    let stamp = (meta.len(), meta.modified().map_err(|e| e.to_string())?);
    if !force {
        let mut recent = INDEXES.lock().unwrap();
        if let Some(n) = recent
            .iter()
            .position(|c| c.file == file && c.stamp == stamp)
        {
            let item = recent.remove(n);
            let index = item.index.clone();
            recent.insert(0, item);
            return Ok(index);
        }
    }
    let data = run(seven("l")?.args(["-slt", "-ba", "--"]).arg(file))?;
    let index = Arc::new(Index::parse(&data)?);
    let mut recent = INDEXES.lock().unwrap();
    recent.retain(|c| c.file != file);
    recent.insert(
        0,
        Cache {
            file: file.into(),
            stamp,
            index: index.clone(),
        },
    );
    // A large archive keeps its index while open. Other panes share a bounded set of recent indexes.
    let mut members = 0usize;
    let keep = recent
        .iter()
        .take(4)
        .take_while(|c| {
            members = members.saturating_add(c.index.members.len());
            members <= 100_000
        })
        .count()
        .max(1);
    let evicted = recent.split_off(keep);
    drop(recent);
    drop(evicted);
    Ok(index)
}
pub fn container(directory: &Path) -> Option<&Path> {
    directory.ancestors().find(|p| supported(p) && p.is_file())
}
pub fn listing(file: &Path, directory: &Path, force: bool) -> Result<Vec<Entry>, String> {
    let inner = directory.strip_prefix(file).map_err(|_| "无效的包内目录")?;
    let index = index(file, force)?;
    if !index.contains_directory(inner) {
        return Err("压缩包中没有这个目录".into());
    }
    Ok(index
        .children
        .get(inner)
        .into_iter()
        .flatten()
        .map(|&i| index.members[i].entry(file))
        .collect())
}
pub fn search(
    file: &Path,
    directory: &Path,
    query: &str,
    recursive: bool,
    force: bool,
) -> Result<Vec<Entry>, String> {
    let index = index(file, force)?;
    let inner = directory.strip_prefix(file).map_err(|_| "无效的包内目录")?;
    let pattern = query.to_lowercase();
    let wildcard = query.contains(['*', '?']);
    let wide_pat = crate::app::wide(query);
    Ok(index
        .members
        .iter()
        .filter(|m| {
            m.path.starts_with(inner)
                && m.path != inner
                && (recursive || m.path.parent() == Some(inner))
        })
        .filter(|m| {
            let name = m.path.file_name().unwrap_or_default().to_string_lossy();
            if wildcard {
                unsafe {
                    windows_sys::Win32::UI::Shell::PathMatchSpecW(
                        crate::app::wide(&name).as_ptr(),
                        wide_pat.as_ptr(),
                    ) != 0
                }
            } else {
                name.to_lowercase().contains(&pattern)
            }
        })
        .map(|m| m.entry(file))
        .collect())
}

fn unique() -> Result<String, String> {
    let mut id = windows_sys::core::GUID::default();
    if unsafe { CoCreateGuid(&mut id) } < 0 {
        return Err("无法分配临时目录".into());
    }
    Ok(format!(
        "{:08x}{:04x}{:04x}{:016x}",
        id.data1,
        id.data2,
        id.data3,
        u64::from_be_bytes(id.data4)
    ))
}
struct Scratch(PathBuf);
impl Scratch {
    fn new(base: &Path) -> Result<Self, String> {
        let path = base.join(format!(".locus-{}", unique()?));
        fs::create_dir(&path).map_err(|e| e.to_string())?;
        Ok(Self(path))
    }
    fn keep(mut self) {
        self.0.clear();
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
fn cache_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir().join("Locus.ArchiveFiles");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    // Clipboard consumers and external viewers can outlive the Locus window.
    static CLEAN: std::sync::Once = std::sync::Once::new();
    CLEAN.call_once(|| {
        if let Ok(items) = fs::read_dir(&base) {
            for item in items.flatten() {
                let name = item.file_name();
                let name = name.to_string_lossy();
                if name
                    .strip_prefix(".locus-")
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    && item.metadata().is_ok_and(|m| {
                        m.is_dir()
                            && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                            && m.modified()
                                .ok()
                                .and_then(|v| v.elapsed().ok())
                                .is_some_and(|age| age > Duration::from_secs(7 * 86400))
                    })
                {
                    let _ = fs::remove_dir_all(item.path());
                }
            }
        }
    });
    Ok(base)
}

struct Extraction<'a> {
    roots: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    files: Vec<(&'a Member, PathBuf)>,
}
impl Index {
    fn selection(&self, file: &Path, selected: &[PathBuf]) -> Result<Extraction<'_>, String> {
        let mut ids = Vec::new();
        let mut requested = HashSet::new();
        for path in selected {
            let relative = path.strip_prefix(file).map_err(|_| "无效的包内项目")?;
            let &id = self
                .by_path
                .get(relative)
                .ok_or("包内项目已改变，请刷新后重试")?;
            if requested.insert(relative) {
                ids.push(id);
            }
        }
        let mut plan = Extraction {
            roots: vec![],
            directories: vec![],
            files: vec![],
        };
        // A search selection can include both a directory and one of its descendants.
        ids.retain(|&id| {
            !self.members[id]
                .path
                .ancestors()
                .skip(1)
                .any(|p| requested.contains(p))
        });
        let mut root_names = HashSet::new();
        let separate_roots = ids
            .iter()
            .filter_map(|&id| self.members[id].path.file_name())
            .any(|name| !root_names.insert(name.to_string_lossy().to_uppercase()));
        let mut output_names = HashSet::new();
        for (slot, id) in ids.into_iter().enumerate() {
            let name = self.members[id]
                .path
                .file_name()
                .ok_or("请选择包内的项目")?;
            // Shell takes separate source paths, so items from different folders
            // can retain the same display name without colliding during extraction.
            let out = if separate_roots {
                PathBuf::from(slot.to_string()).join(name)
            } else {
                name.into()
            };
            let mut stack = vec![(id, out)];
            plan.roots.push(stack[0].1.clone());
            while let Some((id, out)) = stack.pop() {
                let m = &self.members[id];
                if m.link {
                    return Err("包内链接不能复制为普通文件".into());
                }
                if !output_names.insert(out.to_string_lossy().to_uppercase()) {
                    return Err("所选项目含有 Windows 无法区分的同名路径".into());
                }
                if m.directory {
                    if let Some(children) = self.children.get(&m.path) {
                        for &child in children {
                            let name = self.members[child]
                                .path
                                .file_name()
                                .ok_or("无效的包内路径")?;
                            stack.push((child, out.join(name)));
                        }
                    }
                    plan.directories.push(out);
                } else {
                    plan.files.push((m, out));
                }
            }
        }
        Ok(plan)
    }
}

fn extract_seven(file: &Path, scratch: &Path, files: &[(&Member, PathBuf)]) -> Result<(), String> {
    for (m, relative) in files {
        let out = scratch.join(relative);
        fs::create_dir_all(out.parent().unwrap()).map_err(|e| e.to_string())?;
        let dest = File::create_new(&out).map_err(|e| e.to_string())?;
        run(seven("x")?
            .args(["-so", "-r-", "--"])
            .arg(file)
            .arg(&m.raw)
            .stdout(dest))?;
        if m.size
            .is_some_and(|s| out.metadata().map(|v| v.len()).ok() != Some(s))
        {
            return Err("解压后的文件长度不符".into());
        }
    }
    Ok(())
}

fn materialize(
    base: &Path,
    plan: &Extraction<'_>,
    fast: impl FnOnce(&Path) -> Result<(), bulk::Failure>,
    fallback: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<Scratch, String> {
    let mut scratch = Scratch::new(base)?;
    match fast(&scratch.0) {
        Ok(()) => {}
        Err(bulk::Failure::Unsupported) => {
            // A decoder may fail after writing some members. Never reopen or
            // remove individual files in a partially populated output tree.
            drop(scratch);
            scratch = Scratch::new(base)?;
            fallback(&scratch.0)?;
        }
        Err(bulk::Failure::Invalid(reason)) => return Err(reason),
    }
    for dir in &plan.directories {
        fs::create_dir_all(scratch.0.join(dir)).map_err(|e| e.to_string())?;
    }
    Ok(scratch)
}

fn zone_stream(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(":Zone.Identifier");
    name.into()
}
fn inherit_zone(file: &Path, scratch: &Path, files: &[(&Member, PathBuf)]) -> io::Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let mut marker = match File::open(zone_stream(file)) {
        Ok(marker) => marker,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                || matches!(
                    e.raw_os_error().map(|n| n as u32),
                    Some(ERROR_INVALID_NAME | ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
                ) =>
        {
            return Ok(())
        }
        Err(e) => return Err(e),
    };
    // A normal Zone.Identifier is a short INI stream. A large stream is copied
    // directly rather than allocating its claimed size.
    let mut short = Vec::new();
    let buffered = marker.metadata()?.len() <= 65536;
    if buffered {
        marker.read_to_end(&mut short)?;
    }
    for (_, path) in files {
        let mut dest = File::create_new(zone_stream(&scratch.join(path)))?;
        if buffered {
            dest.write_all(&short)?;
        } else {
            marker.rewind()?;
            io::copy(&mut marker, &mut dest)?;
        }
    }
    Ok(())
}
struct ExtractedFiles {
    scratch: Scratch,
    paths: Vec<PathBuf>,
}

pub fn extract(file: &Path, selected: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let files = extract_scoped(file, selected)?;
    // Clipboard recipients and external viewers can outlive their source.
    files.scratch.keep();
    Ok(files.paths)
}

fn extract_scoped(file: &Path, selected: &[PathBuf]) -> Result<ExtractedFiles, String> {
    let _read = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(file)
        .map_err(|e| e.to_string())?;
    let index = index(file, false)?;
    let plan = index.selection(file, selected)?;
    let scratch = materialize(
        &cache_dir()?,
        &plan,
        |root| {
            if plan.files.len() > 1 && bulk::available() {
                bulk::extract(file, root, &plan.files)
            } else {
                extract_seven(file, root, &plan.files).map_err(bulk::Failure::Invalid)
            }
        },
        |root| extract_seven(file, root, &plan.files),
    )?;
    inherit_zone(file, &scratch.0, &plan.files)
        .map_err(|e| format!("无法保留压缩包的 Windows 下载来源标记（{e}）"))?;
    for (member, relative) in &plan.files {
        if let Some(modified) = member.modified {
            let handle = OpenOptions::new()
                .write(true)
                .open(scratch.0.join(relative))
                .map_err(|e| e.to_string())?;
            handle.set_modified(modified).map_err(|e| e.to_string())?;
        }
    }
    let paths = plan.roots.iter().map(|root| scratch.0.join(root)).collect();
    Ok(ExtractedFiles { scratch, paths })
}

fn stage(source: &Path, target: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(format!(
            "请复制链接指向的实际文件或目录：{}",
            source.display()
        ));
    }
    if meta.is_dir() {
        fs::create_dir(target).map_err(|e| e.to_string())?;
        for child in fs::read_dir(source).map_err(|e| e.to_string())? {
            let child = child.map_err(|e| e.to_string())?;
            stage(&child.path(), &target.join(child.file_name()))?;
        }
    } else if fs::hard_link(source, target).is_err() {
        fs::copy(source, target).map_err(|e| e.to_string())?;
    }
    Ok(())
}
pub fn add(file: &Path, directory: &Path, paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("剪贴板中没有文件".into());
    }
    if !writable(file) {
        return Err("此格式仅支持读取，ZIP 和 7z 压缩包支持添加文件。".into());
    }
    let inner = directory.strip_prefix(file).map_err(|_| "无效的包内目录")?;
    if !inner.as_os_str().is_empty()
        && safe_relative(&inner.to_string_lossy()).as_deref() != Some(inner)
    {
        return Err("无效的包内目录".into());
    }
    let _writer = ArchiveWriter::acquire(file)?;
    let source_lock = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(file)
        .map_err(|e| e.to_string())?;
    let original = index(file, true)?;
    if original.encrypted {
        return Err("此压缩包已加密，请在 7-Zip 中输入密码后添加文件。".into());
    }
    if !original.contains_directory(inner) {
        return Err("目标包内目录已改变，请刷新后重试。".into());
    }
    let parent = file.parent().ok_or("找不到压缩包所在目录")?;
    let work = Scratch::new(parent)?;
    let tree = work.0.join("input");
    // At the archive root 7-Zip can read ordinary files from their own directory,
    // including a different drive, without first copying them into staging.
    let direct = paths[0].parent().filter(|base| {
        inner.as_os_str().is_empty()
            && paths.iter().all(|p| {
                p.parent() == Some(*base)
                    && fs::symlink_metadata(p).is_ok_and(|m| {
                        m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                    })
            })
    });
    if direct.is_none() {
        fs::create_dir_all(tree.join(inner)).map_err(|e| e.to_string())?;
    }
    let previous: HashSet<_> = original
        .members
        .iter()
        .map(|m| m.path.to_string_lossy().to_uppercase())
        .collect();
    let mut names = HashSet::new();
    let mut inputs = Vec::new();
    let archive_path = fs::canonicalize(file).map_err(|e| e.to_string())?;
    let work_path = fs::canonicalize(&work.0).map_err(|e| e.to_string())?;
    for path in paths {
        let name = path.file_name().ok_or("无法添加根目录")?;
        let member = inner.join(name);
        if member.to_str().and_then(safe_relative).as_deref() != Some(member.as_path()) {
            return Err(format!("文件名无法写入压缩包：{}", name.to_string_lossy()));
        }
        let key = member.to_string_lossy().to_uppercase();
        if previous.contains(&key) || !names.insert(key) {
            return Err(format!(
                "包内已有同名项目，请更改名称后添加：{}",
                name.to_string_lossy()
            ));
        }
        let real = fs::canonicalize(path).map_err(|e| e.to_string())?;
        if work_path.starts_with(&real) || real == archive_path {
            return Err("无法把压缩包本身或它的上级目录加入包内".into());
        }
        if direct.is_none() {
            stage(path, &tree.join(&member))?;
        }
        inputs.push(member);
    }
    let updated = work
        .0
        .join("updated")
        .with_extension(file.extension().unwrap());
    let mut update = OsString::from("-up1q1r2x2y2z2w2!");
    update.push(&updated);
    let mut cmd = seven("a")?;
    cmd.current_dir(direct.unwrap_or(&tree))
        .args(["-sse", "-y", "-bso0", "-u-"])
        .arg(update);
    let list = work.0.join("names.txt");
    let mut names = File::create_new(&list).map_err(|e| e.to_string())?;
    for path in &inputs {
        writeln!(names, "{}", path.to_str().ok_or("7-Zip 无法表示文件名")?)
            .map_err(|e| e.to_string())?;
    }
    drop(names);
    let mut include = OsString::from("-i@");
    include.push(&list);
    run(cmd.arg("-scsUTF-8").arg(include).arg("--").arg(file))?;
    // Keep writers out across the commit, while admitting ReplaceFileW's
    // DELETE access to the original. The staging handle prevented renames until now.
    let _commit_lock = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(file)
        .map_err(|e| e.to_string())?;
    drop(source_lock);
    let backup = work
        .0
        .join("original")
        .with_extension(file.extension().unwrap());
    if unsafe {
        ReplaceFileW(
            wide(file).as_ptr(),
            wide(&updated).as_ptr(),
            wide(&backup).as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(recover_replacement(
            file,
            &backup,
            work,
            io::Error::last_os_error(),
        ));
    }
    INDEXES.lock().unwrap().retain(|c| c.file != file);
    Ok(())
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn recover_replacement(file: &Path, backup: &Path, work: Scratch, error: io::Error) -> String {
    let has_original = file.try_exists();
    let has_backup = backup.try_exists();
    if matches!(has_original, Ok(false))
        && matches!(has_backup, Ok(true))
        && unsafe { MoveFileW(wide(backup).as_ptr(), wide(file).as_ptr()) } != 0
    {
        return format!("无法保存修改，已恢复原压缩包（{error}）。");
    }
    // 1176/1177 can leave one or both files renamed. Leave all recovery
    // material on disk whenever the original location cannot be established.
    if !matches!(has_original, Ok(true))
        || !matches!(has_backup, Ok(false))
        || matches!(
            error.raw_os_error().map(|n| n as u32),
            Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT | ERROR_UNABLE_TO_MOVE_REPLACEMENT_2)
        )
    {
        let message = format!(
            "无法完成压缩包替换（{error}）。恢复文件保存在 {}。",
            work.0.display()
        );
        work.keep();
        return message;
    }
    format!("无法保存压缩包（{error}）")
}

struct ArchiveWriter(HANDLE);
impl ArchiveWriter {
    fn acquire(path: &Path) -> Result<Self, String> {
        use std::hash::{Hash, Hasher};
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let canonical = fs::canonicalize(path).map_err(|e| e.to_string())?;
        let mut key = std::collections::hash_map::DefaultHasher::new();
        canonical.to_string_lossy().to_uppercase().hash(&mut key);
        let name = crate::app::wide(&format!("Local\\Locus.Archive.Writer.{:x}", key.finish()));
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if h.is_null() {
                return Err(io::Error::last_os_error().to_string());
            }
            match WaitForSingleObject(h, 0) {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(h)),
                _ => {
                    CloseHandle(h);
                    Err("另一个窗口正在修改此压缩包，请稍后重试。".into())
                }
            }
        }
    }
}
impl Drop for ArchiveWriter {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Threading::ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

mod bulk;
mod drag;
pub(crate) use drag::DragExport;

#[cfg(test)]
mod integrity_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn selection_walks_only_the_chosen_roots_and_retry_starts_in_a_new_directory() {
        let data =
            b"Path = a\\b\\one\nSize = 3\n\nPath = a\\two\nSize = 3\n\nPath = outside\nSize = 3\n";
        let index = Index::parse(data).unwrap();
        let tmp = Scratch::new(&std::env::temp_dir()).unwrap();
        let archive = tmp.0.join("fixture.zip");
        fs::write(&archive, b"fixture").unwrap();
        let zone = b"[ZoneTransfer]\r\nZoneId=3\r\n";
        fs::write(zone_stream(&archive), zone).unwrap();
        let outside = tmp.0.join("unrelated.txt");
        fs::write(&outside, b"untouched").unwrap();
        let plan = index
            .selection(&archive, &[archive.join("a"), archive.join("a/b/one")])
            .unwrap();
        assert_eq!(plan.roots, vec![PathBuf::from("a")]);
        assert_eq!(plan.files.len(), 2);
        let attempted = RefCell::new(PathBuf::new());
        let complete = materialize(
            &tmp.0,
            &plan,
            |root| {
                attempted.replace(root.to_owned());
                let (_, path) = &plan.files[0];
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"partial").unwrap();
                Err(bulk::Failure::Unsupported)
            },
            |root| {
                assert_ne!(root, attempted.borrow().as_path());
                assert!(!attempted.borrow().exists());
                for (_, path) in &plan.files {
                    let path = root.join(path);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    File::create_new(path).unwrap().write_all(b"new").unwrap();
                }
                Ok(())
            },
        )
        .unwrap();
        inherit_zone(&archive, &complete.0, &plan.files).unwrap();
        for (_, path) in &plan.files {
            let path = complete.0.join(path);
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert_eq!(fs::read(zone_stream(&path)).unwrap(), zone);
        }
        assert_eq!(fs::read(outside).unwrap(), b"untouched");
        let error = materialize(
            &tmp.0,
            &plan,
            |_| Err(bulk::Failure::Invalid("not a regular file".into())),
            |_| panic!("an invalid member must not reach the fallback"),
        );
        assert!(matches!(error,Err(ref e) if e=="not a regular file"));
    }

    #[test]
    fn partial_replacement_recovers_without_overwriting_an_existing_file() {
        let tmp = Scratch::new(&std::env::temp_dir()).unwrap();
        let original = tmp.0.join("user.zip");
        let error = || io::Error::from_raw_os_error(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 as i32);
        let work = Scratch::new(&tmp.0).unwrap();
        let backup = work.0.join("original.zip");
        fs::write(&backup, b"old").unwrap();
        let message = recover_replacement(&original, &backup, work, error());
        assert!(message.contains("已恢复"));
        assert_eq!(fs::read(&original).unwrap(), b"old");
        let work = Scratch::new(&tmp.0).unwrap();
        let backup = work.0.join("original.zip");
        let updated = work.0.join("updated.zip");
        fs::write(&backup, b"backup").unwrap();
        fs::write(&updated, b"new").unwrap();
        let message = recover_replacement(&original, &backup, work, error());
        assert!(message.contains("恢复文件保存在"));
        assert_eq!(fs::read(original).unwrap(), b"old");
        assert_eq!(fs::read(backup).unwrap(), b"backup");
        assert_eq!(fs::read(updated).unwrap(), b"new");
    }

    #[test]
    #[ignore = "requires installed 7-Zip"]
    fn adding_to_encrypted_zip_or_seven_zip_preserves_the_original_bytes() {
        let tmp = Scratch::new(&std::env::temp_dir()).unwrap();
        let source = tmp.0.join("private.txt");
        fs::write(&source, b"private fixture").unwrap();
        let extra = tmp.0.join("extra.txt");
        fs::write(&extra, b"must not be added").unwrap();
        for ext in ["zip", "7z"] {
            let archive = tmp.0.join(format!("protected.{ext}"));
            run(seven("a")
                .unwrap()
                .current_dir(&tmp.0)
                .args(["-pfixture-password", "--"])
                .arg(&archive)
                .arg("private.txt"))
            .unwrap();
            let bytes = fs::read(&archive).unwrap();
            let error = add(&archive, &archive, std::slice::from_ref(&extra)).unwrap_err();
            assert!(error.contains("已加密"), "{error}");
            assert_eq!(fs::read(archive).unwrap(), bytes);
        }
    }
}
#[cfg(test)]
mod tests;
