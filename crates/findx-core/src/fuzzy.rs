use nucleo::pattern::{CaseMatching, Normalization, Pattern};
use nucleo::{Matcher, Utf32Str};
use rayon::prelude::*;
use rusqlite::Connection;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// Minimal entry state required for instant in-memory filename matching.
/// Full paths are hydrated lazily from the read-only SQLite pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyEntry {
    pub entry_id: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyHit {
    pub entry_id: u64,
    pub score: u32,
}

/// Nucleo-backed fuzzy matcher over all non-root directory entries.
#[derive(Debug, Clone, Default)]
pub struct FuzzyIndex {
    entries: Vec<FuzzyEntry>,
}

impl FuzzyIndex {
    pub fn from_entries(entries: impl IntoIterator<Item = FuzzyEntry>) -> Self {
        Self {
            entries: entries.into_iter().collect(),
        }
    }

    /// Hydrates the matcher from SQLite on startup. Volume roots are synthetic
    /// and must never surface in search results.
    pub fn hydrate(conn: &Connection) -> Result<Self, String> {
        let mut stmt = conn
            .prepare(
                "SELECT id, name
                 FROM entries
                 WHERE parent_entry_id IS NOT NULL",
            )
            .map_err(|e| e.to_string())?;

        let entries = stmt
            .query_map([], |r| {
                Ok(FuzzyEntry {
                    entry_id: r.get::<_, i64>(0)? as u64,
                    name: r.get(1)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;

        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Scores every entry against the fuzzy pattern and keeps the best `limit`
    /// hits without sorting the full candidate set. Large lists are scored in
    /// parallel; each worker owns its Nucleo matcher scratch state.
    pub fn search(&self, query: &str, limit: usize) -> Vec<FuzzyHit> {
        if limit == 0 {
            return Vec::new();
        }
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);

        let ranked = if self.entries.len() < PAR_THRESHOLD {
            let mut state = MatchState::new(limit);
            for entry in &self.entries {
                state.visit(&pattern, entry);
            }
            state.into_vec()
        } else {
            self.entries
                .par_iter()
                .fold(
                    || MatchState::new(limit),
                    |mut state, entry| {
                        state.visit(&pattern, entry);
                        state
                    },
                )
                .map(MatchState::into_vec)
                .reduce(Vec::new, |mut left, right| {
                    left.extend(right);
                    sort_by_score(&mut left);
                    left.truncate(limit);
                    left
                })
        };

        let mut hits: Vec<FuzzyHit> = ranked
            .into_iter()
            .map(|Reverse((score, entry_id))| FuzzyHit { entry_id, score })
            .collect();
        hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.entry_id.cmp(&b.entry_id)));
        hits
    }
}

const PAR_THRESHOLD: usize = 10_000;

fn sort_by_score(items: &mut [Reverse<(u32, u64)>]) {
    items.sort_unstable_by(|a, b| b.0 .0.cmp(&a.0 .0).then(a.0 .1.cmp(&b.0 .1)));
}

struct MatchState {
    matcher: Matcher,
    buf: Vec<char>,
    heap: BinaryHeap<Reverse<(u32, u64)>>,
    limit: usize,
}

impl MatchState {
    fn new(limit: usize) -> Self {
        Self {
            matcher: Matcher::new(nucleo::Config::DEFAULT),
            buf: Vec::new(),
            heap: BinaryHeap::with_capacity(limit + 1),
            limit,
        }
    }

    fn visit(&mut self, pattern: &Pattern, entry: &FuzzyEntry) {
        let Some(score) = pattern.score(
            Utf32Str::new(&entry.name, &mut self.buf),
            &mut self.matcher,
        ) else {
            return;
        };
        let key = Reverse((score, entry.entry_id));
        if self.heap.len() < self.limit {
            self.heap.push(key);
        } else if let Some(&worst) = self.heap.peek() {
            if key < worst {
                self.heap.pop();
                self.heap.push(key);
            }
        }
    }

    fn into_vec(self) -> Vec<Reverse<(u32, u64)>> {
        self.heap.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> FuzzyIndex {
        FuzzyIndex::from_entries([
            FuzzyEntry {
                entry_id: 1,
                name: "architecture.rs".into(),
            },
            FuzzyEntry {
                entry_id: 2,
                name: "archived-notes.txt".into(),
            },
            FuzzyEntry {
                entry_id: 3,
                name: "budget.xlsx".into(),
            },
        ])
    }

    #[test]
    fn ranks_prefix_matches_first() {
        let index = sample();
        let hits = index.search("arch", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].entry_id, 1);
        assert!(hits[0].score >= hits[1].score);
    }

    #[test]
    fn respects_limit_and_returns_nothing_for_unmatched() {
        let index = sample();
        assert_eq!(index.search("a", 1).len(), 1);
        assert!(index.search("zzz", 10).is_empty());
        assert!(index.search("arch", 0).is_empty());
    }

    #[test]
    fn empty_query_returns_entries_capped_by_limit() {
        let index = sample();
        assert_eq!(index.search("", 2).len(), 2);
    }

    /// Phase 3 gate: `cargo test --release -- --ignored bench_sub_20ms_on_250k_entries`.
    /// Debug builds are far slower, so this is opt-in.
    #[test]
    #[ignore = "timing gate; run in release mode"]
    fn bench_sub_20ms_on_250k_entries() {
        let index = FuzzyIndex::from_entries((0..250_000).map(|i| FuzzyEntry {
            entry_id: i,
            name: format!("project-{i:06}-architecture-notes.rs"),
        }));

        // Warm the matcher allocations before timing.
        assert!(!index.search("arch", 50).is_empty());

        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let hits = index.search("proj arch", 50);
            best = best.min(started.elapsed());
            assert_eq!(hits.len(), 50);
        }

        eprintln!("250k fuzzy query best: {best:?}");
        assert!(
            best < std::time::Duration::from_millis(20),
            "fuzzy query over 250k entries took {best:?}"
        );
    }

    #[test]
    fn hydrates_non_root_entries_only() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../../migrations/0001_init.sql"))
            .unwrap();
        conn.execute(
            "INSERT INTO volumes (volume_guid, mount_point, fs_type, watch_mode) VALUES ('g', 'C:', 'NTFS', 'usn_journal')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_objects (id, volume_id, is_dir) VALUES (1, 1, 0), (2, 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entries (id, volume_id, parent_entry_id, file_object_id, name, name_folded, created_at_ms, updated_at_ms)
             VALUES (10, 1, NULL, 2, '', '', 0, 0),
                    (11, 1, 10, 1, 'report.pdf', 'report.pdf', 0, 0)",
            [],
        )
        .unwrap();

        let index = FuzzyIndex::hydrate(&conn).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.search("report", 5)[0].entry_id, 11);
    }
}
