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

pub mod batch;
mod disposition;
mod explorer_delete;
pub use disposition::DeleteMode;
#[cfg(test)]
mod tests;

pub use explorer_delete::{assess, delete_path, delete_path_mode, DeleteAssessment, DeleteOutcome};
#[cfg(test)]
pub(crate) use explorer_delete::{assess_in, delete_path_in};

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
    /// 体积是否来自历史快照缓存（true=缓存值可能略旧，false=刚实扫）。
    pub from_cache: bool,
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

/// 预览（指定家目录，便于测试）。实扫每个来源，体积精确。
pub fn preview_in(home: &Path) -> CleanPlan {
    // 先筛出本机存在的来源。
    let present: Vec<&'static crate::rules::SourceRule> = known_sources()
        .iter()
        .filter(|rule| rule.resolve(home).exists())
        .collect();

    // 逐来源实扫占用。注意：磁盘 I/O 是瓶颈，多来源并发反而互相抢盘，
    // 故这里**串行**跑，每个来源内部用满并行（scan 默认线程数）。
    let mut candidates: Vec<CleanCandidate> = Vec::with_capacity(present.len());
    for rule in present {
        let path = rule.resolve(home);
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
            from_cache: false,
        });
    }
    candidates.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    CleanPlan { candidates }
}

/// 预览（快照提速版）：体积优先取历史快照缓存，秒出；仅当某来源无缓存时才实扫该项。
///
/// `max_age_secs`：缓存有效期，超过则视为过期需实扫。使用默认快照库。
/// 这解决"大缓存首次预览慢"：日常有定时快照后，预览几乎即时。
pub fn preview_cached(max_age_secs: i64) -> CleanPlan {
    match home_dir() {
        Some(home) => preview_cached_in(&home, max_age_secs),
        None => CleanPlan::default(),
    }
}

/// 预览（快照提速版，指定家目录）。
pub fn preview_cached_in(home: &Path, max_age_secs: i64) -> CleanPlan {
    let db = crate::snapshot::default_db_path();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let present: Vec<&'static crate::rules::SourceRule> = known_sources()
        .iter()
        .filter(|rule| rule.resolve(home).exists())
        .collect();

    let mut candidates: Vec<CleanCandidate> = Vec::with_capacity(present.len());
    for rule in present {
        let path = rule.resolve(home);

        // 先查快照缓存；命中且未过期则直接用，避免遍历大缓存。
        let cached = db
            .as_deref()
            .and_then(|d| crate::snapshot::cached_size(d, &path))
            .filter(|(_, taken_at)| now - *taken_at <= max_age_secs);

        let (size_bytes, from_cache) = match cached {
            Some((size, _)) => (size, true),
            None => {
                let mut cfg = ScanConfig::new(path.clone());
                cfg.max_depth = 0;
                let (tree, _) = scan(cfg);
                (tree.size_bytes, false)
            }
        };

        candidates.push(CleanCandidate {
            id: rule.id,
            display_name: rule.display_name,
            risk: rule.risk,
            explanation: rule.explanation,
            path,
            size_bytes,
            from_cache,
        });
    }
    candidates.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes));
    CleanPlan { candidates }
}

/// 执行清理：按来源 id 删除。**路径由 rules 解析，不接受任意路径**。
/// `dangerous` 来源必须 `confirm == true`。使用当前用户家目录。
pub fn execute(source_id: &str, confirm: bool) -> CleanOutcome {
    execute_mode(source_id, DeleteMode::Permanent, confirm)
}

pub fn execute_mode(source_id: &str, mode: DeleteMode, confirm: bool) -> CleanOutcome {
    match home_dir() {
        Some(home) => execute_mode_in(&home, source_id, mode, confirm),
        None => CleanOutcome::IoError,
    }
}

/// 执行清理（指定家目录，便于测试）。
pub fn execute_in(home: &Path, source_id: &str, confirm: bool) -> CleanOutcome {
    execute_mode_in(home, source_id, DeleteMode::Permanent, confirm)
}

fn execute_mode_in(home: &Path, source_id: &str, mode: DeleteMode, confirm: bool) -> CleanOutcome {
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
    match explorer_delete::delete_path_mode_in(home, &path, mode, confirm) {
        DeleteOutcome::Deleted => CleanOutcome::Deleted,
        DeleteOutcome::NotPresent => CleanOutcome::NotPresent,
        DeleteOutcome::ConfirmRequired => CleanOutcome::ConfirmRequired,
        DeleteOutcome::Protected | DeleteOutcome::IoError => CleanOutcome::IoError,
    }
}
/// 当前用户家目录（不引入额外依赖）。
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}
