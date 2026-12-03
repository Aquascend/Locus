// The libarchive reader shipped with Windows tar streams a folder selection in
// one pass. Locus owns every output handle; only regular file bytes are copied.
use super::*;
use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

type Handle = *mut c_void;
struct Api {
    new: unsafe extern "C" fn() -> Handle,
    filters: unsafe extern "C" fn(Handle) -> i32,
    formats: unsafe extern "C" fn(Handle) -> i32,
    open: unsafe extern "C" fn(Handle, *const u16, usize) -> i32,
    next: unsafe extern "C" fn(Handle, *mut Handle) -> i32,
    name: unsafe extern "C" fn(Handle) -> *const u16,
    kind: unsafe extern "C" fn(Handle) -> u32,
    hard_link: unsafe extern "C" fn(Handle) -> *const u16,
    read: unsafe extern "C" fn(Handle, *mut c_void, usize) -> isize,
    free: unsafe extern "C" fn(Handle) -> i32,
}
fn api() -> Option<&'static Api> {
    static LIB: OnceLock<Option<Api>> = OnceLock::new();
    LIB.get_or_init(|| unsafe {
        let lib = LoadLibraryExW(
            w!("archiveint.dll"),
            ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if lib.is_null() {
            return None;
        }
        macro_rules! proc {
            ($name:literal) => {
                std::mem::transmute(GetProcAddress(lib, concat!($name, "\0").as_ptr())?)
            };
        }
        Some(Api {
            new: proc!("archive_read_new"),
            filters: proc!("archive_read_support_filter_all"),
            formats: proc!("archive_read_support_format_all"),
            open: proc!("archive_read_open_filename_w"),
            next: proc!("archive_read_next_header"),
            name: proc!("archive_entry_pathname_w"),
            kind: proc!("archive_entry_filetype"),
            hard_link: proc!("archive_entry_hardlink_w"),
            read: proc!("archive_read_data"),
            free: proc!("archive_read_free"),
        })
    })
    .as_ref()
}
pub(super) fn available() -> bool {
    api().is_some()
}
struct Reader<'a>(Handle, &'a Api);
impl Drop for Reader<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.1.free)(self.0);
        }
    }
}
pub(super) enum Failure {
    Unsupported,
    Invalid(String),
}
impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Invalid(error.to_string())
    }
}
pub(super) fn extract(
    file: &Path,
    root: &Path,
    files: &[(&Member, PathBuf)],
) -> Result<(), Failure> {
    let api = api().ok_or(Failure::Unsupported)?;
    let mut pending: HashMap<_, _> = files
        .iter()
        .map(|(m, out)| (m.path.as_path(), (*m, out)))
        .collect();
    let wide: Vec<_> = file.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let h = (api.new)();
        if h.is_null() {
            return Err(Failure::Unsupported);
        }
        let _reader = Reader(h, api);
        (api.filters)(h);
        (api.formats)(h);
        if (api.open)(h, wide.as_ptr(), 131072) < 0 {
            return Err(Failure::Unsupported);
        }
        let mut buffer = vec![0u8; 131072];
        while !pending.is_empty() {
            let mut entry = ptr::null_mut();
            let status = (api.next)(h, &mut entry);
            if status == 1 {
                break;
            }
            if status < 0 || entry.is_null() {
                return Err(Failure::Unsupported);
            }
            let name = (api.name)(entry);
            if name.is_null() {
                continue;
            }
            let mut len = 0;
            while *name.add(len) != 0 {
                len += 1;
            }
            let Some(relative) = safe_relative(&String::from_utf16_lossy(
                std::slice::from_raw_parts(name, len),
            )) else {
                continue;
            };
            let Some((m, out)) = pending.remove(relative.as_path()) else {
                continue;
            };
            if (api.kind)(entry) & 0o170000 != 0o100000 || !(api.hard_link)(entry).is_null() {
                return Err(Failure::Invalid("此项目不是普通文件".into()));
            }
            let out = root.join(out);
            fs::create_dir_all(out.parent().unwrap())?;
            let mut dst = File::create_new(&out)?;
            let mut written = 0u64;
            loop {
                let n = (api.read)(h, buffer.as_mut_ptr().cast(), buffer.len());
                if n < 0 {
                    return Err(Failure::Unsupported);
                }
                if n == 0 {
                    break;
                }
                dst.write_all(&buffer[..n as usize])?;
                written += n as u64;
            }
            if m.size.is_some_and(|expected| expected != written) {
                return Err(Failure::Invalid("解压后的文件长度不符".into()));
            }
        }
    }
    if pending.is_empty() {
        Ok(())
    } else {
        Err(Failure::Unsupported)
    }
}
