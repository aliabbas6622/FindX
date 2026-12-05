use crate::scan_policy::should_skip_relative_name;
use crate::winfs::read_identity;
use std::collections::VecDeque;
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

/// Breadth-first directory-tree scan. Identity, timestamps, and attributes are
/// read from a real file handle on Windows; that same pair of
/// `(FILE_ID_128, CreationTime)` is what the repository uses to detect recycled
/// MFT slots.
pub fn scan_directory_tree(root: &Path) -> std::io::Result<Vec<DiscoveredEntry>> {
    let mut result = Vec::new();
    let mut queue = VecDeque::from([root.to_path_buf()]);

    while let Some(dir) = queue.pop_front() {
        for entry in fs::read_dir(&dir)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy().into_owned();
            if should_skip_relative_name(&name) {
                continue;
            }

            let path = entry.path();
            let identity = match read_identity(&path) {
                Ok(identity) => identity,
                Err(_) => continue,
            };
            let is_dir = identity.is_dir;

            result.push(DiscoveredEntry {
                path: path.clone(),
                name,
                size_bytes: identity.size_bytes,
                modified_time_100ns: identity.modified_time_100ns,
                creation_time_100ns: identity.creation_time_100ns,
                win_file_id: identity.win_file_id,
                win_attributes: identity.win_attributes,
                is_dir,
            });

            if is_dir {
                queue.push_back(path);
            }
        }
    }

    Ok(result)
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
