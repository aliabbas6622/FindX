-- ============================================================================
-- FindX Initial Schema (SQLite >= 3.38.0, TurboVect Edition)
-- ============================================================================
-- Connection Pragmas (Execute in exact order on connection open)
--
-- WRITER CONNECTION (single dedicated thread):
--   PRAGMA busy_timeout = 5000;
--   PRAGMA journal_mode = WAL;
--   PRAGMA synchronous = FULL;
--   PRAGMA foreign_keys = ON;
--   PRAGMA recursive_triggers = ON;
--   PRAGMA temp_store = MEMORY;
--   PRAGMA mmap_size = 268435456;
--   PRAGMA cache_size = -65536;
--
-- READER POOL CONNECTIONS (SQLITE_OPEN_READ_ONLY, fixed pool size <= 4):
--   PRAGMA busy_timeout = 5000;
--   PRAGMA query_only = ON;
--   PRAGMA temp_store = MEMORY;
--   PRAGMA mmap_size = 134217728;
--   PRAGMA cache_size = -16384;

-- ============================================================================
-- 1. Volumes & NTFS USN Journal Cursors
-- ============================================================================
CREATE TABLE volumes (
    id                  INTEGER PRIMARY KEY,
    volume_guid         TEXT NOT NULL UNIQUE,       -- e.g. "\\?\Volume{...}\"
    mount_point         TEXT NOT NULL,              -- e.g. "C:" or "\\server\share" (no trailing '\')
    fs_type             TEXT NOT NULL,              -- 'NTFS', 'ReFS', 'exFAT', 'SMB'
    watch_mode          TEXT NOT NULL CHECK (watch_mode IN ('usn_journal', 'rdcw', 'poll')),
    usn_journal_id      INTEGER,                    -- Bitcast u64 -> i64 (NULL if non-USN)
    first_usn           INTEGER NOT NULL DEFAULT 0, -- Queried FirstUsn
    lowest_valid_usn    INTEGER NOT NULL DEFAULT 0, -- Queried LowestValidUsn
    last_processed_usn  INTEGER NOT NULL DEFAULT 0, -- Last durably committed USN cursor
    reconcile_gen       INTEGER NOT NULL DEFAULT 0, -- Monotonic generation counter for full-scan pruning
    last_full_scan_at   INTEGER,                    -- Unix epoch (ms)
    is_enabled          INTEGER NOT NULL DEFAULT 1 CHECK (is_enabled IN (0, 1))
) STRICT;

-- ============================================================================
-- 2. Physical File & Directory Objects (Deduplicated across hard links)
-- ============================================================================
CREATE TABLE file_objects (
    id                  INTEGER PRIMARY KEY,        -- Immutable internal object identity
    volume_id           INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
    win_file_id         BLOB,                       -- 16-byte NTFS FILE_ID_128 (NULL on non-NTFS)
    creation_time_100ns INTEGER,                    -- Win32 FILETIME CreationTime (detects ID reuse)
    modified_time_100ns INTEGER,                    -- Win32 FILETIME LastWriteTime
    size_bytes          INTEGER NOT NULL DEFAULT 0,
    is_dir              INTEGER NOT NULL DEFAULT 0 CHECK (is_dir IN (0, 1)),
    win_attributes      INTEGER NOT NULL DEFAULT 0,
    content_hash        BLOB,                       -- 32-byte BLAKE3 hash of raw file bytes
    extract_status      TEXT NOT NULL DEFAULT 'pending'
                        CHECK (extract_status IN ('pending', 'metadata_only', 'extracted', 'failed')),
    last_extracted_at   INTEGER,
    error_message       TEXT
) STRICT;

-- ============================================================================
-- 3. Filesystem Directory Entries (Hard links & parent-pointer tree)
-- ============================================================================
CREATE TABLE entries (
    id                  INTEGER PRIMARY KEY,
    volume_id           INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
    parent_entry_id     INTEGER REFERENCES entries(id) ON DELETE CASCADE, -- NULL only for volume root
    file_object_id      INTEGER NOT NULL REFERENCES file_objects(id) ON DELETE CASCADE,
    name                TEXT NOT NULL,              -- Exact case-preserved component ('' for root)
    name_folded         TEXT NOT NULL,              -- Win32 LCMapStringEx lowercase invariant
    extension           TEXT,                       -- Lowercase extension without dot
    is_dir              INTEGER NOT NULL DEFAULT 0 CHECK (is_dir IN (0, 1)),
    seen_gen            INTEGER NOT NULL DEFAULT 0, -- Reconciliation sweep generation
    created_at_ms       INTEGER NOT NULL,
    updated_at_ms       INTEGER NOT NULL,
    UNIQUE(volume_id, parent_entry_id, name_folded)
) STRICT;

-- ============================================================================
-- 4. Normalized Document Chunks & Persisted Text Content
-- ============================================================================
CREATE TABLE chunks (
    id                  INTEGER PRIMARY KEY,        -- 1:1 with TurboVect u64 key & Tantivy chunk doc
    file_object_id      INTEGER NOT NULL REFERENCES file_objects(id) ON DELETE CASCADE,
    chunk_index         INTEGER NOT NULL,
    char_start          INTEGER NOT NULL,
    char_end            INTEGER NOT NULL,
    page_number         INTEGER,
    chunk_hash          BLOB NOT NULL,              -- 32-byte BLAKE3 of normalized chunk text
    token_count         INTEGER NOT NULL,
    UNIQUE(file_object_id, chunk_index)
) STRICT;

CREATE TABLE chunk_contents (
    chunk_id            INTEGER PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
    text_content        TEXT NOT NULL               -- Normalized UTF-8 text for offline re-embedding
) STRICT;

-- ============================================================================
-- 5. Embedding Model Profiles & Per-Model Chunk States
-- ============================================================================
CREATE TABLE embedding_models (
    id                  INTEGER PRIMARY KEY,
    profile_key         TEXT NOT NULL UNIQUE,       -- e.g. 'gemma2-onnx-int8', 'gemma2-gguf-q4'
    provider            TEXT NOT NULL CHECK (provider IN ('onnx', 'gguf')),
    model_name          TEXT NOT NULL,
    artifact_revision   TEXT NOT NULL,              -- Exact SHA-256 of model + tokenizer + prompt template
    dimensions          INTEGER NOT NULL CHECK (dimensions > 0),
    distance_metric     TEXT NOT NULL DEFAULT 'cos' CHECK (distance_metric IN ('cos', 'l2', 'ip')),
    index_path          TEXT NOT NULL UNIQUE,       -- Dedicated TurboVect index file/directory
    lifecycle_state     TEXT NOT NULL
                        CHECK (lifecycle_state IN ('building', 'ready', 'active', 'retired')),
    created_at_ms       INTEGER NOT NULL,
    activated_at_ms     INTEGER
) STRICT;

CREATE TABLE chunk_embeddings (
    model_id            INTEGER NOT NULL REFERENCES embedding_models(id) ON DELETE CASCADE,
    chunk_id            INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE,
    status              TEXT NOT NULL DEFAULT 'pending'
                        CHECK (status IN ('pending', 'embedded', 'skipped', 'failed')),
    embedded_at_ms      INTEGER,
    error_message       TEXT,
    PRIMARY KEY (model_id, chunk_id)
) STRICT;

-- ============================================================================
-- 6. Crash-Safe Cross-Store Outbox (Tantivy & TurboVect)
-- ============================================================================
CREATE TABLE pending_store_ops (
    id                  INTEGER PRIMARY KEY,
    target_store        TEXT NOT NULL CHECK (target_store IN ('tantivy', 'turbovect')),
    op_type             TEXT NOT NULL CHECK (
                            op_type IN ('upsert_entry', 'delete_entry', 'upsert_chunk', 'delete_chunk', 'delete_vector')
                        ),
    entity_id           INTEGER NOT NULL,           -- entries.id or chunks.id
    model_id            INTEGER,                    -- Required for 'turbovect', NULL for 'tantivy'
    created_at_ms       INTEGER NOT NULL,
    CHECK (
        (target_store = 'tantivy' AND model_id IS NULL AND op_type IN ('upsert_entry', 'delete_entry', 'upsert_chunk', 'delete_chunk'))
        OR
        (target_store = 'turbovect' AND model_id IS NOT NULL AND op_type = 'delete_vector')
    )
) STRICT;

CREATE TABLE app_state (
    key                 TEXT PRIMARY KEY,
    value               TEXT NOT NULL,
    updated_at_ms       INTEGER NOT NULL
) STRICT;

-- ============================================================================
-- 7. Triggers
-- ============================================================================

-- Entry inserted -> queue Tantivy entry upsert (ignore synthetic volume root)
CREATE TRIGGER trg_entries_after_insert
AFTER INSERT ON entries
WHEN NEW.parent_entry_id IS NOT NULL
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'upsert_entry', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER));
END;

-- Entry renamed, moved, or relinked -> queue Tantivy entry upsert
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
    VALUES ('tantivy', 'upsert_entry', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER));
END;

-- Entry deleted -> queue Tantivy entry delete + reap orphaned file_object if last link removed
CREATE TRIGGER trg_entries_after_delete
AFTER DELETE ON entries
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'tantivy', 'delete_entry', OLD.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    WHERE OLD.parent_entry_id IS NOT NULL;

    DELETE FROM file_objects
    WHERE id = OLD.file_object_id
      AND NOT EXISTS (SELECT 1 FROM entries WHERE file_object_id = OLD.file_object_id);
END;

-- Physical file metadata updated -> refresh all linked entries in Tantivy
CREATE TRIGGER trg_file_objects_after_meta_update
AFTER UPDATE OF modified_time_100ns, size_bytes ON file_objects
WHEN OLD.modified_time_100ns IS NOT NEW.modified_time_100ns
  OR OLD.size_bytes != NEW.size_bytes
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'tantivy', 'upsert_entry', id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    FROM entries
    WHERE file_object_id = NEW.id AND parent_entry_id IS NOT NULL;
END;

-- Chunk inserted -> queue Tantivy chunk upsert + seed pending embeddings for all non-retired models
CREATE TRIGGER trg_chunks_after_insert
AFTER INSERT ON chunks
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'upsert_chunk', NEW.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER));

    INSERT INTO chunk_embeddings (model_id, chunk_id, status)
    SELECT id, NEW.id, 'pending'
    FROM embedding_models
    WHERE lifecycle_state != 'retired';
END;

-- Chunk content hash changed on file edit -> re-upsert Tantivy chunk, purge old vectors, reset embedding state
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

-- Chunk deleted -> ALWAYS queue Tantivy delete_chunk AND TurboVect delete_vector across ALL models
CREATE TRIGGER trg_chunks_after_delete
AFTER DELETE ON chunks
BEGIN
    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    VALUES ('tantivy', 'delete_chunk', OLD.id, NULL, CAST(unixepoch('subsec') * 1000 AS INTEGER));

    INSERT INTO pending_store_ops (target_store, op_type, entity_id, model_id, created_at_ms)
    SELECT 'turbovect', 'delete_vector', OLD.id, id, CAST(unixepoch('subsec') * 1000 AS INTEGER)
    FROM embedding_models;
END;

-- New embedding model registered -> seed pending chunk_embeddings rows for all existing chunks
CREATE TRIGGER trg_models_after_insert
AFTER INSERT ON embedding_models
BEGIN
    INSERT INTO chunk_embeddings (model_id, chunk_id, status)
    SELECT NEW.id, id, 'pending'
    FROM chunks;
END;

-- ============================================================================
-- 8. Indexes
-- ============================================================================

CREATE UNIQUE INDEX idx_entries_volume_root
    ON entries(volume_id)
    WHERE parent_entry_id IS NULL;

CREATE INDEX idx_entries_parent
    ON entries(parent_entry_id)
    WHERE parent_entry_id IS NOT NULL;

CREATE INDEX idx_entries_file_object
    ON entries(file_object_id);

CREATE INDEX idx_entries_volume_gen
    ON entries(volume_id, seen_gen);

CREATE INDEX idx_entries_ext
    ON entries(extension)
    WHERE extension IS NOT NULL;

CREATE INDEX idx_file_objects_win_id
    ON file_objects(volume_id, win_file_id)
    WHERE win_file_id IS NOT NULL;

CREATE INDEX idx_file_objects_extract_status
    ON file_objects(extract_status)
    WHERE extract_status IN ('pending', 'failed');

CREATE INDEX idx_chunk_embeddings_pending
    ON chunk_embeddings(model_id, chunk_id)
    WHERE status = 'pending';

CREATE UNIQUE INDEX idx_embedding_models_single_active
    ON embedding_models(lifecycle_state)
    WHERE lifecycle_state = 'active';

CREATE INDEX idx_pending_ops_store_id
    ON pending_store_ops(target_store, id);
