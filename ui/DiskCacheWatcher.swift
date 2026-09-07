import Foundation
import AppKit

/// Only forwards filesystem events. Cache validity and scan reuse are decided in Rust.
/// FileEvents preserves the changed path, so unrelated siblings stay reusable.
final class DiskCacheWatcher {
    private let queue = DispatchQueue(label: "com.trace.disk-cache.events", qos: .utility)
    private var stream: FSEventStreamRef?
    private var wakeObserver: NSObjectProtocol?

    func start() {
        stop()
        let callback: FSEventStreamCallback = { _, _, count, paths, flags, _ in
            let items = unsafeBitCast(paths, to: CFArray.self) as! [String]
            let lost = FSEventStreamEventFlags(kFSEventStreamEventFlagMustScanSubDirs
                | kFSEventStreamEventFlagUserDropped | kFSEventStreamEventFlagKernelDropped
                | kFSEventStreamEventFlagEventIdsWrapped | kFSEventStreamEventFlagRootChanged
                | kFSEventStreamEventFlagMount | kFSEventStreamEventFlagUnmount)
            for i in 0..<min(count, items.count) {
                // Any discontinuity invalidates the complete trust epoch.
                if flags[i] & lost != 0 { disk_cache_changed("/"); return }
                disk_cache_changed(items[i])
            }
        }
        guard let stream = FSEventStreamCreate(kCFAllocatorDefault, callback, nil,
            ["/"] as CFArray, FSEventStreamEventId(kFSEventStreamEventIdSinceNow), 0.1,
            FSEventStreamCreateFlags(kFSEventStreamCreateFlagUseCFTypes
                | kFSEventStreamCreateFlagFileEvents | kFSEventStreamCreateFlagNoDefer
                | kFSEventStreamCreateFlagWatchRoot)) else { return }
        self.stream = stream
        FSEventStreamSetDispatchQueue(stream, queue)
        disk_cache_watch_status(FSEventStreamStart(stream))
        wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification, object: nil, queue: nil
        ) { _ in disk_cache_changed("/") }
    }

    func stop() {
        if let observer = wakeObserver {
            NSWorkspace.shared.notificationCenter.removeObserver(observer)
            wakeObserver = nil
        }
        if let stream {
            FSEventStreamStop(stream)
            FSEventStreamInvalidate(stream)
            FSEventStreamRelease(stream)
            self.stream = nil
        }
        disk_cache_watch_status(false)
    }
}
