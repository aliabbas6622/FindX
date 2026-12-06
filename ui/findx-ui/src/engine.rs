use findx_core::db_repository::{
    configure_reader_connection, configure_writer_connection, resolve_full_paths_batch,
    DiscoveredEntry as RepoEntry, FindXRepository,
};
use findx_core::fs::scan_directory_tree;
use findx_core::fuzzy::FuzzyIndex;
use findx_core::scan::ensure_volume;
use findx_core::search::{parse_query, LexicalIndex};
use findx_core::scan_policy::{should_skip_path, should_skip_relative_name};
use findx_core::tantivy_outbox::drain_tantivy_outbox;
use findx_core::watcher::{DirectoryWatcher, WatchEventKind};
use findx_core::winfs::{fold_name, read_directory_entries};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const UNIX_TO_WINDOWS_100NS: i64 = 116_444_736_000_000_000;
const STALE_SCAN_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterTab {
    All,
    Files,
    Folders,
    Apps,
    Web,
}

#[derive(Debug, Clone)]
pub struct FileResultItem {
    pub entry_id: i64,
    pub name: String,
    pub full_path: String,
    pub subtitle: String,
    pub extension: Option<String>,
    pub is_dir: bool,
    pub is_app: bool,
    pub is_web: bool,
    pub size_display: String,
    pub created_display: String,
    pub modified_display: String,
    pub where_display: String,
}

#[derive(Debug, Clone)]
pub struct SearchOutput {
    pub items: Vec<FileResultItem>,
    pub elapsed: Duration,
    pub total_indexed: usize,
}

pub struct SearchEngine {
    data_dir: PathBuf,
    fuzzy: RwLock<FuzzyIndex>,
    lexical: Mutex<Option<LexicalIndex>>,
    reader: Mutex<Option<Connection>>,
    indexing: Mutex<bool>,
    // Tantivy allows one writer; serialize every outbox drain (scan + watchers).
    drain_lock: Mutex<()>,
    watching: AtomicBool,
}

impl SearchEngine {
    pub fn new() -> Result<Arc<Self>, String> {
        let data_dir = resolve_data_dir()?;
        std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
        let writer = open_writer_db(&data_dir)?;
        let fuzzy = FuzzyIndex::hydrate(&writer)?;
        drop(writer);

        let reader = open_reader_db(&data_dir).ok();
        let lexical = LexicalIndex::open(&data_dir.join("tantivy")).ok();

        Ok(Arc::new(Self {
            data_dir,
            fuzzy: RwLock::new(fuzzy),
            lexical: Mutex::new(lexical),
            reader: Mutex::new(reader),
            indexing: Mutex::new(false),
            drain_lock: Mutex::new(()),
            watching: AtomicBool::new(false),
        }))
    }

    pub fn indexed_count(&self) -> usize {
        self.fuzzy.read().map(|f| f.len()).unwrap_or(0)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// True when any target was never scanned or was last fully scanned >24 h ago.
    pub fn has_unindexed_targets(&self) -> bool {
        let Ok(guard) = self.reader.lock() else {
            return true;
        };
        let Some(conn) = guard.as_ref() else {
            return true;
        };
        let Ok(mut stmt) =
            conn.prepare("SELECT volume_guid FROM volumes WHERE last_full_scan_at > ?1")
        else {
            return true;
        };
        let scanned: HashSet<String> = stmt
            .query_map([now_ms() - STALE_SCAN_MS], |r| r.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .collect();

        for (_, path) in collect_computer_targets() {
            let guid = format!("pc:{}", display_root(&path));
            if !scanned.contains(&guid) {
                return true;
            }
        }
        false
    }

    pub fn reload_from_disk(&self) -> Result<usize, String> {
        let conn = open_writer_db(&self.data_dir)?;
        let new_fuzzy = FuzzyIndex::hydrate(&conn)?;
        let count = new_fuzzy.len();
        if let Ok(mut guard) = self.fuzzy.write() {
            *guard = new_fuzzy;
        }
        if let Ok(mut lex) = self.lexical.lock() {
            *lex = LexicalIndex::open(&self.data_dir.join("tantivy")).ok();
        }
        if let Ok(mut rdr) = self.reader.lock() {
            *rdr = open_reader_db(&self.data_dir).ok();
        }
        Ok(count)
    }

    /// Indexes a single folder (or drive root) in batched SQLite transactions so
    /// the UI can search newly discovered files progressively.
    pub fn index_directory_with_progress<F>(
        &self,
        root: &Path,
        mut on_progress: F,
    ) -> Result<(usize, usize), String>
    where
        F: FnMut(usize, usize),
    {
        if !root.is_dir() {
            return Err(format!("{} is not a directory", root.display()));
        }
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        let mut conn = open_writer_db(&self.data_dir)?;
        let mount = display_root(&root);
        let volume_id = ensure_volume(&conn, &format!("pc:{mount}"), &mount, "NTFS", "poll")
            .map_err(|e| e.to_string())?;

        let root_entry_id: i64 = conn
            .query_row(
                "SELECT id FROM entries WHERE volume_id = ?1 AND parent_entry_id IS NULL",
                params![volume_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;

        let previous_gen: i64 = conn
            .query_row(
                "SELECT reconcile_gen FROM volumes WHERE id = ?1",
                params![volume_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let generation = previous_gen + 1;
        let ts = now_ms();

        conn.execute(
            "UPDATE volumes SET reconcile_gen = ?1 WHERE id = ?2",
            params![generation, volume_id],
        )
        .map_err(|e| e.to_string())?;

        let discovered = scan_directory_tree(&root).map_err(|e| e.to_string())?;
        let mut directory_ids: HashMap<PathBuf, i64> = HashMap::new();
        directory_ids.insert(root.clone(), root_entry_id);

        let mut seen_entries = 0usize;
        const BATCH_SIZE: usize = 5_000;
        // ponytail: full rehydrate is O(total entries); throttled so it stops being O(n^2) over a scan.
        // Upgrade path: append-only FuzzyIndex::extend if live results must be fresher than 2 s.
        let mut last_hydrate: Option<std::time::Instant> = None;

        for chunk in discovered.chunks(BATCH_SIZE) {
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            let repo = FindXRepository::new(&tx);

            for item in chunk {
                let Some(parent_path) = item.path.parent() else {
                    continue;
                };
                let Some(&parent_entry_id) = directory_ids.get(parent_path) else {
                    continue;
                };

                let name_folded = fold_name(&item.name);
                let extension = if item.is_dir {
                    None
                } else {
                    item.path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .map(|ext| ext.to_ascii_lowercase())
                };

                let repo_entry = RepoEntry {
                    volume_id,
                    parent_entry_id,
                    win_file_id: item.win_file_id,
                    creation_time_100ns: item.creation_time_100ns,
                    modified_time_100ns: item.modified_time_100ns,
                    size_bytes: i64::try_from(item.size_bytes).unwrap_or(i64::MAX),
                    is_dir: item.is_dir,
                    win_attributes: i64::from(item.win_attributes),
                    name: item.name.clone(),
                    name_folded,
                    extension,
                    seen_gen: generation,
                };

                if let Ok(entry_id) = repo.upsert_entry(&repo_entry, ts) {
                    seen_entries += 1;
                    if item.is_dir {
                        directory_ids.insert(item.path.clone(), entry_id);
                    }
                }
            }

            tx.commit().map_err(|e| e.to_string())?;

            // Refresh FuzzyIndex at most every 2 s so results appear live.
            if last_hydrate.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2)) {
                continue;
            }
            last_hydrate = Some(std::time::Instant::now());
            if let Ok(new_fuzzy) = FuzzyIndex::hydrate(&conn) {
                let total = new_fuzzy.len();
                if let Ok(mut guard) = self.fuzzy.write() {
                    *guard = new_fuzzy;
                }
                on_progress(seen_entries, total);
            }
        }

        // Mark root seen and prune deleted entries for this volume.
        conn.execute(
            "UPDATE entries SET seen_gen = ?1 WHERE id = ?2",
            params![generation, root_entry_id],
        )
        .map_err(|e| e.to_string())?;
        conn.execute(
            "DELETE FROM entries
             WHERE volume_id = ?1
               AND parent_entry_id IS NOT NULL
               AND seen_gen != ?2",
            params![volume_id, generation],
        )
        .map_err(|e| e.to_string())?;
        // Only now is the scan complete; an interrupted scan stays stale and is retried.
        conn.execute(
            "UPDATE volumes SET last_full_scan_at = ?1 WHERE id = ?2",
            params![now_ms(), volume_id],
        )
        .map_err(|e| e.to_string())?;

        // Drain Tantivy outbox for this volume.
        let _drain = self.drain_lock.lock();
        if let Ok(mut index) = LexicalIndex::open(&self.data_dir.join("tantivy")) {
            loop {
                match drain_tantivy_outbox(&conn, &mut index, 8192) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }

        drop(_drain);
        let total = self.reload_from_disk()?;
        Ok((seen_entries, total))
    }

    /// Indexes Start Menu apps, user folders, and all fixed local drives (C:\, D:\, ...).
    pub fn index_whole_computer<F>(&self, mut on_stage: F) -> Result<usize, String>
    where
        F: FnMut(&str, usize, usize),
    {
        {
            let mut guard = self.indexing.lock().map_err(|e| e.to_string())?;
            if *guard {
                return Err("Indexing already in progress".into());
            }
            *guard = true;
        }

        let targets = collect_computer_targets();
        let mut last_total = self.indexed_count();

        for (label, path) in targets {
            if !self.is_stale(&path) {
                continue;
            }
            on_stage(&label, 0, last_total);
            if let Ok((_, total)) = self.index_directory_with_progress(&path, |seen, tot| {
                on_stage(&label, seen, tot);
            }) {
                last_total = total;
            }
        }

        if let Ok(mut guard) = self.indexing.lock() {
            *guard = false;
        }
        Ok(last_total)
    }

    fn is_stale(&self, root: &Path) -> bool {
        let guid = format!("pc:{}", display_root(root));
        let Ok(guard) = self.reader.lock() else {
            return true;
        };
        let last: Option<i64> = guard.as_ref().and_then(|c| {
            c.query_row(
                "SELECT last_full_scan_at FROM volumes WHERE volume_guid = ?1",
                params![guid],
                |r| r.get(0),
            )
            .ok()
            .flatten()
        });
        last.is_none_or(|t| now_ms() - t > STALE_SCAN_MS)
    }

    /// Starts one RDCW watcher thread per computer target (once per process).
    /// ponytail: custom folders added via the folder picker are not watched
    /// separately (a watched drive covers them); add them if they live on an unwatched root.
    pub fn start_watchers(self: &Arc<Self>) {
        if self.watching.swap(true, Ordering::SeqCst) {
            return;
        }
        for (_, root) in collect_computer_targets() {
            let engine = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("findx-watch".into())
                .spawn(move || engine.watch_target(root));
        }
    }

    fn watch_target(&self, root: PathBuf) {
        const DEBOUNCE: Duration = Duration::from_millis(500);
        const MAX_WAIT: Duration = Duration::from_secs(5);
        const REFRESH_EVERY: Duration = Duration::from_secs(2);
        loop {
            let Ok(watcher) = DirectoryWatcher::start(&root) else {
                return;
            };
            let rx = watcher.events().clone();
            let mut dirty: HashSet<PathBuf> = HashSet::new();
            let mut first_dirty = std::time::Instant::now();
            let mut last_refresh = std::time::Instant::now();
            let mut need_refresh = false;
            loop {
                let timed_out = match rx.recv_timeout(DEBOUNCE) {
                    Ok(ev) => {
                        let mut add = |p: &Path| {
                            if let Some(parent) = p.parent() {
                                if parent.starts_with(&root) && !should_skip_path(p.strip_prefix(&root).unwrap_or(p)) {
                                    dirty.insert(parent.to_path_buf());
                                }
                            }
                        };
                        add(&ev.path);
                        if let WatchEventKind::Renamed { from } = &ev.kind {
                            add(from);
                        }
                        if dirty.len() == 1 && first_dirty.elapsed() > MAX_WAIT {
                            first_dirty = std::time::Instant::now();
                        }
                        false
                    }
                    Err(e) if e.is_timeout() => true,
                    Err(_) => break, // watcher died / overflowed: rescan below
                };
                if !dirty.is_empty() && (timed_out || first_dirty.elapsed() > MAX_WAIT) {
                    let dirs = std::mem::take(&mut dirty);
                    if self.apply_dirs(&root, &dirs).is_err() {
                        break; // fall back to a full rescan of this target
                    }
                    need_refresh = true;
                } else if dirty.is_empty() {
                    first_dirty = std::time::Instant::now();
                }
                if need_refresh && dirty.is_empty() && last_refresh.elapsed() >= REFRESH_EVERY {
                    last_refresh = std::time::Instant::now();
                    need_refresh = false;
                    let _ = self.reload_from_disk();
                }
            }
            drop(watcher);
            let _ = self.index_single_folder(&root, |_, _| {});
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    /// Re-reconciles the direct children of each dirty directory in SQLite, then
    /// drains the Tantivy outbox. Directories new to the DB are walked recursively.
    /// ponytail: re-upserts every child of a dirty dir (outbox op per child); add a
    /// size/mtime compare if watching huge flat directories.
    fn apply_dirs(&self, root: &Path, dirs: &HashSet<PathBuf>) -> Result<(), String> {
        let mut conn = open_writer_db(&self.data_dir)?;
        let guid = format!("pc:{}", display_root(root));
        let (volume_id, gen): (i64, i64) = conn
            .query_row(
                "SELECT id, reconcile_gen FROM volumes WHERE volume_guid = ?1",
                params![guid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        let root_id: i64 = conn
            .query_row(
                "SELECT id FROM entries WHERE volume_id = ?1 AND parent_entry_id IS NULL",
                params![volume_id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        let ts = now_ms();
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        for dir in dirs {
            // Climb to the nearest directory that exists on disk and in the DB.
            let mut d = dir.as_path();
            let id = loop {
                if d == root {
                    break root_id;
                }
                if d.is_dir() {
                    if let Some(id) = resolve_entry(&tx, volume_id, root_id, root, d) {
                        break id;
                    }
                }
                match d.parent() {
                    Some(p) if p.starts_with(root) => d = p,
                    _ => break root_id,
                }
            };
            let mut stack = vec![(d.to_path_buf(), id)];
            while let Some((path, dir_id)) = stack.pop() {
                reconcile_dir(&tx, volume_id, gen, ts, &path, dir_id, &mut stack)?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        let _drain = self.drain_lock.lock();
        if let Ok(mut index) = LexicalIndex::open(&self.data_dir.join("tantivy")) {
            while matches!(drain_tantivy_outbox(&conn, &mut index, 8192), Ok(n) if n > 0) {}
        }
        Ok(())
    }

    pub fn index_single_folder<F>(
        &self,
        root: &Path,
        on_progress: F,
    ) -> Result<(usize, usize), String>
    where
        F: FnMut(usize, usize),
    {
        {
            let mut guard = self.indexing.lock().map_err(|e| e.to_string())?;
            if *guard {
                return Err("Indexing already in progress".into());
            }
            *guard = true;
        }
        let res = self.index_directory_with_progress(root, on_progress);
        if let Ok(mut guard) = self.indexing.lock() {
            *guard = false;
        }
        res
    }

    /// Bumps the open counter for a result (off the caller's thread; opens its own writer).
    pub fn record_open(&self, entry_id: i64) {
        if entry_id <= 0 {
            return;
        }
        let dir = self.data_dir.clone();
        std::thread::spawn(move || {
            if let Ok(conn) = open_writer_db(&dir) {
                let _ = conn.execute(
                    "INSERT INTO entry_usage (entry_id, open_count, last_opened_ms) VALUES (?1, 1, ?2)
                     ON CONFLICT(entry_id) DO UPDATE SET open_count = open_count + 1, last_opened_ms = ?2",
                    params![entry_id, now_ms()],
                );
            }
        });
    }

    pub fn search(&self, raw_query: &str, tab: FilterTab, limit: usize) -> SearchOutput {
        let started = std::time::Instant::now();
        let trimmed = raw_query.trim();
        let total_indexed = self.indexed_count();

        if tab == FilterTab::Web {
            let items = if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![make_web_item(trimmed)]
            };
            return SearchOutput {
                items,
                elapsed: started.elapsed(),
                total_indexed,
            };
        }

        let parsed = parse_query(trimmed);
        let fuzzy_hits = match self.fuzzy.read() {
            Ok(f) => {
                let query_str = if parsed.text.is_empty() {
                    trimmed
                } else {
                    parsed.text.as_str()
                };
                f.search(query_str, limit * 4)
            }
            Err(_) => Vec::new(),
        };

        let lexical_hits = if !trimmed.is_empty() {
            self.lexical
                .lock()
                .ok()
                .and_then(|g| {
                    g.as_ref()
                        .and_then(|idx| idx.search_parsed(&parsed, limit * 2).ok())
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut candidate_ids: Vec<i64> = Vec::with_capacity(limit * 4);
        let mut seen_ids: HashSet<i64> = HashSet::new();

        for hit in &lexical_hits {
            if let Some(eid) = hit.entry_id {
                let id = eid as i64;
                if seen_ids.insert(id) {
                    candidate_ids.push(id);
                }
            }
        }
        for hit in &fuzzy_hits {
            let id = hit.entry_id as i64;
            if seen_ids.insert(id) {
                candidate_ids.push(id);
            }
        }

        let mut items = Vec::with_capacity(limit);
        if let Ok(mut reader_guard) = self.reader.lock() {
            if reader_guard.is_none() {
                *reader_guard = open_reader_db(&self.data_dir).ok();
            }
            if let Some(conn) = reader_guard.as_ref() {
                // Frecency re-rank (see `rank_score`). Empty query: most-used files first.
                if trimmed.is_empty() {
                    let top = load_top_usage(conn, limit * 2);
                    let mut scored: Vec<(i64, f64)> = top
                        .iter()
                        .map(|&(id, c, t)| (id, rank_score(0, 1, c, t)))
                        .collect();
                    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
                    candidate_ids.retain(|id| !scored.iter().any(|(s, _)| s == id));
                    candidate_ids.splice(0..0, scored.into_iter().map(|(id, _)| id));
                } else {
                    let usage = load_usage(conn, &candidate_ids);
                    let n = candidate_ids.len();
                    let mut scored: Vec<(i64, f64)> = candidate_ids
                        .iter()
                        .enumerate()
                        .map(|(rank, &id)| {
                            let (c, t) = usage.get(&id).copied().unwrap_or((0, 0));
                            (id, rank_score(rank, n, c, t))
                        })
                        .collect();
                    scored.sort_by(|a, b| b.1.total_cmp(&a.1)); // stable: ties keep text order
                    candidate_ids = scored.into_iter().map(|(id, _)| id).collect();
                }
                let paths = resolve_full_paths_batch(conn, &candidate_ids).unwrap_or_default();
                let meta_map = fetch_metadata_batch(conn, &candidate_ids);
                let user_home = std::env::var("USERPROFILE").ok();

                for id in candidate_ids {
                    if items.len() >= limit {
                        break;
                    }
                    let Some(full_path) = paths.get(&id) else {
                        continue;
                    };
                    let Some(meta) = meta_map.get(&id) else {
                        continue;
                    };

                    let ext_str = meta.extension.as_deref().unwrap_or("");
                    let is_app = !meta.is_dir && matches!(ext_str, "exe" | "lnk" | "appref-ms");

                    match tab {
                        FilterTab::Files if meta.is_dir => continue,
                        FilterTab::Folders if !meta.is_dir => continue,
                        FilterTab::Apps if !is_app => continue,
                        _ => {}
                    }

                    if let Some(ref ext_filter) = parsed.extension {
                        if meta.extension.as_deref() != Some(ext_filter.as_str()) {
                            continue;
                        }
                    }
                    if let Some(ref path_filter) = parsed.path {
                        if !full_path
                            .to_ascii_lowercase()
                            .contains(&path_filter.to_ascii_lowercase())
                        {
                            continue;
                        }
                    }

                    let where_display = format_where(full_path, user_home.as_deref());
                    let size_display = if meta.is_dir {
                        "Folder".to_string()
                    } else {
                        format_size(meta.size_bytes)
                    };
                    let created_display = format_relative_time(meta.creation_time_100ns);
                    let modified_display = format_relative_time(meta.modified_time_100ns);

                    let subtitle = if is_app {
                        "App".to_string()
                    } else if meta.is_dir {
                        full_path.clone()
                    } else {
                        let folder_name = Path::new(full_path)
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or(&where_display);
                        format!("{folder_name}  •  {size_display}  •  Modified {modified_display}")
                    };

                    let display_name = if is_app && ext_str == "lnk" {
                        meta.name
                            .strip_suffix(".lnk")
                            .unwrap_or(&meta.name)
                            .to_string()
                    } else {
                        meta.name.clone()
                    };

                    items.push(FileResultItem {
                        entry_id: id,
                        name: display_name,
                        full_path: full_path.clone(),
                        subtitle,
                        extension: meta.extension.clone(),
                        is_dir: meta.is_dir,
                        is_app,
                        is_web: false,
                        size_display,
                        created_display,
                        modified_display,
                        where_display,
                    });
                }
            }
        }

        // In `All` tab, if user typed a query and there's room, append a Web Search fallback at the bottom.
        if tab == FilterTab::All && !trimmed.is_empty() && items.len() < limit {
            items.push(make_web_item(trimmed));
        }

        SearchOutput {
            items,
            elapsed: started.elapsed(),
            total_indexed,
        }
    }
}

/// Ranking score: `text + 0.1 * ln(1 + open_count) * 0.5^(days_since_last_open / 14)`
/// where `text = 1 - rank/n` (1.0 = best text match). Usage can lift a result by at most
/// a few dozen positions, so a strong text match still beats a weak one with few opens.
fn rank_score(rank: usize, n: usize, open_count: i64, last_opened_ms: i64) -> f64 {
    let text = 1.0 - rank as f64 / n.max(1) as f64;
    if open_count <= 0 {
        return text;
    }
    let days = ((now_ms() - last_opened_ms).max(0) as f64) / 86_400_000.0;
    text + 0.1 * (1.0 + open_count as f64).ln() * 0.5f64.powf(days / 14.0)
}

fn load_usage(conn: &Connection, ids: &[i64]) -> HashMap<i64, (i64, i64)> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return out;
    }
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let sql = format!("SELECT entry_id, open_count, last_opened_ms FROM entry_usage WHERE entry_id IN ({list})");
    if let Ok(mut st) = conn.prepare(&sql) {
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn load_top_usage(conn: &Connection, limit: usize) -> Vec<(i64, i64, i64)> {
    let Ok(mut st) = conn.prepare(
        "SELECT entry_id, open_count, last_opened_ms FROM entry_usage ORDER BY last_opened_ms DESC LIMIT ?1",
    ) else {
        return Vec::new();
    };
    st.query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod rank_tests {
    use super::*;

    #[test]
    fn frecency_ranking() {
        let now = now_ms();
        // Equal text rank: often-opened + recent beats never-opened.
        assert!(rank_score(5, 100, 20, now) > rank_score(5, 100, 0, 0));
        // Recent beats stale at equal counts.
        assert!(rank_score(5, 100, 5, now) > rank_score(5, 100, 5, now - 90 * 86_400_000));
        // Strong text match (no opens) beats a weak match with a few opens.
        assert!(rank_score(0, 100, 0, 0) > rank_score(80, 100, 3, now));
    }
}

fn make_web_item(query: &str) -> FileResultItem {
    FileResultItem {
        entry_id: 0,
        name: format!("Search Web for \"{query}\""),
        full_path: format!("https://www.google.com/search?q={}", url_encode(query)),
        subtitle: "google.com".to_string(),
        extension: None,
        is_dir: false,
        is_app: false,
        is_web: true,
        size_display: "Web".to_string(),
        created_display: "—".to_string(),
        modified_display: "—".to_string(),
        where_display: "Default Browser".to_string(),
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Collects targets in priority order: Start Menu Apps -> User profile -> All fixed drives.
fn collect_computer_targets() -> Vec<(String, PathBuf)> {
    // Demo/screenshot mode: index only this folder (set together with FINDX_DATA_DIR).
    if let Ok(root) = std::env::var("FINDX_ONLY_ROOT") {
        return vec![("Demo".into(), PathBuf::from(root))];
    }
    let mut targets = Vec::new();
    let mut seen = HashSet::new();

    let mut push_unique = |label: String, path: PathBuf| {
        if path.is_dir() {
            if let Ok(canon) = path.canonicalize() {
                if seen.insert(canon.clone()) {
                    targets.push((label, canon));
                }
            }
        }
    };

    // 1. Start Menu Apps (fast, makes Apps tab immediately useful)
    if let Ok(pd) = std::env::var("ProgramData") {
        push_unique(
            "Start Menu Apps".into(),
            PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs"),
        );
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        push_unique(
            "User Apps".into(),
            PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"),
        );
    }

    // 2. User home folders (Desktop, Documents, Downloads)
    if let Ok(home) = std::env::var("USERPROFILE") {
        let home_path = PathBuf::from(&home);
        for sub in ["Desktop", "Documents", "Downloads"] {
            push_unique(sub.to_string(), home_path.join(sub));
        }
    }

    // 3. All fixed local drives (C:\, D:\, ...)
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
        const DRIVE_FIXED: u32 = 3;

        let mask = unsafe { GetLogicalDrives() };
        for i in 0..26u8 {
            if (mask & (1 << i)) != 0 {
                let letter = (b'A' + i) as char;
                let root_str = format!("{letter}:\\");
                let wroot: Vec<u16> = root_str.encode_utf16().chain(Some(0)).collect();
                let dtype = unsafe { GetDriveTypeW(PCWSTR(wroot.as_ptr())) };
                if dtype == DRIVE_FIXED {
                    push_unique(format!("Drive {letter}:"), PathBuf::from(&root_str));
                }
            }
        }
    }

    targets
}

fn resolve_entry(conn: &Connection, volume_id: i64, root_id: i64, root: &Path, dir: &Path) -> Option<i64> {
    let mut id = root_id;
    for c in dir.strip_prefix(root).ok()?.components() {
        let name = fold_name(&c.as_os_str().to_string_lossy());
        id = conn
            .query_row(
                "SELECT id FROM entries WHERE volume_id = ?1 AND parent_entry_id = ?2 AND name_folded = ?3",
                params![volume_id, id, name],
                |r| r.get(0),
            )
            .ok()?;
    }
    Some(id)
}

/// Syncs the direct children of `dir` into SQLite; new subdirectories are pushed on `stack`.
fn reconcile_dir(
    tx: &rusqlite::Transaction,
    volume_id: i64,
    gen: i64,
    ts: i64,
    dir: &Path,
    dir_id: i64,
    stack: &mut Vec<(PathBuf, i64)>,
) -> Result<(), String> {
    let Ok(listed) = read_directory_entries(dir) else {
        return Ok(()); // unreadable (access denied / vanished): leave DB as is
    };
    let mut existing: HashSet<String> = tx
        .prepare_cached("SELECT name_folded FROM entries WHERE volume_id = ?1 AND parent_entry_id = ?2")
        .and_then(|mut st| st.query_map(params![volume_id, dir_id], |r| r.get(0))?.collect())
        .map_err(|e| e.to_string())?;
    let repo = FindXRepository::new(tx);
    let mut present = HashSet::new();
    for meta in listed {
        if should_skip_relative_name(&meta.name) {
            continue;
        }
        let id = &meta.identity;
        let name_folded = fold_name(&meta.name);
        let extension = if id.is_dir {
            None
        } else {
            Path::new(&meta.name).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
        };
        let entry = RepoEntry {
            volume_id,
            parent_entry_id: dir_id,
            win_file_id: id.win_file_id,
            creation_time_100ns: id.creation_time_100ns,
            modified_time_100ns: id.modified_time_100ns,
            size_bytes: i64::try_from(id.size_bytes).unwrap_or(i64::MAX),
            is_dir: id.is_dir,
            win_attributes: i64::from(id.win_attributes),
            name: meta.name.clone(),
            name_folded: name_folded.clone(),
            extension,
            seen_gen: gen,
        };
        let entry_id = repo.upsert_entry(&entry, ts).map_err(|e| e.to_string())?;
        if id.is_dir && !existing.contains(&name_folded) {
            stack.push((dir.join(&meta.name), entry_id));
        }
        present.insert(name_folded);
    }
    existing.retain(|n| !present.contains(n));
    for gone in existing {
        tx.execute(
            "DELETE FROM entries WHERE volume_id = ?1 AND parent_entry_id = ?2 AND name_folded = ?3",
            params![volume_id, dir_id, gone],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

struct EntryMetaRow {
    name: String,
    extension: Option<String>,
    is_dir: bool,
    size_bytes: i64,
    creation_time_100ns: Option<i64>,
    modified_time_100ns: Option<i64>,
}

fn fetch_metadata_batch(conn: &Connection, ids: &[i64]) -> HashMap<i64, EntryMetaRow> {
    let mut map = HashMap::with_capacity(ids.len());
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT e.name, e.extension, e.is_dir, f.size_bytes, f.creation_time_100ns, f.modified_time_100ns
         FROM entries e
         JOIN file_objects f ON f.id = e.file_object_id
         WHERE e.id = ?1",
    ) else {
        return map;
    };
    for &id in ids {
        if let Ok(Some(row)) = stmt
            .query_row(params![id], |r| {
                Ok(EntryMetaRow {
                    name: r.get(0)?,
                    extension: r.get(1)?,
                    is_dir: r.get::<_, i64>(2)? != 0,
                    size_bytes: r.get(3)?,
                    creation_time_100ns: r.get(4)?,
                    modified_time_100ns: r.get(5)?,
                })
            })
            .optional()
        {
            map.insert(id, row);
        }
    }
    map
}

fn resolve_data_dir() -> Result<PathBuf, String> {
    if let Ok(dir) = std::env::var("FINDX_DATA_DIR") {
        return Ok(PathBuf::from(dir));
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return Ok(PathBuf::from(local_app_data).join("FindX"));
    }
    std::env::current_dir()
        .map(|d| d.join(".findx"))
        .map_err(|e| e.to_string())
}

fn open_writer_db(data_dir: &Path) -> Result<Connection, String> {
    let conn = Connection::open(data_dir.join("findx.sqlite3")).map_err(|e| e.to_string())?;
    configure_writer_connection(&conn).map_err(|e| e.to_string())?;
    findx_core::db_repository::migrate(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

fn open_reader_db(data_dir: &Path) -> Result<Connection, String> {
    let path = data_dir.join("findx.sqlite3");
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    configure_reader_connection(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

fn display_root(root: &Path) -> String {
    let raw = root.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    };
    let trimmed = stripped.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_where(full_path: &str, user_home: Option<&str>) -> String {
    let parent = Path::new(full_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| full_path.to_string());
    if let Some(home) = user_home {
        if let Some(rest) = parent.strip_prefix(home) {
            let clean = rest.replace('\\', "/");
            return if clean.is_empty() {
                "~".into()
            } else {
                format!("~{clean}")
            };
        }
    }
    parent
}

fn format_size(bytes: i64) -> String {
    if bytes < 0 {
        return "0 bytes".to_string();
    }
    let b = bytes as u64;
    if b < 1024 {
        format!("{b} bytes")
    } else if b < 1024 * 1024 {
        format!("{:.1} KB", b as f64 / 1024.0)
    } else if b < 1024 * 1024 * 1024 {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", b as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn format_relative_time(ft_100ns: Option<i64>) -> String {
    let Some(ft) = ft_100ns else {
        return "—".to_string();
    };
    if ft <= UNIX_TO_WINDOWS_100NS {
        return "—".to_string();
    }
    let unix_secs = (ft - UNIX_TO_WINDOWS_100NS) / 10_000_000;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = (now_secs - unix_secs).max(0);
    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else if diff < 86_400 * 30 {
        format!("{}d ago", diff / 86_400)
    } else {
        format!("{}mo ago", diff / (86_400 * 30))
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
