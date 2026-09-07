//! Streaming directory metadata. macOS batches metadata in a fixed 64 KiB buffer;
//! unsupported filesystems fall back before emitting any entries (never double count).
use std::os::unix::fs::MetadataExt;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub(super) struct Entry {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_file: bool,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
}
impl Entry {
    fn stat(path: PathBuf) -> io::Result<Self> {
        let m = fs::symlink_metadata(&path)?;
        Ok(Self {
            path,
            is_dir: m.is_dir(),
            is_file: m.is_file(),
            size: m.blocks() * 512,
            dev: m.dev(),
            ino: m.ino(),
            nlink: m.nlink(),
        })
    }
}

pub(super) enum Reader {
    Standard(fs::ReadDir),
    #[cfg(target_os = "macos")]
    Bulk(bulk::Reader),
}
impl Reader {
    pub fn open(path: &Path, use_bulk: bool) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        if use_bulk {
            if let Ok(reader) = bulk::Reader::open(path) {
                return Ok(Self::Bulk(reader));
            }
        }
        let _ = use_bulk;
        fs::read_dir(path).map(Self::Standard)
    }
}
impl Iterator for Reader {
    type Item = io::Result<Entry>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Standard(rd) => rd.next().map(|d| d.and_then(|d| Entry::stat(d.path()))),
            #[cfg(target_os = "macos")]
            Self::Bulk(rd) => rd.next(),
        }
    }
}

#[cfg(target_os = "macos")]
mod bulk {
    use super::*;
    use std::{
        ffi::OsStr,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    // sys/attr.h: returned attributes precede the other fields, then ATTR_CMN_ERROR.
    const COMMON: u32 = 0x80000000 | 0x20000000 | 1 | 2 | 8 | 0x02000000;
    #[repr(C)]
    struct AttrList {
        count: u16,
        reserved: u16,
        common: u32,
        volume: u32,
        dir: u32,
        file: u32,
        fork: u32,
    }
    extern "C" {
        fn getattrlistbulk(
            fd: i32,
            attrs: *mut AttrList,
            buffer: *mut u8,
            size: usize,
            options: u64,
        ) -> i32;
    }
    pub(in crate::disk) struct Reader {
        dir: fs::File,
        path: PathBuf,
        buffer: Box<[u64; 8192]>,
        offset: usize,
        remaining: i32,
        done: bool,
    }
    fn invalid() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, "invalid bulk metadata record")
    }
    fn u32_at(b: &[u8], i: usize) -> io::Result<u32> {
        Ok(u32::from_ne_bytes(
            b.get(i..i + 4).ok_or_else(invalid)?.try_into().unwrap(),
        ))
    }
    fn u64_at(b: &[u8], i: usize) -> io::Result<u64> {
        Ok(u64::from_ne_bytes(
            b.get(i..i + 8).ok_or_else(invalid)?.try_into().unwrap(),
        ))
    }
    impl Reader {
        pub fn open(path: &Path) -> io::Result<Self> {
            let mut r = Self {
                dir: fs::File::open(path)?,
                path: path.into(),
                buffer: Box::new([0; 8192]),
                offset: 0,
                remaining: 0,
                done: false,
            };
            r.fill()?; // fallback is safe only before the first record has been emitted
            Ok(r)
        }
        fn fill(&mut self) -> io::Result<()> {
            let mut attrs = AttrList {
                count: 5,
                reserved: 0,
                common: COMMON,
                volume: 0,
                dir: 4,
                file: 1 | 4,
                fork: 0,
            };
            // FSOPT_PACK_INVAL_ATTRS: common fields have fixed layout. Directory
            // fields are emitted only for directories, file fields only for files.
            let n = unsafe {
                getattrlistbulk(
                    self.dir.as_raw_fd(),
                    &mut attrs,
                    self.buffer.as_mut_ptr().cast(),
                    65536,
                    8,
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            self.offset = 0;
            self.remaining = n;
            self.done = n == 0;
            Ok(())
        }
        fn parse(&mut self) -> io::Result<Entry> {
            let buffer =
                unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), 65536) };
            let len = u32_at(buffer, self.offset)? as usize;
            let end = self.offset.checked_add(len).ok_or_else(invalid)?;
            if len < 4 {
                return Err(invalid());
            }
            let b = buffer.get(self.offset..end).ok_or_else(invalid)?;
            self.offset = end;
            let common = u32_at(b, 4)?;
            let dirs = u32_at(b, 12)?;
            let files = u32_at(b, 16)?;
            let error = u32_at(b, 24)?;
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            if common & 1 == 0 {
                return Err(invalid());
            }
            let relative = u32_at(b, 28)? as i32;
            let start = 28i64 + relative as i64;
            let len = u32_at(b, 32)? as usize;
            if start < 0 || len == 0 {
                return Err(invalid());
            }
            let name = b
                .get(start as usize..(start as usize).checked_add(len).ok_or_else(invalid)?)
                .ok_or_else(invalid)?;
            if name.last() != Some(&0)
                || name[..len - 1].contains(&0)
                || name[..len - 1].contains(&b'/')
            {
                return Err(invalid());
            }
            let name = &name[..len - 1];
            if name.is_empty() || name == b"." || name == b".." {
                return Err(invalid());
            }
            let path = self.path.join(OsStr::from_bytes(name));
            let kind = u32_at(b, 40)?;
            // Mountpoint bulk metadata describes the underlying directory. stat the
            // mountpoint to preserve the walker's actual device boundary semantics.
            if common & (2 | 8 | 0x02000000) != (2 | 8 | 0x02000000)
                || (kind == 2 && (dirs & 4 == 0 || u32_at(b, 52)? & 1 != 0))
                || (kind == 1 && files & 5 != 5)
            {
                return Entry::stat(path);
            }
            Ok(Entry {
                path,
                is_dir: kind == 2,
                is_file: kind == 1,
                dev: u32_at(b, 36)? as u64,
                ino: u64_at(b, 44)?,
                nlink: if kind == 1 { u32_at(b, 52)? as u64 } else { 1 },
                size: if kind == 1 { u64_at(b, 56)? } else { 0 },
            })
        }
    }
    impl Iterator for Reader {
        type Item = io::Result<Entry>;
        fn next(&mut self) -> Option<Self::Item> {
            if self.done {
                return None;
            }
            if self.remaining == 0 {
                if let Err(e) = self.fill() {
                    self.done = true;
                    return Some(Err(e));
                }
                if self.done {
                    return None;
                }
            }
            self.remaining -= 1;
            Some(self.parse())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_os = "macos"))]
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;
    #[test]
    fn bulk_matches_stat_across_batches_and_special_entries() {
        let root = std::env::temp_dir().join(format!(
            "trace-bulk-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("directory")).unwrap();
        for i in 0..1600 {
            fs::write(root.join(format!("file-{i}")), vec![1; 13]).unwrap();
        }
        #[cfg(not(target_os = "macos"))]
        fs::write(
            root.join(std::ffi::OsString::from_vec(vec![b'x', 0xff])),
            [1],
        )
        .unwrap();
        fs::write(root.join("中文 文件"), [1]).unwrap();
        fs::hard_link(root.join("file-0"), root.join("hardlink")).unwrap();
        symlink(&root, root.join("symlink")).unwrap();
        fs::File::create(root.join("sparse"))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let reader = Reader::open(&root, true).unwrap();
        #[cfg(target_os = "macos")]
        assert!(
            matches!(&reader, Reader::Bulk(_)),
            "test must exercise native bulk API"
        );
        let collect = |r: Reader| {
            let mut out = r
                .map(|e| {
                    let e = e.unwrap();
                    (e.path, e.is_dir, e.is_file, e.size, e.dev, e.ino, e.nlink)
                })
                .collect::<Vec<_>>();
            // Ignored entries' file-only fields are not requested by getattrlistbulk.
            for e in &mut out {
                if !e.2 {
                    e.3 = 0;
                    e.6 = 1;
                }
            }
            out.sort();
            out
        };
        assert_eq!(
            collect(reader),
            collect(Reader::open(&root, false).unwrap())
        );
        fs::remove_dir_all(root).unwrap();
    }
}
