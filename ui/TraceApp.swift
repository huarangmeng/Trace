import SwiftUI

// Trace M1 壳：通过 swift-bridge 调用 Rust core 扫描磁盘，逐级展开目录占用。
// UI 层零业务逻辑（见 AGENTS.md §5）：扫描/去重/聚合/排序/blocks 占用全在
// Rust core，这里只按节点索引导航（drill-down）并渲染。
@main
struct TraceApp: App {
    var body: some Scene {
        WindowGroup {
            ContentView()
        }
        .windowResizability(.contentSize)
    }
}

/// 目录节点的展示模型。children 懒加载：展开时才向 core 取下一层。
final class DirItem: Identifiable, ObservableObject {
    let id: UInt32          // core 扁平树中的节点索引
    let name: String
    let path: String
    let bytes: UInt64
    let childCount: UInt32
    private let scan: ScanRef

    @Published var children: [DirItem]? = nil  // nil = 尚未展开

    init(node: UInt32, scan: ScanRef) {
        self.id = node
        self.scan = scan
        self.name = scan.name(node)
        self.path = scan.path(node)
        self.bytes = scan.bytes(node)
        self.childCount = scan.childCount(node)
    }

    var isExpandable: Bool { childCount > 0 }

    /// 懒加载子目录（按 core 已扫描的层级即时展开，不重扫）。
    func loadChildren() {
        guard children == nil else { return }
        var items: [DirItem] = []
        for i in 0..<childCount {
            let childNode = scan.childIndex(id, i)
            items.append(DirItem(node: childNode, scan: scan))
        }
        children = items
    }
}

/// 对 Rust DiskScanResult 的薄封装，集中所有 FFI 调用（把 RustString 转 Swift）。
final class ScanRef {
    private let result: DiskScanResult
    init(_ result: DiskScanResult) { self.result = result }

    func name(_ n: UInt32) -> String { result.node_name(n).toString() }
    func path(_ n: UInt32) -> String { result.node_path(n).toString() }
    func bytes(_ n: UInt32) -> UInt64 { result.node_bytes(n) }
    func childCount(_ n: UInt32) -> UInt32 { result.node_child_count(n) }
    func childIndex(_ n: UInt32, _ i: UInt32) -> UInt32 { result.node_child_index(n, i) }
    func totalBytes() -> UInt64 { result.total_bytes() }
    func files() -> UInt64 { result.files() }
    func deduped() -> UInt64 { result.deduped() }
}

@MainActor
final class ScanModel: ObservableObject {
    @Published var scanning = false
    @Published var root = FileManager.default.homeDirectoryForCurrentUser.path
    @Published var total: UInt64 = 0
    @Published var files: UInt64 = 0
    @Published var deduped: UInt64 = 0
    @Published var rootItem: DirItem? = nil

    func scan() {
        scanning = true
        let path = root
        // 扫描在后台线程跑，避免阻塞 UI（core 内部也是多线程遍历）。
        Task.detached(priority: .userInitiated) { [weak self] in
            let result = disk_scan(path, 4)
            let scan = ScanRef(result)
            let root = DirItem(node: 0, scan: scan)
            root.loadChildren()
            let total = scan.totalBytes()
            let files = scan.files()
            let deduped = scan.deduped()
            await MainActor.run { [weak self] in
                guard let self else { return }
                self.rootItem = root
                self.total = total
                self.files = files
                self.deduped = deduped
                self.scanning = false
            }
        }
    }
}

struct ContentView: View {
    @StateObject private var model = ScanModel()

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Trace · Disk").font(.largeTitle.bold())

            HStack {
                TextField("扫描路径", text: $model.root)
                    .textFieldStyle(.roundedBorder)
                Button(model.scanning ? "扫描中…" : "扫描") { model.scan() }
                    .disabled(model.scanning)
            }

            if model.total > 0 {
                Text("合计 \(human(model.total)) · \(model.files) 文件 · 去重 \(model.deduped)")
                    .foregroundStyle(.secondary)
            }

            if let root = model.rootItem, let children = root.children {
                List(children) { item in
                    DirRowView(item: item)
                }
            } else {
                Spacer()
            }
        }
        .padding()
        .frame(minWidth: 560, minHeight: 460)
    }
}

/// 一行目录：可展开的用 DisclosureGroup 逐级下钻，展开时懒加载子目录。
struct DirRowView: View {
    @ObservedObject var item: DirItem

    var body: some View {
        if item.isExpandable {
            DisclosureGroup {
                if let children = item.children {
                    ForEach(children) { DirRowView(item: $0) }
                }
            } label: {
                rowLabel
            }
            .onAppear { item.loadChildren() }
        } else {
            rowLabel
        }
    }

    private var rowLabel: some View {
        HStack {
            Text(item.name.isEmpty ? item.path : item.name)
            Spacer()
            Text(human(item.bytes)).monospacedDigit().foregroundStyle(.secondary)
        }
    }
}

func human(_ bytes: UInt64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"]
    var v = Double(bytes); var i = 0
    while v >= 1024 && i < units.count - 1 { v /= 1024; i += 1 }
    return String(format: "%.1f %@", v, units[i])
}
