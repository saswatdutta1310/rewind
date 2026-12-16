use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use ignore::WalkBuilder;

use crate::store::{Snapshot, Store};

pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

const DEFAULT_IGNORE: &str = "\
.git/
.rewind/
node_modules/
target/
__pycache__/
.venv/
venv/
dist/
build/
.next/
*.pyc
.DS_Store
Thumbs.db
";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub files: BTreeMap<String, String>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl Changes {
    pub fn total(&self) -> usize {
        self.added.len() + self.modified.len() + self.deleted.len()
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CreatedSnapshot {
    pub snapshot: Option<Snapshot>,
    pub skipped: Vec<String>,
}

pub fn compare(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Changes {
    let mut changes = Changes::default();
    for (path, hash) in new {
        match old.get(path) {
            None => changes.added.push(path.clone()),
            Some(old_hash) if old_hash != hash => changes.modified.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in old.keys() {
        if !new.contains_key(path) {
            changes.deleted.push(path.clone());
        }
    }
    changes
}

pub fn create(store: &Store, root: &Path, message: &str) -> Result<CreatedSnapshot> {
    let _lock = store.lock()?;
    create_unlocked(store, root, message)
}

pub fn create_unlocked(store: &Store, root: &Path, message: &str) -> Result<CreatedSnapshot> {
    let scan_res = scan(root, Some(store))?;
    let mut history = store.load_history()?;
    if let Some(latest) = history.last()
        && latest.files == scan_res.files
    {
        return Ok(CreatedSnapshot {
            snapshot: None,
            skipped: scan_res.skipped,
        });
    }

    let id = history.last().map_or(1, |s| s.id + 1);
    let snap = Snapshot {
        id,
        timestamp: Utc::now(),
        message: message.to_string(),
        files: scan_res.files,
    };
    history.push(snap.clone());
    store.save_history(&history)?;
    Ok(CreatedSnapshot {
        snapshot: Some(snap),
        skipped: scan_res.skipped,
    })
}

pub fn resolve_ref<'a>(history: &'a [Snapshot], spec: &str) -> Result<&'a Snapshot> {
    if history.is_empty() {
        bail!("history is empty");
    }
    if spec == "@" {
        return Ok(&history[history.len() - 1]);
    }
    if let Some(offset_str) = spec.strip_prefix("@~") {
        let offset: usize = offset_str
            .parse()
            .with_context(|| format!("invalid snapshot reference: {spec}"))?;
        if offset >= history.len() {
            bail!("no snapshot {spec} (see: rewind log)");
        }
        return Ok(&history[history.len() - 1 - offset]);
    }
    let raw_id = spec.strip_prefix('#').unwrap_or(spec);
    let id: u32 = raw_id
        .parse()
        .with_context(|| format!("invalid snapshot reference: {spec}"))?;
    history
        .iter()
        .find(|s| s.id == id)
        .with_context(|| format!("no snapshot {id} (see: rewind log)"))
}

pub fn normalize_rel(arg: &str) -> String {
    let mut s = arg.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s
}

pub fn scan(root: &Path, store: Option<&Store>) -> Result<Scan> {
    scan_with_limit(root, store, MAX_FILE_BYTES)
}

pub fn write_default_ignore(root: &Path) -> Result<()> {
    let path = root.join(".rewindignore");
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            file.write_all(DEFAULT_IGNORE.as_bytes())
                .with_context(|| format!("failed to write {}", path.display()))?;
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to create {}", path.display())),
    }
}

fn scan_with_limit(root: &Path, store: Option<&Store>, max_bytes: u64) -> Result<Scan> {
    let mut result = Scan::default();
    let rewind_dir = root.join(".rewind");

    let walker = WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .follow_links(false)
        .add_custom_ignore_filename(".rewindignore")
        .filter_entry(move |entry| entry.path() != rewind_dir)
        .build();

    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                result.skipped.push(format!("skipped entry: {err}"));
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        process_entry(root, entry.path(), store, max_bytes, &mut result)?;
    }

    Ok(result)
}

fn process_entry(
    root: &Path,
    path: &Path,
    store: Option<&Store>,
    max_bytes: u64,
    result: &mut Scan,
) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) => {
            result
                .skipped
                .push(format!("skipped {}: {err}", path.display()));
            return Ok(());
        }
    };

    let file_type = meta.file_type();
    if file_type.is_dir() {
        return Ok(());
    }

    let Some(rel) = relative_key(root, path) else {
        result
            .skipped
            .push(format!("skipped non-utf8 path: {}", path.display()));
        return Ok(());
    };

    if file_type.is_symlink() {
        result.skipped.push(format!("skipped symlink: {rel}"));
        return Ok(());
    }
    if !file_type.is_file() {
        result
            .skipped
            .push(format!("skipped non-regular file: {rel}"));
        return Ok(());
    }
    if meta.len() > max_bytes {
        result
            .skipped
            .push(format!("skipped oversized file: {rel}"));
        return Ok(());
    }

    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(err) => {
            result.skipped.push(format!("skipped {rel}: {err}"));
            return Ok(());
        }
    };

    let hash = match store {
        Some(s) => s.put_blob(&bytes)?,
        None => blake3::hash(&bytes).to_hex().to_string(),
    };
    result.files.insert(rel, hash);
    Ok(())
}

fn relative_key(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn ignore_rules_respected_and_default_not_overwritten() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_default_ignore(root).unwrap();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
        fs::write(root.join("target/debug/bin"), b"ignored").unwrap();
        fs::write(root.join(".git/HEAD"), b"ref: refs/heads/main").unwrap();
        fs::write(root.join("mod.pyc"), b"compiled").unwrap();

        let scan_res = scan(root, None).unwrap();
        assert!(scan_res.files.contains_key("src/main.rs"));
        assert!(scan_res.files.contains_key(".rewindignore"));
        assert!(!scan_res.files.contains_key("target/debug/bin"));
        assert!(!scan_res.files.contains_key(".git/HEAD"));
        assert!(!scan_res.files.contains_key("mod.pyc"));

        fs::write(root.join(".rewindignore"), b"custom/\n").unwrap();
        write_default_ignore(root).unwrap();
        assert_eq!(fs::read(root.join(".rewindignore")).unwrap(), b"custom/\n");
    }

    #[test]
    fn rewind_dir_never_included_even_without_ignore_file() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();
        fs::write(root.join("keep.txt"), b"hello").unwrap();

        let scan_res = scan(root, Some(&store)).unwrap();
        assert_eq!(scan_res.files.len(), 1);
        assert!(scan_res.files.contains_key("keep.txt"));
        assert!(!scan_res.files.keys().any(|k| k.starts_with(".rewind")));
    }

    #[test]
    fn size_cap_skips_oversized_file() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("small.txt"), b"ok").unwrap();
        fs::write(root.join("big.txt"), b"this is larger than ten bytes").unwrap();

        let scan_res = scan_with_limit(root, None, 10).unwrap();
        assert!(scan_res.files.contains_key("small.txt"));
        assert!(!scan_res.files.contains_key("big.txt"));
        assert_eq!(scan_res.skipped.len(), 1);
        assert!(scan_res.skipped[0].contains("big.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_skipped() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(root.join("real.txt"), b"data").unwrap();
        symlink(root.join("real.txt"), root.join("link.txt")).unwrap();

        let scan_res = scan(root, None).unwrap();
        assert!(scan_res.files.contains_key("real.txt"));
        assert!(!scan_res.files.contains_key("link.txt"));
        assert_eq!(scan_res.skipped.len(), 1);
        assert!(scan_res.skipped[0].contains("link.txt"));
    }

    #[test]
    fn store_none_stores_nothing() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let _store = Store::init(root).unwrap();
        fs::write(root.join("a.txt"), b"alpha").unwrap();

        let scan_res = scan(root, None).unwrap();
        assert_eq!(
            scan_res.files.get("a.txt").unwrap(),
            &blake3::hash(b"alpha").to_hex().to_string()
        );
        let objects: Vec<_> = fs::read_dir(root.join(".rewind/objects"))
            .unwrap()
            .collect();
        assert!(objects.is_empty());
    }

    #[test]
    fn unchanged_tree_returns_none_and_changes_create_sequential_ids() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("a.txt"), b"one").unwrap();
        let first = create(&store, root, "init").unwrap().snapshot.unwrap();
        assert_eq!(first.id, 1);

        let unchanged = create(&store, root, "noop").unwrap();
        assert!(unchanged.snapshot.is_none());

        fs::write(root.join("a.txt"), b"two").unwrap();
        let edited = create(&store, root, "edit").unwrap().snapshot.unwrap();
        assert_eq!(edited.id, 2);

        fs::write(root.join("b.txt"), b"added").unwrap();
        let added = create(&store, root, "add").unwrap().snapshot.unwrap();
        assert_eq!(added.id, 3);

        fs::remove_file(root.join("a.txt")).unwrap();
        let deleted = create(&store, root, "delete").unwrap().snapshot.unwrap();
        assert_eq!(deleted.id, 4);
    }

    #[test]
    fn compare_reports_sorted_added_modified_deleted() {
        let old = BTreeMap::from([
            ("a.txt".to_string(), "h1".to_string()),
            ("b.txt".to_string(), "h2".to_string()),
            ("c.txt".to_string(), "h3".to_string()),
        ]);
        let new = BTreeMap::from([
            ("b.txt".to_string(), "h2_changed".to_string()),
            ("c.txt".to_string(), "h3".to_string()),
            ("d.txt".to_string(), "h4".to_string()),
        ]);

        let diff = compare(&old, &new);
        assert_eq!(diff.added, vec!["d.txt"]);
        assert_eq!(diff.modified, vec!["b.txt"]);
        assert_eq!(diff.deleted, vec!["a.txt"]);
        assert_eq!(diff.total(), 3);
        assert!(!diff.is_empty());
        assert!(compare(&old, &old).is_empty());
    }

    #[test]
    fn resolve_ref_handles_all_forms_and_errors() {
        let err = resolve_ref(&[], "@").unwrap_err();
        assert_eq!(err.to_string(), "history is empty");

        let history = vec![
            Snapshot {
                id: 1,
                timestamp: Utc::now(),
                message: "first".to_string(),
                files: BTreeMap::new(),
            },
            Snapshot {
                id: 2,
                timestamp: Utc::now(),
                message: "second".to_string(),
                files: BTreeMap::new(),
            },
            Snapshot {
                id: 5,
                timestamp: Utc::now(),
                message: "fifth".to_string(),
                files: BTreeMap::new(),
            },
        ];

        assert_eq!(resolve_ref(&history, "2").unwrap().id, 2);
        assert_eq!(resolve_ref(&history, "#5").unwrap().id, 5);
        assert_eq!(resolve_ref(&history, "@").unwrap().id, 5);
        assert_eq!(resolve_ref(&history, "@~0").unwrap().id, 5);
        assert_eq!(resolve_ref(&history, "@~1").unwrap().id, 2);
        assert_eq!(resolve_ref(&history, "@~2").unwrap().id, 1);

        let missing = resolve_ref(&history, "99").unwrap_err();
        assert_eq!(missing.to_string(), "no snapshot 99 (see: rewind log)");
        assert!(resolve_ref(&history, "@~3").is_err());
    }

    #[test]
    fn normalize_rel_cleans_slashes_and_dot_prefix() {
        assert_eq!(normalize_rel("./src\\main.rs"), "src/main.rs");
        assert_eq!(normalize_rel("a\\b\\c.txt"), "a/b/c.txt");
    }
}
