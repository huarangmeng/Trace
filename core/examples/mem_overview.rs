//! 内存概览 example：打印当前系统内存各维度，人工比对活动监视器。
//!
//! 运行：cargo run --release --example mem_overview

use trace_core::memory::MemoryOverview;

fn main() {
    let m = MemoryOverview::capture();
    println!("total      : {}", human(m.total));
    println!("used       : {}", human(m.used));
    println!("free       : {}", human(m.free));
    println!("wired      : {}", human(m.wired));
    println!("compressed : {}", human(m.compressed));
    println!("app        : {}", human(m.app));
    println!("cached     : {}", human(m.cached));
    println!("swap       : {} / {}", human(m.swap_used), human(m.swap_total));
    println!("pressure   : {:?}", m.pressure);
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
