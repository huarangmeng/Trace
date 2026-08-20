//! 内存相关的底层系统绑定（Mach / sysctl）。
//!
//! 所有 unsafe 与 C FFI 隔离在本文件。上层 `memory` 只调这里的安全函数。
//! 遵循 AGENTS.md §5：系统数据走原生 API，不解析 vm_stat/top 文本。
//!
//! 不引入 libc 依赖，直接声明所需的极小 FFI 面（契合 core 轻量）。

use std::mem;

// ---- Mach 类型与常量（见 <mach/vm_statistics.h>, <mach/mach_host.h>）----

type KernReturn = i32;
type HostT = u32;
type HostFlavor = i32;
type MachMsgTypeNumber = u32;

const KERN_SUCCESS: KernReturn = 0;
const HOST_VM_INFO64: HostFlavor = 4;

// vm_statistics64（uint64 计数版本）。字段单位为「页」。
// 字段必须完整以匹配内核填充的 C 结构布局；未消费的字段用 allow 抑制警告。
#[repr(C)]
#[derive(Default, Clone, Copy)]
#[allow(dead_code)]
struct VmStatistics64 {
    free_count: u32,
    active_count: u32,
    inactive_count: u32,
    wire_count: u32,
    zero_fill_count: u64,
    reactivations: u64,
    pageins: u64,
    pageouts: u64,
    faults: u64,
    cow_faults: u64,
    lookups: u64,
    hits: u64,
    purges: u64,
    purgeable_count: u32,
    speculative_count: u32,
    decompressions: u64,
    compressions: u64,
    swapins: u64,
    swapouts: u64,
    compressor_page_count: u32,
    throttled_count: u32,
    external_page_count: u32,
    internal_page_count: u32,
    total_uncompressed_pages_in_compressor: u64,
}

// swap 用量（sysctl vm.swapusage 返回的 xsw_usage）。
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XswUsage {
    xsu_total: u64,
    xsu_avail: u64,
    xsu_used: u64,
    xsu_pagesize: u32,
    xsu_encrypted: i32, // boolean_t
}

extern "C" {
    fn mach_host_self() -> HostT;
    fn host_statistics64(
        host: HostT,
        flavor: HostFlavor,
        info: *mut VmStatistics64,
        count: *mut MachMsgTypeNumber,
    ) -> KernReturn;
    fn host_page_size(host: HostT, out_page_size: *mut usize) -> KernReturn;
    fn sysctlbyname(
        name: *const std::os::raw::c_char,
        oldp: *mut std::os::raw::c_void,
        oldlenp: *mut usize,
        newp: *mut std::os::raw::c_void,
        newlen: usize,
    ) -> i32;
}

/// 各类内存量（字节）的原始快照，供上层组装 overview。
#[derive(Debug, Clone, Copy, Default)]
pub struct VmSnapshot {
    pub free: u64,
    pub wired: u64,
    pub compressed: u64, // 压缩器实际占用的物理页
    pub purgeable: u64,
    pub external: u64, // 文件缓存（可回收）
    pub internal: u64, // 匿名内存（App 内存主体）
}

/// 读取 Mach 的 vm_statistics64 并换算成字节。
pub fn vm_snapshot() -> Option<VmSnapshot> {
    unsafe {
        let mut page_size: usize = 0;
        let host = mach_host_self();
        if host_page_size(host, &mut page_size) != KERN_SUCCESS || page_size == 0 {
            return None;
        }

        let mut stats = VmStatistics64::default();
        // count 以「u32 单元数」计（HOST_VM_INFO64_COUNT）。
        let mut count =
            (mem::size_of::<VmStatistics64>() / mem::size_of::<u32>()) as MachMsgTypeNumber;
        let kr = host_statistics64(host, HOST_VM_INFO64, &mut stats, &mut count);
        if kr != KERN_SUCCESS {
            return None;
        }

        let ps = page_size as u64;
        Some(VmSnapshot {
            free: stats.free_count as u64 * ps,
            wired: stats.wire_count as u64 * ps,
            compressed: stats.compressor_page_count as u64 * ps,
            purgeable: stats.purgeable_count as u64 * ps,
            external: stats.external_page_count as u64 * ps,
            internal: stats.internal_page_count as u64 * ps,
        })
    }
}

/// 物理内存总量（字节），来自 sysctl hw.memsize。
pub fn physical_memory() -> Option<u64> {
    sysctl_u64("hw.memsize")
}

/// swap 用量（total/used 字节）。来自 sysctl vm.swapusage。
pub fn swap_usage() -> Option<(u64, u64)> {
    unsafe {
        let mut usage = XswUsage::default();
        let mut len = mem::size_of::<XswUsage>();
        let name = b"vm.swapusage\0";
        let rc = sysctlbyname(
            name.as_ptr() as *const _,
            &mut usage as *mut _ as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        );
        if rc != 0 {
            return None;
        }
        Some((usage.xsu_total, usage.xsu_used))
    }
}

/// 内存压力等级：1=正常, 2=警告, 4=紧急（kern.memorystatus_vm_pressure_level）。
/// 读不到时返回 None。
pub fn pressure_level() -> Option<u32> {
    sysctl_u64("kern.memorystatus_vm_pressure_level").map(|v| v as u32)
}

/// 读取一个返回整数的 sysctl（按 8 字节读，兼容 int/long）。
fn sysctl_u64(name: &str) -> Option<u64> {
    unsafe {
        let cname = std::ffi::CString::new(name).ok()?;
        let mut value: u64 = 0;
        let mut len = mem::size_of::<u64>();
        let rc = sysctlbyname(
            cname.as_ptr(),
            &mut value as *mut _ as *mut _,
            &mut len,
            std::ptr::null_mut(),
            0,
        );
        if rc != 0 {
            return None;
        }
        Some(value)
    }
}
