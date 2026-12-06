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

#[derive(Debug, Clone, Copy)]
struct ArenaEntry {
    entry_id: u64,
    offset: u32,
    len: u32,
    char_mask: u64,
}

/// Nucleo-backed fuzzy matcher over all non-root directory entries, backed by a
/// contiguous name arena and a 64-bit character-class bitmask prefilter.
#[derive(Debug, Clone, Default)]
pub struct FuzzyIndex {
    arena: String,
    entries: Vec<ArenaEntry>,
}

/// Computes a 64-bit case-folded character-class mask for fast prefiltering.
#[inline]
fn compute_char_mask(s: &str) -> u64 {
    // Smart normalization can map non-ASCII letters onto ASCII ones (`é` -> `e`),
    // so such names must always reach nucleo.
    if !s.is_ascii() {
        return u64::MAX;
    }
    let mut mask = 0u64;
    for b in s.bytes() {
        let bit = match b {
            b'a'..=b'z' => b - b'a',
            b'A'..=b'Z' => b - b'A',
            b'0'..=b'9' => 26 + (b - b'0'),
            b'.' => 36,
            b'_' => 37,
            b'-' => 38,
            b' ' | b'\\' | b'/' => 39,
            0x80..=0xFF => 40,
            _ => 41 + (b % 22),
        };
        mask |= 1u64 << bit;
    }
    mask
}

/// Computes the required query character mask, skipping whitespace and Nucleo
/// pattern-control prefixes (`'`, `^`, `$`, `!`).
#[inline]
fn compute_query_mask(query: &str) -> u64 {
    // OR-clauses (`|`) and negations (`!`) don't require every token to appear in
    // the name; non-ASCII queries may normalize to ASCII. Skip the filter for all.
    if query.contains(['|', '!']) || !query.is_ascii() {
        return 0;
    }
    let mut mask = 0u64;
    for token in query.split_whitespace() {
        let trimmed = token.trim_start_matches(['\'', '^']).trim_end_matches('$');
        for b in trimmed.bytes() {
            let bit = match b {
                b'a'..=b'z' => b - b'a',
                b'A'..=b'Z' => b - b'A',
                b'0'..=b'9' => 26 + (b - b'0'),
                b'.' => 36,
                b'_' => 37,
                b'-' => 38,
                _ => continue,
            };
            mask |= 1u64 << bit;
        }
    }
    mask
}

impl FuzzyIndex {
    pub fn from_entries(entries: impl IntoIterator<Item = FuzzyEntry>) -> Self {
        let iter = entries.into_iter();
        let (lower, _) = iter.size_hint();
        let mut arena = String::with_capacity(lower * 24);
        let mut out = Vec::with_capacity(lower);

        for entry in iter {
            let offset = u32::try_from(arena.len()).expect("fuzzy name arena exceeded 4 GiB");
            let len = u32::try_from(entry.name.len()).expect("entry name exceeded 4 GiB");
            let char_mask = compute_char_mask(&entry.name);
            arena.push_str(&entry.name);
            out.push(ArenaEntry {
                entry_id: entry.entry_id,
                offset,
                len,
                char_mask,
            });
        }

        Self {
            arena,
            entries: out,
        }
    }

    /// Hydrates the matcher from SQLite on startup. Volume roots are synthetic
    /// and must never surface in search results.
    pub fn hydrate(conn: &Connection) -> Result<Self, String> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, name
                 FROM entries
                 WHERE parent_entry_id IS NOT NULL",
            )
            .map_err(|e| e.to_string())?;

        let mut arena = String::new();
        let mut entries = Vec::new();
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let entry_id = r.get::<_, i64>(0).map_err(|e| e.to_string())? as u64;
            let name = r.get_ref(1).map_err(|e| e.to_string())?.as_str().map_err(|e| e.to_string())?;
            let offset = u32::try_from(arena.len()).map_err(|e| e.to_string())?;
            let len = u32::try_from(name.len()).map_err(|e| e.to_string())?;
            let char_mask = compute_char_mask(name);
            arena.push_str(name);
            entries.push(ArenaEntry {
                entry_id,
                offset,
                len,
                char_mask,
            });
        }

        Ok(Self { arena, entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn name_of(&self, entry: &ArenaEntry) -> &str {
        let start = entry.offset as usize;
        let end = start + entry.len as usize;
        &self.arena[start..end]
    }

    /// Scores every entry against the fuzzy pattern and keeps the best `limit`
    /// hits without sorting the full candidate set. Large lists are scored in
    /// parallel; each worker owns its Nucleo matcher scratch state.
    pub fn search(&self, query: &str, limit: usize) -> Vec<FuzzyHit> {
        if limit == 0 {
            return Vec::new();
        }
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let query_mask = compute_query_mask(query);

        let ranked = if self.entries.len() < PAR_THRESHOLD {
            let mut state = MatchState::new(limit);
            for entry in &self.entries {
                if (entry.char_mask & query_mask) == query_mask {
                    state.visit(&pattern, entry.entry_id, self.name_of(entry));
                }
            }
            state.into_vec()
        } else {
            self.entries
                .par_iter()
                .with_min_len(8192)
                .fold(
                    || MatchState::new(limit),
                    |mut state, entry| {
                        if (entry.char_mask & query_mask) == query_mask {
                            state.visit(&pattern, entry.entry_id, self.name_of(entry));
                        }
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

    fn visit(&mut self, pattern: &Pattern, entry_id: u64, name: &str) {
        let Some(score) = pattern.score(
            Utf32Str::new(name, &mut self.buf),
            &mut self.matcher,
        ) else {
            return;
        };
        let key = Reverse((score, entry_id));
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
    #[ignore = "timing gate; run in release mode"]
    fn bench_realistic_250k_entries() {
        let index = FuzzyIndex::from_entries((0..250_000).map(|i| {
            let name = if i % 20 == 0 {
                format!("project-{i:06}-architecture-notes.rs")
            } else {
                format!("document-{i:06}-budget-report.pdf")
            };
            FuzzyEntry { entry_id: i, name }
        }));

        assert!(!index.search("proj arch", 50).is_empty());
        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let hits = index.search("proj arch", 50);
            best = best.min(started.elapsed());
            assert_eq!(hits.len(), 50);
        }
        eprintln!("250k realistic fuzzy query best: {best:?}");
        assert!(best < std::time::Duration::from_millis(10));
    }

    /// Scale probe at 2M entries: prints numbers only, no threshold.
    #[test]
    #[ignore = "scale benchmark; run in release mode"]
    fn bench_realistic_2m_entries() {
        let index = FuzzyIndex::from_entries((0..2_000_000).map(|i| {
            let name = if i % 20 == 0 {
                format!("project-{i:07}-architecture-notes.rs")
            } else {
                format!("document-{i:07}-budget-report.pdf")
            };
            FuzzyEntry { entry_id: i, name }
        }));

        assert!(!index.search("proj arch", 50).is_empty());
        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            let started = std::time::Instant::now();
            let hits = index.search("proj arch", 50);
            best = best.min(started.elapsed());
            assert_eq!(hits.len(), 50);
        }
        let approx_bytes = index.arena.len()
            + index.entries.len() * std::mem::size_of::<super::ArenaEntry>();
        eprintln!("2M realistic fuzzy query best: {best:?}");
        eprintln!(
            "2M fuzzy index approx memory: {} bytes (~{:.1} MiB; arena {} + {} entries x {} B)",
            approx_bytes,
            approx_bytes as f64 / (1024.0 * 1024.0),
            index.arena.len(),
            index.entries.len(),
            std::mem::size_of::<super::ArenaEntry>(),
        );
    }

    /// The prefilter must never reject a name that nucleo itself would match.
    #[test]
    fn prefilter_never_drops_nucleo_match() {
        let names = [
            "architecture.rs", "archived-notes.txt", "budget.xlsx", "report.pdf",
            "xyz.txt", "abc.rs", "Architecture-Notes.RS", "café.txt", "é.txt",
            "ÉCOLE.md", "ﬁle.doc", "a b c.md", "src\\main.rs", "tmp~1.log",
        ];
        let index = FuzzyIndex::from_entries(names.iter().enumerate().map(|(i, n)| FuzzyEntry {
            entry_id: i as u64,
            name: (*n).to_string(),
        }));
        let queries = [
            "arch", "proj arch", "!txt", "!xyz", "report", "ReP", "café", "e", "fi",
            "a-b", "'report", "^doc", "pdf$", "a|zz", "x !y", "ecole", "ÉCOLE", "main.rs",
            "a b", "rs",
        ];
        for q in queries {
            let pattern = Pattern::parse(q, CaseMatching::Smart, Normalization::Smart);
            let mut matcher = Matcher::new(nucleo::Config::DEFAULT);
            let mut buf = Vec::new();
            let mut expected: Vec<u64> = names
                .iter()
                .enumerate()
                .filter(|(_, n)| pattern.score(Utf32Str::new(n, &mut buf), &mut matcher).is_some())
                .map(|(i, _)| i as u64)
                .collect();
            let mut got: Vec<u64> = index.search(q, names.len()).into_iter().map(|h| h.entry_id).collect();
            expected.sort_unstable();
            got.sort_unstable();
            assert_eq!(got, expected, "query {q:?} diverged from nucleo");
        }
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
