FindX — Performance Review & Alternatives Report

Scope reviewed: all 12  findx-core  modules,  findx-cli , both migrations, the WinUI 3 app, and the four spec docs in  findx-architecture-spec .
Method: static review of every performance-relevant path + external research. No benchmarks were run — timings quoted are from the cited sources, not this machine. Treat every multiplier as a hypothesis to verify.

Stated targets (from the spec, to benchmark against)

┌────────────────────────────────────────────────┬────────────────────────────────────────────────┐
│ Path                                           │ Target                                         │
├────────────────────────────────────────────────┼────────────────────────────────────────────────┤
│ Floating window first paint (Nucleo + Tantivy) │ < 30 ms, spec says < 15 ms pass 1              │
│ Nucleo top-K=100 over the hydrated index       │ < 2 ms                                         │
│ Hybrid pass 2 (query embed + ANN + RRF)        │ ~40–90 ms                                      │
│ Query benchmark on 250k entries                │ < 20 ms (exists as #[ignore] test in fuzzy.rs) │
│ Writer micro-batch                             │ 512 ops or 75 ms                               │
└────────────────────────────────────────────────┴────────────────────────────────────────────────┘

────────────────────────────────────────────────────────────────────────────────

1. SQLite write path — largest cheap win

What the code does now ( db_repository.rs ,  scan.rs ,  tantivy_outbox.rs ,  vector_outbox.rs ):
-  upsert_file_object  = 1  SELECT  + 1  UPDATE / INSERT ;  upsert_entry  then does another  SELECT  +  UPDATE / INSERT  → ~4 statements per discovered file, each one re-parsed because the code never uses  prepare_cached  or a held  Statement .
-  drain_tantivy_outbox  /  drain_turbovect_outbox  /  commit_embedding_batch  prepare the same  DELETE / UPDATE  inside the loop body, once per row.
- Triggers stamp time with  CAST(unixepoch('subsec') * 1000 AS INTEGER)  per row — a scalar function call on every outbox insert.
-  findx-cli 's  open_db  sets only  busy_timeout ,  journal_mode ,  foreign_keys ,  recursive_triggers . The spec's  synchronous ,  mmap_size ,  cache_size ,  temp_store  are never applied anywhere.

Research
- Prepared statement + one transaction: 429 → 2,457,000 rows/s; naive 2.70 s → prepared+txn 0.64 s (voidstar, julik.nl).
- Multi-row  INSERT  (500 rows/statement): 3.07M rows/s, ~2× the prepared single-row loop (zeroexp).
-  synchronous=NORMAL  in WAL is corruption-safe and is the standard server default (kerkour).
-  ON CONFLICT ... RETURNING id  collapses SELECT+INSERT+UPDATE into one round trip (must not add  UNIQUE(volume_id, win_file_id)  per the invariants — keep the non-unique hint index and dedupe in memory during the scan).

Alternatives to consider:  rusqlite::Connection::prepare_cached  +  Statement  reuse; multi-row upserts in chunks of 100–500; in-memory  HashMap<FILE_ID_128, (object_id, ctime, size, mtime)>  populated once per scan pass so the common "unchanged file" case costs one hash lookup and zero queries; pass  now_ms  from Rust into the outbox instead of calling  unixepoch()  in triggers.
Expected: 5–50× on ingest throughput. Risk: low, no schema change.

────────────────────────────────────────────────────────────────────────────────

2. Initial / reconciliation scan ( fs.rs ,  winfs.rs )

What the code does: BFS with  fs::read_dir , and for every entry a fresh  read_identity  =  CreateFileW  + 3×  GetFileInformationByHandleEx  +  CloseHandle . That is 5 syscalls/file on top of the directory read, single-threaded, plus  fold_name  doing two  LCMapStringEx  calls and two  Vec<u16>  allocations per name.

Research
- Dir-level metadata APIs return name + FileId + timestamps + size in one buffered syscall per directory:  NtQueryDirectoryFileEx  /  GetFileInformationByHandleEx(FileIdBothDirectoryInfo|FileIdExtdDirectoryInfo) .  jwalk-meta  packages exactly this ( NtQueryDirectoryFileEx , 64 KB batch, rayon, streaming subdir dispatch) (crates.io).
- Same tree, measured:  jwalk  163 ms vs  std::fs::read_dir  631 ms for 107k files (~3.9×) (speedyleion).  rayon::scope  around read_dir: 147 ms.
- Everything/WizFile skip the API entirely and parse  $MFT  sequentially — one linear read, name+size+timestamps decoded together.  FSCTL_ENUM_USN_DATA  alone is fast (1.36M entries in 3.5 s, 87 bytes/entry in RAM, 11.5 ms cold 3-letter query — cabinetos), but it carries no size/mtime, so fetching metadata via  FSCTL_GET_NTFS_FILE_RECORD  per file degrades to 1.34M files / 120 s (jearry).

Alternatives, ranked: (1)  jwalk-meta -style  NtQueryDirectoryFileEx  + rayon — drop-in, ~4×, no elevation; (2) raw  $MFT  pass for first-run indexing of a whole volume — ~10–30×, needs admin + NTFS parsing (a big lift, WinSearch is Rust prior art); (3) keep  FSCTL_ENUM_USN_DATA  for names only.
Also: skip  fold_name 's double call by caching a stack buffer sized to the first call; replace  to_uppercase()  in  scan_policy.rs  with  eq_ignore_ascii_case  (all constants are ASCII). Expected: 3–6× scan, more with MFT. Risk: medium (Win32 buffer parsing).

────────────────────────────────────────────────────────────────────────────────

3. Fuzzy matching ( fuzzy.rs )

What the code does: re-scores all entries on every keystroke, rayon-fold only above  PAR_THRESHOLD = 10_000 , per-worker  Matcher , binary heap, final sort.  hydrate  keeps  Vec<String>  — tens of MB of heap for 1M files, and every query touches every name.

Research — this is where recent projects moved most
-  frizbee  /  neo_frizbee : SIMD Smith-Waterman with a prefilter that rejects ~92% of candidates; on 1.4M Chromium paths, needle "linux": Nucleo 95.06 ms → frizbee parallel 7.60 ms (12.5×), sequential 53.97 ms (1.76×). On 100k partially-matching samples: 3.52 ms → 368 µs (9.5×) (benchmarks, docs.rs).
- Prefilter-by-bitset design in the wild: one 64-bit character-class mask per filename → one  AND +compare rejects a name without reading it ( fsearch , write-up);  fff  re-ranks over  neo_frizbee  for sub-10 ms queries on 500k files (sparkles).
-  skim  now ships  frizbee  and its own  arinae  algorithm (skim).

Alternatives: swap  nucleo  scoring for  frizbee::Matcher::match_list_parallel  (keep nucleo for highlight indices if needed); add a 64-bit char-class bitmask column computed at hydrate time; store names in one contiguous  String  arena with  (offset, len)  instead of  Vec<String> ; keep a persistent matcher/thread pool instead of rebuilding per query; debounce 20–25 ms per spec.
Expected: ~9–12× on ≥200k entries; memory −40–60% with the arena. Risk: low-medium (scoring/ranking changes → re-tune RRF weights).

────────────────────────────────────────────────────────────────────────────────

4. Tantivy usage ( search.rs ,  tantivy_outbox.rs )

What the code does:  apply_ops  calls  self.index.writer(15_000_000)  on every batch, then  commit() .  search_parsed  calls  self.reader.reload()  on every query and builds a new  QueryParser  per query. Confirmed that a fresh writer per batch spawns merge threads and rewrites segment metadata — the exact anti-pattern another project documented as dominating indexing cost (pizen-lynx tantivy_store).

Research
- One writer for the whole process lifetime; treat  commit()  as the durability boundary.  ReloadPolicy::OnCommitWithDelay  reload is asynchronous and not guaranteed done when  commit()  returns — so either keep the explicit  reload()  (correct today) or switch to  ReloadPolicy::Manual  and reload only on the drain worker, not in the query path (docs.rs).
- Longer commits are better: many tiny segments hurt search IO/CPU/index size; let the merge policy coalesce, don't commit every 512 ops during bulk ingest (Masurel).
- Do not replace Tantivy with SQLite FTS5: measured 85,543 vs 3,191 q/s (~27×), p50 9 µs vs 299 µs, and 14% smaller index (sqlite-tantivy benchmarks). Tantivy is the right call; the FTS5 option would only buy single-file transactions.
-  hydrate_entry_op / hydrate_chunk_op  call  resolve_full_path  (recursive CTE) once per outbox row.  scan.rs  already holds the real path — stash it, or hydrate all batch paths in one CTE.

Expected: removes 15 MB alloc + merge churn per batch (biggest ingest win after SQLite), removes a reader reload from the hot query path. Risk: low. Keep  delete_term  →  add_document  →  commit  → outbox-delete ordering; that invariant is what makes replay safe.

────────────────────────────────────────────────────────────────────────────────

5. Vector index ( vector_outbox.rs )

TurboVect is a defensible choice and the design (stable  chunk_id  keys, per-model index, flush-before-SQLite-commit) is correct.  upsert  doing  remove  then  add_with_ids  is the right idempotency trade-off.

Alternatives worth measuring, per 2026 sources

┌────────────────────────────────────┬──────────────────────────────────┬───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┐
│ Option                             │ Fit                              │ Note                                                                                                                                      │
├────────────────────────────────────┼──────────────────────────────────┼───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┤
│ turbovec (current)                 │ quantized in-process index, Rust │ 4-bit search claimed 4.4× FAISS IndexPQFastScan at matched recall (xerj)                                                                  │
│ sqlite-vec                         │ same file as metadata, ACID      │ stable release is brute-force only, no ANN; ~5 q/s on a 1M-vector chart; one maintainer (repo) — good for <50k chunks, not the main store │
│ LanceDB / lance                    │ Rust, IVF-PQ, versioned          │ fastest large mutable set, but heavy (Arrow, protoc/cmake) and not in your SQLite txn (arewelearningyet)                                  │
│ USearch                            │ C++ HNSW, Rust binding           │ 173k QPS on SIFT-100M claimed; no delete-friendly path for your churn (repo)                                                              │
│ hnsw_rs / instant-distance / arroy │ pure Rust HNSW                   │ hnsw_rs lacks deletes; instant-distance frozen (2023); arroy deprecated toward hannoy — all poor fits for outbox deletes                  │
└────────────────────────────────────┴──────────────────────────────────┴───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘

Actionable, not a swap: the spec already calls for tombstone compaction at 20% dead keys — make sure it's implemented; batch  flush()  per model already happens; use  search  with a query-side cutoff instead of full  top_k  when semantic is disabled.

────────────────────────────────────────────────────────────────────────────────

6. Embeddings / local AI (Phase 4, not yet implemented)

This is the single biggest latency lever in the spec (pass 2: 40–90 ms) and a huge throughput lever for backfilling 100k+ chunks.
- EmbeddingGemma 300M (the specified model): ~299 ms per short text on CPU, ~2.0 s for batch of 8, ~9 s for a 1.7k-token doc (benchmark); <15 ms only on EdgeTPU (Google). That makes a full re-embed of a real corpus a multi-hour job.
- Model2Vec static embeddings ( model2vec-rs ,  blink-8M ): 218,289 articles/s (~4.5 µs each), 8 MB on disk, int8 support, ~94% of  all-MiniLM-L6-v2  average MTEB (Minish 0.11, model2vec-rs 0.4). That is ~4 orders of magnitude faster than a 300M transformer for indexing.
- fastembed-rs already wraps  ort  + HF tokenizers and ships  EmbeddingGemma300MQ4  (4-bit) (crates.io).

Recommended shape: two-tier — static Model2Vec index for recall at ingest speed, EmbeddingGemma (int8/Q4, DirectML) only for query embedding + optional re-rank of the top ~100. Keeps the spec's  embedding_models  abstraction (it already versions dimensions/distance/prompts) and keeps pass 2 under budget. Risk: quality trade-off — needs an eval set, not vibes.

────────────────────────────────────────────────────────────────────────────────

7. Content extraction (Phase 2/4, not yet implemented)

You have a  demo-corpus  with  .pdf ,  .xlsx ,  .md  — but no extractor crate yet.
- Office: office_oxide 1.7 ms/docx, calamine 4.2 ms/xlsx, docx-rs 5.0 ms, vs markitdown 147 ms/docx (benchmarks). Use  calamine  for xlsx,  office_oxide / rust-docx  for docx.
- PDF:  pdfium-render  is the accurate path but serializes all calls behind a mutex — parallelize with processes, not threads (repo). A PDFium-based fork reaches 3.9 ms/page vs 140 ms/page for pymupdf4llm (LiteParse).
- Skip work before parsing: size cap + extension allowlist +  content_hash  (BLAKE3) short-circuit; use xxh3/FILE_ID+size+mtime as a prefilter before hashing full contents.

────────────────────────────────────────────────────────────────────────────────

8. WinUI 3 app ( MainWindow.xaml.cs )

The UI is currently sample data, but the patterns will not survive real results:
-  UpdateResults()  runs on every  TextChanged , does  Results.Clear()  then one  Add  per item — each  Add  fires a  CollectionChanged  and re-layout;  ObservableCollection  bulk  Add  in a loop is documented as a re-layout storm (lucentowl, MS Learn).
-  UpdateSelection()  rebuilds  MetadataRows  as new  Grid  +  TextBlock  +  Border  objects per selection — allocation on every arrow key.
- No 25 ms debounce (the spec requires it), no  CancellationTokenSource , no two-phase result merge.
-  x:Bind  with  x:DataType  is already used — good, that's the fast binding path.

Alternatives: 25 ms debounce +  CancellationTokenSource ;  AdvancedCollectionView  ( CommunityToolkit.WinUI ) for filtered views; replace the data source wholesale and raise a single  Reset  (or use  ItemsRepeater  +  IKeyIndexMapping  to keep containers); virtualize the metadata panel with  x:Phase ; precompute  FileResult  display strings off the UI thread.
Expected: removes the per-keystroke layout storm — matters once results are real, not with 6 samples.

────────────────────────────────────────────────────────────────────────────────

9. Smaller, still real

┌────────────────────────────────────────────────────────────────────────────────┬────────────────┬─────────────────────────────────────────────────────────────────────────┐
│ Finding                                                                        │ Where          │ Fix                                                                     │
├────────────────────────────────────────────────────────────────────────────────┼────────────────┼─────────────────────────────────────────────────────────────────────────┤
│ parse_usn_buffer allocates a Vec<u16> + String per record (1M+ on a full scan) │ usn.rs         │ reuse one scratch buffer, String::from_utf16_lossy into a pooled String │
│ Pattern::parse + new Matcher per query                                         │ fuzzy.rs       │ cache parsed pattern; reuse matchers on a fixed pool                    │
│ fold_name = 2× LCMapStringEx + 2 allocs per name                               │ winfs.rs       │ size-once + reuse buffer; cache folded names                            │
│ scan_policy to_uppercase() alloc per entry                                     │ scan_policy.rs │ eq_ignore_ascii_case                                                    │
│ directory_ids: HashMap<PathBuf, i64> + path.clone() per entry                  │ scan.rs        │ intern paths / key by parent id                                         │
│ resolve_full_path CTE per hit for fuzzy hydration                              │ fuzzy.rs, CLI  │ batch-resolve all displayed ids in one CTE                              │
│ scan.rs counts then deletes stale rows (two full passes)                       │ scan.rs        │ DELETE ... RETURNING or a temp table                                    │
│ BLAKE3 (planned)                                                               │ schema         │ use BLAKE3 update_rayon for large files; xxh3 prefilter                 │
└────────────────────────────────────────────────────────────────────────────────┴────────────────┴─────────────────────────────────────────────────────────────────────────┘

────────────────────────────────────────────────────────────────────────────────

Prioritized plan

P0 — cheap, no architecture change
1. Prepared-statement cache + multi-row upserts +  ON CONFLICT ... RETURNING id ; move  unixepoch()  out of triggers. (5–50× ingest)
2. Apply the full writer pragma set ( synchronous=NORMAL  during bulk scan,  mmap_size ,  cache_size ,  temp_store ).
3. One long-lived Tantivy writer; reload on the drain worker only; stop rebuilding  QueryParser .

P1 — swap components
4.  frizbee / neo_frizbee  in place of nucleo scoring, plus a char-class bitmask prefilter. (~10× query)
5.  NtQueryDirectoryFileEx -based parallel walk ( jwalk-meta  or in-house) instead of  read_dir  + per-file handle. (~4× scan)
6. Batch outbox hydration (one CTE, or reuse the path already in hand).

P2 — bigger bets
7.  $MFT  direct read for first-run volume indexing (~10–30×, needs admin, Rust prior art exists).
8. Two-tier embeddings: Model2Vec for ingest, EmbeddingGemma int8/Q4 for query + re-rank.
9. UI debounce + collection reset + precomputed rows.

P3 — measure, then decide: TurboVect 4-bit/tombstone compaction,  pdfium  process-level parallelism, name arena.

How to verify: the repo already has  bench_sub_20ms_on_250k_entries  ( #[ignore] d). Add siblings for (a) scan throughput on a synthetic 100k-file tree, (b)  drain_tantivy_outbox  ops/s, (c) full SQLite upsert pass. Without those numbers, every multiplier above is someone else's hardware.

Sources: voidstar.tech/sqlite_insert_speed · zeroexp.dev/library/sqlite-insert-transactions-benchmark · kerkour.com/sqlite-for-servers · blog.julik.nl/2025/01/maximum-speed-sqlite-inserts · docs.rs/tantivy (IndexWriter, ReloadPolicy) · fulmicoton.com/posts/behold-tantivy-part2 · github.com/russellromney/sqlite-tantivy/BENCHMARK_RESULTS.md · deepwiki.com/saghen/frizbee/6.2-benchmark-results · docs.rs/frizbee · github.com/skim-rs/skim · speedyleion.github.io (Rust dir walking pt.2) · crates.io/crates/jwalk-meta · github.com/OliverD25/cabinetos/docs/indexer.md · dev.to/jearry (MFT search engine) · github.com/STE-FalconSoftware/WinSearch · github.com/asg017/sqlite-vec · xerj.org/compare/fastest-embedded-vector-database-2026 · github.com/unum-cloud/usearch · arewelearningyet.com/retrieval · minish.ai/blog/2026-12-01-model2vec-0110 · minish.ai/blog/2026-11-09-model2vec-rs-040 · github.com/starlinghq/starling (EmbeddingGemma2 bench) · developers.googleblog.com/en/introducing-embeddinggemma · crates.io/crates/fastembed · github.com/ajrcarey/pdfium-render · docs.rs/crate/office_oxide · llama-index liteparse blog · learn.microsoft.com (ItemsRepeater, ListView perf) · lucentowl.com (WinUI collection controls)