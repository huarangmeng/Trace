//! 重复文件识别：size 分组 → 内容哈希 → **逐字节校验**。
//!
//! 该结果会喂给删除，**绝不能有误判**，因此不只靠哈希：哈希相同的文件再做
//! 一次逐字节比较，确认完全一致才归为一组重复。
//!
//! 流程（渐进过滤，尽量少读盘）：
//! 1. 流式遍历收集 (size, dev, ino, path)，`(dev,ino)` 去重（hardlink 不算重复）；
//! 2. 按 size 分组，丢弃只有一个成员的 size（不可能重复）；
//! 3. 组内对每个文件算内容哈希，按哈希再分组；
//! 4. 同哈希组内逐字节两两校验，确认一致的才成为一个重复组。
//!
//! 低内存：只保留候选文件的元信息（路径 + size），不常驻文件内容；哈希与
//! 逐字节校验按需流式读取。

use std::collections::HashMap;
use std::fs::File;
use std::hash::Hasher;
use std::io::{BufReader, Read};
use std::path::PathBuf;

use super::model::ScanConfig;
use super::walk::{walk_parallel, WalkEvent};

/// 一组内容完全相同的文件。
#[derive(Debug, Clone)]
pub struct DuplicateGroup {
    /// 单个文件的大小（组内所有文件相同）。
    pub size_bytes: u64,
    /// 组内文件路径（>= 2 个）。
    pub paths: Vec<PathBuf>,
}

impl DuplicateGroup {
    /// 该组可回收的体积：保留一份，其余可删。
    pub fn reclaimable_bytes(&self) -> u64 {
        self.size_bytes * (self.paths.len() as u64 - 1)
    }
}

/// 查找 `config.root` 下的重复文件组（每个文件 size >= min_size）。
pub fn find_duplicates(config: &ScanConfig, min_size: u64) -> Vec<DuplicateGroup> {
    // 1) 收集候选：size -> 路径列表；同时 (dev,ino) 去重。
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut seen: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();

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
            if ino != 0 && nlink > 1 && !seen.insert((dev, ino)) {
                return; // hardlink/clone 不算重复（只记忆 nlink>1 者，低内存）
            }
            by_size.entry(size).or_default().push(path);
        }
    });

    let mut groups = Vec::new();

    // 2) 只处理 size 相同且 >= 2 个的候选。
    for (size, paths) in by_size {
        if paths.len() < 2 {
            continue;
        }

        // 3) 组内按内容哈希再分组。
        let mut by_hash: HashMap<u64, Vec<PathBuf>> = HashMap::new();
        for p in paths {
            match hash_file(&p) {
                Some(h) => by_hash.entry(h).or_default().push(p),
                None => continue, // 读失败则跳过该文件
            }
        }

        // 4) 同哈希组内逐字节确认，杜绝哈希碰撞导致的误判。
        for (_h, candidates) in by_hash {
            if candidates.len() < 2 {
                continue;
            }
            for confirmed in confirm_identical(candidates) {
                if confirmed.len() >= 2 {
                    groups.push(DuplicateGroup {
                        size_bytes: size,
                        paths: confirmed,
                    });
                }
            }
        }
    }

    // 可回收体积大的排前面。
    groups.sort_by(|a, b| b.reclaimable_bytes().cmp(&a.reclaimable_bytes()));
    groups
}

/// 对文件内容做一个快速非加密哈希（FNV-1a），用于初筛。
/// 仅作分组预筛，真正判等靠 `confirm_identical` 的逐字节比较。
fn hash_file(path: &PathBuf) -> Option<u64> {
    let f = File::open(path).ok()?;
    let mut reader = BufReader::new(f);
    let mut hasher = Fnv1a::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.write(&buf[..n]);
    }
    Some(hasher.finish())
}

/// 把哈希相同的候选，按"内容逐字节完全一致"再切分成若干确认组。
/// 返回若干组，每组内文件两两字节相同。
fn confirm_identical(candidates: Vec<PathBuf>) -> Vec<Vec<PathBuf>> {
    let mut buckets: Vec<Vec<PathBuf>> = Vec::new();
    'outer: for cand in candidates {
        for bucket in buckets.iter_mut() {
            // 与桶内代表文件逐字节比较。
            if files_equal(&bucket[0], &cand) {
                bucket.push(cand);
                continue 'outer;
            }
        }
        buckets.push(vec![cand]);
    }
    buckets
}

/// 逐字节比较两个文件内容是否完全一致。
fn files_equal(a: &PathBuf, b: &PathBuf) -> bool {
    let (fa, fb) = match (File::open(a), File::open(b)) {
        (Ok(fa), Ok(fb)) => (fa, fb),
        _ => return false,
    };
    let mut ra = BufReader::new(fa);
    let mut rb = BufReader::new(fb);
    let mut ba = [0u8; 64 * 1024];
    let mut bb = [0u8; 64 * 1024];
    loop {
        let na = match ra.read(&mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        let nb = match fill(&mut rb, &mut bb[..na]) {
            Some(n) => n,
            None => return false,
        };
        if na != nb {
            return false;
        }
        if na == 0 {
            return true;
        }
        if ba[..na] != bb[..na] {
            return false;
        }
    }
}

/// 尽量读满 `buf`（对齐另一侧的一次读取量），返回读到的字节数。
fn fill<R: Read>(reader: &mut R, buf: &mut [u8]) -> Option<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    Some(filled)
}

/// 极简 FNV-1a 64 位哈希，无需外部依赖（契合 core 轻量）。
struct Fnv1a(u64);
impl Fnv1a {
    fn new() -> Self {
        Fnv1a(0xcbf29ce484222325)
    }
}
impl Hasher for Fnv1a {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
}
