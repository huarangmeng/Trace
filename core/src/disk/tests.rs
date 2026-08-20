//! 磁盘扫描单测：正确性（体积/计数）、hardlink 去重、目录树聚合、深度控制。
//!
//! 用临时目录构造真实文件系统结构，覆盖低内存硬指标之外的**功能正确性**。

use super::{
    find_duplicates, find_large_files, scan, DeltaKind, DirIndex, FlatTree, ScanConfig,
};
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
    assert_eq!(tree.children[0].size_bytes, on_disk(&root.join("big/x.bin")));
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
    assert!(tree.children[0].children.is_empty(), "超过 max_depth 不应再建子节点");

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
    assert_eq!(groups[0].reclaimable_bytes(), 4096, "两份留一份，可回收一份");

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
    let a = deltas.iter().find(|d| d.path.ends_with("a")).expect("a 应有变化");
    assert_eq!(a.kind, DeltaKind::Grew);
    assert!(a.new_size > a.old_size);

    let b = deltas.iter().find(|d| d.path.ends_with("b")).expect("b 应为新增");
    assert_eq!(b.kind, DeltaKind::Added);
    assert_eq!(b.old_size, 0);

    fs::remove_dir_all(&root).ok();
}
