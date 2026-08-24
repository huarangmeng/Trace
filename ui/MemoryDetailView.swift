import SwiftUI

// 内存详情页：点概览「内存」卡片进入，回答"为什么内存满了"（product-design §4）。
//
// 分层（AGENTS.md §5）：判断/分级/终止全在 Rust Core，本视图只展示与转发用户操作。
// 选择模型对齐磁盘浏览器：逐行勾选 + 全选 + 底部合计 + 终止走安全链路（分级 + 确认）。
// 终止落在"读取列表时那一份进程快照"上（同一 ProcessSession handle），保证 pid 语义一致。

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

    // MARK: 选择

    var hasSelection: Bool { !selectedPids.isEmpty }

    var selectedBytes: UInt64 {
        procs.filter { selectedPids.contains($0.pid) }.reduce(0) { $0 + $1.rss }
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
                        ForEach(model.procs) { proc in
                            ProcRow(
                                proc: proc,
                                selected: model.selectedPids.contains(proc.pid)
                            ) {
                                model.toggle(proc.pid)
                            }
                        }
                    }
                }
                .padding(14)
                .animation(.easeInOut(duration: 0.28), value: model.procs.map(\.pid))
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
                Text("存在 \(model.idleDaemons.count) 个疑似空闲 Daemon，可安全终止；下次构建自动重建。")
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
            Text("进程（按内存）").font(.headline)
            Spacer()
            Button(model.allSelected ? "取消全选" : "全选") {
                model.toggleSelectAll()
            }
            .buttonStyle(.borderless)
            .controlSize(.small)
            .disabled(model.procs.isEmpty)
        }
    }

    // 底部操作栏：已选合计 + 终止按钮。对齐磁盘浏览器。
    private var selectionBar: some View {
        HStack(spacing: 10) {
            if let msg = model.lastMessage {
                Text(msg).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            } else {
                Text("已选 \(model.selectedPids.count) 项 · \(humanBytes(model.selectedBytes))")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            if model.terminating {
                ProgressView().controlSize(.small)
            }
            Button("清除选择") { model.selectedPids = [] }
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

/// 单个进程行：勾选框 + 名称/分类 + 风险徽标 + 内存。选中态整行浅色高亮。
struct ProcRow: View {
    let proc: ProcInfo
    let selected: Bool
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
