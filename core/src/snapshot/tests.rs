//! snapshot 单测：store 存取 + 增长归因 + 保留/降采样 + 调度决策。用临时库文件。

use super::store;
use super::{
    decide, growth_since, hash_path, record, tick_in, SkipReason, TickReason, WatchTarget,
};
use crate::memory::Pressure;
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
fn browser_listing_cache_roundtrips_and_preserves_empty() {
    let mut conn = store::open_in_memory().unwrap();
    let rows = vec![
        (
            11,
            store::BrowserListingRow {
                path: "/home/A".into(),
                is_dir: true,
                size_bytes: 1234,
                file_count: 7,
                modified_secs: 99,
                category: 3,
            },
        ),
        (
            12,
            store::BrowserListingRow {
                path: "/home/file.txt".into(),
                is_dir: false,
                size_bytes: 4096,
                file_count: 1,
                modified_secs: 100,
                category: 5,
            },
        ),
    ];
    store::replace_browser_listing(&mut conn, 10, "/home", 1000, &rows, 32).unwrap();

    let (taken_at, loaded) = store::browser_listing(&conn, 10).unwrap().unwrap();
    assert_eq!(taken_at, 1000);
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].path, "/home/A");
    assert_eq!(loaded[0].size_bytes, 1234);
    assert!(loaded[0].is_dir);
    assert_eq!(loaded[1].path, "/home/file.txt");
    assert_eq!(loaded[1].category, 5);

    // 空目录也必须能区分“已有完整空缓存”和“从未缓存”。
    store::replace_browser_listing(&mut conn, 20, "/empty", 2000, &[], 32).unwrap();
    let (empty_at, empty) = store::browser_listing(&conn, 20).unwrap().unwrap();
    assert_eq!(empty_at, 2000);
    assert!(empty.is_empty());
    assert!(store::browser_listing(&conn, 999).unwrap().is_none());
}

#[test]
fn browser_listing_cache_prunes_and_deletes() {
    let mut conn = store::open_in_memory().unwrap();
    let row = |path: &str| {
        vec![(
            hash_path(std::path::Path::new(path)),
            store::BrowserListingRow {
                path: path.into(),
                is_dir: true,
                size_bytes: 1,
                file_count: 1,
                modified_secs: 1,
                category: 0,
            },
        )]
    };

    store::replace_browser_listing(&mut conn, 1, "/p1", 100, &row("/p1/a"), 2).unwrap();
    store::replace_browser_listing(&mut conn, 2, "/p2", 200, &row("/p2/a"), 2).unwrap();
    store::replace_browser_listing(&mut conn, 3, "/p3", 300, &row("/p3/a"), 2).unwrap();

    assert!(store::browser_listing(&conn, 1).unwrap().is_none());
    assert!(store::browser_listing(&conn, 2).unwrap().is_some());
    assert!(store::browser_listing(&conn, 3).unwrap().is_some());

    store::delete_browser_listings(&mut conn, &[2]).unwrap();
    assert!(store::browser_listing(&conn, 2).unwrap().is_none());
    assert!(store::browser_listing(&conn, 3).unwrap().is_some());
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

// ===== 调度决策（纯函数 decide + tick_in 集成） =====

const HOUR: i64 = 3600;

#[test]
fn decide_first_ever_records() {
    // 空库（无 last），任意来源、任意压力（非紧急）→ 采集。
    assert_eq!(
        decide(TickReason::Heartbeat, None, 10_000, HOUR, Pressure::Normal),
        None,
        "从未采集过应立即采集"
    );
    assert_eq!(
        decide(TickReason::Launch, None, 10_000, HOUR, Pressure::Normal),
        None
    );
}

#[test]
fn decide_throttles_when_interval_not_elapsed() {
    // 距上次仅 10 分钟（< 1h），心跳/唤醒应节流跳过。
    let last = Some(10_000);
    let now = 10_000 + 600;
    assert_eq!(
        decide(TickReason::Heartbeat, last, now, HOUR, Pressure::Normal),
        Some(SkipReason::IntervalNotElapsed)
    );
    assert_eq!(
        decide(TickReason::Wake, last, now, HOUR, Pressure::Normal),
        Some(SkipReason::IntervalNotElapsed)
    );
}

#[test]
fn decide_records_after_interval_elapsed() {
    // 距上次已超过 1h，心跳应采集。
    let last = Some(10_000);
    let now = 10_000 + HOUR + 1;
    assert_eq!(
        decide(TickReason::Heartbeat, last, now, HOUR, Pressure::Normal),
        None
    );
}

#[test]
fn decide_manual_ignores_interval() {
    // 手动采集不受间隔约束：刚采过也允许再采。
    let last = Some(10_000);
    let now = 10_000 + 60;
    assert_eq!(
        decide(TickReason::Manual, last, now, HOUR, Pressure::Normal),
        None,
        "手动采集应无视间隔节流"
    );
}

#[test]
fn decide_urgent_pressure_skips_heartbeat_and_wake() {
    // 间隔已到但内存压力紧急：心跳/唤醒让路。
    let last = Some(0);
    let now = HOUR + 1;
    assert_eq!(
        decide(TickReason::Heartbeat, last, now, HOUR, Pressure::Urgent),
        Some(SkipReason::MemoryPressure)
    );
    assert_eq!(
        decide(TickReason::Wake, last, now, HOUR, Pressure::Urgent),
        Some(SkipReason::MemoryPressure)
    );
}

#[test]
fn decide_urgent_pressure_exempts_manual_and_launch() {
    // 手动/启动豁免内存压力：用户意图或首采优先。
    let last = Some(0);
    let now = HOUR + 1;
    assert_eq!(
        decide(TickReason::Manual, last, now, HOUR, Pressure::Urgent),
        None,
        "手动应豁免内存压力"
    );
    assert_eq!(
        decide(TickReason::Launch, last, now, HOUR, Pressure::Urgent),
        None,
        "启动补采应豁免内存压力"
    );
}

#[test]
fn decide_interval_takes_precedence_over_pressure() {
    // 间隔未到 + 压力紧急：先命中间隔节流（更省，无需评估压力）。
    let last = Some(10_000);
    let now = 10_000 + 60;
    assert_eq!(
        decide(TickReason::Heartbeat, last, now, HOUR, Pressure::Urgent),
        Some(SkipReason::IntervalNotElapsed)
    );
}

#[test]
fn decide_non_urgent_pressure_records() {
    // 警告/正常/未知压力不阻止采集（只有紧急才让路）。
    let last = Some(0);
    let now = HOUR + 1;
    for p in [Pressure::Normal, Pressure::Warning, Pressure::Unknown] {
        assert_eq!(
            decide(TickReason::Heartbeat, last, now, HOUR, p),
            None,
            "非紧急压力应照常采集"
        );
    }
}

#[test]
fn tick_in_records_then_throttles() {
    // 端到端：首次 tick 应采集；紧接着的心跳应因间隔未到而跳过。
    let root = temp_dir("tick");
    let db = root.join("snap.db");
    let target_dir = root.join("cache");
    write_file(&target_dir.join("a.bin"), 2000);
    let targets = vec![WatchTarget { path: target_dir.clone() }];

    // 首次：空库 → 采集（内存压力由真实系统读取，正常环境非紧急）。
    let first = tick_in(&db, TickReason::Launch, &targets);
    assert!(first.did_record, "首次应采集");
    assert_eq!(first.recorded, 1);
    assert_eq!(first.skip_reason, SkipReason::None);

    // 紧接着的心跳：距上次不足 1h → 节流跳过。
    let second = tick_in(&db, TickReason::Heartbeat, &targets);
    assert!(!second.did_record, "刚采过应跳过");
    assert_eq!(second.skip_reason, SkipReason::IntervalNotElapsed);

    // 手动：无视间隔 → 再次采集。
    let manual = tick_in(&db, TickReason::Manual, &targets);
    assert!(manual.did_record, "手动应无视间隔再次采集");
    assert_eq!(manual.skip_reason, SkipReason::None);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn tick_reason_from_code_roundtrip() {
    assert_eq!(TickReason::from_code(0), TickReason::Heartbeat);
    assert_eq!(TickReason::from_code(1), TickReason::Launch);
    assert_eq!(TickReason::from_code(2), TickReason::Wake);
    assert_eq!(TickReason::from_code(3), TickReason::Manual);
    assert_eq!(TickReason::from_code(4), TickReason::Burst);
    // 未知码回退为最保守的心跳。
    assert_eq!(TickReason::from_code(99), TickReason::Heartbeat);
}

#[test]
fn burst_uses_shorter_interval_than_baseline() {
    // 突发的最小间隔应显著短于基线（更灵敏），基线才是 1h。
    assert!(
        TickReason::Burst.min_interval_secs() < TickReason::Heartbeat.min_interval_secs(),
        "突发间隔应短于基线"
    );
    assert_eq!(TickReason::Heartbeat.min_interval_secs(), HOUR);
}

#[test]
fn burst_throttled_within_short_interval() {
    // 距上次仅 1 分钟（< 突发间隔）：突发也应节流跳过，避免边构建边猛扫。
    let last = Some(10_000);
    let now = 10_000 + 60;
    let interval = TickReason::Burst.min_interval_secs();
    assert_eq!(
        decide(TickReason::Burst, last, now, interval, Pressure::Normal),
        Some(SkipReason::IntervalNotElapsed)
    );
}

#[test]
fn burst_records_after_short_interval_but_within_baseline() {
    // 关键场景：距上次 20 分钟——基线心跳还没到点（<1h），但突发应能补拍，
    // 这正是"整点采样会漏掉的尖峰"被抓住的地方。
    let last = Some(10_000);
    let now = 10_000 + 20 * 60;
    // 突发用短间隔 → 采集。
    assert_eq!(
        decide(TickReason::Burst, last, now, TickReason::Burst.min_interval_secs(), Pressure::Normal),
        None,
        "20 分钟后突发应补拍"
    );
    // 同一时刻若按基线间隔判定则仍节流（对照，证明突发确实更灵敏）。
    assert_eq!(
        decide(TickReason::Heartbeat, last, now, HOUR, Pressure::Normal),
        Some(SkipReason::IntervalNotElapsed),
        "同一时刻基线心跳仍未到点"
    );
}

#[test]
fn burst_still_yields_to_urgent_pressure() {
    // 突发不豁免内存压力：紧急时仍让路（只有手动/启动豁免）。
    let last = Some(0);
    let now = TickReason::Burst.min_interval_secs() + 1;
    assert_eq!(
        decide(TickReason::Burst, last, now, TickReason::Burst.min_interval_secs(), Pressure::Urgent),
        Some(SkipReason::MemoryPressure)
    );
}
