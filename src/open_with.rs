//! "Open with" candidates read straight from the registry. No Shell COM is
//! involved, so building the submenu stays as cheap as the rest of the menu.
use std::{
    collections::HashSet,
    os::windows::ffi::OsStrExt,
    path::Path,
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::ERROR_SUCCESS,
        System::Registry::{
            RegCloseKey, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, HKEY,
            HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ,
        },
        UI::{
            Shell::{ShellExecuteW, SHLoadIndirectString},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
};

#[derive(Clone, Debug)]
pub struct App {
    pub name: String,
    pub command: String,
}

const MAX_APPS: usize = 8;

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn open(root: HKEY, sub: &str) -> Option<Key> {
    let mut handle = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(root, PCWSTR(wide(sub).as_ptr()), None, KEY_READ, &mut handle)
    };
    (status == ERROR_SUCCESS).then_some(Key(handle))
}

fn value(key: &Key, name: &str) -> Option<String> {
    let name = wide(name);
    let mut len = 0u32;
    let mut kind = Default::default();
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut len),
        )
    };
    if status != ERROR_SUCCESS || len == 0 || len % 2 != 0 {
        return None;
    }
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        return None;
    }
    let mut bytes = vec![0u8; len as usize];
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            Some(bytes.as_mut_ptr()),
            Some(&mut len),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let units: Vec<u16> = bytes[..len as usize]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..end]);
    Some(if kind == REG_EXPAND_SZ {
        expand(&text)
    } else {
        text
    })
}

fn value_names(key: &Key) -> Vec<String> {
    let mut names = Vec::new();
    for index in 0..64 {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                Some(windows::core::PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    names
}

/// Expand %VAR% without pulling in another Win32 feature; unknown names stay.
fn expand(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(replacement) => out.push_str(&replacement),
                    Err(_) => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn friendly_name(key: &Key) -> Option<String> {
    let raw = value(key, "FriendlyAppName")?;
    if !raw.starts_with('@') {
        return Some(raw);
    }
    let mut buffer = [0u16; 512];
    unsafe { SHLoadIndirectString(PCWSTR(wide(&raw).as_ptr()), &mut buffer, None) }.ok()?;
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    (end > 0).then(|| String::from_utf16_lossy(&buffer[..end]))
}

fn command_of(key: &Key) -> Option<String> {
    let command = open(key.0, "shell\\open\\command")?;
    let text = value(&command, "")?;
    let text = text.trim().to_string();
    // UWP entries and protocol stubs cannot be launched with a file argument.
    (!text.is_empty() && !text.contains("shell:AppsFolder")).then_some(text)
}

fn exe_of(command: &str) -> String {
    let rest = command.trim_start();
    let exe = if let Some(stripped) = rest.strip_prefix('"') {
        stripped.split('"').next().unwrap_or("")
    } else {
        rest.split_whitespace().next().unwrap_or("")
    };
    expand(exe).to_ascii_lowercase()
}

fn push_app(apps: &mut Vec<App>, seen: &mut HashSet<String>, name: String, command: String) {
    if apps.len() >= MAX_APPS {
        return;
    }
    let exe = exe_of(&command);
    if exe.is_empty() || !seen.insert(exe) {
        return;
    }
    apps.push(App { name, command });
}

fn from_exe(apps: &mut Vec<App>, seen: &mut HashSet<String>, exe: &str) {
    let Some(key) = open(HKEY_CLASSES_ROOT, &format!("Applications\\{exe}")) else {
        return;
    };
    let Some(command) = command_of(&key) else {
        return;
    };
    let name = friendly_name(&key)
        .or_else(|| value(&key, ""))
        .unwrap_or_else(|| exe.trim_end_matches(".exe").to_string());
    push_app(apps, seen, name, command);
}

fn from_progid(apps: &mut Vec<App>, seen: &mut HashSet<String>, progid: &str) {
    if progid.is_empty() {
        return;
    }
    let Some(key) = open(HKEY_CLASSES_ROOT, progid) else {
        return;
    };
    let Some(command) = command_of(&key) else {
        return;
    };
    let name = friendly_name(&key)
        .or_else(|| value(&key, ""))
        .unwrap_or_else(|| progid.to_string());
    push_app(apps, seen, name, command);
}

pub fn apps_for(path: &Path) -> Vec<App> {
    let extension = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()).to_ascii_lowercase())
        .unwrap_or_default();
    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    let file_exts = format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\{extension}"
    );
    if let Some(list) = open(HKEY_CURRENT_USER, &format!("{file_exts}\\OpenWithList")) {
        let order = value(&list, "MRUList").unwrap_or_default();
        let letters: Vec<char> = if order.is_empty() {
            ('a'..='z').collect()
        } else {
            order.chars().collect()
        };
        for letter in letters {
            if let Some(exe) = value(&list, &letter.to_string()) {
                from_exe(&mut apps, &mut seen, &exe);
            }
        }
    }
    for root in [HKEY_CURRENT_USER, HKEY_CLASSES_ROOT] {
        let sub = match root {
            HKEY_CURRENT_USER => format!("{file_exts}\\OpenWithProgids"),
            _ => format!("{extension}\\OpenWithProgids"),
        };
        if let Some(progids) = open(root, &sub) {
            for progid in value_names(&progids) {
                from_progid(&mut apps, &mut seen, &progid);
            }
        }
    }
    if let Some(ext_key) = open(HKEY_CLASSES_ROOT, &extension) {
        if let Some(progid) = value(&ext_key, "") {
            from_progid(&mut apps, &mut seen, &progid);
        }
    }
    apps
}

fn quote_path(path: &Path) -> Vec<u16> {
    let mut units = vec![u16::from(b'"')];
    units.extend(path.as_os_str().encode_wide());
    units.push(u16::from(b'"'));
    units
}

/// Split a registered open command into executable and arguments, substituting
/// the selected file for %1/%L (or appending it when the template has none).
pub fn command_line(command: &str, path: &Path) -> (Vec<u16>, Vec<u16>) {
    let command = expand(command.trim());
    let (exe, rest) = if let Some(stripped) = command.strip_prefix('"') {
        match stripped.find('"') {
            Some(end) => (&stripped[..end], stripped[end + 1..].trim_start()),
            None => (stripped, ""),
        }
    } else {
        match command.find(char::is_whitespace) {
            Some(at) => (&command[..at], command[at..].trim_start()),
            None => (command.as_str(), ""),
        }
    };
    let quoted = quote_path(path);
    let mut args = Vec::new();
    let mut substituted = false;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 1 < bytes.len()
            && (bytes[i + 1] == b'1' || bytes[i + 1] == b'L')
        {
            // A template like "%1" already quotes the slot; adding our own
            // quotes there would hand the program a doubly-quoted path.
            if args.last() == Some(&u16::from(b'"')) && bytes.get(i + 2) == Some(&b'"') {
                args.extend(path.as_os_str().encode_wide());
            } else {
                args.extend_from_slice(&quoted);
            }
            substituted = true;
            i += 2;
        } else {
            // Templates are ASCII command lines; keep any UTF-16 pair intact.
            let ch_len = utf8_len(bytes[i]);
            let ch = &rest[i..i + ch_len];
            args.extend(ch.encode_utf16());
            i += ch_len;
        }
    }
    if !substituted {
        if !args.is_empty() {
            args.push(u16::from(b' '));
        }
        args.extend_from_slice(&quoted);
    }
    args.push(0);
    (wide(exe), args)
}

fn utf8_len(byte: u8) -> usize {
    match byte {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

pub fn launch(command: &str, path: &Path) -> Result<(), String> {
    let (exe, args) = command_line(command, path);
    if exe.len() <= 1 {
        return Err("这个打开方式没有注册可用的程序路径".into());
    }
    let directory: Vec<_> = path
        .parent()
        .map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect())
        .unwrap_or_else(|| vec![0]);
    let result = unsafe {
        ShellExecuteW(
            None,
            windows::core::w!("open"),
            PCWSTR(exe.as_ptr()),
            PCWSTR(args.as_ptr()),
            PCWSTR(directory.as_ptr()),
            SW_SHOWNORMAL,
        )
    }
    .0 as isize;
    if result > 32 {
        Ok(())
    } else {
        Err(format!(
            "无法用此程序打开 {}（Windows Shell 错误 {result}）",
            path.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_templates_substitute_quoted_paths_and_expand_variables() {
        let path = Path::new(r"C:\资料\我的 文件🎵.txt");
        let (exe, args) = command_line(
            "\"%SystemRoot%\\system32\\NOTEPAD.EXE\" \"%1\"",
            path,
        );
        let exe = String::from_utf16_lossy(&exe[..exe.len() - 1]);
        assert!(exe.to_ascii_lowercase().ends_with("system32\\notepad.exe"));
        assert!(!exe.contains('%'));
        let args = String::from_utf16_lossy(&args[..args.len() - 1]);
        assert_eq!(args, format!("\"{}\"", path.display()));

        let (_, args) = command_line(r"C:\Tools\viewer.exe /page %L", path);
        let args = String::from_utf16_lossy(&args[..args.len() - 1]);
        assert_eq!(args, format!("/page \"{}\"", path.display()));

        let (exe, args) = command_line(r"C:\Tools\viewer.exe", path);
        assert_eq!(String::from_utf16_lossy(&exe[..exe.len() - 1]), r"C:\Tools\viewer.exe");
        assert_eq!(
            String::from_utf16_lossy(&args[..args.len() - 1]),
            format!("\"{}\"", path.display())
        );
        assert_eq!(expand("%LOCUS_MISSING_VAR%\\x"), "%LOCUS_MISSING_VAR%\\x");
    }

    #[test]
    fn registered_open_with_candidates_resolve_their_display_names() {
        use windows::Win32::System::Registry::{
            RegCreateKeyExW, RegDeleteKeyW, RegSetValueExW, KEY_WRITE, REG_OPTION_NON_VOLATILE,
        };
        // A private extension keeps this test away from the user's real associations.
        let ext = ".locusqa";
        let create = |sub: &str| unsafe {
            let mut handle = HKEY::default();
            assert_eq!(
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(wide(sub).as_ptr()),
                    None,
                    PCWSTR::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    None,
                    &mut handle,
                    None,
                ),
                ERROR_SUCCESS
            );
            handle
        };
        let set = |handle: HKEY, name: &str, text: &str| {
            let bytes: Vec<u8> = wide(text).iter().flat_map(|c| c.to_le_bytes()).collect();
            unsafe {
                assert_eq!(
                    RegSetValueExW(handle, PCWSTR(wide(name).as_ptr()), None, REG_SZ, Some(&bytes)),
                    ERROR_SUCCESS
                );
            }
        };
        // Per-user classes merge into HKCR, where apps_for looks applications up.
        let classes = create("Software\\Classes\\Applications\\locus-qa-viewer.exe");
        set(classes, "FriendlyAppName", "Locus 测试查看器");
        let class_command =
            create(&format!("Software\\Classes\\Applications\\locus-qa-viewer.exe\\shell\\open\\command"));
        set(class_command, "", "\"C:\\LocusQA\\viewer.exe\" \"%1\"");
        let list = create(&format!(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\{ext}\\OpenWithList"
        ));
        set(list, "a", "locus-qa-viewer.exe");
        set(list, "MRUList", "a");
        unsafe {
            let _ = RegCloseKey(class_command);
            let _ = RegCloseKey(classes);
            let _ = RegCloseKey(list);
        }
        let apps = apps_for(Path::new(r"C:\temp\sample.locusqa"));
        let found = apps.iter().find(|app| app.name == "Locus 测试查看器");
        assert!(found.is_some(), "{apps:?}");
        assert_eq!(found.unwrap().command, "\"C:\\LocusQA\\viewer.exe\" \"%1\"");
        // Remove every created key, deepest first.
        for sub in [
            "Software\\Classes\\Applications\\locus-qa-viewer.exe\\shell\\open\\command".to_string(),
            "Software\\Classes\\Applications\\locus-qa-viewer.exe\\shell\\open".to_string(),
            "Software\\Classes\\Applications\\locus-qa-viewer.exe\\shell".to_string(),
            "Software\\Classes\\Applications\\locus-qa-viewer.exe".to_string(),
            format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\{ext}\\OpenWithList"),
            format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\{ext}"),
        ] {
            unsafe {
                let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(wide(&sub).as_ptr()));
            }
        }
    }
}