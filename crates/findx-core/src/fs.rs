use crate::scan_policy::should_skip_relative_name;
use crate::winfs::{read_directory_entries, read_identity};
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct DiscoveredEntry {
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
    pub modified_time_100ns: Option<i64>,
    pub creation_time_100ns: Option<i64>,
    pub win_file_id: Option<[u8; 16]>,
    pub win_attributes: u32,
    pub is_dir: bool,
}

/// Breadth-first directory-tree scan, parallelized per BFS level with
/// batched `FileIdExtdDirectoryInfo` reads on Windows. Parents are always
/// emitted before their children so `reconcile_directory_tree` can resolve
/// `parent_entry_id` in a single forward pass.
pub fn scan_directory_tree(root: &Path) -> std::io::Result<Vec<DiscoveredEntry>> {
    let mut result = Vec::new();
    let mut current_level = vec![root.to_path_buf()];

    while !current_level.is_empty() {
        let level_outputs: Vec<std::io::Result<(Vec<DiscoveredEntry>, Vec<PathBuf>)>> =
            if current_level.len() == 1 {
                vec![scan_single_dir(&current_level[0])]
            } else {
                current_level.par_iter().map(|dir| scan_single_dir(dir)).collect()
            };

        let is_root_level = result.is_empty() && current_level.len() == 1;
        let mut next_level = Vec::new();
        for (idx, item) in level_outputs.into_iter().enumerate() {
            match item {
                Ok((entries, subdirs)) => {
                    result.extend(entries);
                    next_level.extend(subdirs);
                }
                Err(err) => {
                    if is_root_level && idx == 0 {
                        return Err(err);
                    }
                    // Unreadable subdirectory (e.g. access denied): skip subtree.
                }
            }
        }
        current_level = next_level;
    }

    Ok(result)
}

fn scan_single_dir(dir: &Path) -> std::io::Result<(Vec<DiscoveredEntry>, Vec<PathBuf>)> {
    if let Ok(metas) = read_directory_entries(dir) {
        let mut entries = Vec::with_capacity(metas.len());
        let mut subdirs = Vec::new();
        for meta in metas {
            if should_skip_relative_name(&meta.name) {
                continue;
            }
            let path = dir.join(&meta.name);
            let is_dir = meta.identity.is_dir;
            if is_dir {
                subdirs.push(path.clone());
            }
            entries.push(DiscoveredEntry {
                path,
                name: meta.name,
                size_bytes: meta.identity.size_bytes,
                modified_time_100ns: meta.identity.modified_time_100ns,
                creation_time_100ns: meta.identity.creation_time_100ns,
                win_file_id: meta.identity.win_file_id,
                win_attributes: meta.identity.win_attributes,
                is_dir,
            });
        }
        return Ok((entries, subdirs));
    }

    // Fallback for filesystems that do not support `FileIdExtdDirectoryInfo`.
    let mut entries = Vec::new();
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if should_skip_relative_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(identity) = read_identity(&path) else {
            continue;
        };
        let is_dir = identity.is_dir;
        if is_dir {
            subdirs.push(path.clone());
        }
        entries.push(DiscoveredEntry {
            path,
            name,
            size_bytes: identity.size_bytes,
            modified_time_100ns: identity.modified_time_100ns,
            creation_time_100ns: identity.creation_time_100ns,
            win_file_id: identity.win_file_id,
            win_attributes: identity.win_attributes,
            is_dir,
        });
    }
    Ok((entries, subdirs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn creates_and_scans_nested_directory_without_windows_junk() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("nested\\folder")).unwrap();
        fs::write(dir.path().join("nested\\folder\\main.rs"), "fn main() {}").unwrap();
        fs::create_dir(dir.path().join("node_modules")).unwrap();

        let entries = scan_directory_tree(dir.path()).unwrap();
        assert!(entries.iter().any(|entry| entry.name == "nested"));
        assert!(entries.iter().any(|entry| entry.name == "main.rs"));
        assert!(!entries.iter().any(|entry| entry.name == "node_modules"));

        let main = entries.iter().find(|entry| entry.name == "main.rs").unwrap();
        assert_eq!(main.size_bytes, 12);
        #[cfg(windows)]
        assert!(main.win_file_id.is_some());
    }
}
