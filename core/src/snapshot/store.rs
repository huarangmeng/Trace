//! SQLite 存取层：建表 + 插入 + 查询。所有 SQL 收敛在此。
//!
//! 表设计（见 docs/technical-design.md §4.6）：只存元数据，不存文件内容。
//! - dir_snapshot：目录体积随时间的点位（path 用 hash 存，降体积/隐私）。
//! - path_dict：path_hash -> 真实路径的本机映射（仅本机，便于展示）。
//! - browser_listing_*：磁盘浏览器最近一次完整目录列表（跨启动首屏缓存）。

use rusqlite::{params, Connection, Result};
use std::path::Path;
use std::time::Duration;

/// 一条目录快照点位。
#[derive(Debug, Clone)]
pub struct SnapshotRow {
    pub size_bytes: u64,
    pub taken_at: i64,
}

/// 磁盘浏览器缓存中的一个直接子项（纯元数据，不含文件内容）。
#[derive(Debug, Clone)]
pub struct BrowserListingRow {
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub file_count: u64,
    pub modified_secs: u64,
    pub category: u32,
}

/// 打开（或创建）快照库并确保 schema 就位。
pub fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    init_schema(&conn)?;
    Ok(conn)
}

/// 打开内存库（测试用）。
#[cfg(test)]
pub fn open_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.busy_timeout(Duration::from_secs(2))?;
    init_schema(&conn)?;
    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS dir_snapshot (
            id         INTEGER PRIMARY KEY,
            path_hash  INTEGER NOT NULL,
            size_bytes INTEGER NOT NULL,
            taken_at   INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_snap_path_time
            ON dir_snapshot(path_hash, taken_at);

        CREATE TABLE IF NOT EXISTS path_dict (
            path_hash INTEGER PRIMARY KEY,
            path      TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS browser_listing_meta (
            parent_hash INTEGER PRIMARY KEY,
            taken_at    INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS browser_listing_cache (
            parent_hash   INTEGER NOT NULL,
            child_hash    INTEGER NOT NULL,
            is_dir        INTEGER NOT NULL,
            size_bytes    INTEGER NOT NULL,
            file_count    INTEGER NOT NULL,
            modified_secs INTEGER NOT NULL,
            category      INTEGER NOT NULL,
            PRIMARY KEY(parent_hash, child_hash)
        );
        CREATE INDEX IF NOT EXISTS idx_browser_listing_parent
            ON browser_listing_cache(parent_hash);
        ",
    )
}

/// 记录一批目录体积点位（同一 taken_at）。同时补全 path_dict 映射。
pub fn insert_batch(
    conn: &mut Connection,
    taken_at: i64,
    rows: &[(i64, String, u64)], // (path_hash, path, size)
) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut snap = tx.prepare(
            "INSERT INTO dir_snapshot(path_hash, size_bytes, taken_at) VALUES (?1, ?2, ?3)",
        )?;
        let mut dict = tx.prepare(
            "INSERT OR IGNORE INTO path_dict(path_hash, path) VALUES (?1, ?2)",
        )?;
        for (hash, path, size) in rows {
            snap.execute(params![hash, *size as i64, taken_at])?;
            dict.execute(params![hash, path])?;
        }
    }
    tx.commit()
}

/// 原子替换某目录最近一次完整浏览器列表，并按 LRU 时间保留最多 `max_parents`
/// 个父目录。`rows` 可为空（空目录仍由 meta 表表示“缓存存在”）。
pub fn replace_browser_listing(
    conn: &mut Connection,
    parent_hash: i64,
    parent_path: &str,
    taken_at: i64,
    rows: &[(i64, BrowserListingRow)],
    max_parents: usize,
) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO path_dict(path_hash, path) VALUES (?1, ?2)
         ON CONFLICT(path_hash) DO UPDATE SET path=excluded.path",
        params![parent_hash, parent_path],
    )?;
    tx.execute(
        "DELETE FROM browser_listing_cache WHERE parent_hash=?1",
        params![parent_hash],
    )?;
    {
        let mut dict = tx.prepare(
            "INSERT INTO path_dict(path_hash, path) VALUES (?1, ?2)
             ON CONFLICT(path_hash) DO UPDATE SET path=excluded.path",
        )?;
        let mut item = tx.prepare(
            "INSERT INTO browser_listing_cache(
                parent_hash, child_hash, is_dir, size_bytes, file_count,
                modified_secs, category
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for (child_hash, row) in rows {
            dict.execute(params![child_hash, row.path])?;
            item.execute(params![
                parent_hash,
                child_hash,
                row.is_dir as i64,
                row.size_bytes as i64,
                row.file_count as i64,
                row.modified_secs as i64,
                row.category as i64,
            ])?;
        }
    }
    tx.execute(
        "INSERT INTO browser_listing_meta(parent_hash, taken_at) VALUES (?1, ?2)
         ON CONFLICT(parent_hash) DO UPDATE SET taken_at=excluded.taken_at",
        params![parent_hash, taken_at],
    )?;

    // 按最近刷新时间保留有限父目录；先删 meta，再清理孤儿明细。
    tx.execute(
        "DELETE FROM browser_listing_meta
         WHERE parent_hash NOT IN (
             SELECT parent_hash FROM browser_listing_meta
             ORDER BY taken_at DESC LIMIT ?1
         )",
        params![max_parents as i64],
    )?;
    tx.execute(
        "DELETE FROM browser_listing_cache
         WHERE parent_hash NOT IN (SELECT parent_hash FROM browser_listing_meta)",
        [],
    )?;
    tx.commit()
}

/// 读取某目录最近一次完整浏览器列表。无 meta 返回 None；空目录返回 Some(empty)。
pub fn browser_listing(
    conn: &Connection,
    parent_hash: i64,
) -> Result<Option<(i64, Vec<BrowserListingRow>)>> {
    let taken_at = match conn
        .query_row(
            "SELECT taken_at FROM browser_listing_meta WHERE parent_hash=?1",
            params![parent_hash],
            |r| r.get::<_, i64>(0),
        )
        .ok()
    {
        Some(v) => v,
        None => return Ok(None),
    };

    let mut stmt = conn.prepare(
        "SELECT d.path, c.is_dir, c.size_bytes, c.file_count,
                c.modified_secs, c.category
         FROM browser_listing_cache c
         JOIN path_dict d ON d.path_hash = c.child_hash
         WHERE c.parent_hash=?1
         ORDER BY d.path ASC",
    )?;
    let rows = stmt.query_map(params![parent_hash], |r| {
        Ok(BrowserListingRow {
            path: r.get(0)?,
            is_dir: r.get::<_, i64>(1)? != 0,
            size_bytes: r.get::<_, i64>(2)? as u64,
            file_count: r.get::<_, i64>(3)? as u64,
            modified_secs: r.get::<_, i64>(4)? as u64,
            category: r.get::<_, i64>(5)? as u32,
        })
    })?;
    Ok(Some((taken_at, rows.collect::<Result<Vec<_>>>()?)))
}

/// 全部已缓存父目录的 (hash, path)，用于删除后按路径关系失效。
pub fn browser_cached_parents(conn: &Connection) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare(
        "SELECT m.parent_hash, d.path
         FROM browser_listing_meta m
         JOIN path_dict d ON d.path_hash = m.parent_hash",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// 删除指定父目录 hash 的浏览器缓存。
pub fn delete_browser_listings(conn: &mut Connection, parent_hashes: &[i64]) -> Result<()> {
    let tx = conn.transaction()?;
    for hash in parent_hashes {
        tx.execute(
            "DELETE FROM browser_listing_cache WHERE parent_hash=?1",
            params![hash],
        )?;
        tx.execute(
            "DELETE FROM browser_listing_meta WHERE parent_hash=?1",
            params![hash],
        )?;
    }
    tx.commit()
}

/// 取某 path_hash 在 [since, until] 内最早与最晚的两个点位（用于窗口内增长）。
pub fn bounds_in_window(
    conn: &Connection,
    path_hash: i64,
    since: i64,
    until: i64,
) -> Result<Option<(SnapshotRow, SnapshotRow)>> {
    let earliest = conn
        .query_row(
            "SELECT size_bytes, taken_at FROM dir_snapshot
             WHERE path_hash=?1 AND taken_at BETWEEN ?2 AND ?3
             ORDER BY taken_at ASC LIMIT 1",
            params![path_hash, since, until],
            row_to_snapshot,
        )
        .ok();
    let latest = conn
        .query_row(
            "SELECT size_bytes, taken_at FROM dir_snapshot
             WHERE path_hash=?1 AND taken_at BETWEEN ?2 AND ?3
             ORDER BY taken_at DESC LIMIT 1",
            params![path_hash, since, until],
            row_to_snapshot,
        )
        .ok();
    match (earliest, latest) {
        (Some(e), Some(l)) => Ok(Some((e, l))),
        _ => Ok(None),
    }
}

/// 取某 path_hash 最接近某时刻的点位（用于"最近 1 小时"的基准）。
pub fn nearest(conn: &Connection, path_hash: i64, at: i64) -> Result<Option<SnapshotRow>> {
    Ok(conn
        .query_row(
            "SELECT size_bytes, taken_at FROM dir_snapshot
             WHERE path_hash=?1
             ORDER BY ABS(taken_at - ?2) ASC LIMIT 1",
            params![path_hash, at],
            row_to_snapshot,
        )
        .ok())
}

/// 取某 path_hash 最新一条点位（用于清理预览缓存）。
pub fn latest(conn: &Connection, path_hash: i64) -> Result<Option<SnapshotRow>> {
    Ok(conn
        .query_row(
            "SELECT size_bytes, taken_at FROM dir_snapshot
             WHERE path_hash=?1 ORDER BY taken_at DESC LIMIT 1",
            params![path_hash],
            row_to_snapshot,
        )
        .ok())
}

/// 全部有记录的 path_hash（去重）。
pub fn all_path_hashes(conn: &Connection) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT DISTINCT path_hash FROM dir_snapshot")?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    rows.collect()
}

/// path_hash -> 真实路径。
pub fn path_of(conn: &Connection, path_hash: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT path FROM path_dict WHERE path_hash=?1",
            params![path_hash],
            |r| r.get::<_, String>(0),
        )
        .ok())
}

/// 全表最近一次采集时间（所有 path 的 max taken_at）。用于调度判断距上次多久。
/// 空库返回 None。
pub fn latest_taken_at(conn: &Connection) -> Result<Option<i64>> {
    // MAX 在空表返回 NULL，用 Option 承接。
    conn.query_row(
        "SELECT MAX(taken_at) FROM dir_snapshot",
        [],
        |r| r.get::<_, Option<i64>>(0),
    )
}

/// 保留/降采样：
/// - 早于 `daily_before`（如 now-48h）的点位，每个 path_hash 每天只留最新一条；
/// - 早于 `hard_limit`（如 now-90d）的点位直接删除。
pub fn prune(conn: &mut Connection, daily_before: i64, hard_limit: i64) -> Result<()> {
    let tx = conn.transaction()?;
    // 硬上限：太老的直接删。
    tx.execute(
        "DELETE FROM dir_snapshot WHERE taken_at < ?1",
        params![hard_limit],
    )?;
    // 降采样：early 区间内，同 (path_hash, day) 只保留 taken_at 最大的一条。
    tx.execute(
        "DELETE FROM dir_snapshot
         WHERE taken_at < ?1
           AND id NOT IN (
             SELECT MAX(id) FROM dir_snapshot
             WHERE taken_at < ?1
             GROUP BY path_hash, CAST(taken_at / 86400 AS INTEGER)
           )",
        params![daily_before],
    )?;
    tx.commit()
}

fn row_to_snapshot(r: &rusqlite::Row) -> Result<SnapshotRow> {
    Ok(SnapshotRow {
        size_bytes: r.get::<_, i64>(0)? as u64,
        taken_at: r.get(1)?,
    })
}
