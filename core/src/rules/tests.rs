//! rules 单测：注册表不变量 + 分级语义。

use super::{known_sources, source_by_id, RiskLevel};
use std::collections::HashSet;

#[test]
fn ids_are_unique() {
    let mut seen = HashSet::new();
    for s in known_sources() {
        assert!(seen.insert(s.id), "重复的来源 id: {}", s.id);
    }
}

#[test]
fn dangerous_requires_confirm() {
    for s in known_sources() {
        assert_eq!(
            s.risk.requires_confirm(),
            s.risk == RiskLevel::Dangerous,
            "只有 dangerous 需二次确认: {}",
            s.id
        );
    }
}

#[test]
fn non_regenerable_is_never_safe() {
    // 不可再生成的内容删了就没了，绝不能标成 Safe（会被默认清理）。
    for s in known_sources() {
        if !s.regenerable {
            assert_ne!(
                s.risk,
                RiskLevel::Safe,
                "不可再生成的来源不应为 Safe: {}",
                s.id
            );
        }
    }
}

#[test]
fn every_source_has_explanation() {
    for s in known_sources() {
        assert!(!s.explanation.is_empty(), "缺解释文案: {}", s.id);
        assert!(!s.display_name.is_empty(), "缺展示名: {}", s.id);
        assert!(!s.rel_path.is_empty(), "缺路径: {}", s.id);
    }
}

#[test]
fn resolve_joins_home() {
    let s = source_by_id("xcode.derived_data").expect("应存在");
    let home = std::path::Path::new("/Users/x");
    assert_eq!(
        s.resolve(home),
        std::path::PathBuf::from("/Users/x/Library/Developer/Xcode/DerivedData")
    );
}

#[test]
fn lookup_unknown_id_is_none() {
    assert!(source_by_id("does.not.exist").is_none());
}
