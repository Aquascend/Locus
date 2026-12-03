use std::{
    num::NonZeroU64,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::Storage::FileSystem::*;

/// File enumeration and Everything both already supply UTC Windows file times.
/// Keep unknown values compact and defer timezone conversion until display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileDetails {
    pub created: Option<NonZeroU64>,
    pub accessed: Option<NonZeroU64>,
    pub attributes: Option<u32>,
}

const UNIX_FILETIME: u64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: u64 = 10_000_000;

pub fn file_ticks(raw: u64) -> Option<NonZeroU64> {
    NonZeroU64::new(raw).filter(|ticks| ticks.get() <= i64::MAX as u64)
}

pub fn from_filetime(raw: u64) -> Option<SystemTime> {
    let ticks = file_ticks(raw)?.get();
    let delta = ticks.abs_diff(UNIX_FILETIME);
    let elapsed = Duration::new(
        delta / TICKS_PER_SECOND,
        (delta % TICKS_PER_SECOND) as u32 * 100,
    );
    if ticks >= UNIX_FILETIME {
        UNIX_EPOCH.checked_add(elapsed)
    } else {
        UNIX_EPOCH.checked_sub(elapsed)
    }
}

pub fn to_filetime(time: SystemTime) -> Option<NonZeroU64> {
    let epoch = UNIX_EPOCH.checked_sub(Duration::from_secs(UNIX_FILETIME / TICKS_PER_SECOND))?;
    file_ticks(u64::try_from(time.duration_since(epoch).ok()?.as_nanos() / 100).ok()?)
}

pub fn attribute_label(bits: u32) -> std::borrow::Cow<'static, str> {
    let names = [
        (FILE_ATTRIBUTE_DIRECTORY, "目录"),
        (FILE_ATTRIBUTE_READONLY, "只读"),
        (FILE_ATTRIBUTE_HIDDEN, "隐藏"),
        (FILE_ATTRIBUTE_SYSTEM, "系统"),
        (FILE_ATTRIBUTE_ARCHIVE, "存档"),
        (FILE_ATTRIBUTE_REPARSE_POINT, "重解析点"),
        (FILE_ATTRIBUTE_COMPRESSED, "已压缩"),
        (FILE_ATTRIBUTE_ENCRYPTED, "已加密"),
        (FILE_ATTRIBUTE_SPARSE_FILE, "稀疏"),
        (FILE_ATTRIBUTE_TEMPORARY, "临时"),
        (FILE_ATTRIBUTE_OFFLINE, "脱机"),
        (FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, "未索引"),
    ];
    if bits == 0 || bits == FILE_ATTRIBUTE_NORMAL {
        return "普通".into();
    }
    if let Some((_, label)) = names.iter().find(|(flag, _)| *flag == bits) {
        return (*label).into();
    }
    let mut labels = String::new();
    let mut other = bits & !FILE_ATTRIBUTE_NORMAL;
    for (flag, name) in names {
        if bits & flag != 0 {
            if !labels.is_empty() {
                labels.push_str(" · ");
            }
            labels.push_str(name);
            other &= !flag;
        }
    }
    if other != 0 {
        if !labels.is_empty() {
            labels.push_str(" · ");
        }
        use std::fmt::Write;
        let _ = write!(labels, "0x{other:X}");
    }
    labels.into()
}
