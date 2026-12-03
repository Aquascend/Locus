use crate::file_menu::Context;
use std::{
    collections::BTreeMap,
    ptr::{null, null_mut},
    sync::OnceLock,
};
use windows_sys::Win32::{Foundation::*, System::Registry::*};

pub const SEVEN_ZIP: &str = "{23170F69-40C1-278A-1000-000100020000}";
const FILES: u8 = 1;
const FOLDERS: u8 = 2;
const BACKGROUND: u8 = 4;

pub struct Extension {
    pub id: String,
    pub name: String,
    scopes: u8,
}
impl Extension {
    pub fn applies(&self, ctx: Context) -> bool {
        if ctx.count == 0 {
            return ctx.has_directory && self.scopes & BACKGROUND != 0;
        }
        let required = if ctx.all_files {
            FILES
        } else if ctx.all_folders {
            FOLDERS
        } else {
            FILES | FOLDERS
        };
        self.scopes & required == required
    }
}

fn string(key: &str) -> Option<String> {
    let key = crate::app::wide(key);
    let mut bytes = 0;
    unsafe {
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
        if RegGetValueW(
            HKEY_CLASSES_ROOT,
            key.as_ptr(),
            null(),
            flags,
            null_mut(),
            null_mut(),
            &mut bytes,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let mut value = vec![0u16; (bytes as usize).div_ceil(2)];
        if RegGetValueW(
            HKEY_CLASSES_ROOT,
            key.as_ptr(),
            null(),
            flags,
            null_mut(),
            value.as_mut_ptr().cast(),
            &mut bytes,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let len = value.iter().position(|&u| u == 0).unwrap_or(value.len());
        Some(String::from_utf16_lossy(&value[..len]))
    }
}

pub(crate) fn class_for(path: Option<&std::path::Path>) -> String {
    match path {
        None => r"Directory\Background".into(),
        Some(p) if p.is_dir() => "Directory".into(),
        Some(p) => p
            .extension()
            .and_then(|ext| string(&format!(".{}", ext.to_string_lossy())))
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| "*".into()),
    }
}

fn blocked(id: &str) -> bool {
    let id = crate::app::wide(id);
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .any(|hive| unsafe {
            RegGetValueW(
                hive,
                windows_sys::core::w!(
                    "Software\\Microsoft\\Windows\\CurrentVersion\\Shell Extensions\\Blocked"
                ),
                id.as_ptr(),
                RRF_RT_ANY,
                null_mut(),
                null_mut(),
                null_mut(),
            ) == ERROR_SUCCESS
        })
}

fn discover() -> Vec<Extension> {
    let mut items = BTreeMap::<String, Extension>::new();
    let windows = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let windows = format!("{}\\", windows.trim_end_matches('\\').to_lowercase());
    for (class, scope) in [
        ("*", FILES),
        ("Directory", FOLDERS),
        ("Folder", FOLDERS),
        ("AllFilesystemObjects", FILES | FOLDERS),
        (r"Directory\Background", BACKGROUND),
    ] {
        let path = format!(r"{class}\shellex\ContextMenuHandlers");
        let mut key = null_mut();
        unsafe {
            if RegOpenKeyExW(
                HKEY_CLASSES_ROOT,
                crate::app::wide(&path).as_ptr(),
                0,
                KEY_ENUMERATE_SUB_KEYS,
                &mut key,
            ) != ERROR_SUCCESS
            {
                continue;
            }
            let mut buf = [0u16; 256];
            for index in 0.. {
                let mut len = buf.len() as u32;
                if RegEnumKeyExW(
                    key,
                    index,
                    buf.as_mut_ptr(),
                    &mut len,
                    null(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                ) != ERROR_SUCCESS
                {
                    break;
                }
                let name = String::from_utf16_lossy(&buf[..len as usize]);
                let id = string(&format!(r"{path}\{name}"))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| name.clone())
                    .to_ascii_uppercase();
                if !id.starts_with('{') || id.len() != 38 {
                    continue;
                }
                if let Some(ext) = items.get_mut(&id) {
                    ext.scopes |= scope;
                    continue;
                }
                let clsid = format!(r"CLSID\{id}");
                let Some(dll) = string(&format!(r"{clsid}\InprocServer32")) else {
                    continue;
                };
                let dll = dll.trim_matches('"');
                if !std::path::Path::new(dll).is_absolute()
                    || dll.to_lowercase().starts_with(&windows)
                    || blocked(&id)
                {
                    continue;
                }
                let name = if name.starts_with('{') {
                    string(&clsid).filter(|s| !s.is_empty()).unwrap_or_else(|| {
                        std::path::Path::new(dll)
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned()
                    })
                } else {
                    name.trim().to_owned()
                };
                items.insert(
                    id.clone(),
                    Extension {
                        id,
                        name,
                        scopes: scope,
                    },
                );
            }
            RegCloseKey(key);
        }
    }
    let mut found: Vec<_> = items.into_values().collect();
    found.sort_by_cached_key(|ext| (ext.id != SEVEN_ZIP, ext.name.to_lowercase()));
    found
}

/// Registry metadata is shared by all windows. Extension DLLs are activated
/// only when their own menu is requested.
pub fn installed() -> &'static [Extension] {
    static CACHE: OnceLock<Vec<Extension>> = OnceLock::new();
    CACHE.get_or_init(discover)
}
