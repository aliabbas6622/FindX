use std::path::{Component, Path};

const SKIPPED_ROOT_FOLDERS: &[&str] = &[
    "$RECYCLE.BIN",
    "SYSTEM VOLUME INFORMATION",
    "WINDOWS",
    "WINDOWS.OLD",
    "PROGRAMDATA",
    "PROGRAM FILES",
    "PROGRAM FILES (X86)",
    "RECOVERY",
];

const SKIPPED_NESTED_FOLDERS: &[&str] = &[
    ".GIT",
    ".SVN",
    "NODE_MODULES",
];

pub fn should_skip_path(path: &Path) -> bool {
    for component in path.components() {
        if let Component::Normal(name) = component {
            let folded = name.to_string_lossy().to_uppercase();
            if SKIPPED_ROOT_FOLDERS.contains(&folded.as_str())
                || SKIPPED_NESTED_FOLDERS.contains(&folded.as_str())
            {
                return true;
            }
        }
    }
    false
}

pub fn should_skip_relative_name(name: &str) -> bool {
    let folded = name.to_uppercase();
    SKIPPED_ROOT_FOLDERS.contains(&folded.as_str())
        || SKIPPED_NESTED_FOLDERS.contains(&folded.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_windows_system_folders_case_insensitively() {
        assert!(should_skip_relative_name("Windows"));
        assert!(should_skip_relative_name("WINDOWS.OLD"));
        assert!(should_skip_relative_name("System Volume Information"));
        assert!(should_skip_path(Path::new(r"C:\Windows\System32")));
    }

    #[test]
    fn keeps_normal_user_folders() {
        assert!(!should_skip_relative_name("Users"));
        assert!(!should_skip_relative_name("Projects"));
        assert!(!should_skip_path(Path::new(r"C:\Users\aliab\Documents")));
    }

    #[test]
    fn skips_developer_junk_folders() {
        assert!(should_skip_relative_name("node_modules"));
        assert!(should_skip_relative_name(".git"));
        assert!(should_skip_path(Path::new(r"C:\Projects\App\node_modules\package")));
    }
}
