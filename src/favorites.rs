use std::{
    cmp::Ordering,
    ffi::OsString,
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Globalization::{CompareStringOrdinal, CSTR_EQUAL},
        System::{Registry::*, Threading::*},
        UI::WindowsAndMessaging::WM_APP,
    },
};

pub const CHANGED: u32 = WM_APP + 10;
const KEY: *const u16 = w!("Software\\Locus");
const VALUE: *const u16 = w!("FavoriteFolders");

fn comparison_path(path: &Path) -> Vec<u16> {
    let mut canonical = PathBuf::new();
    for part in path.components() {
        if let Component::Prefix(prefix) = part {
            match prefix.kind() {
                Prefix::VerbatimDisk(letter) => {
                    canonical.push(format!("{}:", letter as char));
                    continue;
                }
                Prefix::VerbatimUNC(server, share) => {
                    let mut unc = OsString::from(r"\\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    canonical.push(unc);
                    continue;
                }
                _ => {}
            }
        }
        canonical.push(part.as_os_str());
    }
    canonical.as_os_str().encode_wide().collect()
}

fn position(folders: &[PathBuf], path: &Path) -> Option<usize> {
    let key = comparison_path(path);
    folders.iter().position(|folder| {
        if folder == path {
            return true;
        }
        let other = comparison_path(folder);
        compare(&key, &other) == Ordering::Equal
    })
}

fn compare(a: &[u16], b: &[u16]) -> Ordering {
    let result =
        unsafe { CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) };
    if result == 0 {
        a.cmp(b)
    } else {
        result.cmp(&CSTR_EQUAL)
    }
}

pub struct Favorites {
    pub paths: Vec<PathBuf>,
    keys: Vec<Vec<u16>>,
}
impl Favorites {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let mut keys: Vec<_> = paths.iter().map(|path| comparison_path(path)).collect();
        keys.sort_unstable_by(|a, b| compare(a, b));
        Self { paths, keys }
    }
    pub fn contains(&self, path: &Path) -> bool {
        if self.keys.is_empty() {
            return false;
        }
        let key = comparison_path(path);
        self.keys
            .binary_search_by(|other| compare(other, &key))
            .is_ok()
    }
}

fn encode(folders: &[PathBuf]) -> Vec<u16> {
    let mut units = Vec::new();
    for folder in folders {
        units.extend(folder.as_os_str().encode_wide());
        units.push(0);
    }
    if units.is_empty() {
        units.push(0);
    }
    units.push(0);
    units
}

fn decode(units: &[u16]) -> Vec<PathBuf> {
    units
        .split(|&c| c == 0)
        .take_while(|s| !s.is_empty())
        .map(|s| PathBuf::from(OsString::from_wide(s)))
        .filter(|p| p.is_absolute())
        .collect()
}

fn read_value(key: *const u16) -> io::Result<Vec<PathBuf>> {
    let mut buffer = vec![0u16; 256];
    loop {
        let mut bytes = size_of_val(buffer.as_slice()) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key,
                VALUE,
                RRF_RT_REG_MULTI_SZ,
                null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        match status {
            ERROR_SUCCESS => return Ok(decode(&buffer[..bytes as usize / 2])),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(vec![]),
            ERROR_MORE_DATA => buffer.resize((bytes as usize).div_ceil(2).max(buffer.len() + 1), 0),
            e => return Err(io::Error::from_raw_os_error(e as i32)),
        }
    }
}

pub fn load() -> io::Result<Vec<PathBuf>> {
    read_value(KEY)
}

// Serialize read/modify/write across Locus windows and processes. An abandoned
// mutex is recoverable because Windows replaces a registry value atomically.
struct Writer(HANDLE);
impl Writer {
    fn acquire() -> io::Result<Self> {
        unsafe {
            let handle = CreateMutexW(null(), 0, w!("Local\\Locus.FavoriteFolders.Writer"));
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let result = WaitForSingleObject(handle, 250);
            if matches!(result, WAIT_OBJECT_0 | WAIT_ABANDONED) {
                return Ok(Self(handle));
            }
            let err = if result == WAIT_TIMEOUT {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "另一个窗口正在保存喜欢列表，请重试",
                )
            } else {
                io::Error::last_os_error()
            };
            CloseHandle(handle);
            Err(err)
        }
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

fn update(key: *const u16, path: &Path, wanted: bool) -> io::Result<Vec<PathBuf>> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "需要完整的文件夹路径",
        ));
    }
    let _writer = Writer::acquire()?;
    let mut folders = read_value(key)?;
    match (position(&folders, path), wanted) {
        (None, true) => folders.push(path.to_owned()),
        (Some(at), false) => {
            folders.remove(at);
        }
        _ => return Ok(folders),
    }
    let units = encode(&folders);
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key,
            VALUE,
            REG_MULTI_SZ,
            units.as_ptr().cast(),
            size_of_val(units.as_slice()) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(folders)
}

pub fn set(path: &Path, wanted: bool) -> io::Result<Vec<PathBuf>> {
    update(KEY, path, wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_paths_and_unicode_survive_registry_encoding() {
        let mut invalid: Vec<u16> = r"D:\音乐\".encode_utf16().collect();
        invalid.push(0xd800);
        let folders = vec![
            PathBuf::from(r"D:\设计\Étude"),
            PathBuf::from(r"\\server\share\图像"),
            PathBuf::from(OsString::from_wide(&invalid)),
        ];
        assert_eq!(decode(&encode(&folders)), folders);
        let indexed = Favorites::new(folders);
        assert!(indexed.contains(Path::new(r"\\?\D:\设计\étude")));
        assert!(indexed.contains(Path::new(r"\\?\UNC\SERVER\share\图像\")));
        assert!(!indexed.contains(Path::new(r"D:\设计\Étude2")));
        assert_eq!(encode(&[]), [0, 0]);
    }

    #[test]
    #[ignore = "requires write access to a private HKCU test key"]
    fn independent_writers_merge_additions_and_remove_by_windows_path() {
        struct PrivateKey(Vec<u16>);
        impl Drop for PrivateKey {
            fn drop(&mut self) {
                unsafe {
                    RegDeleteKeyW(HKEY_CURRENT_USER, self.0.as_ptr());
                }
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!(
            r"Software\Locus.FavoritesTest.{}.{}",
            std::process::id(),
            stamp
        );
        let key = PrivateKey(name.encode_utf16().chain(Some(0)).collect());
        let a = PathBuf::from(r"D:\设计\Étude");
        let b = PathBuf::from(r"\\Server\Share\音乐");
        assert!(read_value(key.0.as_ptr()).unwrap().is_empty());
        std::thread::scope(|scope| {
            for path in [&a, &b] {
                let key = &key.0;
                scope.spawn(move || update(key.as_ptr(), path, true).unwrap());
            }
        });
        let original = read_value(key.0.as_ptr()).unwrap();
        assert_eq!(original.len(), 2);
        let equivalent = Path::new(r"\\?\D:\设计\étude");
        assert_eq!(update(key.0.as_ptr(), equivalent, true).unwrap(), original);
        assert_eq!(
            update(key.0.as_ptr(), equivalent, false).unwrap(),
            [b.clone()]
        );
        assert_eq!(read_value(key.0.as_ptr()).unwrap(), [b]);
    }
}
