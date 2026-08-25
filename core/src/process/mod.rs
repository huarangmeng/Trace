//! 进程分析。
//!
//! 用 `libproc`（见 `sys`）取全部进程，按 ppid 建进程树；每进程内存/存活时长；
//! `classification` 识别 Gradle/Kotlin Daemon、Simulator、adb 等，结合存活时长
//! 判定疑似空闲，支撑"终止空闲 Daemon"。

mod classification;
mod sys;

#[cfg(test)]
mod tests;

pub use classification::{classify, is_probably_idle, ProcKind};

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 默认的空闲判定阈值（秒）：daemon 存活超过 1 小时视为疑似空闲。
pub const DEFAULT_IDLE_THRESHOLD_SECS: u64 = 3600;

/// 终止某进程的风险分级（对齐 rules 的 safe/review/dangerous 语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateRisk {
    /// 可安全终止：疑似空闲的构建 daemon，下次构建会自动重建。
    Safe,
    /// 需审阅：开发工具进程（Simulator/adb/node/java/docker 等），
    /// 终止会中断当前任务，但不影响系统与源码。
    Review,
    /// 危险：非开发者关心的进程 / 系统进程，默认不建议终止。
    Dangerous,
}

impl TerminateRisk {
    /// 供 FFI 传递的稳定编码（对齐 rules::Risk：1=safe,2=review,3=dangerous）。
    pub fn code(self) -> u32 {
        match self {
            TerminateRisk::Safe => 1,
            TerminateRisk::Review => 2,
            TerminateRisk::Dangerous => 3,
        }
    }
}

/// 一次“终止进程”前的评估：风险分级 + 是否需二次确认 + 面向用户的解释。
///
/// 纯逻辑、无副作用（不发信号），便于单测。语义与 cleaner::assess 一致：
/// UI 依据它展示“类型 / 风险 / 影响”，并决定 dangerous 是否强制二次确认。
#[derive(Debug, Clone)]
pub struct TerminateAssessment {
    pub risk: TerminateRisk,
    pub explanation: String,
}

impl TerminateAssessment {
    /// dangerous 必须显式二次确认（AGENTS.md §5）。
    pub fn requires_confirm(&self) -> bool {
        self.risk == TerminateRisk::Dangerous
    }
}

/// 评估终止某进程的风险。判断只依赖类别 + 存活时长（idle），不发任何信号。
pub fn assess_terminate(kind: ProcKind, uptime_secs: u64) -> TerminateAssessment {
    match kind {
        // 疑似空闲的构建 daemon：安全，重建成本 = 下次构建稍慢。
        ProcKind::GradleDaemon | ProcKind::KotlinDaemon
            if is_probably_idle(kind, uptime_secs, DEFAULT_IDLE_THRESHOLD_SECS) =>
        {
            TerminateAssessment {
                risk: TerminateRisk::Safe,
                explanation: format!(
                    "{} 已空闲较久，可安全终止；下次构建会自动重建，不影响源码。",
                    kind.label()
                ),
            }
        }
        // 疑似未使用的 Simulator：安全，重启模拟器即可恢复，不丢已安装内容。
        ProcKind::Simulator
            if is_probably_idle(kind, uptime_secs, DEFAULT_IDLE_THRESHOLD_SECS) =>
        {
            TerminateAssessment {
                risk: TerminateRisk::Safe,
                explanation:
                    "模拟器已开启较久且疑似未使用，可安全终止以释放内存；需要时重新启动即可，不影响已安装的模拟器与数据。"
                        .to_string(),
            }
        }
        // 活跃的构建 daemon：可终止但可能正在跑构建，需审阅。
        ProcKind::GradleDaemon | ProcKind::KotlinDaemon => TerminateAssessment {
            risk: TerminateRisk::Review,
            explanation: format!(
                "{} 可能正在执行构建，终止会中断当前任务；下次构建会自动重建。",
                kind.label()
            ),
        },
        // 其他开发工具进程：终止会中断当前使用，但可重新启动。
        ProcKind::Simulator
        | ProcKind::Adb
        | ProcKind::Node
        | ProcKind::Java
        | ProcKind::Docker
        | ProcKind::Xcode
        | ProcKind::AndroidStudio => TerminateAssessment {
            risk: TerminateRisk::Review,
            explanation: format!(
                "{} 是开发工具进程，终止会中断当前使用，可稍后重新启动。",
                kind.label()
            ),
        },
        // 未识别 / 系统进程：默认危险，避免误杀关键进程。
        ProcKind::Other => TerminateAssessment {
            risk: TerminateRisk::Dangerous,
            explanation: "未识别为开发者进程，终止可能影响系统或其他应用，请谨慎确认。"
                .to_string(),
        },
    }
}

/// 终止某进程的结果码（对齐 cleaner::DeleteOutcome 的 FFI 编码风格）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateOutcome {
    /// 已成功发送终止信号。
    Terminated,
    /// 危险级别但未确认，已阻止。
    ConfirmRequired,
    /// 进程已不存在。
    NotPresent,
    /// 系统调用失败（多为权限不足）。
    Failed,
}

impl TerminateOutcome {
    pub fn code(self) -> u32 {
        match self {
            TerminateOutcome::Terminated => 0,
            TerminateOutcome::ConfirmRequired => 1,
            TerminateOutcome::NotPresent => 2,
            TerminateOutcome::Failed => 3,
        }
    }
}

/// 一个进程（已带分类与内存）。
#[derive(Debug, Clone)]
pub struct Process {
    pub pid: i32,
    pub ppid: i32,
    pub name: String,
    pub path: String,
    pub rss: u64,
    pub kind: ProcKind,
    /// 存活秒数（now - start）。
    pub uptime_secs: u64,
    /// 直接子进程的 pid。
    pub children: Vec<i32>,
}

/// 全部进程 + 便于导航的索引（pid -> 下标）。
#[derive(Debug, Clone)]
pub struct ProcessTree {
    pub procs: Vec<Process>,
    index: HashMap<i32, usize>,
    roots: Vec<i32>,
}

impl ProcessTree {
    /// 采集当前系统进程，构建树。
    pub fn capture() -> Self {
        let raw = sys::list_procs();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut procs: Vec<Process> = raw
            .into_iter()
            .map(|r| {
                let kind = classify(&r);
                let uptime = now.saturating_sub(r.start_secs);
                Process {
                    pid: r.pid,
                    ppid: r.ppid,
                    name: r.name,
                    path: r.path,
                    rss: r.rss,
                    kind,
                    uptime_secs: uptime,
                    children: Vec::new(),
                }
            })
            .collect();

        // 建 pid -> 下标索引。
        let mut index = HashMap::with_capacity(procs.len());
        for (i, p) in procs.iter().enumerate() {
            index.insert(p.pid, i);
        }

        // 填充 children（按 ppid），并收集根（ppid 不在集合内，或 ppid==0）。
        let pairs: Vec<(i32, i32)> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
        let mut roots = Vec::new();
        for (pid, ppid) in pairs {
            match index.get(&ppid) {
                Some(&parent_idx) if ppid != pid => {
                    procs[parent_idx].children.push(pid);
                }
                _ => roots.push(pid),
            }
        }

        ProcessTree {
            procs,
            index,
            roots,
        }
    }

    pub fn len(&self) -> usize {
        self.procs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.procs.is_empty()
    }

    pub fn roots(&self) -> &[i32] {
        &self.roots
    }

    pub fn get(&self, pid: i32) -> Option<&Process> {
        self.index.get(&pid).map(|&i| &self.procs[i])
    }

    /// 解析某进程的「应用根」pid：沿 ppid 向上走，直到父进程是 launchd（pid<=1）
    /// 或父进程不在本快照内，返回那个最顶层的祖先 pid。
    ///
    /// 用途：把一个应用（如 Codex / Trae）自己 fork 出的一大堆子进程
    /// （常见于 Electron 的 Helper (Renderer) 等）归并到同一个根下，让用户
    /// 一眼看出「是哪个应用创建了一堆进程、合计吃了多少内存」。
    ///
    /// 防御环：最多向上走 procs.len() 步，避免异常 ppid 造成死循环。
    pub fn app_root_pid(&self, pid: i32) -> i32 {
        let mut cur = pid;
        for _ in 0..self.procs.len() {
            let p = match self.get(cur) {
                Some(p) => p,
                None => return cur,
            };
            // 到达顶层：父是 launchd/内核，或父不在快照内。
            if p.ppid <= 1 || !self.index.contains_key(&p.ppid) {
                return cur;
            }
            cur = p.ppid;
        }
        cur
    }

    /// 按类别聚合：返回 (类别, 进程数, 总 rss)。用于"Gradle Daemon 3 个 / 共 10.8GB"。
    pub fn aggregate_by_kind(&self) -> Vec<(ProcKind, u32, u64)> {
        let mut map: HashMap<u32, (ProcKind, u32, u64)> = HashMap::new();
        for p in &self.procs {
            let e = map.entry(p.kind.code()).or_insert((p.kind, 0, 0));
            e.1 += 1;
            e.2 += p.rss;
        }
        let mut out: Vec<(ProcKind, u32, u64)> = map.into_values().collect();
        out.sort_by(|a, b| b.2.cmp(&a.2)); // 按总内存降序
        out
    }

    /// 终止某进程：先按类别评估风险，dangerous 未确认则阻止；再发送信号。
    ///
    /// 安全底线（对齐清理链路）：绝不"找到即杀"，必须经 `assess_terminate` 分级；
    /// dangerous 级别要求 `confirm=true` 才执行。这里只对**本快照已知**的进程操作，
    /// 未知 pid 视为已消失，避免误伤 pid 复用后的新进程。
    ///
    /// 终止策略：先 SIGTERM 优雅退出，给一小段宽限期；若进程忽略/捕获信号仍存活，
    /// 自动升级为 SIGKILL 强制终止，保证"点了终止就一定终止"。
    pub fn terminate(&self, pid: i32, confirm: bool) -> TerminateOutcome {
        let proc = match self.get(pid) {
            Some(p) => p,
            None => return TerminateOutcome::NotPresent,
        };
        let assessment = assess_terminate(proc.kind, proc.uptime_secs);
        if assessment.requires_confirm() && !confirm {
            return TerminateOutcome::ConfirmRequired;
        }
        if !sys::is_alive(pid) {
            return TerminateOutcome::NotPresent;
        }
        // 先尝试优雅终止（SIGTERM）。发送失败多为权限不足（无法对该进程发信号）。
        if !sys::terminate(pid, false) {
            return if sys::is_alive(pid) {
                TerminateOutcome::Failed
            } else {
                TerminateOutcome::NotPresent
            };
        }
        // 宽限期内轮询：多数进程会响应 SIGTERM 退出。
        if wait_until_gone(pid, TERM_GRACE_TOTAL, TERM_POLL_INTERVAL) {
            return TerminateOutcome::Terminated;
        }
        // 仍存活：忽略/捕获了 SIGTERM，自动升级为 SIGKILL 强制终止。
        if !sys::terminate(pid, true) {
            return if sys::is_alive(pid) {
                TerminateOutcome::Failed
            } else {
                TerminateOutcome::Terminated
            };
        }
        // SIGKILL 不可被捕获，短暂等待内核回收即可确认。
        if wait_until_gone(pid, KILL_GRACE_TOTAL, TERM_POLL_INTERVAL) {
            TerminateOutcome::Terminated
        } else {
            TerminateOutcome::Failed
        }
    }
}

/// SIGTERM 宽限总时长：给进程优雅退出的机会。
const TERM_GRACE_TOTAL: Duration = Duration::from_millis(600);
/// SIGKILL 后确认回收的等待上限（内核回收很快）。
const KILL_GRACE_TOTAL: Duration = Duration::from_millis(200);
/// 存活轮询间隔。
const TERM_POLL_INTERVAL: Duration = Duration::from_millis(30);

/// 在 `total` 时长内按 `interval` 轮询，进程消失即返回 true；超时仍存活返回 false。
fn wait_until_gone(pid: i32, total: Duration, interval: Duration) -> bool {
    let start = Instant::now();
    loop {
        if !sys::is_alive(pid) {
            return true;
        }
        if start.elapsed() >= total {
            return false;
        }
        std::thread::sleep(interval);
    }
}
