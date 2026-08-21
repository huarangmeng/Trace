//! 历史快照 + 磁盘浏览器跨启动缓存（SQLite）。只记录路径映射、体积、mtime、
//! 类型、时间戳等元数据，不记录文件内容。
//!
//! 采集策略（见 docs/technical-design.md §4.6，已锁定）：
//! 每小时基线 + FSEvents 突发补采 + 唤醒/启动补采 + 手动采集。
//! 采集期铁律：复用 streaming + bounded channel 保持几十 MB 内存上限；
//! 低优先级后台线程 + 低 I/O QoS，不拖慢用户机器；内存压力高时降速或跳过。
//!
//! 查询：过去 N 天增长 = 同 path_hash 时间窗两端 size 差；
//! 最近 1 小时用"实时重扫 vs 最接近的快照"相减，避免整点相位偏差。
//! 保留：近 48h 小时级，更早降采样为天级。
//!
//! 调度：Swift 侧只负责"什么时候敲一下"（NSBackgroundActivityScheduler
//! 心跳 + 启动/唤醒补采），"是否真的该采集"的决策全在 `tick`（本模块），
//! 满足"逻辑收敛在工具侧"。

mod store;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::disk::{scan, Category, DirEntry, ScanConfig};
use crate::memory::{MemoryOverview, Pressure};

/// 关注目录集合的一项：展示名 + 绝对路径。
#[derive(Debug, Clone)]
pub struct WatchTarget {
    pub path: PathBuf,
}

/// 一个目录在某时间窗内的增长归因。
#[derive(Debug, Clone)]
pub struct GrowthEntry {
    pub path: String,
    pub old_size: u64,
    pub new_size: u64,
}

impl GrowthEntry {
    /// 增长量（负数表示缩小，用 i64 表达）。
    pub fn delta(&self) -> i64 {
        self.new_size as i64 - self.old_size as i64
    }
}

/// 默认快照库路径：~/Library/Application Support/Trace/snapshots.db。
pub fn default_db_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let mut p = PathBuf::from(home);
    p.push("Library/Application Support/Trace");
    std::fs::create_dir_all(&p).ok()?;
    p.push("snapshots.db");
    Some(p)
}

/// 稳定的路径 hash（FNV-1a 64 位，截断到 i64）。同一路径始终得到同值。
pub fn hash_path(path: &Path) -> i64 {
    let bytes = path.to_string_lossy();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as i64
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn now_secs_for_test() -> i64 {
    now_secs()
}

/// 采集一次：对关注目录逐个扫描体积并写库（同一 taken_at）。
///
/// 复用 disk::scan（streaming + bounded channel），内存受控。采集完顺带
/// 做一次保留/降采样。返回记录的目录数。
pub fn record(db: &Path, targets: &[WatchTarget]) -> usize {
    let mut conn = match store::open(db) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    let taken_at = now_secs();
    let mut rows: Vec<(i64, String, u64)> = Vec::new();

    for t in targets {
        if !t.path.exists() {
            continue;
        }
        let mut cfg = ScanConfig::new(t.path.clone());
        cfg.max_depth = 0; // 只需合计体积
        let (tree, _) = scan(cfg);
        let path_str = t.path.to_string_lossy().into_owned();
        rows.push((hash_path(&t.path), path_str, tree.size_bytes));
    }

    if rows.is_empty() {
        return 0;
    }
    let n = rows.len();
    if store::insert_batch(&mut conn, taken_at, &rows).is_err() {
        return 0;
    }

    // 保留策略：48h 前降采样为天级，90d 前直接删。
    let daily_before = taken_at - 48 * 3600;
    let hard_limit = taken_at - 90 * 86400;
    let _ = store::prune(&mut conn, daily_before, hard_limit);

    n
}

/// 过去 N 秒内的增长归因（按增长量降序）。
///
/// 对每个有记录的目录，取窗口内最早与最晚点位求差。窗口内不足两点则跳过。
pub fn growth_since(db: &Path, window_secs: i64) -> Vec<GrowthEntry> {
    let conn = match store::open(db) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let until = now_secs();
    let since = until - window_secs;

    let hashes = store::all_path_hashes(&conn).unwrap_or_default();
    let mut out = Vec::new();
    for h in hashes {
        if let Ok(Some((early, late))) = store::bounds_in_window(&conn, h, since, until) {
            if late.taken_at <= early.taken_at {
                continue; // 窗口内只有一个点，无法算增长
            }
            let path = store::path_of(&conn, h).unwrap_or_default().unwrap_or_default();
            out.push(GrowthEntry {
                path,
                old_size: early.size_bytes,
                new_size: late.size_bytes,
            });
        }
    }
    out.sort_by(|a, b| b.delta().cmp(&a.delta()));
    out
}

/// 最近 1 小时（短窗）增长：对每个关注目录做一次**实时重扫**，与最接近
/// `now - window` 的历史点位相减。避免"整点相减"的相位误差。
pub fn growth_recent_live(db: &Path, targets: &[WatchTarget], window_secs: i64) -> Vec<GrowthEntry> {
    let conn = match store::open(db) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let baseline_at = now_secs() - window_secs;
    let mut out = Vec::new();

    for t in targets {
        if !t.path.exists() {
            continue;
        }
        let h = hash_path(&t.path);
        let base = match store::nearest(&conn, h, baseline_at) {
            Ok(Some(row)) => row.size_bytes,
            _ => continue, // 没有历史基准，跳过
        };
        let mut cfg = ScanConfig::new(t.path.clone());
        cfg.max_depth = 0;
        let (tree, _) = scan(cfg);
        out.push(GrowthEntry {
            path: t.path.to_string_lossy().into_owned(),
            old_size: base,
            new_size: tree.size_bytes,
        });
    }
    out.sort_by(|a, b| b.delta().cmp(&a.delta()));
    out
}

/// 读取某目录最近一次快照的体积（清理预览提速用）。
/// 返回 (size, taken_at)；无记录返回 None。
pub fn cached_size(db: &Path, path: &Path) -> Option<(u64, i64)> {
    let conn = store::open(db).ok()?;
    let row = store::latest(&conn, hash_path(path)).ok()??;
    Some((row.size_bytes, row.taken_at))
}

// ===== 磁盘浏览器跨启动缓存 =====

/// 最多持久化的父目录数与单层条目数。两者共同约束 SQLite 与首屏读取成本。
const BROWSER_CACHE_MAX_PARENTS: usize = 32;
const BROWSER_CACHE_MAX_ENTRIES: usize = 4096;

/// 把一次**完整**目录列举原子写入默认 SQLite。只存元数据，不存文件内容。
/// 取消/不完整扫描不得调用本函数。
pub fn store_browser_listing(parent: &Path, entries: &[DirEntry]) -> bool {
    let db = match default_db_path() {
        Some(p) => p,
        None => return false,
    };
    let mut conn = match store::open(&db) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let parent_hash = hash_path(parent);

    // 异常宽目录不持久化，确保重启首屏读取与 SQLite 大小有硬上限。
    if entries.len() > BROWSER_CACHE_MAX_ENTRIES {
        let _ = store::delete_browser_listings(&mut conn, &[parent_hash]);
        return false;
    }

    let rows: Vec<(i64, store::BrowserListingRow)> = entries
        .iter()
        .map(|entry| {
            (
                hash_path(&entry.path),
                store::BrowserListingRow {
                    path: entry.path.to_string_lossy().into_owned(),
                    is_dir: entry.is_dir,
                    size_bytes: entry.size_bytes,
                    file_count: entry.file_count,
                    modified_secs: entry.modified_secs,
                    category: entry.category.code(),
                },
            )
        })
        .collect();
    store::replace_browser_listing(
        &mut conn,
        parent_hash,
        &parent.to_string_lossy(),
        now_secs(),
        &rows,
        BROWSER_CACHE_MAX_PARENTS,
    )
    .is_ok()
}

/// 从默认 SQLite 读取某目录最近一次完整列举；支持空目录缓存。
pub fn cached_browser_listing(parent: &Path) -> Option<(Vec<DirEntry>, i64)> {
    let db = default_db_path()?;
    let conn = store::open(&db).ok()?;
    let (taken_at, rows) = store::browser_listing(&conn, hash_path(parent)).ok()??;
    let entries = rows
        .into_iter()
        .map(|row| DirEntry {
            path: PathBuf::from(row.path),
            is_dir: row.is_dir,
            size_bytes: row.size_bytes,
            file_count: row.file_count,
            modified_secs: row.modified_secs,
            category: Category::from_code(row.category),
        })
        .collect();
    Some((entries, taken_at))
}

/// 删除后失效与目标相关的浏览器缓存：目标自身、后代及祖先目录合计都会变化。
pub fn invalidate_browser_cache_related(path: &Path) {
    let db = match default_db_path() {
        Some(p) => p,
        None => return,
    };
    let mut conn = match store::open(&db) {
        Ok(c) => c,
        Err(_) => return,
    };
    let parents = match store::browser_cached_parents(&conn) {
        Ok(v) => v,
        Err(_) => return,
    };
    let hashes: Vec<i64> = parents
        .into_iter()
        .filter_map(|(hash, cached)| {
            let cached = PathBuf::from(cached);
            if cached == path || cached.starts_with(path) || path.starts_with(&cached) {
                Some(hash)
            } else {
                None
            }
        })
        .collect();
    let _ = store::delete_browser_listings(&mut conn, &hashes);
}

/// 关注目录集合 = rules 已注册来源里、本机存在的那些。
/// 这让快照采集与清理来源天然对齐（同一批目录）。
pub fn watch_targets_from_rules() -> Vec<WatchTarget> {
    let home = match std::env::var_os("HOME") {
        Some(h) => PathBuf::from(h),
        None => return Vec::new(),
    };
    crate::rules::known_sources()
        .iter()
        .map(|r| r.resolve(&home))
        .filter(|p| p.exists())
        .map(|path| WatchTarget { path })
        .collect()
}

/// 便捷：对 rules 来源采集一次快照（默认库）。返回记录目录数。
pub fn record_sources() -> usize {
    let db = match default_db_path() {
        Some(p) => p,
        None => return 0,
    };
    record(&db, &watch_targets_from_rules())
}

// ===== 定时采集调度（决策收敛在 Rust） =====

/// 采集心跳的默认间隔（秒）：约 1 小时基线（见 §4.6 采样策略）。
const TICK_INTERVAL_SECS: i64 = 3600;

/// 突发补采的最小间隔（秒）：10 分钟。FSEvents 可能在短时间内连发大量事件
/// （如一次大构建），突发补采用比基线短得多、但仍显著大于事件频率的节流，
/// 既能抓住"整点采样会漏掉的尖峰"，又不会每几秒就猛扫一遍拖慢机器。
const BURST_MIN_INTERVAL_SECS: i64 = 600;

/// 一次调度触发的来源。Swift 侧调度器传入，决定间隔/压力的豁免规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickReason {
    /// 定时心跳（每小时基线）。
    Heartbeat,
    /// App 启动补采（填补关机/退出期间的空档）。
    Launch,
    /// 系统唤醒补采（睡眠期间心跳被挂起，唤醒后追平）。
    Wake,
    /// 用户手动采集（意图明确，跳过所有节流）。
    Manual,
    /// FSEvents 突发补采（关注目录短时间大幅变化，抓整点会漏掉的尖峰）。
    Burst,
}

impl TickReason {
    /// 从 FFI 稳定编码解析：0=心跳,1=启动,2=唤醒,3=手动,4=突发。未知回退为心跳（最保守）。
    pub fn from_code(code: u32) -> Self {
        match code {
            1 => TickReason::Launch,
            2 => TickReason::Wake,
            3 => TickReason::Manual,
            4 => TickReason::Burst,
            _ => TickReason::Heartbeat,
        }
    }

    /// 该来源采集的最小间隔（秒）：突发用短间隔（更灵敏），其余用基线（约 1h）。
    /// 手动来源在 `decide` 里直接豁免间隔，这里返回什么都不影响。
    fn min_interval_secs(self) -> i64 {
        match self {
            TickReason::Burst => BURST_MIN_INTERVAL_SECS,
            _ => TICK_INTERVAL_SECS,
        }
    }
}

/// 跳过采集的原因（未跳过为 `None`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// 未跳过（已执行采集）。
    None,
    /// 距上次采集不足间隔（节流）。
    IntervalNotElapsed,
    /// 内存压力紧急，让路给用户。
    MemoryPressure,
}

impl SkipReason {
    /// FFI 稳定编码：0=未跳过,1=间隔未到,2=内存压力。
    pub fn code(self) -> u32 {
        match self {
            SkipReason::None => 0,
            SkipReason::IntervalNotElapsed => 1,
            SkipReason::MemoryPressure => 2,
        }
    }
}

/// 一次调度决策的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickOutcome {
    /// 是否真的执行了采集。
    pub did_record: bool,
    /// 采集记录的目录数（未采集为 0）。
    pub recorded: usize,
    /// 跳过原因（未跳过为 `SkipReason::None`）。
    pub skip_reason: SkipReason,
}

impl TickOutcome {
    fn skipped(reason: SkipReason) -> Self {
        TickOutcome { did_record: false, recorded: 0, skip_reason: reason }
    }
}

/// 纯决策：给定"上次采集时间 / 当前时间 / 间隔 / 内存压力 / 触发来源"，
/// 判断是否应采集。无副作用，便于穷举单测。
///
/// 规则：
/// - 间隔未到 → 跳过（手动来源不受间隔约束）；
/// - 内存压力紧急 → 跳过（手动/启动豁免，用户意图或首采优先）；
/// - 否则采集。
fn decide(
    reason: TickReason,
    last_taken_at: Option<i64>,
    now: i64,
    interval_secs: i64,
    pressure: Pressure,
) -> Option<SkipReason> {
    let manual = reason == TickReason::Manual;
    let exempt_pressure = manual || reason == TickReason::Launch;

    // 1) 间隔检查：手动采集直接跳过此约束。
    if !manual {
        if let Some(last) = last_taken_at {
            if now - last < interval_secs {
                return Some(SkipReason::IntervalNotElapsed);
            }
        }
    }

    // 2) 内存压力：紧急时让路（手动/启动豁免）。
    if pressure == Pressure::Urgent && !exempt_pressure {
        return Some(SkipReason::MemoryPressure);
    }

    None
}

/// 调度心跳：决策是否采集，若采集则对 rules 来源采一次快照（默认库）。
///
/// 决策逻辑全在 Rust（见 `decide`）：读最近采集时间与当前内存压力，按触发
/// 来源决定。Swift 侧只负责在合适时机敲一下本函数（心跳/启动/唤醒/手动）。
pub fn tick(reason: TickReason) -> TickOutcome {
    let db = match default_db_path() {
        Some(p) => p,
        None => return TickOutcome::skipped(SkipReason::None),
    };
    tick_in(&db, reason, &watch_targets_from_rules())
}

/// `tick` 的可注入版本（库路径 + 目标可控，测试用）。
fn tick_in(db: &Path, reason: TickReason, targets: &[WatchTarget]) -> TickOutcome {
    let last = store::open(db)
        .ok()
        .and_then(|conn| store::latest_taken_at(&conn).ok().flatten());
    let pressure = MemoryOverview::capture().pressure;

    // 间隔按来源选取：突发用短间隔（更灵敏），其余用基线。
    let interval = reason.min_interval_secs();
    if let Some(skip) = decide(reason, last, now_secs(), interval, pressure) {
        return TickOutcome::skipped(skip);
    }

    let n = record(db, targets);
    TickOutcome { did_record: n > 0, recorded: n, skip_reason: SkipReason::None }
}
