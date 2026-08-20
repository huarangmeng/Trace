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
use std::time::{SystemTime, UNIX_EPOCH};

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
}
