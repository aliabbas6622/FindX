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
    "PERFLOGS",
    "MSOCACHE",
    "CONFIG.MSI",
    "WINDOWSAPPS",
    "ONEDRIVETEMP",
    "DOCUMENTS AND SETTINGS",
];

const SKIPPED_NESTED_FOLDERS: &[&str] = &[
    ".GIT",
    ".SVN",
    ".HG",
    "NODE_MODULES",
    "__PYCACHE__",
    ".VENV",
    "VENV",
    ".CARGO",
    ".RUSTUP",
    ".GRADLE",
    ".NPM",
    ".CACHE",
    "APPDATA",
    "TEMP",
    "TMP",
    "CACHE",
    "CODE CACHE",
    "GPUCACHE",
    "CRASHDUMPS",
];

pub fn should_skip_path(path: &Path) -> bool {
    for component in path.components() {
        if let Component::Normal(name) = component {
            let s = name.to_string_lossy();
            if should_skip_relative_name(&s) {
                return true;
            }
        }
    }
    false
}

pub fn should_skip_relative_name(name: &str) -> bool {
    SKIPPED_ROOT_FOLDERS
        .iter()
        .chain(SKIPPED_NESTED_FOLDERS.iter())
        .any(|skip| name.eq_ignore_ascii_case(skip))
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
