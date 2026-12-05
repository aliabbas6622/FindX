//! `ReadDirectoryChangesW` watcher for non-USN volumes (ReFS / exFAT / SMB).
//!
//! The watcher is an overlapped-I/O worker thread with a manual-reset stop
//! event, so shutdown never leaks a blocked thread. Rename notifications are
//! paired (OLD_NAME followed by NEW_NAME) into a single event carrying the
//! previous path.

use crossbeam_channel::{bounded, Receiver};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEventKind {
    Created,
    Removed,
    Modified,
    Renamed { from: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchEvent {
    pub path: PathBuf,
    pub kind: WatchEventKind,
}

impl WatchEvent {
    pub fn is_dir(&self) -> bool {
        self.path.is_dir()
    }
}

#[cfg(windows)]
mod platform {
    use super::{bounded, Path, PathBuf, Receiver, WatchEvent, WatchEventKind};
    use crossbeam_channel::Sender;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::thread::JoinHandle;
    use std::time::Duration;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOL, CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
        FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
        FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects,
    };

    const BUFFER_BYTES: usize = 64 * 1024;
    const IO_PENDING_HRESULT: u32 = 0x8007_03E5;
    const WAIT_STOP: u32 = 0;
    const WAIT_IO: u32 = 1;

    struct SendHandle(HANDLE);
    // Kernel event/directory handles are safe to use from any thread.
    unsafe impl Send for SendHandle {}
    unsafe impl Sync for SendHandle {}

    struct OwnedHandle(HANDLE);
    // The handle is used only by the owning watcher thread or synchronously.
    unsafe impl Send for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub struct DirectoryWatcher {
        events: Receiver<WatchEvent>,
        stop_event: OwnedHandle,
        join: Option<JoinHandle<()>>,
    }

    struct StopSignal(SendHandle);
    unsafe impl Send for StopSignal {}

    impl DirectoryWatcher {
        pub fn start(root: &Path) -> std::io::Result<Self> {
            let wide: Vec<u16> = root
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect();

            let directory = unsafe {
                CreateFileW(
                    PCWSTR::from_raw(wide.as_ptr()),
                    FILE_LIST_DIRECTORY.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(
                        FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OVERLAPPED.0,
                    ),
                    None,
                )
            }
            .map_err(std::io::Error::from)?;

            let stop_event = unsafe {
                CreateEventW(None, BOOL(1), BOOL(0), PCWSTR::null())
            }
            .map_err(std::io::Error::from)?;
            let io_event =
                unsafe { CreateEventW(None, BOOL(1), BOOL(0), PCWSTR::null()) }
                    .map_err(std::io::Error::from)?;

            let (tx, events) = bounded::<WatchEvent>(1024);
            let (ready_tx, ready_rx) = bounded::<Result<(), String>>(1);
            let root = root.to_path_buf();
            let stop_for_wait = StopSignal(SendHandle(stop_event));
            let directory = OwnedHandle(directory);
            let io_event = OwnedHandle(io_event);

            let join = std::thread::Builder::new()
                .name("findx-rdcw".into())
                .spawn(move || {
                    run_loop(directory, io_event, stop_for_wait, root, tx, ready_tx);
                })
                .map_err(std::io::Error::from)?;

            match ready_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => Ok(Self {
                    events,
                    stop_event: OwnedHandle(stop_event),
                    join: Some(join),
                }),
                Ok(Err(message)) => {
                    unsafe {
                        let _ = SetEvent(stop_event);
                    }
                    let _ = join.join();
                    Err(std::io::Error::other(message))
                }
                Err(_) => {
                    unsafe {
                        let _ = SetEvent(stop_event);
                    }
                    let _ = join.join();
                    Err(std::io::Error::other(
                        "ReadDirectoryChangesW watcher failed to start",
                    ))
                }
            }
        }

        pub fn events(&self) -> &Receiver<WatchEvent> {
            &self.events
        }

        pub fn stop(&mut self) {
            if let Some(join) = self.join.take() {
                unsafe {
                    let _ = SetEvent(self.stop_event.0);
                }
                let _ = join.join();
            }
        }
    }

    impl Drop for DirectoryWatcher {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn run_loop(
        directory: OwnedHandle,
        io_event: OwnedHandle,
        stop: StopSignal,
        root: PathBuf,
        tx: Sender<WatchEvent>,
        ready: Sender<Result<(), String>>,
    ) {
        let mut buffer = vec![0u8; BUFFER_BYTES];
        let mut overlapped = OVERLAPPED {
            hEvent: io_event.0,
            ..Default::default()
        };
        let mut pending_rename: Option<PathBuf> = None;

        // Arm the first asynchronous read before blocking on the event.
        if let Err(message) = issue_read(directory.0, &mut buffer, &mut overlapped) {
            let _ = ready.send(Err(message));
            return;
        }
        let _ = ready.send(Ok(()));

        loop {
            let wait = unsafe {
                WaitForMultipleObjects(
                    &[stop.0 .0, io_event.0],
                    BOOL(0),
                    u32::MAX, // INFINITE
                )
            };

            match wait.0 {
                WAIT_STOP => {
                    unsafe {
                        let _ = CancelIoEx(directory.0, Some(&overlapped));
                        let mut bytes = 0u32;
                        let _ = GetOverlappedResult(directory.0, &overlapped, &mut bytes, BOOL(1));
                    }
                    return;
                }
                WAIT_IO => {}
                _ => return,
            }

            let mut bytes = 0u32;
            if unsafe {
                GetOverlappedResult(directory.0, &overlapped, &mut bytes, BOOL(0))
            }
            .is_err()
            {
                return;
            }
            unsafe {
                let _ = ResetEvent(io_event.0);
            }

            if bytes > 0
                && parse_records(&buffer[..bytes as usize], &root, &tx, &mut pending_rename)
                    .is_err()
            {
                return; // receiver dropped
            }

            if issue_read(directory.0, &mut buffer, &mut overlapped).is_err() {
                return;
            }
        }
    }

    fn issue_read(
        directory: HANDLE,
        buffer: &mut [u8],
        overlapped: &mut OVERLAPPED,
    ) -> Result<(), String> {
        let issued = unsafe {
            ReadDirectoryChangesW(
                directory,
                buffer.as_mut_ptr() as *mut c_void,
                buffer.len() as u32,
                BOOL(1),
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
                None,
                Some(overlapped),
                None,
            )
        };

        match issued {
            Ok(()) => Ok(()),
            Err(err) if err.code().0 as u32 == IO_PENDING_HRESULT => Ok(()),
            Err(err) => Err(format!(
                "ReadDirectoryChangesW failed: {err:?} (hresult {:#010x})",
                err.code().0 as u32
            )),
        }
    }

    fn parse_records(
        buffer: &[u8],
        root: &Path,
        tx: &Sender<WatchEvent>,
        pending_rename: &mut Option<PathBuf>,
    ) -> Result<(), ()> {
        let mut offset = 0usize;
        while offset + 12 <= buffer.len() {
            let base = unsafe { buffer.as_ptr().add(offset) };
            let next = unsafe { base.cast::<u32>().read_unaligned() };
            let action = unsafe { base.add(4).cast::<u32>().read_unaligned() };
            let name_bytes = unsafe { base.add(8).cast::<u32>().read_unaligned() } as usize;
            let name_start = offset + 12;
            let name_end = name_start + name_bytes;
            if name_end > buffer.len() || name_bytes % 2 != 0 {
                break;
            }

            let units: Vec<u16> = buffer[name_start..name_end]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let name = String::from_utf16_lossy(&units);
            let path = root.join(&name);

            if action == FILE_ACTION_RENAMED_OLD_NAME.0 {
                *pending_rename = Some(path);
            } else {
                let event = if action == FILE_ACTION_RENAMED_NEW_NAME.0 {
                    let from = pending_rename.take().unwrap_or_else(|| path.clone());
                    Some(WatchEvent {
                        path,
                        kind: WatchEventKind::Renamed { from },
                    })
                } else if action == FILE_ACTION_ADDED.0 {
                    Some(WatchEvent {
                        path,
                        kind: WatchEventKind::Created,
                    })
                } else if action == FILE_ACTION_REMOVED.0 {
                    Some(WatchEvent {
                        path,
                        kind: WatchEventKind::Removed,
                    })
                } else if action == FILE_ACTION_MODIFIED.0 {
                    Some(WatchEvent {
                        path,
                        kind: WatchEventKind::Modified,
                    })
                } else {
                    None
                };

                if let Some(event) = event {
                    tx.send(event).map_err(|_| ())?;
                }
            }

            if next == 0 {
                break;
            }
            offset += next as usize;
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{Path, Receiver, WatchEvent};

    pub struct DirectoryWatcher {
        events: Receiver<WatchEvent>,
    }

    impl DirectoryWatcher {
        pub fn start(_root: &Path) -> std::io::Result<Self> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "ReadDirectoryChangesW is only available on Windows",
            ))
        }

        pub fn events(&self) -> &Receiver<WatchEvent> {
            &self.events
        }

        pub fn stop(&mut self) {}
    }
}

pub use platform::DirectoryWatcher;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    fn recv_matching(
        rx: &Receiver<WatchEvent>,
        predicate: impl Fn(&WatchEvent) -> bool,
    ) -> WatchEvent {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for watcher event");
            if let Ok(event) = rx.recv_timeout(remaining.min(Duration::from_millis(500))) {
                if predicate(&event) {
                    return event;
                }
            }
        }
    }

    #[test]
    fn reports_creation_rename_and_removal() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = DirectoryWatcher::start(dir.path()).unwrap();
        let rx = watcher.events().clone();

        let first = dir.path().join("first.txt");
        fs::write(&first, b"hello").unwrap();
        recv_matching(&rx, |event| {
            event.kind == WatchEventKind::Created && event.path.ends_with("first.txt")
        });

        let second = dir.path().join("second.txt");
        fs::rename(&first, &second).unwrap();
        recv_matching(&rx, |event| {
            matches!(
                &event.kind,
                WatchEventKind::Renamed { from } if from.ends_with("first.txt")
            ) && event.path.ends_with("second.txt")
        });

        fs::remove_file(&second).unwrap();
        recv_matching(&rx, |event| {
            event.kind == WatchEventKind::Removed && event.path.ends_with("second.txt")
        });

        watcher.stop();
    }
}
