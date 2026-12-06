//! Minimal runnable FindX harness: scans a directory into SQLite, drains the
//! Tantivy outbox, and answers queries with the same core pipeline the desktop
//! app will use.

use findx_core::db_repository::{configure_writer_connection, resolve_full_paths_batch};
use findx_core::fuzzy::FuzzyIndex;
use findx_core::scan::{ensure_volume, reconcile_directory_tree};
use findx_core::search::{parse_query, LexicalIndex};
use findx_core::tantivy_outbox::drain_tantivy_outbox;
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};


fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("index") => cmd_index(&args[1..]),
        Some("search") => cmd_search(&args[1..]),
        _ => {
            print_usage();
            return ExitCode::FAILURE;
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("findx: {message}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!(
        "FindX hybrid search (engine harness)\n\n\
         Usage:\n  \
         findx index <directory>\n  \
         findx search <query> [--limit N]\n\n\
         Data is stored in ./{} (override with FINDX_DATA_DIR).",
        data_dir_name()
    );
}

fn cmd_index(args: &[String]) -> Result<(), String> {
    let root = args
        .first()
        .ok_or("usage: findx index <directory>")?;
    let root = Path::new(root);
    if !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    let root = root.canonicalize().map_err(|e| e.to_string())?;

    let data_dir = data_dir()?;
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    let mut conn = open_db(&data_dir)?;

    // The harness indexes a folder rather than an entire volume, so that
    // folder becomes the synthetic root and its absolute path the mount point.
    let mount = display_root(&root);
    let volume_id = ensure_volume(
        &conn,
        &format!("cli:{mount}"),
        &mount,
        "NTFS",
        "poll",
    )
    .map_err(|e| e.to_string())?;

    let started = std::time::Instant::now();
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let summary = reconcile_directory_tree(&tx, volume_id, &root, now_ms())?;
    tx.commit().map_err(|e| e.to_string())?;
    let scan_elapsed = started.elapsed();

    let drain_batch: usize = std::env::var("FINDX_DRAIN_BATCH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8192); // each Tantivy commit costs ~100 ms; 512 made the drain 4.5x slower
    let mut index = LexicalIndex::open(&data_dir.join("tantivy")).map_err(|e| e.to_string())?;
    let mut drained = 0usize;
    loop {
        let batch = drain_tantivy_outbox(&conn, &mut index, drain_batch)?;
        drained += batch;
        if batch == 0 {
            break;
        }
    }

    let drain_elapsed = started.elapsed() - scan_elapsed;

    // Best-effort upkeep: checkpoint may return SQLITE_BUSY if a reader is active.
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    conn.execute_batch("PRAGMA optimize;").map_err(|e| e.to_string())?;

    let fuzzy = FuzzyIndex::hydrate(&conn)?;

    println!("Indexed {}", root.display());
    println!("  generation        {}", summary.generation);
    println!("  entries seen      {}", summary.seen_entries);
    println!("  entries pruned    {}", summary.pruned_entries);
    println!("  tantivy ops       {drained}");
    println!("  fuzzy index size  {}", fuzzy.len());
    println!("  scan+sqlite       {scan_elapsed:.0?}");
    println!("  tantivy drain     {drain_elapsed:.0?}");
    println!("  elapsed           {:.0?}", started.elapsed());
    Ok(())
}

fn cmd_search(args: &[String]) -> Result<(), String> {
    let mut limit = 10usize;
    let mut terms = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--limit" {
            let value = iter.next().ok_or("--limit requires a number")?;
            limit = value.parse().map_err(|_| "--limit must be a number")?;
        } else {
            terms.push(arg.as_str());
        }
    }
    let query = terms.join(" ");
    if query.trim().is_empty() {
        return Err("usage: findx search <query> [--limit N]".into());
    }

    let data_dir = data_dir()?;
    let db_path = data_dir.join("findx.sqlite3");
    if !db_path.exists() {
        return Err(format!(
            "no index found at {}; run `findx index <directory>` first",
            data_dir.display()
        ));
    }
    let conn = open_db(&data_dir)?;
    let fuzzy = FuzzyIndex::hydrate(&conn)?;
    let index = LexicalIndex::open(&data_dir.join("tantivy")).map_err(|e| e.to_string())?;
    let parsed = parse_query(&query);

    let started = std::time::Instant::now();
    let lexical = index.search_parsed(&parsed, limit).map_err(|e| e.to_string())?;
    let fuzzy_hits = fuzzy.search(&parsed.text, limit * 2);

    let mut displayed = 0usize;
    let mut seen_paths = std::collections::HashSet::new();

    for hit in &lexical {
        if displayed >= limit {
            break;
        }
        if seen_paths.insert(hit.full_path.clone()) {
            let kind = if hit.chunk_id.is_some() { "content" } else { "name" };
            println!("[{kind:7}] {}", hit.full_path);
            displayed += 1;
        }
    }

    let fuzzy_ids: Vec<i64> = fuzzy_hits.iter().map(|h| h.entry_id as i64).collect();
    let fuzzy_paths = resolve_full_paths_batch(&conn, &fuzzy_ids).map_err(|e| e.to_string())?;
    for hit in fuzzy_hits {
        if displayed >= limit {
            break;
        }
        let Some(path) = fuzzy_paths.get(&(hit.entry_id as i64)) else {
            continue;
        };
        if seen_paths.insert(path.clone()) {
            println!("[fuzzy  {:3}] {}", hit.score, path);
            displayed += 1;
        }
    }

    if displayed == 0 {
        println!("No matches for \"{query}\".");
    } else {
        println!(
            "\n{displayed} result(s) in {:.1?} ({} lexical, {} fuzzy candidates)",
            started.elapsed(),
            lexical.len(),
            fuzzy.len()
        );
    }
    Ok(())
}

fn open_db(data_dir: &Path) -> Result<Connection, String> {
    let conn = Connection::open(data_dir.join("findx.sqlite3")).map_err(|e| e.to_string())?;
    configure_writer_connection(&conn).map_err(|e| e.to_string())?;

    findx_core::db_repository::migrate(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

fn data_dir() -> Result<PathBuf, String> {
    if let Ok(dir) = std::env::var("FINDX_DATA_DIR") {
        return Ok(PathBuf::from(dir));
    }
    std::env::current_dir()
        .map(|dir| dir.join(data_dir_name()))
        .map_err(|e| e.to_string())
}

fn data_dir_name() -> &'static str {
    ".findx"
}

/// Absolute display path without the Win32 verbatim prefix, no trailing slash.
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}
