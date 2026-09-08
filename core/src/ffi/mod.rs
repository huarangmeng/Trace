// swift-bridge 桥接层：Rust <-> Swift 的唯一跨语言边界。
//
// 约束（见 docs/technical-design.md §5）：
// - 边界窄而清晰，只传结构化结果，不泄露内部状态/句柄；
// - 不 panic 跨边界；长任务在 Rust 侧线程运行（scan 内部已多线程）。
//
// 注意：swift-bridge-build 会解析本文件，桥接文件内避免使用 `//!` 文档注释。

use crate::cleaner::{self, assess, CleanPlan, DeleteAssessment};
use crate::disk::{
    child_dir_names, find_duplicates, find_large_files, get_large_files, list_dir,
    list_dir_shallow, scan, volume_usage, DirEntry, DuplicateGroup, FlatTree, LargeFile,
    ScanConfig, ScanProgress, ScanStats, DEFAULT_MIN_SIZE, DEFAULT_TOP_N,
};
use crate::health_number;
use crate::memory::MemoryOverview;
use crate::permission::has_full_disk_access;
use crate::process::ProcessTree;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[swift_bridge::bridge]
mod ffi {
    extern "Rust" {
        // M0 冒烟：SwiftUI 调用后应拿到 42。
        fn health_number() -> i64;

        // 是否已获得「完全磁盘访问权限」。未授权时 UI 展示引导卡片并跳设置。
        fn has_full_disk_access() -> bool;
    }

    // 每个 opaque 类型单独一个 extern 块：避免多类型混在一起时 swift-bridge
    // 无法推断 &self 的归属。

    // 磁盘扫描结果（opaque）：Rust 持有扁平化目录树 + 统计。
    // Swift 通过节点索引导航（drill-down）：节点 0 是根，
    // 用 node_child_index 拿到子目录的节点下标，再读该节点信息。
    //
    // 更深层「按需扫描」：UI 走到当前树的叶子后，对该子目录路径再调
    // 一次 disk_scan(childPath, depth) 即可获取更深层级（内存可控）。
    extern "Rust" {
        type DiskScanResult;

        fn disk_scan(path: &str, max_depth: u32) -> DiskScanResult;

        // 汇总访问器（等价于根节点）。
        fn total_bytes(&self) -> u64;
        fn files(&self) -> u64;
        fn dirs(&self) -> u64;
        fn deduped(&self) -> u64;
        fn errors(&self) -> u64;

        // 按节点索引导航（drill-down）。节点 0 = 扫描根。
        fn node_count(&self) -> u32;
        fn node_name(&self, node: u32) -> String;
        fn node_path(&self, node: u32) -> String;
        fn node_bytes(&self, node: u32) -> u64;
        fn node_file_count(&self, node: u32) -> u64;
        // 某节点的直接子目录：数量 + 第 i 个子目录的节点索引（已按体积降序）。
        fn node_child_count(&self, node: u32) -> u32;
        fn node_child_index(&self, node: u32, i: u32) -> u32;
    }

    // 卷容量：某路径所在文件系统的 total/used/free（字节）。扁平结构直接传值。
    #[swift_bridge(swift_repr = "struct")]
    struct DiskCapacity {
        total: u64,
        used: u64,
        free: u64,
    }
    extern "Rust" {
        fn disk_capacity(path: &str) -> DiskCapacity;
    }

    // 磁盘浏览器「按需单层列举」（opaque）：列出某目录的直接子项（文件 + 子
    // 目录），每项带占用（blocks*512、目录为子树合计、已 (dev,ino) 去重）与
    // 文件数，已按占用降序。UI 逐级下钻时对子目录路径再调一次即可，内存只驻留
    // 当前层。
    extern "Rust" {
        type DirListing;

        fn disk_list_dir(path: &str) -> DirListing;
        // SQLite 中最近一次完整结果（跨启动首屏）；无缓存时 listing_found=false。
        fn disk_list_cached(path: &str) -> DirListing;
        // 「浅扫」：只列一层，秒出。文件项含精确占用，目录项占用为 0（未算）。
        fn disk_list_shallow(path: &str) -> DirListing;
        fn listing_found(&self) -> bool;
        fn listing_taken_at(&self) -> u64;
        fn entry_count(&self) -> u32;
        fn entry_name(&self, i: u32) -> String;
        fn entry_path(&self, i: u32) -> String;
        fn entry_is_dir(&self, i: u32) -> bool;
        fn entry_bytes(&self, i: u32) -> u64;
        fn entry_file_count(&self, i: u32) -> u64;
        // 最近修改时间（Unix 秒），供 UI 按时间排序。
        fn entry_modified(&self, i: u32) -> u64;
        // 类型分类编码（0其他1缓存2日志3构建4媒体5文档6压缩7代码），供筛选。
        fn entry_category(&self, i: u32) -> u32;
        // 当前层所有条目占用合计（供 UI 计算占比条）。
        fn entry_total_bytes(&self) -> u64;
    }

    extern "Rust" {
        type BrowserScan;
        fn browser_start(path: &str, reuse: bool) -> BrowserScan;
        fn browser_cancel(&self);
        fn browser_snapshot(&self) -> BrowserViewSnapshot;
    }
    extern "Rust" {
        type BrowserViewSnapshot;
        fn view_listing(&self) -> DirListing;
        fn view_state(&self, i: u32) -> u32;
        fn view_done(&self) -> bool;
        fn view_verified(&self) -> bool;
        fn view_message(&self) -> String;
        fn view_bytes(&self) -> u64;
        fn view_files(&self) -> u64;
    }

    // 可取消的后台全量列举：浅扫首屏之后启动，完成时一次性交付精确目录合计。
    // 句柄释放也会触发取消，避免快速下钻时旧扫描继续抢盘。
    extern "Rust" {
        type DirScanHandle;

        fn disk_list_start(path: &str, reuse_cache: bool) -> DirScanHandle;
        fn disk_cache_watch_status(healthy: bool);
        fn disk_cache_changed(path: &str);
        fn scan_done(&self) -> bool;
        fn scan_has_result(&self) -> bool;
        fn scan_cancel(&self);
        fn scan_entry_count(&self) -> u32;
        fn scan_listing(&self) -> DirListing;
        fn scan_entry_name(&self, i: u32) -> String;
        fn scan_entry_path(&self, i: u32) -> String;
        fn scan_entry_is_dir(&self, i: u32) -> bool;
        fn scan_entry_bytes(&self, i: u32) -> u64;
        fn scan_entry_file_count(&self, i: u32) -> u64;
        fn scan_entry_modified(&self, i: u32) -> u64;
        fn scan_entry_category(&self, i: u32) -> u32;
        // 流式进度：已累计字节 / 已处理文件数（用于"统计中 N 项 · X GB"）。
        fn scan_progress_bytes(&self) -> u64;
        fn scan_progress_files(&self) -> u64;
        // 同趟遍历流式产出的 top-N 大文件（「大文件」空间扫描共用这一句柄，边扫边显示）。
        fn scan_large_count(&self) -> u32;
        fn scan_large_path(&self, i: u32) -> String;
        fn scan_large_bytes(&self, i: u32) -> u64;
    }

    extern "Rust" {
        type DeleteBatch;
        fn new_delete_batch() -> DeleteBatch;
        fn add_path(&mut self, path: &str);
        fn explanation(&self) -> String;
        fn run(self, mode: u32, confirm: bool) -> DeleteReport;
    }
    extern "Rust" {
        type DeleteReport;
        fn message(&self) -> String;
        fn removed_count(&self) -> u32;
        fn removed_path(&self, index: u32) -> String;
    }

    // 直接子目录名（opaque，廉价）：只 read_dir 一层，不扫子树、不算体积。
    // 供 UI 父子选择联动：取消继承选中时把祖先物化为兄弟根。
    extern "Rust" {
        type DirChildren;

        fn disk_child_dirs(path: &str) -> DirChildren;
        fn child_count(&self) -> u32;
        fn child_name(&self, i: u32) -> String;
    }

    // 磁盘浏览器删除的安全评估（opaque）：对任意路径给出风险分级 + 解释 + 是否
    // 受保护 / 需确认。删除必须先经此评估（见 cleaner::explorer_delete）。
    // risk：1=safe,2=review,3=dangerous。
    extern "Rust" {
        type DiskAssessment;

        fn disk_assess(path: &str) -> DiskAssessment;
        fn risk(&self) -> u32;
        fn protected(&self) -> bool;
        fn requires_confirm(&self) -> bool;
        fn explanation(&self) -> String;
    }

    // 删除任意路径（先评估，受保护/未确认则拒绝）。返回结果码：
    // 0=已删除,1=受保护(拒绝),2=需确认,3=不存在,4=IO错误。
    extern "Rust" {
        fn disk_delete(path: &str, mode: u32, confirm: bool) -> u32;
    }

    // 单个文件/目录的基础信息（按需 stat 一次，实时最新）。供磁盘浏览器点开
    // 文件时展示"文件名/扩展名/创建时间/修改时间/大小"，辅助删除决策。
    // 时间为 Unix 秒，取不到为 0；exists=false 表示路径已不存在。
    extern "Rust" {
        type DiskFileInfo;

        fn disk_file_info(path: &str) -> DiskFileInfo;
        fn info_exists(&self) -> bool;
        fn info_name(&self) -> String;
        fn info_extension(&self) -> String;
        fn info_is_dir(&self) -> bool;
        fn info_size_bytes(&self) -> u64;
        fn info_created_secs(&self) -> u64;
        fn info_modified_secs(&self) -> u64;
    }

    // 大文件结果（opaque），已按体积降序、top-N 有界。
    extern "Rust" {
        type LargeFilesResult;

        // 扫 path，取最大的 top_n 个 size>=min_size 的文件（全量遍历，慢）。
        fn disk_large_files(path: &str, top_n: u32, min_size: u64) -> LargeFilesResult;
        // 只读进程内缓存（方案 B：浏览该目录时已顺手算出）。命中则秒出，
        // 未命中 found()=false，由 UI 决定是否触发一次全量扫描。
        fn disk_large_files_cached(path: &str) -> LargeFilesResult;
        fn found(&self) -> bool;
        fn count(&self) -> u32;
        fn path(&self, index: u32) -> String;
        fn bytes(&self, index: u32) -> u64;
    }

    // 重复文件结果（opaque），已按可回收体积降序。
    // 每组 >= 2 个内容完全一致的文件（哈希 + 逐字节校验，零误判）。
    extern "Rust" {
        type DuplicatesResult;

        // 扫 path，找 size>=min_size 的重复文件组。
        fn disk_duplicates(path: &str, min_size: u64) -> DuplicatesResult;
        fn group_count(&self) -> u32;
        fn group_size(&self, group: u32) -> u64;
        fn group_reclaimable(&self, group: u32) -> u64;
        fn group_path_count(&self, group: u32) -> u32;
        fn group_path(&self, group: u32, i: u32) -> String;
    }

    // 系统内存概览：扁平的共享结构，直接跨边界传值（字节）。
    // pressure：0=未知,1=正常,2=警告,3=紧急。
    #[swift_bridge(swift_repr = "struct")]
    struct MemorySummary {
        total: u64,
        used: u64,
        free: u64,
        wired: u64,
        compressed: u64,
        app: u64,
        cached: u64,
        swap_total: u64,
        swap_used: u64,
        pressure: u32,
    }
    extern "Rust" {
        fn memory_overview() -> MemorySummary;
    }

    // 进程树（opaque）：Rust 持有全部进程 + 索引，Swift 按下标读取 + 聚合。
    extern "Rust" {
        type ProcessSnapshot;

        fn process_snapshot() -> ProcessSnapshot;
        fn proc_count(&self) -> u32;
        // 按下标读取单个进程（下标 0..proc_count）。
        fn proc_pid(&self, i: u32) -> i32;
        fn proc_ppid(&self, i: u32) -> i32;
        fn proc_name(&self, i: u32) -> String;
        fn proc_rss(&self, i: u32) -> u64;
        fn proc_uptime(&self, i: u32) -> u64;
        fn proc_kind_code(&self, i: u32) -> u32;
        fn proc_kind_label(&self, i: u32) -> String;
        fn proc_is_idle(&self, i: u32, idle_threshold_secs: u64) -> bool;
        // 该进程的「应用根」pid：沿 ppid 向上归并（把一个应用 fork 的一堆
        // 子进程聚到同一个顶层 app 下）。Swift 据此分组展示 + 组级选择。
        fn proc_app_root_pid(&self, i: u32) -> i32;
        // 终止某进程前的安全评估（按下标）：分级 + 是否需确认 + 解释。
        // risk：1=safe,2=review,3=dangerous。
        fn proc_term_risk(&self, i: u32) -> u32;
        fn proc_term_requires_confirm(&self, i: u32) -> bool;
        fn proc_term_explanation(&self, i: u32) -> String;
        // 终止某进程（按 pid，仅限本快照已知进程）。dangerous 需 confirm=true。
        // 返回结果码：0=已终止,1=需确认,2=不存在,3=失败(多为权限)。
        fn proc_terminate(&self, pid: i32, confirm: bool) -> u32;
        // 按类别聚合（内存降序）：类别数 + 逐项读取。
        fn kind_group_count(&self) -> u32;
        fn kind_group_label(&self, g: u32) -> String;
        fn kind_group_procs(&self, g: u32) -> u32;
        fn kind_group_rss(&self, g: u32) -> u64;
    }

    // 清理预览（opaque）：本机存在的可清理来源列表（按体积降序）。
    // risk：1=safe,2=review,3=dangerous。
    extern "Rust" {
        type CleanPreview;

        fn clean_preview() -> CleanPreview;
        // 快照提速版：体积优先取历史快照缓存（未过期），大缓存秒出。
        fn clean_preview_cached(max_age_secs: i64) -> CleanPreview;
        fn cand_count(&self) -> u32;
        fn cand_id(&self, i: u32) -> String;
        fn cand_name(&self, i: u32) -> String;
        fn cand_risk(&self, i: u32) -> u32;
        fn cand_explanation(&self, i: u32) -> String;
        fn cand_path(&self, i: u32) -> String;
        fn cand_bytes(&self, i: u32) -> u64;
        fn cand_from_cache(&self, i: u32) -> bool;
        fn total_reclaimable(&self) -> u64;
    }

    // 执行清理：按来源 id 删除（路径由 rules 解析，不接受任意路径）。
    // dangerous 来源需 confirm=true。返回结果码：
    // 0=已删除,1=未知来源,2=不存在,3=需确认,4=IO错误。
    extern "Rust" {
        fn clean_execute(source_id: &str, mode: u32, confirm: bool) -> u32;
    }

    // 历史快照（M4）：采集 + 增长归因。
    extern "Rust" {
        // 对 rules 来源采集一次快照（写库）。返回记录目录数。
        fn snapshot_record() -> u32;
    }

    // 定时采集调度心跳（决策全在 Rust，见 snapshot::tick）：Swift 侧只在合适
    // 时机敲一下，是否真的采集由 Rust 依"距上次多久 + 内存压力 + 触发来源"判断。
    // reason：0=心跳,1=启动,2=唤醒,3=手动,4=突发(FSEvents)。
    // skip_reason：0=未跳过(已采集),1=间隔未到,2=内存压力紧急。
    #[swift_bridge(swift_repr = "struct")]
    struct TickResult {
        did_record: bool,
        recorded: u32,
        skip_reason: u32,
    }
    extern "Rust" {
        fn snapshot_tick(reason: u32) -> TickResult;
    }

    // 关注目录路径集合（opaque）：= 快照采集的那批目录（rules 已注册且本机存在）。
    // 供 Swift 侧 FSEvents 精确订阅这批目录子树，突发变化时敲 snapshot_tick(4)。
    extern "Rust" {
        type WatchPaths;

        fn snapshot_watch_paths() -> WatchPaths;
        fn watch_count(&self) -> u32;
        fn watch_path(&self, i: u32) -> String;
    }

    extern "Rust" {
        type GrowthReport;
        // 过去 window_secs 内的增长归因（按增长量降序，基于两点位差）。
        fn snapshot_growth(window_secs: i64) -> GrowthReport;
        // 最近 window_secs（短窗）增长：实时重扫 vs 最接近的历史点位。
        fn snapshot_growth_recent(window_secs: i64) -> GrowthReport;
        fn entry_count(&self) -> u32;
        fn entry_path(&self, i: u32) -> String;
        fn entry_old(&self, i: u32) -> u64;
        fn entry_new(&self, i: u32) -> u64;
        fn entry_delta(&self, i: u32) -> i64;
    }
}

// opaque 类型的实体：持有一次扫描的扁平树 + 统计。
pub struct DiskScanResult {
    flat: FlatTree,
    stats: ScanStats,
}

impl DiskScanResult {
    fn total_bytes(&self) -> u64 {
        self.flat.nodes.first().map(|n| n.size_bytes).unwrap_or(0)
    }
    fn files(&self) -> u64 {
        self.stats.files
    }
    fn dirs(&self) -> u64 {
        self.stats.dirs
    }
    fn deduped(&self) -> u64 {
        self.stats.deduped
    }
    fn errors(&self) -> u64 {
        self.stats.errors
    }

    fn node_count(&self) -> u32 {
        self.flat.nodes.len() as u32
    }
    fn node_name(&self, node: u32) -> String {
        self.flat
            .nodes
            .get(node as usize)
            .and_then(|n| n.path.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn node_path(&self, node: u32) -> String {
        self.flat
            .nodes
            .get(node as usize)
            .map(|n| n.path.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn node_bytes(&self, node: u32) -> u64 {
        self.flat
            .nodes
            .get(node as usize)
            .map(|n| n.size_bytes)
            .unwrap_or(0)
    }
    fn node_file_count(&self, node: u32) -> u64 {
        self.flat
            .nodes
            .get(node as usize)
            .map(|n| n.file_count)
            .unwrap_or(0)
    }
    fn node_child_count(&self, node: u32) -> u32 {
        self.flat
            .nodes
            .get(node as usize)
            .map(|n| n.children.len() as u32)
            .unwrap_or(0)
    }
    fn node_child_index(&self, node: u32, i: u32) -> u32 {
        self.flat
            .nodes
            .get(node as usize)
            .and_then(|n| n.children.get(i as usize).copied())
            .map(|idx| idx as u32)
            .unwrap_or(0)
    }
}

fn disk_scan(path: &str, max_depth: u32) -> DiskScanResult {
    let mut cfg = ScanConfig::new(PathBuf::from(path));
    cfg.max_depth = max_depth as usize;
    let (tree, stats) = scan(cfg);
    let flat = FlatTree::from_tree(&tree);
    DiskScanResult { flat, stats }
}

// ---- 卷容量 ----

fn disk_capacity(path: &str) -> ffi::DiskCapacity {
    let v = volume_usage(&PathBuf::from(path));
    ffi::DiskCapacity {
        total: v.total,
        used: v.used(),
        free: v.free,
    }
}

// ---- 磁盘浏览器：按需单层列举 ----

pub struct DirListing {
    entries: Vec<DirEntry>,
    found: bool,
    taken_at: u64,
}

impl DirListing {
    fn listing_found(&self) -> bool {
        self.found
    }
    fn listing_taken_at(&self) -> u64 {
        self.taken_at
    }
    fn entry_count(&self) -> u32 {
        self.entries.len() as u32
    }
    fn entry_name(&self, i: u32) -> String {
        self.entries
            .get(i as usize)
            .and_then(|e| e.path.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn entry_path(&self, i: u32) -> String {
        self.entries
            .get(i as usize)
            .map(|e| e.path.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn entry_is_dir(&self, i: u32) -> bool {
        self.entries
            .get(i as usize)
            .map(|e| e.is_dir)
            .unwrap_or(false)
    }
    fn entry_bytes(&self, i: u32) -> u64 {
        self.entries
            .get(i as usize)
            .map(|e| e.size_bytes)
            .unwrap_or(0)
    }
    fn entry_file_count(&self, i: u32) -> u64 {
        self.entries
            .get(i as usize)
            .map(|e| e.file_count)
            .unwrap_or(0)
    }
    fn entry_modified(&self, i: u32) -> u64 {
        self.entries
            .get(i as usize)
            .map(|e| e.modified_secs)
            .unwrap_or(0)
    }
    fn entry_category(&self, i: u32) -> u32 {
        self.entries
            .get(i as usize)
            .map(|e| e.category.code())
            .unwrap_or(0)
    }
    fn entry_total_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size_bytes).sum()
    }
}

fn disk_list_dir(path: &str) -> DirListing {
    let entries = list_dir(&PathBuf::from(path));
    DirListing {
        entries,
        found: true,
        taken_at: 0,
    }
}

fn disk_list_cached(path: &str) -> DirListing {
    match crate::snapshot::cached_browser_listing(&PathBuf::from(path)) {
        Some((entries, taken_at)) => DirListing {
            entries,
            found: true,
            taken_at: taken_at.max(0) as u64,
        },
        None => DirListing {
            entries: Vec::new(),
            found: false,
            taken_at: 0,
        },
    }
}

fn disk_list_shallow(path: &str) -> DirListing {
    let entries = list_dir_shallow(&PathBuf::from(path));
    DirListing {
        entries,
        found: true,
        taken_at: 0,
    }
}

// ---- 磁盘浏览器：可取消后台流式列举 ----

struct DirScanState {
    /// 实时列表：流式扫描过程中周期性写入的**部分结果**，完成时写入完整结果。
    /// UI 轮询读取这里即可"边扫边长出来"。`complete` 标记是否已是最终完整结果。
    entries: Mutex<Vec<DirEntry>>,
    /// 同一趟遍历顺手算出的 top-N 大文件（流式写入）。磁盘浏览器与「大文件」
    /// 空间扫描共用这一个句柄：一次遍历，两处流式呈现，完成时回填两个缓存。
    large: Mutex<Vec<LargeFile>>,
    /// entries 是否已是最终完整结果（取消时保持 false，避免污染缓存）。
    complete: AtomicBool,
    done: AtomicBool,
    cancel: Arc<AtomicBool>,
    /// 进度（流式累计，Relaxed 足够，仅供展示）。
    progress_bytes: std::sync::atomic::AtomicU64,
    progress_files: std::sync::atomic::AtomicU64,
}

pub struct DirScanHandle {
    state: Arc<DirScanState>,
}

impl DirScanHandle {
    fn scan_listing(&self) -> DirListing {
        DirListing {
            entries: self
                .state
                .entries
                .lock()
                .map(|e| e.clone())
                .unwrap_or_default(),
            found: true,
            taken_at: 0,
        }
    }
    fn scan_done(&self) -> bool {
        self.state.done.load(Ordering::Acquire)
    }

    fn scan_has_result(&self) -> bool {
        self.state.complete.load(Ordering::Acquire)
    }

    fn scan_cancel(&self) {
        self.state.cancel.store(true, Ordering::Release);
    }

    fn scan_entry_count(&self) -> u32 {
        self.state
            .entries
            .lock()
            .map(|g| g.len() as u32)
            .unwrap_or(0)
    }

    fn with_entry<T>(&self, i: u32, default: T, read: impl FnOnce(&DirEntry) -> T) -> T {
        self.state
            .entries
            .lock()
            .ok()
            .and_then(|g| g.get(i as usize).map(read))
            .unwrap_or(default)
    }

    fn scan_entry_name(&self, i: u32) -> String {
        self.with_entry(i, String::new(), |e| {
            e.path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
    }

    fn scan_entry_path(&self, i: u32) -> String {
        self.with_entry(i, String::new(), |e| e.path.to_string_lossy().into_owned())
    }

    fn scan_entry_is_dir(&self, i: u32) -> bool {
        self.with_entry(i, false, |e| e.is_dir)
    }

    fn scan_entry_bytes(&self, i: u32) -> u64 {
        self.with_entry(i, 0, |e| e.size_bytes)
    }

    fn scan_entry_file_count(&self, i: u32) -> u64 {
        self.with_entry(i, 0, |e| e.file_count)
    }

    fn scan_entry_modified(&self, i: u32) -> u64 {
        self.with_entry(i, 0, |e| e.modified_secs)
    }

    fn scan_entry_category(&self, i: u32) -> u32 {
        self.with_entry(i, 0, |e| e.category.code())
    }

    fn scan_progress_bytes(&self) -> u64 {
        self.state.progress_bytes.load(Ordering::Relaxed)
    }

    fn scan_progress_files(&self) -> u64 {
        self.state.progress_files.load(Ordering::Relaxed)
    }

    // ---- 同趟遍历流式产出的 top-N 大文件（供「大文件」空间扫描共用这一句柄）----

    fn scan_large_count(&self) -> u32 {
        self.state.large.lock().map(|g| g.len() as u32).unwrap_or(0)
    }

    fn scan_large_path(&self, i: u32) -> String {
        self.state
            .large
            .lock()
            .ok()
            .and_then(|g| {
                g.get(i as usize)
                    .map(|f| f.path.to_string_lossy().into_owned())
            })
            .unwrap_or_default()
    }

    fn scan_large_bytes(&self, i: u32) -> u64 {
        self.state
            .large
            .lock()
            .ok()
            .and_then(|g| g.get(i as usize).map(|f| f.size_bytes))
            .unwrap_or(0)
    }
}

impl Drop for DirScanHandle {
    fn drop(&mut self) {
        self.scan_cancel();
    }
}

fn disk_cache_watch_status(healthy: bool) {
    crate::disk::directory_cache::watch_status(healthy);
}

fn disk_cache_changed(path: &str) {
    crate::disk::directory_cache::changed(PathBuf::from(path).as_path());
}

fn disk_list_start(path: &str, reuse_cache: bool) -> DirScanHandle {
    use std::sync::atomic::AtomicU64;
    let cancel = Arc::new(AtomicBool::new(false));
    let state = Arc::new(DirScanState {
        entries: Mutex::new(Vec::new()),
        large: Mutex::new(Vec::new()),
        complete: AtomicBool::new(false),
        done: AtomicBool::new(false),
        cancel: Arc::clone(&cancel),
        progress_bytes: AtomicU64::new(0),
        progress_files: AtomicU64::new(0),
    });
    let worker_state = Arc::clone(&state);
    let path = PathBuf::from(path);

    std::thread::spawn(move || {
        if reuse_cache {
            if let Some(entries) = crate::disk::directory_cache::listing(&path) {
                if !cancel.load(Ordering::Acquire) {
                    worker_state.progress_bytes.store(
                        entries.iter().map(|e| e.size_bytes).sum(),
                        Ordering::Relaxed,
                    );
                    worker_state.progress_files.store(
                        entries.iter().map(|e| e.file_count).sum(),
                        Ordering::Relaxed,
                    );
                    *worker_state.entries.lock().unwrap() = entries;
                    worker_state.complete.store(true, Ordering::Release);
                }
                worker_state.done.store(true, Ordering::Release);
                return;
            }
        }
        // 流式扫描：过程中周期性把部分条目 + 部分大文件 + 进度写入共享状态，
        // UI 轮询即可增量刷新——磁盘浏览器与「大文件」空间扫描都能边扫边长出来。
        let publish = |partial: Vec<DirEntry>, large: Vec<LargeFile>, progress: ScanProgress| {
            worker_state
                .progress_bytes
                .store(progress.total_bytes, Ordering::Relaxed);
            worker_state
                .progress_files
                .store(progress.files_done, Ordering::Relaxed);
            if let Ok(mut slot) = worker_state.entries.lock() {
                *slot = partial;
            }
            if let Ok(mut slot) = worker_state.large.lock() {
                *slot = large;
            }
        };
        let result = crate::disk::list_dir_streaming_indexed(&path, cancel, publish, reuse_cache);
        if let Some(outcome) = result.filter(|_| !worker_state.cancel.load(Ordering::Acquire)) {
            // 双向互通：同一趟遍历既产出本层条目（浏览器），又产出 top-N 大文件
            //（空间扫描）。完成时把两份结果都回填各自缓存，另一功能直接命中、零重扫。
            if outcome.large_files_complete {
                crate::disk::put_large_files(&path, outcome.large_files.clone());
            }
            if let Ok(mut slot) = worker_state.large.lock() {
                *slot = outcome.large_files;
            }
            let entries = outcome.entries;
            // 先原子持久化，再发布完成结果：下次启动可直接命中同一份完整数据。
            let _ = crate::snapshot::store_browser_listing(&path, &entries);
            if let Ok(mut slot) = worker_state.entries.lock() {
                *slot = entries;
            }
            worker_state.complete.store(true, Ordering::Release);
        }
        worker_state.done.store(true, Ordering::Release);
    });

    DirScanHandle { state }
}

// ---- 磁盘浏览器：直接子目录名（父子选择联动用） ----

pub struct DirChildren {
    names: Vec<String>,
}

impl DirChildren {
    fn child_count(&self) -> u32 {
        self.names.len() as u32
    }
    fn child_name(&self, i: u32) -> String {
        self.names.get(i as usize).cloned().unwrap_or_default()
    }
}

fn disk_child_dirs(path: &str) -> DirChildren {
    DirChildren {
        names: child_dir_names(&PathBuf::from(path)),
    }
}

// ---- 磁盘浏览器：任意路径安全删除 ----

pub struct DiskAssessment {
    inner: DeleteAssessment,
}

impl DiskAssessment {
    fn risk(&self) -> u32 {
        self.inner.risk.code()
    }
    fn protected(&self) -> bool {
        self.inner.protected
    }
    fn requires_confirm(&self) -> bool {
        self.inner.requires_confirm()
    }
    fn explanation(&self) -> String {
        self.inner.explanation.clone()
    }
}

fn disk_assess(path: &str) -> DiskAssessment {
    DiskAssessment {
        inner: assess(&PathBuf::from(path)),
    }
}

// 单个路径的基础信息：按需 stat 一次，实时最新。文件大小用 blocks*512（与
// 磁盘浏览器占用口径一致）；目录不在此算子树合计（0，避免误开销）。
pub struct DiskFileInfo {
    exists: bool,
    name: String,
    extension: String,
    is_dir: bool,
    size_bytes: u64,
    created_secs: u64,
    modified_secs: u64,
}

impl DiskFileInfo {
    fn info_exists(&self) -> bool {
        self.exists
    }
    fn info_name(&self) -> String {
        self.name.clone()
    }
    fn info_extension(&self) -> String {
        self.extension.clone()
    }
    fn info_is_dir(&self) -> bool {
        self.is_dir
    }
    fn info_size_bytes(&self) -> u64 {
        self.size_bytes
    }
    fn info_created_secs(&self) -> u64 {
        self.created_secs
    }
    fn info_modified_secs(&self) -> u64 {
        self.modified_secs
    }
}

fn disk_file_info(path: &str) -> DiskFileInfo {
    use std::os::unix::fs::MetadataExt;
    use std::time::UNIX_EPOCH;

    let p = PathBuf::from(path);
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // 扩展名：仅对文件有意义；无扩展名为空串。
    let extension = p
        .extension()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    // 用 symlink_metadata：不跟随符号链接，取该项自身信息。
    let meta = match std::fs::symlink_metadata(&p) {
        Ok(m) => m,
        Err(_) => {
            return DiskFileInfo {
                exists: false,
                name,
                extension,
                is_dir: false,
                size_bytes: 0,
                created_secs: 0,
                modified_secs: 0,
            }
        }
    };

    let to_secs = |t: std::io::Result<std::time::SystemTime>| -> u64 {
        t.ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0)
    };
    let is_dir = meta.is_dir();
    // 文件占用用 blocks*512（真实磁盘占用）；目录自身仅其目录项开销。
    let size_bytes = if is_dir { 0 } else { meta.blocks() * 512 };

    DiskFileInfo {
        exists: true,
        name,
        extension,
        is_dir,
        size_bytes,
        created_secs: to_secs(meta.created()),
        modified_secs: to_secs(meta.modified()),
    }
}

fn disk_delete(path: &str, mode: u32, confirm: bool) -> u32 {
    let path = PathBuf::from(path);
    let Some(mode) = cleaner::DeleteMode::from_code(mode) else {
        return cleaner::DeleteOutcome::IoError.code();
    };
    let outcome = cleaner::delete_path_mode(&path, mode, confirm);
    if matches!(
        outcome,
        cleaner::DeleteOutcome::Deleted | cleaner::DeleteOutcome::IoError
    ) {
        crate::snapshot::invalidate_browser_cache_related(&path);
        crate::disk::invalidate_related(&path);
        crate::disk::directory_cache::changed(&path);
    }
    outcome.code()
}

// ---- 大文件 ----

pub struct LargeFilesResult {
    files: Vec<LargeFile>,
    /// 缓存查询是否命中（`disk_large_files` 恒 true；缓存版未命中为 false）。
    found: bool,
}

impl LargeFilesResult {
    fn found(&self) -> bool {
        self.found
    }
    fn count(&self) -> u32 {
        self.files.len() as u32
    }
    fn path(&self, index: u32) -> String {
        self.files
            .get(index as usize)
            .map(|f| f.path.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn bytes(&self, index: u32) -> u64 {
        self.files
            .get(index as usize)
            .map(|f| f.size_bytes)
            .unwrap_or(0)
    }
}

fn disk_large_files(path: &str, top_n: u32, min_size: u64) -> LargeFilesResult {
    let dir = PathBuf::from(path);
    // 方案 B：请求与浏览遍历同参时，优先复用浏览时已算好的缓存，避免重扫。
    if top_n as usize == DEFAULT_TOP_N && min_size == DEFAULT_MIN_SIZE {
        if let Some(entry) = get_large_files(&dir) {
            return LargeFilesResult {
                files: entry.files,
                found: true,
            };
        }
    }
    let cfg = ScanConfig::new(dir.clone());
    let files = find_large_files(&cfg, top_n as usize, min_size);
    // 全量扫的结果同样回填缓存（同参时），供后续复用。
    if top_n as usize == DEFAULT_TOP_N && min_size == DEFAULT_MIN_SIZE {
        crate::disk::put_large_files(&dir, files.clone());
    }
    LargeFilesResult { files, found: true }
}

/// 只读进程内缓存：命中则秒出（浏览该目录时已顺手算出），未命中 found=false。
fn disk_large_files_cached(path: &str) -> LargeFilesResult {
    match get_large_files(&PathBuf::from(path)) {
        Some(entry) => LargeFilesResult {
            files: entry.files,
            found: true,
        },
        None => LargeFilesResult {
            files: Vec::new(),
            found: false,
        },
    }
}

// ---- 重复文件 ----

pub struct DuplicatesResult {
    groups: Vec<DuplicateGroup>,
}

impl DuplicatesResult {
    fn group_count(&self) -> u32 {
        self.groups.len() as u32
    }
    fn group_size(&self, group: u32) -> u64 {
        self.groups
            .get(group as usize)
            .map(|g| g.size_bytes)
            .unwrap_or(0)
    }
    fn group_reclaimable(&self, group: u32) -> u64 {
        self.groups
            .get(group as usize)
            .map(|g| g.reclaimable_bytes())
            .unwrap_or(0)
    }
    fn group_path_count(&self, group: u32) -> u32 {
        self.groups
            .get(group as usize)
            .map(|g| g.paths.len() as u32)
            .unwrap_or(0)
    }
    fn group_path(&self, group: u32, i: u32) -> String {
        self.groups
            .get(group as usize)
            .and_then(|g| g.paths.get(i as usize))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

fn disk_duplicates(path: &str, min_size: u64) -> DuplicatesResult {
    let cfg = ScanConfig::new(PathBuf::from(path));
    let groups = find_duplicates(&cfg, min_size);
    DuplicatesResult { groups }
}

// ---- 内存 ----

fn memory_overview() -> ffi::MemorySummary {
    let m = MemoryOverview::capture();
    ffi::MemorySummary {
        total: m.total,
        used: m.used,
        free: m.free,
        wired: m.wired,
        compressed: m.compressed,
        app: m.app,
        cached: m.cached,
        swap_total: m.swap_total,
        swap_used: m.swap_used,
        pressure: m.pressure.code(),
    }
}

// ---- 进程 ----

pub struct ProcessSnapshot {
    tree: ProcessTree,
    // 缓存按类别聚合结果，避免每次访问器重算。
    kinds: Vec<(crate::process::ProcKind, u32, u64)>,
}

impl ProcessSnapshot {
    fn proc_count(&self) -> u32 {
        self.tree.procs.len() as u32
    }
    fn proc_pid(&self, i: u32) -> i32 {
        self.tree.procs.get(i as usize).map(|p| p.pid).unwrap_or(0)
    }
    fn proc_ppid(&self, i: u32) -> i32 {
        self.tree.procs.get(i as usize).map(|p| p.ppid).unwrap_or(0)
    }
    fn proc_name(&self, i: u32) -> String {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    }
    fn proc_rss(&self, i: u32) -> u64 {
        self.tree.procs.get(i as usize).map(|p| p.rss).unwrap_or(0)
    }
    fn proc_uptime(&self, i: u32) -> u64 {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| p.uptime_secs)
            .unwrap_or(0)
    }
    fn proc_kind_code(&self, i: u32) -> u32 {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| p.kind.code())
            .unwrap_or(0)
    }
    fn proc_kind_label(&self, i: u32) -> String {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| p.kind.label().to_string())
            .unwrap_or_default()
    }
    fn proc_is_idle(&self, i: u32, idle_threshold_secs: u64) -> bool {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| crate::process::is_probably_idle(p.kind, p.uptime_secs, idle_threshold_secs))
            .unwrap_or(false)
    }
    fn proc_app_root_pid(&self, i: u32) -> i32 {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| self.tree.app_root_pid(p.pid))
            .unwrap_or(0)
    }

    fn proc_term_risk(&self, i: u32) -> u32 {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| {
                crate::process::assess_terminate(p.kind, p.uptime_secs)
                    .risk
                    .code()
            })
            .unwrap_or(0)
    }
    fn proc_term_requires_confirm(&self, i: u32) -> bool {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| crate::process::assess_terminate(p.kind, p.uptime_secs).requires_confirm())
            .unwrap_or(true)
    }
    fn proc_term_explanation(&self, i: u32) -> String {
        self.tree
            .procs
            .get(i as usize)
            .map(|p| crate::process::assess_terminate(p.kind, p.uptime_secs).explanation)
            .unwrap_or_default()
    }
    fn proc_terminate(&self, pid: i32, confirm: bool) -> u32 {
        self.tree.terminate(pid, confirm).code()
    }

    fn kind_group_count(&self) -> u32 {
        self.kinds.len() as u32
    }
    fn kind_group_label(&self, g: u32) -> String {
        self.kinds
            .get(g as usize)
            .map(|(k, _, _)| k.label().to_string())
            .unwrap_or_default()
    }
    fn kind_group_procs(&self, g: u32) -> u32 {
        self.kinds.get(g as usize).map(|(_, c, _)| *c).unwrap_or(0)
    }
    fn kind_group_rss(&self, g: u32) -> u64 {
        self.kinds.get(g as usize).map(|(_, _, r)| *r).unwrap_or(0)
    }
}

fn process_snapshot() -> ProcessSnapshot {
    let tree = ProcessTree::capture();
    let kinds = tree.aggregate_by_kind();
    ProcessSnapshot { tree, kinds }
}

// ---- 清理（rules + cleaner）----

pub struct CleanPreview {
    plan: CleanPlan,
}

impl CleanPreview {
    fn cand_count(&self) -> u32 {
        self.plan.candidates.len() as u32
    }
    fn cand_id(&self, i: u32) -> String {
        self.plan
            .candidates
            .get(i as usize)
            .map(|c| c.id.to_string())
            .unwrap_or_default()
    }
    fn cand_name(&self, i: u32) -> String {
        self.plan
            .candidates
            .get(i as usize)
            .map(|c| c.display_name.to_string())
            .unwrap_or_default()
    }
    fn cand_risk(&self, i: u32) -> u32 {
        self.plan
            .candidates
            .get(i as usize)
            .map(|c| c.risk.code())
            .unwrap_or(0)
    }
    fn cand_explanation(&self, i: u32) -> String {
        self.plan
            .candidates
            .get(i as usize)
            .map(|c| c.explanation.to_string())
            .unwrap_or_default()
    }
    fn cand_path(&self, i: u32) -> String {
        self.plan
            .candidates
            .get(i as usize)
            .map(|c| c.path.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn cand_bytes(&self, i: u32) -> u64 {
        self.plan
            .candidates
            .get(i as usize)
            .map(|c| c.size_bytes)
            .unwrap_or(0)
    }
    fn cand_from_cache(&self, i: u32) -> bool {
        self.plan
            .candidates
            .get(i as usize)
            .map(|c| c.from_cache)
            .unwrap_or(false)
    }
    fn total_reclaimable(&self) -> u64 {
        self.plan.total_bytes()
    }
}

fn clean_preview() -> CleanPreview {
    CleanPreview {
        plan: cleaner::preview(),
    }
}

fn clean_preview_cached(max_age_secs: i64) -> CleanPreview {
    CleanPreview {
        plan: cleaner::preview_cached(max_age_secs),
    }
}

fn clean_execute(source_id: &str, mode: u32, confirm: bool) -> u32 {
    let Some(mode) = cleaner::DeleteMode::from_code(mode) else {
        return cleaner::CleanOutcome::IoError.code();
    };
    let outcome = cleaner::execute_mode(source_id, mode, confirm);
    if matches!(
        outcome,
        cleaner::CleanOutcome::Deleted | cleaner::CleanOutcome::IoError
    ) {
        if let (Some(rule), Some(home)) = (
            crate::rules::source_by_id(source_id),
            std::env::var_os("HOME"),
        ) {
            let path = rule.resolve(&PathBuf::from(home));
            crate::snapshot::invalidate_browser_cache_related(&path);
            crate::disk::invalidate_related(&path);
            crate::disk::directory_cache::changed(&path);
        }
    }
    outcome.code()
}

fn snapshot_record() -> u32 {
    crate::snapshot::record_sources() as u32
}

fn snapshot_tick(reason: u32) -> ffi::TickResult {
    let outcome = crate::snapshot::tick(crate::snapshot::TickReason::from_code(reason));
    ffi::TickResult {
        did_record: outcome.did_record,
        recorded: outcome.recorded as u32,
        skip_reason: outcome.skip_reason.code(),
    }
}

// 关注目录路径：= 快照采集的那批目录，供 Swift FSEvents 精确订阅。
pub struct WatchPaths {
    paths: Vec<String>,
}

impl WatchPaths {
    fn watch_count(&self) -> u32 {
        self.paths.len() as u32
    }
    fn watch_path(&self, i: u32) -> String {
        self.paths.get(i as usize).cloned().unwrap_or_default()
    }
}

fn snapshot_watch_paths() -> WatchPaths {
    let paths = crate::snapshot::watch_targets_from_rules()
        .into_iter()
        .map(|t| t.path.to_string_lossy().into_owned())
        .collect();
    WatchPaths { paths }
}

pub struct GrowthReport {
    entries: Vec<crate::snapshot::GrowthEntry>,
}

impl GrowthReport {
    fn entry_count(&self) -> u32 {
        self.entries.len() as u32
    }
    fn entry_path(&self, i: u32) -> String {
        self.entries
            .get(i as usize)
            .map(|e| e.path.clone())
            .unwrap_or_default()
    }
    fn entry_old(&self, i: u32) -> u64 {
        self.entries
            .get(i as usize)
            .map(|e| e.old_size)
            .unwrap_or(0)
    }
    fn entry_new(&self, i: u32) -> u64 {
        self.entries
            .get(i as usize)
            .map(|e| e.new_size)
            .unwrap_or(0)
    }
    fn entry_delta(&self, i: u32) -> i64 {
        self.entries.get(i as usize).map(|e| e.delta()).unwrap_or(0)
    }
}

fn snapshot_growth(window_secs: i64) -> GrowthReport {
    let entries = match crate::snapshot::default_db_path() {
        Some(db) => crate::snapshot::growth_since(&db, window_secs),
        None => Vec::new(),
    };
    GrowthReport { entries }
}

fn snapshot_growth_recent(window_secs: i64) -> GrowthReport {
    let entries = match crate::snapshot::default_db_path() {
        Some(db) => {
            let targets = crate::snapshot::watch_targets_from_rules();
            crate::snapshot::growth_recent_live(&db, &targets, window_secs)
        }
        None => Vec::new(),
    };
    GrowthReport { entries }
}

pub struct DeleteBatch {
    paths: Vec<PathBuf>,
}
pub struct DeleteReport {
    message: String,
    removed: Vec<PathBuf>,
}
fn new_delete_batch() -> DeleteBatch {
    DeleteBatch { paths: Vec::new() }
}
impl DeleteBatch {
    fn add_path(&mut self, path: &str) {
        self.paths.push(path.into());
    }
    fn explanation(&self) -> String {
        let mut dangerous = 0;
        let mut review = 0;
        let mut protected = 0;
        let mut lines = Vec::new();
        for (i, path) in self.paths.iter().enumerate() {
            let a = assess(path);
            if a.protected {
                protected += 1;
            } else if a.risk == crate::rules::RiskLevel::Dangerous {
                dangerous += 1;
            } else if a.risk == crate::rules::RiskLevel::Review {
                review += 1;
            }
            if i < 4 {
                lines.push(format!(
                    "{}：{}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    a.explanation
                ));
            }
        }
        lines.push(format!(
            "共 {} 项：危险 {} 项、需审阅 {} 项、受保护 {} 项。",
            self.paths.len(),
            dangerous,
            review,
            protected
        ));
        lines.join("\n")
    }
    fn run(self, mode: u32, confirm: bool) -> DeleteReport {
        let Some(mode) = cleaner::DeleteMode::from_code(mode) else {
            return DeleteReport {
                message: "无效的删除方式，未执行".into(),
                removed: Vec::new(),
            };
        };
        for path in &self.paths {
            crate::disk::browser_session::cancel_related(path);
        }
        let outcomes = cleaner::batch::delete_many(self.paths, mode, confirm);
        for (path, outcome) in &outcomes {
            if matches!(
                outcome,
                cleaner::DeleteOutcome::Deleted | cleaner::DeleteOutcome::IoError
            ) {
                crate::snapshot::invalidate_browser_cache_related(path);
                crate::disk::invalidate_related(path);
                crate::disk::directory_cache::changed(path);
            }
        }
        let message = cleaner::batch::summary(&outcomes, mode);
        let removed = outcomes
            .into_iter()
            .filter_map(|(p, r)| {
                matches!(
                    r,
                    cleaner::DeleteOutcome::Deleted | cleaner::DeleteOutcome::NotPresent
                )
                .then_some(p)
            })
            .collect();
        DeleteReport { message, removed }
    }
}
impl DeleteReport {
    fn message(&self) -> String {
        self.message.clone()
    }
    fn removed_count(&self) -> u32 {
        self.removed.len() as u32
    }
    fn removed_path(&self, index: u32) -> String {
        self.removed
            .get(index as usize)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

// Browser navigation subscribes to a shared Rust scan; dropping a page is not cancellation.
pub struct BrowserScan {
    job: crate::disk::browser_session::BrowserJob,
}
pub struct BrowserViewSnapshot {
    snapshot: crate::disk::browser_session::Snapshot,
}
fn browser_start(path: &str, reuse: bool) -> BrowserScan {
    BrowserScan {
        job: crate::disk::browser_session::start(std::path::Path::new(path), reuse),
    }
}
impl BrowserScan {
    fn browser_cancel(&self) {
        self.job.cancel();
    }
    fn browser_snapshot(&self) -> BrowserViewSnapshot {
        BrowserViewSnapshot {
            snapshot: self.job.snapshot(),
        }
    }
}
impl BrowserViewSnapshot {
    fn view_listing(&self) -> DirListing {
        DirListing {
            entries: self.snapshot.entries.clone(),
            found: !self.snapshot.path.as_os_str().is_empty(),
            taken_at: 0,
        }
    }
    fn view_state(&self, i: u32) -> u32 {
        self.snapshot.states.get(i as usize).copied().unwrap_or(0)
    }
    fn view_done(&self) -> bool {
        self.snapshot.done
    }
    fn view_verified(&self) -> bool { self.snapshot.verified }
    fn view_message(&self) -> String {
        self.snapshot.message.clone()
    }
    fn view_bytes(&self) -> u64 {
        self.snapshot.entries.iter().map(|e| e.size_bytes).sum()
    }
    fn view_files(&self) -> u64 {
        self.snapshot.entries.iter().map(|e| e.file_count).sum()
    }
}
