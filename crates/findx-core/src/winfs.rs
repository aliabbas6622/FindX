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

#[derive(Debug, Clone)]
pub struct DirEntryMeta {
    pub name: String,
    pub identity: FileIdentity,
}

/// Converts a `SystemTime` to a Win32 FILETIME value in 100 ns ticks.
pub fn system_time_to_filetime(time: SystemTime) -> Option<i64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    let elapsed_100ns = i128::try_from(duration.as_nanos() / 100).ok()?;
    i64::try_from(UNIX_TO_WINDOWS_100NS + elapsed_100ns).ok()
}

#[cfg(windows)]
mod platform {
    use super::{DirEntryMeta, FileIdentity, Path};
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, HANDLE, LPARAM};
    use windows::Win32::Globalization::{LCMapStringEx, LCMAP_LOWERCASE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FileBasicInfo, FileIdExtdDirectoryInfo, FileIdExtdDirectoryRestartInfo,
        FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_DIRECTORY,
        FILE_BASIC_INFO, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_ID_EXTD_DIR_INFO, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, OPEN_EXISTING,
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
        // Fast path: ASCII names fold identically under LOCALE_NAME_INVARIANT.
        if name.is_ascii() {
            return name.to_ascii_lowercase();
        }

        const STACK_CAP: usize = 128;
        let invariant: [u16; 1] = [0]; // LOCALE_NAME_INVARIANT
        let source: Vec<u16> = name.encode_utf16().collect();

        let mut stack_dest = [0u16; STACK_CAP];
        let written = unsafe {
            LCMapStringEx(
                PCWSTR::from_raw(invariant.as_ptr()),
                LCMAP_LOWERCASE,
                &source,
                Some(&mut stack_dest),
                None,
                None,
                LPARAM(0),
            )
        };
        if written > 0 {
            return String::from_utf16_lossy(&stack_dest[..written as usize]);
        }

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

    /// Reads all entries in `dir` along with 128-bit `FileId`, timestamps, size,
    /// and attributes in 64 KiB batches using `FileIdExtdDirectoryInfo`.
    pub fn read_directory_entries(dir: &Path) -> std::io::Result<Vec<DirEntryMeta>> {
        let wide = wide_path(dir);
        let handle = unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide.as_ptr()),
                FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_BACKUP_SEMANTICS.0),
                None,
            )
        }
        .map_err(std::io::Error::from)?;
        let handle = OwnedHandle(handle);

        let mut buf = vec![0u8; 64 * 1024];
        let mut out = Vec::new();
        let mut first = true;

        loop {
            let class = if first {
                first = false;
                FileIdExtdDirectoryRestartInfo
            } else {
                FileIdExtdDirectoryInfo
            };

            let res = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    class,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    buf.len() as u32,
                )
            };
            if let Err(err) = res {
                if err.code() == ERROR_NO_MORE_FILES.to_hresult() {
                    break;
                }
                return Err(std::io::Error::from(err));
            }

            let mut offset = 0usize;
            loop {
                let info_ptr = unsafe { buf.as_ptr().add(offset) as *const FILE_ID_EXTD_DIR_INFO };
                let info = unsafe { &*info_ptr };

                let name_units = (info.FileNameLength as usize) / 2;
                let name_ptr = info.FileName.as_ptr();
                let name_slice = unsafe { std::slice::from_raw_parts(name_ptr, name_units) };
                let name = String::from_utf16_lossy(name_slice);

                if name != "." && name != ".." {
                    let is_dir = (info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                    out.push(DirEntryMeta {
                        name,
                        identity: FileIdentity {
                            win_file_id: Some(info.FileId.Identifier),
                            creation_time_100ns: (info.CreationTime != 0)
                                .then_some(info.CreationTime),
                            modified_time_100ns: (info.LastWriteTime != 0)
                                .then_some(info.LastWriteTime),
                            size_bytes: u64::try_from(info.EndOfFile).unwrap_or(0),
                            is_dir,
                            win_attributes: info.FileAttributes,
                        },
                    });
                }

                if info.NextEntryOffset == 0 {
                    break;
                }
                offset += info.NextEntryOffset as usize;
            }
        }

        Ok(out)
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{DirEntryMeta, FileIdentity, Path};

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

    pub fn read_directory_entries(dir: &Path) -> std::io::Result<Vec<DirEntryMeta>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Ok(identity) = read_identity(&entry.path()) {
                out.push(DirEntryMeta { name, identity });
            }
        }
        Ok(out)
    }
}

pub use platform::{fold_name, read_directory_entries, read_identity};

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
