//! Read a stable snapshot of known-pipelines.bin during a single scan.
//! Design inspired by KelboLive's larpcity/larp#1945.
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY,
    UnmapViewOfFile,
};

struct View(MEMORY_MAPPED_VIEW_ADDRESS);

impl Drop for View {
    fn drop(&mut self) {
        unsafe { UnmapViewOfFile(self.0) };
    }
}

pub(super) fn scan<T>(path: &Path, scan: impl FnOnce(&[u8]) -> T) -> Option<T> {
    // FILE_SHARE_READ only. An existing writer forces the copy fallback.
    // Keep this handle alive until the slice and the view are gone.
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .ok()?;
    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    if len == 0 || len > isize::MAX as usize {
        return None;
    }
    unsafe {
        let handle = CreateFileMappingW(
            file.as_raw_handle(),
            std::ptr::null(),
            PAGE_READONLY,
            0,
            0,
            std::ptr::null(),
        );
        if handle.is_null() {
            return None;
        }
        let section = OwnedHandle::from_raw_handle(handle);
        let view = MapViewOfFile(section.as_raw_handle(), FILE_MAP_READ, 0, 0, len);
        if view.Value.is_null() {
            return None;
        }
        let view = View(view);
        Some(scan(std::slice::from_raw_parts(view.0.Value.cast(), len)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn writer_exclusion_ends_with_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records");
        fs::write(&path, [1, 0, 0, 0, 42, 3, 0]).unwrap();
        let whole = scan(&path, |bytes| {
            assert!(OpenOptions::new().write(true).open(&path).is_err());
            super::super::visit_pipelines(bytes, |n, record| {
                assert_eq!((n, record), (0, &[42][..]));
            })
        });
        assert_eq!(whole, Some(5));
        let writer = OpenOptions::new().write(true).open(&path).unwrap();
        writer.set_len(5).unwrap();
        assert!(scan(&path, |_| ()).is_none());
    }
}
