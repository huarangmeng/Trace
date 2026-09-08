//! The destructive operation is explicit; trash failures never turn into deletion.
use std::{io, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    Trash,
    Permanent,
}
impl DeleteMode {
    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::Trash),
            1 => Some(Self::Permanent),
            _ => None,
        }
    }
}

pub(super) fn remove(path: &Path, mode: DeleteMode) -> io::Result<()> {
    match mode {
        DeleteMode::Trash => trash(path),
        DeleteMode::Permanent => {
            let meta = std::fs::symlink_metadata(path)?;
            if meta.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn trash(path: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    extern "C" {
        fn trace_move_to_trash(
            path: *const std::ffi::c_char,
            dest: *mut *mut std::ffi::c_char,
        ) -> i32;
    }
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    if unsafe { trace_move_to_trash(path.as_ptr(), std::ptr::null_mut()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::other("无法移到废纸篓；未改为直接删除"))
    }
}
#[cfg(not(target_os = "macos"))]
fn trash(_: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    // Runs only by explicit opt-in: creates one uniquely named fixture and removes
    // only the destination returned by Foundation. Never enumerates the trash.
    #[test]
    #[ignore]
    fn native_trash_preserves_fixture_contents() {
        use std::{
            ffi::{CStr, CString},
            os::unix::ffi::OsStrExt,
        };
        extern "C" {
            fn trace_move_to_trash(
                path: *const std::ffi::c_char,
                dest: *mut *mut std::ffi::c_char,
            ) -> i32;
        }
        let fixture = std::env::temp_dir().join(format!(
            "trace-trash-fixture-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&fixture).unwrap();
        std::fs::write(fixture.join("proof"), b"trace test only").unwrap();
        let input = CString::new(fixture.as_os_str().as_bytes()).unwrap();
        let mut output = std::ptr::null_mut();
        let result = unsafe { trace_move_to_trash(input.as_ptr(), &mut output) };
        if result != 0 {
            std::fs::remove_dir_all(&fixture).unwrap();
        }
        assert_eq!(result, 0);
        assert!(!output.is_null());
        let dest = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(
            unsafe { CStr::from_ptr(output) }.to_bytes(),
        ));
        unsafe {
            unsafe extern "C" { fn free(p: *mut std::ffi::c_void); }
            free(output.cast());
        }
        assert!(!fixture.exists());
        assert_eq!(
            std::fs::read(dest.join("proof")).unwrap(),
            b"trace test only"
        );
        std::fs::remove_dir_all(dest).unwrap();
    }
}
