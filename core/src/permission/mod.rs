//! 权限探测：判断 Trace 是否已获得「完全磁盘访问权限」(Full Disk Access, FDA)。
//!
//! 背景：macOS 的 TCC 把「完全磁盘访问」列为**不可编程申请**的权限——App 无法
//! 主动弹出授权框，用户只能自己去「系统设置 → 隐私与安全性 → 完全磁盘访问权限」
//! 手动开启。因此我们能做的只有两件事：
//!   1. **检测**当前是否已授权（本模块）；
//!   2. 未授权时由 UI 引导用户一键跳到该设置面板（Swift 侧）。
//!
//! 检测手段（不申请、无副作用）：尝试读取一个**仅在拥有 FDA 时才可访问**的
//! 受保护路径。TCC 的数据库目录 `~/Library/Application Support/com.apple.TCC`
//! 正是这样的路径——没有 FDA 时 `read_dir` 会因权限被拒失败（且**不会**触发
//! 逐目录授权弹窗，因为它不属于「文稿/桌面/下载」这类会自动弹窗的目录）。
//!
//! 判断只读、无写入，符合「探测不产生副作用」。逻辑收敛在 Rust（AGENTS §5）。

use std::path::PathBuf;

/// 返回最可靠的 FDA 受保护探针路径：`~/Library/Application Support/com.apple.TCC`。
fn probe_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let mut p = PathBuf::from(home);
    p.push("Library/Application Support/com.apple.TCC");
    Some(p)
}

/// 是否已拥有「完全磁盘访问权限」。
///
/// 通过尝试读取 TCC 保护目录判断：能成功列举 ⇒ 已授权；被拒/不存在 ⇒ 未授权。
/// 该探测只读，不写入、不申请，也不会触发逐目录授权弹窗。
pub fn has_full_disk_access() -> bool {
    match probe_path() {
        Some(path) => std::fs::read_dir(&path).is_ok(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_path_points_at_tcc_dir() {
        // HOME 存在时，探针应指向 TCC 目录；不真正断言授权与否（依赖运行环境）。
        if std::env::var_os("HOME").is_some() {
            let p = probe_path().expect("HOME 存在时应有探针路径");
            assert!(p.ends_with("com.apple.TCC"), "探针应指向 TCC 目录");
        }
    }

    #[test]
    fn has_full_disk_access_is_deterministic() {
        // 同一进程内多次调用结果一致（无副作用、可重复）。
        let a = has_full_disk_access();
        let b = has_full_disk_access();
        assert_eq!(a, b);
    }
}
