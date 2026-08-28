//! 进程内「空间扫描结果」复用缓存（方案 B）。
//!
//! 磁盘浏览器进入某目录时，会对整棵子树做一趟流式遍历（见 `explorer`），
//! 同趟顺手算出的 top-N 大文件在这里按目录缓存。之后打开「空间扫描」直接命中，
//! 无需重扫 —— "扫过就能给别处复用"。
//!
//! 只缓存**大文件**（top-N，条目有界，内存与 N 相关，与全盘文件数无关）。
//! 重复文件需额外读文件内容做逐字节校验，不在浏览遍历里顺带算，仍按需触发。
//!
//! 生命周期：进程内、非持久。有界 LRU 上限，避免无限增长；删除文件时按
//! 受影响路径失效（与浏览器缓存一致）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use super::large_files::LargeFile;

/// 一条缓存：某目录一次完整遍历得到的 top-N 大文件 + 采集时刻（Unix 秒）。
#[derive(Clone)]
pub struct LargeFilesCacheEntry {
    pub files: Vec<LargeFile>,
    pub taken_at: i64,
}

/// 最多缓存多少个目录的大文件榜（有界，防止无限增长）。
const MAX_DIRS: usize = 16;

struct Cache {
    /// path -> (entry)
    map: HashMap<PathBuf, LargeFilesCacheEntry>,
    /// LRU 顺序（末尾最新）。
    lru: Vec<PathBuf>,
}

impl Cache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            lru: Vec::new(),
        }
    }

    fn touch(&mut self, path: &Path) {
        self.lru.retain(|p| p != path);
        self.lru.push(path.to_path_buf());
    }
}

fn store() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::new()))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 记入某目录一趟完整遍历得到的 top-N 大文件（浏览器扫描完成时调用）。
pub fn put_large_files(dir: &Path, files: Vec<LargeFile>) {
    let mut cache = match store().lock() {
        Ok(c) => c,
        Err(_) => return,
    };
    cache.map.insert(
        dir.to_path_buf(),
        LargeFilesCacheEntry {
            files,
            taken_at: now_secs(),
        },
    );
    cache.touch(dir);
    // 有界 LRU 驱逐。
    while cache.lru.len() > MAX_DIRS {
        let victim = cache.lru.remove(0);
        cache.map.remove(&victim);
    }
}

/// 读取某目录缓存的 top-N 大文件；无则 None。命中会更新 LRU。
pub fn get_large_files(dir: &Path) -> Option<LargeFilesCacheEntry> {
    let mut cache = store().lock().ok()?;
    let entry = cache.map.get(dir).cloned()?;
    cache.touch(dir);
    Some(entry)
}

/// 删除文件后失效相关缓存：目标自身、其后代及祖先目录的榜单都可能变化。
pub fn invalidate_related(path: &Path) {
    let mut cache = match store().lock() {
        Ok(c) => c,
        Err(_) => return,
    };
    let keys: Vec<PathBuf> = cache
        .map
        .keys()
        .filter(|cached| {
            let cached = cached.as_path();
            cached == path || cached.starts_with(path) || path.starts_with(cached)
        })
        .cloned()
        .collect();
    for k in keys {
        cache.map.remove(&k);
        cache.lru.retain(|p| p != &k);
    }
}
