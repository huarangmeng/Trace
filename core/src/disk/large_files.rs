//! 大文件识别：流式遍历 + 有界 top-N 最小堆。
//!
//! 低内存硬指标：只保留最大的 N 个文件（默认按需），内存与 N 相关、
//! **与文件总数无关**。用最小堆（`BinaryHeap<Reverse<..>>`）维护 top-N：
//! 堆满且新文件比堆顶（当前第 N 大里最小的）还小则直接丢弃。
//!
//! `(dev,ino)` 去重：hardlink/clone 只算一次，避免同一文件多路径重复上榜。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::path::PathBuf;

use super::model::ScanConfig;
use super::walk::{walk_parallel, WalkEvent};

/// 一个大文件条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LargeFile {
    pub path: PathBuf,
    pub size_bytes: u64,
}

/// 堆内元素：以 size 为序（Reverse 使 BinaryHeap 变最小堆）。
/// path 参与 Ord 只为在 size 相等时保持全序（BinaryHeap 需要 Ord）。
#[derive(PartialEq, Eq)]
struct HeapItem {
    size: u64,
    path: PathBuf,
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.size
            .cmp(&other.size)
            .then_with(|| self.path.cmp(&other.path))
    }
}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// 找出 `config.root` 下最大的 `top_n` 个文件（size >= min_size）。
/// 返回按体积降序排列的列表。
pub fn find_large_files(config: &ScanConfig, top_n: usize, min_size: u64) -> Vec<LargeFile> {
    // 最小堆：堆顶是当前 top-N 中最小的。堆容量恒 <= top_n。
    let mut heap: BinaryHeap<Reverse<HeapItem>> = BinaryHeap::new();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();

    if top_n == 0 {
        return Vec::new();
    }

    walk_parallel(config, |event| {
        if let WalkEvent::File {
            path,
            size,
            dev,
            ino,
            nlink,
        } = event
        {
            if size < min_size {
                return;
            }
            // 同一 inode 只上榜一次（hardlink/clone）；只记忆 nlink>1 者（低内存）。
            if ino != 0 && nlink > 1 && !seen.insert((dev, ino)) {
                return;
            }
            if heap.len() < top_n {
                heap.push(Reverse(HeapItem { size, path }));
            } else if let Some(Reverse(min)) = heap.peek() {
                // 只有比当前第 N 大还大才替换，保持有界。
                if size > min.size {
                    heap.pop();
                    heap.push(Reverse(HeapItem { size, path }));
                }
            }
        }
    });

    // 堆导出后按体积降序。
    let mut out: Vec<LargeFile> = heap
        .into_iter()
        .map(|Reverse(it)| LargeFile {
            path: it.path,
            size_bytes: it.size,
        })
        .collect();
    out.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    out
}
