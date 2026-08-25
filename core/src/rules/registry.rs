//! 可清理来源的注册表（数据表）。
//!
//! 新增来源只需往这里加一条 `SourceRule`。风险分级原则：
//! - Safe：纯缓存/编译产物，删了会自动重建，无数据损失。
//! - Review：需重新下载或影响体验（包缓存、模拟器运行时）。
//! - Dangerous：可能含不可再生成内容（如归档产物），必须二次确认。

use super::{RiskLevel, SourceRule};

/// 全部已知可清理来源（静态）。
pub fn known_sources() -> &'static [SourceRule] {
    &SOURCES
}

static SOURCES: &[SourceRule] = &[
    // ---- Xcode / iOS ----
    SourceRule {
        id: "xcode.derived_data",
        display_name: "Xcode DerivedData",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "Xcode 编译缓存。删除后首次重新编译对应项目会变慢，不影响源码。",
        rel_path: "Library/Developer/Xcode/DerivedData",
    },
    SourceRule {
        id: "xcode.archives",
        display_name: "Xcode Archives",
        risk: RiskLevel::Dangerous,
        regenerable: false,
        explanation: "已归档的构建产物（含用于上架/分发的历史版本），删除后无法恢复。",
        rel_path: "Library/Developer/Xcode/Archives",
    },
    SourceRule {
        id: "xcode.device_support",
        display_name: "iOS DeviceSupport",
        risk: RiskLevel::Review,
        regenerable: true,
        explanation: "旧 iOS 版本调试符号缓存。删除后连接对应设备调试时会重新生成。",
        rel_path: "Library/Developer/Xcode/iOS DeviceSupport",
    },
    SourceRule {
        id: "coresimulator.caches",
        display_name: "CoreSimulator Caches",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "模拟器缓存。删除后模拟器会重新生成，不影响已安装的模拟器。",
        rel_path: "Library/Developer/CoreSimulator/Caches",
    },
    // ---- Android / Gradle / Kotlin ----
    SourceRule {
        id: "gradle.caches",
        display_name: "Gradle Cache",
        risk: RiskLevel::Review,
        regenerable: true,
        explanation: "Gradle 依赖与构建缓存。删除后下次构建会重新下载依赖，耗时且耗流量。",
        rel_path: ".gradle/caches",
    },
    SourceRule {
        id: "android.avd",
        display_name: "Android AVD",
        risk: RiskLevel::Dangerous,
        regenerable: false,
        explanation: "Android 虚拟设备镜像（含其中的数据）。删除会丢失该模拟器内的所有数据。",
        rel_path: ".android/avd",
    },
    // ---- JS 生态 ----
    SourceRule {
        id: "npm.cache",
        display_name: "npm Cache",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "npm 下载缓存。删除后重新安装依赖会重新下载。",
        rel_path: ".npm/_cacache",
    },
    SourceRule {
        id: "pnpm.store",
        display_name: "pnpm Store",
        risk: RiskLevel::Review,
        regenerable: true,
        explanation: "pnpm 全局内容寻址仓库。删除后所有项目下次安装会重新下载。",
        rel_path: "Library/pnpm/store",
    },
    SourceRule {
        id: "yarn.cache",
        display_name: "Yarn Cache",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "Yarn 下载缓存。删除后重新安装依赖会重新下载。",
        rel_path: "Library/Caches/Yarn",
    },
    SourceRule {
        id: "bun.cache",
        display_name: "bun Cache",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "bun 全局安装缓存。删除后重新安装依赖会重新下载。",
        rel_path: ".bun/install/cache",
    },
    // ---- Rust / iOS 包管理 / Homebrew ----
    SourceRule {
        id: "cargo.registry_cache",
        display_name: "Cargo Registry Cache",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "Cargo 下载的 crate 缓存。删除后重新构建会重新下载。",
        rel_path: ".cargo/registry/cache",
    },
    SourceRule {
        id: "cocoapods.cache",
        display_name: "CocoaPods Cache",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "CocoaPods 下载缓存。删除后 pod install 会重新下载。",
        rel_path: "Library/Caches/CocoaPods",
    },
    SourceRule {
        id: "homebrew.cache",
        display_name: "Homebrew Cache",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "Homebrew 下载的安装包缓存。删除不影响已安装的软件。",
        rel_path: "Library/Caches/Homebrew",
    },
    // ---- Docker ----
    SourceRule {
        id: "docker.cache",
        display_name: "Docker Desktop Cache",
        risk: RiskLevel::Safe,
        regenerable: true,
        explanation: "Docker Desktop 缓存。删除不影响镜像/容器/卷，重启后按需重建。",
        rel_path: "Library/Caches/com.docker.docker",
    },
];
