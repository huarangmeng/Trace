//! 进程相关的底层系统绑定（libproc / sysctl）。
//!
//! 所有 unsafe 与 C FFI 隔离在本文件。上层 `process` 只调这里的安全函数。
//! 遵循 AGENTS.md §5：走 libproc 原生接口，不解析 ps/top 文本。

use std::mem;

// libproc 常量（见 <libproc.h>, <sys/proc_info.h>）。
const PROC_ALL_PIDS: u32 = 1;
const PROC_PIDTBSDINFO: i32 = 3;
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
const MAXCOMLEN: usize = 16;

// proc_pid_rusage 的 flavor（见 <sys/resource.h>）：取到含 ri_phys_footprint 的版本。
const RUSAGE_FLAVOR: i32 = 2;

// 进程资源用量（见 <sys/resource.h> rusage_info_v2）：我们只关心 ri_phys_footprint
// ——进程实际占用的物理内存足迹（含被压缩的内存），与活动监视器「内存」列一致，
// 比 RSS 更真实地反映进程造成的内存压力。字段顺序必须与头文件严格一致，取到
// ri_phys_footprint 即可（后续字段本结构未列全，因 proc_pid_rusage 按 flavor
// 决定写入长度，只要缓冲区够大）。
#[repr(C)]
#[derive(Default, Clone, Copy)]
#[allow(dead_code)]
struct RUsageInfo {
    ri_uuid: [u8; 16],
    ri_user_time: u64,
    ri_system_time: u64,
    ri_pkg_idle_wkups: u64,
    ri_interrupt_wkups: u64,
    ri_pageins: u64,
    ri_wired_size: u64,
    ri_resident_size: u64,
    ri_phys_footprint: u64,
    ri_proc_start_abstime: u64,
    ri_proc_exit_abstime: u64,
    ri_child_user_time: u64,
    ri_child_system_time: u64,
    ri_child_pkg_idle_wkups: u64,
    ri_child_interrupt_wkups: u64,
    ri_child_pageins: u64,
    ri_child_elapsed_abstime: u64,
    ri_diskio_bytesread: u64,
    ri_diskio_byteswritten: u64,
}

// proc_bsdinfo（PROC_PIDTBSDINFO）：身份/父子/启动时间。
#[repr(C)]
#[derive(Default, Clone, Copy)]
#[allow(dead_code)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [u8; MAXCOMLEN],
    pbi_name: [u8; 2 * MAXCOMLEN],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

// 信号常量（见 <signal.h>）。
const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;

extern "C" {
    fn proc_listpids(t: u32, typeinfo: u32, buffer: *mut std::os::raw::c_void, buffersize: i32)
        -> i32;
    fn proc_pidinfo(
        pid: i32,
        flavor: i32,
        arg: u64,
        buffer: *mut std::os::raw::c_void,
        buffersize: i32,
    ) -> i32;
    fn proc_pidpath(pid: i32, buffer: *mut std::os::raw::c_void, buffersize: u32) -> i32;
    // 进程资源用量（含物理内存足迹）：成功返回 0。
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut std::os::raw::c_void) -> i32;
    // 发送信号：成功返回 0，失败返回 -1（errno 记录原因）。
    fn kill(pid: i32, sig: i32) -> i32;
}

/// 向进程发送终止信号。`force=true` 用 SIGKILL（强杀），否则 SIGTERM（优雅退出）。
///
/// 返回底层 `kill(2)` 是否成功（0 => true）。调用方负责在上层做分类/存在性校验，
/// 本函数只做系统调用，隔离 unsafe。
pub fn terminate(pid: i32, force: bool) -> bool {
    if pid <= 1 {
        // 拒绝对 init/内核（0/1）或非法 pid 发信号。
        return false;
    }
    let sig = if force { SIGKILL } else { SIGTERM };
    unsafe { kill(pid, sig) == 0 }
}

/// 探测进程是否仍存在（`kill(pid, 0)`：不发信号，只做权限/存在性检查）。
pub fn is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    unsafe { kill(pid, 0) == 0 }
}

/// 一个进程的原始信息（供上层 `process` 组装树/分类/统计）。
#[derive(Debug, Clone)]
pub struct RawProc {
    pub pid: i32,
    pub ppid: i32,
    /// 短名（comm，来自 bsdinfo，最多 16 字节）。
    pub name: String,
    /// 可执行文件完整路径（proc_pidpath），可能为空。
    pub path: String,
    /// 常驻内存（字节）。
    pub rss: u64,
    /// 启动时间（unix 秒）。
    pub start_secs: u64,
}

/// 列出当前所有进程的原始信息。读不到细节的进程会被跳过。
pub fn list_procs() -> Vec<RawProc> {
    let pids = all_pids();
    let mut out = Vec::with_capacity(pids.len());
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        if let Some(p) = proc_info(pid) {
            out.push(p);
        }
    }
    out
}

/// 取全部 pid。
fn all_pids() -> Vec<i32> {
    unsafe {
        // 先问需要多大 buffer。
        let n = proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0);
        if n <= 0 {
            return Vec::new();
        }
        let count = n as usize / mem::size_of::<i32>();
        let mut buf = vec![0i32; count + 32]; // 预留余量防竞态新增
        let cap_bytes = (buf.len() * mem::size_of::<i32>()) as i32;
        let got = proc_listpids(
            PROC_ALL_PIDS,
            0,
            buf.as_mut_ptr() as *mut _,
            cap_bytes,
        );
        if got <= 0 {
            return Vec::new();
        }
        let got_count = got as usize / mem::size_of::<i32>();
        buf.truncate(got_count);
        buf
    }
}

/// 取单个进程信息。
fn proc_info(pid: i32) -> Option<RawProc> {
    let bsd = pid_bsdinfo(pid)?;

    let name = cstr_field(&bsd.pbi_name)
        .filter(|s| !s.is_empty())
        .or_else(|| cstr_field(&bsd.pbi_comm))
        .unwrap_or_default();

    Some(RawProc {
        pid,
        ppid: bsd.pbi_ppid as i32,
        name,
        path: pid_path(pid).unwrap_or_default(),
        // 物理内存足迹（含被压缩内存），与活动监视器一致；取不到（权限）回退 0。
        rss: pid_phys_footprint(pid).unwrap_or(0),
        start_secs: bsd.pbi_start_tvsec,
    })
}

fn pid_bsdinfo(pid: i32) -> Option<ProcBsdInfo> {
    unsafe {
        let mut info = ProcBsdInfo::default();
        let sz = mem::size_of::<ProcBsdInfo>() as i32;
        let got = proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &mut info as *mut _ as *mut _, sz);
        if got == sz {
            Some(info)
        } else {
            None
        }
    }
}

/// 进程物理内存足迹（ri_phys_footprint，字节）。proc_pid_rusage 成功返回 0。
fn pid_phys_footprint(pid: i32) -> Option<u64> {
    unsafe {
        let mut info = RUsageInfo::default();
        let rc = proc_pid_rusage(pid, RUSAGE_FLAVOR, &mut info as *mut _ as *mut _);
        if rc == 0 {
            Some(info.ri_phys_footprint)
        } else {
            None
        }
    }
}

fn pid_path(pid: i32) -> Option<String> {
    unsafe {
        let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
        let got = proc_pidpath(pid, buf.as_mut_ptr() as *mut _, buf.len() as u32);
        if got <= 0 {
            return None;
        }
        buf.truncate(got as usize);
        String::from_utf8(buf).ok()
    }
}

/// 从固定长度、NUL 结尾的 C 字节数组取字符串。
fn cstr_field(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
}
