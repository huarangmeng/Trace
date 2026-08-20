import Foundation

// M0/M1 端到端冒烟：headless 调用 Rust core。
// 不依赖 Xcode/SwiftUI，用 swiftc 直接链接 libtrace_core.a 编译运行。

// M0：桥接连通性。
let n = health_number()
print("health_number() = \(n)")
guard n == 42 else {
    print("FAIL: 期望 42，实际 \(n)")
    exit(1)
}
print("OK: swift-bridge Rust<->Swift 打通")

// M1：磁盘扫描 FFI。扫描临时目录（保证存在、够快）。
let tmp = NSTemporaryDirectory()
let result = disk_scan(tmp, 3)
let total = result.total_bytes()
let files = result.files()
let rootChildren = result.node_child_count(0)  // 节点 0 = 扫描根
print("disk_scan(\(tmp)) => total=\(total)B files=\(files) rootChildren=\(rootChildren)")

// 顶层前几大子目录 + 下钻一层（验证索引导航）。
for i in 0..<min(rootChildren, 3) {
    let childNode = result.node_child_index(0, i)
    let name = result.node_name(childNode).toString()
    let bytes = result.node_bytes(childNode)
    let grand = result.node_child_count(childNode)
    print("  child[\(i)] node=\(childNode) \(bytes)B  \(name)  (子目录 \(grand))")
}
print("OK: disk_scan drill-down FFI 可用")

// M1：大文件 FFI。
let large = disk_large_files(tmp, 5, 1024)
print("disk_large_files => \(large.count()) 个")
for i in 0..<min(large.count(), 3) {
    print("  \(large.bytes(i))B  \(large.path(i).toString())")
}
print("OK: disk_large_files FFI 可用")

// M1：重复文件 FFI。
let dups = disk_duplicates(tmp, 1024)
print("disk_duplicates => \(dups.group_count()) 组")
for g in 0..<min(dups.group_count(), 3) {
    print("  组\(g): \(dups.group_path_count(g)) 份, 可回收 \(dups.group_reclaimable(g))B")
}
print("OK: disk_duplicates FFI 可用")

// M2：内存概览 FFI。
let mem = memory_overview()
print("memory => total=\(mem.total)B used=\(mem.used)B pressure=\(mem.pressure)")
guard mem.total > 0 else {
    print("FAIL: 内存总量应 > 0")
    exit(1)
}
print("OK: memory_overview FFI 可用")

// M2：进程快照 FFI。
let procs = process_snapshot()
let pc = procs.proc_count()
print("process => \(pc) 个进程, \(procs.kind_group_count()) 个类别")
guard pc > 0 else {
    print("FAIL: 进程数应 > 0")
    exit(1)
}
for g in 0..<min(procs.kind_group_count(), 3) {
    print("  \(procs.kind_group_label(g).toString()): \(procs.kind_group_procs(g)) 个 / \(procs.kind_group_rss(g))B")
}
print("OK: process_snapshot FFI 可用")

// M3：清理预览（只读，不删任何文件）。
let plan = clean_preview()
print("clean_preview => \(plan.cand_count()) 个可清理来源, 合计可回收 \(plan.total_reclaimable())B")
for i in 0..<min(plan.cand_count(), 5) {
    print("  [\(plan.cand_risk(i))] \(plan.cand_name(i).toString()): \(plan.cand_bytes(i))B")
}
print("OK: clean_preview FFI 可用")

// M3：执行清理的安全门槛验证（不删真实文件）。
// 未注册 id 必须被拒绝（返回 1=未知来源），证明不可能删任意路径。
let guardCode = clean_execute("../../etc/passwd", true)
guard guardCode == 1 else {
    print("FAIL: 越权 id 应返回 1(未知来源)，实际 \(guardCode)")
    exit(1)
}
print("OK: clean_execute 越权保护生效（未知来源被拒）")

// M4：历史快照采集 + 增长归因。
let recorded = snapshot_record()
print("snapshot_record => 记录 \(recorded) 个目录")

let growth = snapshot_growth(7 * 24 * 3600)
print("snapshot_growth(7d) => \(growth.entry_count()) 项")
for i in 0..<min(growth.entry_count(), 3) {
    print("  \(growth.entry_path(i).toString()): Δ\(growth.entry_delta(i))B")
}
print("OK: snapshot FFI 可用")

// M4：清理预览快照提速版（缓存有效期 24h）。
let cached = clean_preview_cached(24 * 3600)
print("clean_preview_cached => \(cached.cand_count()) 来源, 可回收 \(cached.total_reclaimable())B")
for i in 0..<min(cached.cand_count(), 3) {
    let src = cached.cand_from_cache(i) ? "缓存" : "实扫"
    print("  \(cached.cand_name(i).toString()): \(cached.cand_bytes(i))B [\(src)]")
}
print("OK: clean_preview_cached FFI 可用")
exit(0)
