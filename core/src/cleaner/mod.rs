//! 清理引擎。
//!
//! 强约束（AGENTS.md §5，安全底线）：
//! - 清理器**不得绕过 `rules`**：`execute` 只接受来源 `id`，**路径由 rules 解析**，
//!   调用方无法传入任意路径 —— 从签名上杜绝"误删任意目录"。
//! - `dangerous` 级别必须显式二次确认（`confirm == true`）才执行。
//!
//! 状态机精简：preview（发现+估算）→ execute（确认后删除），无中间态。

use std::path::{Path, PathBuf};

use crate::disk::{scan, ScanConfig};
use crate::rules::{known_sources, source_by_id, RiskLevel};

#[cfg(test)]
mod tests;

/// 一个可清理候选：本机存在的已知来源 + 其当前占用。
#[derive(Debug, Clone)]
pub struct CleanCandidate {
    pub id: &'static str,
    pub display_name: &'static str,
    pub risk: RiskLevel,
    pub explanation: &'static str,
    pub path: PathBuf,
    /// 当前占用（blocks*512，已去重）。
    pub size_bytes: u64,
}

/// 一次预览结果：本机实际存在的可清理来源列表（按体积降序）。
#[derive(Debug, Clone, Default)]
pub struct CleanPlan {
    pub candidates: Vec<CleanCandidate>,
}

impl CleanPlan {
    /// 全部候选合计可释放体积。
    pub fn total_bytes(&self) -> u64 {
        self.candidates.iter().map(|c| c.size_bytes).sum()
    }
}

/// 执行清理的结果。刻意简单，不引入无意义中间态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanOutcome {
    /// 删除成功，返回释放的字节数由调用方从 preview 获知。
    Deleted,
    /// 未知来源 id。
    UnknownSource,
    /// 该来源在本机不存在，无需清理。
    NotPresent,
    /// 需要二次确认但未提供（dangerous 且 confirm=false）。
    ConfirmRequired,
    /// 删除时发生 IO 错误。
    IoError,
}

impl CleanOutcome {
    /// 供 FFI 传递的稳定编码。
    pub fn code(self) -> u32 {
        match self {
            CleanOutcome::Deleted => 0,
            CleanOutcome::UnknownSource => 1,
            CleanOutcome::NotPresent => 2,
            CleanOutcome::ConfirmRequired => 3,
            CleanOutcome::IoError => 4,
        }
    }
}

/// 预览：发现本机存在的已知来源并估算可回收体积。使用当前用户家目录。
pub fn preview() -> CleanPlan {
    match home_dir() {
        Some(home) => preview_in(&home),
        None => CleanPlan::default(),
    }
}

/// 预览（指定家目录，便于测试）。
pub fn preview_in(home: &Path) -> CleanPlan {
    let mut candidates = Vec::new();
    for rule in known_sources() {
        let path = rule.resolve(home);
        if !path.exists() {
            continue;
        }
        // 估算占用：对该来源目录做一次扫描（只取合计，深度浅即可）。
        let mut cfg = ScanConfig::new(path.clone());
        cfg.max_depth = 0; // 只需合计体积，不建深层树
        let (tree, _) = scan(cfg);
        candidates.push(CleanCandidate {
            id: rule.id,
            display_name: rule.display_name,
            risk: rule.risk,
            explanation: rule.explanation,
            path,
            size_bytes: tree.size_bytes,
        });
    }
    candidates.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    CleanPlan { candidates }
}

/// 执行清理：按来源 id 删除。**路径由 rules 解析，不接受任意路径**。
/// `dangerous` 来源必须 `confirm == true`。使用当前用户家目录。
pub fn execute(source_id: &str, confirm: bool) -> CleanOutcome {
    match home_dir() {
        Some(home) => execute_in(&home, source_id, confirm),
        None => CleanOutcome::IoError,
    }
}

/// 执行清理（指定家目录，便于测试）。
pub fn execute_in(home: &Path, source_id: &str, confirm: bool) -> CleanOutcome {
    // 1) 来源必须已注册（不绕过 rules）。
    let rule = match source_by_id(source_id) {
        Some(r) => r,
        None => return CleanOutcome::UnknownSource,
    };

    // 2) dangerous 必须显式确认。
    if rule.risk.requires_confirm() && !confirm {
        return CleanOutcome::ConfirmRequired;
    }

    // 3) 路径由 rules 解析（调用方无法指定任意路径）。
    let path = rule.resolve(home);
    if !path.exists() {
        return CleanOutcome::NotPresent;
    }

    // 4) 删除该来源目录的内容。删目录本身后系统会按需重建。
    match remove_path(&path) {
        Ok(()) => CleanOutcome::Deleted,
        Err(()) => CleanOutcome::IoError,
    }
}

fn remove_path(path: &Path) -> Result<(), ()> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| ())?;
    let res = if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    res.map_err(|_| ())
}

/// 当前用户家目录（不引入额外依赖）。
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}
