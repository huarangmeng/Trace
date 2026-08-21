//! 卷容量：读取某路径所在文件系统的总量 / 可用量（原生 `statvfs`）。
//!
//! 遵循 AGENTS.md §5：系统数据走原生 API，不解析 `df` 文本。
//! 所有 unsafe 与 C FFI 隔离在本文件，上层只调安全函数 `volume_usage`。
//! 不引入 libc 依赖，直接声明所需的极小 FFI 面（契合 core 轻量）。

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_ulong};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

// POSIX `struct statvfs`（见 <sys/statvfs.h>）。macOS LP64 下 `unsigned long`
// 为 64 位；`fsblkcnt_t`/`fsfilcnt_t` 为 32 位无符号。字段布局必须与内核一致。
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)]
struct Statvfs {
    f_bsize: c_ulong,
    f_frsize: c_ulong,
    f_blocks: u32,
    f_bfree: u32,
    f_bavail: u32,
    f_files: u32,
    f_ffree: u32,
    f_favail: u32,
    f_fsid: c_ulong,
    f_flag: c_ulong,
    f_namemax: c_ulong,
}

extern "C" {
    fn statvfs(path: *const c_char, buf: *mut Statvfs) -> c_int;
}

/// 卷容量（字节）。读取失败时字段为 0。
#[derive(Debug, Clone, Copy, Default)]
pub struct VolumeUsage {
    /// 文件系统总容量。
    pub total: u64,
    /// 非特权用户可用容量（对齐用户直觉的「可用空间」）。
    pub free: u64,
}

impl VolumeUsage {
    /// 已用 ≈ total - free。
    pub fn used(&self) -> u64 {
        self.total.saturating_sub(self.free)
    }
}

/// 读取 `path` 所在文件系统的容量。`path` 不可含内嵌 NUL。
pub fn volume_usage(path: &Path) -> VolumeUsage {
    let c = match CString::new(path.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => return VolumeUsage::default(),
    };
    let mut s = Statvfs::default();
    // SAFETY: c 为合法 NUL 结尾 C 字符串；s 为合法可写缓冲。
    let rc = unsafe { statvfs(c.as_ptr(), &mut s) };
    if rc != 0 {
        return VolumeUsage::default();
    }
    // frsize 为 0 时回退到 bsize；块数为 32 位计数，先转 u64 再乘避免溢出。
    let frag = if s.f_frsize != 0 {
        s.f_frsize as u64
    } else {
        s.f_bsize as u64
    };
    VolumeUsage {
        total: frag * s.f_blocks as u64,
        free: frag * s.f_bavail as u64,
    }
}
