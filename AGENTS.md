# AGENTS.md — AI Coding Agent Implementation Directives

You are implementing **FindX**, a Windows-native hybrid desktop search engine written in **Rust** (`findx-core`, `findx-ffi`) with a **WinUI 3 + C#** desktop UI. Follow these specifications strictly. Do not invent alternative schemas, bypass the outbox, or introduce cross-store shortcuts.

---

## 1. Non-Negotiable Architectural Invariants

1. **SQLite is the Single Source of Truth:**
   - Never write directly to Tantivy or TurboVect from filesystem watchers or UI handlers.
   - All state mutations (`file_objects`, `entries`, `chunks`, `embedding_models`) MUST commit in SQLite first; SQLite triggers populate `pending_store_ops`, and background outbox workers converge Tantivy and TurboVect idempotently.
2. **Hard Links Are First-Class (`file_objects` vs. `entries`):**
   - Never put `UNIQUE(volume_id, win_file_id)` on `file_objects` or `entries`. NTFS hard links (`WinSxS`, Git object stores, `pnpm` caches) share the exact same `FILE_ID_128`.
   - `file_objects` stores physical file state, BLAKE3 `content_hash`, and `chunks`. `entries` stores directory links (`volume_id`, `parent_entry_id`, `file_object_id`, `name_folded`). Multiple `entries` may reference one `file_object_id`.
3. **Never Trust `FILE_ID_128` Alone Over Time:**
   - Windows recycles MFT slots and sequence numbers. Always validate `(volume_id, win_file_id)` against `creation_time_100ns` (`FILETIME` `CreationTime`). If `creation_time_100ns` differs, clear `win_file_id = NULL` on the retired `file_objects` row and insert a new `file_objects` row.
4. **Parent-Pointer Tree — Never Store Full Paths on `entries`:**
   - `entries` stores only `parent_entry_id`, `name`, and `name_folded`.
   - Renaming or moving a directory updates **only that directory's own `entries` row** in SQLite, then enqueues descendant `upsert_entry` ops into `pending_store_ops` via recursive CTE so Tantivy refreshes path tokens asynchronously.
5. **Strict Path & Case-Folding Conventions:**
   - `volumes.mount_point` has **no trailing backslash** (e.g., `C:` or `\\server\share`).
   - Every volume has exactly one synthetic root row in `entries` (`parent_entry_id IS NULL`, `name = ''`, `name_folded = ''`).
   - Compute `name_folded` in Rust using Win32 `LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_LOWERCASE, ...)` — never SQLite `NOCASE` (which only folds ASCII) or Rust `.to_lowercase()` (which diverges from NTFS Unicode case tables).
6. **Crash-Safe Commit Ordering for External Stores:**
   - **Outbox Drain:** Apply operations to Tantivy (`delete_term` before `add_document`, then `writer.commit()`) or TurboVect (`remove`, then `flush()`) **BEFORE** executing `DELETE FROM pending_store_ops WHERE id = ?`.
   - **Embedding Worker:** Call `turbovect.remove(chunk_id)` -> `turbovect.upsert(chunk_id, vec)` -> `turbovect.flush()` **BEFORE** committing `UPDATE chunk_embeddings SET status = 'embedded'` in SQLite.
   - **Chunk Deletes:** `trg_chunks_after_delete` MUST enqueue `delete_vector` for all `embedding_models` unconditionally, even if `chunk_embeddings.status = 'pending'`.
7. **Strict Model Isolation in TurboVect:**
   - Never store vectors from different `embedding_models.id` profiles or dimensions in the same TurboVect index. Each `embedding_models` row owns a dedicated `index_path`.

---

## 2. Concurrency & SQLite Rules

- **Single Writer Thread:** Spawn one dedicated OS thread owning the single writable `rusqlite::Connection`. All write operations arrive over a bounded `crossbeam::channel` and are micro-batched (50–100 ms or 512 events).
- **Read-Only Pool:** Maintain a fixed pool of `2..=4` connections opened with `OpenFlags::SQLITE_OPEN_READ_ONLY` and `PRAGMA query_only = ON` for `SEARCH` and metadata hydration.
- **Pragma Order:** Always execute `PRAGMA busy_timeout = 5000;` as the **first** statement on every connection before touching the database header.
- **Bundled SQLite:** Enable `rusqlite = { features = ["bundled"] }` to guarantee SQLite `>= 3.38.0` (`STRICT` tables + `unixepoch('subsec')`).

---

## 3. Windows API Implementation Rules

- **NTFS Discovery & Watching:**
  - Open volume handle (`\\.\C:`) and query `FSCTL_QUERY_USN_JOURNAL`.
  - On startup, verify `queried_journal_id == stored.usn_journal_id` AND `stored.last_processed_usn >= queried_lowest_valid_usn` AND `>= queried_first_usn`. Any mismatch triggers a generation-based full reconciliation (`reconcile_gen + 1`).
  - Extract `FILE_ID_128` and `CreationTime` via `GetFileInformationByHandleEx` (`FileIdInfo` and `FileBasicInfo`).
- **Cycle Prevention on Out-of-Order Directory Moves:**
  - Before calling `rename_or_move_entry`, verify `new_parent_entry_id != entry_id` and walk ancestors of `new_parent_entry_id` to confirm `entry_id` is not an ancestor.
- **Non-NTFS Fallback:**
  - For `ReFS`, `exFAT`, or `SMB` (`watch_mode = 'rdcw'`), use `ReadDirectoryChangesW` with `FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE`.

---

## 4. C ABI (`findx-ffi`) & WinUI 3 Rules

- Every `extern "C"` function MUST wrap its body in `std::panic::catch_unwind` and return an explicit integer status code (`0 = Ok`, non-zero = error code) plus thread-local or out-param UTF-8 error message. Never unwind across FFI.
- All strings crossing FFI are UTF-8 (`*const c_char` / `*mut c_char`) with explicit `findx_free_string` / `findx_free_search_results` destructors bound to C# `SafeHandle` classes.
- WinUI 3 UI must remain fast, minimal, and keyboard-first:
  - Floating search window (`Alt+Space` global hotkey) renders top results in `< 30 ms` by returning Nucleo + Tantivy hits immediately and streaming TurboVect semantic hits asynchronously as embeddings complete.
  - Group multiple hard links pointing to the same `file_object_id` under a primary path with an expandable "+N hard links" badge rather than cluttering top results with duplicate content snippets.

---

## 5. Phased Implementation Plan & Verification Gates

Execute implementation in this exact order. Do not advance to the next phase until all tests in the current phase pass:

- **Phase 1 — Storage Core (`findx-core::db`):**
  - Apply `migrations/0001_init.sql`.
  - Implement `FindXRepository` (`rust/src/db_repository.rs`) and `VectorIndex` / outbox workers (`rust/src/vector_outbox.rs`).
  - **Gate:** `cargo test --test db_architecture_tests` passes all 9 tests.
- **Phase 2 — Windows Filesystem Engine (`findx-core::fs`):**
  - Implement initial volume scanner (`FSCTL_ENUM_USN_DATA` + directory walk fallback), `FSCTL_READ_USN_JOURNAL` reader, `ReadDirectoryChangesW` watcher, and `LCMapStringEx` case folding.
  - **Gate:** Integration test creating/renaming/hard-linking/deleting nested directories on a temp NTFS directory converges SQLite state cleanly.
- **Phase 3 — Lexical & Fuzzy Search (`findx-core::search`):**
  - Implement `nucleo` fuzzy matcher hydrated from `entries` on startup, `tantivy` index (`e:<entry_id>` and `c:<chunk_id>` schemas), query filter parser (`ext:`, `modified:`, `size:`, `path:`), and Tantivy outbox drain worker.
  - **Gate:** Sub-20ms query benchmark on 250k synthetic entries.
- **Phase 4 — Local AI & TurboVect (`findx-core::ai`):**
  - Implement concrete `TurboVectIndex` implementing `VectorIndex`, document chunker (persisting normalized text to `chunk_contents`), EmbeddingGemma 2 tokenizer + task prompts, ONNX Runtime (`ort`) primary runner, `llama.cpp` GGUF fallback runner, and atomic model switching.
  - **Gate:** Dimension-switch test (`384d -> 768d`) completes offline from `chunk_contents` and swaps `active` model without search downtime.
- **Phase 5 — Hybrid RRF Fusion & C ABI (`findx-ffi`):**
  - Combine Nucleo, Tantivy, and TurboVect ranks via Reciprocal Rank Fusion (`RRF`), hydrate metadata via read-only SQLite pool, and expose `extern "C"` API.
  - **Gate:** Memory leak check (zero leaked allocations across 10,000 FFI query/free cycles).
- **Phase 6 — WinUI 3 Desktop Application (`FindX.App`):**
  - Implement System Tray icon, global hotkey hook, Floating Search Window, Full FindX Window, and C# `LibraryImport` P/Invoke layer.
