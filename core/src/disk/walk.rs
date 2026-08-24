//! 可复用的并行文件系统遍历（walker）。
//!
//! 把"并行 read_dir + stat + 流式产出文件"抽出来，供 scanner / large_files /
//! duplicates 等复用，避免各写一遍遍历，也统一低内存与并行策略。
//!
//! 低内存硬指标：
//! - worker 逐目录 `read_dir`，每个文件即时经**有界**通道发给消费者（背压）；
//! - 消费者是单线程回调，天然可做全局 `(dev,ino)` 去重而无需锁。
//!
//! 并行：N worker 共享目录队列，`pending` 原子计数 + `Condvar` 检测终止。

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use super::model::ScanConfig;

/// 遍历过程中产出的一个事件。刻意小：只有路径 + 关键元信息。
pub(crate) enum WalkEvent {
    /// 一个文件：路径、实际磁盘占用（blocks*512）、设备号、inode、硬链接数。
    ///
    /// `nlink` 让消费者只对**可能被硬链接**（nlink > 1）的 inode 做去重记忆，
    /// 从而使去重集大小与"硬链接文件数"相关、与全盘文件总数解耦（低内存硬指标）。
    File {
        path: PathBuf,
        size: u64,
        dev: u64,
        ino: u64,
        nlink: u64,
    },
    /// 进入了一个目录（用于计数）。
    Dir,
    /// 遍历某路径出错（权限等），跳过但计数。
    Error,
}

/// 共享目录任务队列 + 未完成计数，用于并行遍历的任务分发与终止检测。
struct Queue {
    inner: Mutex<QueueInner>,
    cv: Condvar,
    /// 尚未处理完的目录数（已入队未完成）。降到 0 表示遍历结束。
    pending: AtomicUsize,
}

struct QueueInner {
    stack: Vec<PathBuf>,
    /// 所有 worker 都应停止（遍历完成）。
    done: bool,
}

impl Queue {
    fn new(root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(QueueInner {
                stack: vec![root],
                done: false,
            }),
            cv: Condvar::new(),
            pending: AtomicUsize::new(1), // root 已入队
        })
    }

    fn push(&self, dir: PathBuf) {
        let mut g = self.inner.lock().unwrap();
        if g.done {
            return;
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        g.stack.push(dir);
        self.cv.notify_one();
    }

    fn pop(&self) -> Option<PathBuf> {
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(dir) = g.stack.pop() {
                return Some(dir);
            }
            if g.done {
                return None;
            }
            g = self.cv.wait(g).unwrap();
        }
    }

    /// 一个目录处理完毕。若 pending 归零，标记 done 并唤醒所有 worker 退出。
    fn finish_one(&self) {
        if self.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
            let mut g = self.inner.lock().unwrap();
            g.done = true;
            self.cv.notify_all();
        }
    }

    /// 取消遍历：丢弃尚未开始的目录任务并唤醒所有等待中的 worker。
    ///
    /// `pending` 无需归零：取消后 `done=true` 已决定终止；正在处理的 worker
    /// 仍会各自 `finish_one`，但不会再依赖 pending 触发退出。
    fn cancel(&self) {
        let mut g = self.inner.lock().unwrap();
        g.stack.clear();
        g.done = true;
        self.cv.notify_all();
    }
}

/// 并行遍历 `config.root`，把每个事件交给单线程 `consume` 回调处理。
///
/// `consume` 在调用线程（通常是主线程）串行执行，因此其内部状态（去重集合、
/// 聚合器、top-N 堆等）无需加锁。遍历本身在 N 个后台 worker 上并行。
pub(crate) fn walk_parallel<F: FnMut(WalkEvent)>(config: &ScanConfig, mut consume: F) {
    let cancel = Arc::new(AtomicBool::new(false));
    walk_parallel_inner(config, cancel, &mut consume);
}

/// 可取消的并行遍历。外部把 `cancel` 置为 true 后，worker 会停止读取新条目、
/// 清空待处理目录队列并退出；函数仍会排空已在通道中的少量事件后返回。
///
/// 返回 true 表示遍历因取消而提前结束。
pub(crate) fn walk_parallel_cancellable<F: FnMut(WalkEvent)>(
    config: &ScanConfig,
    cancel: Arc<AtomicBool>,
    mut consume: F,
) -> bool {
    walk_parallel_inner(config, Arc::clone(&cancel), &mut consume);
    cancel.load(Ordering::Acquire)
}

fn walk_parallel_inner<F: FnMut(WalkEvent)>(
    config: &ScanConfig,
    cancel: Arc<AtomicBool>,
    consume: &mut F,
) {
    let (tx, rx): (SyncSender<WalkEvent>, Receiver<WalkEvent>) =
        sync_channel(config.channel_capacity);

    let root_dev = fs::symlink_metadata(&config.root).ok().map(|m| m.dev());
    let queue = Queue::new(config.root.clone());
    let threads = config.threads.max(1);
    let cross_mounts = config.cross_mounts;

    let mut workers = Vec::with_capacity(threads);
    for _ in 0..threads {
        let queue = Arc::clone(&queue);
        let tx = tx.clone();
        let cancel = Arc::clone(&cancel);
        workers.push(thread::spawn(move || {
            while let Some(dir) = queue.pop() {
                if cancel.load(Ordering::Acquire) {
                    queue.cancel();
                    queue.finish_one();
                    break;
                }
                process_dir(&queue, &dir, root_dev, cross_mounts, &tx, &cancel);
                queue.finish_one();
                if cancel.load(Ordering::Acquire) {
                    queue.cancel();
                    break;
                }
            }
        }));
    }
    // 主线程不再持有 tx，否则通道永不关闭。
    drop(tx);

    for event in rx.iter() {
        consume(event);
    }

    for w in workers {
        w.join().ok();
    }
}

/// 处理一个目录：读取其直接条目，文件即时发送，子目录压回共享队列。
fn process_dir(
    queue: &Arc<Queue>,
    dir: &PathBuf,
    root_dev: Option<u64>,
    cross_mounts: bool,
    tx: &SyncSender<WalkEvent>,
    cancel: &AtomicBool,
) {
    if cancel.load(Ordering::Acquire) {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => {
            let _ = tx.send(WalkEvent::Error);
            return;
        }
    };
    let _ = tx.send(WalkEvent::Dir);

    for dent in rd {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let dent = match dent {
            Ok(d) => d,
            Err(_) => {
                let _ = tx.send(WalkEvent::Error);
                continue;
            }
        };
        let path = dent.path();
        // 用 symlink_metadata：不跟随符号链接，避免重复计数与环。
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                let _ = tx.send(WalkEvent::Error);
                continue;
            }
        };
        let ft = meta.file_type();

        if ft.is_dir() {
            // 挂载点边界：不跨卷时，跳过 dev 与 root 不同的子目录。
            if !cross_mounts {
                if let Some(rdev) = root_dev {
                    if meta.dev() != rdev {
                        continue;
                    }
                }
            }
            queue.push(path);
        } else if ft.is_file() {
            // 体积用实际磁盘占用 blocks*512（见 stat(2)），比逻辑 len 更贴近真实。
            let _ = tx.send(WalkEvent::File {
                path,
                size: meta.blocks() * 512,
                dev: meta.dev(),
                ino: meta.ino(),
                nlink: meta.nlink(),
            });
        }
        // 符号链接本身不计体积（忽略）。
    }
}
