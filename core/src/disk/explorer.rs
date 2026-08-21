//! 磁盘浏览器的「按需单层列举」。
//!
//! 产品要求（product-design §4 磁盘浏览器）：逐级展开时**看清每一个文件/
//! 文件夹的占用**，且不一次性加载全盘。聚合树（`scanner`）只保留目录级节点、
//! 不挂叶子文件，无法回答「这一层里每个文件多大」；本模块补上按需的单层视图。
//!
//! 低内存：进入某目录时对其子树做**一次**流式遍历（复用 `walk_parallel` 的
//! 有界通道 + 并行 worker），把每个深层文件的体积归并到它在**当前层**的直接
//! 子项上。常驻只有「当前层条目（约等于该目录的直接子项数）+ `(dev,ino)`
//! 去重集」，与该子树文件数相关、与全盘文件数解耦。

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::model::ScanConfig;
use super::walk::{walk_parallel, WalkEvent};

/// 条目类型分类（product-design §4 筛选：按类型）。纯逻辑判断——按名称、
/// 扩展名与路径标记推断，不触盘。分类是「判断」，按 AGENTS §5 收敛在 Rust 侧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// 缓存（可再生成）。
    Cache,
    /// 日志。
    Log,
    /// 构建产物 / 依赖（node_modules、target、DerivedData…）。
    Build,
    /// 媒体（图片/音频/视频）。
    Media,
    /// 文档（文本/办公/PDF…）。
    Document,
    /// 压缩包 / 磁盘镜像。
    Archive,
    /// 源代码 / 工程文件。
    Code,
    /// 其他 / 未识别。
    Other,
}

impl Category {
    /// 稳定编码供 FFI：0其他,1缓存,2日志,3构建,4媒体,5文档,6压缩,7代码。
    pub fn code(self) -> u32 {
        match self {
            Category::Other => 0,
            Category::Cache => 1,
            Category::Log => 2,
            Category::Build => 3,
            Category::Media => 4,
            Category::Document => 5,
            Category::Archive => 6,
            Category::Code => 7,
        }
    }
}

/// 对某路径分类：先看路径标记（目录名/位置），再看文件扩展名。
/// `is_dir` 影响判断（目录优先匹配构建/缓存类的目录名）。
pub fn classify(path: &Path, is_dir: bool) -> Category {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let full = path.to_string_lossy().to_lowercase();

    // 1) 路径 / 目录名标记（对目录与文件都适用）。
    //    构建产物 / 依赖：删了通常能重建。
    const BUILD_DIRS: &[&str] = &[
        "node_modules", "deriveddata", "target", "build", "dist", ".next", ".gradle",
        "pods", ".build", "cmake-build",
    ];
    if BUILD_DIRS.iter().any(|d| name == *d) {
        return Category::Build;
    }
    // 缓存：名字或路径里含 cache/caches。
    if name == "cache" || name == "caches" || full.contains("/caches/") || full.contains("/cache/")
    {
        return Category::Cache;
    }
    // 日志目录。
    if name == "logs" || name == "log" || full.contains("/logs/") {
        return Category::Log;
    }

    // 2) 文件扩展名。
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !is_dir && !ext.is_empty() {
        const LOG_EXT: &[&str] = &["log"];
        const MEDIA_EXT: &[&str] = &[
            "jpg", "jpeg", "png", "gif", "heic", "webp", "bmp", "tiff", "svg", "mp3", "wav",
            "flac", "aac", "m4a", "mp4", "mov", "avi", "mkv", "webm",
        ];
        const DOC_EXT: &[&str] = &[
            "txt", "md", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pages", "numbers",
            "key", "rtf", "csv",
        ];
        const ARCHIVE_EXT: &[&str] = &[
            "zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar", "dmg", "pkg", "iso",
        ];
        const CODE_EXT: &[&str] = &[
            "rs", "swift", "c", "h", "cpp", "hpp", "m", "mm", "java", "kt", "go", "py", "js",
            "ts", "tsx", "jsx", "rb", "php", "sh", "json", "yaml", "yml", "toml", "xml",
        ];
        let e = ext.as_str();
        if LOG_EXT.contains(&e) {
            return Category::Log;
        }
        if MEDIA_EXT.contains(&e) {
            return Category::Media;
        }
        if DOC_EXT.contains(&e) {
            return Category::Document;
        }
        if ARCHIVE_EXT.contains(&e) {
            return Category::Archive;
        }
        if CODE_EXT.contains(&e) {
            return Category::Code;
        }
    }

    Category::Other
}

/// 当前层的一个条目：一个直接子文件或直接子目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// 完整路径。
    pub path: PathBuf,
    /// 是否为目录（否则为普通文件）。
    pub is_dir: bool,
    /// 占用字节：文件为自身 `blocks*512`；目录为其整棵子树合计（已 `(dev,ino)`
    /// 去重）。
    pub size_bytes: u64,
    /// 文件条目数：文件为 1；目录为子树中的文件数。
    pub file_count: u64,
    /// 最近修改时间（Unix 秒）。取该项自身 mtime；无法读取时为 0。
    /// 供 UI 按「修改时间」排序（product-design §4）。
    pub modified_secs: u64,
    /// 类型分类（供 UI 按类型筛选）。
    pub category: Category,
}

/// 列出 `dir` 的直接子项（文件 + 子目录），每项带占用与文件数，按占用降序。
///
/// 语义与 `scanner` 一致：占用口径 `blocks*512`，符号链接不计（不跟随），
/// 不跨挂载点。目录项的体积为其子树合计，在本次列举内做 `(dev,ino)` 去重。
pub fn list_dir(dir: &Path) -> Vec<DirEntry> {
    // 1) 先用一次 read_dir 建立「当前层」条目集：拿到名字、类型与 mtime，空目录 /
    //    零字节文件也能出现在列表里。符号链接不计（与 walker 一致）。
    let mut order: Vec<OsString> = Vec::new();
    // name -> (is_dir, modified_secs)
    let mut meta_of: HashMap<OsString, (bool, u64)> = HashMap::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for dent in rd.flatten() {
            let meta = match fs::symlink_metadata(dent.path()) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue; // 符号链接本身不计体积，也不占一行
            }
            if !ft.is_dir() && !ft.is_file() {
                continue; // 设备/管道等特殊文件跳过
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let name = dent.file_name();
            meta_of.insert(name.clone(), (ft.is_dir(), mtime));
            order.push(name);
        }
    }

    // 2) 对 dir 子树做一次流式遍历，把每个（去重后的）文件体积归并到它在当前
    //    层的直接子项上：rel 只有 1 段 → 直接子文件；有多段 → 归入首段子目录。
    let mut buckets: HashMap<OsString, (u64, u64)> = HashMap::new();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let cfg = ScanConfig::new(dir.to_path_buf());
    walk_parallel(&cfg, |event| {
        if let WalkEvent::File {
            path,
            size,
            dev,
            ino,
        } = event
        {
            // 同一 inode 只计一次（hardlink / APFS clone）。
            if ino != 0 && !seen.insert((dev, ino)) {
                return;
            }
            let rel = match path.strip_prefix(dir) {
                Ok(r) => r,
                Err(_) => return,
            };
            let mut comps = rel.components();
            let first = match comps.next() {
                Some(c) => c.as_os_str().to_os_string(),
                None => return,
            };
            let e = buckets.entry(first).or_insert((0, 0));
            e.0 += size;
            e.1 += 1;
        }
    });

    // 3) 合并：按 read_dir 的条目集产出，体积/计数取自 buckets（缺省 0）。
    let mut out: Vec<DirEntry> = Vec::with_capacity(order.len());
    for name in order {
        let (is_dir, modified_secs) = meta_of.get(&name).copied().unwrap_or((false, 0));
        let (size, count) = buckets.get(&name).copied().unwrap_or((0, 0));
        let path = dir.join(&name);
        let category = classify(&path, is_dir);
        out.push(DirEntry {
            path,
            is_dir,
            size_bytes: size,
            file_count: count,
            modified_secs,
            category,
        });
    }

    // 占用降序；同体积时目录在前、再按名称，保证稳定顺序。
    // UI 需要别的排序维度时在 Swift 侧对本列表重排（数据已全部在手，无需重扫）。
    out.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| b.is_dir.cmp(&a.is_dir))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// 只列出 `dir` 的**直接子目录名**（不扫子树、不算体积、不递归）。
///
/// 供 UI 的「父子选择联动」使用：当用户在某个「已随祖先被整体选中」的目录里
/// 取消勾选某个子项时，需要把该祖先「物化」成它各直接子项的选择——此时只需
/// 知道有哪些兄弟目录，无需再做昂贵的子树遍历。一次 `read_dir`，O(直接子项数)。
pub fn child_dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for dent in rd.flatten() {
            // 用 symlink_metadata 与列举口径一致：不跟随符号链接。
            let meta = match fs::symlink_metadata(dent.path()) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_dir() {
                names.push(dent.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    names
}
