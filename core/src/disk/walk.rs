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

use super::metadata::Reader;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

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
    Dir {
        path: PathBuf,
    },
    Scheduled {
        path: PathBuf,
    },
    Finished {
        path: PathBuf,
    },
    /// Timer tick, including during slow/empty/error-only directories.
    Tick,
    CachedDir {
        path: PathBuf,
        size: u64,
        files: u64,
        taken: i64,
    },
    /// 遍历某路径出错（权限等），跳过但计数。
    Error {
        path: PathBuf,
    },
}

/// 共享目录任务队列 + 未完成计数，用于并行遍历的任务分发与终止检测。
struct Queue {
    inner: Mutex<QueueInner>,
    cv: Condvar,
    /// 尚未处理完的目录数（已入队未完成）。降到 0 表示遍历结束。
    pending: AtomicUsize,
}

struct QueueInner {
    stack: std::collections::VecDeque<PathBuf>,
    /// 所有 worker 都应停止（遍历完成）。
    done: bool,
}

impl Queue {
    fn new(root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(QueueInner {
                stack: std::collections::VecDeque::from([root]),
                done: false,
            }),
            cv: Condvar::new(),
            pending: AtomicUsize::new(1), // root 已入队
        })
    }

    fn push(&self, dir: PathBuf) -> Result<(), PathBuf> {
        let mut g = self.inner.lock().unwrap();
        if g.done {
            return Ok(());
        }
        if g.stack.len() >= 256 {
            return Err(dir);
        }
        self.pending.fetch_add(1, Ordering::SeqCst);
        g.stack.push_back(dir);
        self.cv.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<PathBuf> {
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some(dir) = g.stack.pop_front() {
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
    walk_parallel_inner(config, cancel, Arc::new(Default::default()), &mut consume);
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
    walk_parallel_inner(
        config,
        Arc::clone(&cancel),
        Arc::new(Default::default()),
        &mut consume,
    );
    cancel.load(Ordering::Acquire)
}

pub(crate) fn walk_parallel_cancellable_reusing<F: FnMut(WalkEvent)>(
    config: &ScanConfig,
    cancel: Arc<AtomicBool>,
    cached: std::collections::HashMap<PathBuf, (u64, u64, i64)>,
    mut consume: F,
) -> bool {
    walk_parallel_inner(config, Arc::clone(&cancel), Arc::new(cached), &mut consume);
    cancel.load(Ordering::Acquire)
}

fn walk_parallel_inner<F: FnMut(WalkEvent)>(
    config: &ScanConfig,
    cancel: Arc<AtomicBool>,
    cached: Arc<std::collections::HashMap<PathBuf, (u64, u64, i64)>>,
    consume: &mut F,
) {
    const BATCH: usize = 64;
    let (tx, rx) = sync_channel::<Vec<WalkEvent>>((config.channel_capacity / BATCH).max(1));

    consume(WalkEvent::Scheduled {
        path: config.root.clone(),
    });
    let root_dev = fs::symlink_metadata(&config.root).ok().map(|m| m.dev());
    let queue = Queue::new(config.root.clone());
    let threads = config.threads.max(1);
    let cross_mounts = config.cross_mounts;
    let use_bulk = config.bulk_metadata;

    let mut workers = Vec::with_capacity(threads);
    for _ in 0..threads {
        let cached = Arc::clone(&cached);
        let queue = Arc::clone(&queue);
        let tx = tx.clone();
        let cancel = Arc::clone(&cancel);
        workers.push(thread::spawn(move || {
            let mut sender = BatchSender::new(tx);
            while let Some(dir) = queue.pop() {
                if cancel.load(Ordering::Acquire) {
                    queue.cancel();
                    queue.finish_one();
                    break;
                }
                process_dir(
                    &queue,
                    &dir,
                    root_dev,
                    cross_mounts,
                    &mut sender,
                    &cancel,
                    use_bulk,
                    &cached,
                );
                sender.flush();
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

    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(batch) => {
                for event in batch {
                    if cancel.load(Ordering::Acquire) {
                        queue.cancel();
                        break;
                    }
                    consume(event);
                }
            }
            Err(RecvTimeoutError::Timeout) => consume(WalkEvent::Tick),
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    for w in workers {
        w.join().ok();
    }
}

/// Fixed-size event batches; both the channel and each producer are bounded.
struct BatchSender {
    tx: SyncSender<Vec<WalkEvent>>,
    batch: Vec<WalkEvent>,
    last: Instant,
}
impl BatchSender {
    fn new(tx: SyncSender<Vec<WalkEvent>>) -> Self {
        Self {
            tx,
            batch: Vec::with_capacity(64),
            last: Instant::now(),
        }
    }
    fn send(&mut self, event: WalkEvent) {
        self.batch.push(event);
        if self.batch.len() >= 64 || self.last.elapsed() >= Duration::from_millis(50) {
            self.flush();
        }
    }
    fn flush(&mut self) {
        if !self.batch.is_empty() {
            let batch = std::mem::replace(&mut self.batch, Vec::with_capacity(64));
            let _ = self.tx.send(batch);
        }
        self.last = Instant::now();
    }
}

/// A full queue never blocks producers: overflow is walked depth-first locally.
/// Suspended overflow frames use standard read_dir (no 64 KiB buffer per depth).
fn process_dir(
    queue: &Arc<Queue>,
    dir: &PathBuf,
    root_dev: Option<u64>,
    cross_mounts: bool,
    tx: &mut BatchSender,
    cancel: &AtomicBool,
    use_bulk: bool,
    cached: &std::collections::HashMap<PathBuf, (u64, u64, i64)>,
) {
    let reader = match Reader::open(dir, use_bulk) {
        Ok(r) => r,
        Err(_) => {
            tx.send(WalkEvent::Error { path: dir.clone() });
            tx.send(WalkEvent::Finished { path: dir.clone() });
            return;
        }
    };
    tx.send(WalkEvent::Dir { path: dir.clone() });
    let mut frames = vec![(dir.clone(), reader)];
    while let Some((current, reader)) = frames.last_mut() {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let entry = match reader.next() {
            None => {
                tx.send(WalkEvent::Finished {
                    path: current.clone(),
                });
                frames.pop();
                continue;
            }
            Some(Err(_)) => {
                tx.send(WalkEvent::Error {
                    path: current.clone(),
                });
                continue;
            }
            Some(Ok(e)) => e,
        };
        if entry.is_dir {
            if !cross_mounts && root_dev.is_some_and(|dev| dev != entry.dev) {
                continue;
            }
            if let Some(&(size, files, taken)) = cached.get(&entry.path) {
                tx.send(WalkEvent::CachedDir {
                    path: entry.path,
                    size,
                    files,
                    taken,
                });
                continue;
            }
            tx.send(WalkEvent::Scheduled {
                path: entry.path.clone(),
            });
            // The consumer must see registration before another worker can finish it.
            tx.flush();
            if let Err(path) = queue.push(entry.path) {
                match Reader::open(&path, false) {
                    Ok(r) => {
                        tx.send(WalkEvent::Dir { path: path.clone() });
                        frames.push((path, r));
                    }
                    Err(_) => {
                        tx.send(WalkEvent::Error { path: path.clone() });
                        tx.send(WalkEvent::Finished { path });
                    }
                }
            }
        } else if entry.is_file {
            tx.send(WalkEvent::File {
                path: entry.path,
                size: entry.size,
                dev: entry.dev,
                ino: entry.ino,
                nlink: entry.nlink,
            });
        }
    }
}
