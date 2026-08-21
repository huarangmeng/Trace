import Foundation

// FSEvents 突发监听器：只做一件事——发现"关注目录子树短时间大幅变化"就发出一个
// 去抖后的信号。它不决策是否采集（那在 Rust snapshot::decide），也不自己扫描；
// 把 C 层 FSEvents 的复杂度封在这里，让 SnapshotScheduler 只接一个干净的回调。
//
// 三重护栏防止"边构建边猛扫"拖慢机器：
//   ① FSEvents latency（OS 侧合并连发事件）；
//   ② 本类去抖（最后一次事件后再等一小段，合并成一次信号）；
//   ③ Rust 侧突发最小间隔 10min 节流（真正的闸门，见 snapshot::decide）。
final class BurstWatcher {
    /// FSEvents 合并延迟（秒）：OS 侧把这段时间内的事件攒成一批回调。
    private static let fsLatency: CFTimeInterval = 3.0
    /// 去抖窗口（秒）：最后一批事件后再等这么久才发信号，进一步合并突发。
    private static let debounceInterval: TimeInterval = 5.0

    private let queue = DispatchQueue(label: "com.trace.snapshot.fsevents", qos: .utility)
    private var stream: FSEventStreamRef?
    private var pending: DispatchWorkItem?
    private var onBurst: (@Sendable () -> Void)?

    /// 开始监听给定目录（含子树）。`paths` 为空则不建流。`onBurst` 在去抖后于内部
    /// 队列回调，调用方只需在其中敲一下 tick(.burst)。重复调用会先停旧流。
    func start(paths: [String], onBurst: @escaping @Sendable () -> Void) {
        stop()
        guard !paths.isEmpty else { return }
        self.onBurst = onBurst

        // C 回调是非捕获函数指针：通过 context.info 传 self，再在回调里取回。
        var context = FSEventStreamContext(
            version: 0,
            info: Unmanaged.passUnretained(self).toOpaque(),
            retain: nil,
            release: nil,
            copyDescription: nil
        )
        let callback: FSEventStreamCallback = { _, info, _, _, _, _ in
            guard let info = info else { return }
            // 不读事件路径：一次 burst 就重新基线全部关注目录（受 Rust 10min 节流）。
            Unmanaged<BurstWatcher>.fromOpaque(info).takeUnretainedValue().signal()
        }

        guard let stream = FSEventStreamCreate(
            kCFAllocatorDefault,
            callback,
            &context,
            paths as CFArray,
            FSEventStreamEventId(kFSEventStreamEventIdSinceNow),
            Self.fsLatency,
            // NoDefer：首批事件尽快回调（配合我们自己的去抖），其余按 latency 合并。
            FSEventStreamCreateFlags(kFSEventStreamCreateFlagNoDefer)
        ) else {
            return
        }
        self.stream = stream

        // 现代 API：挂到后台 dispatch 队列，无需管理 CFRunLoop 生命周期。
        FSEventStreamSetDispatchQueue(stream, queue)
        FSEventStreamStart(stream)
    }

    /// 停止并释放事件流（幂等）。App 退出或重建流前调用。
    func stop() {
        pending?.cancel()
        pending = nil
        if let stream = stream {
            FSEventStreamStop(stream)
            FSEventStreamInvalidate(stream)
            FSEventStreamRelease(stream)
            self.stream = nil
        }
        onBurst = nil
    }

    // 收到一批 FSEvents：去抖——取消上一个待发信号，重排一个新的。只有在"安静
    // 了 debounceInterval"之后才真正发信号，把一连串事件合并成一次。
    private func signal() {
        pending?.cancel()
        let work = DispatchWorkItem { [weak self] in
            self?.onBurst?()
        }
        pending = work
        queue.asyncAfter(deadline: .now() + Self.debounceInterval, execute: work)
    }
}
