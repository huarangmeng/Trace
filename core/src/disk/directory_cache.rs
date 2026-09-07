//! Directory-only scan index. Bounded write combiner + disk-backed SQLite staging;
//! publish only after a complete scan. No per-file rows or in-memory directory tree.
use super::{walk::WalkEvent, DirEntry};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn bytes(p: &Path) -> &[u8] {
    p.as_os_str().as_bytes()
}
fn related(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
struct State {
    watching: bool,
    revision: u64,
    applied: u64,
    changes: VecDeque<(u64, PathBuf)>,
}
fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(State {
            watching: false,
            revision: 0,
            applied: 0,
            changes: VecDeque::new(),
        })
    })
}
fn session() -> i64 {
    static SESSION: OnceLock<i64> = OnceLock::new();
    *SESSION.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64
    })
}
fn db_path() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        Some(crate::snapshot::default_db_path()?.with_file_name("directory-cache.db"))
    })
    .clone()
}
fn open(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_millis(100))?;
    c.execute_batch("PRAGMA cache_size=-1024; PRAGMA mmap_size=0; PRAGMA journal_mode=WAL;
        PRAGMA max_page_count=65536;
        CREATE TABLE IF NOT EXISTS summaries(path BLOB PRIMARY KEY, parent BLOB, size INTEGER, files INTEGER,
            session INTEGER, taken INTEGER, valid INTEGER) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS summary_parents ON summaries(parent);")?;
    Ok(c)
}
/// Watch failure, restart, wake or dropped events always invalidate the trust epoch.
pub fn watch_status(healthy: bool) {
    let mut s = state().lock().unwrap();
    s.watching = healthy;
    invalidate_locked(&mut s, Path::new("/"));
}
pub fn changed(path: &Path) {
    // Our database writes must not invalidate a scan of / or the home directory.
    if db_path()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .is_some_and(|p| path.starts_with(p))
    {
        return;
    }
    let mut s = state().lock().unwrap();
    invalidate_locked(&mut s, path);
}
fn invalidate_locked(s: &mut State, path: &Path) {
    s.revision += 1;
    s.changes.push_back((s.revision, path.into()));
    while s.changes.len() > 512 {
        s.changes.pop_front();
    }
}
// Events only append to the bounded journal. Apply them in one transaction when
// a reader/publisher needs the index, rather than opening SQLite per FSEvent.
fn apply_changes(s: &mut State, c: &mut Connection) -> rusqlite::Result<()> {
    if s.applied == s.revision {
        return Ok(());
    }
    let tx = c.transaction()?;
    if s.changes.front().is_some_and(|(r, _)| *r > s.applied + 1) {
        tx.execute("UPDATE summaries SET valid=0", [])?;
    } else {
        for (_, path) in s.changes.iter().filter(|(r, _)| *r > s.applied) {
            invalidate(&tx, path)?;
        }
    }
    tx.commit()?;
    s.applied = s.revision;
    Ok(())
}
fn invalidate(c: &Connection, path: &Path) -> rusqlite::Result<()> {
    let mut prefix = bytes(path).to_vec();
    if !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    let mut upper = prefix.clone();
    *upper.last_mut().unwrap() += 1;
    c.execute(
        "UPDATE summaries SET valid=0 WHERE path>=?1 AND path<?2",
        params![prefix, upper],
    )?;
    for ancestor in path.ancestors() {
        c.execute(
            "UPDATE summaries SET valid=0 WHERE path=?1",
            params![bytes(ancestor)],
        )?;
    }
    Ok(())
}
fn unchanged(s: &State, revision: u64, root: &Path) -> bool {
    s.watching
        && !s.changes.front().is_some_and(|(r, _)| *r > revision + 1)
        && !s
            .changes
            .iter()
            .any(|(r, p)| *r > revision && related(root, p))
}

#[derive(Default)]
struct Totals {
    size: u64,
    files: u64,
    tainted: bool,
}
pub(super) struct Stage {
    conn: Connection,
    root: PathBuf,
    pending: HashMap<PathBuf, Totals>,
    depth: usize,
    failed: bool,
    revision: u64,
    taken: i64,
    path: PathBuf,
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
impl Stage {
    pub fn begin(root: &Path) -> Option<Self> {
        if fs::canonicalize(root).ok()?.as_path() != root {
            return None;
        }
        let revision = {
            let s = state().lock().ok()?;
            if !s.watching {
                return None;
            }
            s.revision
        };
        // SQLite's empty filename creates an anonymous, disk-backed temporary DB.
        // SQLite owns its delete-on-close lifecycle, including process crashes.
        Self::at(root, Path::new(""), revision).ok()
    }
    fn at(root: &Path, path: &Path, revision: u64) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            PRAGMA cache_size=-1024; PRAGMA mmap_size=0; PRAGMA temp_store=FILE;
            PRAGMA max_page_count=65536;
            CREATE TABLE dirs(path BLOB PRIMARY KEY, parent BLOB, depth INTEGER,
                size INTEGER, files INTEGER, tainted INTEGER) WITHOUT ROWID;
            CREATE INDEX parents ON dirs(parent); CREATE INDEX depths ON dirs(depth);",
        )?;
        Ok(Self {
            conn,
            root: root.into(),
            pending: HashMap::new(),
            depth: 0,
            failed: false,
            revision,
            taken: i64::MAX,
            path: path.into(),
        })
    }
    pub fn observe(&mut self, event: &WalkEvent) {
        if self.failed {
            return;
        }
        match event {
            WalkEvent::Dir { path } => {
                self.pending.entry(path.clone()).or_default();
            }
            WalkEvent::File {
                path, size, nlink, ..
            } => {
                if let Some(parent) = path.parent() {
                    let t = self.pending.entry(parent.into()).or_default();
                    t.size += size;
                    t.files += 1;
                    t.tainted |= *nlink > 1;
                }
            }
            WalkEvent::CachedDir {
                path,
                size,
                files,
                taken,
            } => {
                let t = self.pending.entry(path.clone()).or_default();
                t.size += size;
                t.files += files;
                self.taken = self.taken.min(*taken);
            }
            WalkEvent::Error { path } => {
                self.pending.entry(path.clone()).or_default().tainted = true;
            }
            WalkEvent::Tick => {}
        }
        if self.pending.len() >= 512 && self.flush().is_err() {
            self.failed = true;
        }
    }
    fn flush(&mut self) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO dirs VALUES (?1,?2,?3,?4,?5,?6)
                ON CONFLICT(path) DO UPDATE SET size=size+excluded.size,
                    files=files+excluded.files, tainted=MAX(tainted,excluded.tainted)",
            )?;
            for (path, t) in self.pending.drain() {
                let depth = path
                    .strip_prefix(&self.root)
                    .unwrap_or(&path)
                    .components()
                    .count();
                self.depth = self.depth.max(depth);
                stmt.execute(params![
                    bytes(&path),
                    path.parent().map(bytes),
                    depth as i64,
                    t.size as i64,
                    t.files as i64,
                    t.tainted as i64
                ])?;
            }
        }
        tx.commit()
    }
    fn aggregate(
        &mut self,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> rusqlite::Result<()> {
        self.flush()?;
        let tx = self.conn.transaction()?;
        for depth in (0..self.depth).rev() {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            tx.execute("UPDATE dirs AS p SET
                size=size+COALESCE((SELECT SUM(c.size) FROM dirs c WHERE c.parent=p.path),0),
                files=files+COALESCE((SELECT SUM(c.files) FROM dirs c WHERE c.parent=p.path),0),
                tainted=MAX(tainted,COALESCE((SELECT MAX(c.tainted) FROM dirs c WHERE c.parent=p.path),0))
                WHERE depth=?1", params![depth as i64])?;
        }
        tx.commit()
    }
    pub fn finish(mut self, cancel: &std::sync::atomic::AtomicBool) {
        if self.failed
            || cancel.load(std::sync::atomic::Ordering::Acquire)
            || self.aggregate(Some(cancel)).is_err()
        {
            return;
        }
        let mut s = state().lock().unwrap();
        if cancel.load(std::sync::atomic::Ordering::Acquire)
            || !unchanged(&s, self.revision, &self.root)
        {
            return;
        }
        if let Some(path) = db_path() {
            if let Ok(mut c) = open(&path) {
                if apply_changes(&mut s, &mut c).is_ok() {
                    let _ = self.publish(&path);
                }
            }
        }
    }
    fn publish(&self, path: &Path) -> rusqlite::Result<()> {
        drop(open(path)?);
        let c = &self.conn;
        c.execute(
            "ATTACH DATABASE ?1 AS destination",
            params![path.to_string_lossy()],
        )?;
        c.execute_batch("PRAGMA destination.cache_size=-1024; PRAGMA destination.mmap_size=0;")?;
        let result = (|| {
            c.execute_batch("BEGIN IMMEDIATE")?;
            for ancestor in self.root.ancestors().skip(1) {
                c.execute(
                    "UPDATE destination.summaries SET valid=0 WHERE path=?1",
                    params![bytes(ancestor)],
                )?;
            }
            c.execute("UPDATE destination.summaries SET valid=0 WHERE path IN (SELECT path FROM dirs WHERE tainted!=0)", [])?;
            c.execute(
                "DELETE FROM destination.summaries WHERE session!=?1 OR taken<?2",
                params![session(), now() - 300],
            )?;
            c.execute("INSERT OR REPLACE INTO destination.summaries SELECT path,parent,size,files,?1,?2,1 FROM dirs WHERE tainted=0",
                params![session(), now().min(self.taken)])?;
            c.execute_batch("COMMIT")
        })();
        if result.is_err() {
            let _ = c.execute_batch("ROLLBACK");
        }
        let _ = c.execute_batch("DETACH DATABASE destination");
        result
    }
}

/// Fresh results require a healthy watcher in this process. Across restarts the old
/// browser listing remains historical only; no unobserved changes are trusted.
pub fn listing(root: &Path) -> Option<Vec<DirEntry>> {
    let mut s = state().lock().ok()?;
    if !s.watching || fs::canonicalize(root).ok()?.as_path() != root {
        return None;
    }
    let mut c = open(&db_path()?).ok()?;
    apply_changes(&mut s, &mut c).ok()?;
    read_listing(&c, root)
}
fn read_listing(c: &Connection, root: &Path) -> Option<Vec<DirEntry>> {
    let mut q = c
        .prepare_cached(
            "SELECT size,files FROM summaries
        WHERE path=?1 AND valid=1 AND session=?2 AND taken>=?3",
        )
        .ok()?;
    let mut summary = |path: &Path| -> Option<(u64, u64)> {
        q.query_row(params![bytes(path), session(), now() - 300], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
        })
        .optional()
        .ok()
        .flatten()
    };
    let expected = summary(root)?;
    let mut entries = super::explorer::list_dir_shallow_checked(root).ok()?;
    let root_dev = std::os::unix::fs::MetadataExt::dev(&fs::symlink_metadata(root).ok()?);
    for e in &mut entries {
        if e.is_dir {
            let dev = std::os::unix::fs::MetadataExt::dev(&fs::symlink_metadata(&e.path).ok()?);
            if dev == root_dev {
                (e.size_bytes, e.file_count) = summary(&e.path)?;
            }
        }
    }
    // Shallow changes visible before the FSEvents callback force a rescan too.
    if entries.iter().map(|e| e.size_bytes).sum::<u64>() != expected.0
        || entries.iter().map(|e| e.file_count).sum::<u64>() != expected.1
    {
        return None;
    }
    entries.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| b.is_dir.cmp(&a.is_dir))
            .then_with(|| a.path.cmp(&b.path))
    });
    Some(entries)
}

/// Reuse only direct clean subtrees; this keeps the skip plan bounded. Missing,
/// expired, dirty and hardlinked subtrees still go through the regular walker.
pub(super) fn clean_children(root: &Path) -> HashMap<PathBuf, (u64, u64, i64)> {
    use std::os::unix::ffi::OsStringExt;
    let load = || -> Option<HashMap<PathBuf, (u64, u64, i64)>> {
        let mut s = state().lock().ok()?;
        if !s.watching || fs::canonicalize(root).ok()?.as_path() != root {
            return None;
        }
        let mut c = open(&db_path()?).ok()?;
        apply_changes(&mut s, &mut c).ok()?;
        let mut q = c
            .prepare(
                "SELECT path,size,files,taken FROM summaries WHERE parent=?1 AND valid=1
            AND session=?2 AND taken>=?3 LIMIT 512",
            )
            .ok()?;
        let rows = q
            .query_map(params![bytes(root), session(), now() - 300], |r| {
                Ok((
                    PathBuf::from(std::ffi::OsString::from_vec(r.get(0)?)),
                    (
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u64,
                        r.get::<_, i64>(3)?,
                    ),
                ))
            })
            .ok()?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>().ok()
    };
    load().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{
        list_dir,
        walk::{walk_parallel, walk_parallel_cancellable_reusing},
        ScanConfig,
    };
    use std::sync::{atomic::AtomicBool, Arc};
    fn fixture(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "trace-cache-{label}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        fs::canonicalize(p).unwrap()
    }
    fn stage(root: &Path, tmp: &Path) -> Stage {
        let mut s = Stage::at(root, &tmp.join("stage.db"), 0).unwrap();
        walk_parallel(&ScanConfig::new(root), |e| s.observe(&e));
        assert!(!s.failed);
        s.aggregate(None).unwrap();
        s
    }
    #[test]
    fn descendants_roundtrip_and_dirty_sibling_is_rescanned_only() {
        let temp = fixture("reuse");
        let root = temp.join("tree");
        fs::create_dir_all(root.join("clean/nested/empty")).unwrap();
        fs::create_dir_all(root.join("dirty")).unwrap();
        fs::write(root.join("clean/nested/file"), vec![1; 8192]).unwrap();
        fs::write(root.join("dirty/file"), vec![2; 4096]).unwrap();
        let db = temp.join("cache.db");
        {
            let mut s = Stage::at(&root, Path::new(""), 0).unwrap();
            walk_parallel(&ScanConfig::new(&root), |e| s.observe(&e));
            s.aggregate(None).unwrap();
            s.publish(&db).unwrap();
        }
        let c = open(&db).unwrap();
        assert_eq!(read_listing(&c, &root).unwrap(), list_dir(&root));
        assert_eq!(
            read_listing(&c, &root.join("clean")).unwrap(),
            list_dir(&root.join("clean"))
        );
        assert_eq!(
            read_listing(&c, &root.join("clean/nested/empty")).unwrap(),
            vec![]
        );
        let clean = list_dir(&root)
            .into_iter()
            .find(|e| e.path.ends_with("clean"))
            .unwrap();
        fs::write(root.join("dirty/new"), vec![3; 16384]).unwrap();
        invalidate(&c, &root.join("dirty/new")).unwrap();
        assert!(read_listing(&c, &root).is_none());
        assert!(read_listing(&c, &root.join("dirty")).is_none());
        assert!(read_listing(&c, &root.join("clean")).is_some());
        let plan = HashMap::from([(
            clean.path.clone(),
            (clean.size_bytes, clean.file_count, now() - 100),
        )]);
        let mut incremental = Stage::at(&root, &temp.join("stage.db"), 0).unwrap();
        let mut visited_files = 0;
        let mut reused = 0;
        walk_parallel_cancellable_reusing(
            &ScanConfig::new(&root),
            Arc::new(AtomicBool::new(false)),
            plan,
            |e| {
                if matches!(e, WalkEvent::File { .. }) {
                    visited_files += 1;
                }
                if matches!(e, WalkEvent::CachedDir { .. }) {
                    reused += 1;
                }
                incremental.observe(&e);
            },
        );
        assert_eq!(visited_files, 2);
        assert_eq!(reused, 1);
        incremental.aggregate(None).unwrap();
        incremental.publish(&db).unwrap();
        assert_eq!(read_listing(&c, &root).unwrap(), list_dir(&root));
        // Skipped grandchildren survive the incremental merge, and inherited ages
        // are not renewed forever by repeated scans of another sibling.
        assert!(read_listing(&c, &root.join("clean/nested")).is_some());
        assert!(incremental.taken <= now() - 100);
        drop(incremental);
        drop(c);
        fs::remove_dir_all(temp).unwrap();
    }
    #[test]
    fn hardlinks_expiry_and_sessions_never_reuse_inaccurate_totals() {
        let temp = fixture("hardlinks");
        let root = temp.join("tree");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("a/file"), vec![1; 8192]).unwrap();
        let db = temp.join("cache.db");
        {
            let s = stage(&root, &temp);
            s.publish(&db).unwrap();
        }
        fs::hard_link(root.join("a/file"), root.join("b/link")).unwrap();
        {
            let s = stage(&root, &temp);
            s.publish(&db).unwrap();
        }
        let c = open(&db).unwrap();
        assert!(read_listing(&c, &root).is_none());
        assert!(read_listing(&c, &root.join("a")).is_none());
        assert!(read_listing(&c, &root.join("b")).is_none());
        fs::remove_file(root.join("b/link")).unwrap();
        {
            let s = stage(&root, &temp);
            s.publish(&db).unwrap();
        }
        assert!(read_listing(&c, &root).is_some());
        c.execute("UPDATE summaries SET taken=?1", params![now() - 301])
            .unwrap();
        assert!(read_listing(&c, &root).is_none());
        c.execute("UPDATE summaries SET taken=?1,session=0", params![now()])
            .unwrap();
        assert!(read_listing(&c, &root).is_none());
        drop(c);
        fs::remove_dir_all(temp).unwrap();
    }
    #[test]
    fn bounded_journal_handles_loss_and_path_boundaries() {
        let temp = fixture("journal");
        let mut c = open(&temp.join("cache.db")).unwrap();
        let mut s = State {
            watching: true,
            revision: 0,
            applied: 0,
            changes: VecDeque::new(),
        };
        for i in 0..600 {
            invalidate_locked(&mut s, Path::new(&format!("/unrelated/{i}")));
        }
        assert_eq!(s.changes.len(), 512);
        assert!(!unchanged(&s, 0, Path::new("/tree")));
        assert!(unchanged(&s, 599, Path::new("/tree")));
        for p in ["/a", "/a/child", "/ab"] {
            c.execute(
                "INSERT INTO summaries VALUES (?1,NULL,0,0,?2,?3,1)",
                params![p.as_bytes(), session(), now()],
            )
            .unwrap();
        }
        apply_changes(&mut s, &mut c).unwrap();
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM summaries WHERE valid=1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        c.execute("UPDATE summaries SET valid=1", []).unwrap();
        invalidate(&c, Path::new("/a")).unwrap();
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM summaries WHERE valid=1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(c);
        fs::remove_dir_all(temp).unwrap();
    }
    #[test]
    fn errors_discard_staging_and_write_combiner_is_bounded() {
        let temp = fixture("abort");
        let root = temp.join("tree");
        fs::create_dir(&root).unwrap();
        let mut s = Stage::at(&root, &temp.join("stage.db"), 0).unwrap();
        for i in 0..2000 {
            s.observe(&WalkEvent::Dir {
                path: root.join(format!("d{i}")),
            });
            assert!(s.pending.len() < 512);
        }
        s.observe(&WalkEvent::Error { path: root.clone() });
        assert!(s.pending.get(&root).unwrap().tainted);
        s.aggregate(None).unwrap();
        assert_eq!(
            s.conn
                .query_row(
                    "SELECT tainted FROM dirs WHERE path=?1",
                    params![bytes(&root)],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        drop(s);
        assert!(!temp.join("stage.db").exists());
        fs::remove_dir_all(temp).unwrap();
    }
    /// Opt-in, reproducible workload; no scans of the user's home directory.
    #[test]
    #[ignore]
    fn scan_performance() {
        use std::time::Instant;
        let temp = fixture("benchmark");
        let root = temp.join("tree");
        for d in 0..80 {
            let dir = root.join(format!("d{d}"));
            fs::create_dir_all(&dir).unwrap();
            for f in 0..500 {
                fs::write(dir.join(format!("f{f}")), [1; 4096]).unwrap();
            }
        }
        for (bulk, threads) in [
            (false, 8),
            (true, 8),
            (true, 14),
            (true, 4),
            (false, 8),
            (true, 8),
            (true, 14),
            (true, 4),
        ] {
            let mut cfg = ScanConfig::new(&root);
            cfg.threads = threads;
            cfg.bulk_metadata = bulk;
            let started = Instant::now();
            let (tree, stats) = crate::disk::scan(cfg);
            println!(
                "bulk={bulk} threads={threads}: {:.3}s, {} files, {} bytes, {} errors",
                started.elapsed().as_secs_f64(),
                stats.files,
                tree.size_bytes,
                stats.errors
            );
            assert_eq!(stats.files, 40_000);
            assert_eq!(stats.errors, 0);
        }
        let start = Instant::now();
        let mut s = Stage::at(&root, &temp.join("stage.db"), 0).unwrap();
        println!(
            "stage setup: {:.3}ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
        let t = Instant::now();
        let mut cfg = ScanConfig::new(&root);
        cfg.threads = 8;
        walk_parallel(&cfg, |e| s.observe(&e));
        println!(
            "stage traversal: {:.3}ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
        let t = Instant::now();
        s.aggregate(None).unwrap();
        println!(
            "stage aggregate: {:.3}ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
        s.publish(&temp.join("cache.db")).unwrap();
        println!(
            "indexed scan + publish: {:.3}s",
            start.elapsed().as_secs_f64()
        );
        let c = open(&temp.join("cache.db")).unwrap();
        let start = Instant::now();
        let cached = read_listing(&c, &root).unwrap();
        println!(
            "cached listing: {:.3}ms, {} entries",
            start.elapsed().as_secs_f64() * 1000.0,
            cached.len()
        );
        assert_eq!(cached, list_dir(&root));
        drop(c);
        drop(s);
        fs::remove_dir_all(temp).unwrap();
    }
}
