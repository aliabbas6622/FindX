-- ============================================================================
-- Incremental Migration: USearch -> TurboVect
-- ============================================================================
BEGIN IMMEDIATE;

ALTER TABLE embedding_models RENAME COLUMN index_file_path TO index_path;

CREATE TABLE pending_store_ops_new (
    id INTEGER PRIMARY KEY,
    target_store TEXT NOT NULL CHECK (target_store IN ('tantivy', 'turbovect')),
    op_type TEXT NOT NULL CHECK (
        op_type IN ('upsert_entry', 'delete_entry', 'upsert_chunk', 'delete_chunk', 'delete_vector')
    ),
    entity_id INTEGER NOT NULL,
    model_id INTEGER,
    created_at_ms INTEGER NOT NULL,
    CHECK (
        (target_store = 'tantivy' AND model_id IS NULL AND op_type IN ('upsert_entry', 'delete_entry', 'upsert_chunk', 'delete_chunk'))
        OR
        (target_store = 'turbovect' AND model_id IS NOT NULL AND op_type = 'delete_vector')
    )
) STRICT;

INSERT INTO pending_store_ops_new (id, target_store, op_type, entity_id, model_id, created_at_ms)
SELECT
    id,
    CASE WHEN target_store = 'usearch' THEN 'turbovect' ELSE target_store END,
    op_type,
    entity_id,
    model_id,
    created_at_ms
FROM pending_store_ops;

DROP TABLE pending_store_ops;
ALTER TABLE pending_store_ops_new RENAME TO pending_store_ops;
CREATE INDEX idx_pending_ops_store_id ON pending_store_ops(target_store, id);

DROP TRIGGER IF EXISTS trg_chunks_after_update;
DROP TRIGGER IF EXISTS trg_chunks_after_delete;

CREATE TRIGGER trg_chunks_after_update
AFTER UPDATE OF chunk_hash ON chunks
WHEN OLD.chunk_hash != NEW.chunk_hash
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'upsert_chunk', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER));

    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'turbovect', 'delete_vector', NEW.id, id, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    FROM embedding_models;

    UPDATE chunk_embeddings
    SET status = 'pending',
        embedded_at_ms = NULL,
        error_message = NULL
    WHERE chunk_id = NEW.id AND status != 'skipped';
END;

CREATE TRIGGER trg_chunks_after_delete
AFTER DELETE ON chunks
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'delete_chunk', OLD.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER));

    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'turbovect', 'delete_vector', OLD.id, id, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    FROM embedding_models;
END;

COMMIT;
