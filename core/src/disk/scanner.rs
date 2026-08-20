//! 磁盘扫描器：基于 `walk_parallel` 的并行遍历，汇聚到单聚合器。
//!
//! 低内存硬指标：遍历由 `walk` 模块提供（有界通道背压 + 并行 worker）；
//! 本模块只做单线程消费——`(dev, inode)` 全局去重 + 目录级聚合。
//! 去重在单消费者内进行，保证 hardlink/clone 只计一次，不因并行而重复或漏算。

use std::collections::HashSet;

use super::model::{Aggregator, DirNode, ScanConfig, ScanStats};
use super::walk::{walk_parallel, WalkEvent};

/// 同步扫描：阻塞直到完成，返回目录级聚合树 + 统计。
pub fn scan(config: ScanConfig) -> (DirNode, ScanStats) {
    let mut agg = Aggregator::new(config.root.clone(), config.max_depth);
    let mut seen: HashSet<(u64, u64)> = HashSet::new();

    walk_parallel(&config, |event| match event {
        WalkEvent::Dir => agg.note_dir(),
        WalkEvent::Error => agg.note_error(),
        WalkEvent::File {
            path,
            size,
            dev,
            ino,
        } => {
            // (dev, inode) 去重：hardlink/clone 的第二次及以后不再计体积。
            // ino==0 视为无法去重（极少见），保守计入。
            if ino != 0 && !seen.insert((dev, ino)) {
                agg.note_deduped();
            } else {
                agg.add_file(&path, size);
            }
        }
    });

    agg.into_tree()
}
