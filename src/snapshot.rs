use crate::{
    model::{self, Entry, RecencyScale},
    session::{Reader, Writer, MAX_PREVIEW_BYTES},
};
use std::{
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DIRECTORY: u8 = 1;
const HAS_SIZE: u8 = 2;
const HAS_TIME: u8 = 4;
const HAS_CREATED: u8 = 8;
const HAS_ACCESSED: u8 = 16;
const HAS_ATTRIBUTES: u8 = 32;
// Legacy pages always showed hidden items. The page size is at most 500.
const HIDDEN_FILTERED: u32 = 1 << 31;
const TICKS_PER_SECOND: u64 = 10_000_000;
// Tags 0 and 1 belonged to the files-only ranking in 0.4.3.
const EMPTY_ITEM_RANKS: u8 = 2;
const ITEM_RANKS: u8 = 3;

// A preview is the last displayed page. Its old directory watch cannot survive
// a restart, so the normal loader must still verify it when the tab is shown.
#[derive(Clone, Debug)]
pub struct Preview {
    pub entries: Arc<Vec<Entry>>,
    pub total: usize,
    pub page_size: usize,
    pub show_hidden: bool,
    pub(crate) recency: Option<RecencyScale>,
}

fn page_len(total: usize, page_size: usize, page: usize) -> Option<usize> {
    if !(1..=500).contains(&page_size) || page > total.saturating_sub(1) / page_size {
        return None;
    }
    Some((total - page * page_size).min(page_size))
}

fn windows_epoch() -> Option<SystemTime> {
    UNIX_EPOCH.checked_sub(Duration::from_secs(11_644_473_600))
}

fn ticks(epoch: SystemTime, time: SystemTime) -> Option<u64> {
    u64::try_from(time.duration_since(epoch).ok()?.as_nanos() / 100).ok()
}

fn time_from_ticks(epoch: SystemTime, raw: u64) -> Option<SystemTime> {
    epoch.checked_add(Duration::new(
        raw / TICKS_PER_SECOND,
        (raw % TICKS_PER_SECOND) as u32 * 100,
    ))
}

impl Preview {
    pub(crate) fn encode(&self, folder: &Path, page: usize) -> Option<Vec<u8>> {
        if self.entries.len() != page_len(self.total, self.page_size, page)? {
            return None;
        }
        let epoch = windows_epoch()?;
        let mut out = Writer::default();
        let flags = if self.show_hidden { 0 } else { HIDDEN_FILTERED };
        out.u32(self.page_size as u32 | flags);
        out.u64(self.total as u64);
        for row in self.entries.iter() {
            if row.path.parent() != Some(folder) || (row.directory && row.size.is_some()) {
                return None;
            }
            let name = row.path.file_name()?;
            out.os_str(name)?;
            let flags = u8::from(row.directory)
                | (u8::from(row.size.is_some()) * HAS_SIZE)
                | (u8::from(row.modified.is_some()) * HAS_TIME)
                | (u8::from(row.details.created.is_some()) * HAS_CREATED)
                | (u8::from(row.details.accessed.is_some()) * HAS_ACCESSED)
                | (u8::from(row.details.attributes.is_some()) * HAS_ATTRIBUTES);
            out.u8(flags);
            if let Some(size) = row.size {
                out.u64(size);
            }
            if let Some(modified) = row.modified {
                out.u64(ticks(epoch, modified)?);
            }
            if let Some(created) = row.details.created {
                out.u64(created.get());
            }
            if let Some(accessed) = row.details.accessed {
                out.u64(accessed.get());
            }
            if let Some(attributes) = row.details.attributes {
                out.u32(attributes);
            }
            if out.bytes.len() > MAX_PREVIEW_BYTES {
                return None;
            }
        }
        if let Some(scale) = self.recency {
            if let Some(oldest) = scale.oldest {
                out.u8(ITEM_RANKS);
                out.u64(ticks(epoch, oldest)?);
                for cutoff in scale.cutoffs {
                    out.u64(ticks(epoch, cutoff)?);
                }
            } else {
                out.u8(EMPTY_ITEM_RANKS);
            }
        }
        (out.bytes.len() <= MAX_PREVIEW_BYTES).then_some(out.bytes)
    }

    pub(crate) fn decode(bytes: &[u8], folder: &Path, page: usize) -> Option<Self> {
        if bytes.len() > MAX_PREVIEW_BYTES {
            return None;
        }
        let mut input = Reader::new(bytes);
        let header = input.u32()?;
        let show_hidden = header & HIDDEN_FILTERED == 0;
        let page_size = (header & !HIDDEN_FILTERED) as usize;
        let total = usize::try_from(input.u64()?).ok()?;
        let count = page_len(total, page_size, page)?;
        let epoch = windows_epoch()?;
        let mut rows = Vec::with_capacity(count);
        for _ in 0..count {
            let name = input.os_string()?;
            if Path::new(&name).file_name() != Some(name.as_os_str())
                || name.encode_wide().any(|unit| unit == 0)
            {
                return None;
            }
            let flags = input.u8()?;
            let directory = flags & DIRECTORY != 0;
            if flags
                & !(DIRECTORY | HAS_SIZE | HAS_TIME | HAS_CREATED | HAS_ACCESSED | HAS_ATTRIBUTES)
                != 0
                || (directory && flags & HAS_SIZE != 0)
            {
                return None;
            }
            let size = if flags & HAS_SIZE != 0 {
                Some(input.u64()?)
            } else {
                None
            };
            let modified = if flags & HAS_TIME != 0 {
                Some(time_from_ticks(epoch, input.u64()?)?)
            } else {
                None
            };
            let mut row = model::entry(folder.join(name), directory, size, modified);
            if flags & HAS_CREATED != 0 {
                row.details.created = Some(model::details::file_ticks(input.u64()?)?);
            }
            if flags & HAS_ACCESSED != 0 {
                row.details.accessed = Some(model::details::file_ticks(input.u64()?)?);
            }
            if flags & HAS_ATTRIBUTES != 0 {
                row.details.attributes = Some(input.u32()?);
            }
            rows.push(row);
        }
        // Older previews end at the last row. A newer preview can carry the
        // whole directory's thresholds even when only one page was saved.
        let recency = if input.is_empty() {
            None
        } else {
            match input.u8()? {
                // The saved rows can be displayed immediately, but files-only
                // thresholds cannot be used to rank all items in the folder.
                0 => None,
                1 => {
                    input.bytes(6 * size_of::<u64>())?;
                    None
                }
                EMPTY_ITEM_RANKS => Some(RecencyScale::default()),
                ITEM_RANKS => {
                    let mut scale = RecencyScale::default();
                    let oldest = time_from_ticks(epoch, input.u64()?)?;
                    scale.oldest = Some(oldest);
                    let mut previous = None;
                    for cutoff in &mut scale.cutoffs {
                        *cutoff = time_from_ticks(epoch, input.u64()?)?;
                        if *cutoff < oldest || previous.is_some_and(|p| p < *cutoff) {
                            return None;
                        }
                        previous = Some(*cutoff);
                    }
                    Some(scale)
                }
                _ => return None,
            }
        };
        input.is_empty().then(|| Self {
            entries: Arc::new(rows),
            total,
            page_size,
            show_hidden,
            recency,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};

    #[test]
    fn last_page_round_trip_preserves_native_names_and_metadata() {
        let folder = Path::new(r"Z:\unavailable\cache");
        let unpaired = OsString::from_wide(&[0xD801, 46, 116, 120, 116]);
        let modified = UNIX_EPOCH - Duration::new(1, 100);
        let mut file = model::entry(folder.join(unpaired), false, Some(u64::MAX), Some(modified));
        file.details = model::FileDetails {
            created: model::details::file_ticks(110_000_000_000_000_000),
            accessed: model::details::file_ticks(130_000_000_000_000_000),
            attributes: Some(33),
        };
        let preview = Preview {
            entries: Arc::new(vec![
                model::entry(folder.join("目录"), true, None, None),
                file,
            ]),
            total: 5,
            page_size: 3,
            show_hidden: false,
            recency: Some(RecencyScale {
                oldest: Some(modified),
                cutoffs: [UNIX_EPOCH; 5],
            }),
        };
        let bytes = preview.encode(folder, 1).unwrap();
        let decoded = Preview::decode(&bytes, folder, 1).unwrap();
        assert_eq!((decoded.total, decoded.page_size), (5, 3));
        assert!(!decoded.show_hidden);
        assert_eq!(decoded.recency, preview.recency);
        for (before, after) in preview.entries.iter().zip(decoded.entries.iter()) {
            assert_eq!(before.path, after.path);
            assert_eq!(before.name, after.name);
            assert_eq!(before.kind, after.kind);
            assert_eq!(before.directory, after.directory);
            assert_eq!(before.size, after.size);
            assert_eq!(before.modified, after.modified);
            assert_eq!(before.details, after.details);
        }
        assert!(Preview::decode(&bytes, folder, 0).is_none());
        assert!(Preview::decode(&bytes[..bytes.len() - 1], folder, 1).is_none());
        assert!(preview.encode(folder, usize::MAX).is_none());
        assert!(preview.encode(folder.parent().unwrap(), 1).is_none());
    }

    #[test]
    fn corrupt_preview_cannot_escape_the_session_folder() {
        let folder = Path::new(r"C:\documents");
        let mut out = Writer::default();
        out.u32(100);
        out.u64(1);
        out.os_str(r"..\elsewhere.exe".as_ref()).unwrap();
        out.u8(0);
        assert!(Preview::decode(&out.bytes, folder, 0).is_none());
    }

    #[test]
    fn old_page_previews_still_decode_with_unknown_optional_columns() {
        let folder = Path::new(r"C:\images");
        let mut old = Writer::default();
        old.u32(100);
        old.u64(1);
        old.os_str("old.jpg".as_ref()).unwrap();
        old.u8(HAS_SIZE);
        old.u64(42);
        let preview = Preview::decode(&old.bytes, folder, 0).unwrap();
        assert!(preview.show_hidden);
        assert_eq!(preview.entries[0].size, Some(42));
        assert_eq!(preview.entries[0].details, model::FileDetails::default());
    }

    #[test]
    fn files_only_rank_cache_is_ignored_without_dropping_the_saved_page() {
        let folder = Path::new(r"Z:\old_session");
        let mut old = Writer::default();
        old.u32(2);
        old.u64(4);
        old.os_str("archive".as_ref()).unwrap();
        old.u8(DIRECTORY | HAS_TIME);
        old.u64(126_000_000_000_000_000);
        old.os_str("report".as_ref()).unwrap();
        old.u8(HAS_TIME);
        old.u64(127_000_000_000_000_000);
        let rows_len = old.bytes.len();
        for has_scale in [false, true] {
            old.bytes.truncate(rows_len);
            old.u8(u8::from(has_scale));
            if has_scale {
                old.u64(100_000_000_000_000_000);
                for cutoff in (1..=5).rev() {
                    old.u64(110_000_000_000_000_000 + cutoff);
                }
            }
            let saved = Preview::decode(&old.bytes, folder, 1).unwrap();
            assert_eq!((saved.total, saved.page_size), (4, 2));
            assert!(saved.entries[0].directory);
            assert_eq!(saved.entries[1].name, "report");
            assert!(saved.entries.iter().all(|row| row.modified.is_some()));
            assert_eq!(saved.recency, None);
        }
        let empty_scale = Preview {
            entries: Arc::new(vec![]),
            total: 0,
            page_size: 100,
            show_hidden: true,
            recency: Some(RecencyScale::default()),
        };
        let encoded = empty_scale.encode(folder, 0).unwrap();
        assert_eq!(
            Preview::decode(&encoded, folder, 0).unwrap().recency,
            empty_scale.recency
        );
    }
}
