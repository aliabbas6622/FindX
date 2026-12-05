use crate::db_repository::resolve_full_path;
use crate::search::{LexicalIndex, TantivyOp};
use rusqlite::{params, Connection, OptionalExtension};

/// Drains `target_store = 'tantivy'` outbox rows in id order.
///
/// Crash-safety contract: all mutations are committed to Tantivy *before* the
/// corresponding `pending_store_ops` rows are deleted from SQLite. If the
/// process dies in between, the same ops replay idempotently because every
/// upsert performs `delete_term` before `add_document`.
pub fn drain_tantivy_outbox(
    conn: &Connection,
    index: &mut LexicalIndex,
    batch_limit: usize,
) -> Result<usize, String> {
    if batch_limit == 0 {
        return Ok(0);
    }

    let rows: Vec<(i64, String, i64)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, op_type, entity_id
                 FROM pending_store_ops
                 WHERE target_store = 'tantivy'
                 ORDER BY id ASC
                 LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map(params![batch_limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(|e| e.to_string())?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };

    if rows.is_empty() {
        return Ok(0);
    }

    let mut ops = Vec::with_capacity(rows.len());
    for (op_id, op_type, entity_id) in &rows {
        match op_type.as_str() {
            "upsert_entry" => ops.push(hydrate_entry_op(conn, *entity_id)?),
            "delete_entry" => ops.push(TantivyOp::DeleteEntry {
                entry_id: *entity_id as u64,
            }),
            "upsert_chunk" => ops.push(hydrate_chunk_op(conn, *entity_id)?),
            "delete_chunk" => ops.push(TantivyOp::DeleteChunk {
                chunk_id: *entity_id as u64,
            }),
            other => {
                return Err(format!(
                    "unsupported tantivy outbox op_type '{other}' (op id {op_id})"
                ))
            }
        }
    }

    index.apply_ops(&ops)?;

    // Tantivy commit is durable; only now is it safe to clear the outbox.
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut del = tx
            .prepare("DELETE FROM pending_store_ops WHERE id = ?1")
            .map_err(|e| e.to_string())?;
        for (op_id, _, _) in &rows {
            del.execute(params![op_id]).map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;

    Ok(rows.len())
}

fn hydrate_entry_op(conn: &Connection, entry_id: i64) -> Result<TantivyOp, String> {
    let row: Option<(String, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT name, extension, parent_entry_id FROM entries WHERE id = ?1",
            params![entry_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;

    let Some((name, extension, Some(_))) = row else {
        // The entry was deleted before the worker ran; converge by removing it.
        return Ok(TantivyOp::DeleteEntry {
            entry_id: entry_id as u64,
        });
    };

    let Some(full_path) = resolve_full_path(conn, entry_id).map_err(|e| e.to_string())? else {
        return Ok(TantivyOp::DeleteEntry {
            entry_id: entry_id as u64,
        });
    };

    Ok(TantivyOp::UpsertEntry {
        entry_id: entry_id as u64,
        name,
        full_path,
        extension,
    })
}

fn hydrate_chunk_op(conn: &Connection, chunk_id: i64) -> Result<TantivyOp, String> {
    let row: Option<(Option<String>, Option<i64>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT cc.text_content, e.id, e.name, e.extension
             FROM chunks c
             LEFT JOIN chunk_contents cc ON cc.chunk_id = c.id
             LEFT JOIN entries e
                ON e.id = (SELECT id FROM entries
                           WHERE file_object_id = c.file_object_id
                           ORDER BY id LIMIT 1)
             WHERE c.id = ?1",
            params![chunk_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;

    let Some((content, entry_id, name, extension)) = row else {
        return Ok(TantivyOp::DeleteChunk {
            chunk_id: chunk_id as u64,
        });
    };

    let full_path = match entry_id {
        Some(entry_id) => resolve_full_path(conn, entry_id)
            .map_err(|e| e.to_string())?
            .unwrap_or_default(),
        None => String::new(),
    };

    Ok(TantivyOp::UpsertChunk {
        chunk_id: chunk_id as u64,
        name: name.unwrap_or_default(),
        full_path,
        extension,
        content: content.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_repository::DiscoveredEntry as RepoEntry;
    use crate::db_repository::FindXRepository;

    const SCHEMA_SQL: &str = include_str!("../../../migrations/0001_init.sql");
    const ROOT_ENTRY_ID: i64 = 2;
    const FILE_ENTRY_ID: i64 = 3;

    fn seeded_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        conn.execute(
            "INSERT INTO volumes (id, volume_guid, mount_point, fs_type, watch_mode)
             VALUES (1, 'guid', 'C:', 'NTFS', 'usn_journal')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_objects (id, volume_id, is_dir, modified_time_100ns, size_bytes)
             VALUES (2, 1, 1, 1, 0)",
            [],
        )
        .unwrap();
        // The synthetic volume root is the only entry with a NULL parent.
        conn.execute(
            "INSERT INTO entries (id, volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, seen_gen, created_at_ms, updated_at_ms)
             VALUES (?1, 1, NULL, 2, '', '', 1, 1, 0, 0)",
            params![ROOT_ENTRY_ID],
        )
        .unwrap();

        let tx = conn.unchecked_transaction().unwrap();
        {
            let repo = FindXRepository::new(&tx);
            let entry = RepoEntry {
                volume_id: 1,
                parent_entry_id: ROOT_ENTRY_ID,
                win_file_id: Some([7u8; 16]),
                creation_time_100ns: Some(100),
                modified_time_100ns: Some(200),
                size_bytes: 4096,
                is_dir: false,
                win_attributes: 0,
                name: "design-notes.md".into(),
                name_folded: "design-notes.md".into(),
                extension: Some("md".into()),
                seen_gen: 1,
            };
            let id = repo.upsert_entry(&entry, 1_700_000_000_000).unwrap();
            assert_eq!(id, FILE_ENTRY_ID);
        }
        tx.commit().unwrap();
        conn
    }

    #[test]
    fn drains_entry_upserts_into_tantivy_and_clears_outbox() {
        let conn = seeded_db();
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();

        let drained = drain_tantivy_outbox(&conn, &mut index, 100).unwrap();
        assert_eq!(drained, 1);

        let hits = index.search("design path:Users", 10).unwrap();
        assert!(hits.is_empty());
        let hits = index.search("design ext:md", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].full_path, r"C:\design-notes.md");

        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pending_store_ops WHERE target_store = 'tantivy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn replayed_upsert_is_idempotent_and_rename_converges() {
        let conn = seeded_db();
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();

        // Simulate a crash after Tantivy commit but before outbox deletion.
        conn.execute(
            "INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
             VALUES ('tantivy', 'upsert_entry', 3, NULL, 0)",
            [],
        )
        .unwrap();
        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();
        assert_eq!(index.search("design", 10).unwrap().len(), 1);

        conn.execute(
            "UPDATE entries SET name = 'renamed-notes.md', name_folded = 'renamed-notes.md' WHERE id = 3",
            [],
        )
        .unwrap();
        assert!(drain_tantivy_outbox(&conn, &mut index, 100).unwrap() >= 1);
        assert!(index.search("design", 10).unwrap().is_empty());
        let hits = index.search("renamed", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].full_path, r"C:\renamed-notes.md");
    }

    #[test]
    fn indexes_chunk_content_and_removes_it_on_delete() {
        let conn = seeded_db();
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();

        conn.execute(
            "INSERT INTO chunks (id, file_object_id, chunk_index, char_start, char_end, chunk_hash, token_count)
             SELECT 5, file_object_id, 0, 0, 20, x'00', 4 FROM entries WHERE id = ?1",
            params![FILE_ENTRY_ID],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunk_contents (chunk_id, text_content) VALUES (5, 'vector fusion pipeline')",
            [],
        )
        .unwrap();

        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();
        let hits = index.search("fusion", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id, Some(5));
        assert_eq!(hits[0].full_path, r"C:\design-notes.md");

        conn.execute("DELETE FROM chunks WHERE id = 5", []).unwrap();
        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();
        assert!(index.search("fusion", 10).unwrap().is_empty());
    }

    #[test]
    fn missing_entry_upsert_converges_to_delete() {
        let conn = seeded_db();
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();

        conn.execute(
            "INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
             VALUES ('tantivy', 'upsert_entry', 999, NULL, 0)",
            [],
        )
        .unwrap();
        assert_eq!(drain_tantivy_outbox(&conn, &mut index, 100).unwrap(), 1);
        assert_eq!(index.search("design", 10).unwrap().len(), 1);
    }
}
