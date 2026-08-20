//! 磁盘分析。
//!
//! 性能最吃紧的模块。低内存硬指标核心：streaming scan + bounded channel
//! 背压、并行遍历、`(dev, inode)` 去重（hardlink/APFS clone 只计一次）、增量索引。
//! 聚合树只保留目录级节点，叶子文件不常驻。
//!
//! 子模块：
//! - `walk`：可复用的并行遍历（read_dir + stat + 流式产出），供以下复用。
//! - `model`：扫描配置、目录级聚合节点、扁平树、统计。
//! - `scanner`：并行 scan + 去重 + 聚合，产出目录树。
//! - `large_files`：有界 top-N 大文件。
//! - `duplicates`：重复文件（哈希 + 逐字节校验）。
//! - `index`：path->size 索引 + diff（增长归因基础）。

mod duplicates;
mod index;
mod large_files;
mod model;
mod scanner;
mod walk;

pub use duplicates::{find_duplicates, DuplicateGroup};
pub use index::{DeltaKind, DirDelta, DirIndex};
pub use large_files::{find_large_files, LargeFile};
pub use model::{DirNode, FlatNode, FlatTree, ScanConfig, ScanStats};
pub use scanner::scan;

#[cfg(test)]
mod tests;
