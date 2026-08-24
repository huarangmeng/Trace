//! Trace 核心库入口。
//!
//! 分层铁律（见 AGENTS.md / docs）：判断、统计、分级全在 Rust Core，
//! Swift 只渲染。系统数据走原生 API，不解析 ps/top/vm_stat 文本。
//!
//! M0 阶段仅打通 swift-bridge：core 暴露一个返回数字的桥接函数，
//! 各业务模块先立骨架（空实现），后续里程碑逐个填充。

pub mod cleaner;
pub mod disk;
pub mod memory;
pub mod permission;
pub mod process;
pub mod rules;
pub mod snapshot;

mod ffi;

/// M0 冒烟：返回一个固定数字，验证 Swift 能调到 Rust。
/// 后续会被真实的 memory/disk 概览接口取代。
pub fn health_number() -> i64 {
    42
}
