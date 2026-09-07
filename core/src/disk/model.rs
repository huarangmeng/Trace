//! 磁盘扫描的核心类型：配置、目录级聚合节点、扫描汇总。
//!
//! 设计要点（低内存硬指标）：聚合树只保留到 `max_depth` 的**目录级**节点，
//! 叶子文件不常驻；因此常驻内存与目录数（而非文件总数）相关。

use std::path::PathBuf;

/// 扫描配置。
#[derive(Debug, Clone)]
pub struct ScanConfig {
    /// 扫描根路径。
    pub root: PathBuf,
    /// 聚合树保留的最大目录深度（root 为 0）。超出深度的目录其体积仍被
    /// 计入最近的保留祖先，但不再单独建节点 —— 控制内存。
    pub max_depth: usize,
    /// bounded channel 容量，控制 walker/aggregator 间在途条目上限（背压）。
    pub channel_capacity: usize,
    /// 是否跨越文件系统边界（挂载点）。默认 false，避免误扫外部卷/网络盘。
    pub cross_mounts: bool,
    /// 并行遍历的 worker 线程数。遍历是 I/O 密集（大量 stat），适度并行
    /// 能显著提速；默认最多 8 个 worker，避免目录队列与消费者争用。
    pub threads: usize,
    /// macOS 批量元数据读取；可关闭以作等价性/性能对照。
    pub bulk_metadata: bool,
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/"),
            max_depth: 4,
            channel_capacity: 1024,
            bulk_metadata: true,
            cross_mounts: false,
            threads: std::thread::available_parallelism()
                .map(|n| n.get().min(8))
                .unwrap_or(4),
        }
    }
}

impl ScanConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            ..Default::default()
        }
    }
}

/// 聚合树的一个目录节点。只保留目录级信息，不挂叶子文件列表。
#[derive(Debug, Clone)]
pub struct DirNode {
    /// 目录路径。
    pub path: PathBuf,
    /// 该目录子树的总逻辑体积（字节），已做 inode 去重。
    pub size_bytes: u64,
    /// 该目录子树包含的文件条目数（去重后计数一次）。
    pub file_count: u64,
    /// 直接子目录（仅到 max_depth）。
    pub children: Vec<DirNode>,
}

/// 扁平化后的目录树，供 FFI 按索引 O(1) 导航（drill-down）。
///
/// 已扫描（到 max_depth）的层级展开/收起在此即时完成，无需重扫；更深层
/// 由调用方对子路径再发起一次 `scan` 按需获取（内存可控）。
#[derive(Debug, Clone)]
pub struct FlatTree {
    pub nodes: Vec<FlatNode>,
}

/// 扁平树中的一个节点。子节点以索引引用，已按体积降序排列。
#[derive(Debug, Clone)]
pub struct FlatNode {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub file_count: u64,
    /// 直接子目录在 `FlatTree::nodes` 中的下标。
    pub children: Vec<usize>,
}

impl FlatTree {
    /// 把 DirNode 树展平成带索引的扁平数组。根节点固定在下标 0。
    pub fn from_tree(root: &DirNode) -> Self {
        let mut nodes = Vec::new();
        flatten(root, &mut nodes);
        FlatTree { nodes }
    }
}

fn flatten(node: &DirNode, out: &mut Vec<FlatNode>) -> usize {
    // 先占位当前节点，拿到自己的下标，再填子节点。
    let idx = out.len();
    out.push(FlatNode {
        path: node.path.clone(),
        size_bytes: node.size_bytes,
        file_count: node.file_count,
        children: Vec::new(),
    });
    let mut child_indices = Vec::with_capacity(node.children.len());
    for child in &node.children {
        child_indices.push(flatten(child, out));
    }
    out[idx].children = child_indices;
    idx
}

/// 一次扫描的汇总统计（用于内存验收与结果概览）。
#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    /// 去重后累计文件数。
    pub files: u64,
    /// 去重后累计字节数。
    pub bytes: u64,
    /// 遍历过的目录数。
    pub dirs: u64,
    /// 因 hardlink/clone 去重而被跳过的重复条目数。
    pub deduped: u64,
    /// 遍历中遇到并跳过的错误数（权限不足等）。
    pub errors: u64,
}

// 供 scanner 内部构建聚合树使用。
pub(crate) use build::Aggregator;

mod build {
    use super::{DirNode, ScanStats};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    /// 聚合器：消费 walker 流出的条目，累加到目录级节点。
    ///
    /// 不持有任何叶子文件；只维护 root..=max_depth 的目录 size/count，
    /// 更深条目的体积上卷到其在 max_depth 处的祖先。
    pub(crate) struct Aggregator {
        root: PathBuf,
        max_depth: usize,
        // key: 保留深度内的目录路径 -> (size, file_count)
        dirs: HashMap<PathBuf, (u64, u64)>,
        pub(crate) stats: ScanStats,
    }

    impl Aggregator {
        pub(crate) fn new(root: PathBuf, max_depth: usize) -> Self {
            let mut dirs = HashMap::new();
            dirs.insert(root.clone(), (0u64, 0u64));
            Self {
                root,
                max_depth,
                dirs,
                stats: ScanStats::default(),
            }
        }

        pub(crate) fn note_dir(&mut self) {
            self.stats.dirs += 1;
        }

        pub(crate) fn note_error(&mut self) {
            self.stats.errors += 1;
        }

        pub(crate) fn note_deduped(&mut self) {
            self.stats.deduped += 1;
        }

        /// 记入一个（已去重的）文件：把体积累加到它在保留深度内的所有祖先。
        pub(crate) fn add_file(&mut self, path: &Path, size: u64) {
            self.stats.files += 1;
            self.stats.bytes += size;

            // 把体积/计数累加到 root..=max_depth 范围内的每一层祖先目录。
            for ancestor in self.retained_ancestors(path) {
                let e = self.dirs.entry(ancestor).or_insert((0, 0));
                e.0 += size;
                e.1 += 1;
            }
        }

        /// 返回 path 的祖先目录中处于 [root, root+max_depth] 深度内的那些。
        fn retained_ancestors(&self, path: &Path) -> Vec<PathBuf> {
            let mut out = Vec::new();
            let rel = match path.strip_prefix(&self.root) {
                Ok(r) => r,
                Err(_) => return out, // 不在 root 下，忽略
            };
            // 文件本身不建目录节点；从它的父目录开始向上收集。
            let mut cur = self.root.clone();
            out.push(cur.clone()); // root 始终计入
            let comps: Vec<_> = rel.components().collect();
            // 目录深度 = 组件数 - 1（最后一个是文件名）。逐层拼接。
            for (depth, comp) in comps.iter().enumerate() {
                if depth + 1 >= comps.len() {
                    break; // 到文件名本身，停止
                }
                if depth + 1 > self.max_depth {
                    break; // 超出保留深度
                }
                cur = cur.join(comp.as_os_str());
                out.push(cur.clone());
            }
            out
        }

        /// 收尾：把扁平的 dirs map 构造成 DirNode 树。
        pub(crate) fn into_tree(self) -> (DirNode, ScanStats) {
            let root = self.root.clone();
            let node = self.build_node(&root);
            (node, self.stats)
        }

        fn build_node(&self, dir: &Path) -> DirNode {
            let (size, count) = self.dirs.get(dir).copied().unwrap_or((0, 0));
            let mut node = DirNode {
                path: dir.to_path_buf(),
                size_bytes: size,
                file_count: count,
                children: Vec::new(),
            };
            // 找出直接子目录（比 dir 深一层、且在 dirs 中）。
            let dir_depth = dir.components().count();
            for key in self.dirs.keys() {
                if key.parent() == Some(dir) && key.components().count() == dir_depth + 1 {
                    node.children.push(self.build_node(key));
                }
            }
            // 子目录按体积降序，契合"占用排序"默认。
            node.children
                .sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
            node
        }
    }
}
