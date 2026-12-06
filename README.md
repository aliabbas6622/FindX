# FindX — Windows-Native Hybrid Desktop Search Engine

FindX is a local-first, low-latency desktop search engine for Windows 10/11 combining:
- **NTFS USN Journal + `ReadDirectoryChangesW`** real-time filesystem tracking
- **SQLite (WAL + `STRICT` + Outbox Triggers)** as the single source of truth
- **Nucleo** for instant in-memory fuzzy filename matching
- **Tantivy** for BM25 lexical filename and document content search
- **TurboVect** for pure-Rust Approximate Nearest Neighbor (ANN) vector search
- **EmbeddingGemma 2** via **Windows ML / ONNX Runtime** (primary) and **llama.cpp GGUF** (fallback)
- **WinUI 3 + C#** native desktop UI communicating with **Rust (`findx-core`)** over a C ABI (`P/Invoke`) boundary

## Screenshots

The desktop search window (`ui/findx-ui`): native Rust + Win32, Windows 11 acrylic glass, no UI framework.
All files shown are dummy data created for these screenshots.

| Search | Actions panel (Ctrl+K) |
|---|---|
| ![Search results](docs/screenshots/01-search.png) | ![Actions panel](docs/screenshots/02-actions.png) |

| Filter dropdown | Preview |
|---|---|
| ![Filter dropdown](docs/screenshots/03-filter.png) | ![Preview pane](docs/screenshots/04-preview.png) |

## Archive Contents

```text
findx-architecture-spec/
├── README.md                              # Project overview and workspace guide
├── AGENTS.md                              # Strict engineering instructions for AI coding agents
├── docs/
│   ├── 01_architecture.md                 # End-to-end architecture, diagram, and threading model
│   ├── 02_storage_and_sync_protocol.md    # SQLite schema rationale, outbox protocol, crash & USN recovery
│   ├── 03_search_and_ai_pipeline.md       # Hybrid RRF search fusion & EmbeddingGemma 2 lifecycle
│   └── 04_ffi_and_winui3_spec.md          # Rust C ABI contract, P/Invoke rules, and WinUI 3 UX spec
├── diagrams/
│   └── findx_architecture.mmd             # Standalone Mermaid system architecture diagram
├── migrations/
│   ├── 0001_init.sql                      # Complete STRICT SQLite DDL, triggers, and indexes
│   └── 0002_use_turbovect.sql             # Incremental migration from USearch to TurboVect
└── rust/
    ├── Cargo.toml.template                # Recommended Cargo dependencies and feature flags
    ├── src/
    │   ├── db_repository.rs               # FindXRepository (hard links, File-ID reuse, parent-pointer renames)
    │   └── vector_outbox.rs               # VectorIndex trait, TurboVect outbox drain, atomic batch commits
    └── tests/
        └── db_architecture_tests.rs       # Executable SQLite + Rust integration tests (Tests 1–9)
```

## Target Workspace Layout

```text
findx/
├── crates/
│   ├── findx-core/        # SQLite repository, USN/RDCW watchers, extractors, Nucleo, Tantivy, TurboVect, AI service
│   └── findx-ffi/         # #[repr(C)] extern "C" C ABI boundary + panic guards
├── migrations/
│   └── 0001_init.sql
├── ui/
│   └── FindX.App/         # WinUI 3 (Windows App SDK) C# desktop app, system tray, global hotkey, P/Invoke bindings
└── tests/
    └── db_architecture_tests.rs
```

## Build & Runtime Prerequisites

- **OS:** Windows 10 (build 19041+) or Windows 11 (x64 / ARM64)
- **Rust:** Stable toolchain (`>= 1.82`), MSVC target (`x86_64-pc-windows-msvc`)
- **SQLite:** Minimum version `>= 3.38.0` (statically linked `>= 3.45.0` via `rusqlite` `bundled` feature; do not rely on OS `winsqlite3.dll`)
- **.NET / UI:** .NET 8+ and Windows App SDK 1.6+ (WinUI 3)
- **Local AI Runtimes:** ONNX Runtime (`ort` with DirectML / Windows ML execution provider) and optional `llama.cpp` C bindings for GGUF
