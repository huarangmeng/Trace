//! 进程树 example：打印按类别聚合的内存占用 + top 内存进程。
//!
//! 运行：cargo run --release --example proc_tree

use trace_core::process::ProcessTree;

fn main() {
    let tree = ProcessTree::capture();
    println!("进程总数: {}  根进程: {}", tree.len(), tree.roots().len());

    println!("--- 按类别聚合（内存降序）---");
    for (kind, count, rss) in tree.aggregate_by_kind() {
        println!("{:>16}  {:>3} 个  {}", kind.label(), count, human(rss));
    }

    println!("--- top 10 内存进程 ---");
    let mut ps = tree.procs.clone();
    ps.sort_by(|a, b| b.rss.cmp(&a.rss));
    for p in ps.iter().take(10) {
        println!(
            "{:>10}  pid={:<6} {:<16} [{}]",
            human(p.rss),
            p.pid,
            truncate(&p.name, 16),
            p.kind.label()
        );
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect()
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", v, UNITS[i])
}
