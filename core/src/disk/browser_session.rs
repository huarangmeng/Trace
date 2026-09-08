//! One bounded live scan shared by browser navigation. Directory state stays in
//! SQLite; only the currently viewed listing and hardlink identities live in RAM.
use super::{
    directory_cache::{self, Stage},
    explorer::{list_dir_shallow, DirEntry},
    model::ScanConfig,
    walk::{self, WalkEvent},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub struct Snapshot {
    pub path: PathBuf,
    pub entries: Vec<DirEntry>,
    // 0 pending, 1 accumulating, 2 complete, 3 limited (errors/hardlinks).
    pub states: Vec<u32>,
    pub done: bool,
    pub verified: bool,
    pub scan_ms: u64,
    pub index_ms: u64,
    pub message: String,
}
pub struct Session {
    root: PathBuf,
    request: Mutex<PathBuf>,
    snapshot: Mutex<Snapshot>,
    cancel: AtomicBool,
    finished: AtomicBool,
    exited: AtomicBool,
}
fn registry() -> &'static Mutex<Option<Arc<Session>>> {
    static REGISTRY: OnceLock<Mutex<Option<Arc<Session>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(None))
}
pub struct BrowserJob {
    session: Arc<Session>,
    path: PathBuf,
}
impl BrowserJob {
    pub fn snapshot(&self) -> Snapshot {
        let snapshot = self.session.snapshot.lock().unwrap();
        if snapshot.path == self.path {
            snapshot.clone()
        } else {
            Snapshot::default()
        }
    }
    pub fn cancel(&self) {
        self.session.cancel.store(true, Ordering::Release);
    }
}

pub fn cancel_related(path: &Path) {
    let active = registry()
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| path.starts_with(&s.root) || s.root.starts_with(path))
        .cloned();
    if let Some(session) = active {
        session.cancel.store(true, Ordering::Release);
        // Deletion waits for index writers to stop, so they cannot republish data
        // after the deletion invalidates it. This runs on the cleaner worker.
        while !session.exited.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

pub fn start(path: &Path, reuse: bool) -> BrowserJob {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let mut slot = registry().lock().unwrap();
    if reuse {
        if let Some(session) = slot
            .as_ref()
            .filter(|s| !s.cancel.load(Ordering::Acquire) && path.starts_with(&s.root))
        {
            let mut requested = session.request.lock().unwrap();
            if !session.finished.load(Ordering::Acquire) {
                *requested = path.clone();
                return BrowserJob {
                    session: Arc::clone(session),
                    path,
                };
            }
        }
    }
    let old = slot.take();
    if let Some(old) = &old {
        old.cancel.store(true, Ordering::Release);
    }
    let session = Arc::new(Session {
        root: path.clone(),
        request: Mutex::new(path.clone()),
        snapshot: Mutex::new(Snapshot::default()),
        cancel: AtomicBool::new(false),
        finished: AtomicBool::new(false),
        exited: AtomicBool::new(false),
    });
    *slot = Some(Arc::clone(&session));
    let worker = Arc::clone(&session);
    std::thread::spawn(move || {
        // Different roots / explicit refresh replace the scan without overlapping I/O.
        if let Some(old) = old {
            while !old.exited.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        run(&worker, reuse, true);
        worker.exited.store(true, Ordering::Release);
    });
    BrowserJob { session, path }
}

fn publish(
    session: &Session,
    stage: &mut Stage,
    page: &mut Snapshot,
    owners: &HashMap<(u64,u64),PathBuf>,
    scan_ms: u64,
    index_ms: u64,
    done: bool,
) {
    let requested = session.request.lock().unwrap().clone();
    if page.path != requested {
        *page = Snapshot {
            path: requested.clone(),
            entries: list_dir_shallow(&requested),
            ..Default::default()
        };
    }
    page.states.clear();
    for entry in &mut page.entries {
        if !entry.is_dir {
            use std::os::unix::fs::MetadataExt;
            let state = match std::fs::symlink_metadata(&entry.path) {
                Ok(meta) if meta.nlink() > 1 => {
                    let owner = owners.get(&(meta.dev(),meta.ino()));
                    let counted = owner == Some(&entry.path);
                    entry.size_bytes = if counted { meta.blocks()*512 } else { 0 };
                    entry.file_count = u64::from(counted);
                    if owner.is_some() { 2 } else { 0 }
                }
                Ok(_) => 2,
                Err(_) => 3,
            };
            page.states.push(state);
            continue;
        }
        match stage.current(&entry.path) {
            Ok((size, files, complete, limited)) => {
                entry.size_bytes = size;
                entry.file_count = files;
                page.states.push(if limited {
                    3
                } else if complete {
                    2
                } else if size > 0 || files > 0 {
                    1
                } else {
                    0
                });
            }
            Err(_) => page.states.push(3),
        }
    }
    let (page_complete, page_limited) = stage
        .current(&requested)
        .map(|(_, _, complete, limited)| (complete, limited))
        .unwrap_or((false,true));
    page.scan_ms = scan_ms;
    page.index_ms = index_ms;
    page.done = done || (page_complete && !stage.failed());
    page.verified = page_complete && !page_limited && !stage.failed() && page.states.iter().all(|s| *s==2);
    page.message = if page_complete && !done {
        "当前目录已完成，父目录继续扫描".into()
    } else if stage.failed() {
        "目录索引写入失败，结果不完整，请刷新重试".into()
    } else if done {
        format!(
            "扫描 {:.2}s · 索引 {:.2}s",
            scan_ms as f64 / 1000.,
            index_ms as f64 / 1000.
        )
    } else {
        "共享扫描中".into()
    };
    let limited = page.states.iter().filter(|s| **s == 3).count();
    if page_limited && limited == 0 { page.message.push_str(" · 部分路径未能完整统计"); }
    if limited > 0 {
        page.message.push_str(&format!(" · {limited} 项统计受限"));
    }
    *session.snapshot.lock().unwrap() = page.clone();
}
fn run(session: &Session, reuse: bool, persist: bool) {
    if reuse {
        if let Some(root_entries) = directory_cache::listing(&session.root) {
            let requested = session.request.lock().unwrap();
            let entries = if *requested == session.root {
                Some(root_entries)
            } else {
                directory_cache::listing(&requested)
            };
            if let Some(entries) = entries {
                *session.snapshot.lock().unwrap() = Snapshot {
                    path: requested.clone(),
                    states: vec![2; entries.len()],
                    entries,
                    done: true,
                    verified: true,
                    message: "目录缓存命中".into(),
                    ..Default::default()
                };
                session.finished.store(true, Ordering::Release);
                return;
            }
        }
    }
    let started = Instant::now();
    let mut stage = match Stage::live(&session.root) {
        Ok(stage) => stage,
        Err(e) => {
            let requested = session.request.lock().unwrap();
            session.finished.store(true, Ordering::Release);
            *session.snapshot.lock().unwrap() = Snapshot {
                path: requested.clone(),
                done: true,
                message: format!("无法创建扫描索引：{e}"),
                ..Default::default()
            };
            return;
        }
    };
    let mut page = Snapshot::default();
    let mut last = Instant::now();
    let mut seen = HashMap::new();
    let cached = if reuse {
        stage.reuse_children()
    } else {
        Default::default()
    };
    let full_walk = cached.is_empty();
    let mut top = super::large_files::TopNCollector::new(
        super::large_files::DEFAULT_TOP_N,
        super::large_files::DEFAULT_MIN_SIZE,
    );
    let cancel = Arc::new(AtomicBool::new(false));
    let cfg = ScanConfig::new(&session.root);
    walk::walk_parallel_cancellable_reusing(&cfg, Arc::clone(&cancel), cached, |event| {
        if session.cancel.load(Ordering::Acquire) {
            cancel.store(true, Ordering::Release);
            return;
        }
        let duplicate = if let WalkEvent::File{path,dev,ino,nlink,..}=&event {
            if *ino != 0 && *nlink > 1 {
                use std::collections::hash_map::Entry;
                match seen.entry((*dev,*ino)) {
                    Entry::Vacant(e) => { e.insert(path.clone()); false }
                    Entry::Occupied(_) => true,
                }
            } else {false}
        } else {false};
        if !duplicate {
            if let WalkEvent::File { path, size, .. } = &event {
                if top.accepts(*size) {
                    top.offer(path.clone(), *size);
                }
            }
            // Cached directory totals have already been imported with their descendants.
            if !matches!(&event, WalkEvent::CachedDir { .. }) {
                stage.observe(&event);
            }
        } else if let WalkEvent::File { path, .. } = &event {
            stage.observe(&WalkEvent::Error {
                path: path.parent().unwrap_or(path).into(),
            });
        }
        if page.path.as_os_str().is_empty() || last.elapsed() >= Duration::from_millis(500) {
            publish(
                session,
                &mut stage,
                &mut page,
                &seen,
                started.elapsed().as_millis() as u64,
                0,
                false,
            );
            last = Instant::now();
        }
    });
    if session.cancel.load(Ordering::Acquire) {
        return;
    }
    let scan_ms = started.elapsed().as_millis() as u64;
    // Publish final per-directory states before index aggregation/persistence.
    publish(session, &mut stage, &mut page, &seen, scan_ms, 0, false);
    let indexing = Instant::now();
    stage.complete(&session.cancel);
    let index_ms = indexing.elapsed().as_millis() as u64;
    if session.cancel.load(Ordering::Acquire) {
        return;
    }
    // Lock with subscription changes: a subscriber either joins before this
    // final snapshot, or starts a fresh/cache-backed job after completion.
    {
        let _requested = session.request.lock().unwrap();
        session.finished.store(true, Ordering::Release);
    }
    publish(session, &mut stage, &mut page, &seen, scan_ms, index_ms, true);
    if full_walk {
        super::put_large_files(&session.root, top.snapshot());
    }
    if persist && page.verified {
        let _ = crate::snapshot::store_browser_listing(&page.path, &page.entries);
    }
    // Finished live state is released. Future requests use event-validated cache;
    // a completed but subsequently changed subtree must never reuse this snapshot.
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "trace-live-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("a/nested")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::canonicalize(root).unwrap()
    }
    fn session(root: &Path) -> Arc<Session> {
        Arc::new(Session {
            root: root.into(),
            request: Mutex::new(root.into()),
            snapshot: Mutex::new(Snapshot::default()),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            exited: AtomicBool::new(false),
        })
    }
    #[test]
    fn live_completed_totals_match_independent_scan() {
        let root = fixture();
        for i in 0..120 {
            std::fs::write(root.join(format!("a/nested/f{i}")), [1; 4096]).unwrap();
        }
        std::fs::write(root.join("b/f"), [2; 8192]).unwrap();
        let s = session(&root);
        *s.request.lock().unwrap() = root.join("a");
        run(&s, false, false);
        let snapshot = s.snapshot.lock().unwrap().clone();
        assert!(snapshot.done);
        assert!(snapshot.verified);
        assert_eq!(snapshot.path, root.join("a"));
        assert!(snapshot.states.iter().all(|s| *s == 2));
        assert_eq!(snapshot.entries, super::super::list_dir(&root.join("a")));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unreadable_or_missing_root_is_not_cached_as_empty_success() {
        let root=fixture();
        std::fs::remove_dir_all(&root).unwrap();
        let s=session(&root);
        run(&s,false,false);
        let snapshot=s.snapshot.lock().unwrap();
        assert!(snapshot.done);
        assert!(!snapshot.verified);
        assert!(snapshot.message.contains("未能完整统计"));
    }
    #[test]
    fn direct_file_and_nested_hardlink_are_counted_once() {
        let root=fixture();
        std::fs::write(root.join("direct"),[1;4096]).unwrap();
        std::fs::hard_link(root.join("direct"),root.join("a/link")).unwrap();
        let s=session(&root);
        run(&s,false,false);
        let snapshot=s.snapshot.lock().unwrap();
        assert!(snapshot.done);
        assert_eq!(snapshot.entries.iter().map(|e| e.size_bytes).sum::<u64>(),4096);
        assert_eq!(snapshot.entries.iter().map(|e| e.file_count).sum::<u64>(),1);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn navigation_subscribes_without_cancelling_parent() {
        let root = fixture();
        let s = session(&root);
        *registry().lock().unwrap() = Some(Arc::clone(&s));
        let child = start(&root.join("a"), true);
        assert!(Arc::ptr_eq(&child.session, &s));
        assert!(!s.cancel.load(Ordering::Acquire));
        drop(child);
        assert!(!s.cancel.load(Ordering::Acquire));
        let parent = start(&root, true);
        assert!(Arc::ptr_eq(&parent.session, &s));
        assert_eq!(*s.request.lock().unwrap(), root);
        *registry().lock().unwrap() = None;
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore]
    fn live_scan_benchmark() {
        let root = fixture();
        for d in 0..80 {
            let dir = root.join(format!("branch{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..500 {
                std::fs::write(dir.join(format!("f{f}")), [1; 4096]).unwrap();
            }
        }
        let before = Instant::now();
        let expected = super::super::list_dir(&root);
        let baseline = before.elapsed();
        let s = session(&root);
        let before = Instant::now();
        run(&s, false, false);
        let elapsed = before.elapsed();
        let snapshot = s.snapshot.lock().unwrap().clone();
        assert_eq!(
            snapshot.entries.iter().map(|e| e.size_bytes).sum::<u64>(),
            expected.iter().map(|e| e.size_bytes).sum::<u64>()
        );
        println!("40000 files: raw traversal={baseline:?}, shared scan+live index={elapsed:?}, scan_ms={}, final_index_ms={}",snapshot.scan_ms,snapshot.index_ms);
        std::fs::remove_dir_all(root).unwrap();
    }
}
