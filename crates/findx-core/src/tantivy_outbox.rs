use crate::db_repository::resolve_full_paths_batch;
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

    let rows: Vec<(i64, String, i64, i64)> = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, op_type, entity_id, seq
                 FROM pending_store_ops
                 WHERE target_store = 'tantivy'
                 ORDER BY id ASC
                 LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map(params![batch_limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(|e| e.to_string())?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?
    };

    if rows.is_empty() {
        return Ok(0);
    }

    enum PendingHydration {
        Ready(TantivyOp),
        Entry {
            entry_id: i64,
            name: String,
            extension: Option<String>,
        },
        Chunk {
            chunk_id: i64,
            entry_id: Option<i64>,
            name: String,
            extension: Option<String>,
            content: String,
        },
    }

    let mut staged = Vec::with_capacity(rows.len());
    let mut entry_ids_to_resolve = Vec::with_capacity(rows.len());

    for (op_id, op_type, entity_id, _) in &rows {
        match op_type.as_str() {
            "upsert_entry" => match hydrate_entry_meta(conn, *entity_id)? {
                Some((name, extension)) => {
                    entry_ids_to_resolve.push(*entity_id);
                    staged.push(PendingHydration::Entry {
                        entry_id: *entity_id,
                        name,
                        extension,
                    });
                }
                None => staged.push(PendingHydration::Ready(TantivyOp::DeleteEntry {
                    entry_id: *entity_id as u64,
                })),
            },
            "delete_entry" => staged.push(PendingHydration::Ready(TantivyOp::DeleteEntry {
                entry_id: *entity_id as u64,
            })),
            "upsert_chunk" => match hydrate_chunk_meta(conn, *entity_id)? {
                Some((content, entry_id, name, extension)) => {
                    if let Some(eid) = entry_id {
                        entry_ids_to_resolve.push(eid);
                    }
                    staged.push(PendingHydration::Chunk {
                        chunk_id: *entity_id,
                        entry_id,
                        name: name.unwrap_or_default(),
                        extension,
                        content: content.unwrap_or_default(),
                    });
                }
                None => staged.push(PendingHydration::Ready(TantivyOp::DeleteChunk {
                    chunk_id: *entity_id as u64,
                })),
            },
            "delete_chunk" => staged.push(PendingHydration::Ready(TantivyOp::DeleteChunk {
                chunk_id: *entity_id as u64,
            })),
            other => {
                return Err(format!(
                    "unsupported tantivy outbox op_type '{other}' (op id {op_id})"
                ))
            }
        }
    }

    let resolved_paths =
        resolve_full_paths_batch(conn, &entry_ids_to_resolve).map_err(|e| e.to_string())?;

    let mut ops = Vec::with_capacity(staged.len());
    for item in staged {
        match item {
            PendingHydration::Ready(op) => ops.push(op),
            PendingHydration::Entry {
                entry_id,
                name,
                extension,
            } => {
                if let Some(full_path) = resolved_paths.get(&entry_id) {
                    ops.push(TantivyOp::UpsertEntry {
                        entry_id: entry_id as u64,
                        name,
                        full_path: full_path.clone(),
                        extension,
                    });
                } else {
                    ops.push(TantivyOp::DeleteEntry {
                        entry_id: entry_id as u64,
                    });
                }
            }
            PendingHydration::Chunk {
                chunk_id,
                entry_id,
                name,
                extension,
                content,
            } => {
                let full_path = entry_id
                    .and_then(|eid| resolved_paths.get(&eid))
                    .cloned()
                    .unwrap_or_default();
                ops.push(TantivyOp::UpsertChunk {
                    chunk_id: chunk_id as u64,
                    name,
                    full_path,
                    extension,
                    content,
                });
            }
        }
    }

    index.apply_ops(&ops)?;

    // Tantivy commit is durable; only now is it safe to clear the outbox.
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut del = tx
            .prepare_cached("DELETE FROM pending_store_ops WHERE id = ?1 AND seq = ?2")
            .map_err(|e| e.to_string())?;
        // seq guard: a row re-enqueued mid-drain has a newer seq and survives.
        for (op_id, _, _, seq) in &rows {
            del.execute(params![op_id, seq]).map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;

    Ok(rows.len())
}

fn hydrate_entry_meta(
    conn: &Connection,
    entry_id: i64,
) -> Result<Option<(String, Option<String>)>, String> {
    let row: Option<(String, Option<String>, Option<i64>)> = conn
        .prepare_cached("SELECT name, extension, parent_entry_id FROM entries WHERE id = ?1")
        .map_err(|e| e.to_string())?
        .query_row(params![entry_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .map_err(|e| e.to_string())?;

    Ok(match row {
        Some((name, extension, Some(_))) => Some((name, extension)),
        _ => None,
    })
}

fn hydrate_chunk_meta(
    conn: &Connection,
    chunk_id: i64,
) -> Result<Option<(Option<String>, Option<i64>, Option<String>, Option<String>)>, String> {
    conn.prepare_cached(
        "SELECT cc.text_content, e.id, e.name, e.extension
         FROM chunks c
         LEFT JOIN chunk_contents cc ON cc.chunk_id = c.id
         LEFT JOIN entries e
            ON e.id = (SELECT id FROM entries
                       WHERE file_object_id = c.file_object_id
                       ORDER BY id LIMIT 1)
         WHERE c.id = ?1",
    )
    .map_err(|e| e.to_string())?
    .query_row(params![chunk_id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
    .optional()
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_repository::DiscoveredEntry as RepoEntry;
    use crate::db_repository::FindXRepository;

    const SCHEMA_SQL: &str = concat!(
        include_str!("../../../migrations/0001_init.sql"),
        "\n",
        include_str!("../../../migrations/0003_outbox_coalesce.sql")
    );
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

    fn rows(conn: &Connection) -> Vec<(i64, String)> {
        conn.prepare("SELECT entity_id, op_type FROM pending_store_ops WHERE target_store='tantivy' ORDER BY entity_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn double_dir_rename_leaves_one_row_per_descendant() {
        let conn = seeded_db();
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();

        // dir 10 under root with two children (11, 12).
        for (id, parent, is_dir) in [(10, ROOT_ENTRY_ID, 1), (11, 10, 0), (12, 10, 0)] {
            conn.execute(
                "INSERT INTO entries (id, volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, seen_gen, created_at_ms, updated_at_ms)
                 VALUES (?1, 1, ?2, 2, ?3, ?3, ?4, 1, 0, 0)",
                params![id, parent, format!("n{id}"), is_dir],
            )
            .unwrap();
        }
        drain_tantivy_outbox(&conn, &mut index, 100).unwrap();

        let tx = conn.unchecked_transaction().unwrap();
        let repo = FindXRepository::new(&tx);
        repo.rename_or_move_entry(10, ROOT_ENTRY_ID, "a", "a", None, 1).unwrap();
        repo.rename_or_move_entry(10, ROOT_ENTRY_ID, "b", "b", None, 2).unwrap();
        tx.commit().unwrap();

        assert_eq!(
            rows(&conn),
            vec![(10, "upsert_entry".into()), (11, "upsert_entry".into()), (12, "upsert_entry".into())]
        );
        let seq: i64 = conn
            .query_row("SELECT seq FROM pending_store_ops WHERE entity_id = 11", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seq, 1);
    }

    #[test]
    fn delete_after_upsert_coalesces_to_delete() {
        let conn = seeded_db();
        // Seed already queued upsert_entry(3); deleting the entry must replace it.
        conn.execute("DELETE FROM entries WHERE id = ?1", params![FILE_ENTRY_ID]).unwrap();
        assert_eq!(rows(&conn), vec![(FILE_ENTRY_ID, "delete_entry".to_string())]);
    }

    #[test]
    fn reenqueue_during_drain_survives_seq_guarded_delete() {
        let conn = seeded_db();
        let dir = tempfile::tempdir().unwrap();
        let mut index = LexicalIndex::open(dir.path()).unwrap();
        // Simulated in-flight drain: it read (id, seq) before the re-enqueue.
        let (id, seq): (i64, i64) = conn
            .query_row("SELECT id, seq FROM pending_store_ops WHERE entity_id = ?1", params![FILE_ENTRY_ID], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        // Writer re-touches the entity while the drain is applying.
        conn.execute("DELETE FROM entries WHERE id = ?1", params![FILE_ENTRY_ID]).unwrap();
        // The drain finishes with its stale seq: must NOT delete the newer op.
        let n = conn
            .execute("DELETE FROM pending_store_ops WHERE id = ?1 AND seq = ?2", params![id, seq])
            .unwrap();
        assert_eq!(n, 0);
        assert_eq!(rows(&conn), vec![(FILE_ENTRY_ID, "delete_entry".to_string())]);
        // A real drain then consumes it.
        assert_eq!(drain_tantivy_outbox(&conn, &mut index, 100).unwrap(), 1);
        assert!(rows(&conn).is_empty());
    }
}
