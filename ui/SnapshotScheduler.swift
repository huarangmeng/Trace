import AppKit

extension Notification.Name {
    /// Rust 后台快照已完整写入 SQLite；UI 收到后只需重查缓存，不得再次触发扫描。
    static let traceSnapshotDidUpdate = Notification.Name("com.trace.snapshot.didUpdate")
}

// 定时采集调度器：只负责"什么时候敲一下 Rust"，是否真的采集由 Rust snapshot_tick
// 决策（距上次多久 + 内存压力 + 触发来源）。分层与 AGENTS.md §5 一致：UI/调度不含业务判断。
//
// macOS 友好：
// - 每小时基线用 NSBackgroundActivityScheduler（省电、可被系统合并、低优先级），
//   不用裸 Timer（后台会被节流且不省电）。
// - App 启动补采一次，填补上次退出/关机以来的空档。
// - 系统唤醒（睡眠后）补采一次：睡眠期间心跳被挂起，唤醒后追平。
// - FSEvents 突发补采：关注目录子树短时间大幅变化时补拍一张，抓整点采样会漏掉
//   的尖峰（如构建产生 60GB 又清掉）。触发在 BurstWatcher，是否采集仍由 Rust 决策。
//
// 采集本身是 I/O 重活，一律在后台线程执行，绝不阻塞 UI；Rust 侧 streaming 扫描，
// 内存受控（几十 MB 上限），内存压力紧急时 Rust 会自行跳过（见 snapshot::decide）。
final class SnapshotScheduler {
    /// 心跳周期（秒）。设成 30 分钟：即便系统合并/延迟，也能保证大约每小时被唤起。
    /// 真正的"是否到点（约 1 小时）"由 Rust 用 taken_at 精确判断，这里只是唤起频率。
    private static let heartbeatInterval: TimeInterval = 30 * 60

    private let activity = NSBackgroundActivityScheduler(
        identifier: "com.trace.snapshot.heartbeat"
    )
    private var wakeObserver: NSObjectProtocol?
    // FSEvents 突发监听：只发去抖后的信号，是否采集仍由 Rust 决策（10min 节流）。
    private let burstWatcher = BurstWatcher()

    /// 装配调度：心跳 + 唤醒监听 + FSEvents 突发监听，并立即做一次启动补采。
    /// App 启动时调用一次。
    func start() {
        // 1) 每小时基线心跳（省电、可被系统合并、最低优先级）。
        activity.interval = Self.heartbeatInterval
        activity.tolerance = Self.heartbeatInterval / 2  // 给系统合并空间，进一步省电
        activity.repeats = true
        activity.qualityOfService = .background            // 不与用户任务争资源
        activity.schedule { completion in
            // 该 block 已在后台队列执行。只调用 Rust 决策，不碰实例状态。
            let outcome = SnapshotScheduler.performTick(.heartbeat)
            SnapshotScheduler.publishIfRecorded(outcome)
            completion(.finished)
        }

        // 2) 系统唤醒补采：睡眠期间心跳被挂起，唤醒后追平一次。
        wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: nil
        ) { _ in
            SnapshotScheduler.performTickAsync(.wake)
        }

        // 3) FSEvents 突发监听：只订阅"要采集的那批目录"（与快照来源一致）。
        //    去抖后敲 tick(.burst)；是否真的采集由 Rust 依 10min 节流 + 内存压力决定。
        burstWatcher.start(paths: TraceCore.watchPaths()) {
            SnapshotScheduler.performTickAsync(.burst)
        }

        // 4) 启动补采：填补上次退出/关机以来的空档。
        Self.performTickAsync(.launch)
    }

    /// 手动采集（用户点"立即采集"）。同样走 Rust 决策（手动不受间隔/压力节流）。
    func triggerManual() {
        Self.performTickAsync(.manual)
    }

    /// 停止调度（一般随 App 退出自动结束，这里提供显式清理）。
    func stop() {
        activity.invalidate()
        burstWatcher.stop()
        if let obs = wakeObserver {
            NSWorkspace.shared.notificationCenter.removeObserver(obs)
            wakeObserver = nil
        }
    }

    // 在后台队列执行一次 tick（采集是 I/O 重活，绝不放主线程）。
    private static func performTickAsync(_ reason: TickReason) {
        DispatchQueue.global(qos: .background).async {
            let outcome = performTick(reason)
            publishIfRecorded(outcome)
        }
    }

    /// 仅在完整采集已落库后通知 UI；通知切回主线程，避免 SwiftUI 跨线程更新。
    private static func publishIfRecorded(_ outcome: TickOutcome) {
        guard outcome.didRecord else { return }
        DispatchQueue.main.async {
            NotificationCenter.default.post(name: .traceSnapshotDidUpdate, object: nil)
        }
    }

    // 同步执行一次 tick：只调用 Rust 决策 + 采集，返回 Sendable 标量结构。
    // 静态纯函数，不捕获任何 @MainActor 状态，满足 Swift 6 严格并发。
    @discardableResult
    private static func performTick(_ reason: TickReason) -> TickOutcome {
        TraceCore.snapshotTick(reason)
    }
}
