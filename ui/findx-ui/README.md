# FindX Rust UI

A small Rust-only native Windows search window using Win32 controls and the Windows 11 acrylic backdrop. It has no UI framework dependency. The sample results are ready to connect to `findx-core` once the search service API is settled.

Run from the repository root:

```powershell
cargo run --offline --manifest-path .\ui\findx-ui\Cargo.toml
```

This app reuses the cached `windows` crate already used by FindX and adds no package downloads.
