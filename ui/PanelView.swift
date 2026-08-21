import SwiftUI

/// 增长归因的时间窗。1 小时用实时重扫（更准），更长窗口用两端点位差。
enum GrowthWindow: String, CaseIterable, Identifiable {
    case hour1 = "1 小时"
    case hours24 = "24 小时"
    case days7 = "7 天"
    var id: String { rawValue }

    var seconds: Int64 {
        switch self {
        case .hour1: return 3600
        case .hours24: return 24 * 3600
        case .days7: return 7 * 24 * 3600
        }
    }
    /// 短窗（1 小时）用实时重扫 vs 最接近点位，避免整点相位误差。
    var useLiveRescan: Bool { self == .hour1 }
}

// 面板的共享状态：内存概览 + 清理来源 + 增长归因。所有取数在后台线程，避免卡 UI。
@MainActor
final class PanelModel: ObservableObject {
    @Published var memory = MemoryInfo()
    @Published var sources: [CleanSource] = []
    @Published var loadingMemory = false
    @Published var scanningClean = false
    @Published var lastMessage: String? = nil

    // 磁盘容量（根卷 /）：三数字里的 Disk。
    @Published var disk = DiskCapacityInfo()

    // 增长归因
    @Published var growthWindow: GrowthWindow = .hour1
    @Published var growth: [GrowthItem] = []
    @Published var analyzingGrowth = false

    // 手动采集（"立即采集"）：进行中标记 + 最近一次采集结果。
    @Published var collecting = false
    @Published var lastTick: TickOutcome? = nil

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

    /// 刷新磁盘容量（根卷 total/used/free）。很快，statvfs 一次调用。
    func refreshDisk() {
        Task {
            let d = await Self.fetchDisk()
            self.disk = d
        }
    }

    /// 扫描可清理来源（走快照缓存，通常很快）。
    func refreshCleanSources() {
        scanningClean = true
        Task {
            let list = await Self.fetchCleanSources()
            self.sources = list
            self.scanningClean = false
        }
    }

    /// 分析增长归因：先采集一次快照建立"当前点"，再按窗口查询。
    /// 1 小时窗用实时重扫 vs 最接近历史点位；更长窗用两端点位差。
    func analyzeGrowth() {
        analyzingGrowth = true
        let window = growthWindow
        Task {
            let items = await Self.fetchGrowth(window)
            // 只在窗口未变时应用结果，避免竞态覆盖。
            if window == self.growthWindow {
                self.growth = items
                self.analyzingGrowth = false
            }
        }
    }

    /// 立即采集一次快照（手动，不受间隔/压力节流），并展示结果 + 刷新增长归因。
    /// 决策仍在 Rust（snapshot::tick）；这里只发起并展示结果。
    func collectNow() {
        collecting = true
        let window = growthWindow
        Task {
            let outcome = await Self.runManualTick()
            self.lastTick = outcome
            self.collecting = false
            // 采集后重新分析增长（可能刚补了"当前点"）。
            self.analyzingGrowth = true
            let items = await Self.fetchGrowthNoRecord(window)
            if window == self.growthWindow {
                self.growth = items
                self.analyzingGrowth = false
            }
        }
    }

    /// 清理可回收合计（当前列表）。
    var totalReclaimable: UInt64 {
        sources.reduce(0) { $0 + $1.bytes }
    }

    /// 增长合计（当前窗口）。
    var totalGrowth: Int64 {
        growth.reduce(0) { $0 + $1.delta }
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
    private static func fetchDisk() async -> DiskCapacityInfo {
        await Task.detached(priority: .userInitiated) { TraceCore.diskCapacity() }.value
    }
    private static func fetchCleanSources() async -> [CleanSource] {
        await Task.detached(priority: .userInitiated) { TraceCore.cleanPreview() }.value
    }
    private static func runClean(_ id: String, _ confirm: Bool) async -> CleanResult {
        await Task.detached(priority: .userInitiated) { TraceCore.cleanExecute(id, confirm: confirm) }.value
    }
    private static func fetchGrowth(_ window: GrowthWindow) async -> [GrowthItem] {
        await Task.detached(priority: .userInitiated) {
            // 先采集一次快照，确保有"当前点"可对比。
            TraceCore.snapshotRecord()
            return window.useLiveRescan
                ? TraceCore.growthRecent(windowSecs: window.seconds)
                : TraceCore.growthSince(windowSecs: window.seconds)
        }.value
    }
    // 手动采集心跳（不受间隔/压力节流，决策仍在 Rust）。
    private static func runManualTick() async -> TickOutcome {
        await Task.detached(priority: .userInitiated) { TraceCore.snapshotTick(.manual) }.value
    }
    // 查询增长但不再自行采集（调用方已通过 tick 采过"当前点"）。
    private static func fetchGrowthNoRecord(_ window: GrowthWindow) async -> [GrowthItem] {
        await Task.detached(priority: .userInitiated) {
            window.useLiveRescan
                ? TraceCore.growthRecent(windowSecs: window.seconds)
                : TraceCore.growthSince(windowSecs: window.seconds)
        }.value
    }
}

/// 弹出面板：顶部品牌 + 三数字概览 + 清理入口。点 Disk 进入磁盘浏览器。
struct PanelView: View {
    @StateObject private var model = PanelModel()
    /// 是否处于磁盘浏览器页（点 Disk 进入，返回回到概览）。
    @State private var showingDiskExplorer = false

    var body: some View {
        if showingDiskExplorer {
            DiskExplorerView(root: NSHomeDirectory()) {
                showingDiskExplorer = false
            }
        } else {
            overview
        }
    }

    private var overview: some View {
        VStack(spacing: 0) {
            header
            Divider()
            ScrollView {
                VStack(spacing: 14) {
                    StatRow(memory: model.memory, disk: model.disk, loading: model.loadingMemory) {
                        showingDiskExplorer = true
                    }
                    Divider()
                    GrowthSection(model: model)
                    Divider()
                    CleanupSection(model: model)
                }
                .padding(14)
            }
        }
        .frame(width: 380)
        .frame(minHeight: 420, maxHeight: 620)
        .onAppear {
            model.refreshMemory()
            model.refreshDisk()
            model.refreshCleanSources()
            model.analyzeGrowth()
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
                model.refreshDisk()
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

/// 三数字概览：Memory / Pressure / Disk。点 Disk 进入磁盘浏览器逐级下钻。
struct StatRow: View {
    let memory: MemoryInfo
    let disk: DiskCapacityInfo
    let loading: Bool
    /// 点击 Disk 卡片的回调。
    let onOpenDisk: () -> Void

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
            StatCard(
                title: "磁盘",
                value: disk.total == 0 ? "—" : "\(humanBytes(disk.used)) / \(humanBytes(disk.total))",
                accent: disk.usedRatio > 0.9 ? .orange : .green,
                progress: disk.usedRatio,
                onTap: onOpenDisk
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

/// 单个数字卡片。可选 `onTap`：有则整卡可点击（右下角给下钻提示）。
struct StatCard: View {
    let title: String
    let value: String
    let accent: Color
    let progress: Double?
    var onTap: (() -> Void)? = nil

    var body: some View {
        let card = VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 4) {
                Text(title).font(.caption).foregroundStyle(.secondary)
                if onTap != nil {
                    Spacer(minLength: 0)
                    Image(systemName: "chevron.right").font(.caption2).foregroundStyle(.tertiary)
                }
            }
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
        .contentShape(RoundedRectangle(cornerRadius: 10))

        if let onTap {
            Button(action: onTap) { card }
                .buttonStyle(.plain)
                .help("查看磁盘占用（逐级下钻）")
        } else {
            card
        }
    }
}
