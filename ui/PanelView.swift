import SwiftUI

// 面板的共享状态：内存概览 + 清理来源。所有取数在后台线程，避免卡 UI。
@MainActor
final class PanelModel: ObservableObject {
    @Published var memory = MemoryInfo()
    @Published var sources: [CleanSource] = []
    @Published var loadingMemory = false
    @Published var scanningClean = false
    @Published var lastMessage: String? = nil

    /// 刷新内存概览（很快，可频繁调用）。
    func refreshMemory() {
        loadingMemory = true
        Task {
            // 在后台线程算，避免阻塞 UI；不捕获 self 到 detached 闭包。
            let m = await Self.fetchMemory()
            self.memory = m
            self.loadingMemory = false
        }
    }

    /// 扫描可清理来源（需遍历目录，放后台）。
    func refreshCleanSources() {
        scanningClean = true
        Task {
            let list = await Self.fetchCleanSources()
            self.sources = list
            self.scanningClean = false
        }
    }

    /// 清理可回收合计（当前列表）。
    var totalReclaimable: UInt64 {
        sources.reduce(0) { $0 + $1.bytes }
    }

    /// 执行清理并刷新列表。
    func clean(_ source: CleanSource, confirm: Bool) {
        let id = source.id
        let name = source.name
        Task {
            let result = await Self.runClean(id, confirm)
            let list = await Self.fetchCleanSources()
            let mem = await Self.fetchMemory()
            self.sources = list
            self.memory = mem
            self.lastMessage = "\(name)：\(result.message)"
        }
    }

    // 后台执行的纯函数（不接触 @MainActor 状态），供上面的 Task 调用。
    private static func fetchMemory() async -> MemoryInfo {
        await Task.detached(priority: .userInitiated) { TraceCore.memory() }.value
    }
    private static func fetchCleanSources() async -> [CleanSource] {
        await Task.detached(priority: .userInitiated) { TraceCore.cleanPreview() }.value
    }
    private static func runClean(_ id: String, _ confirm: Bool) async -> CleanResult {
        await Task.detached(priority: .userInitiated) { TraceCore.cleanExecute(id, confirm: confirm) }.value
    }
}

/// 弹出面板：顶部品牌 + 三数字概览 + 清理入口。
struct PanelView: View {
    @StateObject private var model = PanelModel()

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            ScrollView {
                VStack(spacing: 14) {
                    StatRow(memory: model.memory, loading: model.loadingMemory)
                    Divider()
                    CleanupSection(model: model)
                }
                .padding(14)
            }
        }
        .frame(width: 380)
        .frame(minHeight: 420, maxHeight: 560)
        .onAppear {
            model.refreshMemory()
            model.refreshCleanSources()
        }
    }

    private var header: some View {
        HStack(spacing: 8) {
            Image(systemName: "gauge.with.dots.needle.33percent")
                .font(.title2)
                .foregroundStyle(.tint)
            VStack(alignment: .leading, spacing: 0) {
                Text("Trace").font(.headline)
                Text("资源诊断器").font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            Button {
                model.refreshMemory()
                model.refreshCleanSources()
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("刷新")

            Button {
                NSApplication.shared.terminate(nil)
            } label: {
                Image(systemName: "power")
            }
            .buttonStyle(.borderless)
            .help("退出")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }
}

/// 三数字概览：Memory / Pressure / Disk（Disk 展示可回收合计作为切入）。
struct StatRow: View {
    let memory: MemoryInfo
    let loading: Bool

    var body: some View {
        HStack(spacing: 10) {
            StatCard(
                title: "内存",
                value: memory.total == 0 ? "—" : "\(humanBytes(memory.used)) / \(humanBytes(memory.total))",
                accent: memory.usedRatio > 0.9 ? .orange : .blue,
                progress: memory.usedRatio
            )
            StatCard(
                title: "压力",
                value: memory.pressureLabel,
                accent: pressureColor,
                progress: nil
            )
        }
    }

    private var pressureColor: Color {
        switch memory.pressure {
        case 2: return .yellow
        case 3: return .red
        default: return .green
        }
    }
}

/// 单个数字卡片。
struct StatCard: View {
    let title: String
    let value: String
    let accent: Color
    let progress: Double?

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(value).font(.system(.title3, design: .rounded).weight(.semibold))
                .lineLimit(1).minimumScaleFactor(0.7)
            if let p = progress {
                ProgressView(value: min(max(p, 0), 1))
                    .tint(accent)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(accent.opacity(0.10), in: RoundedRectangle(cornerRadius: 10))
    }
}
