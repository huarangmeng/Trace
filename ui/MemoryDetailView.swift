import SwiftUI

// 内存详情页：点概览「内存」卡片进入，回答"为什么内存满了"（product-design §4）。
//
// 分层（AGENTS.md §5）：判断/分级/归并/终止全在 Rust Core，本视图只展示与转发操作。
// 进程按「应用根」分组（Rust proc_app_root_pid 归并 ppid 链），让用户一眼看出
// 是哪个应用（如 Codex/Trae）fork 了一堆子进程、合计吃了多少内存。
// 选择模型对齐磁盘浏览器：行/组勾选（组为三态）+ 全选 + 底部合计 + 终止走安全链路。
// 终止落在"读取列表时那一份进程快照"上（同一 ProcessSession handle），保证 pid 语义一致。

/// 按「应用根」聚合的一组进程：根进程名 + 成员（按内存降序）+ 合计内存。
struct ProcGroup: Identifiable {
    let id: Int32          // 应用根 pid
    let appName: String
    let members: [ProcInfo]
    var totalBytes: UInt64 { members.reduce(0) { $0 + $1.rss } }
    var count: Int { members.count }
    /// 组内疑似空闲进程数（组头「空闲 N」徽标）。
    var idleCount: Int { members.reduce(0) { $0 + ($1.isIdle ? 1 : 0) } }
    /// 组内危险（终止需二次确认）进程数（组头「危险 N」徽标）。
    var dangerousCount: Int { members.reduce(0) { $0 + ($1.termRequiresConfirm ? 1 : 0) } }
}

/// 内存详情的共享状态。所有取数在后台线程，主线程只更新 @Published。
@MainActor
final class MemoryDetailModel: ObservableObject {
    @Published var memory = MemoryInfo()
    @Published var procs: [ProcInfo] = []
    @Published var loading = false
    @Published var terminating = false
    @Published var lastMessage: String? = nil

    /// 已勾选的进程 pid 集合。
    @Published var selectedPids: Set<Int32> = []
    /// 已展开的分组（应用根 pid）。默认收起，突出"哪个应用一堆进程"的结论。
    @Published var expandedGroups: Set<Int32> = []

    /// 当前进程快照会话：列表与终止共用它，保证 pid 语义一致。
    private var session: ProcessSession? = nil

    /// 刷新内存概览 + 进程列表（都在后台线程算）。
    func refresh() {
        loading = true
        lastMessage = nil
        Task {
            let mem = await Self.fetchMemory()
            let (newSession, list) = await Self.fetchProcesses()
            self.memory = mem
            self.session = newSession
            // 只保留仍存在于新列表中的选择，避免残留已消失的 pid。
            let alive = Set(list.map(\.pid))
            self.selectedPids = self.selectedPids.intersection(alive)
            withAnimation(.easeInOut(duration: 0.25)) {
                self.procs = list
            }
            self.loading = false
        }
    }

    // MARK: 分组

    /// 按应用根分组：组按合计内存降序，组内成员按内存降序。
    var groups: [ProcGroup] {
        // 应用根 pid -> 根进程名（若根不在列表则回退用成员名）。
        let nameByPid = Dictionary(procs.map { ($0.pid, $0.name) }, uniquingKeysWith: { a, _ in a })
        var buckets: [Int32: [ProcInfo]] = [:]
        for p in procs { buckets[p.appRootPid, default: []].append(p) }

        var out: [ProcGroup] = []
        out.reserveCapacity(buckets.count)
        for (root, var members) in buckets {
            members.sort { $0.rss > $1.rss }
            let name = nameByPid[root] ?? members.first?.name ?? "(pid \(root))"
            out.append(ProcGroup(id: root, appName: name.isEmpty ? "(pid \(root))" : name, members: members))
        }
        out.sort { $0.totalBytes > $1.totalBytes }
        return out
    }

    func isExpanded(_ groupID: Int32) -> Bool { expandedGroups.contains(groupID) }

    func toggleExpanded(_ groupID: Int32) {
        if expandedGroups.contains(groupID) { expandedGroups.remove(groupID) }
        else { expandedGroups.insert(groupID) }
    }

    // MARK: 选择

    var hasSelection: Bool { !selectedPids.isEmpty }

    var selectedBytes: UInt64 {
        procs.filter { selectedPids.contains($0.pid) }.reduce(0) { $0 + $1.rss }
    }

    /// 已选中的进程（按内存降序），供底部"已选 N 项"展开成清单，便于定位是哪几个。
    var selectedProcs: [ProcInfo] {
        procs.filter { selectedPids.contains($0.pid) }.sorted { $0.rss > $1.rss }
    }

    /// 展开某进程所在的应用分组（点已选清单里的某项时用，便于在列表里定位）。
    func revealGroup(of pid: Int32) {
        guard let proc = procs.first(where: { $0.pid == pid }) else { return }
        expandedGroups.insert(proc.appRootPid)
    }

    /// 疑似空闲的 daemon（安全可终止）——用于"终止空闲 Daemon"一键操作与提示。
    var idleDaemons: [ProcInfo] { procs.filter { $0.isIdle } }
    var idleReleasableBytes: UInt64 { idleDaemons.reduce(0) { $0 + $1.rss } }

    var allSelected: Bool { !procs.isEmpty && selectedPids.count == procs.count }

    func toggle(_ pid: Int32) {
        if selectedPids.contains(pid) { selectedPids.remove(pid) }
        else { selectedPids.insert(pid) }
    }

    func toggleSelectAll() {
        if allSelected { selectedPids = [] }
        else { selectedPids = Set(procs.map(\.pid)) }
    }

    /// 组选择三态：全选 / 部分选 / 未选。
    func groupSelection(_ group: ProcGroup) -> EntrySelection {
        let sel = group.members.reduce(0) { $0 + (selectedPids.contains($1.pid) ? 1 : 0) }
        if sel == 0 { return .none }
        if sel == group.count { return .full }
        return .partial
    }

    /// 勾选/取消整组：已全选则清空该组，否则选中该组全部成员。
    func toggleGroup(_ group: ProcGroup) {
        let pids = group.members.map(\.pid)
        if groupSelection(group) == .full {
            for p in pids { selectedPids.remove(p) }
        } else {
            for p in pids { selectedPids.insert(p) }
        }
    }

    /// 勾选全部疑似空闲 daemon（"终止空闲 Daemon"入口）。
    func selectIdleDaemons() {
        selectedPids = Set(idleDaemons.map(\.pid))
    }

    /// 选中项里是否存在 dangerous（需二次确认）。
    func selectionNeedsConfirm() -> Bool {
        procs.contains { selectedPids.contains($0.pid) && $0.termRequiresConfirm }
    }

    // MARK: 终止

    /// 终止选中的进程（confirm=true 时允许 dangerous）。逐个走 Rust 安全评估。
    func terminateSelected(confirm: Bool) {
        guard let session, hasSelection else { return }
        let targets = procs.filter { selectedPids.contains($0.pid) }.map(\.pid)
        terminating = true
        Task {
            let summary = await Self.runTerminate(session, targets, confirm: confirm)
            self.selectedPids = []
            self.terminating = false
            self.lastMessage = summary
            // 终止后刷新，反映释放的内存与消失的进程。
            self.refresh()
        }
    }

    // MARK: 后台纯函数

    private static func fetchMemory() async -> MemoryInfo {
        await Task.detached(priority: .userInitiated) { TraceCore.memory() }.value
    }

    private static func fetchProcesses() async -> (ProcessSession, [ProcInfo]) {
        await Task.detached(priority: .userInitiated) {
            let s = TraceCore.processSnapshot()
            return (s, s.processes())
        }.value
    }

    private static func runTerminate(
        _ session: ProcessSession, _ pids: [Int32], confirm: Bool
    ) async -> String {
        await Task.detached(priority: .userInitiated) {
            var terminated = 0, needConfirm = 0, gone = 0, failed = 0
            for pid in pids {
                switch session.terminate(pid: pid, confirm: confirm) {
                case .terminated: terminated += 1
                case .confirmRequired: needConfirm += 1
                case .notPresent: gone += 1
                case .failed: failed += 1
                }
            }
            var parts: [String] = []
            if terminated > 0 { parts.append("已终止 \(terminated)") }
            if needConfirm > 0 { parts.append("需确认 \(needConfirm)") }
            if gone > 0 { parts.append("已不存在 \(gone)") }
            if failed > 0 { parts.append("失败 \(failed)") }
            return parts.isEmpty ? "无可终止的进程" : parts.joined(separator: " · ")
        }.value
    }
}

/// 内存详情页：概览 + 可释放建议 + 可多选终止的进程列表。
struct MemoryDetailView: View {
    @StateObject private var model = MemoryDetailModel()
    /// 返回概览的回调。
    let onBack: () -> Void

    @State private var showTerminateConfirm = false
    /// 底部"已选清单"是否展开，方便查看/定位选中的是哪几个进程。
    @State private var showSelectedList = false

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    MemorySummaryCard(memory: model.memory)
                    if !model.idleDaemons.isEmpty {
                        releaseCard
                    }
                    processHeader
                    if model.procs.isEmpty && model.loading {
                        ProgressView().frame(maxWidth: .infinity).padding(.vertical, 20)
                    } else {
                        ForEach(model.groups) { group in
                            ProcGroupSection(
                                group: group,
                                selection: model.groupSelection(group),
                                expanded: model.isExpanded(group.id),
                                isSelected: { model.selectedPids.contains($0) },
                                onToggleGroup: { model.toggleGroup(group) },
                                onToggleExpand: { model.toggleExpanded(group.id) },
                                onToggleMember: { model.toggle($0) }
                            )
                        }
                    }
                }
                .padding(14)
                .animation(.easeInOut(duration: 0.28), value: model.procs.map(\.pid))
                .animation(.easeInOut(duration: 0.22), value: model.expandedGroups)
            }
            if model.hasSelection {
                Divider()
                selectionBar
            }
        }
        .frame(width: 380)
        .frame(minHeight: 420, maxHeight: 620)
        .onAppear { model.refresh() }
        .confirmationDialog(
            "确认终止选中的进程？其中含危险项",
            isPresented: $showTerminateConfirm
        ) {
            Button("终止选中（\(model.selectedPids.count) 个 · \(humanBytes(model.selectedBytes))）", role: .destructive) {
                model.terminateSelected(confirm: true)
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text("危险项为未识别的系统/其他进程，终止可能影响系统或其他应用。")
        }
    }

    private var header: some View {
        HStack(spacing: 8) {
            Button(action: onBack) {
                Image(systemName: "chevron.left")
            }
            .buttonStyle(.borderless)
            .help("返回")

            Text("内存").font(.headline)
            Spacer()
            if model.loading {
                ProgressView().controlSize(.small)
            }
            Button { model.refresh() } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("刷新")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    // 可立即释放：勾选疑似空闲 daemon 并给出预计释放量。
    private var releaseCard: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "bolt.badge.clock")
                .foregroundStyle(.green)
            VStack(alignment: .leading, spacing: 3) {
                Text("可立即释放 ≈ \(humanBytes(model.idleReleasableBytes))")
                    .font(.subheadline.weight(.medium))
                Text("存在 \(model.idleDaemons.count) 个疑似空闲的 Daemon / Simulator，可安全终止；下次构建或启动时自动重建。")
                    .font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 4)
            Button("选中空闲") { model.selectIdleDaemons() }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .tint(.green)
        }
        .padding(10)
        .background(Color.green.opacity(0.10), in: RoundedRectangle(cornerRadius: 10))
    }

    private var processHeader: some View {
        HStack {
            Text("进程（按应用）").font(.headline)
            Spacer()
            Button(model.allSelected ? "取消全选" : "全选") {
                model.toggleSelectAll()
            }
            .buttonStyle(.borderless)
            .controlSize(.small)
            .disabled(model.procs.isEmpty)
        }
    }

    // 底部操作栏：可展开的已选清单 + 已选合计 + 终止按钮。对齐磁盘浏览器。
    private var selectionBar: some View {
        VStack(spacing: 0) {
            // 展开态：列出选中的进程，点某项跳去展开其所在分组并定位。
            if showSelectedList {
                selectedList
                Divider()
            }
            HStack(spacing: 10) {
                if let msg = model.lastMessage {
                    Text(msg).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                } else {
                    // 点击展开/收起已选清单，方便找到选中的是哪几个。
                    Button {
                        withAnimation(.easeInOut(duration: 0.2)) { showSelectedList.toggle() }
                    } label: {
                        HStack(spacing: 4) {
                            Image(systemName: showSelectedList ? "chevron.down" : "chevron.right")
                                .font(.caption2)
                            Text("已选 \(model.selectedPids.count) 项 · \(humanBytes(model.selectedBytes))")
                                .font(.caption)
                        }
                        .foregroundStyle(.secondary)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help("点击查看选中的进程")
                }
                Spacer()
                if model.terminating {
                    ProgressView().controlSize(.small)
                }
                Button("清除选择") {
                    model.selectedPids = []
                    showSelectedList = false
                }
                    .buttonStyle(.borderless)
                    .controlSize(.small)
                Button("终止") {
                    if model.selectionNeedsConfirm() {
                        showTerminateConfirm = true
                    } else {
                        model.terminateSelected(confirm: false)
                    }
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .tint(.red)
                .disabled(model.terminating)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
        }
    }

    // 已选进程清单：名称 + 分类 + pid + 内存，点整行跳去展开所在分组，右侧可单独移除。
    private var selectedList: some View {
        ScrollView {
            VStack(spacing: 2) {
                ForEach(model.selectedProcs) { proc in
                    HStack(spacing: 8) {
                        Image(systemName: "cpu")
                            .font(.caption2).foregroundStyle(.secondary)
                            .frame(width: 14)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(proc.name.isEmpty ? "(pid \(proc.pid))" : proc.name)
                                .font(.caption).lineLimit(1).truncationMode(.middle)
                            Text(proc.isDevKind ? "\(proc.kindLabel) · pid \(proc.pid)" : "pid \(proc.pid)")
                                .font(.caption2).foregroundStyle(.tertiary)
                        }
                        Spacer(minLength: 4)
                        Text(humanBytes(proc.rss))
                            .font(.caption.weight(.medium)).monospacedDigit()
                            .foregroundStyle(.secondary)
                        Button {
                            model.toggle(proc.pid)
                            if !model.hasSelection { showSelectedList = false }
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.caption).foregroundStyle(.tertiary)
                        }
                        .buttonStyle(.plain)
                        .help("从选择中移除")
                    }
                    .padding(.horizontal, 8).padding(.vertical, 4)
                    .background(.quaternary.opacity(0.3), in: RoundedRectangle(cornerRadius: 6))
                    .contentShape(Rectangle())
                    .onTapGesture {
                        // 定位：展开该进程所在分组，便于在上方列表里看到它。
                        withAnimation(.easeInOut(duration: 0.2)) { model.revealGroup(of: proc.pid) }
                    }
                }
            }
            .padding(.horizontal, 12).padding(.vertical, 8)
        }
        .frame(maxHeight: 180)
    }
}

/// 内存概览卡：used/total + 压力 + 主要维度分解。
struct MemorySummaryCard: View {
    let memory: MemoryInfo

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .firstTextBaseline) {
                Text(memory.total == 0 ? "—" : "\(humanBytes(memory.used)) / \(humanBytes(memory.total))")
                    .font(.system(.title2, design: .rounded).weight(.semibold))
                Spacer()
                Text("压力 \(memory.pressureLabel)")
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 8).padding(.vertical, 2)
                    .background(pressureColor.opacity(0.18), in: Capsule())
                    .foregroundStyle(pressureColor)
            }
            ProgressView(value: min(max(memory.usedRatio, 0), 1))
                .tint(memory.usedRatio > 0.9 ? .orange : .blue)
            HStack(spacing: 12) {
                dimension("App", memory.app)
                dimension("Wired", memory.wired)
                dimension("Compressed", memory.compressed)
                dimension("Cached", memory.cached)
            }
            if memory.swapUsed > 0 || memory.swapTotal > 0 {
                Divider().padding(.vertical, 1)
                HStack(spacing: 4) {
                    Image(systemName: "arrow.left.arrow.right.circle")
                        .font(.caption2).foregroundStyle(.secondary)
                    Text("Swap")
                        .font(.caption2).foregroundStyle(.secondary)
                    Spacer()
                    Text(memory.swapTotal == 0
                        ? humanBytes(memory.swapUsed)
                        : "\(humanBytes(memory.swapUsed)) / \(humanBytes(memory.swapTotal))")
                        .font(.caption.weight(.medium)).monospacedDigit()
                        .foregroundStyle(memory.swapUsed > 0 ? .primary : .secondary)
                }
            }
        }
        .padding(12)
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 12))
    }

    private func dimension(_ label: String, _ bytes: UInt64) -> some View {
        VStack(alignment: .leading, spacing: 1) {
            Text(label).font(.caption2).foregroundStyle(.secondary)
            Text(humanBytes(bytes)).font(.caption.weight(.medium)).monospacedDigit()
        }
    }

    private var pressureColor: Color {
        switch memory.pressure {
        case 2: return .yellow
        case 3: return .red
        case 1: return .green
        default: return .secondary
        }
    }
}

/// 一个应用分组：组头（三态勾选 + 应用名 + 进程数 + 合计内存 + 展开箭头），
/// 展开后列出成员进程行（缩进）。组头勾选联动整组，成员可单独勾选。
struct ProcGroupSection: View {
    let group: ProcGroup
    let selection: EntrySelection
    let expanded: Bool
    let isSelected: (Int32) -> Bool
    let onToggleGroup: () -> Void
    let onToggleExpand: () -> Void
    let onToggleMember: (Int32) -> Void

    var body: some View {
        VStack(spacing: 0) {
            groupHeader
            if expanded {
                VStack(spacing: 2) {
                    ForEach(group.members) { proc in
                        ProcRow(
                            proc: proc,
                            selected: isSelected(proc.pid),
                            indented: true
                        ) {
                            onToggleMember(proc.pid)
                        }
                    }
                }
                .padding(.leading, 22)
                .padding(.top, 2)
                .transition(.opacity)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
    }

    private var groupHeader: some View {
        HStack(spacing: 10) {
            Button(action: onToggleGroup) {
                Image(systemName: checkboxIcon)
                    .foregroundStyle(selection == .none ? Color.secondary : Color.accentColor)
                    .font(.body)
            }
            .buttonStyle(.plain)

            // 单进程组不显示展开箭头（无成员可下钻）。
            if group.count > 1 {
                Button(action: onToggleExpand) {
                    Image(systemName: expanded ? "chevron.down" : "chevron.right")
                        .font(.caption).foregroundStyle(.secondary)
                        .frame(width: 12)
                }
                .buttonStyle(.plain)
            } else {
                Spacer().frame(width: 12)
            }

            VStack(alignment: .leading, spacing: 2) {
                Text(group.appName.isEmpty ? "(pid \(group.id))" : group.appName)
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                HStack(spacing: 6) {
                    Text("\(group.count) 个进程")
                        .font(.caption2).foregroundStyle(.secondary)
                    if group.dangerousCount > 0 {
                        GroupTag(text: "危险 \(group.dangerousCount)", color: .red)
                    }
                    if group.idleCount > 0 {
                        GroupTag(text: "空闲 \(group.idleCount)", color: .green)
                    }
                }
            }

            Spacer(minLength: 4)

            Text(humanBytes(group.totalBytes))
                .font(.system(.subheadline, design: .rounded).weight(.semibold))
                .monospacedDigit()
        }
        .contentShape(Rectangle())
        .onTapGesture { if group.count > 1 { onToggleExpand() } }
    }

    private var checkboxIcon: String {
        switch selection {
        case .full: return "checkmark.square.fill"
        case .partial: return "minus.square.fill"
        case .none: return "square"
        }
    }
}

/// 组头聚合小徽标（如「危险 3」「空闲 2」）。
struct GroupTag: View {
    let text: String
    let color: Color

    var body: some View {
        Text(text)
            .font(.caption2.weight(.semibold))
            .padding(.horizontal, 5).padding(.vertical, 1)
            .background(color.opacity(0.18), in: Capsule())
            .foregroundStyle(color)
    }
}

/// 单个进程行：勾选框 + 名称/分类 + 风险徽标 + 内存。选中态整行浅色高亮。
struct ProcRow: View {
    let proc: ProcInfo
    let selected: Bool
    /// 作为分组成员时缩进展示（去掉卡片背景，跟随组容器）。
    var indented: Bool = false
    let onToggle: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Button(action: onToggle) {
                Image(systemName: selected ? "checkmark.square.fill" : "square")
                    .foregroundStyle(selected ? Color.accentColor : Color.secondary)
                    .font(.body)
            }
            .buttonStyle(.plain)

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(proc.name.isEmpty ? "(pid \(proc.pid))" : proc.name)
                        .font(.subheadline.weight(.medium))
                        .lineLimit(1)
                    if proc.isDevKind {
                        Text(proc.kindLabel)
                            .font(.caption2)
                            .padding(.horizontal, 5).padding(.vertical, 1)
                            .background(.tertiary.opacity(0.4), in: Capsule())
                            .foregroundStyle(.secondary)
                    }
                }
                HStack(spacing: 6) {
                    RiskBadge(risk: proc.termRisk, label: proc.riskLabel, color: riskColor)
                    if proc.isIdle {
                        Text("空闲 \(uptimeLabel)")
                            .font(.caption2).foregroundStyle(.green)
                    } else {
                        Text("pid \(proc.pid)")
                            .font(.caption2).foregroundStyle(.tertiary)
                    }
                }
            }

            Spacer(minLength: 4)

            Text(humanBytes(proc.rss))
                .font(.system(.subheadline, design: .rounded).weight(.semibold))
                .monospacedDigit()
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .background(
            selected ? Color.accentColor.opacity(0.10) : Color.clear,
            in: RoundedRectangle(cornerRadius: 8)
        )
        .contentShape(Rectangle())
        .onTapGesture(perform: onToggle)
    }

    private var riskColor: Color {
        switch proc.termRisk {
        case 1: return .green
        case 2: return .orange
        case 3: return .red
        default: return .gray
        }
    }

    private var uptimeLabel: String {
        let h = proc.uptimeSecs / 3600
        if h >= 1 { return "\(h)h" }
        return "\(proc.uptimeSecs / 60)m"
    }
}
