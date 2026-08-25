//! 进程分类：把原始进程识别成开发者关心的类别。
//!
//! 结合可执行路径 + 命令名 + 常见特征串判定。纯逻辑、无副作用，便于单测。

use super::sys::RawProc;

/// 进程类别。用于聚合展示（"Gradle Daemon 3 个 / 共 10.8GB"）与清理建议。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcKind {
    GradleDaemon,
    KotlinDaemon,
    Simulator,
    Adb,
    Node,
    Java,
    Docker,
    Xcode,
    AndroidStudio,
    Other,
}

impl ProcKind {
    /// 供 FFI 传递的稳定编码。
    pub fn code(self) -> u32 {
        match self {
            ProcKind::GradleDaemon => 1,
            ProcKind::KotlinDaemon => 2,
            ProcKind::Simulator => 3,
            ProcKind::Adb => 4,
            ProcKind::Node => 5,
            ProcKind::Java => 6,
            ProcKind::Docker => 7,
            ProcKind::Xcode => 8,
            ProcKind::AndroidStudio => 9,
            ProcKind::Other => 0,
        }
    }

    /// 人类可读标签。
    pub fn label(self) -> &'static str {
        match self {
            ProcKind::GradleDaemon => "Gradle Daemon",
            ProcKind::KotlinDaemon => "Kotlin Daemon",
            ProcKind::Simulator => "Simulator",
            ProcKind::Adb => "adb",
            ProcKind::Node => "Node",
            ProcKind::Java => "Java",
            ProcKind::Docker => "Docker",
            ProcKind::Xcode => "Xcode",
            ProcKind::AndroidStudio => "Android Studio",
            ProcKind::Other => "Other",
        }
    }
}

/// 依据可执行路径 + 命令名识别进程类别。
///
/// 判定用 path + name 的合并小写串做特征匹配。顺序有讲究：更具体的
/// （Gradle/Kotlin Daemon）优先于泛化的（Java）。
pub fn classify(proc: &RawProc) -> ProcKind {
    let hay = format!("{} {}", proc.path, proc.name).to_lowercase();

    // 具体的 daemon 特征（都跑在 JVM 上，必须先于 Java 判定）。
    if hay.contains("gradledaemon") || hay.contains("gradle") && hay.contains("daemon") {
        return ProcKind::GradleDaemon;
    }
    if hay.contains("kotlincompiledaemon") || hay.contains("kotlin") && hay.contains("daemon") {
        return ProcKind::KotlinDaemon;
    }
    if hay.contains("simulator") || hay.contains("coresimulator") || hay.contains("simruntime") {
        return ProcKind::Simulator;
    }
    if hay.contains("android studio") || hay.contains("androidstudio") {
        return ProcKind::AndroidStudio;
    }
    if hay.contains("/adb") || proc.name == "adb" {
        return ProcKind::Adb;
    }
    if hay.contains("docker") {
        return ProcKind::Docker;
    }
    if hay.contains("xcode") {
        return ProcKind::Xcode;
    }
    if hay.contains("node") {
        return ProcKind::Node;
    }
    if hay.contains("java") || hay.contains("jdk") || hay.contains("jbr") {
        return ProcKind::Java;
    }
    ProcKind::Other
}

/// 判定某进程是否"疑似空闲"：存活时间超过阈值。
///
/// 说明：libproc 无直接"最近任务时间"，M2 先用**存活时长**作为空闲的近似
/// 信号（配合类别），供"终止空闲 Daemon / 未使用 Simulator"的提示。真正的
/// "N 小时无任务"需结合 CPU 时间采样，留待后续增强。
///
/// 覆盖类别：构建 daemon（Gradle/Kotlin）+ Simulator 运行时。三者都可安全终止，
/// 下次构建/启动模拟器时自动重建，不影响源码与已安装内容。
pub fn is_probably_idle(kind: ProcKind, uptime_secs: u64, idle_threshold_secs: u64) -> bool {
    matches!(
        kind,
        ProcKind::GradleDaemon | ProcKind::KotlinDaemon | ProcKind::Simulator
    ) && uptime_secs >= idle_threshold_secs
}
