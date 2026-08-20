//! cleaner 单测：在临时"假家目录"里构造已知来源的固定路径，
//! 验证预览发现、安全删除、确认门槛、越权保护。**不碰真实用户文件**。

use super::{execute_in, preview_in, CleanOutcome};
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
