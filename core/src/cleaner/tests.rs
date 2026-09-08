//! cleaner 单测：在临时"假家目录"里构造已知来源的固定路径，
//! 验证预览发现、安全删除、确认门槛、越权保护。**不碰真实用户文件**。

use super::{assess_in, delete_path_in, execute_in, preview_in, CleanOutcome, DeleteOutcome};
use crate::rules::RiskLevel;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn fake_home(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "trace-cleaner-test-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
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

#[test]
fn preview_finds_only_present_sources() {
    let home = fake_home("preview");
    // 造一个 Safe 来源（DerivedData）。
    write_file(
        &home.join("Library/Developer/Xcode/DerivedData/Proj/a.o"),
        5000,
    );
    // 其余来源不创建，不应出现在预览里。

    let plan = preview_in(&home);
    assert_eq!(plan.candidates.len(), 1, "只应发现存在的那一个来源");
    assert_eq!(plan.candidates[0].id, "xcode.derived_data");
    assert!(plan.candidates[0].size_bytes >= 5000);
    assert!(plan.total_bytes() >= 5000);

    fs::remove_dir_all(&home).ok();
}

#[test]
fn execute_deletes_safe_source() {
    let home = fake_home("del-safe");
    let target = home.join("Library/Developer/Xcode/DerivedData");
    write_file(&target.join("Proj/a.o"), 3000);
    assert!(target.exists());

    // Safe 来源无需 confirm。
    let outcome = execute_in(&home, "xcode.derived_data", false);
    assert_eq!(outcome, CleanOutcome::Deleted);
    assert!(!target.exists(), "目录应被删除");

    fs::remove_dir_all(&home).ok();
}

#[test]
fn dangerous_requires_confirm() {
    let home = fake_home("danger");
    let target = home.join("Library/Developer/Xcode/Archives");
    write_file(&target.join("app.xcarchive/info"), 1000);

    // 不确认：拒绝删除，且文件仍在。
    let out1 = execute_in(&home, "xcode.archives", false);
    assert_eq!(out1, CleanOutcome::ConfirmRequired);
    assert!(target.exists(), "未确认不应删除 dangerous 来源");

    // 确认后：删除。
    let out2 = execute_in(&home, "xcode.archives", true);
    assert_eq!(out2, CleanOutcome::Deleted);
    assert!(!target.exists());

    fs::remove_dir_all(&home).ok();
}

#[test]
fn unknown_source_is_rejected() {
    let home = fake_home("unknown");
    // 越权保护：未注册的 id 一律拒绝，不可能删任意路径。
    let outcome = execute_in(&home, "../../etc/passwd", true);
    assert_eq!(outcome, CleanOutcome::UnknownSource);

    fs::remove_dir_all(&home).ok();
}

#[test]
fn absent_source_reports_not_present() {
    let home = fake_home("absent");
    // 来源已注册但本机不存在。
    let outcome = execute_in(&home, "npm.cache", false);
    assert_eq!(outcome, CleanOutcome::NotPresent);

    fs::remove_dir_all(&home).ok();
}

// ---- 任意路径安全删除链路（磁盘浏览器） ----

#[test]
fn assess_protects_system_and_home_roots() {
    let home = fake_home("assess-protect");
    // 根、系统目录、家目录本身、家目录顶层关键目录：一律受保护。
    let protected: [PathBuf; 6] = [
        PathBuf::from("/"),
        PathBuf::from("/System/Library"),
        PathBuf::from("/usr/bin"),
        home.clone(),
        home.join("Library"),
        home.join("Documents"),
    ];
    for p in &protected {
        let a = assess_in(&home, p);
        assert!(a.protected, "应为受保护路径: {}", p.display());
        assert!(a.requires_confirm());
    }
    fs::remove_dir_all(&home).ok();
}

#[test]
fn assess_classifies_cache_as_safe() {
    let home = fake_home("assess-cache");
    // 家目录下的缓存目录（非顶层保护项）→ Safe。
    let cache = home.join("Library/Caches/com.example/blob");
    let a = assess_in(&home, &cache);
    assert!(!a.protected);
    assert_eq!(a.risk, RiskLevel::Safe);
    fs::remove_dir_all(&home).ok();
}

#[test]
fn assess_uses_known_source_rule() {
    let home = fake_home("assess-rule");
    // 命中已知来源（DerivedData=Safe）应沿用其分级。
    let dd = home.join("Library/Developer/Xcode/DerivedData/Proj");
    let a = assess_in(&home, &dd);
    assert!(!a.protected);
    assert_eq!(a.risk, RiskLevel::Safe);
    fs::remove_dir_all(&home).ok();
}

#[test]
fn assess_user_content_is_dangerous() {
    let home = fake_home("assess-doc");
    // 个人文档区里的文件（非 Documents 目录本体）→ Dangerous。
    let doc = home.join("Documents/thesis/final.pdf");
    let a = assess_in(&home, &doc);
    assert!(!a.protected);
    assert_eq!(a.risk, RiskLevel::Dangerous);
    assert!(a.requires_confirm());
    fs::remove_dir_all(&home).ok();
}

#[test]
fn delete_refuses_protected_even_with_confirm() {
    let home = fake_home("del-protected");
    // 试图删家目录顶层的 Documents 本体：即使 confirm=true 也必须拒绝。
    let docs = home.join("Documents");
    write_file(&docs.join("keep.txt"), 100);
    let out = delete_path_in(&home, &docs, true);
    assert_eq!(out, DeleteOutcome::Protected);
    assert!(docs.exists(), "受保护目录不应被删除");
    fs::remove_dir_all(&home).ok();
}

#[test]
fn delete_dangerous_requires_confirm_then_deletes() {
    let home = fake_home("del-danger");
    let target = home.join("Documents/notes/draft.md");
    write_file(&target, 200);

    // 未确认：拒绝，文件仍在。
    let out1 = delete_path_in(&home, &target, false);
    assert_eq!(out1, DeleteOutcome::ConfirmRequired);
    assert!(target.exists());

    // 确认后：删除。
    let out2 = delete_path_in(&home, &target, true);
    assert_eq!(out2, DeleteOutcome::Deleted);
    assert!(!target.exists());

    fs::remove_dir_all(&home).ok();
}

#[test]
fn delete_safe_cache_without_confirm() {
    let home = fake_home("del-safe-cache");
    let target = home.join("Library/Caches/com.example/blob.bin");
    write_file(&target, 500);
    // Safe（缓存）无需确认即可删。
    let out = delete_path_in(&home, &target, false);
    assert_eq!(out, DeleteOutcome::Deleted);
    assert!(!target.exists());
    fs::remove_dir_all(&home).ok();
}

#[test]
fn delete_blocks_traversal_escape() {
    let home = fake_home("del-escape");
    // 用 .. 逃逸到系统目录也应被规范化后拦下。
    let escape = home.join("Library/Caches/../../../../../../etc");
    let out = delete_path_in(&home, &escape, true);
    assert_eq!(out, DeleteOutcome::Protected, "词法归一后应命中系统保护");
    fs::remove_dir_all(&home).ok();
}

#[test]
fn both_modes_enforce_protection_and_confirmation() {
    use super::{explorer_delete::delete_path_mode_in, DeleteMode};
    let home = fake_home("modes");
    let file = home.join("Documents/important.txt");
    write_file(&file, 32);
    for mode in [DeleteMode::Trash, DeleteMode::Permanent] {
        assert_eq!(
            delete_path_mode_in(&home, &home, mode, true),
            DeleteOutcome::Protected
        );
        assert_eq!(
            delete_path_mode_in(&home, &file, mode, false),
            DeleteOutcome::ConfirmRequired
        );
        assert!(file.exists());
    }
    assert!(DeleteMode::from_code(2).is_none());
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn symlink_ancestors_cannot_hide_risk_and_dangling_leaf_is_removed() {
    use super::{explorer_delete::delete_path_mode_in, DeleteMode};
    use std::os::unix::fs::symlink;
    let home = fake_home("links");
    write_file(&home.join("Documents/important.txt"), 32);
    fs::create_dir_all(home.join("Library/Caches")).unwrap();
    symlink(home.join("Documents"), home.join("Library/Caches/alias")).unwrap();
    let alias = home.join("Library/Caches/alias/important.txt");
    assert_eq!(assess_in(&home, &alias).risk, RiskLevel::Dangerous);
    assert_eq!(
        delete_path_mode_in(&home, &alias, DeleteMode::Permanent, false),
        DeleteOutcome::ConfirmRequired
    );
    let link = home.join("Library/Caches/dangling");
    symlink(home.join("missing-target"), &link).unwrap();
    assert_eq!(
        delete_path_mode_in(&home, &link, DeleteMode::Permanent, true),
        DeleteOutcome::Deleted
    );
    assert!(fs::symlink_metadata(link).is_err());
    assert!(home.join("Documents/important.txt").exists());
    fs::remove_dir_all(home).unwrap();
}
