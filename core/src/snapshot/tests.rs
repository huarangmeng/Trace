//! snapshot 单测：store 存取 + 增长归因 + 保留/降采样。用临时库文件。

use super::store;
use super::{growth_since, hash_path, record, WatchTarget};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "trace-snap-test-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&p).unwrap();
    p
}

fn write_file(path: &std::path::Path, bytes: usize) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = fs::File::create(path).unwrap();
    f.write_all(&vec![b'x'; bytes]).unwrap();
}

#[test]
fn hash_is_stable_and_path_specific() {
    let a = hash_path(std::path::Path::new("/Users/x/.gradle"));
    let b = hash_path(std::path::Path::new("/Users/x/.gradle"));
    let c = hash_path(std::path::Path::new("/Users/x/.npm"));
    assert_eq!(a, b, "同路径 hash 必须稳定");
    assert_ne!(a, c, "不同路径 hash 应不同");
}

#[test]
fn store_insert_and_bounds() {
    let mut conn = store::open_in_memory().unwrap();
    let h = 42i64;
    // 两个时间点：t=1000 size=100，t=2000 size=300。
    store::insert_batch(&mut conn, 1000, &[(h, "/p".into(), 100)]).unwrap();
    store::insert_batch(&mut conn, 2000, &[(h, "/p".into(), 300)]).unwrap();

    let (early, late) = store::bounds_in_window(&conn, h, 0, 3000).unwrap().unwrap();
    assert_eq!(early.size_bytes, 100);
    assert_eq!(late.size_bytes, 300);

    // nearest 到 1100 应取 t=1000。
    let n = store::nearest(&conn, h, 1100).unwrap().unwrap();
    assert_eq!(n.taken_at, 1000);

    // latest 应为 t=2000。
    assert_eq!(store::latest(&conn, h).unwrap().unwrap().size_bytes, 300);
    assert_eq!(store::path_of(&conn, h).unwrap().as_deref(), Some("/p"));
}

#[test]
fn record_and_growth_over_dirs() {
    let root = temp_dir("record");
    let db = root.join("snap.db");
    let target_dir = root.join("cache");
    write_file(&target_dir.join("a.bin"), 1000);

    let targets = vec![WatchTarget { path: target_dir.clone() }];

    // 先播一个"半小时前"的较小历史点位（真实中来自更早的定时采集）。
    {
        let mut conn = store::open(&db).unwrap();
        let older = super::now_secs_for_test() - 1800;
        store::insert_batch(
            &mut conn,
            older,
            &[(hash_path(&target_dir), target_dir.to_string_lossy().into(), 1000)],
        )
        .unwrap();
    }

    // 目录增长后，现在采集一次（新点位，时间戳与历史不同）。
    write_file(&target_dir.join("b.bin"), 5000);
    let n = record(&db, &targets);
    assert_eq!(n, 1);

    // 过去一小时的增长应包含该目录，且 new > old。
    let growth = growth_since(&db, 3600);
    let entry = growth
        .iter()
        .find(|e| e.path == target_dir.to_string_lossy())
        .expect("应能归因到该目录");
    assert!(entry.new_size > entry.old_size, "应报告增长");
    assert!(entry.delta() > 0);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn prune_downsamples_old_points() {
    let mut conn = store::open_in_memory().unwrap();
    let h = 7i64;
    // 同一天(day0)内三个老点位（都早于 daily_before），应只留最新一条。
    store::insert_batch(&mut conn, 100, &[(h, "/p".into(), 1)]).unwrap();
    store::insert_batch(&mut conn, 200, &[(h, "/p".into(), 2)]).unwrap();
    store::insert_batch(&mut conn, 300, &[(h, "/p".into(), 3)]).unwrap();
    // 一个近点位（晚于 daily_before），应保留。
    store::insert_batch(&mut conn, 100_000, &[(h, "/p".into(), 9)]).unwrap();

    // daily_before=1000（前三个是"老点"），hard_limit=0（不硬删）。
    store::prune(&mut conn, 1000, 0).unwrap();

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM dir_snapshot", [], |r| r.get(0))
        .unwrap();
    // 老点位降采样到 1 条 + 近点位 1 条 = 2。
    assert_eq!(count, 2, "同日老点位应降采样为一条，近点位保留");

    fs::remove_dir_all(std::path::Path::new("/nonexistent")).ok();
}
