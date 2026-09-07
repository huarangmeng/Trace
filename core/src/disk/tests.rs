//! 磁盘扫描单测：正确性（体积/计数）、hardlink 去重、目录树聚合、深度控制。
//!
//! 用临时目录构造真实文件系统结构，覆盖低内存硬指标之外的**功能正确性**。

use super::walk::{walk_parallel_cancellable, WalkEvent};
use super::{
    child_dir_names, classify, find_duplicates, find_large_files, list_dir, list_dir_shallow,
    list_dir_streaming, scan, Category, DeltaKind, DirIndex, FlatTree, ScanConfig,
};
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 在系统临时目录下建一个唯一的测试根目录。
fn temp_root(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    let uniq = format!(
        "trace-disk-test-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    p.push(uniq);
    fs::create_dir_all(&p).unwrap();
    p
}

fn write_file(path: &Path, bytes: usize) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = fs::File::create(path).unwrap();
    f.write_all(&vec![b'x'; bytes]).unwrap();
}

/// 写入指定内容（用于重复文件测试：需要构造相同/不同内容）。
fn write_bytes(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = fs::File::create(path).unwrap();
    f.write_all(content).unwrap();
}

/// 一个文件的实际磁盘占用（blocks*512），与 scanner 口径一致。
/// 用它算期望值，避免把测试写死成逻辑字节数（不同 FS 块大小会不同）。
fn on_disk(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().blocks() * 512
}

#[test]
fn sums_sizes_and_counts() {
    let root = temp_root("sum");
    write_file(&root.join("a.bin"), 1000);
    write_file(&root.join("sub/b.bin"), 2000);
    write_file(&root.join("sub/c.bin"), 3000);

    let (tree, stats) = scan(ScanConfig::new(&root));

    // 期望值按实际磁盘占用（blocks*512）计算，与 scanner 口径一致。
    let expected = on_disk(&root.join("a.bin"))
        + on_disk(&root.join("sub/b.bin"))
        + on_disk(&root.join("sub/c.bin"));

    assert_eq!(stats.files, 3, "应统计到 3 个文件");
    assert_eq!(stats.bytes, expected, "总占用应为三文件磁盘占用之和");
    assert_eq!(tree.size_bytes, expected, "root 节点体积应为子树合计");
    assert_eq!(tree.file_count, 3);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn dedups_hardlinks() {
    let root = temp_root("hardlink");
    let original = root.join("original.bin");
    write_file(&original, 5000);
    // 建硬链接：同 inode，逻辑上不应重复计入体积。
    let link = root.join("hardlink.bin");
    fs::hard_link(&original, &link).unwrap();

    let (tree, stats) = scan(ScanConfig::new(&root));

    let expected = on_disk(&original); // 只计一次
    assert_eq!(stats.bytes, expected, "hardlink 不应重复计入体积");
    assert_eq!(stats.deduped, 1, "应记录 1 次去重");
    assert_eq!(tree.size_bytes, expected);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn builds_dir_tree_sorted_by_size() {
    let root = temp_root("tree");
    // big 明显大于 small，保证排序稳定（跨块大小差异）。
    write_file(&root.join("big/x.bin"), 900_000);
    write_file(&root.join("small/y.bin"), 100);

    let (tree, _) = scan(ScanConfig::new(&root));

    assert_eq!(tree.children.len(), 2, "应有 big/ 和 small/ 两个子目录");
    // 默认按体积降序：big 在前。
    assert!(tree.children[0].path.ends_with("big"));
    assert_eq!(
        tree.children[0].size_bytes,
        on_disk(&root.join("big/x.bin"))
    );
    assert!(tree.children[1].path.ends_with("small"));

    fs::remove_dir_all(&root).ok();
}

#[test]
fn respects_max_depth_but_still_sums() {
    let root = temp_root("depth");
    // 深层文件：depth 0=root, 1=l1, 2=l2, 3=l3。
    write_file(&root.join("l1/l2/l3/deep.bin"), 4000);
    let expected = on_disk(&root.join("l1/l2/l3/deep.bin"));

    let mut cfg = ScanConfig::new(&root);
    cfg.max_depth = 1; // 只保留到 l1 这一层的节点
    let (tree, stats) = scan(cfg);

    // 深层体积仍被计入（正确性不受深度裁剪影响）。
    assert_eq!(stats.bytes, expected);
    assert_eq!(tree.size_bytes, expected);
    // 但树里最深只到 l1，不展开 l2/l3。
    assert_eq!(tree.children.len(), 1);
    assert!(tree.children[0].path.ends_with("l1"));
    assert_eq!(tree.children[0].size_bytes, expected);
    assert!(
        tree.children[0].children.is_empty(),
        "超过 max_depth 不应再建子节点"
    );

    fs::remove_dir_all(&root).ok();
}

#[test]
fn parallel_traversal_is_correct_on_wide_tree() {
    // 构造较宽较深的树，逼真并发：多目录 + 每目录多文件。
    // 目的：验证多 worker 下终止检测正确（不卡死/不早退）、体积无重漏。
    let root = temp_root("parallel");
    let dirs = 40usize;
    let files_per_dir = 25usize;
    let file_size = 100usize;
    for d in 0..dirs {
        for f in 0..files_per_dir {
            write_file(&root.join(format!("d{d}/sub/f{f}.bin")), file_size);
        }
    }
    let expected_files = (dirs * files_per_dir) as u64;
    // 期望占用按实际磁盘占用累加（每个文件同样大小，块占用一致）。
    let per_file = on_disk(&root.join("d0/sub/f0.bin"));
    let expected_bytes = expected_files * per_file;

    // 多线程扫描。
    let mut cfg = ScanConfig::new(&root);
    cfg.threads = 8;
    let (tree_par, stats_par) = scan(cfg);

    assert_eq!(stats_par.files, expected_files, "并行不应漏/重文件");
    assert_eq!(stats_par.bytes, expected_bytes);
    assert_eq!(tree_par.size_bytes, expected_bytes);

    // 单线程扫描应得到完全一致的结果（并行不改变语义）。
    let mut cfg1 = ScanConfig::new(&root);
    cfg1.threads = 1;
    let (tree_seq, stats_seq) = scan(cfg1);
    assert_eq!(stats_par.files, stats_seq.files);
    assert_eq!(stats_par.bytes, stats_seq.bytes);
    assert_eq!(tree_par.size_bytes, tree_seq.size_bytes);
    assert_eq!(tree_par.children.len(), tree_seq.children.len());

    fs::remove_dir_all(&root).ok();
}

#[test]
fn flat_tree_navigation_drilldown() {
    // 构造多层结构，验证扁平树的索引导航（drill-down）。
    let root = temp_root("flat");
    write_file(&root.join("a/x.bin"), 8000);
    write_file(&root.join("a/deep/y.bin"), 2000);
    write_file(&root.join("b/z.bin"), 1000);

    let (tree, _) = scan(ScanConfig::new(&root));
    let flat = FlatTree::from_tree(&tree);

    // 根固定在下标 0。
    assert_eq!(flat.nodes[0].path, root);
    // 根的直接子目录：a、b（按体积降序，a 更大在前）。
    let root_children = &flat.nodes[0].children;
    assert_eq!(root_children.len(), 2);
    let a_idx = root_children[0];
    assert!(flat.nodes[a_idx].path.ends_with("a"));
    assert!(flat.nodes[a_idx].size_bytes >= flat.nodes[root_children[1]].size_bytes);

    // 从 a 继续下钻到 a/deep。
    let a_children = &flat.nodes[a_idx].children;
    assert_eq!(a_children.len(), 1, "a 下应有一个子目录 deep");
    let deep_idx = a_children[0];
    assert!(flat.nodes[deep_idx].path.ends_with("deep"));
    assert!(flat.nodes[deep_idx].children.is_empty(), "deep 无子目录");

    fs::remove_dir_all(&root).ok();
}

#[test]
fn large_files_top_n_bounded() {
    let root = temp_root("large");
    // 大小递增的一批文件；top-2 应取最大两个，min_size 过滤掉小文件。
    write_file(&root.join("tiny.bin"), 10);
    write_file(&root.join("a.bin"), 10_000);
    write_file(&root.join("b.bin"), 50_000);
    write_file(&root.join("c.bin"), 90_000);

    let top = find_large_files(&ScanConfig::new(&root), 2, 1000);

    assert_eq!(top.len(), 2, "只取 top-2");
    // 按体积降序：c 最大，b 次之。
    assert!(top[0].path.ends_with("c.bin"));
    assert!(top[1].path.ends_with("b.bin"));
    assert!(top[0].size_bytes >= top[1].size_bytes);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn duplicates_detected_and_confirmed() {
    let root = temp_root("dup");
    // dup1/dup2 内容相同；unique 内容不同但同大小（考验逐字节校验）。
    let content_a = vec![b'A'; 4096];
    let content_b = vec![b'B'; 4096]; // 同大小、不同内容
    write_bytes(&root.join("dup1.bin"), &content_a);
    write_bytes(&root.join("sub/dup2.bin"), &content_a);
    write_bytes(&root.join("unique.bin"), &content_b);

    let groups = find_duplicates(&ScanConfig::new(&root), 1);

    // 只应有一组重复（dup1 == dup2）；unique 虽同大小但内容不同，不入组。
    assert_eq!(groups.len(), 1, "应识别出唯一一组重复");
    assert_eq!(groups[0].paths.len(), 2);
    assert_eq!(groups[0].size_bytes, 4096);
    assert_eq!(
        groups[0].reclaimable_bytes(),
        4096,
        "两份留一份，可回收一份"
    );

    fs::remove_dir_all(&root).ok();
}

#[test]
fn duplicates_ignore_hardlinks() {
    let root = temp_root("dup-hl");
    let original = root.join("orig.bin");
    write_bytes(&original, &vec![b'X'; 2048]);
    // 硬链接是同一 inode，不应被当作"重复文件"。
    fs::hard_link(&original, &root.join("link.bin")).unwrap();

    let groups = find_duplicates(&ScanConfig::new(&root), 1);
    assert!(groups.is_empty(), "hardlink 不算重复");

    fs::remove_dir_all(&root).ok();
}

#[test]
fn lists_dir_entries_with_sizes_sorted() {
    // 当前层应同时列出文件与子目录，各带占用；目录体积为其子树合计。
    let root = temp_root("listdir");
    write_file(&root.join("big/x.bin"), 900_000);
    write_file(&root.join("big/deep/y.bin"), 100_000);
    write_file(&root.join("small.bin"), 500);
    fs::create_dir_all(root.join("empty")).unwrap();

    let entries = list_dir(&root);

    // 三个直接子项：big/（目录）、small.bin（文件）、empty/（空目录）。
    assert_eq!(entries.len(), 3, "应列出 big/ small.bin empty/ 三项");

    // 按占用降序：big 最大且为目录，含子树两文件之和。
    let big = &entries[0];
    assert!(big.path.ends_with("big"));
    assert!(big.is_dir);
    let expected_big = on_disk(&root.join("big/x.bin")) + on_disk(&root.join("big/deep/y.bin"));
    assert_eq!(big.size_bytes, expected_big, "目录体积应为子树合计");
    assert_eq!(big.file_count, 2, "big 子树含 2 个文件");

    // small.bin 是文件，体积为自身磁盘占用。
    let small = entries
        .iter()
        .find(|e| e.path.ends_with("small.bin"))
        .unwrap();
    assert!(!small.is_dir);
    assert_eq!(small.size_bytes, on_disk(&root.join("small.bin")));
    assert_eq!(small.file_count, 1);

    // 空目录也应出现，占用为 0。
    let empty = entries.iter().find(|e| e.path.ends_with("empty")).unwrap();
    assert!(empty.is_dir);
    assert_eq!(empty.size_bytes, 0);
    assert_eq!(empty.file_count, 0);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn list_dir_dedups_hardlinks_in_subtree() {
    // 子目录内的 hardlink 只应计一次，目录体积不因硬链接翻倍。
    let root = temp_root("listdir-hl");
    let original = root.join("d/orig.bin");
    write_file(&original, 6000);
    fs::hard_link(&original, root.join("d/link.bin")).unwrap();

    let entries = list_dir(&root);
    let d = entries.iter().find(|e| e.path.ends_with("d")).unwrap();
    assert_eq!(d.size_bytes, on_disk(&original), "hardlink 子项不重复计入");
    assert_eq!(d.file_count, 1, "去重后只计一个文件");

    fs::remove_dir_all(&root).ok();
}

#[test]
fn classify_by_name_and_extension() {
    // 目录名标记。
    assert_eq!(
        classify(Path::new("/x/node_modules"), true),
        Category::Build
    );
    assert_eq!(
        classify(Path::new("/x/Library/Caches"), true),
        Category::Cache
    );
    assert_eq!(classify(Path::new("/x/logs"), true), Category::Log);
    // 路径中含 /caches/ 的文件也归缓存。
    assert_eq!(
        classify(Path::new("/x/Caches/blob.bin"), false),
        Category::Cache
    );
    // 扩展名。
    assert_eq!(classify(Path::new("/x/a.mp4"), false), Category::Media);
    assert_eq!(classify(Path::new("/x/a.pdf"), false), Category::Document);
    assert_eq!(classify(Path::new("/x/a.zip"), false), Category::Archive);
    assert_eq!(classify(Path::new("/x/a.rs"), false), Category::Code);
    assert_eq!(classify(Path::new("/x/a.log"), false), Category::Log);
    // 未识别。
    assert_eq!(classify(Path::new("/x/mystery"), false), Category::Other);
}

#[test]
fn list_dir_fills_category() {
    let root = temp_root("cat");
    write_file(&root.join("movie.mp4"), 2000);
    write_file(&root.join("notes.md"), 100);
    fs::create_dir_all(root.join("node_modules")).unwrap();

    let entries = list_dir(&root);
    let mp4 = entries
        .iter()
        .find(|e| e.path.ends_with("movie.mp4"))
        .unwrap();
    let md = entries
        .iter()
        .find(|e| e.path.ends_with("notes.md"))
        .unwrap();
    let nm = entries
        .iter()
        .find(|e| e.path.ends_with("node_modules"))
        .unwrap();
    assert_eq!(mp4.category, Category::Media);
    assert_eq!(md.category, Category::Document);
    assert_eq!(nm.category, Category::Build);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn streaming_final_matches_list_dir_and_reports_progress() {
    // 流式列举的最终结果必须与非流式 list_dir 完全一致（占用/计数/顺序），
    // 且过程中进度应单调增长、最终累计等于全部文件占用。
    let root = temp_root("streaming");
    write_file(&root.join("big/a.bin"), 300_000);
    write_file(&root.join("big/sub/b.bin"), 200_000);
    write_file(&root.join("small/c.bin"), 1000);
    write_file(&root.join("top.bin"), 50_000);

    let expected = list_dir(&root);

    let cancel = Arc::new(AtomicBool::new(false));
    let mut last_bytes = 0u64;
    let mut monotonic = true;
    let streamed = list_dir_streaming(&root, cancel, |_partial, _large, progress| {
        if progress.total_bytes < last_bytes {
            monotonic = false;
        }
        last_bytes = progress.total_bytes;
    })
    .expect("未取消应返回完整结果")
    .entries;

    assert_eq!(streamed, expected, "流式最终结果应与 list_dir 一致");
    assert!(monotonic, "进度字节应单调不减");

    // 全部文件的磁盘占用之和（去重后）。
    let total: u64 = expected.iter().map(|e| e.size_bytes).sum();
    assert!(total > 0);
    assert_eq!(last_bytes, total, "不足 2 万文件也必须发布最终进度");

    fs::remove_dir_all(&root).ok();
}

#[test]
fn streaming_cancel_returns_none() {
    let root = temp_root("streaming-cancel");
    write_file(&root.join("x.bin"), 1000);
    let cancel = Arc::new(AtomicBool::new(true)); // 一开始就取消
    let out = list_dir_streaming(&root, cancel, |_p, _l, _pr| {});
    assert!(out.is_none(), "取消应返回 None，不产出不完整结果");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn shallow_list_returns_immediately_without_descending() {
    let root = temp_root("shallow");
    write_file(&root.join("direct.bin"), 2000);
    write_file(&root.join("nested/deep.bin"), 8000);

    let entries = list_dir_shallow(&root);
    assert_eq!(entries.len(), 2);

    let direct = entries
        .iter()
        .find(|e| e.path.ends_with("direct.bin"))
        .unwrap();
    assert!(!direct.is_dir);
    assert_eq!(direct.size_bytes, on_disk(&root.join("direct.bin")));
    assert_eq!(direct.file_count, 1);

    let nested = entries.iter().find(|e| e.path.ends_with("nested")).unwrap();
    assert!(nested.is_dir);
    assert_eq!(nested.size_bytes, 0, "浅扫不应遍历目录子树");
    assert_eq!(nested.file_count, 0);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn cancellable_walker_stops_before_full_tree() {
    let root = temp_root("cancel");
    for i in 0..50 {
        write_file(&root.join(format!("d/f{i}.bin")), 100);
    }

    let mut cfg = ScanConfig::new(&root);
    cfg.threads = 1;
    cfg.channel_capacity = 1;
    let cancel = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&cancel);
    let mut files = 0u64;

    let cancelled = walk_parallel_cancellable(&cfg, cancel, |event| {
        if matches!(event, WalkEvent::File { .. }) {
            files += 1;
            signal.store(true, Ordering::Release);
        }
    });

    assert!(cancelled);
    assert!(files < 50, "取消后不应继续遍历完整目录树");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn child_dir_names_lists_only_subdirs() {
    let root = temp_root("children");
    fs::create_dir_all(root.join("alpha")).unwrap();
    fs::create_dir_all(root.join("beta")).unwrap();
    write_file(&root.join("file.txt"), 10); // 文件不应出现
                                            // 符号链接目录不跟随（与列举口径一致）。
    let _ = std::os::unix::fs::symlink(root.join("alpha"), root.join("link"));

    let names = child_dir_names(&root);
    assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn index_diff_reports_growth() {
    let root = temp_root("index");
    write_file(&root.join("a/x.bin"), 1000);
    let (tree_old, _) = scan(ScanConfig::new(&root));
    let idx_old = DirIndex::from_tree(&tree_old);

    // a/ 目录增长，并新增 b/。
    write_file(&root.join("a/y.bin"), 5000);
    write_file(&root.join("b/z.bin"), 3000);
    let (tree_new, _) = scan(ScanConfig::new(&root));
    let idx_new = DirIndex::from_tree(&tree_new);

    let deltas = idx_new.diff(&idx_old);

    // a/ 应报告 Grew，b/ 应报告 Added。
    let a = deltas
        .iter()
        .find(|d| d.path.ends_with("a"))
        .expect("a 应有变化");
    assert_eq!(a.kind, DeltaKind::Grew);
    assert!(a.new_size > a.old_size);

    let b = deltas
        .iter()
        .find(|d| d.path.ends_with("b"))
        .expect("b 应为新增");
    assert_eq!(b.kind, DeltaKind::Added);
    assert_eq!(b.old_size, 0);

    fs::remove_dir_all(&root).ok();
}
