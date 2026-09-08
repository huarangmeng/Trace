//! 磁盘分析。
//!
//! 性能最吃紧的模块。低内存硬指标核心：streaming scan + bounded channel
//! 背压、并行遍历、`(dev, inode)` 去重（hardlink 只计一次）、增量索引。
//! 聚合树只保留目录级节点，叶子文件不常驻。
//!
//! 子模块：
//! - `walk`：有界任务队列 + 批次通道的并行遍历。
//! - `metadata`：macOS 批量元数据读取与逐条 stat 回退。
//! - `directory_cache`：SQLite 目录汇总与事件失效、下钻及增量复用。
//! - `model`：扫描配置、目录级聚合节点、扁平树、统计。
//! - `scanner`：并行 scan + 去重 + 聚合，产出目录树。
//! - `explorer`：磁盘浏览器的按需单层列举（看清每个文件/目录占用）。
//! - `large_files`：有界 top-N 大文件。
//! - `duplicates`：重复文件（哈希 + 逐字节校验）。
//! - `index`：path->size 索引 + diff（增长归因基础）。
//! - `volume`：卷容量（statvfs：total/free）。

pub mod browser_session;
mod duplicates;
mod explorer;
mod index;
mod large_files;
mod model;
mod metadata;
mod scan_cache;
pub(crate) mod directory_cache;
mod scanner;
mod volume;
mod walk;

pub use duplicates::{find_duplicates, DuplicateGroup};
pub use explorer::{
    child_dir_names, classify, list_dir, list_dir_cancellable, list_dir_shallow,
    list_dir_streaming, Category, DirEntry, ScanProgress, StreamOutcome,
};
pub(crate) use explorer::list_dir_streaming_indexed;
pub use index::{DeltaKind, DirDelta, DirIndex};
pub use large_files::{
    find_large_files, LargeFile, TopNCollector, DEFAULT_MIN_SIZE, DEFAULT_TOP_N,
};
pub use model::{DirNode, FlatNode, FlatTree, ScanConfig, ScanStats};
pub use scan_cache::{
    get_large_files, invalidate_related, put_large_files, LargeFilesCacheEntry,
};
pub use scanner::scan;
pub use volume::{volume_usage, VolumeUsage};

#[cfg(test)]
mod tests;
