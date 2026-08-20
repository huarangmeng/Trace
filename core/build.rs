use std::path::PathBuf;

// 用 swift-bridge 解析 bridge 定义，生成 Swift/C 胶水到 core/generated/。
// cargo build 时自动触发；生成物供 SwiftUI 侧 import。
fn main() {
    let out_dir = PathBuf::from("./generated");

    let bridges = vec!["src/ffi/mod.rs"];
    for path in &bridges {
        println!("cargo:rerun-if-changed={path}");
    }

    swift_bridge_build::parse_bridges(bridges)
        .write_all_concatenated(out_dir, env!("CARGO_PKG_NAME"));
}
