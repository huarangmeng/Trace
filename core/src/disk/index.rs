//! 增量索引 / 目录树 diff。
//!
//! 把一次扫描的目录树摊平成 `path -> size` 索引，并提供两份索引的 diff：
//! 产出增长 / 缩小 / 新增 / 删除的目录。这是 snapshot「增长归因」（过去 N
//! 天/最近 1 小时谁在涨）的计算基础，也可作二次扫描的增量对比。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::model::DirNode;

/// 目录索引：path -> 子树体积（blocks*512，已去重）。
#[derive(Debug, Clone, Default)]
pub struct DirIndex {
    pub sizes: HashMap<PathBuf, u64>,
}

impl DirIndex {
    /// 从扫描得到的目录树构建索引（含所有目录级节点）。
    pub fn from_tree(root: &DirNode) -> Self {
        let mut sizes = HashMap::new();
        collect(root, &mut sizes);
        DirIndex { sizes }
    }

    pub fn size_of(&self, path: &Path) -> Option<u64> {
        self.sizes.get(path).copied()
    }

    /// 与旧索引 diff：`self` 为新，`old` 为旧。
    pub fn diff(&self, old: &DirIndex) -> Vec<DirDelta> {
        let mut out: Vec<DirDelta> = Vec::new();

        // 新索引里的每个目录：对比旧值得出 新增/增长/缩小/不变。
        for (path, &new_size) in &self.sizes {
            match old.sizes.get(path) {
                Some(&old_size) => {
                    if new_size != old_size {
                        out.push(DirDelta {
                            path: path.clone(),
                            old_size,
                            new_size,
                            kind: if new_size > old_size {
                                DeltaKind::Grew
                            } else {
                                DeltaKind::Shrank
                            },
                        });
                    }
                }
                None => out.push(DirDelta {
                    path: path.clone(),
                    old_size: 0,
                    new_size,
                    kind: DeltaKind::Added,
                }),
            }
        }
        // 旧有但新没有的目录：已删除。
        for (path, &old_size) in &old.sizes {
            if !self.sizes.contains_key(path) {
                out.push(DirDelta {
                    path: path.clone(),
                    old_size,
                    new_size: 0,
                    kind: DeltaKind::Removed,
                });
            }
        }

        // 按变化幅度（绝对值）降序，最"能解释增长"的排前面。
        out.sort_by(|a, b| b.abs_change().cmp(&a.abs_change()));
        out
    }
}

fn collect(node: &DirNode, out: &mut HashMap<PathBuf, u64>) {
    out.insert(node.path.clone(), node.size_bytes);
    for c in &node.children {
        collect(c, out);
    }
}

/// 一个目录在两次索引间的变化类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaKind {
    Added,
    Removed,
    Grew,
    Shrank,
}

/// 单个目录的体积变化。
#[derive(Debug, Clone)]
pub struct DirDelta {
    pub path: PathBuf,
    pub old_size: u64,
    pub new_size: u64,
    pub kind: DeltaKind,
}

impl DirDelta {
    /// 变化绝对值（用于排序/展示"涨了多少/掉了多少"）。
    pub fn abs_change(&self) -> u64 {
        self.new_size.abs_diff(self.old_size)
    }
}
