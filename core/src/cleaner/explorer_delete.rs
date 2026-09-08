//! 磁盘浏览器的「任意路径」安全删除链路。
//!
//! 与既有按 `id` 的来源清理（`cleaner::execute`）互补：浏览器里用户可选中
//! **任意路径**删除，因此不能沿用「路径由 rules 解析、不接受任意路径」的做法。
//! 但安全底线不变（AGENTS.md §4/§5、product-design §4）：**任何删除都先经
//! Rust 侧评估分级 + 解释 + 确认，绝不允许 UI 直接删**。评估与拦截都收敛在这里。
//!
//! 分级策略（先拦截、再识别、最后启发式）：
//! 1. **受保护路径**：根 `/`、系统目录、家目录本身及其顶层关键目录（`~`、
//!    `~/Library` 本身、`~/Documents` 等）→ `Protected`，一律拒绝删除。
//! 2. **已知 rules 来源**：命中注册表某来源的解析路径 → 用其风险分级与解释。
//! 3. **启发式**：可再生成的缓存/构建产物（`Caches`、`node_modules`、`target`
//!    …）→ `Safe`；位于用户内容区（`Documents`/`Desktop`/`Pictures` …）→
//!    `Dangerous`；其余 → `Review`。

use std::path::{Component, Path, PathBuf};

use super::{disposition, DeleteMode};
use crate::rules::{known_sources, RiskLevel};

/// 对某路径的删除评估结果。
#[derive(Debug, Clone)]
pub struct DeleteAssessment {
    /// 风险分级。
    pub risk: RiskLevel,
    /// 是否受保护（禁止删除）。受保护时 `risk` 为 `Dangerous` 仅作展示。
    pub protected: bool,
    /// 面向用户的解释文案。
    pub explanation: String,
}

impl DeleteAssessment {
    /// 是否需要显式二次确认（dangerous 或受保护）。受保护即便确认也不会删。
    pub fn requires_confirm(&self) -> bool {
        self.protected || self.risk.requires_confirm()
    }
}

/// 删除任意路径的结果（比来源清理多一个 `Protected`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    /// 受保护路径，拒绝删除（不可越过）。
    Protected,
    /// 需要二次确认但未提供。
    ConfirmRequired,
    /// 路径不存在。
    NotPresent,
    /// 删除时 IO 错误。
    IoError,
}

impl DeleteOutcome {
    /// 稳定编码供 FFI：0删除/1受保护/2需确认/3不存在/4错误。
    pub fn code(self) -> u32 {
        match self {
            DeleteOutcome::Deleted => 0,
            DeleteOutcome::Protected => 1,
            DeleteOutcome::ConfirmRequired => 2,
            DeleteOutcome::NotPresent => 3,
            DeleteOutcome::IoError => 4,
        }
    }
}

/// 评估某路径的删除风险（只读解析父目录、无写入副作用）。使用当前用户家目录判定保护范围。
pub fn assess(path: &Path) -> DeleteAssessment {
    assess_in(&home_dir(), path)
}

/// 评估（指定家目录，便于测试）。
pub fn assess_in(home: &Path, path: &Path) -> DeleteAssessment {
    let lexical = normalize(path);
    let lexical_protected = is_protected(home, &lexical);
    // Cheap ancestor resolution for truthful risk labels; do not follow the leaf link.
    let normalized_home = std::fs::canonicalize(home).unwrap_or_else(|_| normalize(home));
    let norm = path
        .parent()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .zip(path.file_name())
        .map(|(p, n)| p.join(n))
        .unwrap_or_else(|| {
            lexical
                .strip_prefix(normalize(home))
                .map(|p| normalized_home.join(p))
                .unwrap_or_else(|_| lexical.clone())
        });
    let home = normalized_home.as_path();

    // 1) 受保护路径：一律拒绝。
    if is_protected(home, &norm) || lexical_protected {
        return DeleteAssessment {
            risk: RiskLevel::Dangerous,
            protected: true,
            explanation: "系统或账户关键目录，禁止在此删除，以免损坏系统或丢失个人数据。"
                .to_string(),
        };
    }

    // 2) 命中已知 rules 来源：沿用其分级与解释（保持与清理卡片一致）。
    for rule in known_sources() {
        let resolved = normalize(&rule.resolve(home));
        if norm == resolved || norm.starts_with(&resolved) {
            return DeleteAssessment {
                risk: rule.risk,
                protected: false,
                explanation: rule.explanation.to_string(),
            };
        }
    }

    // 3) 启发式分级。
    heuristic(home, &norm)
}

/// 删除任意路径：先评估，受保护拒绝、需确认而未确认拒绝，否则删除。
/// **删除前一定经过 `assess`**，UI 无法绕过。使用当前用户家目录。
pub fn delete_path(path: &Path, confirm: bool) -> DeleteOutcome {
    delete_path_mode(path, DeleteMode::Permanent, confirm)
}
pub fn delete_path_mode(path: &Path, mode: DeleteMode, confirm: bool) -> DeleteOutcome {
    delete_path_mode_in(&home_dir(), path, mode, confirm)
}

/// 删除（指定家目录，便于测试）。
#[cfg(test)]
pub fn delete_path_in(home: &Path, path: &Path, confirm: bool) -> DeleteOutcome {
    delete_path_mode_in(home, path, DeleteMode::Permanent, confirm)
}

pub(super) fn delete_path_mode_in(
    home: &Path,
    path: &Path,
    mode: DeleteMode,
    confirm: bool,
) -> DeleteOutcome {
    if assess_in(home, path).protected {
        return DeleteOutcome::Protected;
    }
    let resolved;
    // Resolve ancestors but not the final symlink: removing a link never removes its target.
    if !path.is_absolute() {
        return DeleteOutcome::Protected;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        resolved = match std::fs::canonicalize(parent) {
            Ok(parent) => parent.join(name),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DeleteOutcome::NotPresent,
            Err(_) => return DeleteOutcome::IoError,
        };
    } else {
        return DeleteOutcome::Protected;
    }
    let path = resolved.as_path();
    let canonical_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.into());
    let assessment = assess_in(&canonical_home, path);

    // 受保护：即使 confirm=true 也不删。
    if assessment.protected {
        return DeleteOutcome::Protected;
    }
    // 需确认而未确认：拒绝。
    if assessment.requires_confirm() && !confirm {
        return DeleteOutcome::ConfirmRequired;
    }

    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DeleteOutcome::NotPresent,
        Err(_) => return DeleteOutcome::IoError,
        Ok(_) => {}
    }
    crate::disk::browser_session::cancel_related(path);
    match disposition::remove(path, mode) {
        Ok(()) => DeleteOutcome::Deleted,
        Err(_) => DeleteOutcome::IoError,
    }
}

// ---- 内部：保护判定与启发式 ----

/// 规范化：去掉 `.`、解析 `..`（纯词法，不触盘），得到用于比较的绝对形式。
/// 不使用 `canonicalize`（会触盘且要求路径存在），词法归一足以做前缀保护判断。
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 是否为受保护路径：根、系统目录、家目录本身与其顶层关键目录。
///
/// 判定顺序很关键：先放行「家目录内部的用户空间」，再对其余路径套用系统目录
/// 保护。这样即便家目录物理上位于某个系统前缀下（如测试用的临时目录在
/// `/var/folders`），用户自己家目录内的项仍可被正常评估删除；而 `/System`、
/// `/usr`、`/var` 等系统目录（不在家目录内）依旧一律拒绝。
fn is_protected(home: &Path, norm: &Path) -> bool {
    // 根本身。
    if norm == Path::new("/") || norm.as_os_str().is_empty() {
        return true;
    }
    // 家目录本身。
    if norm == home {
        return true;
    }
    // 家目录下的顶层关键目录本身（可删其“子内容”，但不允许删掉这些目录本体）。
    const HOME_TOP: &[&str] = &[
        "Library",
        "Documents",
        "Desktop",
        "Downloads",
        "Pictures",
        "Movies",
        "Music",
        "Public",
        "Applications",
        ".ssh",
        ".gnupg",
    ];
    for top in HOME_TOP {
        if norm == home.join(top) {
            return true;
        }
    }
    // 严格位于家目录内部（比上面顶层目录更深）→ 属于用户空间，放行给分级评估。
    if norm.starts_with(home) {
        return false;
    }

    // 家目录之外：套用系统目录保护。路径本身或其子孙命中任一系统根即拒绝。
    const SYSTEM_ROOTS: &[&str] = &[
        "/System",
        "/Library",
        "/bin",
        "/sbin",
        "/usr",
        "/etc",
        "/var",
        "/private",
        "/Applications",
        "/cores",
        "/dev",
        "/opt",
        "/Volumes",
        "/Users", // 其他用户家目录 / /Users 本体
    ];
    for root in SYSTEM_ROOTS {
        let r = Path::new(root);
        if norm == r || norm.starts_with(r) {
            return true;
        }
    }
    false
}

/// 启发式分级：目录名/位置推断可再生成性与风险。
fn heuristic(home: &Path, norm: &Path) -> DeleteAssessment {
    let lower = norm.to_string_lossy().to_lowercase();

    // 可再生成的缓存 / 构建产物：Safe。
    const REGEN_MARKERS: &[&str] = &[
        "/caches/",
        "/cache/",
        "/deriveddata/",
        "/node_modules",
        "/.gradle/",
        "/target/",
        "/build/",
        "/.next/",
        "/dist/",
        "/tmp/",
        "/logs/",
        "/.cache/",
    ];
    if REGEN_MARKERS.iter().any(|m| lower.contains(m)) {
        return DeleteAssessment {
            risk: RiskLevel::Safe,
            protected: false,
            explanation: "看起来是缓存或可重新生成的构建产物，删除后通常会自动重建。".to_string(),
        };
    }

    // 用户内容区：Dangerous（可能是不可再生成的个人文件）。
    const USER_CONTENT: &[&str] = &["Documents", "Desktop", "Pictures", "Movies", "Music"];
    for dir in USER_CONTENT {
        if norm.starts_with(home.join(dir)) {
            return DeleteAssessment {
                risk: RiskLevel::Dangerous,
                protected: false,
                explanation:
                    "位于个人文档 / 桌面 / 媒体目录，可能是不可再生成的重要文件，请确认后再删除。"
                        .to_string(),
            };
        }
    }

    // 其余：Review（需用户审阅）。
    DeleteAssessment {
        risk: RiskLevel::Review,
        protected: false,
        explanation: "未识别为标准缓存，删除前请确认其中不含需要保留的内容。".to_string(),
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}
