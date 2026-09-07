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

/// 会话级、低内存有界的目录历史结果缓存。
///
/// 只缓存**完整扫描结果**，不缓存浅扫占位数据。返回概览再进入磁盘浏览器、
/// 或在目录间来回切换时，都能立即显示上一次精确结果；后台刷新完成后再替换。
@MainActor
final class DiskListingCache {
    static let shared = DiskListingCache()

    private var values: [String: [DirEntryInfo]] = [:]
    private var lru: [String] = []
    private var totalEntries = 0
    private let maxFolders = 12
    private let maxEntries = 4096

    private init() {}

    func value(for path: String) -> [DirEntryInfo]? {
        guard let value = values[path] else { return nil }
        touch(path)
        return value
    }

    func store(_ entries: [DirEntryInfo], for path: String) {
        if let old = values[path] {
            totalEntries -= old.count
            values.removeValue(forKey: path)
            lru.removeAll { $0 == path }
        }

        // 单个目录的直接条目已超过整个缓存预算时不驻留；当前页面仍正常展示，
        // 离开后释放，避免一个异常宽目录永久推高常驻内存。
        guard entries.count <= maxEntries else {
            return
        }
        values[path] = entries
        totalEntries += entries.count
        touch(path)

        // 至少保留刚写入的当前目录；其余按 LRU 驱逐。
        while lru.count > 1 && (lru.count > maxFolders || totalEntries > maxEntries) {
            let victim = lru.removeFirst()
            if let removed = values.removeValue(forKey: victim) {
                totalEntries -= removed.count
            }
        }
    }

    /// 删除会影响目标、目标后代及祖先目录的合计；这些历史项全部失效。
    func invalidateAffected(by paths: [String]) {
        let keys = Array(values.keys)
        for key in keys where paths.contains(where: { related(key, $0) }) {
            if let removed = values.removeValue(forKey: key) {
                totalEntries -= removed.count
            }
            lru.removeAll { $0 == key }
        }
    }

    private func touch(_ path: String) {
        lru.removeAll { $0 == path }
        lru.append(path)
    }

    private func related(_ a: String, _ b: String) -> Bool {
        a == b || isAncestor(a, of: b) || isAncestor(b, of: a)
    }

    private func isAncestor(_ ancestor: String, of path: String) -> Bool {
        let prefix = ancestor.hasSuffix("/") ? ancestor : ancestor + "/"
        return path.hasPrefix(prefix)
    }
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

    /// 后台全量扫描是否仍在运行（浅扫列表已可交互）。
    @Published private(set) var isSizing = false
    /// 当前显示内容是否来自上一次完整扫描（后台正在刷新）。
    @Published private(set) var showingCached = false
    /// 流式扫描进度（已累计字节 / 已处理文件数），用于"统计中 N 项 · X"。
    @Published private(set) var scanProgress = ScanProgressInfo()
    /// 进入某层的代次令牌：下钻/返回/刷新会自增，旧的后台补合计任务据此丢弃结果。
    private var generation = 0
    /// 当前唯一的后台全量扫描；进入新目录会先取消旧句柄，避免重叠抢盘。
    private var activeScan: DiskScanJob?
    private let cache = DiskListingCache.shared

    /// 起点默认用户主目录，可一路上溯到 /。
    init(root: String = NSHomeDirectory()) {
        self.path = root
    }

    var canGoUp: Bool { path != "/" }

    /// 当前路径拆成面包屑段：每段带显示名 + 该段对应的绝对路径，供点击直达任意祖先层。
    /// 根 `/` 单独作为第一段（显示为 "/"），其余按分隔符逐段累积绝对路径。
    var breadcrumbs: [(name: String, path: String)] {
        var result: [(String, String)] = [("/", "/")]
        var current = ""
        for component in path.split(separator: "/") {
            current += "/" + component
            result.append((String(component), current))
        }
        return result
    }

    /// 经筛选后的当前层条目（UI 实际渲染的列表）。
    var visibleEntries: [DirEntryInfo] {
        filter.isActive ? entries.filter { filter.matches($0) } : entries
    }

    var levelTotal: UInt64 { visibleEntries.reduce(0) { $0 + $1.bytes } }

    /// 进度栏文案：有历史时后台"更新中"，首次扫描时显示已累计体积（边扫边涨）。
    var progressLabel: String {
        if showingCached { return "更新中" }
        if scanProgress.bytes > 0 { return "统计中 · \(humanBytes(scanProgress.bytes))" }
        return "统计中"
    }

    /// 列表顺序/填充签名：仅在可见项顺序或"已算/未算"状态变化时改变，
    /// 用作 SwiftUI 动画触发键，让流式重排以动画呈现（不参与渲染开销）。
    var orderSignature: Int {
        var hasher = Hasher()
        for e in visibleEntries {
            hasher.combine(e.path)
            hasher.combine(e.sizeComputed)
        }
        return hasher.finalize()
    }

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

    /// 进入某目录：**两阶段加载**。
    /// 阶段 1：浅扫秒出本层（文件带精确大小，目录先显示"计算中"）；
    /// 阶段 2：Rust 后台做一次可取消的全量扫描，完成后原子替换精确结果。
    ///
    /// 使用单次全量扫描而非逐子目录扫描，保证跨兄弟目录的 `(dev,inode)` 全局
    /// 去重语义不变；句柄取消会真正停止 Rust walker，快速下钻不会叠加 I/O。
    func enter(_ target: String, forceRefresh: Bool = false) {
        activeScan?.cancel()
        generation += 1
        let gen = generation
        path = target
        lastMessage = nil
        isSizing = true
        scanProgress = ScanProgressInfo()

        // 缓存命中：保留上次完整结果，不闪空、不回退为 0 字节占位。
        // 未命中：才走毫秒级浅扫作为首次首屏。
        let cached = cache.value(for: target)
        if let cached {
            entries = Self.sorted(cached, key: sortKey, ascending: ascending)
            loading = false
            showingCached = true
        } else {
            entries = []
            loading = true
            showingCached = false
        }

        // 立即启动 Rust 后台扫描；句柄创建只负责 spawn，不阻塞 UI。
        let scan = TraceCore.startDirScan(target, reuseCache: !forceRefresh)
        activeScan = scan

        Task {
            var hasHistory = cached != nil

            // 内存未命中时先读 SQLite 跨启动缓存；命中后仍保持完整旧数据，
            // 不回退到浅扫的 0 字节目录占位。
            if !hasHistory {
                let persisted = await Self.fetchPersisted(target)
                guard gen == self.generation else {
                    scan.cancel()
                    return
                }
                if let persisted {
                    self.cache.store(persisted, for: target)
                    self.entries = Self.sorted(
                        persisted,
                        key: self.sortKey,
                        ascending: self.ascending
                    )
                    self.loading = false
                    self.showingCached = true
                    hasHistory = true
                }
            }

            // 从未有过完整历史时才浅扫，保证第一次使用也能毫秒级出列表。
            if !hasHistory {
                let shallow = await Self.fetchShallow(target)
                guard gen == self.generation else {
                    scan.cancel()
                    return
                }
                self.entries = Self.sorted(shallow, key: self.sortKey, ascending: self.ascending)
                self.loading = false
            }

            // 阶段 2：轮询 Rust 句柄。扫描在后台线程运行。
            // - 无历史（首次）：读取**部分结果 + 进度**，让列表"边扫边长出来"；
            // - 有历史（缓存/SQLite 命中）：保持完整旧数据不回退，仅在末尾原子替换，
            //   避免部分合计（偏小）造成"先大后小"的视觉倒退。
            while !scan.isDone {
                if gen != self.generation {
                    scan.cancel()
                    return
                }
                let progress = scan.progress
                let partial = hasHistory ? [] : scan.partialResult()
                if gen == self.generation {
                    self.scanProgress = progress
                    if !partial.isEmpty {
                        withAnimation(.easeInOut(duration: 0.28)) {
                            self.entries = Self.sorted(partial, key: self.sortKey, ascending: self.ascending)
                            self.loading = false
                        }
                    }
                }
                try? await Task.sleep(for: .milliseconds(120))
            }
            guard gen == self.generation else {
                scan.cancel()
                return
            }
            // 只有完整结果已经发布时才更新缓存/UI；取消任务永不污染历史缓存。
            if scan.hasResult {
                let full = scan.result()
                self.cache.store(full, for: target)
                self.scanProgress = scan.progress
                withAnimation(.easeInOut(duration: 0.3)) {
                    self.entries = Self.sorted(full, key: self.sortKey, ascending: self.ascending)
                    self.loading = false
                }
            }
            self.isSizing = false
            self.showingCached = false
            if self.activeScan === scan {
                self.activeScan = nil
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
        activeScan?.cancel()
        activeScan = nil
        generation += 1
        isSizing = false
        showingCached = false
        deleting = true
        let currentPath = path
        Task {
            let summary = await Self.runDelete(targets, confirm: confirm)
            self.cache.invalidateAffected(by: targets + [currentPath])
            self.selectedRoots = []
            self.deleting = false
            self.enter(currentPath)
            self.lastMessage = summary
        }
    }

    /// 删除单个路径（文件信息面板的「删除此文件」）：走同一安全链路，完成后刷新当前层。
    func deleteOne(path target: String, confirm: Bool) {
        activeScan?.cancel()
        activeScan = nil
        generation += 1
        isSizing = false
        showingCached = false
        deleting = true
        let currentPath = path
        Task {
            let summary = await Self.runDelete([target], confirm: confirm)
            self.cache.invalidateAffected(by: [target, currentPath])
            self.selectedRoots.remove(target)
            self.deleting = false
            self.enter(currentPath)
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
            base = list.sorted {
                if $0.sizeComputed != $1.sizeComputed { return !$0.sizeComputed }
                return $0.bytes > $1.bytes
            }
        case .modified:
            base = list.sorted { $0.modifiedSecs > $1.modifiedSecs }
        case .name:
            base = list.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        case .count:
            base = list.sorted {
                if $0.sizeComputed != $1.sizeComputed { return !$0.sizeComputed }
                return $0.fileCount > $1.fileCount
            }
        }
        let defaultAscending = (key == .name)
        return ascending == defaultAscending ? base : base.reversed()
    }

    // MARK: 后台纯函数

    private static func fetchPersisted(_ path: String) async -> [DirEntryInfo]? {
        await Task.detached(priority: .userInitiated) { TraceCore.cachedDir(path) }.value
    }

    private static func fetchShallow(_ path: String) async -> [DirEntryInfo] {
        await Task.detached(priority: .userInitiated) { TraceCore.listDirShallow(path) }.value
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
    /// 点开某文件查看基础信息（辅助删除决策）。nil 表示未打开。
    @State private var detailEntry: DirEntryInfo? = nil
    /// 是否打开「空间扫描」（大文件/重复文件）覆盖层。
    @State private var showScan = false

    init(root: String = NSHomeDirectory(), onClose: @escaping () -> Void) {
        _model = StateObject(wrappedValue: DiskExplorerModel(root: root))
        self.onClose = onClose
    }

    var body: some View {
        ZStack {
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
                .animation(.easeInOut(duration: 0.2), value: model.loading)
                .animation(.easeInOut(duration: 0.25), value: model.path)
            if model.hasSelection {
                Divider()
                selectionBar
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }
        }
        .frame(width: 380)
        .frame(minHeight: 460, maxHeight: 660)
        .animation(.easeInOut(duration: 0.2), value: model.hasSelection)
        .animation(.easeInOut(duration: 0.2), value: showFilters)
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

            // 文件信息面板：同窗口内覆盖层呈现（菜单栏 popover 里不能用 .sheet，
            // 否则「关闭」会连整个 popover 一起收起）。「关闭」仅撤下本层。
            if let entry = detailEntry {
                Color.black.opacity(0.25)
                    .ignoresSafeArea()
                    .onTapGesture { detailEntry = nil }
                FileInfoView(entry: entry, onClose: { detailEntry = nil }) { confirm in
                    model.deleteOne(path: entry.path, confirm: confirm)
                    detailEntry = nil
                }
                .transition(.opacity.combined(with: .scale(scale: 0.97)))
            }

            // 空间扫描覆盖层：大文件 / 重复文件。删除后浏览器缓存整体失效，
            // 关闭时重扫当前层以反映变化。
            if showScan {
                Color.black.opacity(0.25)
                    .ignoresSafeArea()
                    .onTapGesture { closeScan() }
                DiskScanView(root: model.path) { closeScan() }
                    .transition(.opacity.combined(with: .scale(scale: 0.97)))
            }
        }
        .animation(.easeInOut(duration: 0.2), value: detailEntry?.id)
        .animation(.easeInOut(duration: 0.2), value: showScan)
    }

    /// 关闭空间扫描：清理浏览器缓存（可能已删文件）并重扫当前层。
    private func closeScan() {
        showScan = false
        DiskListingCache.shared.invalidateAffected(by: [model.path])
        model.enter(model.path)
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
                showScan = true
            } label: {
                Image(systemName: "doc.text.magnifyingglass")
            }
            .buttonStyle(.borderless)
            .help("扫描当前目录的大文件 / 重复文件")

            Button {
                model.enter(model.path, forceRefresh: true)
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

            breadcrumbBar

            Spacer(minLength: 4)

            if model.isSizing {
                ProgressView()
                    .controlSize(.mini)
                Text(model.progressLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .contentTransition(.numericText())
            } else if !model.visibleEntries.isEmpty {
                Text(humanBytes(model.levelTotal))
                    .font(.caption).foregroundStyle(.secondary)
                    .contentTransition(.numericText())
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 6)
        .animation(.easeInOut(duration: 0.2), value: model.isSizing)
    }

    // 可点击路径面包屑：每一段直达对应祖先层，不再只能逐级 back。
    // 横向滚动 + 末段（当前层）高亮不可点；深路径自动滚到末尾露出当前目录。
    private var breadcrumbBar: some View {
        ScrollViewReader { proxy in
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 2) {
                    let crumbs = model.breadcrumbs
                    ForEach(Array(crumbs.enumerated()), id: \.offset) { index, crumb in
                        let isLast = index == crumbs.count - 1
                        if index > 1 {
                            Text("/")
                                .font(.caption.monospaced())
                                .foregroundStyle(.tertiary)
                        }
                        Button {
                            if !isLast { model.enter(crumb.path) }
                        } label: {
                            Text(crumb.name)
                                .font(.caption.monospaced())
                                .foregroundStyle(isLast ? Color.primary : Color.accentColor)
                                .lineLimit(1)
                        }
                        .buttonStyle(.plain)
                        .disabled(isLast || model.loading)
                        .id(index)
                    }
                }
            }
            .onChange(of: model.path) { _ in
                withAnimation { proxy.scrollTo(model.breadcrumbs.count - 1, anchor: .trailing) }
            }
            .onAppear {
                proxy.scrollTo(model.breadcrumbs.count - 1, anchor: .trailing)
            }
        }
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
                            onOpen: {
                                // 目录下钻；文件点开基础信息面板（辅助删除决策）。
                                if entry.isDir { model.enter(entry.path) }
                                else { detailEntry = entry }
                            },
                            onInfo: { detailEntry = entry }
                        )
                        .transition(.asymmetric(
                            insertion: .opacity.combined(with: .move(edge: .top)),
                            removal: .opacity
                        ))
                    }
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 8)
                // 流式增长/重排时行位移成动画，而非硬切。
                .animation(.easeInOut(duration: 0.28), value: model.orderSignature)
            }
            .transition(.opacity)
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
    /// 点信息图标查看基础信息（文件名/扩展名/大小/创建·修改时间）。
    let onInfo: () -> Void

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

            Button(action: onOpen) {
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
                                    if entry.isDir && !entry.sizeComputed {
                                        // 未算出：微光骨架，暗示"正在填充"，而非空/0。
                                        ShimmerCapsule()
                                    } else {
                                        Capsule().fill(entry.isDir ? Color.accentColor : Color.secondary)
                                            .frame(width: max(2, geo.size.width * entry.ratio))
                                    }
                                }
                            }
                            .frame(height: 4)
                        }
                    }

                    VStack(alignment: .trailing, spacing: 3) {
                        if entry.isDir && !entry.sizeComputed {
                            Text("计算中")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Text("—")
                                .font(.caption2)
                                .foregroundStyle(.tertiary)
                        } else {
                            Text(humanBytes(entry.bytes))
                                .font(.system(.subheadline, design: .rounded).weight(.semibold))
                                .monospacedDigit()
                                .contentTransition(.numericText())
                            Text(entry.isDir ? "\(entry.fileCount) 项" : relativeTime(entry.modifiedSecs))
                                .font(.caption2).foregroundStyle(.secondary)
                        }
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

            // 文件：额外的信息按钮，点开基础信息面板（目录靠上面的下钻箭头）。
            if !entry.isDir {
                Button(action: onInfo) {
                    Image(systemName: "info.circle")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .help("查看文件信息")
            }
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

/// 占比条的"计算中"骨架：一道高亮沿轨道循环滑动，暗示"正在填充"。
/// 纯装饰，不表达任何真实占比。
struct ShimmerCapsule: View {
    @State private var phase: CGFloat = -1

    var body: some View {
        GeometryReader { geo in
            let w = geo.size.width
            Capsule()
                .fill(
                    LinearGradient(
                        colors: [
                            Color.accentColor.opacity(0.15),
                            Color.accentColor.opacity(0.55),
                            Color.accentColor.opacity(0.15),
                        ],
                        startPoint: .leading,
                        endPoint: .trailing
                    )
                )
                .frame(width: max(w * 0.4, 12))
                .offset(x: phase * w)
                .onAppear {
                    withAnimation(.easeInOut(duration: 1.1).repeatForever(autoreverses: false)) {
                        phase = 1.2
                    }
                }
        }
        .clipShape(Capsule())
    }
}

/// 文件基础信息面板：点开某文件后展示名称/扩展名/类型/大小/创建·修改时间 +
/// 删除风险与解释（复用 rules），辅助用户判断"要不要删"。数据按需实时 stat。
struct FileInfoView: View {
    let entry: DirEntryInfo
    let onClose: () -> Void
    /// 删除此文件：confirm=true 表示已获危险项二次确认。
    let onDelete: (_ confirm: Bool) -> Void

    @State private var info: FileDetail? = nil
    @State private var assessment: DiskDeleteAssessment? = nil
    @State private var loading = true
    @State private var showDeleteConfirm = false

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("文件信息").font(.headline)
                Spacer()
                Button("关闭", action: onClose).buttonStyle(.borderless)
            }
            .padding(.horizontal, 16).padding(.vertical, 12)
            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    // 标题：图标 + 名称
                    HStack(spacing: 10) {
                        Image(systemName: entry.isDir ? "folder.fill" : entry.category.icon)
                            .font(.title2)
                            .foregroundStyle(entry.isDir ? Color.accentColor : .secondary)
                        Text(info?.name ?? entry.name)
                            .font(.headline)
                            .lineLimit(2).truncationMode(.middle)
                    }

                    if loading {
                        ProgressView().frame(maxWidth: .infinity).padding(.vertical, 8)
                    } else if let info, !info.exists {
                        Text("文件已不存在").font(.subheadline).foregroundStyle(.secondary)
                    } else if let info {
                        VStack(spacing: 0) {
                            infoRow("类型", info.isDir ? "文件夹" : entry.category.label)
                            Divider()
                            infoRow("扩展名", info.ext.isEmpty ? "—" : ".\(info.ext)")
                            Divider()
                            infoRow("大小", info.isDir ? "\(entry.fileCount) 项" : humanBytes(info.sizeBytes))
                            Divider()
                            infoRow("创建时间", absoluteTime(info.createdSecs))
                            Divider()
                            infoRow("修改时间", absoluteTime(info.modifiedSecs))
                        }
                        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
                    }

                    // 完整路径
                    VStack(alignment: .leading, spacing: 3) {
                        Text("路径").font(.caption).foregroundStyle(.secondary)
                        Text(entry.path)
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    }

                    // 删除风险与解释（rules）
                    if let a = assessment {
                        HStack(alignment: .top, spacing: 8) {
                            RiskBadge(risk: a.risk, label: a.riskLabel, color: riskColor(a.risk))
                            Text(a.explanation)
                                .font(.caption).foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                        .padding(10)
                        .background(riskColor(a.risk).opacity(0.10), in: RoundedRectangle(cornerRadius: 10))
                    }

                    HStack(spacing: 8) {
                        Button {
                            NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: entry.path)])
                        } label: {
                            Label("在 Finder 中显示", systemImage: "folder")
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)

                        Spacer()

                        Button(role: .destructive) {
                            // 危险/受保护项二次确认；否则直接删。受保护项 Rust 侧仍会拒绝。
                            if assessment?.requiresConfirm ?? true {
                                showDeleteConfirm = true
                            } else {
                                onDelete(false)
                            }
                        } label: {
                            Label("删除此文件", systemImage: "trash")
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .tint(.red)
                        .disabled(!(info?.exists ?? false))
                    }
                }
                .padding(16)
            }
        }
        .frame(width: 360)
        .frame(minHeight: 360, maxHeight: 520)
        // 作为覆盖层呈现，需自带不透明背景 + 圆角 + 阴影。
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 14))
        .clipShape(RoundedRectangle(cornerRadius: 14))
        .shadow(color: .black.opacity(0.25), radius: 20, y: 8)
        .padding(20)
        .confirmationDialog(
            "删除「\(entry.name)」？",
            isPresented: $showDeleteConfirm,
            titleVisibility: .visible
        ) {
            Button("删除", role: .destructive) { onDelete(true) }
            Button("取消", role: .cancel) {}
        } message: {
            Text(assessment?.explanation ?? "此操作不可撤销。")
        }
        .onAppear {
            let path = entry.path
            Task {
                let f = await Task.detached(priority: .userInitiated) { TraceCore.fileInfo(path) }.value
                let a = await Task.detached(priority: .userInitiated) { TraceCore.assessDelete(path) }.value
                self.info = f
                self.assessment = a
                self.loading = false
            }
        }
    }

    private func infoRow(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label).font(.subheadline).foregroundStyle(.secondary)
            Spacer()
            Text(value).font(.subheadline).monospacedDigit()
                .lineLimit(1).truncationMode(.middle)
        }
        .padding(.horizontal, 12).padding(.vertical, 9)
    }

    private func riskColor(_ risk: UInt32) -> Color {
        switch risk {
        case 1: return .green
        case 2: return .orange
        case 3: return .red
        default: return .gray
        }
    }
}

/// Unix 秒 → 绝对本地时间字符串（"2026-08-24 14:16"）。0 视为未知。
func absoluteTime(_ secs: UInt64) -> String {
    guard secs > 0 else { return "—" }
    let df = DateFormatter()
    df.dateFormat = "yyyy-MM-dd HH:mm"
    return df.string(from: Date(timeIntervalSince1970: TimeInterval(secs)))
}
