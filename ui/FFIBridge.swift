import Foundation

// 集中所有 swift-bridge FFI 调用，把 Rust 结果转成 Swift 值类型。
// UI 层零业务逻辑（AGENTS.md §5）：这里只做取数与类型转换，不做判断/统计。

// MARK: - 内存

struct MemoryInfo {
    var total: UInt64 = 0
    var used: UInt64 = 0
    var free: UInt64 = 0
    var wired: UInt64 = 0
    var compressed: UInt64 = 0
    var app: UInt64 = 0
    var cached: UInt64 = 0
    var swapTotal: UInt64 = 0
    var swapUsed: UInt64 = 0
    var pressure: UInt32 = 0  // 0未知 1正常 2警告 3紧急

    var usedRatio: Double { total == 0 ? 0 : Double(used) / Double(total) }

    var pressureLabel: String {
        switch pressure {
        case 1: return "正常"
        case 2: return "警告"
        case 3: return "紧急"
        default: return "—"
        }
    }
}

// MARK: - 清理

struct CleanSource: Identifiable {
    let id: String
    let name: String
    let risk: UInt32  // 1安全 2审阅 3危险
    let explanation: String
    let path: String
    let bytes: UInt64

    var riskLabel: String {
        switch risk {
        case 1: return "安全"
        case 2: return "审阅"
        case 3: return "危险"
        default: return "—"
        }
    }
    var requiresConfirm: Bool { risk == 3 }
}

enum CleanResult: UInt32 {
    case deleted = 0
    case unknownSource = 1
    case notPresent = 2
    case confirmRequired = 3
    case ioError = 4

    var message: String {
        switch self {
        case .deleted: return "已清理"
        case .unknownSource: return "未知来源"
        case .notPresent: return "已不存在"
        case .confirmRequired: return "需要确认"
        case .ioError: return "清理失败"
        }
    }
}

// MARK: - 进程

struct ProcKindGroup: Identifiable {
    let id: Int
    let label: String
    let procs: UInt32
    let rss: UInt64
}

/// 单个进程（内存维度 + 分类 + 终止前的安全评估）。判断全在 Rust，这里只映射。
struct ProcInfo: Identifiable {
    let id: Int32          // 用 pid 作为稳定标识
    let pid: Int32
    let ppid: Int32
    let name: String
    let rss: UInt64
    let uptimeSecs: UInt64
    let kindCode: UInt32
    let kindLabel: String
    let isIdle: Bool
    /// 该进程归并到的「应用根」pid（沿 ppid 向上）。用于按应用分组。
    let appRootPid: Int32
    /// 终止风险：1安全 2审阅 3危险。
    let termRisk: UInt32
    let termRequiresConfirm: Bool
    let termExplanation: String

    var riskLabel: String {
        switch termRisk {
        case 1: return "安全"
        case 2: return "审阅"
        case 3: return "危险"
        default: return "—"
        }
    }

    /// 是否为开发者关心的、可识别类别（用于默认聚焦/筛选）。
    var isDevKind: Bool { kindCode != 0 }
}

/// 终止进程的结果码（对齐 Rust TerminateOutcome::code）。
enum TerminateResult: UInt32 {
    case terminated = 0
    case confirmRequired = 1
    case notPresent = 2
    case failed = 3

    var message: String {
        switch self {
        case .terminated: return "已终止"
        case .confirmRequired: return "需要确认"
        case .notPresent: return "已不存在"
        case .failed: return "终止失败（可能需要权限）"
        }
    }
}

/// 一次进程快照会话：封装 swift-bridge 的 `ProcessSnapshot` opaque handle。
/// 读取的进程列表与随后的 `terminate(pid:)` 落在同一份快照上，保证 pid 语义一致，
/// 避免 pid 复用导致误杀。UI 通过它列表 + 终止，不接触 FFI 细节。
///
/// `@unchecked Sendable`：句柄只被单一任务串行访问（先在后台任务里 capture + 列表，
/// 之后在后台任务里 terminate），从不并发共享；标记以便在后台线程上创建/使用，
/// 不阻塞主线程（进程 capture 走 libproc，需离开 UI 线程）。
final class ProcessSession: @unchecked Sendable {
    private let handle: ProcessSnapshot

    init() {
        handle = process_snapshot()
    }

    /// 读取全部进程（含分类 + 终止评估）。默认按内存降序。
    func processes() -> [ProcInfo] {
        let n = handle.proc_count()
        var out: [ProcInfo] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            let pid = handle.proc_pid(i)
            out.append(ProcInfo(
                id: pid,
                pid: pid,
                ppid: handle.proc_ppid(i),
                name: handle.proc_name(i).toString(),
                rss: handle.proc_rss(i),
                uptimeSecs: handle.proc_uptime(i),
                kindCode: handle.proc_kind_code(i),
                kindLabel: handle.proc_kind_label(i).toString(),
                isIdle: handle.proc_is_idle(i, TraceCore.idleThresholdSecs),
                appRootPid: handle.proc_app_root_pid(i),
                termRisk: handle.proc_term_risk(i),
                termRequiresConfirm: handle.proc_term_requires_confirm(i),
                termExplanation: handle.proc_term_explanation(i).toString()
            ))
        }
        out.sort { $0.rss > $1.rss }
        return out
    }

    /// 终止某进程（dangerous 需 confirm=true）。Rust 侧先评估再发信号：
    /// 先 SIGTERM 优雅退出，宽限期内不退则自动升级 SIGKILL 强制终止。
    @discardableResult
    func terminate(pid: Int32, confirm: Bool) -> TerminateResult {
        let code = handle.proc_terminate(pid, confirm)
        return TerminateResult(rawValue: code) ?? .failed
    }
}

// MARK: - 磁盘

/// 卷容量（某路径所在文件系统）。
struct DiskCapacityInfo {
    var total: UInt64 = 0
    var used: UInt64 = 0
    var free: UInt64 = 0

    var usedRatio: Double { total == 0 ? 0 : Double(used) / Double(total) }
}

/// 条目类型分类（对齐 Rust Category::code）。判断在 Rust，这里只映射展示。
enum EntryCategory: UInt32, CaseIterable, Identifiable {
    case other = 0
    case cache = 1
    case log = 2
    case build = 3
    case media = 4
    case document = 5
    case archive = 6
    case code = 7
    var id: UInt32 { rawValue }

    var label: String {
        switch self {
        case .other: return "其他"
        case .cache: return "缓存"
        case .log: return "日志"
        case .build: return "构建产物"
        case .media: return "媒体"
        case .document: return "文档"
        case .archive: return "压缩包"
        case .code: return "代码"
        }
    }

    var icon: String {
        switch self {
        case .other: return "questionmark.folder"
        case .cache: return "arrow.triangle.2.circlepath"
        case .log: return "text.alignleft"
        case .build: return "hammer"
        case .media: return "photo"
        case .document: return "doc.text"
        case .archive: return "archivebox"
        case .code: return "chevron.left.forwardslash.chevron.right"
        }
    }
}

/// 磁盘浏览器里当前层的一个条目：一个文件或一个子目录。
struct DirEntryInfo: Identifiable {
    let id: String        // 用完整路径作为稳定标识
    let name: String
    let path: String
    let isDir: Bool
    var bytes: UInt64     // 文件为自身占用；目录为其子树合计（已去重）。目录在浅扫阶段为 0，后台补齐。
    var fileCount: UInt64
    let modifiedSecs: UInt64  // 最近修改时间（Unix 秒），供按时间排序
    let category: EntryCategory

    /// 目录占用是否已算出。文件恒为 true；目录在浅扫阶段为 false，后台补齐后置 true。
    var sizeComputed: Bool = true
    var scanState: UInt32 = 2
    var previousBytes: UInt64? = nil
    var isHistorical: Bool = false

    var ratio: Double = 0 // 占当前层合计的比例（由门面填充，供占比条使用）
}

/// 扫描进度（流式）：已累计字节 + 已处理文件数。
struct ScanProgressInfo {
    var bytes: UInt64 = 0
    var files: UInt64 = 0
}

struct BrowserSnapshotInfo {
    let entries: [DirEntryInfo]
    let found: Bool
    let done: Bool
    let verified: Bool
    let progress: ScanProgressInfo
    let message: String
}

final class BrowserScanJob {
    private let handle: BrowserScan
    init(path: String, reuseCache: Bool) { handle = browser_start(path, reuseCache) }
    func cancel() { handle.browser_cancel() }
    func snapshot() -> BrowserSnapshotInfo {
        let view = handle.browser_snapshot()
        let listing = view.view_listing()
        let count = listing.entry_count()
        var maxBytes: UInt64 = 0
        for i in 0..<count { maxBytes = max(maxBytes, listing.entry_bytes(i)) }
        var entries: [DirEntryInfo] = []
        for i in 0..<count {
            let path = listing.entry_path(i).toString()
            let bytes = listing.entry_bytes(i)
            let state = view.view_state(i)
            entries.append(DirEntryInfo(
                id: path, name: listing.entry_name(i).toString(), path: path,
                isDir: listing.entry_is_dir(i), bytes: bytes,
                fileCount: listing.entry_file_count(i), modifiedSecs: listing.entry_modified(i),
                category: EntryCategory(rawValue: listing.entry_category(i)) ?? .other,
                sizeComputed: state == 2, scanState: state,
                ratio: maxBytes == 0 ? 0 : Double(bytes) / Double(maxBytes)
            ))
        }
        return BrowserSnapshotInfo(entries: entries, found: listing.listing_found(), done: view.view_done(), verified: view.view_verified(),
            progress: ScanProgressInfo(bytes: view.view_bytes(), files: view.view_files()), message: view.view_message().toString())
    }
}

/// 可取消的后台目录流式扫描任务。封装 swift-bridge 生成类型，避免 UI 泄露 FFI 细节。
/// 扫描过程中周期性发布部分结果，UI 可轮询 `partialResult()` 实现"边扫边长出来"。
final class DiskScanJob {
    private let handle: DirScanHandle

    init(path: String, reuseCache: Bool = false) {
        handle = disk_list_start(path, reuseCache)
    }

    var isDone: Bool { handle.scan_done() }
    var hasResult: Bool { handle.scan_has_result() }

    /// 当前流式进度（随扫描推进增长）。
    var progress: ScanProgressInfo {
        ScanProgressInfo(bytes: handle.scan_progress_bytes(), files: handle.scan_progress_files())
    }

    func cancel() {
        handle.scan_cancel()
    }

    /// 最终完整结果（仅在 `hasResult == true` 后读取，所有条目 sizeComputed=true）。
    func result() -> [DirEntryInfo] {
        readSnapshot(computed: true)
    }

    /// 同一趟遍历流式产出的 top-N 大文件（边扫边增长）。磁盘浏览器与「大文件」
    /// 空间扫描共用这一个句柄：一次遍历，两处流式呈现。
    func largeFiles() -> [LargeFileItem] {
        let n = handle.scan_large_count()
        var out: [LargeFileItem] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            out.append(LargeFileItem(path: handle.scan_large_path(i).toString(), bytes: handle.scan_large_bytes(i)))
        }
        return out
    }

    /// 扫描中的部分结果：目录合计仍在累计，标记 sizeComputed=false，UI 显示累计值并标注统计中。
    func partialResult() -> [DirEntryInfo] {
        readSnapshot(computed: false)
    }

    /// 读取当前 handle 里的列表快照。`computed` 表示这些数值是否已是最终值。
    private func readSnapshot(computed: Bool) -> [DirEntryInfo] {
        let listing = handle.scan_listing()
        let n = listing.entry_count()
        var maxBytes: UInt64 = 0
        for i in 0..<n { maxBytes = max(maxBytes, listing.entry_bytes(i)) }

        var out: [DirEntryInfo] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            let bytes = listing.entry_bytes(i)
            let isDir = listing.entry_is_dir(i)
            out.append(DirEntryInfo(
                id: listing.entry_path(i).toString(),
                name: listing.entry_name(i).toString(),
                path: listing.entry_path(i).toString(),
                isDir: isDir,
                bytes: bytes,
                fileCount: listing.entry_file_count(i),
                modifiedSecs: listing.entry_modified(i),
                category: EntryCategory(rawValue: listing.entry_category(i)) ?? .other,
                // 部分结果里目录合计尚在增长，标记未定；文件本身精确。
                sizeComputed: computed || !isDir,
                ratio: maxBytes == 0 ? 0 : Double(bytes) / Double(maxBytes)
            ))
        }
        return out
    }
}

/// 单个文件/目录的基础信息（按需 stat，实时最新）。供点开文件时展示，辅助删除决策。
struct FileDetail {
    let exists: Bool
    let name: String
    let ext: String        // 扩展名，无则空串
    let isDir: Bool
    let sizeBytes: UInt64
    let createdSecs: UInt64
    let modifiedSecs: UInt64
}

/// 删除某路径的安全评估（来自 Rust cleaner::assess）。
struct DiskDeleteAssessment {
    let risk: UInt32          // 1安全 2审阅 3危险
    let protected: Bool       // 受保护路径，禁止删除
    let requiresConfirm: Bool // 需二次确认（危险或受保护）
    let explanation: String

    var riskLabel: String {
        switch risk {
        case 1: return "安全"
        case 2: return "审阅"
        case 3: return "危险"
        default: return "—"
        }
    }
}

enum DeleteMode: UInt32, Sendable {
    case trash = 0
    case permanent = 1
    var actionTitle: String { self == .trash ? "移到废纸篓" : "直接删除（不可撤销）" }
    var completedTitle: String { self == .trash ? "已移到废纸篓" : "已直接删除" }
    static let explanation = "移到废纸篓可以恢复，但不会立即释放磁盘空间。直接删除不可撤销；文件较多时需要等待。受保护目录始终跳过。"
}
struct DeleteBatchResult: Sendable {
    let message: String
    let removed: Set<String>
}

/// 删除任意路径的结果码（对齐 Rust DeleteOutcome::code）。
enum DiskDeleteResult: UInt32 {
    case deleted = 0
    case protectedPath = 1
    case confirmRequired = 2
    case notPresent = 3
    case ioError = 4

    var message: String {
        switch self {
        case .deleted: return "已删除"
        case .protectedPath: return "受保护，已阻止"
        case .confirmRequired: return "需要确认"
        case .notPresent: return "已不存在"
        case .ioError: return "删除失败"
        }
    }
}

/// 磁盘浏览器的排序维度（product-design §4）。
enum DiskSortKey: String, CaseIterable, Identifiable {
    case size = "占用"
    case modified = "时间"
    case name = "名称"
    case count = "条目数"
    var id: String { rawValue }
}

/// 体积阈值筛选（product-design §4：如 >1GB）。
enum SizeThreshold: String, CaseIterable, Identifiable {
    case all = "全部"
    case mb10 = ">10MB"
    case mb100 = ">100MB"
    case gb1 = ">1GB"
    var id: String { rawValue }

    var minBytes: UInt64 {
        switch self {
        case .all: return 0
        case .mb10: return 10 * 1024 * 1024
        case .mb100: return 100 * 1024 * 1024
        case .gb1: return 1024 * 1024 * 1024
        }
    }
}

/// 时间窗筛选（product-design §4：如 7 天内新增）。按修改时间过滤。
enum TimeWindow: String, CaseIterable, Identifiable {
    case all = "不限"
    case day1 = "24小时"
    case day7 = "7天"
    case day30 = "30天"
    var id: String { rawValue }

    /// 该窗口的起始 Unix 秒（早于此的被过滤掉）；`all` 为 0（不限）。
    var sinceSecs: UInt64 {
        let now = UInt64(Date().timeIntervalSince1970)
        switch self {
        case .all: return 0
        case .day1: return now >= 86400 ? now - 86400 : 0
        case .day7: return now >= 7 * 86400 ? now - 7 * 86400 : 0
        case .day30: return now >= 30 * 86400 ? now - 30 * 86400 : 0
        }
    }
}

/// 当前层的筛选条件（纯视图过滤，作用于已列举的数据，不触发重扫）。
struct DiskFilter {
    /// 选中的类型集合；空集表示不按类型过滤（全部）。
    var categories: Set<EntryCategory> = []
    var size: SizeThreshold = .all
    var time: TimeWindow = .all

    var isActive: Bool { !categories.isEmpty || size != .all || time != .all }

    /// 某条目是否通过筛选。
    func matches(_ e: DirEntryInfo) -> Bool {
        if !categories.isEmpty && !categories.contains(e.category) { return false }
        // 目录浅扫阶段体积未知：先保留在列表中，避免因 bytes=0 被误过滤；
        // 后台精确结果到达后再按真实体积应用筛选。
        if e.sizeComputed && e.bytes < size.minBytes { return false }
        // 时间窗：mtime 早于窗口起点则过滤（0 表示未知时间，宽松放行）。
        let since = time.sinceSecs
        if since > 0 && e.modifiedSecs != 0 && e.modifiedSecs < since { return false }
        return true
    }
}


// MARK: - 增长归因（历史快照）

struct GrowthItem: Identifiable {
    let id = UUID()
    let path: String
    let oldSize: UInt64
    let newSize: UInt64
    let delta: Int64   // 正=增长，负=缩小

    /// 目录名（末段），用于紧凑展示。
    var name: String {
        (path as NSString).lastPathComponent
    }
}

// MARK: - 大文件 / 重复文件扫描（P2）

/// 一个大文件条目：路径 + 占用。
struct LargeFileItem: Identifiable {
    let id = UUID()
    let path: String
    let bytes: UInt64
    var name: String { (path as NSString).lastPathComponent }
}

/// 一组内容完全一致的重复文件（哈希 + 逐字节校验，零误判）。
/// `reclaimable` = 该组保留 1 份后可回收的体积（= size × (count-1)）。
struct DuplicateGroup: Identifiable {
    let id = UUID()
    let fileSize: UInt64       // 单个文件体积
    let reclaimable: UInt64    // 可回收体积
    let paths: [String]        // 组内全部路径（>= 2）
    var count: Int { paths.count }
}

// MARK: - 定时采集调度

/// 一次采集心跳的触发来源（对齐 Rust snapshot::TickReason::from_code）。
enum TickReason: UInt32 {
    case heartbeat = 0  // 定时心跳（每小时基线）
    case launch = 1     // App 启动补采
    case wake = 2       // 系统唤醒补采
    case manual = 3     // 用户手动采集
    case burst = 4      // FSEvents 突发补采（关注目录短时间大幅变化）
}

/// 一次采集心跳的结果（决策全在 Rust，见 snapshot::tick）。
struct TickOutcome {
    let didRecord: Bool
    let recorded: UInt32
    let skipReason: UInt32  // 0未跳过 1间隔未到 2内存压力紧急

    var skipLabel: String {
        switch skipReason {
        case 1: return "距上次采集不足间隔"
        case 2: return "内存压力紧急，让路"
        default: return didRecord ? "已采集" : "未采集"
        }
    }

    /// 面向用户的一句话状态：采集成功给出目录数，跳过给出原因。
    var statusMessage: String {
        if didRecord {
            return "已采集 \(recorded) 个目录"
        }
        switch skipReason {
        case 1: return "已是最新（距上次采集不足间隔）"
        case 2: return "内存压力紧急，已跳过让路"
        default: return "无可采集的目录"
        }
    }
}

// MARK: - Bridge 门面

enum TraceCore {
    /// 空闲判定阈值（秒），与 Rust process::DEFAULT_IDLE_THRESHOLD_SECS 对齐。
    static let idleThresholdSecs: UInt64 = 3600

    /// 读取内存概览。
    static func memory() -> MemoryInfo {
        let m = memory_overview()
        return MemoryInfo(
            total: m.total, used: m.used, free: m.free,
            wired: m.wired, compressed: m.compressed, app: m.app,
            cached: m.cached, swapTotal: m.swap_total, swapUsed: m.swap_used,
            pressure: m.pressure
        )
    }

    /// 是否已获得「完全磁盘访问权限」。判断在 Rust（只读探测 TCC 保护目录，无副作用）。
    static func hasFullDiskAccess() -> Bool {
        has_full_disk_access()
    }

    /// 清理预览（快照提速版）：体积优先取历史快照缓存（默认 24h 有效），大缓存秒出。
    static func cleanPreview() -> [CleanSource] {
        let p = clean_preview_cached(24 * 3600)
        let n = p.cand_count()
        var out: [CleanSource] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            out.append(CleanSource(
                id: p.cand_id(i).toString(),
                name: p.cand_name(i).toString(),
                risk: p.cand_risk(i),
                explanation: p.cand_explanation(i).toString(),
                path: p.cand_path(i).toString(),
                bytes: p.cand_bytes(i)
            ))
        }
        return out
    }

    /// 执行清理。dangerous 需 confirm=true。
    @discardableResult
    static func cleanExecute(_ sourceID: String, mode: DeleteMode, confirm: Bool) -> CleanResult {
        let code = clean_execute(sourceID, mode.rawValue, confirm)
        return CleanResult(rawValue: code) ?? .ioError
    }

    /// 采集一次快照（对 rules 来源）。返回记录目录数。
    @discardableResult
    static func snapshotRecord() -> UInt32 {
        snapshot_record()
    }

    /// 采集心跳：是否真的采集由 Rust 依"距上次多久 + 内存压力 + 触发来源"决策。
    /// Swift 侧只在合适时机（心跳/启动/唤醒/突发/手动）敲一下本方法。
    @discardableResult
    static func snapshotTick(_ reason: TickReason) -> TickOutcome {
        let r = snapshot_tick(reason.rawValue)
        return TickOutcome(
            didRecord: r.did_record,
            recorded: r.recorded,
            skipReason: r.skip_reason
        )
    }

    /// 关注目录路径 = 快照采集的那批目录（rules 已注册且本机存在）。
    /// 供 FSEvents 精确订阅这批目录子树。
    static func watchPaths() -> [String] {
        let w = snapshot_watch_paths()
        let n = w.watch_count()
        var out: [String] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            out.append(w.watch_path(i).toString())
        }
        return out
    }

    /// 最近 window 秒的增长归因（实时重扫 vs 最接近历史点位；短窗更准）。
    /// 只返回真正增长（delta > 0）的项，按增长量降序。
    static func growthRecent(windowSecs: Int64) -> [GrowthItem] {
        readGrowth(snapshot_growth_recent(windowSecs))
    }

    /// 过去 window 秒的增长归因（窗口两端点位差）。
    static func growthSince(windowSecs: Int64) -> [GrowthItem] {
        readGrowth(snapshot_growth(windowSecs))
    }

    private static func readGrowth(_ report: GrowthReport) -> [GrowthItem] {
        let n = report.entry_count()
        var out: [GrowthItem] = []
        for i in 0..<n {
            let delta = report.entry_delta(i)
            guard delta > 0 else { continue }  // 只展示增长
            out.append(GrowthItem(
                path: report.entry_path(i).toString(),
                oldSize: report.entry_old(i),
                newSize: report.entry_new(i),
                delta: delta
            ))
        }
        return out
    }

    /// 进程按类别聚合（内存降序）。
    static func processKindGroups() -> [ProcKindGroup] {
        let snap = process_snapshot()
        let n = snap.kind_group_count()
        var out: [ProcKindGroup] = []
        for g in 0..<n {
            out.append(ProcKindGroup(
                id: Int(g),
                label: snap.kind_group_label(g).toString(),
                procs: snap.kind_group_procs(g),
                rss: snap.kind_group_rss(g)
            ))
        }
        return out
    }

    /// 采集一次进程快照，封装成可读取列表 + 在同一快照上终止的会话。
    /// 终止必须落在“评估时那一份快照”上（pid 语义一致），故用同一 handle。
    static func processSnapshot() -> ProcessSession {
        ProcessSession()
    }

    // MARK: 磁盘

    /// 卷容量：某路径（默认根卷 /）所在文件系统的 total/used/free。
    static func diskCapacity(path: String = "/") -> DiskCapacityInfo {
        let c = disk_capacity(path)
        return DiskCapacityInfo(total: c.total, used: c.used, free: c.free)
    }

    /// 列出某目录的直接子项（文件 + 子目录），每项带占用与文件数，已按占用降序。
    /// **全量版**：目录项体积为其整棵子树合计——大目录会较慢（遍历整棵子树）。
    /// 磁盘浏览器默认改用历史缓存/`listDirShallow` + `startDirScan` 两阶段加载。
    static func listDir(_ path: String) -> [DirEntryInfo] {
        let listing = disk_list_dir(path)
        return readListing(listing, computed: true)
    }

    /// 从 SQLite 读取上一次完整目录列表。nil 表示从未缓存；空数组表示缓存为空目录。
    static func cachedDir(_ path: String) -> [DirEntryInfo]? {
        let listing = disk_list_cached(path)
        guard listing.listing_found() else { return nil }
        return readListing(listing, computed: true)
    }

    /// 浅扫：只列一层，**秒出**。文件项含精确占用；目录项 bytes=0 且
    /// `sizeComputed=false`，后台完整扫描结束后统一替换为精确结果。
    static func listDirShallow(_ path: String) -> [DirEntryInfo] {
        let listing = disk_list_shallow(path)
        // 浅扫阶段：目录未算合计，故标记 sizeComputed = 目录? false : true。
        let n = listing.entry_count()
        var out: [DirEntryInfo] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            let isDir = listing.entry_is_dir(i)
            out.append(DirEntryInfo(
                id: listing.entry_path(i).toString(),
                name: listing.entry_name(i).toString(),
                path: listing.entry_path(i).toString(),
                isDir: isDir,
                bytes: listing.entry_bytes(i),
                fileCount: listing.entry_file_count(i),
                modifiedSecs: listing.entry_modified(i),
                category: EntryCategory(rawValue: listing.entry_category(i)) ?? .other,
                sizeComputed: !isDir  // 文件已知；目录待补
            ))
        }
        return out
    }

    /// 启动可取消的后台全量扫描。调用立即返回，结果保留全局 inode 去重语义。
    static func startDirScan(_ path: String, reuseCache: Bool = false) -> DiskScanJob {
        DiskScanJob(path: path, reuseCache: reuseCache)
    }

    /// 把一个 DirListing 读成 [DirEntryInfo]（ratio 以最大项为基准）。
    private static func readListing(_ listing: DirListingRef, computed: Bool) -> [DirEntryInfo] {
        let n = listing.entry_count()
        var maxBytes: UInt64 = 0
        for i in 0..<n { maxBytes = max(maxBytes, listing.entry_bytes(i)) }
        var out: [DirEntryInfo] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            let bytes = listing.entry_bytes(i)
            out.append(DirEntryInfo(
                id: listing.entry_path(i).toString(),
                name: listing.entry_name(i).toString(),
                path: listing.entry_path(i).toString(),
                isDir: listing.entry_is_dir(i),
                bytes: bytes,
                fileCount: listing.entry_file_count(i),
                modifiedSecs: listing.entry_modified(i),
                category: EntryCategory(rawValue: listing.entry_category(i)) ?? .other,
                sizeComputed: computed,
                ratio: maxBytes == 0 ? 0 : Double(bytes) / Double(maxBytes)
            ))
        }
        return out
    }

    /// 某目录的直接子目录名（廉价，只 read_dir 一层）。供父子选择联动。
    static func childDirNames(_ path: String) -> [String] {
        let c = disk_child_dirs(path)
        let n = c.child_count()
        var out: [String] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n { out.append(c.child_name(i).toString()) }
        return out
    }

    /// 读取某路径的基础信息（按需 stat，实时最新）：名称/扩展名/大小/创建/修改时间。
    static func fileInfo(_ path: String) -> FileDetail {
        let f = disk_file_info(path)
        return FileDetail(
            exists: f.info_exists(),
            name: f.info_name().toString(),
            ext: f.info_extension().toString(),
            isDir: f.info_is_dir(),
            sizeBytes: f.info_size_bytes(),
            createdSecs: f.info_created_secs(),
            modifiedSecs: f.info_modified_secs()
        )
    }

    /// 评估某路径的删除风险（分级 + 解释 + 是否受保护/需确认）。只读解析父目录。
    static func assessDelete(_ path: String) -> DiskDeleteAssessment {
        let a = disk_assess(path)
        return DiskDeleteAssessment(
            risk: a.risk(),
            protected: a.protected(),
            requiresConfirm: a.requires_confirm(),
            explanation: a.explanation().toString()
        )
    }

    /// 删除任意路径（Rust 侧先评估：受保护/未确认会被拒绝）。
    @discardableResult
    static func deletionExplanation(_ paths: [String]) -> String {
        let batch = new_delete_batch()
        for path in paths { batch.add_path(path) }
        return batch.explanation().toString()
    }

    static func deletePaths(_ paths: [String], mode: DeleteMode, confirm: Bool) -> DeleteBatchResult {
        let batch = new_delete_batch()
        for path in paths { batch.add_path(path) }
        let report = batch.run(mode.rawValue, confirm)
        var removed = Set<String>()
        for i in 0..<report.removed_count() { removed.insert(report.removed_path(i).toString()) }
        return DeleteBatchResult(message: report.message().toString(), removed: removed)
    }

    static func deletePath(_ path: String, mode: DeleteMode, confirm: Bool) -> DiskDeleteResult {
        let code = disk_delete(path, mode.rawValue, confirm)
        return DiskDeleteResult(rawValue: code) ?? .ioError
    }

    /// 扫描 path 下最大的 topN 个文件（>= minSize），按体积降序。有界、低内存。
    static func largeFiles(_ path: String, topN: UInt32 = 100, minSize: UInt64 = 100 * 1024 * 1024) -> [LargeFileItem] {
        let r = disk_large_files(path, topN, minSize)
        return readLargeFiles(r)
    }

    /// 只读进程内缓存的大文件榜（方案 B：浏览该目录时已顺手算出）。
    /// 命中返回列表；未命中返回 nil，由 UI 决定是否触发一次全量扫描。
    static func largeFilesCached(_ path: String) -> [LargeFileItem]? {
        let r = disk_large_files_cached(path)
        guard r.found() else { return nil }
        return readLargeFiles(r)
    }

    private static func readLargeFiles(_ r: LargeFilesResultRef) -> [LargeFileItem] {
        let n = r.count()
        var out: [LargeFileItem] = []
        out.reserveCapacity(Int(n))
        for i in 0..<n {
            out.append(LargeFileItem(path: r.path(i).toString(), bytes: r.bytes(i)))
        }
        return out
    }

    /// 扫描 path 下内容完全一致的重复文件组（>= minSize），按可回收体积降序。
    static func duplicates(_ path: String, minSize: UInt64 = 1024 * 1024) -> [DuplicateGroup] {
        let r = disk_duplicates(path, minSize)
        let groups = r.group_count()
        var out: [DuplicateGroup] = []
        out.reserveCapacity(Int(groups))
        for g in 0..<groups {
            let pc = r.group_path_count(g)
            var paths: [String] = []
            paths.reserveCapacity(Int(pc))
            for i in 0..<pc { paths.append(r.group_path(g, i).toString()) }
            out.append(DuplicateGroup(
                fileSize: r.group_size(g),
                reclaimable: r.group_reclaimable(g),
                paths: paths
            ))
        }
        return out
    }
}

// MARK: - 格式化

func humanBytes(_ bytes: UInt64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"]
    var v = Double(bytes)
    var i = 0
    while v >= 1024 && i < units.count - 1 { v /= 1024; i += 1 }
    return String(format: v < 10 && i > 0 ? "%.1f %@" : "%.0f %@", v, units[i])
}
