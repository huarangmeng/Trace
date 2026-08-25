import SwiftUI

// 大文件 / 重复文件扫描（product-design §5 P2）：
// 在磁盘浏览器当前目录下，扫出「最大的若干文件」与「内容完全一致的重复文件组」，
// 帮助快速定位可回收空间。扫描（有界 top-N / 哈希+逐字节校验）全在 Rust Core，
// 本视图只发起、展示、并把删除转发到同一条 rules 安全链路（assess/delete_path）。

/// 扫描模式：大文件 / 重复文件。
enum DiskScanMode: String, CaseIterable, Identifiable {
    case large = "大文件"
    case duplicate = "重复文件"
    var id: String { rawValue }
}

@MainActor
final class DiskScanModel: ObservableObject {
    /// 扫描根目录（进入时的当前浏览器目录）。
    let root: String

    @Published var mode: DiskScanMode = .large
    @Published var scanning = false
    @Published var largeFiles: [LargeFileItem] = []
    @Published var duplicates: [DuplicateGroup] = []
    /// 已扫描过的模式（避免切回已扫的 tab 再次重扫）。
    private var scanned: Set<DiskScanMode> = []
    @Published var lastMessage: String? = nil
    @Published var deleting = false

    init(root: String) { self.root = root }

    /// 当前模式的可回收合计（大文件=全部体积；重复=各组可回收合计）。
    var reclaimableHint: UInt64 {
        switch mode {
        case .large: return largeFiles.reduce(0) { $0 + $1.bytes }
        case .duplicate: return duplicates.reduce(0) { $0 + $1.reclaimable }
        }
    }

    /// 进入或切换 tab 时按需扫描（已扫过的 tab 不重扫）。
    func scanIfNeeded() {
        guard !scanned.contains(mode) else { return }
        rescan()
    }

    /// 强制重扫当前模式。
    func rescan() {
        let target = mode
        let path = root
        scanning = true
        lastMessage = nil
        Task {
            switch target {
            case .large:
                let items = await Self.fetchLarge(path)
                if self.mode == target { self.largeFiles = items }
            case .duplicate:
                let groups = await Self.fetchDuplicates(path)
                if self.mode == target { self.duplicates = groups }
            }
            self.scanned.insert(target)
            if self.mode == target { self.scanning = false }
        }
    }

    /// 删除一批路径（走 Rust 安全链路：受保护/未确认会被拒绝），完成后重扫当前模式。
    func delete(_ paths: [String], confirm: Bool) {
        guard !paths.isEmpty else { return }
        deleting = true
        let target = mode
        Task {
            let summary = await Self.runDelete(paths, confirm: confirm)
            self.deleting = false
            self.lastMessage = summary
            // 删除会改变结果，标记当前模式需重扫并立即刷新。
            self.scanned.remove(target)
            if self.mode == target { self.rescan() }
        }
    }

    /// 某路径是否需要二次确认（危险/受保护）。
    static func needsConfirm(_ paths: [String]) async -> Bool {
        await Task.detached(priority: .userInitiated) {
            paths.contains { TraceCore.assessDelete($0).requiresConfirm }
        }.value
    }

    // MARK: 后台纯函数

    private static func fetchLarge(_ path: String) async -> [LargeFileItem] {
        await Task.detached(priority: .userInitiated) { TraceCore.largeFiles(path) }.value
    }
    private static func fetchDuplicates(_ path: String) async -> [DuplicateGroup] {
        await Task.detached(priority: .userInitiated) { TraceCore.duplicates(path) }.value
    }
    private static func runDelete(_ paths: [String], confirm: Bool) async -> String {
        await Task.detached(priority: .userInitiated) {
            var deleted = 0, protectedN = 0, blocked = 0, failed = 0
            for p in paths {
                switch TraceCore.deletePath(p, confirm: confirm) {
                case .deleted: deleted += 1
                case .protectedPath: protectedN += 1
                case .confirmRequired: blocked += 1
                case .notPresent: deleted += 1
                case .ioError: failed += 1
                }
            }
            var parts: [String] = []
            if deleted > 0 { parts.append("已删除 \(deleted) 项") }
            if protectedN > 0 { parts.append("受保护跳过 \(protectedN) 项") }
            if blocked > 0 { parts.append("待确认 \(blocked) 项") }
            if failed > 0 { parts.append("失败 \(failed) 项") }
            return parts.isEmpty ? "无变化" : parts.joined(separator: "，")
        }.value
    }
}

/// 大文件 / 重复文件扫描面板（磁盘浏览器内覆盖层呈现，风格对齐 FileInfoView）。
struct DiskScanView: View {
    @StateObject private var model: DiskScanModel
    let onClose: () -> Void

    /// 待确认删除的目标路径（危险/受保护时弹二次确认）。
    @State private var pendingDelete: [String] = []
    @State private var showDeleteConfirm = false

    init(root: String, onClose: @escaping () -> Void) {
        _model = StateObject(wrappedValue: DiskScanModel(root: root))
        self.onClose = onClose
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()

            Picker("模式", selection: $model.mode) {
                ForEach(DiskScanMode.allCases) { m in Text(m.rawValue).tag(m) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .padding(.horizontal, 14).padding(.vertical, 8)
            .onChange(of: model.mode) { _, _ in model.scanIfNeeded() }

            Divider()
            content
            if let msg = model.lastMessage {
                Divider()
                Text(msg).font(.caption).foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 14).padding(.vertical, 6)
            }
        }
        .frame(width: 380)
        .frame(minHeight: 460, maxHeight: 660)
        .background(.background)
        .onAppear { model.scanIfNeeded() }
        .confirmationDialog(
            "删除选中的 \(pendingDelete.count) 项？",
            isPresented: $showDeleteConfirm,
            titleVisibility: .visible
        ) {
            Button("删除", role: .destructive) {
                model.delete(pendingDelete, confirm: true)
                pendingDelete = []
            }
            Button("取消", role: .cancel) { pendingDelete = [] }
        } message: {
            Text("含危险或受保护项。受保护的系统/账户目录会被自动跳过，其余按安全链路删除，操作不可撤销。")
        }
    }

    private var header: some View {
        HStack {
            Text("空间扫描").font(.headline)
            Spacer()
            if model.scanning || model.deleting {
                ProgressView().controlSize(.small)
            }
            Button {
                model.rescan()
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("重新扫描")
            .disabled(model.scanning || model.deleting)

            Button("关闭", action: onClose).buttonStyle(.borderless)
        }
        .padding(.horizontal, 16).padding(.vertical, 12)
    }

    @ViewBuilder
    private var content: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                // 扫描根目录 + 可回收提示。
                HStack {
                    Text(root.isEmpty ? "/" : (root as NSString).lastPathComponent)
                        .font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    Spacer()
                    if !model.scanning && reclaimableHint > 0 {
                        Text(model.mode == .large ? "合计 \(humanBytes(reclaimableHint))"
                                                   : "可回收 \(humanBytes(reclaimableHint))")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
                .padding(.horizontal, 14).padding(.top, 8)

                if model.scanning {
                    scanningPlaceholder
                } else {
                    switch model.mode {
                    case .large: largeContent
                    case .duplicate: duplicateContent
                    }
                }
            }
            .padding(.bottom, 12)
        }
    }

    private var reclaimableHint: UInt64 { model.reclaimableHint }
    private var root: String { model.root }

    private var scanningPlaceholder: some View {
        VStack(spacing: 8) {
            ProgressView()
            Text("正在扫描…较大目录可能需要一会儿")
                .font(.caption).foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity).padding(.vertical, 30)
    }

    // 大文件列表：每行体积 + 名称 + 删除。
    @ViewBuilder
    private var largeContent: some View {
        if model.largeFiles.isEmpty {
            emptyHint("未发现 ≥ 100 MB 的大文件")
        } else {
            ForEach(model.largeFiles) { item in
                LargeFileRow(item: item) { requestDelete([item.path]) }
                    .padding(.horizontal, 10)
            }
        }
    }

    // 重复文件组：每组一份体积 + 成员路径 + 「保留 1 份删其余」。
    @ViewBuilder
    private var duplicateContent: some View {
        if model.duplicates.isEmpty {
            emptyHint("未发现内容完全一致的重复文件")
        } else {
            ForEach(model.duplicates) { group in
                DuplicateGroupRow(group: group) { requestDelete(Array(group.paths.dropFirst())) }
                    .padding(.horizontal, 10)
            }
        }
    }

    private func emptyHint(_ text: String) -> some View {
        Text(text)
            .font(.caption).foregroundStyle(.secondary)
            .frame(maxWidth: .infinity).padding(.vertical, 26)
    }

    /// 发起删除：先按 rules 评估是否需二次确认，需则弹框，否则直接删。
    private func requestDelete(_ paths: [String]) {
        guard !paths.isEmpty else { return }
        Task {
            if await DiskScanModel.needsConfirm(paths) {
                pendingDelete = paths
                showDeleteConfirm = true
            } else {
                model.delete(paths, confirm: false)
            }
        }
    }
}

/// 单个大文件行：图标 + 名称/路径 + 体积 + 删除按钮。
struct LargeFileRow: View {
    let item: LargeFileItem
    let onDelete: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "doc.fill").foregroundStyle(.secondary)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.name).font(.subheadline.weight(.medium)).lineLimit(1)
                Text(item.path).font(.caption2).foregroundStyle(.tertiary)
                    .lineLimit(1).truncationMode(.middle)
            }
            Spacer(minLength: 4)
            Text(humanBytes(item.bytes))
                .font(.system(.subheadline, design: .rounded).weight(.semibold))
                .monospacedDigit()
            Button {
                onDelete()
            } label: {
                Image(systemName: "trash")
            }
            .buttonStyle(.borderless)
            .help("删除此文件（走安全链路）")
        }
        .padding(.horizontal, 10).padding(.vertical, 7)
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 8))
    }
}

/// 一组重复文件：组头（份数 + 单份体积 + 可回收）+ 成员路径 + 一键删多余。
struct DuplicateGroupRow: View {
    let group: DuplicateGroup
    /// 删除「除第一份外」的其余副本。
    let onDeleteExtras: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("\(group.count) 份相同 · 每份 \(humanBytes(group.fileSize))")
                    .font(.subheadline.weight(.medium))
                Spacer()
                Text("可回收 \(humanBytes(group.reclaimable))")
                    .font(.caption).foregroundStyle(.orange).monospacedDigit()
            }
            ForEach(Array(group.paths.enumerated()), id: \.offset) { index, path in
                HStack(spacing: 6) {
                    Image(systemName: index == 0 ? "checkmark.circle.fill" : "circle")
                        .font(.caption2)
                        .foregroundStyle(index == 0 ? Color.green : Color.secondary)
                    Text(path)
                        .font(.caption2).foregroundStyle(index == 0 ? .secondary : .tertiary)
                        .lineLimit(1).truncationMode(.middle)
                }
            }
            HStack {
                Text("保留第 1 份（绿色），删除其余副本")
                    .font(.caption2).foregroundStyle(.tertiary)
                Spacer()
                Button(role: .destructive) {
                    onDeleteExtras()
                } label: {
                    Label("删多余 \(group.count - 1) 份", systemImage: "trash")
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .tint(.red)
            }
        }
        .padding(10)
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
    }
}
