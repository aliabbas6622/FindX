use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::collections::HashMap;

/// Applies the recommended writer connection pragmas (WAL, NORMAL sync, memory temp_store,
/// 256 MiB mmap, 64 MiB cache, 64 MiB journal_size_limit, foreign keys, recursive triggers).
pub fn configure_writer_connection(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "recursive_triggers", "ON")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "mmap_size", 268_435_456_i64)?;
    conn.pragma_update(None, "cache_size", -65_536_i64)?;
    conn.pragma_update(None, "journal_size_limit", 67_108_864_i64)?;
    Ok(())
}

/// Applies the recommended read-only connection pragmas.
pub fn configure_reader_connection(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "query_only", "ON")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "mmap_size", 134_217_728_i64)?;
    conn.pragma_update(None, "cache_size", -16_384_i64)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct VolumeRow {
    pub id: i64,
    pub volume_guid: String,
    pub mount_point: String,
    pub fs_type: String,
    pub watch_mode: String,
    pub usn_journal_id: Option<u64>,
    pub first_usn: i64,
    pub lowest_valid_usn: i64,
    pub last_processed_usn: i64,
    pub reconcile_gen: i64,
}

#[derive(Debug, Clone)]
pub struct DiscoveredEntry {
    pub volume_id: i64,
    pub parent_entry_id: i64,
    pub win_file_id: Option<[u8; 16]>,
    pub creation_time_100ns: Option<i64>,
    pub modified_time_100ns: Option<i64>,
    pub size_bytes: i64,
    pub is_dir: bool,
    pub win_attributes: i64,
    pub name: String,
    pub name_folded: String,
    pub extension: Option<String>,
    pub seen_gen: i64,
}

pub struct FindXRepository<'a> {
    tx: &'a Transaction<'a>,
}

impl<'a> FindXRepository<'a> {
    pub fn new(tx: &'a Transaction<'a>) -> Self {
        Self { tx }
    }

    /// Resolves or creates a physical `file_object`, detecting NTFS File-ID reuse via `creation_time_100ns`.
    pub fn upsert_file_object(&self, item: &DiscoveredEntry) -> rusqlite::Result<(i64, bool)> {
        if let (Some(fid), Some(ctime)) = (item.win_file_id, item.creation_time_100ns) {
            let existing: Option<(i64, Option<i64>, Option<i64>, i64)> = self
                .tx
                .prepare_cached(
                    "SELECT id, creation_time_100ns, modified_time_100ns, size_bytes
                     FROM file_objects
                     WHERE volume_id = ?1 AND win_file_id = ?2
                     ORDER BY id DESC LIMIT 1",
                )?
                .query_row(params![item.volume_id, fid.as_slice()], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()?;

            if let Some((obj_id, Some(old_ctime), old_mtime, old_size)) = existing {
                if old_ctime == ctime {
                    let content_changed =
                        old_mtime != item.modified_time_100ns || old_size != item.size_bytes;
                    if content_changed || item.win_attributes != 0 {
                        self.tx
                            .prepare_cached(
                                "UPDATE file_objects
                                 SET modified_time_100ns = ?1,
                                     size_bytes = ?2,
                                     win_attributes = ?3,
                                     extract_status = CASE WHEN ?4 AND is_dir = 0 THEN 'pending' ELSE extract_status END
                                 WHERE id = ?5",
                            )?
                            .execute(params![
                                item.modified_time_100ns,
                                item.size_bytes,
                                item.win_attributes,
                                content_changed,
                                obj_id
                            ])?;
                    }
                    return Ok((obj_id, false));
                }
                // creation_time_100ns mismatch => NTFS MFT slot / File-ID was recycled for a new file
                self.tx
                    .prepare_cached("UPDATE file_objects SET win_file_id = NULL WHERE id = ?1")?
                    .execute(params![obj_id])?;
            }
        }

        let initial_status = if item.is_dir { "metadata_only" } else { "pending" };
        let id: i64 = self
            .tx
            .prepare_cached(
                "INSERT INTO file_objects (
                    volume_id, win_file_id, creation_time_100ns, modified_time_100ns,
                    size_bytes, is_dir, win_attributes, extract_status
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 RETURNING id",
            )?
            .query_row(
                params![
                    item.volume_id,
                    item.win_file_id.as_ref().map(|b| b.as_slice()),
                    item.creation_time_100ns,
                    item.modified_time_100ns,
                    item.size_bytes,
                    item.is_dir as i64,
                    item.win_attributes,
                    initial_status
                ],
                |r| r.get(0),
            )?;
        Ok((id, true))
    }

    /// Upserts a directory entry (supporting multiple hard links to the same `file_object_id`).
    pub fn upsert_entry(&self, item: &DiscoveredEntry, now_ms: i64) -> rusqlite::Result<i64> {
        let (file_object_id, _) = self.upsert_file_object(item)?;

        self.tx
            .prepare_cached(
                "INSERT INTO entries (
                    volume_id, parent_entry_id, file_object_id, name, name_folded,
                    extension, is_dir, seen_gen, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
                 ON CONFLICT(volume_id, parent_entry_id, name_folded) DO UPDATE SET
                    file_object_id = excluded.file_object_id,
                    name = excluded.name,
                    extension = excluded.extension,
                    is_dir = excluded.is_dir,
                    seen_gen = excluded.seen_gen,
                    updated_at_ms = excluded.updated_at_ms
                 RETURNING id",
            )?
            .query_row(
                params![
                    item.volume_id,
                    item.parent_entry_id,
                    file_object_id,
                    item.name,
                    item.name_folded,
                    item.extension,
                    item.is_dir as i64,
                    item.seen_gen,
                    now_ms
                ],
                |r| r.get(0),
            )
    }

    /// Renames or moves an entry with collision eviction, cycle guard, and descendant Tantivy sync.
    pub fn rename_or_move_entry(
        &self,
        entry_id: i64,
        new_parent_entry_id: i64,
        new_name: &str,
        new_name_folded: &str,
        new_extension: Option<&str>,
        now_ms: i64,
    ) -> rusqlite::Result<()> {
        if entry_id == new_parent_entry_id {
            return Err(rusqlite::Error::InvalidQuery);
        }

        // Prevent cycles if out-of-order USN directory moves arrive
        let is_cycle: i64 = self.tx.query_row(
            "WITH RECURSIVE ancestors(id) AS (
                SELECT parent_entry_id FROM entries WHERE id = ?1
                UNION ALL
                SELECT e.parent_entry_id FROM entries e JOIN ancestors a ON e.id = a.id
                WHERE e.parent_entry_id IS NOT NULL
             )
             SELECT EXISTS(SELECT 1 FROM ancestors WHERE id = ?2)",
            params![new_parent_entry_id, entry_id],
            |r| r.get(0),
        )?;
        if is_cycle == 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }

        let (volume_id, is_dir): (i64, i64) = self.tx.query_row(
            "SELECT volume_id, is_dir FROM entries WHERE id = ?1",
            params![entry_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        // Evict superseded destination entry on overwrite rename
        self.tx.execute(
            "DELETE FROM entries
             WHERE volume_id = ?1
               AND parent_entry_id = ?2
               AND name_folded = ?3
               AND id != ?4",
            params![volume_id, new_parent_entry_id, new_name_folded, entry_id],
        )?;

        self.tx.execute(
            "UPDATE entries
             SET parent_entry_id = ?1,
                 name = ?2,
                 name_folded = ?3,
                 extension = ?4,
                 updated_at_ms = ?5
             WHERE id = ?6",
            params![
                new_parent_entry_id,
                new_name,
                new_name_folded,
                new_extension,
                now_ms,
                entry_id
            ],
        )?;

        if is_dir == 1 {
            self.tx.execute(
                "WITH RECURSIVE descendants(id) AS (
                    SELECT id FROM entries WHERE parent_entry_id = ?1
                    UNION ALL
                    SELECT e.id FROM entries e JOIN descendants d ON e.parent_entry_id = d.id
                 )
                 INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
                 SELECT 'tantivy', 'upsert_entry', id, NULL, ?2
                 FROM descendants
                 WHERE true
                 ON CONFLICT (coalesce_key) DO UPDATE SET
                    op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1",
                params![entry_id, now_ms],
            )?;
        }
        Ok(())
    }

    /// Reconstructs full Windows path from parent pointers via recursive CTE.
    pub fn resolve_full_path(&self, entry_id: i64) -> rusqlite::Result<Option<String>> {
        resolve_full_path(self.tx, entry_id)
    }

    /// Atomically activates a newly built embedding model profile once all chunks are embedded.
    pub fn activate_embedding_model(&self, new_model_id: i64, now_ms: i64) -> rusqlite::Result<()> {
        let pending_count: i64 = self.tx.query_row(
            "SELECT COUNT(*) FROM chunk_embeddings WHERE model_id = ?1 AND status IN ('pending', 'failed')",
            params![new_model_id],
            |r| r.get(0),
        )?;
        if pending_count > 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }

        self.tx.execute(
            "UPDATE embedding_models
             SET lifecycle_state = CASE
                 WHEN id = ?1 THEN 'active'
                 WHEN lifecycle_state = 'active' THEN 'ready'
                 ELSE lifecycle_state
             END,
             activated_at_ms = CASE WHEN id = ?1 THEN ?2 ELSE activated_at_ms END
             WHERE id = ?1 OR lifecycle_state = 'active'",
            params![new_model_id, now_ms],
        )?;
        Ok(())
    }
}

/// Brings a database up to the current schema. Safe on fresh, old and current files.
/// ponytail: probes for the objects each migration adds instead of a version table;
/// switch to `PRAGMA user_version` once there are more than a handful of migrations.
pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let has = |sql: &str| -> rusqlite::Result<bool> {
        conn.query_row(sql, [], |_| Ok(())).optional().map(|r| r.is_some())
    };
    if !has("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'volumes'")? {
        conn.execute_batch(include_str!("../../../migrations/0001_init.sql"))?;
    }
    if !has("SELECT 1 FROM pragma_table_xinfo('pending_store_ops') WHERE name = 'seq'")? {
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE; {} COMMIT;",
            include_str!("../../../migrations/0003_outbox_coalesce.sql")
        ))?;
    }
    if !has("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'entry_usage'")? {
        conn.execute_batch(include_str!("../../../migrations/0004_entry_usage.sql"))?;
    }
    Ok(())
}

/// Reconstructs full Windows path from parent pointers via recursive CTE.
pub fn resolve_full_path(conn: &Connection, entry_id: i64) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(
        "WITH RECURSIVE chain(id, parent_entry_id, name, volume_id, depth) AS (
            SELECT id, parent_entry_id, name, volume_id, 0
            FROM entries WHERE id = ?1
            UNION ALL
            SELECT e.id, e.parent_entry_id, e.name, e.volume_id, c.depth + 1
            FROM entries e JOIN chain c ON e.id = c.parent_entry_id
        )
        SELECT v.mount_point || char(92) || COALESCE(
            (SELECT group_concat(name, char(92))
             FROM (SELECT name FROM chain WHERE parent_entry_id IS NOT NULL ORDER BY depth DESC)),
            ''
        )
        FROM volumes v
        WHERE v.id = (SELECT volume_id FROM chain LIMIT 1)",
    )?
    .query_row(params![entry_id], |r| r.get(0))
    .optional()
}

/// Batch-resolves full Windows paths for a slice of `entry_id`s, caching parent
/// chains and volume mount points across the batch to avoid N recursive CTEs.
pub fn resolve_full_paths_batch(
    conn: &Connection,
    entry_ids: &[i64],
) -> rusqlite::Result<HashMap<i64, String>> {
    let mut resolved = HashMap::with_capacity(entry_ids.len());
    if entry_ids.is_empty() {
        return Ok(resolved);
    }

    let mut mount_points: HashMap<i64, String> = HashMap::new();
    let mut entry_nodes: HashMap<i64, (Option<i64>, String, i64)> = HashMap::new();

    let mut entry_stmt = conn.prepare_cached(
        "SELECT parent_entry_id, name, volume_id FROM entries WHERE id = ?1",
    )?;
    let mut vol_stmt = conn.prepare_cached("SELECT mount_point FROM volumes WHERE id = ?1")?;

    let mut stack: Vec<i64> = Vec::new();
    for &target_id in entry_ids {
        if resolved.contains_key(&target_id) {
            continue;
        }
        let mut cursor = Some(target_id);
        let mut valid = true;
        while let Some(id) = cursor {
            if resolved.contains_key(&id) {
                break;
            }
            if let Some((parent_id, _, _)) = entry_nodes.get(&id) {
                stack.push(id);
                cursor = *parent_id;
                continue;
            }
            let row: Option<(Option<i64>, String, i64)> = entry_stmt
                .query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            let Some((parent_id, name, volume_id)) = row else {
                valid = false;
                break;
            };
            entry_nodes.insert(id, (parent_id, name, volume_id));
            stack.push(id);
            cursor = parent_id;
        }

        if !valid {
            stack.clear();
            continue;
        }

        while let Some(id) = stack.pop() {
            let (parent_id, ref name, volume_id) = entry_nodes[&id];
            let full_path = match parent_id {
                None => {
                    let mount = if let Some(m) = mount_points.get(&volume_id) {
                        m.clone()
                    } else {
                        let m: String = vol_stmt.query_row(params![volume_id], |r| r.get(0))?;
                        mount_points.insert(volume_id, m.clone());
                        m
                    };
                    format!("{mount}\\")
                }
                Some(pid) => {
                    let parent_path = &resolved[&pid];
                    if parent_path.ends_with('\\') {
                        format!("{parent_path}{name}")
                    } else {
                        format!("{parent_path}\\{name}")
                    }
                }
            };
            resolved.insert(id, full_path);
        }
    }

    Ok(resolved)
}

#[cfg(test)]
mod migrate_tests {
    #[test]
    fn migrate_is_idempotent_and_upgrades_0001_databases() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../../migrations/0001_init.sql")).unwrap();
        super::migrate(&conn).unwrap(); // upgrade path
        super::migrate(&conn).unwrap(); // no-op
        let fresh = rusqlite::Connection::open_in_memory().unwrap();
        super::migrate(&fresh).unwrap(); // fresh path
        for c in [&conn, &fresh] {
            let seq: i64 = c
                .query_row("SELECT COUNT(*) FROM pragma_table_xinfo('pending_store_ops') WHERE name = 'seq'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(seq, 1);
            let usage: i64 = c
                .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'entry_usage'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(usage, 1);
        }
    }
}
