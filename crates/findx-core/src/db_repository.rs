use rusqlite::{params, Connection, OptionalExtension, Transaction};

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
                .query_row(
                    "SELECT id, creation_time_100ns, modified_time_100ns, size_bytes
                     FROM file_objects
                     WHERE volume_id = ?1 AND win_file_id = ?2
                     ORDER BY id DESC LIMIT 1",
                    params![item.volume_id, fid.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;

            if let Some((obj_id, Some(old_ctime), old_mtime, old_size)) = existing {
                if old_ctime == ctime {
                    let content_changed =
                        old_mtime != item.modified_time_100ns || old_size != item.size_bytes;
                    self.tx.execute(
                        "UPDATE file_objects
                         SET modified_time_100ns = ?1,
                             size_bytes = ?2,
                             win_attributes = ?3,
                             extract_status = CASE WHEN ?4 AND is_dir = 0 THEN 'pending' ELSE extract_status END
                         WHERE id = ?5",
                        params![
                            item.modified_time_100ns,
                            item.size_bytes,
                            item.win_attributes,
                            content_changed,
                            obj_id
                        ],
                    )?;
                    return Ok((obj_id, false));
                }
                // creation_time_100ns mismatch => NTFS MFT slot / File-ID was recycled for a new file
                self.tx.execute(
                    "UPDATE file_objects SET win_file_id = NULL WHERE id = ?1",
                    params![obj_id],
                )?;
            }
        }

        let initial_status = if item.is_dir { "metadata_only" } else { "pending" };
        self.tx.execute(
            "INSERT INTO file_objects (
                volume_id, win_file_id, creation_time_100ns, modified_time_100ns,
                size_bytes, is_dir, win_attributes, extract_status
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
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
        )?;
        Ok((self.tx.last_insert_rowid(), true))
    }

    /// Upserts a directory entry (supporting multiple hard links to the same `file_object_id`).
    pub fn upsert_entry(&self, item: &DiscoveredEntry, now_ms: i64) -> rusqlite::Result<i64> {
        let (file_object_id, _) = self.upsert_file_object(item)?;

        let existing_entry_id: Option<i64> = self
            .tx
            .query_row(
                "SELECT id FROM entries
                 WHERE volume_id = ?1 AND parent_entry_id = ?2 AND name_folded = ?3",
                params![item.volume_id, item.parent_entry_id, item.name_folded],
                |r| r.get(0),
            )
            .optional()?;

        if let Some(entry_id) = existing_entry_id {
            self.tx.execute(
                "UPDATE entries
                 SET file_object_id = ?1,
                     name = ?2,
                     extension = ?3,
                     is_dir = ?4,
                     seen_gen = ?5,
                     updated_at_ms = ?6
                 WHERE id = ?7",
                params![
                    file_object_id,
                    item.name,
                    item.extension,
                    item.is_dir as i64,
                    item.seen_gen,
                    now_ms,
                    entry_id
                ],
            )?;
            Ok(entry_id)
        } else {
            self.tx.execute(
                "INSERT INTO entries (
                    volume_id, parent_entry_id, file_object_id, name, name_folded,
                    extension, is_dir, seen_gen, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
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
            )?;
            Ok(self.tx.last_insert_rowid())
        }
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
                 FROM descendants",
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

/// Reconstructs full Windows path from parent pointers via recursive CTE.
pub fn resolve_full_path(conn: &Connection, entry_id: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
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
        params![entry_id],
        |r| r.get(0),
    )
    .optional()
}
