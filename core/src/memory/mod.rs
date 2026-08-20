//! 内存分析。
//!
//! macOS 内存不能只看 RSS。维度（对齐活动监视器口径，见 §注释）：
//! Physical / Wired / Compressed / App / Cached Files / Swap + Memory Pressure。
//! 系统级走 `host_statistics64`(`vm_statistics64`) + `sysctl`（见 `sys`）。
//! 进程级（phys_footprint 等）在 `process` 模块。

mod sys;

/// 内存压力等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Warning,
    Urgent,
    Unknown,
}

impl Pressure {
    fn from_level(level: Option<u32>) -> Self {
        match level {
            Some(1) => Pressure::Normal,
            Some(2) => Pressure::Warning,
            Some(4) => Pressure::Urgent,
            _ => Pressure::Unknown,
        }
    }

    /// 供 FFI 传递的稳定编码：0=未知,1=正常,2=警告,3=紧急。
    pub fn code(self) -> u32 {
        match self {
            Pressure::Unknown => 0,
            Pressure::Normal => 1,
            Pressure::Warning => 2,
            Pressure::Urgent => 3,
        }
    }
}

/// 系统内存概览（字节）。字段口径尽量对齐 macOS 活动监视器。
#[derive(Debug, Clone, Copy)]
pub struct MemoryOverview {
    /// 物理内存总量。
    pub total: u64,
    /// 空闲。
    pub free: u64,
    /// Wired（不可换出的内核/驱动占用）。
    pub wired: u64,
    /// 压缩内存（压缩器实际占用的物理页）。
    pub compressed: u64,
    /// App 内存：匿名内存（internal）中不可 purge 的部分近似。
    pub app: u64,
    /// 缓存文件：external + purgeable，可被系统回收。
    pub cached: u64,
    /// 已用内存 ≈ wired + compressed + app（活动监视器"已使用内存"近似）。
    pub used: u64,
    /// swap 总量。
    pub swap_total: u64,
    /// swap 已用。
    pub swap_used: u64,
    /// 内存压力等级。
    pub pressure: Pressure,
}

impl MemoryOverview {
    /// 采集当前系统内存概览。任何底层读取失败时相应字段回退为 0/Unknown。
    pub fn capture() -> Self {
        let vm = sys::vm_snapshot().unwrap_or_default();
        let total = sys::physical_memory().unwrap_or(0);
        let (swap_total, swap_used) = sys::swap_usage().unwrap_or((0, 0));
        let pressure = Pressure::from_level(sys::pressure_level());

        // App 内存主体 = 匿名(internal) 内存去掉其中可 purge 的部分。
        // Cached 文件 = 文件缓存(external) + 可 purge 内存。
        // 这些是活动监视器展示口径的近似（Apple 未公开精确公式）。
        let app = vm.internal.saturating_sub(vm.purgeable);
        let cached = vm.external.saturating_add(vm.purgeable);
        let used = vm.wired + vm.compressed + app;

        MemoryOverview {
            total,
            free: vm.free,
            wired: vm.wired,
            compressed: vm.compressed,
            app,
            cached,
            used,
            swap_total,
            swap_used,
            pressure,
        }
    }
}
