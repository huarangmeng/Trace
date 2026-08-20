//! 风险规则（★ 最关键，纯逻辑、无副作用）。
//!
//! 清理链路的安全底线：
//! 文件/目录 → 识别来源 → 是否可再生成 → 风险分级 → 解释文案。
//! 产出的分级 + 解释直接驱动 UI 卡片，并约束 cleaner 只能删已注册来源。
//!
//! 规则以**数据表驱动**：新增一个可清理来源 = 往 `known_sources()` 加一条。

use std::path::PathBuf;

mod registry;

#[cfg(test)]
mod tests;

pub use registry::known_sources;

/// 清理风险分级。任何清理项都必须携带一个分级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    /// 可安全清理，可再生成，无副作用（如编译缓存）。
    Safe,
    /// 需用户审阅，可能影响体验或需重新下载（如包缓存）。
    Review,
    /// 危险，可能造成数据/配置丢失，必须显式二次确认。
    Dangerous,
}

impl RiskLevel {
    /// 供 FFI 传递的稳定编码：1=safe,2=review,3=dangerous。
    pub fn code(self) -> u32 {
        match self {
            RiskLevel::Safe => 1,
            RiskLevel::Review => 2,
            RiskLevel::Dangerous => 3,
        }
    }

    /// 是否需要显式二次确认才能删除。
    pub fn requires_confirm(self) -> bool {
        matches!(self, RiskLevel::Dangerous)
    }
}

/// 一条可清理来源的规则（静态数据）。
#[derive(Debug, Clone, Copy)]
pub struct SourceRule {
    /// 稳定标识（FFI/清理器按此引用，不用路径）。
    pub id: &'static str,
    /// 展示名，如 "Xcode DerivedData"。
    pub display_name: &'static str,
    /// 风险分级。
    pub risk: RiskLevel,
    /// 删除后是否可自动再生成（编译/下载重建）。
    pub regenerable: bool,
    /// 影响解释文案，直接展示给用户。
    pub explanation: &'static str,
    /// 相对家目录的路径（如 "Library/Developer/Xcode/DerivedData"）。
    pub rel_path: &'static str,
}

impl SourceRule {
    /// 解析为绝对路径（基于给定的家目录）。
    pub fn resolve(&self, home: &std::path::Path) -> PathBuf {
        home.join(self.rel_path)
    }
}

/// 按 id 查一条来源规则。
pub fn source_by_id(id: &str) -> Option<&'static SourceRule> {
    known_sources().iter().find(|s| s.id == id)
}
