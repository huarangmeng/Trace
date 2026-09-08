import SwiftUI

/// 增长归因的时间窗。首屏一律只查询 SQLite 历史点位，不触发实时重扫。
/// `.custom` 的具体时长由 `PanelModel.customWindowHours` 提供。
enum GrowthWindow: String, CaseIterable, Identifiable {
    case hour1 = "1 小时"
    case hours24 = "24 小时"
    case days7 = "7 天"
    case custom = "自定义"
    var id: String { rawValue }

    /// 预设窗口的秒数；`.custom` 返回 nil（时长由 model 提供）。
    var presetSeconds: Int64? {
        switch self {
        case .hour1: return 3600
        case .hours24: return 24 * 3600
        case .days7: return 7 * 24 * 3600
        case .custom: return nil
        }
    }

    /// 短窗（≤ 6 小时）：切窗默认仍读快照点位，但允许显式"精确重扫"。
    var isShort: Bool {
        if let s = presetSeconds { return s <= 6 * 3600 }
        return false
    }
}

/// 增长归因排序维度（product-design §4 视角二：增长量 默认 / 当前占用量）。
enum GrowthSort: String, CaseIterable, Identifiable {
    case delta = "增长量"
    case occupancy = "当前占用"
    var id: String { rawValue }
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
    /// 排序维度：增长量（默认）/ 当前占用量。
    @Published var growthSort: GrowthSort = .delta
    /// 自定义窗口时长（小时），仅 `.custom` 窗口生效。默认 3 小时。
    @Published var customWindowHours: Double = 3
    /// 是否正在做"精确重扫"（短窗 live rescan，明确的用户操作，非首屏）。
    @Published var rescanning = false

    // 手动采集（"立即采集"）：进行中标记 + 最近一次采集结果。
    @Published var collecting = false
    @Published var lastTick: TickOutcome? = nil

    /// 是否已获得完全磁盘访问权限。false 时概览顶部展示引导卡片。
    /// 初始设为 true，避免授权状态未知时闪一下卡片；启动后立刻用真实值覆盖。
    @Published var hasFullDiskAccess = true

    /// 重新检测完全磁盘访问权限（很快，只读探测）。启动与 App 激活时调用。
    func refreshPermission() {
        Task {
            let ok = await Task.detached(priority: .userInitiated) {
                TraceCore.hasFullDiskAccess()
            }.value
            self.hasFullDiskAccess = ok
        }
    }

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

    /// 当前时间窗对应的秒数（`.custom` 用 customWindowHours 换算，至少 1 分钟）。
    var effectiveWindowSecs: Int64 {
        if let s = growthWindow.presetSeconds { return s }
        return max(60, Int64(customWindowHours * 3600))
    }

    /// 查询 SQLite 中已有的增长归因。首屏/时间窗切换绝不触发磁盘重扫。
    /// 自动调度器后台补采完成后会通知视图再次调用本函数。
    func analyzeGrowth() {
        analyzingGrowth = true
        let secs = effectiveWindowSecs
        let window = growthWindow
        Task {
            let items = await Self.fetchGrowthCached(secs)
            // 只在窗口未变时应用结果，避免竞态覆盖。
            if window == self.growthWindow && secs == self.effectiveWindowSecs {
                self.growth = items
                self.analyzingGrowth = false
            }
        }
    }

    /// 短窗"精确重扫"：显式用户操作，对关注目录 live rescan 与最近历史点位相减，
    /// 消除"整点相减"的相位误差（product-design §4 视角二）。不阻塞首屏，仅在用户点击时触发。
    func rescanRecent() {
        rescanning = true
        let secs = effectiveWindowSecs
        let window = growthWindow
        Task {
            let items = await Self.fetchGrowthLive(secs)
            if window == self.growthWindow && secs == self.effectiveWindowSecs {
                self.growth = items
            }
            self.rescanning = false
        }
    }

    /// 按当前排序维度排好序的增长项：增长量（默认）或当前占用量降序。
    var sortedGrowth: [GrowthItem] {
        switch growthSort {
        case .delta:
            return growth  // Rust 已按增长量降序返回
        case .occupancy:
            return growth.sorted { $0.newSize > $1.newSize }
        }
    }

    /// 立即采集一次快照（手动，不受间隔/压力节流），并展示结果 + 刷新增长归因。
    /// 决策仍在 Rust（snapshot::tick）；这里只发起并展示结果。
    func collectNow() {
        collecting = true
        let secs = effectiveWindowSecs
        let window = growthWindow
        Task {
            let outcome = await Self.runManualTick()
            self.lastTick = outcome
            self.collecting = false
            // 采集后重新分析增长（可能刚补了"当前点"）。
            self.analyzingGrowth = true
            let items = await Self.fetchGrowthCached(secs)
            if window == self.growthWindow && secs == self.effectiveWindowSecs {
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
    func clean(_ source: CleanSource, mode: DeleteMode, confirm: Bool) {
        let id = source.id
        let name = source.name
        Task {
            let result = await Self.runClean(id, mode, confirm)
            let list = await Self.fetchCleanSources()
            let mem = await Self.fetchMemory()
            self.sources = list
            self.memory = mem
            self.lastMessage = "\(name)：\(result == .deleted ? mode.completedTitle : result.message)"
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
    private static func runClean(_ id: String, _ mode: DeleteMode, _ confirm: Bool) async -> CleanResult {
        await Task.detached(priority: .userInitiated) { TraceCore.cleanExecute(id, mode: mode, confirm: confirm) }.value
    }
    // 手动采集心跳（不受间隔/压力节流，决策仍在 Rust）。
    private static func runManualTick() async -> TickOutcome {
        await Task.detached(priority: .userInitiated) { TraceCore.snapshotTick(.manual) }.value
    }
    // 纯 SQLite 查询：不采集、不做 live rescan，保证首屏与切窗毫秒级返回。
    private static func fetchGrowthCached(_ windowSecs: Int64) async -> [GrowthItem] {
        await Task.detached(priority: .userInitiated) {
            TraceCore.growthSince(windowSecs: windowSecs)
        }.value
    }
    // 短窗精确重扫：对关注目录 live rescan 与最近历史点位相减（显式用户操作）。
    private static func fetchGrowthLive(_ windowSecs: Int64) async -> [GrowthItem] {
        await Task.detached(priority: .userInitiated) {
            TraceCore.growthRecent(windowSecs: windowSecs)
        }.value
    }
}

/// 弹出面板：顶部品牌 + 三数字概览 + 清理入口。点 Disk 进入磁盘浏览器。
struct PanelView: View {
    @StateObject private var model = PanelModel()
    /// 进入磁盘浏览器时的起点路径（点 Disk 或增长归因行进入，返回回到概览）。
    /// nil 表示当前在概览页；非 nil 时展示以该路径为根的磁盘浏览器。
    @State private var diskExplorerRoot: String? = nil
    /// 是否处于内存详情页（点 Memory 进入，返回回到概览）。
    @State private var showingMemoryDetail = false

    @State private var pendingClean: CleanSource? = nil

    var body: some View {
        Group {
            if let root = diskExplorerRoot {
                DiskExplorerView(root: root) {
                    diskExplorerRoot = nil
                }
            } else if showingMemoryDetail {
                MemoryDetailView {
                    showingMemoryDetail = false
                    // 返回后刷新概览内存（可能刚终止了进程）。
                    model.refreshMemory()
                }
            } else {
                overview
            }
        }
        .frame(width: 380)
        .background(Color(nsColor: .windowBackgroundColor))
        .deletionConfirmation(
            pendingClean.map { "处理「\($0.name)」（\(humanBytes($0.bytes))）？" } ?? "",
            isPresented: Binding(
                get: { pendingClean != nil },
                set: { if !$0 { pendingClean = nil } }
            ),
            message: (pendingClean?.explanation ?? "") + "\n\n" + DeleteMode.explanation
        ) { mode in
            if let source = pendingClean { model.clean(source, mode: mode, confirm: true) }
        }
        .clipShape(RoundedRectangle(cornerRadius: 12))
    }

    private var overview: some View {
        VStack(spacing: 0) {
            header
            Divider()
            ScrollView {
                VStack(spacing: 14) {
                    if !model.hasFullDiskAccess {
                        FullDiskAccessCard { model.refreshPermission() }
                    }
                    StatRow(memory: model.memory, disk: model.disk, loading: model.loadingMemory, onOpenMemory: {
                        showingMemoryDetail = true
                    }) {
                        diskExplorerRoot = NSHomeDirectory()
                    }
                    Divider()
                    GrowthSection(model: model) { path in
                        // 点击某条增长归因：直接跳到该目录的磁盘浏览器下钻。
                        diskExplorerRoot = path
                    }
                    Divider()
                    CleanupSection(model: model) { pendingClean = $0 }
                }
                .padding(14)
                .animation(.easeInOut(duration: 0.25), value: model.hasFullDiskAccess)
            }
        }
        .frame(width: 380)
        .frame(minHeight: 420, maxHeight: 620)
        .onAppear {
            model.refreshPermission()
            model.refreshMemory()
            model.refreshDisk()
            model.refreshCleanSources()
            model.analyzeGrowth()
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            // 用户从系统设置授权回来后，App 重新激活即刷新权限状态，卡片自动消失。
            model.refreshPermission()
        }
        .onReceive(NotificationCenter.default.publisher(for: .traceSnapshotDidUpdate)) { _ in
            // 后台完整采集已落库；只重查 SQLite，不再触发采集。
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

/// 完全磁盘访问权限引导卡片：未授权时显示在概览顶部。
/// macOS 不允许 App 主动弹出该权限的授权框，只能引导用户去系统设置手动开启；
/// 本卡片提供一键跳转到「完全磁盘访问权限」面板，并支持授权后重新检测。
struct FullDiskAccessCard: View {
    /// 用户点「重新检测」时回调（也会在 App 激活时自动检测）。
    let onRecheck: () -> Void

    /// 完全磁盘访问权限设置面板的深链。
    private static let settingsURL =
        "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Image(systemName: "lock.shield")
                    .foregroundStyle(.orange)
                Text("需要完全磁盘访问权限")
                    .font(.subheadline.weight(.semibold))
            }
            Text("授予后 Trace 才能完整扫描磁盘各处占用，且不再逐个目录弹窗请求。授权后无需重启。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            HStack(spacing: 8) {
                Button {
                    if let url = URL(string: Self.settingsURL) {
                        NSWorkspace.shared.open(url)
                    }
                } label: {
                    Text("打开系统设置")
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)

                Button("已授权，重新检测", action: onRecheck)
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 10)
                .fill(Color.orange.opacity(0.10))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(Color.orange.opacity(0.35), lineWidth: 1)
        )
    }
}

/// 三数字概览：Memory / Pressure / Disk。点 Disk 进入磁盘浏览器逐级下钻。
struct StatRow: View {
    let memory: MemoryInfo
    let disk: DiskCapacityInfo
    let loading: Bool
    /// 点击 Memory 卡片的回调。
    let onOpenMemory: () -> Void
    /// 点击 Disk 卡片的回调。
    let onOpenDisk: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            StatCard(
                title: "内存",
                value: memory.total == 0 ? "—" : "\(humanBytes(memory.used)) / \(humanBytes(memory.total))",
                accent: pressureColor,
                progress: memory.usedRatio,
                onTap: onOpenMemory,
                hint: "查看内存占用与进程（可终止空闲 Daemon）",
                // 卡片配色随内存压力变化：正常蓝 / 警告橙 / 紧急红。
                badge: memory.pressure >= 2 ? memory.pressureLabel : nil
            )
            StatCard(
                title: "磁盘",
                value: disk.total == 0 ? "—" : "\(humanBytes(disk.used)) / \(humanBytes(disk.total))",
                accent: disk.usedRatio > 0.9 ? .orange : .green,
                progress: disk.usedRatio,
                onTap: onOpenDisk,
                hint: "查看磁盘占用（逐级下钻）"
            )
        }
    }

    private var pressureColor: Color {
        switch memory.pressure {
        case 2: return .orange
        case 3: return .red
        default: return .blue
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
    /// 可点击时的悬浮提示文案。
    var hint: String = "查看详情"
    /// 可选状态徽标（如内存压力「警告/紧急」），跟随 accent 配色，点明当前色的含义。
    var badge: String? = nil

    var body: some View {
        let card = VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 4) {
                Text(title).font(.caption).foregroundStyle(.secondary)
                if let badge {
                    Text(badge)
                        .font(.caption2.weight(.semibold))
                        .padding(.horizontal, 5).padding(.vertical, 1)
                        .background(accent.opacity(0.20), in: Capsule())
                        .foregroundStyle(accent)
                }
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
                .help(hint)
        } else {
            card
        }
    }
}
