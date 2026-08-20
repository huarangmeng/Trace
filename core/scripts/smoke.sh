#!/usr/bin/env bash
# M0 端到端冒烟：编译 Rust core → swiftc 链接 staticlib → 运行 → 校验返回 42。
# 不依赖 Xcode，纯命令行验证 swift-bridge 打通。
set -euo pipefail

CORE_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$CORE_DIR"

echo "==> cargo build"
cargo build

GEN="generated"
LIB="target/debug"
OUT="target/debug/trace-smoke"

echo "==> swiftc link & compile"
# 生成的胶水 + 冒烟入口，静态链接 libtrace_core.a。
# swift-bridge 生成的 C 头依赖同目录，-I 指向 generated。
swiftc \
  -I "$GEN" \
  -L "$LIB" \
  -ltrace_core \
  -import-objc-header "$GEN/BridgingHeader.h" \
  "$GEN/SwiftBridgeCore.swift" \
  "$GEN/trace-core/trace-core.swift" \
  tests/main.swift \
  -o "$OUT"

echo "==> run"
"$OUT"

# 可选：磁盘扫描内存验收。传路径即触发，例如：
#   bash scripts/smoke.sh ~/Library
# 校验峰值 RSS 在硬指标范围内（几十 MB 级）。
SCAN_PATH="${1:-}"
if [ -n "$SCAN_PATH" ]; then
  echo "==> disk scan memory acceptance: $SCAN_PATH"
  cargo run --release --example scan_mem -- "$SCAN_PATH" "${2:-4}"
fi

