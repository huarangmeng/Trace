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
#[cfg(test)]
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
    record_change(&mut s.changes, s.revision, s.applied, path);
}

// Compact related changes instead of dropping the journal and invalidating the
// entire disk. When full, coarsen a deep branch to its parent until entries merge.
fn record_change(changes: &mut VecDeque<(u64, PathBuf)>, revision: u64, applied: u64, path: &Path) {
    if let Some((r, _)) = changes
        .iter_mut()
        .find(|(r, p)| path.starts_with(p) && (*r > applied || p.as_path() == path))
    {
        *r = revision;
        return;
    }
    changes.retain(|(_, p)| !p.starts_with(path));
    changes.push_back((revision, path.into()));
    while changes.len() > 512 {
        let parent = changes
            .iter()
            .max_by_key(|(_, p)| p.components().count())
            .and_then(|(_, p)| p.parent())
            .unwrap_or(Path::new("/"))
            .to_path_buf();
        changes.retain(|(_, p)| !p.starts_with(&parent));
        if let Some((r, _)) = changes
            .iter_mut()
            .find(|(r, p)| parent.starts_with(p) && (*r > applied || *p == parent))
        {
            *r = revision;
        } else {
            changes.push_back((revision, parent));
        }
    }
}
// Events only append to the bounded journal. Apply them in one transaction when
// a reader/publisher needs the index, rather than opening SQLite per FSEvent.
fn apply_changes(s: &mut State, c: &mut Connection) -> rusqlite::Result<()> {
    if s.applied == s.revision {
        return Ok(());
    }
    let tx = c.transaction()?;
    for (_, path) in s.changes.iter().filter(|(r, _)| *r > s.applied) {
        invalidate(&tx, path)?;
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
#[cfg(test)]
fn unchanged(s: &State, revision: u64, root: &Path) -> bool {
    s.watching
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
    pending: i64,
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
    aggregated: bool,
    cache_allowed: bool,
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
            let mut s = state().lock().ok()?;
            if !s.watching {
                return None;
            }
            let mut c = open(&db_path()?).ok()?;
            apply_changes(&mut s, &mut c).ok()?;
            s.revision
        };
        // SQLite's empty filename creates an anonymous, disk-backed temporary DB.
        // SQLite owns its delete-on-close lifecycle, including process crashes.
        Self::at(root, Path::new(""), revision).ok()
    }
    pub fn live(root: &Path) -> rusqlite::Result<Self> {
        if let Some(stage) = Self::begin(root) {
            return Ok(stage);
        }
        // Without a healthy watcher this is a private live index, never trusted cache.
        {
            let mut s = Self::at(root, Path::new(""), state().lock().unwrap().revision)?;
            s.cache_allowed = false;
            Ok(s)
        }
    }

    /// Seed clean directory branches using only directory metadata, in bounded batches.
    /// Convert aggregate cache totals back to direct totals so live drill-down can
    /// query every descendant without walking the cached files again.
    pub fn reuse_children(&mut self) -> HashMap<PathBuf, (u64, u64, i64)> {
        let candidates = clean_children(&self.root);
        let Some(db) = db_path() else {
            return HashMap::new();
        };
        let Ok(c) = open(&db) else {
            return HashMap::new();
        };
        let mut reused = HashMap::new();
        for (root, totals) in candidates {
            if self.seed_branch(&c, &root).is_ok() {
                self.taken = self.taken.min(totals.2);
                reused.insert(root, totals);
            }
        }
        reused
    }
    fn seed_branch(&mut self, source: &Connection, root: &Path) -> rusqlite::Result<()> {
        self.flush()?;
        let mut prefix = bytes(root).to_vec();
        prefix.push(b'/');
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() += 1;
        let valid = source.query_row("SELECT COUNT(*) FROM summaries WHERE (path=?1 OR (path>=?2 AND path<?3)) AND (valid=0 OR session!=?4 OR taken<?5)", params![bytes(root),prefix,upper,session(),now()-300], |r| r.get::<_,i64>(0))?;
        if valid != 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut q = source.prepare("SELECT s.path,s.size-COALESCE((SELECT SUM(c.size) FROM summaries c WHERE c.parent=s.path),0),s.files-COALESCE((SELECT SUM(c.files) FROM summaries c WHERE c.parent=s.path),0) FROM summaries s WHERE s.path=?1 OR (s.path>=?2 AND s.path<?3)")?;
        let mut rows = q.query(params![bytes(root), prefix, upper])?;
        let tx = self.conn.transaction()?;
        let mut depth = self.depth;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            use std::os::unix::ffi::OsStringExt;
            let path = PathBuf::from(std::ffi::OsString::from_vec(row.get(0)?));
            let size: i64 = row.get(1)?;
            let files: i64 = row.get(2)?;
            if size < 0 || files < 0 {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let d = path
                .strip_prefix(&self.root)
                .unwrap_or(&path)
                .components()
                .count();
            depth = depth.max(d);
            tx.execute(
                "INSERT INTO dirs VALUES (?1,?2,?3,?4,?5,0,0)",
                params![
                    bytes(&path),
                    path.parent().map(bytes),
                    d as i64,
                    size,
                    files
                ],
            )?;
            count += 1;
        }
        if count == 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.commit()?;
        self.depth = depth;
        Ok(())
    }
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Current totals for one subtree. Only directory rows are visited; no file tree is retained.
    pub fn current(&mut self, path: &Path) -> rusqlite::Result<(u64, u64, bool, bool)> {
        if self.failed {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if !self.pending.is_empty() {
            if let Err(error) = self.flush() {
                self.failed = true;
                return Err(error);
            }
        }
        let mut prefix = bytes(path).to_vec();
        if !prefix.ends_with(b"/") {
            prefix.push(b'/');
        }
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() += 1;
        if self.aggregated {
            return self.conn.query_row(
                "SELECT size,files,1,tainted FROM dirs WHERE path=?1",
                params![bytes(path)],
                |r| Ok((r.get(0)?, r.get(1)?, true, r.get::<_, i64>(3)? != 0)),
            );
        }
        self.conn.query_row("SELECT COALESCE(SUM(size),0),COALESCE(SUM(files),0), COUNT(*),COALESCE(SUM(pending),0),COALESCE(MAX(tainted),0) FROM dirs WHERE path=?1 OR (path>=?2 AND path<?3)", params![bytes(path),prefix,upper], |r| Ok((r.get(0)?,r.get(1)?,r.get::<_,i64>(2)? > 0 && r.get::<_,i64>(3)? == 0,r.get::<_,i64>(4)? != 0)))
    }

    fn at(root: &Path, path: &Path, revision: u64) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            PRAGMA cache_size=-1024; PRAGMA mmap_size=0; PRAGMA temp_store=FILE;
            PRAGMA max_page_count=65536;
            CREATE TABLE dirs(path BLOB PRIMARY KEY, parent BLOB, depth INTEGER,
                size INTEGER, files INTEGER, tainted INTEGER, pending INTEGER) WITHOUT ROWID;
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
            aggregated: false,
            cache_allowed: true,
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
                    if !self.pending.contains_key(parent) {
                        self.pending.insert(parent.into(), Totals::default());
                    }
                    let t = self.pending.get_mut(parent).unwrap();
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
            WalkEvent::Scheduled { path } => {
                self.pending.entry(path.clone()).or_default().pending += 1
            }
            WalkEvent::Finished { path } => {
                self.pending.entry(path.clone()).or_default().pending -= 1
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
                "INSERT INTO dirs VALUES (?1,?2,?3,?4,?5,?6,?7)
                ON CONFLICT(path) DO UPDATE SET size=size+excluded.size,
                    files=files+excluded.files, tainted=MAX(tainted,excluded.tainted), pending=pending+excluded.pending",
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
                    t.tainted as i64,
                    t.pending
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
        tx.commit()?;
        self.aggregated = true;
        Ok(())
    }
    pub fn finish(mut self, cancel: &std::sync::atomic::AtomicBool) {
        self.complete(cancel);
    }
    pub fn complete(&mut self, cancel: &std::sync::atomic::AtomicBool) {
        if self.failed || cancel.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if self.aggregate(Some(cancel)).is_err() {
            self.failed = true;
            return;
        }
        if !self.cache_allowed {
            return;
        }
        let mut s = state().lock().unwrap();
        if cancel.load(std::sync::atomic::Ordering::Acquire) || !s.watching {
            return;
        }
        if let Some(path) = db_path() {
            if let Ok(mut c) = open(&path) {
                if self.publish_observed(&path, &mut c, &mut s).is_err() {
                    s.watching = false;
                }
            }
        }
    }
    // Caller holds the watcher state lock across publish and invalidation.
    fn publish_observed(
        &self,
        path: &Path,
        c: &mut Connection,
        s: &mut State,
    ) -> rusqlite::Result<()> {
        apply_changes(s, c)?;
        self.publish(path)?;
        let tx = c.transaction()?;
        for (_, changed) in s.changes.iter().filter(|(r, _)| *r > self.revision) {
            invalidate(&tx, changed)?;
        }
        tx.commit()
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
    fn publication_preserves_stable_siblings_during_event_flood() {
        let temp = fixture("busy-publish");
        let root = temp.join("tree");
        fs::create_dir_all(root.join("clean")).unwrap();
        fs::create_dir_all(root.join("busy")).unwrap();
        fs::write(root.join("clean/file"), [1; 4096]).unwrap();
        fs::write(root.join("busy/file"), [2; 4096]).unwrap();
        let db = temp.join("cache.db");
        let mut c = open(&db).unwrap();
        let mut state = State {
            watching: true,
            revision: 0,
            applied: 0,
            changes: VecDeque::new(),
        };
        invalidate_locked(&mut state, Path::new("/"));
        apply_changes(&mut state, &mut c).unwrap();
        let mut scan = stage(&root, &temp);
        scan.revision = state.revision;
        for i in 0..2000 {
            invalidate_locked(&mut state, &root.join(format!("busy/file{i}")));
        }
        scan.publish_observed(&db, &mut c, &mut state).unwrap();
        assert!(read_listing(&c, &root).is_none());
        assert!(read_listing(&c, &root.join("busy")).is_none());
        assert!(read_listing(&c, &root.join("clean")).is_some());
        assert!(state.changes.len() <= 512);
        drop(scan);
        drop(c);
        fs::remove_dir_all(temp).unwrap();
    }
    #[test]
    fn live_completion_is_per_subtree_and_cached_seed_is_queryable() {
        let temp = fixture("live-state");
        let root = temp.join("tree");
        fs::create_dir_all(root.join("a/nested")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::write(root.join("a/nested/f"), [1; 4096]).unwrap();
        let db = temp.join("cache.db");
        let complete = stage(&root, &temp);
        complete.publish(&db).unwrap();
        let c = open(&db).unwrap();
        let mut live = Stage::at(&root, Path::new(""), 0).unwrap();
        live.observe(&WalkEvent::Scheduled { path: root.clone() });
        live.observe(&WalkEvent::Scheduled {
            path: root.join("b"),
        });
        live.seed_branch(&c, &root.join("a")).unwrap();
        assert_eq!(
            live.current(&root.join("a")).unwrap(),
            (4096, 1, true, false)
        );
        assert_eq!(
            live.current(&root.join("a/nested")).unwrap(),
            (4096, 1, true, false)
        );
        assert!(!live.current(&root).unwrap().2);
        live.observe(&WalkEvent::Finished {
            path: root.join("b"),
        });
        assert!(live.current(&root.join("b")).unwrap().2);
        assert!(!live.current(&root).unwrap().2);
        live.observe(&WalkEvent::Finished { path: root.clone() });
        assert!(live.current(&root).unwrap().2);
        live.aggregate(None).unwrap();
        assert_eq!(live.current(&root).unwrap(), (4096, 1, true, false));
        drop(live);
        drop(complete);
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
        assert!(s.changes.len() <= 512);
        assert!(unchanged(&s, 0, Path::new("/tree")));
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
            3
        );
        c.execute("UPDATE summaries SET valid=1", []).unwrap();
        invalidate(&c, Path::new("/a")).unwrap();
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM summaries WHERE valid=1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        invalidate_locked(&mut s, Path::new("/"));
        apply_changes(&mut s, &mut c).unwrap();
        assert!(!unchanged(&s, 600, Path::new("/tree")));
        c.execute("UPDATE summaries SET valid=1", []).unwrap();
        invalidate_locked(&mut s, Path::new("/unrelated/new"));
        apply_changes(&mut s, &mut c).unwrap();
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM summaries WHERE valid=1", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            3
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
