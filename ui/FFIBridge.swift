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

// MARK: - Bridge 门面

enum TraceCore {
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

    /// 清理预览：返回本机存在的可清理来源（已按体积降序）。
    static func cleanPreview() -> [CleanSource] {
        let p = clean_preview()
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
    static func cleanExecute(_ sourceID: String, confirm: Bool) -> CleanResult {
        let code = clean_execute(sourceID, confirm)
        return CleanResult(rawValue: code) ?? .ioError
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
}

// MARK: - 格式化

func humanBytes(_ bytes: UInt64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"]
    var v = Double(bytes)
    var i = 0
    while v >= 1024 && i < units.count - 1 { v /= 1024; i += 1 }
    return String(format: v < 10 && i > 0 ? "%.1f %@" : "%.0f %@", v, units[i])
}
