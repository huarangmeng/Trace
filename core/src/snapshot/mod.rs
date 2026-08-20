//! 历史快照（SQLite）。只记录 `path hash + size + timestamp`，不记录文件内容。
//!
//! 采集策略（见 docs/technical-design.md §4.6，已锁定）：
//! 每小时基线 + FSEvents 突发补采 + 唤醒/启动补采 + 手动采集。
//! 采集期铁律：复用 streaming + bounded channel 保持几十 MB 内存上限；
//! 低优先级后台线程 + 低 I/O QoS，不拖慢用户机器；内存压力高时降速或跳过。
//!
//! 查询：过去 N 天增长 = 同 path_hash 时间窗两端 size 差；
//! 最近 1 小时用"实时重扫 vs 最接近的快照"相减，避免整点相位偏差。
//! 保留：近 48h 小时级，更早降采样为天级。

mod store;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::disk::{scan, ScanConfig};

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
