use super::{Entry, SortKey};
use std::time::{SystemTime, UNIX_EPOCH};

// Cutoffs are ranks from newest to oldest. The last part of the distribution
// uses the normal list background, leaving more contrast for recent files.
const PERCENTILES: [usize; 5] = [2, 8, 20, 40, 70];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RecencyScale {
    pub(crate) cutoffs: [SystemTime; PERCENTILES.len()],
    pub(crate) oldest: Option<SystemTime>,
}

impl Default for RecencyScale {
    fn default() -> Self {
        Self {
            cutoffs: [UNIX_EPOCH; PERCENTILES.len()],
            oldest: None,
        }
    }
}

impl RecencyScale {
    // Local lists are already sorted with folders first and missing times last
    // within the file group when ordered by modification time.
    pub fn from_sorted_rows(rows: &[Entry], key: SortKey, descending: bool) -> Self {
        let files = &rows[rows.partition_point(|entry| entry.directory)..];
        let rank = |len: usize, percent: usize| (len - 1) * percent / 100;
        if key == SortKey::Modified {
            let dated = &files[..files.partition_point(|entry| entry.modified.is_some())];
            if dated.is_empty() {
                return Self::default();
            }
            let at = |i: usize| {
                let pos = if descending { i } else { dated.len() - 1 - i };
                dated[pos].modified.unwrap()
            };
            return Self {
                cutoffs: PERCENTILES.map(|p| at(rank(dated.len(), p))),
                oldest: Some(at(dated.len() - 1)),
            };
        }
        let mut times = Vec::with_capacity(files.len());
        let mut oldest = None::<SystemTime>;
        for time in files.iter().filter_map(|entry| entry.modified) {
            oldest = Some(oldest.map_or(time, |prev| prev.min(time)));
            times.push(time);
        }
        let Some(oldest) = oldest else {
            return Self::default();
        };
        let len = times.len();
        let mut cutoffs = [oldest; PERCENTILES.len()];
        // Select the broadest band first, then operate on progressively smaller
        // prefixes. Equal timestamps always receive the same level across pages.
        let mut remaining = times.as_mut_slice();
        for (i, &p) in PERCENTILES.iter().enumerate().rev() {
            let pos = rank(len, p);
            remaining.select_nth_unstable_by(pos, |a, b| b.cmp(a));
            cutoffs[i] = remaining[pos];
            remaining = &mut remaining[..=pos];
        }
        Self {
            cutoffs,
            oldest: Some(oldest),
        }
    }

    pub fn strength(&self, entry: &Entry) -> u8 {
        let (Some(time), Some(oldest)) = (entry.modified, self.oldest) else {
            return 0;
        };
        if entry.directory || time <= oldest {
            return 0;
        }
        self.cutoffs
            .iter()
            .position(|&cutoff| time >= cutoff)
            .map_or(0, |i| (PERCENTILES.len() - i) as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{entry, sort};
    use std::{path::PathBuf, time::Duration};

    #[test]
    fn folder_ranks_ignore_order_pages_missing_times_and_directories() {
        let file = |id: usize, seconds| {
            entry(
                PathBuf::from(id.to_string()),
                false,
                None,
                Some(UNIX_EPOCH + Duration::from_secs(seconds)),
            )
        };
        let mut rows: Vec<_> = (0..100).map(|n| file(n, (n / 2) as u64)).collect();
        let mut folder = file(100, 500);
        folder.directory = true;
        rows.extend([folder, entry("unknown".into(), false, None, None)]);
        sort(&mut rows, SortKey::Name, true);
        let scale = RecencyScale::from_sorted_rows(&rows, SortKey::Name, true);
        assert_eq!(scale.strength(&rows[0]), 0);
        for (time, strength) in [(49, 5), (48, 4), (44, 3), (35, 2), (20, 1), (3, 0)] {
            assert_eq!(scale.strength(&file(0, time)), strength);
        }
        assert_eq!(
            scale.strength(&entry("unknown".into(), false, None, None)),
            0
        );
        for descending in [true, false] {
            sort(&mut rows, SortKey::Modified, descending);
            assert_eq!(
                RecencyScale::from_sorted_rows(&rows, SortKey::Modified, descending),
                scale
            );
        }
        let same = vec![file(1, 2), file(2, 2)];
        assert_eq!(
            RecencyScale::from_sorted_rows(&same, SortKey::Name, false).strength(&same[0]),
            0
        );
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
                    false,
                    None,
                    Some(UNIX_EPOCH + Duration::from_secs(seconds)),
                )
            })
            .collect();
        let start = Instant::now();
        let scale = RecencyScale::from_sorted_rows(&rows, SortKey::Name, false);
        let unordered = start.elapsed();
        rows.sort_unstable_by_key(|e| e.modified);
        let start = Instant::now();
        let sorted = RecencyScale::from_sorted_rows(&rows, SortKey::Modified, false);
        let ordered = start.elapsed();
        assert_eq!(scale, sorted);
        assert_eq!(scale.strength(&rows[N - 1]), 5);
        assert_eq!(scale.strength(&rows[0]), 0);
        eprintln!("{N} timestamps: unsorted {unordered:?}, ordered {ordered:?}, scratch {} B, cached {} B",
            N * size_of::<SystemTime>(), size_of::<Option<RecencyScale>>());
    }
}
