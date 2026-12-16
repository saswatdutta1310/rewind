use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Local;
use ignore::gitignore::Gitignore;
use notify_debouncer_mini::notify::RecursiveMode;
use notify_debouncer_mini::{DebouncedEvent, DebouncedEventBatch, new_debouncer};

use crate::snapshot;
use crate::store::{Snapshot, Store};
use crate::ui;

const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(500);

pub fn watch(store: &Store, root: &Path) -> Result<()> {
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let matcher = load_matcher(&canonical_root);

    let (tx, rx) = mpsc::channel();
    let mut debouncer =
        new_debouncer(DEBOUNCE_TIMEOUT, tx).context("failed to start file watcher")?;
    debouncer
        .watcher()
        .watch(&canonical_root, RecursiveMode::Recursive)
        .with_context(|| format!("failed to watch {}", canonical_root.display()))?;

    println!("Watching {} (Ctrl-C to stop)", canonical_root.display());

    if let Err(err) = take_auto_snapshot(store, &canonical_root) {
        eprintln!("warning: {err:#}");
    }

    for res in rx {
        match res {
            Ok(batch) => {
                let should_snapshot = match batch {
                    DebouncedEventBatch::Events(events) => {
                        has_relevant_event(&canonical_root, &matcher, &events)
                    }
                    _ => true,
                };
                if !should_snapshot {
                    continue;
                }
                if let Err(err) = take_auto_snapshot(store, &canonical_root) {
                    eprintln!("warning: {err:#}");
                }
            }
            Err(err) => {
                eprintln!("warning: {err}");
            }
        }
    }

    Ok(())
}

fn load_matcher(root: &Path) -> Gitignore {
    let ignore_path = root.join(".rewindignore");
    if !ignore_path.is_file() {
        return Gitignore::empty();
    }
    let (matcher, err) = Gitignore::new(&ignore_path);
    if let Some(err) = err {
        eprintln!("warning: failed to parse {}: {err}", ignore_path.display());
    }
    matcher
}

fn has_relevant_event(root: &Path, matcher: &Gitignore, events: &[DebouncedEvent]) -> bool {
    events
        .iter()
        .any(|event| is_relevant(root, matcher, &event.path))
}

pub fn is_relevant(root: &Path, matcher: &Gitignore, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    if rel.components().any(|c| c.as_os_str() == ".rewind") {
        return false;
    }
    !matcher
        .matched_path_or_any_parents(rel, path.is_dir())
        .is_ignore()
}

fn take_auto_snapshot(store: &Store, root: &Path) -> Result<()> {
    let prev_files = last_files(store)?;
    let created = snapshot::create(store, root, "auto")?;
    for item in &created.skipped {
        eprintln!("skipped: {item}");
    }
    if let Some(snap) = created.snapshot {
        let changed = snapshot::compare(&prev_files, &snap.files).total();
        println!("{}", format_watch_line(&snap, changed));
    }
    Ok(())
}

fn last_files(store: &Store) -> Result<BTreeMap<String, String>> {
    let history = store.load_history()?;
    Ok(history
        .last()
        .map_or_else(BTreeMap::new, |s| s.files.clone()))
}

fn format_watch_line(snap: &Snapshot, changed_files: usize) -> String {
    let time = snap.timestamp.with_timezone(&Local).format("%H:%M:%S");
    let count = ui::plural(changed_files, "file");
    format!("[{time}] saved #{} ({count} changed)", snap.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn is_relevant_ignores_rewind_and_ignore_patterns() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join(".rewindignore"), "target/\n*.log\n").unwrap();
        let matcher = load_matcher(&root);

        assert!(!is_relevant(&root, &matcher, &root));
        assert!(!is_relevant(
            &root,
            &matcher,
            &root.join(".rewind/history.json")
        ));
        assert!(!is_relevant(
            &root,
            &matcher,
            &root.join(".rewind/objects/abc")
        ));
        assert!(!is_relevant(
            &root,
            &matcher,
            &root.join("target/debug/app")
        ));
        assert!(!is_relevant(&root, &matcher, &root.join("app.log")));
        assert!(!is_relevant(&root, &matcher, Path::new("/outside/file.rs")));

        assert!(is_relevant(&root, &matcher, &root.join("src/main.rs")));
        assert!(is_relevant(&root, &matcher, &root.join("README.md")));
    }
}
