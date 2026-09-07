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
use std::os::unix::fs::MetadataExt; // 文件占用口径 blocks*512
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::large_files::{LargeFile, TopNCollector, DEFAULT_MIN_SIZE, DEFAULT_TOP_N};
use super::model::ScanConfig;
use super::walk::{walk_parallel, walk_parallel_cancellable, WalkEvent};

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

    /// 从 SQLite / FFI 稳定编码恢复分类；未知值保守回退 Other。
    pub fn from_code(code: u32) -> Self {
        match code {
            1 => Category::Cache,
            2 => Category::Log,
            3 => Category::Build,
            4 => Category::Media,
            5 => Category::Document,
            6 => Category::Archive,
            7 => Category::Code,
            _ => Category::Other,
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
        "node_modules",
        "deriveddata",
        "target",
        "build",
        "dist",
        ".next",
        ".gradle",
        "pods",
        ".build",
        "cmake-build",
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
            "rs", "swift", "c", "h", "cpp", "hpp", "m", "mm", "java", "kt", "go", "py", "js", "ts",
            "tsx", "jsx", "rb", "php", "sh", "json", "yaml", "yml", "toml", "xml",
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
    list_dir_impl(dir, None).unwrap_or_default()
}

/// `list_dir` 的可取消版本。取消时返回 `None`，不会暴露不完整结果。
/// 保留作为无进度回调的简单入口（供测试 / 非流式场景）。
#[allow(dead_code)]
pub fn list_dir_cancellable(dir: &Path, cancel: Arc<AtomicBool>) -> Option<Vec<DirEntry>> {
    list_dir_impl(dir, Some(cancel))
}

/// 扫描进度快照（供 UI 显示"已统计 N 项 · X GB"）。
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanProgress {
    /// 已累计（去重后）字节数。
    pub total_bytes: u64,
    /// 已处理（去重后）文件数。
    pub files_done: u64,
}

/// 读取当前层直接子项集合：名字（保持 read_dir 顺序）+ (is_dir, mtime)。
/// 取消时返回 None。符号链接与特殊文件不计（与 walker 一致）。
fn read_level(
    dir: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> Option<(Vec<OsString>, HashMap<OsString, (bool, u64)>)> {
    let mut order: Vec<OsString> = Vec::new();
    let mut meta_of: HashMap<OsString, (bool, u64)> = HashMap::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for dent in rd.flatten() {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return None;
            }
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
    Some((order, meta_of))
}

/// 把「当前层集合 + 已归并的 buckets」构造成排序好的 DirEntry 列表。
/// buckets: name -> (size, file_count)。缺省项体积/计数为 0（空目录 / 未统计到）。
fn build_entries(
    dir: &Path,
    order: &[OsString],
    meta_of: &HashMap<OsString, (bool, u64)>,
    buckets: &HashMap<OsString, (u64, u64)>,
) -> Vec<DirEntry> {
    let mut out: Vec<DirEntry> = Vec::with_capacity(order.len());
    for name in order {
        let (is_dir, modified_secs) = meta_of.get(name).copied().unwrap_or((false, 0));
        let (size, count) = buckets.get(name).copied().unwrap_or((0, 0));
        let path = dir.join(name);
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

fn list_dir_impl(dir: &Path, cancel: Option<Arc<AtomicBool>>) -> Option<Vec<DirEntry>> {
    // 1) 先用一次 read_dir 建立「当前层」条目集。
    let (order, meta_of) = read_level(dir, cancel.as_ref())?;

    // 2) 对 dir 子树做一次流式遍历，把每个（去重后的）文件体积归并到它在当前
    //    层的直接子项上：rel 只有 1 段 → 直接子文件；有多段 → 归入首段子目录。
    let mut buckets: HashMap<OsString, (u64, u64)> = HashMap::new();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let cfg = ScanConfig::new(dir.to_path_buf());
    let mut consume = |event| {
        if let WalkEvent::File {
            path,
            size,
            dev,
            ino,
            nlink,
        } = event
        {
            // 同一 inode 只计一次（hardlink）；只记忆 nlink>1 者（低内存）。
            if ino != 0 && nlink > 1 && !seen.insert((dev, ino)) {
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
    };
    let cancelled = match cancel {
        Some(token) => walk_parallel_cancellable(&cfg, token, &mut consume),
        None => {
            walk_parallel(&cfg, &mut consume);
            false
        }
    };
    drop(consume);
    if cancelled {
        return None;
    }

    // 3) 合并 + 排序。
    Some(build_entries(dir, &order, &meta_of, &buckets))
}

/// 一次完整流式列举的产物：本层条目 + 顺手算出的 top-N 大文件。
///
/// 方案 B 的关键：浏览某目录时对整棵子树只走**一趟**遍历，同时喂给「当前层
/// 聚合」和「top-N 大文件收集器」。大文件结果随浏览器一起缓存，之后打开
/// 「空间扫描」直接命中，无需重扫（"扫过就能给别处复用"）。
pub struct StreamOutcome {
    pub entries: Vec<DirEntry>,
    pub large_files: Vec<LargeFile>,
    pub large_files_complete: bool,
}

/// 流式列举：与 `list_dir_cancellable` 语义相同（占用口径、去重、最终排序），
/// 但在遍历过程中**周期性**把「当前部分条目 + 当前 top-N 大文件 + 进度」通过
/// `on_partial` 回调交给调用方，让 UI 能"边扫边长出来"——磁盘浏览器与「大文件」
/// 空间扫描共用这一趟遍历（方案 B：一次遍历，多个消费者），两者都能流式呈现。
/// 回调按 250ms 墙钟节流，结束时补发最终进度。
///
/// 取消时返回 `None`（不产出不完整的最终结果，但期间的 partial 已回调过）。
pub fn list_dir_streaming(
    dir: &Path,
    cancel: Arc<AtomicBool>,
    mut on_partial: impl FnMut(Vec<DirEntry>, Vec<LargeFile>, ScanProgress),
) -> Option<StreamOutcome> {
    list_dir_streaming_impl(dir, cancel, &mut on_partial, None, HashMap::new())
}

pub(crate) fn list_dir_streaming_indexed(
    dir: &Path,
    cancel: Arc<AtomicBool>,
    mut on_partial: impl FnMut(Vec<DirEntry>, Vec<LargeFile>, ScanProgress),
    reuse_cache: bool,
) -> Option<StreamOutcome> {
    let stage = super::directory_cache::Stage::begin(dir);
    list_dir_streaming_impl(
        dir,
        cancel,
        &mut on_partial,
        stage,
        if reuse_cache {
            super::directory_cache::clean_children(dir)
        } else {
            HashMap::new()
        },
    )
}

fn list_dir_streaming_impl(
    dir: &Path,
    cancel: Arc<AtomicBool>,
    on_partial: &mut impl FnMut(Vec<DirEntry>, Vec<LargeFile>, ScanProgress),
    mut stage: Option<super::directory_cache::Stage>,
    cached: HashMap<PathBuf, (u64, u64, i64)>,
) -> Option<StreamOutcome> {
    let (order, meta_of) = read_level(dir, Some(&cancel))?;

    let mut buckets: HashMap<OsString, (u64, u64)> = HashMap::new();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    // top-N 大文件收集器：与空间扫描请求同参，结果可直接复用。
    let mut top = TopNCollector::new(DEFAULT_TOP_N, DEFAULT_MIN_SIZE);
    let mut progress = ScanProgress::default();
    // 按墙钟节流；walker 的 Tick 保证空目录/慢 I/O 期间也有更新机会。
    let mut last_emit = Instant::now();
    let large_files_complete = cached.is_empty();

    let cfg = ScanConfig::new(dir.to_path_buf());
    let mut consume = |event| {
        if let Some(stage) = stage.as_mut() {
            stage.observe(&event);
        }
        if let WalkEvent::CachedDir {
            path, size, files, ..
        } = &event
        {
            if let Some(name) = path.file_name() {
                let e = buckets.entry(name.to_os_string()).or_insert((0, 0));
                e.0 += size;
                e.1 += files;
                progress.total_bytes += size;
                progress.files_done += files;
            }
        }
        if let WalkEvent::File {
            path,
            size,
            dev,
            ino,
            nlink,
        } = event
        {
            if ino != 0 && nlink > 1 && !seen.insert((dev, ino)) {
                return;
            }
            // top-N 大文件：仅在可能入选时才克隆整条路径，避免热路径无谓分配。
            if top.accepts(size) {
                top.offer(path.clone(), size);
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

            progress.total_bytes += size;
            progress.files_done += 1;
        }
        if last_emit.elapsed() >= Duration::from_millis(250) {
            last_emit = Instant::now();
            on_partial(
                build_entries(dir, &order, &meta_of, &buckets),
                top.snapshot(),
                progress,
            );
        }
    };
    let cancelled = super::walk::walk_parallel_cancellable_reusing(
        &cfg,
        Arc::clone(&cancel),
        cached,
        &mut consume,
    );
    drop(consume);
    if cancelled {
        return None;
    }

    let entries = build_entries(dir, &order, &meta_of, &buckets);
    on_partial(entries.clone(), top.snapshot(), progress);
    if let Some(stage) = stage {
        stage.finish(&cancel);
    }
    Some(StreamOutcome {
        entries,
        large_files: top.into_sorted(),
        large_files_complete,
    })
}

/// 「浅扫」：只 `read_dir` **一层**，立即返回本层条目。
///
/// 与 `list_dir` 的区别：**不遍历子树**。因此文件项 `size_bytes` 为自身精确
/// 占用（`blocks*512`），但**目录项 `size_bytes`/`file_count` 为 0（未计算）**，
/// 由调用方随后用 `dir_size` 按需（后台、逐个）补齐。
///
/// 用途：磁盘浏览器进入某层时**秒出列表**、可立即下钻，避免为算"每个子目录
/// 深度合计"而全量遍历大子树造成的长时间阻塞（大目录可达数十秒）。
///
/// 排序未定（目录合计尚未知）；由调用方拿到合计后再排序。
pub fn list_dir_shallow(dir: &Path) -> Vec<DirEntry> {
    list_dir_shallow_checked(dir).unwrap_or_default()
}

pub(super) fn list_dir_shallow_checked(dir: &Path) -> std::io::Result<Vec<DirEntry>> {
    let mut out: Vec<DirEntry> = Vec::new();
    let rd = fs::read_dir(dir)?;
    for dent in rd {
        let dent = dent?;
        let meta = fs::symlink_metadata(dent.path())?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue; // 符号链接不计（与 list_dir 一致）
        }
        let is_dir = ft.is_dir();
        if !is_dir && !ft.is_file() {
            continue; // 特殊文件跳过
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // 文件：自身精确占用；目录：先置 0，待 dir_size 补齐。
        let (size_bytes, file_count) = if is_dir {
            (0, 0)
        } else {
            (meta.blocks() * 512, 1)
        };
        let path = dent.path();
        let category = classify(&path, is_dir);
        out.push(DirEntry {
            path,
            is_dir,
            size_bytes,
            file_count,
            modified_secs: mtime,
            category,
        });
    }
    Ok(out)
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
