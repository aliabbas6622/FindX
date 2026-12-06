use crate::db_repository::{DiscoveredEntry as RepoEntry, FindXRepository};
use crate::fs::scan_directory_tree;
use crate::winfs::fold_name;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanSummary {
    pub generation: i64,
    pub seen_entries: usize,
    pub pruned_entries: usize,
}

/// Full reconciliation pass for one volume root.
///
/// Every discovered entry is upserted with the new generation, then entries of
/// that volume not seen in this pass are deleted. Deletes cascade through child
/// directories and fire the Tantivy delete triggers, so the outbox converges
/// the index without this function touching Tantivy directly.
pub fn reconcile_directory_tree(
    tx: &rusqlite::Transaction<'_>,
    volume_id: i64,
    root: &Path,
    now_ms: i64,
) -> Result<ScanSummary, String> {
    let root_entry_id: i64 = tx
        .query_row(
            "SELECT id FROM entries WHERE volume_id = ?1 AND parent_entry_id IS NULL",
            params![volume_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("volume {volume_id} has no synthetic root entry"))?;

    let previous_gen: i64 = tx
        .query_row(
            "SELECT reconcile_gen FROM volumes WHERE id = ?1",
            params![volume_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let generation = previous_gen + 1;

    tx.execute(
        "UPDATE volumes SET reconcile_gen = ?1, last_full_scan_at = ?2 WHERE id = ?3",
        params![generation, now_ms, volume_id],
    )
    .map_err(|e| e.to_string())?;

    let discovered = scan_directory_tree(root).map_err(|e| e.to_string())?;

    let mut directory_ids: HashMap<PathBuf, i64> = HashMap::new();
    directory_ids.insert(root.to_path_buf(), root_entry_id);

    let repo = FindXRepository::new(tx);
    let mut seen_entries = 0usize;

    for item in &discovered {
        let Some(parent_path) = item.path.parent() else {
            continue;
        };
        let Some(&parent_entry_id) = directory_ids.get(parent_path) else {
            // Parent was skipped (access denied / policy); skip the subtree item.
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

        let entry_id = repo
            .upsert_entry(&repo_entry, now_ms)
            .map_err(|e| e.to_string())?;
        seen_entries += 1;

        if item.is_dir {
            directory_ids.insert(item.path.clone(), entry_id);
        }
    }

    // The synthetic root is never produced by the directory walk.
    tx.execute(
        "UPDATE entries SET seen_gen = ?1 WHERE id = ?2",
        params![generation, root_entry_id],
    )
    .map_err(|e| e.to_string())?;

    // Count stale rows before deleting so the summary reflects cascade removal
    // of descendants as well as direct deletes.
    let pruned_entries: usize = tx
        .query_row(
            "SELECT COUNT(*) FROM entries
             WHERE volume_id = ?1
               AND parent_entry_id IS NOT NULL
               AND seen_gen != ?2",
            params![volume_id, generation],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| e.to_string())? as usize;

    tx.execute(
        "DELETE FROM entries
         WHERE volume_id = ?1
           AND parent_entry_id IS NOT NULL
           AND seen_gen != ?2",
        params![volume_id, generation],
    )
    .map_err(|e| e.to_string())?;

    Ok(ScanSummary {
        generation,
        seen_entries,
        pruned_entries,
    })
}

/// Seeds a volume and its synthetic root entry if missing, returning the
/// volume id.
pub fn ensure_volume(
    conn: &Connection,
    volume_guid: &str,
    mount_point: &str,
    fs_type: &str,
    watch_mode: &str,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO volumes (volume_guid, mount_point, fs_type, watch_mode)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(volume_guid) DO UPDATE SET mount_point = excluded.mount_point",
        params![volume_guid, mount_point, fs_type, watch_mode],
    )?;
    let volume_id: i64 = conn.query_row(
        "SELECT id FROM volumes WHERE volume_guid = ?1",
        params![volume_guid],
        |r| r.get(0),
    )?;

    let root_exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM entries WHERE volume_id = ?1 AND parent_entry_id IS NULL",
            params![volume_id],
            |r| r.get(0),
        )
        .optional()?;
    if root_exists.is_some() {
        return Ok(volume_id);
    }

    conn.execute(
        "INSERT INTO file_objects (volume_id, modified_time_100ns, size_bytes, is_dir, extract_status)
         VALUES (?1, 0, 0, 1, 'metadata_only')",
        params![volume_id],
    )?;
    let file_object_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO entries (
            volume_id, parent_entry_id, file_object_id, name, name_folded,
            extension, is_dir, seen_gen, created_at_ms, updated_at_ms
         ) VALUES (?1, NULL, ?2, '', '', NULL, 1, 0, 0, 0)",
        params![volume_id, file_object_id],
    )?;
    Ok(volume_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_repository::resolve_full_path;
    use std::fs;

    const SCHEMA_SQL: &str = concat!(
        include_str!("../../../migrations/0001_init.sql"),
        "\n",
        include_str!("../../../migrations/0003_outbox_coalesce.sql")
    );

    fn setup() -> (tempfile::TempDir, Connection, i64) {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA recursive_triggers = ON;")
            .unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        let volume_id = ensure_volume(&conn, "test-volume", "C:", "NTFS", "usn_journal").unwrap();
        (dir, conn, volume_id)
    }

    fn reconcile(conn: &mut Connection, volume_id: i64, root: &Path) -> ScanSummary {
        let tx = conn.transaction().unwrap();
        let summary = reconcile_directory_tree(&tx, volume_id, root, 1_700_000_000_000).unwrap();
        tx.commit().unwrap();
        summary
    }

    fn entry_id_for(conn: &Connection, name: &str) -> i64 {
        conn.query_row(
            "SELECT id FROM entries WHERE name = ?1 AND parent_entry_id IS NOT NULL",
            params![name],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn scan_converges_nested_tree_and_hard_links() {
        let (dir, mut conn, volume_id) = setup();
        let projects = dir.path().join("Projects");
        fs::create_dir_all(projects.join("FindX")).unwrap();
        fs::write(projects.join("FindX").join("README.MD"), b"# FindX").unwrap();
        fs::hard_link(
            projects.join("FindX").join("README.MD"),
            projects.join("FindX").join("README-link.MD"),
        )
        .unwrap();

        let summary = reconcile(&mut conn, volume_id, dir.path());
        assert_eq!(summary.generation, 1);
        assert_eq!(summary.seen_entries, 4);
        assert_eq!(summary.pruned_entries, 0);

        let readme_id = entry_id_for(&conn, "README.MD");
        let readme_path = resolve_full_path(&conn, readme_id).unwrap().unwrap();
        assert!(readme_path.ends_with(r"Projects\FindX\README.MD"), "{readme_path}");

        let folded: String = conn
            .query_row(
                "SELECT name_folded FROM entries WHERE id = ?1",
                params![readme_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(folded, "readme.md");

        let object_ids: Vec<i64> = conn
            .prepare("SELECT file_object_id FROM entries WHERE name LIKE 'README%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(object_ids.len(), 2);
        assert_eq!(object_ids[0], object_ids[1], "hard links must share one file_object");
    }

    #[test]
    fn rescan_prunes_deleted_and_tracks_renamed_directories() {
        let (dir, mut conn, volume_id) = setup();
        let docs = dir.path().join("Docs");
        fs::create_dir_all(docs.join("Draft")).unwrap();
        fs::write(docs.join("Draft").join("plan.txt"), b"v1").unwrap();
        reconcile(&mut conn, volume_id, dir.path());

        fs::rename(docs.join("Draft"), docs.join("Final")).unwrap();
        fs::remove_file(docs.join("Final").join("plan.txt")).unwrap();

        let summary = reconcile(&mut conn, volume_id, dir.path());
        assert_eq!(summary.generation, 2);
        assert_eq!(summary.pruned_entries, 2);

        let names: Vec<String> = conn
            .prepare("SELECT name FROM entries WHERE parent_entry_id IS NOT NULL ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(names, vec!["Docs", "Final"]);

        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pending_store_ops
                 WHERE target_store = 'tantivy' AND op_type = 'delete_entry'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending, 2, "pruned entries must enqueue Tantivy deletes");
    }

    #[test]
    fn rescans_are_stable_when_nothing_changed() {
        let (dir, mut conn, volume_id) = setup();
        fs::write(dir.path().join("stable.txt"), b"same").unwrap();
        reconcile(&mut conn, volume_id, dir.path());
        let after_first: i64 = conn
            .query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))
            .unwrap();

        let summary = reconcile(&mut conn, volume_id, dir.path());
        let after_second: i64 = conn
            .query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(summary.pruned_entries, 0);
        assert_eq!(after_first, after_second);
    }

    #[test]
    fn generation_is_tracked_per_volume_not_by_volume_id() {
        // Regression: the UPDATE used `WHERE id = ?1` (the generation), so only volume 1 advanced.
        let (dir, mut conn, _first) = setup();
        let second = ensure_volume(&conn, "second-volume", "D:", "NTFS", "usn_journal").unwrap();
        fs::write(dir.path().join("gone.txt"), b"x").unwrap();
        reconcile(&mut conn, second, dir.path());
        fs::remove_file(dir.path().join("gone.txt")).unwrap();

        let summary = reconcile(&mut conn, second, dir.path());
        assert_eq!(summary.generation, 2);
        assert_eq!(summary.pruned_entries, 1, "deleted file on volume 2 must be pruned");
        let scanned: Option<i64> = conn
            .query_row("SELECT last_full_scan_at FROM volumes WHERE id = ?1", params![second], |r| r.get(0))
            .unwrap();
        assert!(scanned.is_some());
    }
}
