//! 进程分类单测：纯逻辑，不依赖真实进程。

use super::classification::{classify, is_probably_idle, ProcKind};
use super::sys::RawProc;
use super::{assess_terminate, Process, ProcessTree, TerminateRisk, DEFAULT_IDLE_THRESHOLD_SECS};
use std::collections::HashMap;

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

/// 用 (pid, ppid) 列表构造一棵最小进程树，供 app_root 归并测试。
fn tree(edges: &[(i32, i32)]) -> ProcessTree {
    let procs: Vec<Process> = edges
        .iter()
        .map(|&(pid, ppid)| Process {
            pid,
            ppid,
            name: format!("p{pid}"),
            path: String::new(),
            rss: 0,
            kind: ProcKind::Other,
            uptime_secs: 0,
            children: Vec::new(),
        })
        .collect();
    let mut index = HashMap::new();
    for (i, p) in procs.iter().enumerate() {
        index.insert(p.pid, i);
    }
    ProcessTree {
        procs,
        index,
        roots: Vec::new(),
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
    // 长存活的 Simulator 也视为疑似未使用。
    assert!(is_probably_idle(ProcKind::Simulator, 7200, 3600));
    // 刚启动的不算。
    assert!(!is_probably_idle(ProcKind::GradleDaemon, 60, 3600));
    // 非 daemon / 非 Simulator 类别不参与该判定。
    assert!(!is_probably_idle(ProcKind::Node, 99999, 3600));
}

#[test]
fn idle_simulator_is_safe_to_terminate() {
    // 长存活疑似未使用的 Simulator：可安全终止以释放内存。
    let a = assess_terminate(ProcKind::Simulator, DEFAULT_IDLE_THRESHOLD_SECS + 1);
    assert_eq!(a.risk, TerminateRisk::Safe);
    assert!(!a.requires_confirm());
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

#[test]
fn app_root_groups_children_under_top_app() {
    // launchd(1) → app(100) → helper(200) → renderer(300)
    let t = tree(&[(100, 1), (200, 100), (300, 200)]);
    // 所有后代都归并到顶层 app 100。
    assert_eq!(t.app_root_pid(300), 100);
    assert_eq!(t.app_root_pid(200), 100);
    assert_eq!(t.app_root_pid(100), 100);
}

#[test]
fn app_root_of_top_level_is_itself() {
    let t = tree(&[(100, 1)]);
    assert_eq!(t.app_root_pid(100), 100);
}

#[test]
fn app_root_stops_when_parent_missing() {
    // 父进程 999 不在快照内：child 500 自己即为根。
    let t = tree(&[(500, 999)]);
    assert_eq!(t.app_root_pid(500), 500);
}

#[test]
fn app_root_survives_cyclic_ppid() {
    // 异常：两进程互为父子形成环，不能死循环。
    let t = tree(&[(10, 11), (11, 10)]);
    // 有界遍历后返回某个 pid，不 panic / 不挂起。
    let r = t.app_root_pid(10);
    assert!(r == 10 || r == 11);
}
