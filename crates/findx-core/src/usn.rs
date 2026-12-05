//! NTFS USN journal reader (`FSCTL_QUERY_USN_JOURNAL`,
//! `FSCTL_ENUM_USN_DATA`, `FSCTL_READ_USN_JOURNAL`).
//!
//! The journal cursor is validated on startup: a changed journal id, or a
//! cursor that fell behind `LowestValidUsn`/`FirstUsn`, forces a full
//! generation-based reconciliation instead of replaying a gap.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournalState {
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
}

impl UsnJournalState {
    /// Returns true when the stored cursor can no longer be trusted and the
    /// volume needs a full reconciliation pass (`reconcile_gen + 1`).
    pub fn needs_reconciliation(&self, stored_journal_id: Option<u64>, stored_last_usn: i64) -> bool {
        match stored_journal_id {
            None => true,
            Some(id) => {
                id != self.journal_id
                    || stored_last_usn < self.lowest_valid_usn
                    || stored_last_usn < self.first_usn
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsnChangeKind {
    Created,
    Deleted,
    RenamedFrom,
    RenamedTo,
    DataChanged,
    MetadataChanged,
    HardLinkChanged,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnRecord {
    pub record_length: usize,
    pub file_reference_number: u64,
    pub parent_file_reference_number: u64,
    pub usn: i64,
    pub timestamp: i64,
    pub reason: u32,
    pub file_attributes: u32,
    pub name: String,
}

impl UsnRecord {
    pub fn change_kind(&self) -> UsnChangeKind {
        use self::reason::*;
        let reason = self.reason;
        if reason & FILE_CREATE != 0 {
            UsnChangeKind::Created
        } else if reason & FILE_DELETE != 0 {
            UsnChangeKind::Deleted
        } else if reason & RENAME_OLD_NAME != 0 {
            UsnChangeKind::RenamedFrom
        } else if reason & RENAME_NEW_NAME != 0 {
            UsnChangeKind::RenamedTo
        } else if reason & HARD_LINK_CHANGE != 0 {
            UsnChangeKind::HardLinkChanged
        } else if reason & (DATA_OVERWRITE | DATA_EXTEND | DATA_TRUNCATION) != 0 {
            UsnChangeKind::DataChanged
        } else if reason & (BASIC_INFO_CHANGE | SECURITY_CHANGE) != 0 {
            UsnChangeKind::MetadataChanged
        } else {
            UsnChangeKind::Other
        }
    }

    pub fn is_dir(&self) -> bool {
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        self.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }
}

pub mod reason {
    pub const DATA_OVERWRITE: u32 = 0x1;
    pub const DATA_EXTEND: u32 = 0x2;
    pub const DATA_TRUNCATION: u32 = 0x4;
    pub const FILE_CREATE: u32 = 0x100;
    pub const FILE_DELETE: u32 = 0x200;
    pub const SECURITY_CHANGE: u32 = 0x800;
    pub const RENAME_OLD_NAME: u32 = 0x1000;
    pub const RENAME_NEW_NAME: u32 = 0x2000;
    pub const BASIC_INFO_CHANGE: u32 = 0x8000;
    pub const HARD_LINK_CHANGE: u32 = 0x1_0000;
}

/// Converts a 64-bit USN `FileReferenceNumber` into the 16-byte
/// `FILE_ID_128` used by `file_objects.win_file_id` (low 8 bytes, zero high).
pub fn win_file_id_from_usn(frn: u64) -> [u8; 16] {
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&frn.to_le_bytes());
    id
}

#[derive(Debug)]
pub struct UsnError(pub String);

impl fmt::Display for UsnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsnError {}

/// Header offsets shared by `USN_RECORD_V2` (winioctl.h). Parsed manually with
/// unaligned reads so a buffer never needs to be cast or copied.
const RECORD_MIN_BYTES: usize = 60;

fn read_u16(buffer: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buffer[offset], buffer[offset + 1]])
}

fn read_u32(buffer: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buffer[offset],
        buffer[offset + 1],
        buffer[offset + 2],
        buffer[offset + 3],
    ])
}

fn read_u64(buffer: &[u8], offset: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&buffer[offset..offset + 8]);
    u64::from_le_bytes(bytes)
}

fn read_i64(buffer: &[u8], offset: usize) -> i64 {
    read_u64(buffer, offset) as i64
}

/// Parses a `FSCTL_ENUM_USN_DATA` / `FSCTL_READ_USN_JOURNAL` output buffer.
/// Returns the leading `NextUsn` (or next file reference number for
/// enumeration) plus every complete record.
pub fn parse_usn_buffer(buffer: &[u8]) -> (u64, Vec<UsnRecord>) {
    let mut records = Vec::new();
    if buffer.len() < 8 {
        return (0, records);
    }
    let header = read_u64(buffer, 0);
    let mut offset = 8usize;

    while offset + RECORD_MIN_BYTES <= buffer.len() {
        let record_length = read_u32(buffer, offset) as usize;
        if record_length < RECORD_MIN_BYTES || offset + record_length > buffer.len() {
            break;
        }

        let name_length = read_u16(buffer, offset + 56) as usize;
        let name_offset = read_u16(buffer, offset + 58) as usize;
        let name = if name_offset + name_length <= record_length && name_length % 2 == 0 {
            let start = offset + name_offset;
            let units: Vec<u16> = buffer[start..start + name_length]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        } else {
            String::new()
        };

        records.push(UsnRecord {
            record_length,
            file_reference_number: read_u64(buffer, offset + 8),
            parent_file_reference_number: read_u64(buffer, offset + 16),
            usn: read_i64(buffer, offset + 24),
            timestamp: read_i64(buffer, offset + 32),
            reason: read_u32(buffer, offset + 40),
            file_attributes: read_u32(buffer, offset + 52),
            name,
        });

        offset += record_length;
    }

    (header, records)
}

#[cfg(windows)]
mod platform {
    use super::{parse_usn_buffer, UsnError, UsnJournalState, UsnRecord};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{
        MFT_ENUM_DATA_V0, READ_USN_JOURNAL_DATA_V0, FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL,
        FSCTL_READ_USN_JOURNAL,
    };

    const OUTPUT_BYTES: usize = 256 * 1024;
    const JOURNAL_STATE_BYTES: usize = 56;

    struct VolumeHandle(HANDLE);

    impl Drop for VolumeHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub struct UsnVolume {
        handle: VolumeHandle,
    }

    impl UsnVolume {
        /// Opens `\\.\<volume>` (e.g. `C:`). Requires read access to the raw
        /// volume, which normally means an elevated process.
        pub fn open(volume: &str) -> Result<Self, UsnError> {
            let device = format!(r"\\.\{volume}");
            let wide: Vec<u16> = std::ffi::OsStr::new(&device)
                .encode_wide()
                .chain(Some(0))
                .collect();
            let handle = unsafe {
                CreateFileW(
                    PCWSTR::from_raw(wide.as_ptr()),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }
            .map_err(|e| UsnError(format!("open {device}: {e}")))?;
            Ok(Self {
                handle: VolumeHandle(handle),
            })
        }

        fn ioctl(
            &self,
            code: u32,
            input: Option<&[u8]>,
            output: &mut [u8],
        ) -> Result<usize, UsnError> {
            let mut returned = 0u32;
            unsafe {
                DeviceIoControl(
                    self.handle.0,
                    code,
                    input.map(|bytes| bytes.as_ptr() as *const c_void),
                    input.map_or(0, |bytes| bytes.len() as u32),
                    Some(output.as_mut_ptr() as *mut c_void),
                    output.len() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| UsnError(format!("DeviceIoControl {code:#x}: {e}")))?;
            Ok(returned as usize)
        }

        pub fn query_journal(&self) -> Result<UsnJournalState, UsnError> {
            let mut buffer = vec![0u8; JOURNAL_STATE_BYTES];
            let returned = self.ioctl(FSCTL_QUERY_USN_JOURNAL, None, &mut buffer)?;
            if returned < JOURNAL_STATE_BYTES {
                return Err(UsnError(format!(
                    "USN journal data truncated ({returned} bytes)"
                )));
            }
            Ok(UsnJournalState {
                journal_id: super::read_u64(&buffer, 0),
                first_usn: super::read_i64(&buffer, 8),
                next_usn: super::read_i64(&buffer, 16),
                lowest_valid_usn: super::read_i64(&buffer, 24),
            })
        }

        /// Enumerates every live MFT record in the journal range. Used for the
        /// initial volume scan on NTFS.
        pub fn enumerate_entries(
            &self,
            journal: &UsnJournalState,
            mut visit: impl FnMut(UsnRecord),
        ) -> Result<(), UsnError> {
            let mut start_frn = 0u64;
            let mut buffer = vec![0u8; OUTPUT_BYTES];

            loop {
                let input = MFT_ENUM_DATA_V0 {
                    StartFileReferenceNumber: start_frn,
                    LowUsn: 0,
                    HighUsn: journal.next_usn,
                };
                let input_bytes = unsafe {
                    std::slice::from_raw_parts(
                        &input as *const _ as *const u8,
                        std::mem::size_of::<MFT_ENUM_DATA_V0>(),
                    )
                };
                let returned = self.ioctl(FSCTL_ENUM_USN_DATA, Some(input_bytes), &mut buffer)?;
                if returned <= 8 {
                    return Ok(());
                }

                let (next, records) = parse_usn_buffer(&buffer[..returned]);
                for record in records {
                    visit(record);
                }
                if next == start_frn {
                    return Ok(());
                }
                start_frn = next;
            }
        }

        /// Reads journal changes starting at `start_usn`, capped at
        /// `max_records`. Returns `(next_usn, records)`.
        pub fn read_changes(
            &self,
            journal: &UsnJournalState,
            start_usn: i64,
            max_records: usize,
        ) -> Result<(i64, Vec<UsnRecord>), UsnError> {
            let input = READ_USN_JOURNAL_DATA_V0 {
                StartUsn: start_usn,
                ReasonMask: u32::MAX,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0,
                UsnJournalID: journal.journal_id,
            };
            let input_bytes = unsafe {
                std::slice::from_raw_parts(
                    &input as *const _ as *const u8,
                    std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>(),
                )
            };

            let mut buffer = vec![0u8; OUTPUT_BYTES];
            // BytesToWaitFor = 0 returns immediately; an empty journal is not an error.
            let returned = self.ioctl(FSCTL_READ_USN_JOURNAL, Some(input_bytes), &mut buffer)?;

            if returned <= 8 {
                return Ok((start_usn, Vec::new()));
            }
            let (next, mut records) = parse_usn_buffer(&buffer[..returned]);
            records.truncate(max_records);
            let next_usn = records.last().map_or(next as i64, |record| record.usn);
            Ok((next_usn, records))
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{UsnError, UsnJournalState, UsnRecord};

    pub struct UsnVolume;

    impl UsnVolume {
        pub fn open(volume: &str) -> Result<Self, UsnError> {
            Err(UsnError(format!(
                "USN journal is only available on Windows (requested {volume})"
            )))
        }

        pub fn query_journal(&self) -> Result<UsnJournalState, UsnError> {
            Err(UsnError("USN journal is only available on Windows".into()))
        }

        pub fn enumerate_entries(
            &self,
            _journal: &UsnJournalState,
            _visit: impl FnMut(UsnRecord),
        ) -> Result<(), UsnError> {
            Err(UsnError("USN journal is only available on Windows".into()))
        }

        pub fn read_changes(
            &self,
            _journal: &UsnJournalState,
            start_usn: i64,
            _max_records: usize,
        ) -> Result<(i64, Vec<UsnRecord>), UsnError> {
            let _ = start_usn;
            Err(UsnError("USN journal is only available on Windows".into()))
        }
    }
}

pub use platform::UsnVolume;

/// Encourages the compiler to keep the reason constants referenced from
/// non-Windows builds too.
pub fn all_reason_flags() -> u32 {
    reason::DATA_OVERWRITE
        | reason::DATA_EXTEND
        | reason::DATA_TRUNCATION
        | reason::FILE_CREATE
        | reason::FILE_DELETE
        | reason::SECURITY_CHANGE
        | reason::RENAME_OLD_NAME
        | reason::RENAME_NEW_NAME
        | reason::BASIC_INFO_CHANGE
        | reason::HARD_LINK_CHANGE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_record(buffer: &mut Vec<u8>, name: &str, reason: u32, usn: i64) -> usize {
        let start = buffer.len();
        let name: Vec<u16> = name.encode_utf16().collect();
        let record_length = 60 + name.len() * 2;
        buffer.extend_from_slice(&(record_length as u32).to_le_bytes());
        buffer.extend_from_slice(&2u16.to_le_bytes()); // major
        buffer.extend_from_slice(&0u16.to_le_bytes()); // minor
        buffer.extend_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
        buffer.extend_from_slice(&0x0f0e_0d0c_0b0a_0908u64.to_le_bytes());
        buffer.extend_from_slice(&usn.to_le_bytes());
        buffer.extend_from_slice(&0i64.to_le_bytes());
        buffer.extend_from_slice(&reason.to_le_bytes());
        buffer.extend_from_slice(&0u32.to_le_bytes());
        buffer.extend_from_slice(&0u32.to_le_bytes());
        buffer.extend_from_slice(&0x10u32.to_le_bytes()); // directory attribute
        buffer.extend_from_slice(&((name.len() * 2) as u16).to_le_bytes());
        buffer.extend_from_slice(&60u16.to_le_bytes());
        for unit in &name {
            buffer.extend_from_slice(&unit.to_le_bytes());
        }
        record_length
    }

    #[test]
    fn parses_usn_records_including_rename_reasons() {
        let mut buffer = 4242u64.to_le_bytes().to_vec();
        push_record(&mut buffer, "old-name.txt", reason::RENAME_OLD_NAME, 100);
        push_record(&mut buffer, "new-name.txt", reason::RENAME_NEW_NAME, 104);

        let (next, records) = parse_usn_buffer(&buffer);
        assert_eq!(next, 4242);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].name, "old-name.txt");
        assert_eq!(records[0].change_kind(), UsnChangeKind::RenamedFrom);
        assert_eq!(records[1].change_kind(), UsnChangeKind::RenamedTo);
        assert!(records[0].is_dir());
        assert_eq!(records[1].usn, 104);
    }

    #[test]
    fn truncates_partial_and_invalid_records() {
        let mut buffer = 0u64.to_le_bytes().to_vec();
        push_record(&mut buffer, "complete.txt", reason::FILE_CREATE, 1);
        let (_, records) = parse_usn_buffer(&buffer);
        assert_eq!(records.len(), 1);

        // Corrupt the length so the record can never be complete.
        let mut corrupt = 0u64.to_le_bytes().to_vec();
        corrupt.extend_from_slice(&9999u32.to_le_bytes());
        corrupt.resize(80, 0);
        let (_, records) = parse_usn_buffer(&corrupt);
        assert!(records.is_empty());
    }

    #[test]
    fn cursor_validation_forces_reconciliation_on_gaps() {
        let state = UsnJournalState {
            journal_id: 7,
            first_usn: 100,
            next_usn: 900,
            lowest_valid_usn: 100,
        };
        assert!(state.needs_reconciliation(None, 0));
        assert!(state.needs_reconciliation(Some(6), 500));
        assert!(state.needs_reconciliation(Some(7), 99));
        assert!(!state.needs_reconciliation(Some(7), 100));
        assert!(!state.needs_reconciliation(Some(7), 850));
    }

    #[test]
    fn classifies_reason_flags() {
        let record = |reason: u32| UsnRecord {
            record_length: super::RECORD_MIN_BYTES,
            file_reference_number: 1,
            parent_file_reference_number: 2,
            usn: 1,
            timestamp: 0,
            reason,
            file_attributes: 0,
            name: "x".into(),
        };
        assert_eq!(record(reason::FILE_CREATE).change_kind(), UsnChangeKind::Created);
        assert_eq!(record(reason::FILE_DELETE).change_kind(), UsnChangeKind::Deleted);
        assert_eq!(record(reason::DATA_EXTEND).change_kind(), UsnChangeKind::DataChanged);
        assert_eq!(
            record(reason::HARD_LINK_CHANGE).change_kind(),
            UsnChangeKind::HardLinkChanged
        );
        assert!(all_reason_flags() & reason::RENAME_NEW_NAME != 0);
    }

    #[test]
    fn converts_usn_reference_number_to_file_id_128() {
        let id = win_file_id_from_usn(0x1122_3344_5566_7788);
        assert_eq!(&id[..8], &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
        assert_eq!(&id[8..], &[0u8; 8]);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires an elevated process to open the raw volume"]
    fn live_journal_query() {
        let volume = UsnVolume::open("C:").unwrap();
        let state = volume.query_journal().unwrap();
        assert!(state.next_usn > 0);
        assert!(state.next_usn >= state.first_usn);
    }
}
