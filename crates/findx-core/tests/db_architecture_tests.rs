use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const SCHEMA_SQL: &str = concat!(
        include_str!("../../../migrations/0001_init.sql"),
        "\n",
        include_str!("../../../migrations/0003_outbox_coalesce.sql")
    );

struct SimTantivy {
    disk_path: PathBuf,
    committed: BTreeMap<String, String>,
    staged: BTreeMap<String, Option<String>>,
}

impl SimTantivy {
    fn open(dir: &Path) -> Self {
        let disk_path = dir.join("tantivy_state.txt");
        let mut committed = BTreeMap::new();
        if let Ok(raw) = fs::read_to_string(&disk_path) {
            for line in raw.lines() {
                if let Some((k, v)) = line.split_once('\t') {
                    committed.insert(k.to_string(), v.to_string());
                }
            }
        }
        Self { disk_path, committed, staged: BTreeMap::new() }
    }

    fn delete_term(&mut self, doc_id: &str) {
        self.staged.insert(doc_id.to_string(), None);
    }

    fn add_doc(&mut self, doc_id: &str, payload: &str) {
        self.staged.insert(doc_id.to_string(), Some(payload.to_string()));
    }

    fn commit(&mut self) {
        for (k, v) in std::mem::take(&mut self.staged) {
            match v {
                Some(val) => { self.committed.insert(k, val); }
                None => { self.committed.remove(&k); }
            }
        }
        let mut out = String::new();
        for (k, v) in &self.committed {
            out.push_str(&format!("{k}\t{v}\n"));
        }
        let tmp = self.disk_path.with_extension("tmp");
        fs::write(&tmp, out).unwrap();
        fs::rename(&tmp, &self.disk_path).unwrap();
    }
}

struct SimTurboVect {
    disk_path: PathBuf,
    dimensions: usize,
    vectors: BTreeMap<u64, Vec<f32>>,
}

impl SimTurboVect {
    fn open(dir: &Path, path_name: &str, dimensions: usize) -> Self {
        let disk_path = dir.join(path_name);
        let mut vectors = BTreeMap::new();
        if let Ok(raw) = fs::read_to_string(&disk_path) {
            for line in raw.lines() {
                if let Some((k, vals)) = line.split_once('\t') {
                    let vec: Vec<f32> = vals.split(',').map(|s| s.parse().unwrap()).collect();
                    vectors.insert(k.parse().unwrap(), vec);
                }
            }
        }
        Self { disk_path, dimensions, vectors }
    }

    fn upsert(&mut self, key: u64, vec: Vec<f32>) {
        assert_eq!(vec.len(), self.dimensions, "TurboVect dimension mismatch!");
        self.vectors.insert(key, vec);
    }

    fn remove(&mut self, key: u64) {
        self.vectors.remove(&key);
    }

    fn flush(&self) {
        let mut out = String::new();
        for (k, v) in &self.vectors {
            let s: Vec<String> = v.iter().map(|x| x.to_string()).collect();
            out.push_str(&format!("{k}\t{}\n", s.join(",")));
        }
        let tmp = self.disk_path.with_extension("tmp");
        fs::write(&tmp, out).unwrap();
        fs::rename(&tmp, &self.disk_path).unwrap();
    }
}

fn setup_db(dir: &Path) -> (Connection, i64, i64) {
    let conn = Connection::open(dir.join("findx.db")).unwrap();
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA recursive_triggers = ON;",
    )
    .unwrap();
    conn.execute_batch(SCHEMA_SQL).unwrap();

    conn.execute(
        "INSERT INTO volumes (volume_guid, mount_point, fs_type, watch_mode, usn_journal_id, first_usn, lowest_valid_usn, last_processed_usn)
         VALUES ('\\\\?\\Volume{1111}\\', 'C:', 'NTFS', 'usn_journal', 9001, 100, 100, 500)",
        [],
    ).unwrap();
    let vol_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 1, 'metadata_only')",
        params![vol_id],
    ).unwrap();
    let root_obj_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, created_at_ms, updated_at_ms)
         VALUES (?1, NULL, ?2, '', '', 1, 1000, 1000)",
        params![vol_id, root_obj_id],
    ).unwrap();
    let root_entry_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO embedding_models (profile_key, provider, model_name, artifact_revision, dimensions, index_path, lifecycle_state, created_at_ms, activated_at_ms)
         VALUES ('gemma2-384', 'onnx', 'embeddinggemma-2', 'sha256:rev1', 384, 'model_384.turbovect', 'active', 1000, 1000)",
        [],
    ).unwrap();

    (conn, vol_id, root_entry_id)
}

fn resolve_path(conn: &Connection, entry_id: i64) -> Option<String> {
    conn.query_row(
        "WITH RECURSIVE chain(id, parent_entry_id, name, volume_id, depth) AS (
            SELECT id, parent_entry_id, name, volume_id, 0 FROM entries WHERE id = ?1
            UNION ALL
            SELECT e.id, e.parent_entry_id, e.name, e.volume_id, c.depth + 1
            FROM entries e JOIN chain c ON e.id = c.parent_entry_id
        )
        SELECT v.mount_point || '\\' || COALESCE(
            (SELECT group_concat(name, '\\') FROM (SELECT name FROM chain WHERE parent_entry_id IS NOT NULL ORDER BY depth DESC)),
            ''
        )
        FROM volumes v WHERE v.id = (SELECT volume_id FROM chain LIMIT 1)",
        params![entry_id],
        |r| r.get(0),
    )
    .optional()
    .unwrap()
}

fn drain_tantivy(conn: &Connection, tantivy: &mut SimTantivy, crash_before_ack: bool) {
    let mut stmt = conn
        .prepare("SELECT id, op_type, entity_id FROM pending_store_ops WHERE target_store = 'tantivy' ORDER BY id")
        .unwrap();
    let ops: Vec<(i64, String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    if ops.is_empty() { return; }

    for (_, op_type, entity_id) in &ops {
        match op_type.as_str() {
            "upsert_entry" => {
                let doc_id = format!("e:{entity_id}");
                tantivy.delete_term(&doc_id);
                if let Some(path) = resolve_path(conn, *entity_id) {
                    tantivy.add_doc(&doc_id, &path);
                }
            }
            "delete_entry" => tantivy.delete_term(&format!("e:{entity_id}")),
            "upsert_chunk" => {
                let doc_id = format!("c:{entity_id}");
                tantivy.delete_term(&doc_id);
                let txt: Option<String> = conn
                    .query_row("SELECT text_content FROM chunk_contents WHERE chunk_id = ?1", params![entity_id], |r| r.get(0))
                    .optional()
                    .unwrap();
                if let Some(t) = txt {
                    tantivy.add_doc(&doc_id, &t);
                }
            }
            "delete_chunk" => tantivy.delete_term(&format!("c:{entity_id}")),
            _ => unreachable!(),
        }
    }
    tantivy.commit();
    if crash_before_ack {
        return;
    }
    for (op_id, _, _) in ops {
        conn.execute("DELETE FROM pending_store_ops WHERE id = ?1", params![op_id]).unwrap();
    }
}

fn drain_turbovect(conn: &Connection, stores: &mut HashMap<i64, SimTurboVect>) {
    let mut stmt = conn
        .prepare("SELECT id, entity_id, model_id FROM pending_store_ops WHERE target_store = 'turbovect' ORDER BY id")
        .unwrap();
    let ops: Vec<(i64, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    if ops.is_empty() { return; }

    let mut touched = Vec::new();
    for (_, chunk_id, model_id) in &ops {
        if let Some(idx) = stores.get_mut(model_id) {
            idx.remove(*chunk_id as u64);
            touched.push(*model_id);
        }
    }
    for mid in touched {
        stores.get(&mid).unwrap().flush();
    }
    for (op_id, _, _) in ops {
        conn.execute("DELETE FROM pending_store_ops WHERE id = ?1", params![op_id]).unwrap();
    }
}

#[test]
fn test_01_cascade_triggers_fire_with_recursive_triggers_off() {
    let dir = TempDir::new().unwrap();
    let (conn, vol_id, root_id) = setup_db(dir.path());

    conn.execute_batch("PRAGMA recursive_triggers = OFF;").unwrap();
    let rec_flag: i64 = conn.query_row("PRAGMA recursive_triggers;", [], |r| r.get(0)).unwrap();
    assert_eq!(rec_flag, 0);

    conn.execute("INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 0, 'extracted')", params![vol_id]).unwrap();
    let obj_id = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, 'spec.md', 'spec.md', 0, 1000, 1000)",
        params![vol_id, root_id, obj_id],
    ).unwrap();
    let entry_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO chunks (file_object_id, chunk_index, char_start, char_end, chunk_hash, token_count)
         VALUES (?1, 0, 0, 20, X'AABB', 5)",
        params![obj_id],
    ).unwrap();
    let chunk_id = conn.last_insert_rowid();
    conn.execute("DELETE FROM pending_store_ops", []).unwrap();

    conn.execute("DELETE FROM entries WHERE id = ?1", params![entry_id]).unwrap();

    let outbox: Vec<(String, String, i64)> = conn
        .prepare("SELECT target_store, op_type, entity_id FROM pending_store_ops ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    assert_eq!(
        outbox,
        vec![
            ("tantivy".into(), "delete_entry".into(), entry_id),
            ("tantivy".into(), "delete_chunk".into(), chunk_id),
            ("turbovect".into(), "delete_vector".into(), chunk_id),
        ]
    );
}

#[test]
fn test_02_hard_link_creation_and_deletion() {
    let dir = TempDir::new().unwrap();
    let (conn, vol_id, root_id) = setup_db(dir.path());
    let mut tantivy = SimTantivy::open(dir.path());
    let mut tv_map = HashMap::from([(1, SimTurboVect::open(dir.path(), "model_384.turbovect", 384))]);

    conn.execute("INSERT INTO file_objects (volume_id, win_file_id, creation_time_100ns, is_dir, extract_status) VALUES (?1, X'0102', 55555, 0, 'extracted')", params![vol_id]).unwrap();
    let obj_id = conn.last_insert_rowid();
    conn.execute("INSERT INTO chunks (file_object_id, chunk_index, char_start, char_end, chunk_hash, token_count) VALUES (?1, 0, 0, 10, X'1122', 3)", params![obj_id]).unwrap();
    let chunk_id = conn.last_insert_rowid();
    conn.execute("INSERT INTO chunk_contents (chunk_id, text_content) VALUES (?1, 'shared payload')", params![chunk_id]).unwrap();

    tv_map.get_mut(&1).unwrap().upsert(chunk_id as u64, vec![0.5; 384]);
    tv_map.get(&1).unwrap().flush();
    conn.execute("UPDATE chunk_embeddings SET status = 'embedded' WHERE chunk_id = ?1", params![chunk_id]).unwrap();

    conn.execute("INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, 'link_a.txt', 'link_a.txt', 0, 1000, 1000)", params![vol_id, root_id, obj_id]).unwrap();
    let link_a = conn.last_insert_rowid();
    conn.execute("INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, 'link_b.txt', 'link_b.txt', 0, 1000, 1000)", params![vol_id, root_id, obj_id]).unwrap();
    let link_b = conn.last_insert_rowid();

    drain_tantivy(&conn, &mut tantivy, false);
    assert!(tantivy.committed.contains_key(&format!("e:{link_a}")));
    assert!(tantivy.committed.contains_key(&format!("e:{link_b}")));
    assert_eq!(tantivy.committed.keys().filter(|k| k.starts_with("c:")).count(), 1);

    conn.execute("DELETE FROM entries WHERE id = ?1", params![link_a]).unwrap();
    drain_tantivy(&conn, &mut tantivy, false);
    drain_turbovect(&conn, &mut tv_map);

    assert!(!tantivy.committed.contains_key(&format!("e:{link_a}")));
    assert!(tantivy.committed.contains_key(&format!("e:{link_b}")));
    assert!(tantivy.committed.contains_key(&format!("c:{chunk_id}")));
    assert!(tv_map[&1].vectors.contains_key(&(chunk_id as u64)));

    conn.execute("DELETE FROM entries WHERE id = ?1", params![link_b]).unwrap();
    drain_tantivy(&conn, &mut tantivy, false);
    drain_turbovect(&conn, &mut tv_map);

    assert!(!tantivy.committed.contains_key(&format!("e:{link_b}")));
    assert!(!tantivy.committed.contains_key(&format!("c:{chunk_id}")));
    assert!(!tv_map[&1].vectors.contains_key(&(chunk_id as u64)));
}

#[test]
fn test_03_file_id_reuse_allocates_new_object() {
    let dir = TempDir::new().unwrap();
    let (conn, vol_id, _) = setup_db(dir.path());

    conn.execute(
        "INSERT INTO file_objects (volume_id, win_file_id, creation_time_100ns, is_dir, extract_status)
         VALUES (?1, X'DEADBEEF', 100000, 0, 'extracted')",
        params![vol_id],
    ).unwrap();
    let first_obj_id = conn.last_insert_rowid();

    let (found_id, found_ctime): (i64, i64) = conn.query_row(
        "SELECT id, creation_time_100ns FROM file_objects WHERE volume_id = ?1 AND win_file_id = X'DEADBEEF'",
        params![vol_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    assert_eq!(found_id, first_obj_id);
    assert_ne!(found_ctime, 200_000);

    conn.execute("UPDATE file_objects SET win_file_id = NULL WHERE id = ?1", params![found_id]).unwrap();
    conn.execute(
        "INSERT INTO file_objects (volume_id, win_file_id, creation_time_100ns, is_dir, extract_status)
         VALUES (?1, X'DEADBEEF', 200000, 0, 'pending')",
        params![vol_id],
    ).unwrap();
    let second_obj_id = conn.last_insert_rowid();

    assert_ne!(first_obj_id, second_obj_id);
}

#[test]
fn test_04_directory_rename_nested_and_collision() {
    let dir = TempDir::new().unwrap();
    let (conn, vol_id, root_id) = setup_db(dir.path());
    let mut tantivy = SimTantivy::open(dir.path());

    conn.execute("INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 1, 'metadata_only')", params![vol_id]).unwrap();
    let o1 = conn.last_insert_rowid();
    conn.execute("INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, 'Projects', 'projects', 1, 1, 1)", params![vol_id, root_id, o1]).unwrap();
    let projects_id = conn.last_insert_rowid();

    conn.execute("INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 1, 'metadata_only')", params![vol_id]).unwrap();
    let o2 = conn.last_insert_rowid();
    conn.execute("INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, 'SubDir', 'subdir', 1, 1, 1)", params![vol_id, projects_id, o2]).unwrap();
    let subdir_id = conn.last_insert_rowid();

    conn.execute("INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 0, 'extracted')", params![vol_id]).unwrap();
    let o3 = conn.last_insert_rowid();
    conn.execute("INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, extension, is_dir, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, 'main.rs', 'main.rs', 'rs', 0, 1, 1)", params![vol_id, subdir_id, o3]).unwrap();
    let file_id = conn.last_insert_rowid();

    drain_tantivy(&conn, &mut tantivy, false);
    assert_eq!(tantivy.committed[&format!("e:{file_id}")], "C:\\Projects\\SubDir\\main.rs");

    conn.execute("UPDATE entries SET name = 'Archive', name_folded = 'archive', updated_at_ms = 2 WHERE id = ?1", params![projects_id]).unwrap();
    conn.execute(
        "WITH RECURSIVE descendants(id) AS (
            SELECT id FROM entries WHERE parent_entry_id = ?1
            UNION ALL
            SELECT e.id FROM entries e JOIN descendants d ON e.parent_entry_id = d.id
         )
         INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
         SELECT 'tantivy', 'upsert_entry', id, NULL, 2 FROM descendants",
        params![projects_id],
    ).unwrap();

    drain_tantivy(&conn, &mut tantivy, false);
    assert_eq!(resolve_path(&conn, file_id).unwrap(), "C:\\Archive\\SubDir\\main.rs");
    assert_eq!(tantivy.committed[&format!("e:{file_id}")], "C:\\Archive\\SubDir\\main.rs");
}

#[test]
fn test_05_06_crashes_between_sqlite_tantivy_and_turbovect() {
    let dir = TempDir::new().unwrap();
    let (conn, vol_id, root_id) = setup_db(dir.path());
    let mut tantivy = SimTantivy::open(dir.path());
    let mut tv_map = HashMap::from([(1, SimTurboVect::open(dir.path(), "model_384.turbovect", 384))]);

    conn.execute("INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 0, 'extracted')", params![vol_id]).unwrap();
    let obj_id = conn.last_insert_rowid();
    conn.execute("INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, is_dir, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, 'crash.txt', 'crash.txt', 0, 1, 1)", params![vol_id, root_id, obj_id]).unwrap();
    let entry_id = conn.last_insert_rowid();
    conn.execute("INSERT INTO chunks (file_object_id, chunk_index, char_start, char_end, chunk_hash, token_count) VALUES (?1, 0, 0, 5, X'99', 2)", params![obj_id]).unwrap();
    let chunk_id = conn.last_insert_rowid();
    conn.execute("INSERT INTO chunk_contents (chunk_id, text_content) VALUES (?1, 'hello')", params![chunk_id]).unwrap();

    // Test 5: Crash AFTER Tantivy commit BEFORE outbox delete -> replay is idempotent
    drain_tantivy(&conn, &mut tantivy, true);
    assert_eq!(tantivy.committed.len(), 2);
    let mut tantivy_recovered = SimTantivy::open(dir.path());
    drain_tantivy(&conn, &mut tantivy_recovered, false);
    assert_eq!(tantivy_recovered.committed.len(), 2);

    // Test 6: Embedding worker flushed TurboVect, crashed BEFORE marking SQLite 'embedded'
    tv_map.get_mut(&1).unwrap().upsert(chunk_id as u64, vec![1.0; 384]);
    tv_map.get(&1).unwrap().flush();
    let status: String = conn.query_row("SELECT status FROM chunk_embeddings WHERE chunk_id = ?1", params![chunk_id], |r| r.get(0)).unwrap();
    assert_eq!(status, "pending");

    conn.execute("DELETE FROM entries WHERE id = ?1", params![entry_id]).unwrap();
    let mut tv_recovered = HashMap::from([(1, SimTurboVect::open(dir.path(), "model_384.turbovect", 384))]);
    drain_turbovect(&conn, &mut tv_recovered);
    assert!(tv_recovered[&1].vectors.is_empty());
}

#[test]
fn test_07_08_model_switch_dimensions_and_interrupted_job() {
    let dir = TempDir::new().unwrap();
    let (conn, vol_id, _) = setup_db(dir.path());
    let mut stores = HashMap::from([(1, SimTurboVect::open(dir.path(), "model_384.turbovect", 384))]);

    conn.execute("INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 0, 'extracted')", params![vol_id]).unwrap();
    let obj_id = conn.last_insert_rowid();
    for i in 0..4 {
        conn.execute("INSERT INTO chunks (file_object_id, chunk_index, char_start, char_end, chunk_hash, token_count) VALUES (?1, ?2, 0, 10, ?3, 3)", params![obj_id, i, vec![i as u8]]).unwrap();
        let cid = conn.last_insert_rowid();
        conn.execute("INSERT INTO chunk_contents (chunk_id, text_content) VALUES (?1, ?2)", params![cid, format!("chunk {i}")]).unwrap();
        stores.get_mut(&1).unwrap().upsert(cid as u64, vec![0.1; 384]);
        conn.execute("UPDATE chunk_embeddings SET status = 'embedded' WHERE model_id = 1 AND chunk_id = ?1", params![cid]).unwrap();
    }
    stores[&1].flush();

    conn.execute(
        "INSERT INTO embedding_models (profile_key, provider, model_name, artifact_revision, dimensions, index_path, lifecycle_state, created_at_ms)
         VALUES ('gemma2-768', 'gguf', 'embeddinggemma-2', 'sha256:rev2', 768, 'model_768.turbovect', 'building', 2000)",
        [],
    ).unwrap();
    let model_768_id = conn.last_insert_rowid();
    stores.insert(model_768_id, SimTurboVect::open(dir.path(), "model_768.turbovect", 768));

    let pending: Vec<(i64, String)> = conn
        .prepare("SELECT ce.chunk_id, cc.text_content FROM chunk_embeddings ce JOIN chunk_contents cc ON cc.chunk_id = ce.chunk_id WHERE ce.model_id = ?1 AND ce.status = 'pending' ORDER BY ce.chunk_id")
        .unwrap()
        .query_map(params![model_768_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(pending.len(), 4);

    // Interrupt after 2 of 4 chunks
    for (cid, _) in &pending[..2] {
        stores.get_mut(&model_768_id).unwrap().upsert(*cid as u64, vec![0.2; 768]);
        stores[&model_768_id].flush();
        conn.execute("UPDATE chunk_embeddings SET status = 'embedded' WHERE model_id = ?1 AND chunk_id = ?2", params![model_768_id, cid]).unwrap();
    }

    // Resume remaining 2 chunks from persisted chunk_contents
    let remaining: Vec<i64> = conn
        .prepare("SELECT chunk_id FROM chunk_embeddings WHERE model_id = ?1 AND status = 'pending'")
        .unwrap()
        .query_map(params![model_768_id], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(remaining.len(), 2);

    for cid in remaining {
        stores.get_mut(&model_768_id).unwrap().remove(cid as u64);
        stores.get_mut(&model_768_id).unwrap().upsert(cid as u64, vec![0.2; 768]);
        stores[&model_768_id].flush();
        conn.execute("UPDATE chunk_embeddings SET status = 'embedded' WHERE model_id = ?1 AND chunk_id = ?2", params![model_768_id, cid]).unwrap();
    }

    conn.execute(
        "UPDATE embedding_models
         SET lifecycle_state = CASE WHEN id = ?1 THEN 'active' WHEN lifecycle_state = 'active' THEN 'ready' ELSE lifecycle_state END
         WHERE id = ?1 OR lifecycle_state = 'active'",
        params![model_768_id],
    ).unwrap();

    let active_dims: i64 = conn.query_row("SELECT dimensions FROM embedding_models WHERE lifecycle_state = 'active'", [], |r| r.get(0)).unwrap();
    assert_eq!(active_dims, 768);
    assert_eq!(stores[&1].vectors.len(), 4);
    assert_eq!(stores[&model_768_id].vectors.len(), 4);
}

#[test]
fn test_09_usn_journal_discontinuity_and_reconciliation() {
    let dir = TempDir::new().unwrap();
    let (conn, vol_id, root_id) = setup_db(dir.path());

    for name in ["kept.rs", "deleted_offline.rs"] {
        conn.execute("INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 0, 'extracted')", params![vol_id]).unwrap();
        let oid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, seen_gen, is_dir, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?4, 0, 0, 1, 1)",
            params![vol_id, root_id, oid, name],
        ).unwrap();
    }

    let (stored_jid, last_usn, cur_gen): (i64, i64, i64) = conn
        .query_row("SELECT usn_journal_id, last_processed_usn, reconcile_gen FROM volumes WHERE id = ?1", params![vol_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    let queried_jid = stored_jid;
    let queried_lowest_valid_usn = 1200_i64;
    let needs_full_reconcile = queried_jid != stored_jid || last_usn < queried_lowest_valid_usn;
    assert!(needs_full_reconcile);

    let next_gen = cur_gen + 1;
    conn.execute("UPDATE entries SET seen_gen = ?1 WHERE volume_id = ?2 AND name_folded = 'kept.rs'", params![next_gen, vol_id]).unwrap();
    conn.execute("DELETE FROM entries WHERE volume_id = ?1 AND parent_entry_id IS NOT NULL AND seen_gen < ?2", params![vol_id, next_gen]).unwrap();
    conn.execute(
        "UPDATE volumes SET lowest_valid_usn = ?1, first_usn = ?1, last_processed_usn = 1500, reconcile_gen = ?2 WHERE id = ?3",
        params![queried_lowest_valid_usn, next_gen, vol_id],
    ).unwrap();

    let remaining: Vec<String> = conn
        .prepare("SELECT name FROM entries WHERE volume_id = ?1 AND parent_entry_id IS NOT NULL")
        .unwrap()
        .query_map(params![vol_id], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(remaining, vec!["kept.rs".to_string()]);
}

#[test]
fn test_10_real_stores_crash_replay_idempotency() {
    use findx_core::search::{LexicalIndex, TantivyOp};
    use findx_core::tantivy_outbox::drain_tantivy_outbox;
    use findx_core::vector_outbox::{
        commit_embedding_batch, drain_turbovect_outbox, TurboVectIndex, VectorIndex,
    };

    let dir = TempDir::new().unwrap();
    let (conn, vol_id, root_id) = setup_db(dir.path());
    let tantivy_dir = dir.path().join("tantivy");
    let vec_path = dir.path().join("model_256.turbovec");

    // 1. Insert file + chunk -> triggers populate Tantivy outbox.
    conn.execute(
        "INSERT INTO file_objects (volume_id, is_dir, extract_status) VALUES (?1, 0, 'extracted')",
        params![vol_id],
    )
    .unwrap();
    let obj_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO entries (volume_id, parent_entry_id, file_object_id, name, name_folded, extension, is_dir, seen_gen, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, 'report.md', 'report.md', 'md', 0, 1, 100, 100)",
        params![vol_id, root_id, obj_id],
    )
    .unwrap();
    let entry_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO chunks (file_object_id, chunk_index, char_start, char_end, chunk_hash, token_count)
         VALUES (?1, 0, 0, 24, X'01020304', 4)",
        params![obj_id],
    )
    .unwrap();
    let chunk_id = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO chunk_contents (chunk_id, text_content) VALUES (?1, 'quantum ledger consensus')",
        params![chunk_id],
    )
    .unwrap();

    // Simulate crash AFTER Tantivy commits but BEFORE pending_store_ops is deleted.
    {
        let mut t_idx = LexicalIndex::open(&tantivy_dir).unwrap();
        t_idx
            .apply_ops(&[TantivyOp::UpsertChunk {
                chunk_id: chunk_id as u64,
                name: "report.md".into(),
                full_path: r"C:\report.md".into(),
                extension: Some("md".into()),
                content: "quantum ledger consensus".into(),
            }])
            .unwrap();
    }

    // Reopen real LexicalIndex and replay drain_tantivy_outbox: must be idempotent and clear outbox.
    {
        let mut t_idx = LexicalIndex::open(&tantivy_dir).unwrap();
        let drained = drain_tantivy_outbox(&conn, &mut t_idx, 100).unwrap();
        assert!(drained >= 2);
        let hits = t_idx.search("consensus", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id, Some(chunk_id as u64));
    }
    let pending_tantivy: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pending_store_ops WHERE target_store = 'tantivy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pending_tantivy, 0);

    // 2. Real TurboVectIndex (256-dim, official Matryoshka size):
    // Simulate crash AFTER TurboVect flush (sync) BEFORE SQLite chunk_embeddings update.
    let vec_256: Vec<f32> = (0..256).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect();
    {
        let mut v_idx = TurboVectIndex::open(&vec_path, 256).unwrap();
        v_idx.upsert(chunk_id as u64, &vec_256).unwrap();
        v_idx.flush().unwrap();
    }

    // Reopen and run commit_embedding_batch (replays upsert + marks embedded).
    {
        let mut v_idx = TurboVectIndex::open(&vec_path, 256).unwrap();
        commit_embedding_batch(&conn, 1, &mut v_idx, &[(chunk_id, vec_256.clone())], 200).unwrap();
        let hits = v_idx.search(&vec_256, 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chunk_id, chunk_id as u64);
    }

    // 3. Delete entry -> cascades chunk -> queues delete_vector + delete_chunk.
    conn.execute("DELETE FROM entries WHERE id = ?1", params![entry_id])
        .unwrap();

    {
        let mut t_idx = LexicalIndex::open(&tantivy_dir).unwrap();
        drain_tantivy_outbox(&conn, &mut t_idx, 100).unwrap();
        assert!(t_idx.search("consensus", 10).unwrap().is_empty());
    }

    {
        let mut v_idx = TurboVectIndex::open(&vec_path, 256).unwrap();
        let mut map: HashMap<i64, Box<dyn VectorIndex>> = HashMap::new();
        map.insert(1, Box::new(v_idx));
        let drained = drain_turbovect_outbox(&conn, &mut map, 100).unwrap();
        assert_eq!(drained, 1);
        let hits = map[&1].search(&vec_256, 5).unwrap();
        assert!(hits.is_empty());
        // Re-open from disk to confirm flush persisted the removal.
        drop(map);
        v_idx = TurboVectIndex::open(&vec_path, 256).unwrap();
        assert!(v_idx.search(&vec_256, 5).unwrap().is_empty());
    }
}

#[test]
#[ignore = "throughput benchmark; run in release mode with --nocapture"]
fn bench_sqlite_upsert_and_tantivy_outbox_throughput() {
    use findx_core::db_repository::{
        configure_writer_connection, DiscoveredEntry as RepoEntry, FindXRepository,
    };
    use findx_core::search::LexicalIndex;
    use findx_core::tantivy_outbox::drain_tantivy_outbox;

    const N: usize = 5_000;
    let dir = TempDir::new().unwrap();
    let (mut conn, vol_id, root_id) = setup_db(dir.path());
    configure_writer_connection(&conn).unwrap();

    let t0 = std::time::Instant::now();
    {
        let tx = conn.transaction().unwrap();
        let repo = FindXRepository::new(&tx);
        for i in 0..N {
            let entry = RepoEntry {
                volume_id: vol_id,
                parent_entry_id: root_id,
                win_file_id: Some([(i as u8); 16]),
                creation_time_100ns: Some(1000),
                modified_time_100ns: Some(2000),
                size_bytes: 1024,
                is_dir: false,
                win_attributes: 0,
                name: format!("doc-{i:05}.md"),
                name_folded: format!("doc-{i:05}.md"),
                extension: Some("md".into()),
                seen_gen: 1,
            };
            repo.upsert_entry(&entry, 1000).unwrap();
        }
        tx.commit().unwrap();
    }
    let sqlite_elapsed = t0.elapsed();

    let mut t_idx = LexicalIndex::open(&dir.path().join("tantivy")).unwrap();
    let t1 = std::time::Instant::now();
    let mut drained = 0usize;
    loop {
        let n = drain_tantivy_outbox(&conn, &mut t_idx, 512).unwrap();
        drained += n;
        if n == 0 {
            break;
        }
    }
    let tantivy_elapsed = t1.elapsed();
    assert_eq!(drained, N);

    eprintln!(
        "SQLite upsert ({N} entries): {sqlite_elapsed:?} ({:.0} ops/s)",
        N as f64 / sqlite_elapsed.as_secs_f64()
    );
    eprintln!(
        "Tantivy drain ({N} ops): {tantivy_elapsed:?} ({:.0} ops/s)",
        N as f64 / tantivy_elapsed.as_secs_f64()
    );
}

#[test]
#[ignore = "throughput benchmark; run in release mode with --nocapture"]
fn bench_scan_directory_tree_5k() {
    use findx_core::fs::scan_directory_tree;

    let dir = TempDir::new().unwrap();
    for d in 0..100 {
        let sub = dir.path().join(format!("dir-{d:03}"));
        fs::create_dir(&sub).unwrap();
        for f in 0..50 {
            fs::write(sub.join(format!("file-{f:02}.txt")), b"x").unwrap();
        }
    }

    let started = std::time::Instant::now();
    let entries = scan_directory_tree(dir.path()).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(entries.len(), 5100);
    eprintln!(
        "scan_directory_tree (5100 entries): {elapsed:?} ({:.0} entries/s)",
        entries.len() as f64 / elapsed.as_secs_f64()
    );
}
