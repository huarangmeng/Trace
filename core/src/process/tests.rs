//! 进程分类单测：纯逻辑，不依赖真实进程。

use super::classification::{classify, is_probably_idle, ProcKind};
use super::sys::RawProc;
use super::{assess_terminate, TerminateRisk, DEFAULT_IDLE_THRESHOLD_SECS};

fn raw(path: &str, name: &str) -> RawProc {
    RawProc {
        pid: 100,
        ppid: 1,
        name: name.to_string(),
        path: path.to_string(),
        rss: 0,
        start_secs: 0,
    }
}

#[test]
fn classifies_gradle_daemon() {
    let p = raw(
        "/Users/x/.sdkman/.../bin/java",
        "GradleDaemon",
    );
    assert_eq!(classify(&p), ProcKind::GradleDaemon);
}

#[test]
fn classifies_kotlin_daemon() {
    let p = raw("/usr/bin/java", "KotlinCompileDaemon");
    assert_eq!(classify(&p), ProcKind::KotlinDaemon);
}

#[test]
fn daemon_wins_over_plain_java() {
    // 跑在 JVM 上的 daemon 不应被误判成普通 Java。
    let gradle = raw("/opt/jdk/bin/java", "gradle daemon worker");
    assert_eq!(classify(&gradle), ProcKind::GradleDaemon);

    let plain = raw("/opt/jdk/bin/java", "java");
    assert_eq!(classify(&plain), ProcKind::Java);
}

#[test]
fn classifies_simulator_and_adb() {
    let sim = raw("/Library/Developer/CoreSimulator/.../launchd_sim", "launchd_sim");
    assert_eq!(classify(&sim), ProcKind::Simulator);

    let adb = raw("/Users/x/Library/Android/sdk/platform-tools/adb", "adb");
    assert_eq!(classify(&adb), ProcKind::Adb);
}

#[test]
fn classifies_other() {
    let p = raw("/usr/sbin/cfprefsd", "cfprefsd");
    assert_eq!(classify(&p), ProcKind::Other);
}

#[test]
fn idle_only_for_long_lived_daemons() {
    // 长存活的 Gradle Daemon 视为疑似空闲。
    assert!(is_probably_idle(ProcKind::GradleDaemon, 7200, 3600));
    // 刚启动的不算。
    assert!(!is_probably_idle(ProcKind::GradleDaemon, 60, 3600));
    // 非 daemon 类别不参与该判定。
    assert!(!is_probably_idle(ProcKind::Node, 99999, 3600));
}

#[test]
fn idle_daemon_is_safe_to_terminate() {
    // 长存活的空闲 Gradle Daemon：安全终止。
    let a = assess_terminate(ProcKind::GradleDaemon, DEFAULT_IDLE_THRESHOLD_SECS + 1);
    assert_eq!(a.risk, TerminateRisk::Safe);
    assert!(!a.requires_confirm());
}

#[test]
fn active_daemon_needs_review() {
    // 刚启动的 daemon 未达空闲阈值：需审阅但不强制确认。
    let a = assess_terminate(ProcKind::KotlinDaemon, 10);
    assert_eq!(a.risk, TerminateRisk::Review);
    assert!(!a.requires_confirm());
}

#[test]
fn dev_tools_need_review() {
    // 开发工具（Simulator/adb 等）：审阅级别。
    assert_eq!(assess_terminate(ProcKind::Simulator, 0).risk, TerminateRisk::Review);
    assert_eq!(assess_terminate(ProcKind::Docker, 0).risk, TerminateRisk::Review);
}

#[test]
fn unknown_process_is_dangerous_and_needs_confirm() {
    // 未识别进程默认危险，必须二次确认。
    let a = assess_terminate(ProcKind::Other, 99999);
    assert_eq!(a.risk, TerminateRisk::Dangerous);
    assert!(a.requires_confirm());
}
