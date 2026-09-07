//! 内存验收 example：扫描一个真实路径，打印结果概览 + 进程峰值内存。
//!
//! 用途：验证"低内存硬指标"——扫描大目录时自身常驻内存应在几十 MB 级，
//! 且不随文件总数线性膨胀（得益于 streaming + bounded channel + 目录级聚合）。
//!
//! 运行：
//!   cargo run --release --example scan_mem -- <路径> [max_depth]
//! 例如：
//!   cargo run --release --example scan_mem -- ~/Library 4

use std::path::PathBuf;
use std::time::Instant;

use trace_core::disk::{scan, ScanConfig};

fn main() {
    let mut args = std::env::args().skip(1);
    let root = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir());
    let max_depth = args
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(4);
    // 第三个可选参数：线程数（用于对比单线程/并行提速）。
    let threads = args.next().and_then(|s| s.parse::<usize>().ok());
    let bulk = args.next().as_deref() != Some("stat");

    let mut cfg = ScanConfig::new(&root);
    cfg.max_depth = max_depth;
    cfg.bulk_metadata = bulk;
    if let Some(t) = threads {
        cfg.threads = t;
    }

    eprintln!(
        "scanning {} (max_depth={}, threads={}) ...",
        root.display(),
        max_depth,
        cfg.threads
    );
    let t0 = Instant::now();
    let (tree, stats) = scan(cfg);
    let dt = t0.elapsed();

    println!("root       : {}", tree.path.display());
    println!("total size : {}", human(tree.size_bytes));
    println!("files      : {}", stats.files);
    println!("dirs       : {}", stats.dirs);
    println!("deduped    : {}", stats.deduped);
    println!("errors     : {}", stats.errors);
    println!("elapsed    : {:.2}s", dt.as_secs_f64());
    println!("peak RSS   : {}", human(peak_rss_bytes()));

    // 顶层前几大子目录，验证"占用排序"。
    println!("--- top children by size ---");
    for c in tree.children.iter().take(10) {
        println!("{:>10}  {}", human(c.size_bytes), c.path.display());
    }
}

/// 进程峰值常驻内存（字节）。用 getrusage(ru_maxrss)。
/// 注意：macOS 上 ru_maxrss 单位是**字节**（Linux 是 KB）。
fn peak_rss_bytes() -> u64 {
    use std::mem::MaybeUninit;
    // libc 未作依赖，直接声明所需 FFI（保持 core 轻量）。
    #[repr(C)]
    struct Rusage {
        ru_utime: [i64; 2],
        ru_stime: [i64; 2],
        ru_maxrss: i64,
        _rest: [i64; 14],
    }
    extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    const RUSAGE_SELF: i32 = 0;
    unsafe {
        let mut ru = MaybeUninit::<Rusage>::zeroed();
        if getrusage(RUSAGE_SELF, ru.as_mut_ptr()) == 0 {
            ru.assume_init().ru_maxrss as u64
        } else {
            0
        }
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", v, UNITS[i])
}
