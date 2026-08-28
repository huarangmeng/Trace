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

/// 大文件识别的默认参数：与"空间扫描"UI 请求一致，使浏览器遍历顺手算出的
/// top-N 缓存能直接服务空间扫描（见 disk::scan_cache）。
pub const DEFAULT_TOP_N: usize = 100;
pub const DEFAULT_MIN_SIZE: u64 = 100 * 1024 * 1024; // 100 MB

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

/// 有界 top-N 大文件收集器：内存与 N 相关、与文件总数无关（低内存硬指标）。
///
/// 抽出来让「磁盘浏览器的整子树遍历」与「空间扫描」共用同一套 top-N 逻辑——
/// 浏览某目录时的那趟遍历顺手喂给它，结果缓存后空间扫描可直接复用（方案 B：
/// 一次遍历，多个消费者）。调用方负责 `(dev,ino)` 去重后再 `offer`。
pub struct TopNCollector {
    top_n: usize,
    min_size: u64,
    heap: BinaryHeap<Reverse<HeapItem>>,
}

impl TopNCollector {
    pub fn new(top_n: usize, min_size: u64) -> Self {
        Self {
            top_n,
            min_size,
            heap: BinaryHeap::new(),
        }
    }

    /// 是否启用（top_n==0 表示不收集，用于"浏览时不额外算大文件"的开关）。
    pub fn is_enabled(&self) -> bool {
        self.top_n > 0
    }

    /// 该体积是否可能进入 top-N（供调用方在 `offer` 前避免不必要的 path 克隆）。
    pub fn accepts(&self, size: u64) -> bool {
        if self.top_n == 0 || size < self.min_size {
            return false;
        }
        if self.heap.len() < self.top_n {
            return true;
        }
        // 堆满：仅当比当前第 N 大（堆顶最小值）更大才可能入选。
        self.heap.peek().is_some_and(|Reverse(min)| size > min.size)
    }

    /// 提交一个（已去重的）文件。仅在 `accepts` 为真时调用最省。
    pub fn offer(&mut self, path: PathBuf, size: u64) {
        if self.top_n == 0 || size < self.min_size {
            return;
        }
        if self.heap.len() < self.top_n {
            self.heap.push(Reverse(HeapItem { size, path }));
        } else if let Some(Reverse(min)) = self.heap.peek() {
            if size > min.size {
                self.heap.pop();
                self.heap.push(Reverse(HeapItem { size, path }));
            }
        }
    }

    /// 导出为按体积降序的列表。
    pub fn into_sorted(self) -> Vec<LargeFile> {
        let mut out: Vec<LargeFile> = self
            .heap
            .into_iter()
            .map(|Reverse(it)| LargeFile {
                path: it.path,
                size_bytes: it.size,
            })
            .collect();
        out.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
        out
    }

    /// 非消费式快照：按体积降序克隆当前榜单。供流式扫描中途产出部分结果，
    /// 让「大文件」也能边扫边显示，而无需等整趟遍历结束。
    pub fn snapshot(&self) -> Vec<LargeFile> {
        let mut out: Vec<LargeFile> = self
            .heap
            .iter()
            .map(|Reverse(it)| LargeFile {
                path: it.path.clone(),
                size_bytes: it.size,
            })
            .collect();
        out.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
        out
    }
}

/// 找出 `config.root` 下最大的 `top_n` 个文件（size >= min_size）。
/// 返回按体积降序排列的列表。
pub fn find_large_files(config: &ScanConfig, top_n: usize, min_size: u64) -> Vec<LargeFile> {
    let mut collector = TopNCollector::new(top_n, min_size);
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
            collector.offer(path, size);
        }
    });

    collector.into_sorted()
}
