use super::{Entry, SortKey};
use std::time::{SystemTime, UNIX_EPOCH};

// Five thresholds divide the directory into six shades, including the base color.
const THRESHOLDS: usize = 5;
const MAX_NEWEST_GROUPS: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RecencyScale {
    pub(crate) cutoffs: [SystemTime; THRESHOLDS],
    pub(crate) oldest: Option<SystemTime>,
}

impl Default for RecencyScale {
    fn default() -> Self {
        Self {
            cutoffs: [UNIX_EPOCH; THRESHOLDS],
            oldest: None,
        }
    }
}

// Inclusive last rank of each colored band, counting distinct times from newest.
fn cutoff_ranks(count: usize) -> [usize; THRESHOLDS] {
    if count <= THRESHOLDS + 1 {
        // Small folders span the whole palette, including both endpoints.
        return std::array::from_fn(|i| (2 * i + 1) * (count - 1) / (2 * THRESHOLDS));
    }
    let newest = count.div_ceil(THRESHOLDS + 1).min(MAX_NEWEST_GROUPS);
    std::array::from_fn(|i| newest - 1 + ((count - newest) * i).div_ceil(THRESHOLDS))
}

fn newest_first(rows: &[Entry], descending: bool) -> impl Iterator<Item = SystemTime> + Clone + '_ {
    // Missing times sort last in each run in both directions.
    let count = rows.partition_point(|entry| entry.modified.is_some());
    (0..count).map(move |i| {
        let index = if descending { i } else { count - 1 - i };
        rows[index].modified.unwrap()
    })
}

impl RecencyScale {
    pub fn from_sorted_rows(rows: &[Entry], key: SortKey, descending: bool) -> Self {
        if key != SortKey::Modified {
            let mut times = Vec::with_capacity(rows.len());
            times.extend(rows.iter().filter_map(|entry| entry.modified));
            times.sort_unstable_by(|a, b| b.cmp(a));
            times.dedup();
            return Self::from_distinct(times.iter().copied(), times.len());
        }

        // The view keeps folders first. Merge its two ordered runs to give files
        // and folders the same rank without reordering entries or allocating.
        let split = rows.partition_point(|entry| entry.directory);
        let mut folders = newest_first(&rows[..split], descending).peekable();
        let mut files = newest_first(&rows[split..], descending).peekable();
        let merged = std::iter::from_fn(move || {
            if folders.peek() >= files.peek() {
                folders.next()
            } else {
                files.next()
            }
        });
        let mut previous = None;
        let distinct = merged.filter(move |&time| previous.replace(time) != Some(time));
        let count = distinct.clone().count();
        Self::from_distinct(distinct, count)
    }

    fn from_distinct(mut newest_first: impl Iterator<Item = SystemTime>, count: usize) -> Self {
        let Some(mut cutoff) = newest_first.next() else {
            return Self::default();
        };
        let mut previous_rank = 0;
        let cutoffs = cutoff_ranks(count).map(|rank| {
            if rank > previous_rank {
                cutoff = newest_first.nth(rank - previous_rank - 1).unwrap();
                previous_rank = rank;
            }
            cutoff
        });
        Self {
            cutoffs,
            oldest: Some(newest_first.last().unwrap_or(cutoff)),
        }
    }

    pub fn strength(&self, entry: &Entry) -> u8 {
        let (Some(time), Some(oldest)) = (entry.modified, self.oldest) else {
            return 0;
        };
        if time <= oldest {
            return 0;
        }
        self.cutoffs
            .iter()
            .position(|&cutoff| time >= cutoff)
            .map_or(0, |i| (THRESHOLDS - i) as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{entry, sort};
    use std::{path::PathBuf, time::Duration};

    fn dated(seconds: u64, directory: bool) -> Entry {
        entry(
            PathBuf::from(seconds.to_string()),
            directory,
            None,
            Some(UNIX_EPOCH + Duration::from_secs(seconds)),
        )
    }

    #[test]
    fn ties_and_one_new_outlier_leave_the_other_dates_distinguishable() {
        let dates = [10_000_000, 105, 104, 103, 102, 101];
        let mut rows: Vec<_> = dates
            .iter()
            .enumerate()
            .map(|(i, &t)| dated(t, i % 2 == 0))
            .collect();
        rows.extend((0..100).map(|i| dated(104, i % 2 == 0)));
        rows.extend([
            entry("unknown-dir".into(), true, None, None),
            entry("unknown".into(), false, None, None),
        ]);
        for key in [SortKey::Size, SortKey::Name, SortKey::Modified] {
            for descending in [false, true] {
                sort(&mut rows, key, descending);
                let scale = RecencyScale::from_sorted_rows(&rows, key, descending);
                for (rank, &time) in dates.iter().enumerate() {
                    for directory in [false, true] {
                        assert_eq!(scale.strength(&dated(time, directory)), 5 - rank as u8);
                    }
                }
                for row in rows.iter().filter(|r| r.modified.is_none()) {
                    assert_eq!(scale.strength(row), 0);
                }
            }
        }
    }

    #[test]
    fn small_and_large_directories_use_the_palette_without_exaggerating_ties() {
        for directory in [false, true] {
            for n in [0, 1, 2, 3, 4, 5, 6, 7, 12, 31, 100] {
                let rows: Vec<_> = (1..=n).rev().map(|i| dated(i, directory)).collect();
                let scale = RecencyScale::from_sorted_rows(&rows, SortKey::Modified, true);
                let mut levels: Vec<_> = rows.iter().map(|r| scale.strength(r)).collect();
                assert!(levels.windows(2).all(|w| w[0] >= w[1]));
                assert!(levels.iter().filter(|&&s| s == 5).count() <= MAX_NEWEST_GROUPS);
                if n == 3 {
                    assert_eq!(levels, [5, 3, 0]);
                }
                if n > 1 {
                    assert_eq!((levels[0], *levels.last().unwrap()), (5, 0));
                }
                levels.dedup();
                assert_eq!(levels.len(), (n as usize).min(6));
            }
        }
        let tied = [dated(1, true), dated(1, false)];
        let scale = RecencyScale::from_sorted_rows(&tied, SortKey::Modified, false);
        assert!(tied.iter().all(|row| scale.strength(row) == 0));
    }

    #[test]
    fn large_shuffled_directory_matches_the_already_time_sorted_fast_path() {
        use std::time::Instant;

        const N: usize = 100_000;
        let mut rows: Vec<_> = (0..N)
            .map(|i| {
                let seconds = (i as u64 * 77_777) % N as u64;
                entry(
                    PathBuf::new(),
                    i % 5 == 0,
                    None,
                    Some(UNIX_EPOCH + Duration::from_secs(seconds)),
                )
            })
            .collect();
        let start = Instant::now();
        let scale = RecencyScale::from_sorted_rows(&rows, SortKey::Name, false);
        let unordered = start.elapsed();
        sort(&mut rows, SortKey::Modified, false);
        let start = Instant::now();
        let sorted = RecencyScale::from_sorted_rows(&rows, SortKey::Modified, false);
        let ordered = start.elapsed();
        assert_eq!(scale, sorted);
        assert_eq!(scale.strength(&dated(N as u64 - 1, true)), 5);
        assert_eq!(scale.strength(&dated(0, false)), 0);
        eprintln!("{N} timestamps: unsorted {unordered:?}, ordered {ordered:?}, scratch {} B, cached {} B",
            N * size_of::<SystemTime>(), size_of::<Option<RecencyScale>>());
    }
}
