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
exit(0)
