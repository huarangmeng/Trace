//! Bounded concurrency for independent selected roots; never collect a directory tree.
use super::{delete_path_mode, DeleteMode, DeleteOutcome};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

pub fn delete_many(
    paths: Vec<PathBuf>,
    mode: DeleteMode,
    confirm: bool,
) -> Vec<(PathBuf, DeleteOutcome)> {
    let all: HashSet<PathBuf> = paths.into_iter().collect();
    let mut roots: Vec<PathBuf> = all
        .iter()
        .filter(|p| !p.ancestors().skip(1).any(|a| all.contains(a)))
        .cloned()
        .collect();
    roots.sort();
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(roots.len()));
    std::thread::scope(|scope| {
        for _ in 0..roots.len().min(2) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = roots.get(i) else {
                    break;
                };
                let result = delete_path_mode(path, mode, confirm);
                results.lock().unwrap().push((path.clone(), result));
            });
        }
    });
    let mut out = results.into_inner().unwrap();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub fn summary(results: &[(PathBuf, DeleteOutcome)], mode: DeleteMode) -> String {
    let count = |outcome| results.iter().filter(|(_, r)| *r == outcome).count();
    let mut parts = Vec::new();
    for (n, label) in [
        (
            count(DeleteOutcome::Deleted),
            if mode == DeleteMode::Trash {
                "已移到废纸篓"
            } else {
                "已直接删除"
            },
        ),
        (count(DeleteOutcome::NotPresent), "已不存在"),
        (count(DeleteOutcome::Protected), "受保护，跳过"),
        (count(DeleteOutcome::ConfirmRequired), "未确认，跳过"),
        (count(DeleteOutcome::IoError), "失败（部分内容可能已处理）"),
    ] {
        if n > 0 {
            parts.push(format!("{label} {n} 项"));
        }
    }
    if parts.is_empty() {
        "无变化".into()
    } else {
        parts.join("，")
    }
}
