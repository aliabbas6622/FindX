use crate::scan_policy::should_skip_relative_name;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const UNIX_TO_WINDOWS_100NS: i128 = 116_444_736_000_000_000;

#[derive(Debug, Clone)]
pub struct DiscoveredEntry {
    pub path: PathBuf,
    pub name: String,
    pub size_bytes: u64,
    pub modified_time_100ns: Option<i64>,
    pub is_dir: bool,
}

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

            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            let is_dir = metadata.is_dir();
            let modified_time_100ns = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .and_then(|duration| {
                    let elapsed_100ns = i128::try_from(duration.as_nanos() / 100).ok()?;
                    i64::try_from(UNIX_TO_WINDOWS_100NS + elapsed_100ns).ok()
                });

            let path = entry.path();
            result.push(DiscoveredEntry {
                path: path.clone(),
                name,
                size_bytes: metadata.len(),
                modified_time_100ns,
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
    }
}
