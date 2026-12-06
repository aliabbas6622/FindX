-- ============================================================================
-- Outbox coalescing: at most one pending row per (target_store, entity kind,
-- entity_id, model_id); latest op_type wins.
-- Apply AFTER 0001 (fresh) or 0001+0002 (upgrade). Idempotency-safe ops only.
--
-- `seq` is bumped on every conflict update. Drain workers MUST delete with
-- `WHERE id = ? AND seq = ?` (the seq they read) so an op re-enqueued while a
-- drain was in flight is never lost.
-- ============================================================================

-- Collapse existing duplicates: keep the newest row per key.
DELETE FROM pending_store_ops
WHERE id NOT IN (
    SELECT MAX(id) FROM pending_store_ops
    GROUP BY target_store,
             CASE WHEN op_type IN ('upsert_entry', 'delete_entry') THEN 0 ELSE 1 END,
             entity_id,
             COALESCE(model_id, 0)
);

ALTER TABLE pending_store_ops ADD COLUMN seq INTEGER NOT NULL DEFAULT 0;

-- entries.id and chunks.id are separate namespaces, hence the kind discriminator.
ALTER TABLE pending_store_ops ADD COLUMN coalesce_key TEXT GENERATED ALWAYS AS (
    target_store || ':' ||
    CASE WHEN op_type IN ('upsert_entry', 'delete_entry') THEN 'e' ELSE 'c' END || ':' ||
    entity_id || ':' || COALESCE(model_id, 0)
) VIRTUAL;

CREATE UNIQUE INDEX idx_pending_ops_coalesce ON pending_store_ops(coalesce_key);

-- ---- Triggers: recreate with ON CONFLICT coalescing -------------------------
DROP TRIGGER IF EXISTS trg_entries_after_insert;
DROP TRIGGER IF EXISTS trg_entries_after_update;
DROP TRIGGER IF EXISTS trg_entries_after_delete;
DROP TRIGGER IF EXISTS trg_file_objects_after_meta_update;
DROP TRIGGER IF EXISTS trg_chunks_after_insert;
DROP TRIGGER IF EXISTS trg_chunks_after_update;
DROP TRIGGER IF EXISTS trg_chunks_after_delete;

CREATE TRIGGER trg_entries_after_insert
AFTER INSERT ON entries
WHEN NEW.parent_entry_id IS NOT NULL
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'upsert_entry', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER))
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;
END;

CREATE TRIGGER trg_entries_after_update
AFTER UPDATE OF parent_entry_id, file_object_id, name, name_folded, extension, is_dir ON entries
WHEN NEW.parent_entry_id IS NOT NULL
 AND (
      OLD.parent_entry_id IS NOT NEW.parent_entry_id
   OR OLD.file_object_id != NEW.file_object_id
   OR OLD.name != NEW.name
   OR OLD.extension IS NOT NEW.extension
   OR OLD.is_dir != NEW.is_dir
 )
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'upsert_entry', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER))
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;
END;

CREATE TRIGGER trg_entries_after_delete
AFTER DELETE ON entries
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'tantivy', 'delete_entry', OLD.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    WHERE OLD.parent_entry_id IS NOT NULL
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;

    DELETE FROM file_objects
    WHERE id = OLD.file_object_id
      AND NOT EXISTS (SELECT 1 FROM entries WHERE file_object_id = OLD.file_object_id);
END;

CREATE TRIGGER trg_file_objects_after_meta_update
AFTER UPDATE OF modified_time_100ns, size_bytes ON file_objects
WHEN OLD.modified_time_100ns IS NOT NEW.modified_time_100ns
  OR OLD.size_bytes != NEW.size_bytes
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'tantivy', 'upsert_entry', id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    FROM entries
    WHERE file_object_id = NEW.id AND parent_entry_id IS NOT NULL
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;
END;

CREATE TRIGGER trg_chunks_after_insert
AFTER INSERT ON chunks
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'upsert_chunk', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER))
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;

    INSERT INTO chunk_embeddings (model_id, chunk_id, status)
    SELECT id, NEW.id, 'pending'
    FROM embedding_models
    WHERE lifecycle_state != 'retired';
END;

CREATE TRIGGER trg_chunks_after_update
AFTER UPDATE OF chunk_hash ON chunks
WHEN OLD.chunk_hash != NEW.chunk_hash
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'upsert_chunk', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER))
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;

    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'turbovect', 'delete_vector', NEW.id, id, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    FROM embedding_models
    WHERE true
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;

    UPDATE chunk_embeddings
    SET status = 'pending',
        embedded_at_ms = NULL,
        error_message = NULL
    WHERE chunk_id = NEW.id AND status != 'skipped';
END;

-- Invariant: ALWAYS enqueue delete_vector for ALL models, even if embedding is pending.
CREATE TRIGGER trg_chunks_after_delete
AFTER DELETE ON chunks
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'delete_chunk', OLD.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER))
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;

    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'turbovect', 'delete_vector', OLD.id, id, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    FROM embedding_models
    WHERE true
    ON CONFLICT (coalesce_key) DO UPDATE SET
        op_type = excluded.op_type, created_at_ms = excluded.created_at_ms, seq = seq + 1;
END;
