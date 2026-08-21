import SwiftUI

// 磁盘浏览器（Disk Explorer，见 product-design §4 视角一）：
// 逐级展开查看**每个文件 / 文件夹的占用**，可切换排序、按类型/体积/时间筛选，
// 支持多选（父子联动）+ 层级删除。每进入一层只列该层直接子项
// （Rust `disk_list_dir` 按需列举，内存只驻留当前层）。
// UI 零业务逻辑：占用/去重/排序键值/类型分类/删除安全评估都在 Rust Core，
// 这里只渲染 + 转发。删除一律经 Rust `assess`/`delete_path` 安全链路。
//
// 父子联动选择模型：`selectedRoots` 存「被整体选中的子树根路径」。
// - 勾选某项 = 把它加入 roots（代表选中其整棵子树，层级删除）。
// - 判定某项是否选中：它本身是 root，或它的某个祖先是 root（继承选中）。
// - 取消一个「继承选中」的子项：把最近的祖先 root「物化」成它各直接子项——
//   即用 Rust `childDirNames` 展开祖先为兄弟集合、加入 roots，再移除被取消项，
//   祖先随之变为「半选」。整个过程只做一次 read_dir，无子树重扫。

/// 条目在父子联动下的三态选中：无 / 半选（子树里有被选中的后代）/ 全选。
enum EntrySelection {
    case none     // 未选中，子树里也没有被选中的后代
    case partial  // 自身未整体选中，但子树里含被选中的后代根 → 半选
    case full     // 自身或某祖先是选中根 → 整棵子树选中
}

/// 磁盘浏览器状态：当前目录 + 该层条目 + 排序 + 筛选 + 父子联动多选 + 删除。
@MainActor
final class DiskExplorerModel: ObservableObject {
    @Published var path: String
    @Published private(set) var entries: [DirEntryInfo] = []  // 当前层全部（未过滤）
    @Published var loading = false

    // 排序
    @Published var sortKey: DiskSortKey = .size { didSet { resort() } }
    @Published var ascending = false { didSet { resort() } }

    // 筛选（纯视图过滤，作用于 entries，不重扫）
    @Published var filter = DiskFilter()

    // 多选：被整体选中的子树根路径集合（父子联动，见文件头说明）。
    @Published var selectedRoots: Set<String> = []
    @Published var lastMessage: String? = nil
    @Published var deleting = false

    /// 起点默认用户主目录，可一路上溯到 /。
    init(root: String = NSHomeDirectory()) {
        self.path = root
    }

    var canGoUp: Bool { path != "/" }

    /// 经筛选后的当前层条目（UI 实际渲染的列表）。
    var visibleEntries: [DirEntryInfo] {
        filter.isActive ? entries.filter { filter.matches($0) } : entries
    }

    var levelTotal: UInt64 { visibleEntries.reduce(0) { $0 + $1.bytes } }

    // MARK: 选择判定（父子联动）

    /// 某路径是否「有效选中」：自身是 root，或某祖先是 root（继承）。
    func isSelected(_ path: String) -> Bool {
        if selectedRoots.contains(path) { return true }
        return ancestorRoot(of: path) != nil
    }

    func isSelected(_ entry: DirEntryInfo) -> Bool { isSelected(entry.path) }

    /// 三态选中：自身/祖先是 root → full；否则若子树里含选中根 → partial；都无 → none。
    /// 半选只对目录有意义（文件没有更深的后代根）。
    func selectionState(of entry: DirEntryInfo) -> EntrySelection {
        if isSelected(entry.path) { return .full }
        if entry.isDir && hasDescendantRoot(entry.path) { return .partial }
        return .none
    }

    /// 子树里是否存在被选中的根（即该目录被「部分选中」）。
    private func hasDescendantRoot(_ path: String) -> Bool {
        selectedRoots.contains { isAncestor(path, of: $0) }
    }

    /// 找出覆盖 `path` 的最近祖先 root（不含自身）；没有则 nil。
    private func ancestorRoot(of path: String) -> String? {
        var best: String? = nil
        for r in selectedRoots where r != path {
            if isAncestor(r, of: path) {
                if best == nil || r.count > best!.count { best = r } // 取最近（最长）
            }
        }
        return best
    }

    /// `a` 是否为 `b` 的祖先目录（路径前缀，按分隔符对齐）。
    private func isAncestor(_ a: String, of b: String) -> Bool {
        if a == b { return false }
        let prefix = a.hasSuffix("/") ? a : a + "/"
        return b.hasPrefix(prefix)
    }

    var hasSelection: Bool { !selectedRoots.isEmpty }

    /// 有效选中的可见条目（用于合计展示）。
    var selectedVisibleEntries: [DirEntryInfo] { visibleEntries.filter { isSelected($0) } }
    var selectedVisibleBytes: UInt64 { selectedVisibleEntries.reduce(0) { $0 + $1.bytes } }

    // MARK: 选择操作（父子联动核心）

    /// 切换某条目的选中态（三态联动）。
    func toggle(_ entry: DirEntryInfo) {
        let p = entry.path
        if selectedRoots.contains(p) {
            // 本就是显式 root：直接取消。
            selectedRoots.remove(p)
            return
        }
        if let anc = ancestorRoot(of: p) {
            // 继承选中（full）：把祖先物化为其直接子项，再移除本项 → 祖先变半选。
            materialize(ancestor: anc, excluding: p)
        } else {
            // none 或 partial：整体选中本项 → 加入为 root，并清掉被它子树吞并的后代 root
            //（否则会重复计数、半选状态残留）。
            selectedRoots = selectedRoots.filter { !isAncestor(p, of: $0) }
            selectedRoots.insert(p)
        }
    }

    /// 把 `ancestor`（一个 root）沿着到 `target` 的路径逐层物化为兄弟集合，
    /// 最终把 `target` 排除在选择之外。只用 childDirNames，一层一次 read_dir。
    private func materialize(ancestor: String, excluding target: String) {
        selectedRoots.remove(ancestor)
        var current = ancestor
        // 逐层下降：current 的直接子项都选中，除了「通往 target 的那一支」，
        // 那一支继续下降；到达 target 的父目录时，排除 target 本身。
        while current != target {
            guard let nextComponent = nextComponent(from: current, toward: target) else { break }
            let nextPath = current.hasSuffix("/") ? current + nextComponent : current + "/" + nextComponent
            // 该层：加入除 nextPath 外的所有直接子目录为 root。
            let siblings = TraceCore.childDirNames(current)
            for name in siblings {
                let sp = current.hasSuffix("/") ? current + name : current + "/" + name
                if sp != nextPath { selectedRoots.insert(sp) }
            }
            if nextPath == target {
                // 到达目标：目标被排除（不加入），完成。
                break
            }
            current = nextPath
        }
    }

    /// 从 `base` 朝 `target` 前进一层的路径分量名。
    private func nextComponent(from base: String, toward target: String) -> String? {
        let prefix = base.hasSuffix("/") ? base : base + "/"
        guard target.hasPrefix(prefix) else { return nil }
        let rest = String(target.dropFirst(prefix.count))
        return rest.split(separator: "/").first.map(String.init)
    }

    /// 全选 / 全不选当前可见层。
    func toggleSelectAll() {
        let visible = visibleEntries
        let allSelected = !visible.isEmpty && visible.allSatisfy { isSelected($0) }
        if allSelected {
            // 取消：移除落在可见项子树内或等于可见项的 root。
            let paths = Set(visible.map { $0.path })
            selectedRoots = selectedRoots.filter { r in
                !paths.contains(r) && !visible.contains { isAncestor($0.path, of: r) || $0.path == r }
            }
            // 若可见项由更高祖先继承选中，需逐个 toggle 掉。
            for e in visible where isSelected(e) { toggle(e) }
        } else {
            // 选中所有未整体选中的可见项；走 toggle 以复用「半选→全选并清理被吞并后代」逻辑。
            for e in visible where !isSelected(e) { toggle(e) }
        }
    }

    var allVisibleSelected: Bool {
        let visible = visibleEntries
        return !visible.isEmpty && visible.allSatisfy { isSelected($0) }
    }

    // MARK: 导航

    func enter(_ target: String) {
        path = target
        loading = true
        entries = []
        lastMessage = nil
        Task {
            let list = await Self.fetchList(target)
            if target == self.path {
                self.entries = Self.sorted(list, key: self.sortKey, ascending: self.ascending)
                self.loading = false
            }
        }
    }

    func goUp() {
        guard canGoUp else { return }
        let parent = (path as NSString).deletingLastPathComponent
        enter(parent.isEmpty ? "/" : parent)
    }

    func start() {
        if entries.isEmpty && !loading { enter(path) }
    }

    // MARK: 删除

    /// 删除选中项：逐个「选中根」走 Rust 安全链路（层级删除整棵子树）。
    func deleteSelected(confirm: Bool) {
        let targets = Array(selectedRoots)
        guard !targets.isEmpty else { return }
        deleting = true
        Task {
            let summary = await Self.runDelete(targets, confirm: confirm)
            let list = await Self.fetchList(self.path)
            self.entries = Self.sorted(list, key: self.sortKey, ascending: self.ascending)
            self.selectedRoots = []
            self.deleting = false
            self.lastMessage = summary
        }
    }

    /// 选择里是否有需要二次确认（危险/受保护）的根——决定是否弹确认框。
    func selectionNeedsConfirm() async -> Bool {
        let targets = Array(selectedRoots)
        return await Task.detached(priority: .userInitiated) {
            targets.contains { TraceCore.assessDelete($0).requiresConfirm }
        }.value
    }

    // MARK: 排序（纯本地重排，数据已在手，无需重扫）

    private func resort() {
        entries = Self.sorted(entries, key: sortKey, ascending: ascending)
    }

    private static func sorted(_ list: [DirEntryInfo], key: DiskSortKey, ascending: Bool) -> [DirEntryInfo] {
        let base: [DirEntryInfo]
        switch key {
        case .size:
            base = list.sorted { $0.bytes > $1.bytes }
        case .modified:
            base = list.sorted { $0.modifiedSecs > $1.modifiedSecs }
        case .name:
            base = list.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        case .count:
            base = list.sorted { $0.fileCount > $1.fileCount }
        }
        let defaultAscending = (key == .name)
        return ascending == defaultAscending ? base : base.reversed()
    }

    // MARK: 后台纯函数

    private static func fetchList(_ path: String) async -> [DirEntryInfo] {
        await Task.detached(priority: .userInitiated) { TraceCore.listDir(path) }.value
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

/// 磁盘浏览器面板：顶部返回 + 路径面包屑 + 排序 + 筛选，下方多选占用列表，底部操作栏。
struct DiskExplorerView: View {
    @StateObject private var model: DiskExplorerModel
    let onClose: () -> Void

    @State private var showDeleteConfirm = false
    @State private var showFilters = false

    init(root: String = NSHomeDirectory(), onClose: @escaping () -> Void) {
        _model = StateObject(wrappedValue: DiskExplorerModel(root: root))
        self.onClose = onClose
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            pathBar
            Divider()
            sortBar
            if showFilters {
                Divider()
                FilterBar(filter: $model.filter)
            }
            Divider()
            content
            if model.hasSelection {
                Divider()
                selectionBar
            }
        }
        .frame(width: 380)
        .frame(minHeight: 460, maxHeight: 660)
        .onAppear { model.start() }
        .confirmationDialog(
            "删除选中的 \(model.selectedRoots.count) 项（\(humanBytes(model.selectedVisibleBytes)) 起）？",
            isPresented: $showDeleteConfirm,
            titleVisibility: .visible
        ) {
            Button("删除", role: .destructive) { model.deleteSelected(confirm: true) }
            Button("取消", role: .cancel) {}
        } message: {
            Text("含危险或受保护项，且目录将按整棵子树删除。受保护的系统/账户目录会被自动跳过，其余按安全链路删除，操作不可撤销。")
        }
    }

    private var header: some View {
        HStack(spacing: 8) {
            Button(action: onClose) {
                Image(systemName: "chevron.backward")
                Text("概览")
            }
            .buttonStyle(.borderless)

            Spacer()
            Text("磁盘浏览器").font(.headline)
            Spacer()

            Button {
                model.enter(model.path)
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("重新扫描当前目录")
            .disabled(model.loading)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }

    private var pathBar: some View {
        HStack(spacing: 8) {
            Button(action: model.goUp) {
                Image(systemName: "arrow.up")
            }
            .buttonStyle(.borderless)
            .disabled(!model.canGoUp || model.loading)
            .help("返回上级")

            Text(model.path)
                .font(.caption.monospaced())
                .lineLimit(1)
                .truncationMode(.head)
                .foregroundStyle(.secondary)

            Spacer(minLength: 4)

            if !model.visibleEntries.isEmpty {
                Text(humanBytes(model.levelTotal))
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 6)
    }

    // 排序栏：维度选择器 + 升降序 + 筛选开关 + 全选。
    private var sortBar: some View {
        HStack(spacing: 8) {
            Picker("排序", selection: $model.sortKey) {
                ForEach(DiskSortKey.allCases) { key in
                    Text(key.rawValue).tag(key)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .disabled(model.entries.isEmpty)

            Button {
                model.ascending.toggle()
            } label: {
                Image(systemName: model.ascending ? "arrow.up" : "arrow.down")
            }
            .buttonStyle(.borderless)
            .help(model.ascending ? "升序" : "降序")
            .disabled(model.entries.isEmpty)

            Button {
                showFilters.toggle()
            } label: {
                Image(systemName: model.filter.isActive
                      ? "line.3.horizontal.decrease.circle.fill"
                      : "line.3.horizontal.decrease.circle")
            }
            .buttonStyle(.borderless)
            .help("筛选")
            .foregroundStyle(model.filter.isActive ? Color.accentColor : .secondary)

            Button {
                model.toggleSelectAll()
            } label: {
                Image(systemName: model.allVisibleSelected ? "checklist.checked" : "checklist")
            }
            .buttonStyle(.borderless)
            .help("全选 / 全不选")
            .disabled(model.visibleEntries.isEmpty)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
    }

    @ViewBuilder
    private var content: some View {
        if model.loading {
            VStack(spacing: 8) {
                ProgressView()
                Text("正在统计占用…").font(.caption).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if model.entries.isEmpty {
            Text("该目录为空或无法访问")
                .font(.caption).foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if model.visibleEntries.isEmpty {
            Text("没有符合筛选条件的项")
                .font(.caption).foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            ScrollView {
                LazyVStack(spacing: 4) {
                    ForEach(model.visibleEntries) { entry in
                        DiskEntryRow(
                            entry: entry,
                            selection: model.selectionState(of: entry),
                            onToggle: { model.toggle(entry) },
                            onOpen: { if entry.isDir { model.enter(entry.path) } }
                        )
                    }
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 8)
            }
        }
    }

    // 底部操作栏：已选合计 + 删除按钮。
    private var selectionBar: some View {
        HStack(spacing: 10) {
            if let msg = model.lastMessage {
                Text(msg).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            } else {
                Text("已选 \(model.selectedRoots.count) 项 · \(humanBytes(model.selectedVisibleBytes))")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            if model.deleting {
                ProgressView().controlSize(.small)
            }
            Button("清除选择") { model.selectedRoots = [] }
                .buttonStyle(.borderless)
                .controlSize(.small)
            Button("删除") {
                Task {
                    if await model.selectionNeedsConfirm() {
                        showDeleteConfirm = true
                    } else {
                        model.deleteSelected(confirm: false)
                    }
                }
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.small)
            .tint(.red)
            .disabled(model.deleting)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
    }
}

/// 筛选栏：类型多选 chips + 体积阈值 + 时间窗。纯视图过滤，切换即时生效。
struct FilterBar: View {
    @Binding var filter: DiskFilter

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            // 类型 chips（可多选，空=全部）。
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(EntryCategory.allCases) { cat in
                        CategoryChip(
                            category: cat,
                            selected: filter.categories.contains(cat)
                        ) {
                            if filter.categories.contains(cat) { filter.categories.remove(cat) }
                            else { filter.categories.insert(cat) }
                        }
                    }
                }
                .padding(.horizontal, 2)
            }

            HStack(spacing: 10) {
                Picker("体积", selection: $filter.size) {
                    ForEach(SizeThreshold.allCases) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.menu)
                .controlSize(.small)

                Picker("时间", selection: $filter.time) {
                    ForEach(TimeWindow.allCases) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.menu)
                .controlSize(.small)

                Spacer()

                if filter.isActive {
                    Button("清除") { filter = DiskFilter() }
                        .buttonStyle(.borderless)
                        .controlSize(.small)
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
    }
}

/// 单个类型筛选标签。
struct CategoryChip: View {
    let category: EntryCategory
    let selected: Bool
    let onTap: () -> Void

    var body: some View {
        Button(action: onTap) {
            HStack(spacing: 3) {
                Image(systemName: category.icon).font(.caption2)
                Text(category.label).font(.caption2)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(
                selected ? Color.accentColor.opacity(0.20) : Color.secondary.opacity(0.12),
                in: Capsule()
            )
            .foregroundStyle(selected ? Color.accentColor : .secondary)
        }
        .buttonStyle(.plain)
    }
}

/// 单行条目：勾选框 + 图标 + 名称/时间 + 占比条 + 占用体积。目录可点进下钻。
struct DiskEntryRow: View {
    let entry: DirEntryInfo
    let selection: EntrySelection
    let onToggle: () -> Void
    let onOpen: () -> Void

    // 三态勾选框图标：全选 √ / 半选 − / 未选 空。
    private var checkboxIcon: String {
        switch selection {
        case .full: return "checkmark.square.fill"
        case .partial: return "minus.square.fill"
        case .none: return "square"
        }
    }
    private var checkboxColor: Color {
        selection == .none ? .secondary : Color.accentColor
    }
    // 行背景：全选实底、半选淡底、未选透明。
    private var rowTint: Color {
        switch selection {
        case .full: return Color.accentColor.opacity(0.10)
        case .partial: return Color.accentColor.opacity(0.05)
        case .none: return Color.clear
        }
    }

    var body: some View {
        HStack(spacing: 8) {
            Button(action: onToggle) {
                Image(systemName: checkboxIcon)
                    .foregroundStyle(checkboxColor)
            }
            .buttonStyle(.plain)
            .help(selection == .partial ? "部分选中：点击可整体选中此目录" : "")

            Button(action: entry.isDir ? onOpen : onToggle) {
                HStack(spacing: 10) {
                    Image(systemName: entry.isDir ? "folder.fill" : entry.category.icon)
                        .foregroundStyle(entry.isDir ? Color.accentColor : .secondary)
                        .frame(width: 18)

                    VStack(alignment: .leading, spacing: 3) {
                        Text(entry.name).font(.subheadline).lineLimit(1).truncationMode(.middle)
                        HStack(spacing: 6) {
                            GeometryReader { geo in
                                ZStack(alignment: .leading) {
                                    Capsule().fill(.quaternary)
                                    Capsule().fill(entry.isDir ? Color.accentColor : Color.secondary)
                                        .frame(width: max(2, geo.size.width * entry.ratio))
                                }
                            }
                            .frame(height: 4)
                        }
                    }

                    VStack(alignment: .trailing, spacing: 3) {
                        Text(humanBytes(entry.bytes))
                            .font(.system(.subheadline, design: .rounded).weight(.semibold))
                            .monospacedDigit()
                        Text(entry.isDir ? "\(entry.fileCount) 项" : relativeTime(entry.modifiedSecs))
                            .font(.caption2).foregroundStyle(.secondary)
                    }
                    .frame(width: 84, alignment: .trailing)

                    Image(systemName: "chevron.right")
                        .font(.caption2)
                        .foregroundStyle(Color.secondary)
                        .opacity(entry.isDir ? 1 : 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
        .padding(.vertical, 5)
        .padding(.horizontal, 8)
        .background(
            rowTint,
            in: RoundedRectangle(cornerRadius: 8)
        )
    }
}

/// 把 Unix 秒转成紧凑相对时间（"3天前"/"2小时前"）。0 视为未知。
func relativeTime(_ secs: UInt64) -> String {
    guard secs > 0 else { return "—" }
    let now = Date().timeIntervalSince1970
    let diff = now - Double(secs)
    if diff < 60 { return "刚刚" }
    if diff < 3600 { return "\(Int(diff / 60))分钟前" }
    if diff < 86400 { return "\(Int(diff / 3600))小时前" }
    if diff < 86400 * 30 { return "\(Int(diff / 86400))天前" }
    if diff < 86400 * 365 { return "\(Int(diff / (86400 * 30)))个月前" }
    return "\(Int(diff / (86400 * 365)))年前"
}
