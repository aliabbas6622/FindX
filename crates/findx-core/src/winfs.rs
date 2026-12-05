//! Win32 filesystem identity, timestamps, and NTFS-compatible case folding.
//!
//! `FILE_ID_128` + `CreationTime` identify a physical file object; the pair is
//! what lets the repository detect recycled MFT slots. Names are folded with
//! `LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_LOWERCASE)` so the stored
//! `name_folded` matches NTFS case-insensitivity instead of Rust's Unicode
//! lowercasing.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const UNIX_TO_WINDOWS_100NS: i128 = 116_444_736_000_000_000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileIdentity {
    pub win_file_id: Option<[u8; 16]>,
    pub creation_time_100ns: Option<i64>,
    pub modified_time_100ns: Option<i64>,
    pub size_bytes: u64,
    pub is_dir: bool,
    pub win_attributes: u32,
}

/// Converts a `SystemTime` to a Win32 FILETIME value in 100 ns ticks.
pub fn system_time_to_filetime(time: SystemTime) -> Option<i64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    let elapsed_100ns = i128::try_from(duration.as_nanos() / 100).ok()?;
    i64::try_from(UNIX_TO_WINDOWS_100NS + elapsed_100ns).ok()
}

#[cfg(windows)]
mod platform {
    use super::{FileIdentity, Path};
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM};
    use windows::Win32::Globalization::{LCMapStringEx, LCMAP_LOWERCASE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandleEx, FileBasicInfo, FileIdInfo, FileStandardInfo,
        FILE_BASIC_INFO, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STANDARD_INFO, OPEN_EXISTING,
    };

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// Folds a filename using the same invariant locale mapping NTFS uses.
    pub fn fold_name(name: &str) -> String {
        if name.is_empty() {
            return String::new();
        }
        let source: Vec<u16> = name.encode_utf16().collect();
        let invariant: Vec<u16> = vec![0]; // LOCALE_NAME_INVARIANT

        let required = unsafe {
            LCMapStringEx(
                PCWSTR::from_raw(invariant.as_ptr()),
                LCMAP_LOWERCASE,
                &source,
                None,
                None,
                None,
                LPARAM(0),
            )
        };
        if required <= 0 {
            return name.to_lowercase();
        }

        let mut dest = vec![0u16; required as usize];
        let written = unsafe {
            LCMapStringEx(
                PCWSTR::from_raw(invariant.as_ptr()),
                LCMAP_LOWERCASE,
                &source,
                Some(&mut dest),
                None,
                None,
                LPARAM(0),
            )
        };
        if written <= 0 {
            return name.to_lowercase();
        }
        String::from_utf16_lossy(&dest[..written as usize])
    }

    pub fn read_identity(path: &Path) -> std::io::Result<FileIdentity> {
        let wide = wide_path(path);
        let handle = unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_BACKUP_SEMANTICS.0),
                None,
            )
        }
        .map_err(std::io::Error::from)?;
        let handle = OwnedHandle(handle);

        let mut id = FILE_ID_INFO::default();
        let mut basic = FILE_BASIC_INFO::default();
        let mut standard = FILE_STANDARD_INFO::default();

        unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FileIdInfo,
                &mut id as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
            .map_err(std::io::Error::from)?;
            GetFileInformationByHandleEx(
                handle.0,
                FileBasicInfo,
                &mut basic as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
            .map_err(std::io::Error::from)?;
            GetFileInformationByHandleEx(
                handle.0,
                FileStandardInfo,
                &mut standard as *mut _ as *mut core::ffi::c_void,
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
            .map_err(std::io::Error::from)?;
        }

        Ok(FileIdentity {
            win_file_id: Some(id.FileId.Identifier),
            creation_time_100ns: (basic.CreationTime != 0).then_some(basic.CreationTime),
            modified_time_100ns: (basic.LastWriteTime != 0).then_some(basic.LastWriteTime),
            size_bytes: u64::try_from(standard.EndOfFile).unwrap_or(0),
            is_dir: standard.Directory.0 != 0,
            win_attributes: basic.FileAttributes,
        })
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{FileIdentity, Path};

    pub fn fold_name(name: &str) -> String {
        name.to_lowercase()
    }

    pub fn read_identity(path: &Path) -> std::io::Result<FileIdentity> {
        let metadata = std::fs::symlink_metadata(path)?;
        Ok(FileIdentity {
            win_file_id: None,
            creation_time_100ns: metadata.created().ok().and_then(super::system_time_to_filetime),
            modified_time_100ns: metadata.modified().ok().and_then(super::system_time_to_filetime),
            size_bytes: metadata.len(),
            is_dir: metadata.is_dir(),
            win_attributes: 0,
        })
    }
}

pub use platform::{fold_name, read_identity};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_names_to_invariant_lowercase() {
        assert_eq!(fold_name("README.MD"), "readme.md");
        assert_eq!(fold_name("Café.TXT"), "café.txt");
        assert_eq!(fold_name(""), "");
    }

    #[test]
    fn reads_file_identity_and_creation_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity-test.txt");
        std::fs::write(&path, b"hello").unwrap();

        let identity = read_identity(&path).unwrap();
        assert_eq!(identity.size_bytes, 5);
        assert!(!identity.is_dir);
        assert!(identity.modified_time_100ns.is_some());
        #[cfg(windows)]
        {
            assert!(identity.win_file_id.is_some());
            assert!(identity.creation_time_100ns.is_some());
        }
    }

    #[cfg(windows)]
    #[test]
    fn hard_links_share_file_id() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&original, b"shared").unwrap();
        std::fs::hard_link(&original, &link).unwrap();

        let a = read_identity(&original).unwrap();
        let b = read_identity(&link).unwrap();
        assert_eq!(a.win_file_id, b.win_file_id);
        assert_eq!(a.creation_time_100ns, b.creation_time_100ns);
    }

    #[cfg(windows)]
    #[test]
    fn reports_directory_identity() {
        let dir = tempfile::tempdir().unwrap();
        let identity = read_identity(dir.path()).unwrap();
        assert!(identity.is_dir);
        assert!(identity.win_file_id.is_some());
    }
}
