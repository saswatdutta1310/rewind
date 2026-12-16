use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use ignore::WalkBuilder;

use crate::store::{Snapshot, Store};

pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
static RESTORE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

    let id = history.iter().map(|s| s.id).max().unwrap_or(0) + 1;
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

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub restored: usize,
    pub removed: usize,
    pub safety_id: Option<u32>,
    pub changes: Changes,
    pub skipped: Vec<String>,
}

pub fn restore(
    store: &Store,
    root: &Path,
    spec: &str,
    file: Option<&str>,
    dry_run: bool,
) -> Result<RestoreOutcome> {
    if dry_run {
        return restore_dry_run(store, root, spec, file);
    }

    let _lock = store.lock()?;
    let history = store.load_history()?;
    let target = resolve_ref(&history, spec)?.clone();
    validate_snapshot_paths(&target)?;

    let target_file = match file {
        Some(raw) => {
            let rel = normalize_rel(raw);
            if !target.files.contains_key(&rel) {
                bail!("{rel} is not in snapshot #{}", target.id);
            }
            Some(rel)
        }
        None => None,
    };

    let safety_msg = format!("before restore to #{}", target.id);
    let safety = create_unlocked(store, root, &safety_msg)?;
    let safety_id = safety.snapshot.map(|s| s.id);

    if let Some(rel) = target_file {
        let hash = &target.files[&rel];
        let bytes = store.get_blob(hash)?;
        let dest = join_validated(root, &rel)?;
        write_file_atomic(&dest, &bytes)?;
        return Ok(RestoreOutcome {
            restored: 1,
            removed: 0,
            safety_id,
            changes: Changes {
                modified: vec![rel],
                ..Changes::default()
            },
            skipped: safety.skipped,
        });
    }

    let current = scan(root, None)?;
    let changes = compare(&current.files, &target.files);
    let mut restored = 0;
    for rel in changes.added.iter().chain(&changes.modified) {
        let hash = &target.files[rel];
        let bytes = store.get_blob(hash)?;
        let dest = join_validated(root, rel)?;
        write_file_atomic(&dest, &bytes)?;
        restored += 1;
    }

    let mut removed = 0;
    for rel in &changes.deleted {
        let dest = join_validated(root, rel)?;
        fs::remove_file(&dest).with_context(|| format!("failed to remove {}", dest.display()))?;
        remove_empty_parents(root, &dest);
        removed += 1;
    }

    Ok(RestoreOutcome {
        restored,
        removed,
        safety_id,
        changes,
        skipped: safety.skipped,
    })
}

fn restore_dry_run(
    store: &Store,
    root: &Path,
    spec: &str,
    file: Option<&str>,
) -> Result<RestoreOutcome> {
    let history = store.load_history()?;
    let target = resolve_ref(&history, spec)?;
    validate_snapshot_paths(target)?;

    let current = scan(root, None)?;
    if let Some(raw) = file {
        let rel = normalize_rel(raw);
        let target_hash = target
            .files
            .get(&rel)
            .with_context(|| format!("{rel} is not in snapshot #{}", target.id))?;
        let mut changes = Changes::default();
        match current.files.get(&rel) {
            None => changes.added.push(rel),
            Some(cur_hash) if cur_hash != target_hash => changes.modified.push(rel),
            Some(_) => {}
        }
        return Ok(RestoreOutcome {
            restored: changes.added.len() + changes.modified.len(),
            removed: 0,
            safety_id: None,
            changes,
            skipped: current.skipped,
        });
    }

    let changes = compare(&current.files, &target.files);
    Ok(RestoreOutcome {
        restored: changes.added.len() + changes.modified.len(),
        removed: changes.deleted.len(),
        safety_id: None,
        changes,
        skipped: current.skipped,
    })
}

fn validate_snapshot_paths(snap: &Snapshot) -> Result<()> {
    for rel in snap.files.keys() {
        validate_rel_path(rel)?;
    }
    Ok(())
}

fn validate_rel_path(rel: &str) -> Result<PathBuf> {
    if rel.is_empty() || rel.split('/').any(str::is_empty) || rel.contains('\\') {
        bail!("unsafe path in snapshot: {rel}");
    }
    if rel == ".rewind" || rel.starts_with(".rewind/") {
        bail!("unsafe path in snapshot: {rel}");
    }
    let mut out = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            _ => bail!("unsafe path in snapshot: {rel}"),
        }
    }
    if out.as_os_str().is_empty() {
        bail!("unsafe path in snapshot: {rel}");
    }
    Ok(out)
}

fn join_validated(root: &Path, rel: &str) -> Result<PathBuf> {
    Ok(root.join(validate_rel_path(rel)?))
}

fn write_file_atomic(dest: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let existing_perms = fs::metadata(dest).ok().map(|m| m.permissions());
    let dir = dest.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let seq = RESTORE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".rewind-tmp-{pid}-{seq}"));

    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        file.write_all(data)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        if let Some(perms) = existing_perms {
            file.set_permissions(perms)
                .with_context(|| format!("failed to set permissions on {}", tmp.display()))?;
        }
        file.sync_all()
            .with_context(|| format!("failed to sync {}", tmp.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("failed to rename {} to {}", tmp.display(), dest.display()));
    }
    Ok(())
}

fn remove_empty_parents(root: &Path, file_path: &Path) {
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if dir == root {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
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

    #[test]
    fn whole_tree_restore_deletes_extra_files_and_cleans_empty_dirs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.txt"), b"v1").unwrap();
        create(&store, root, "first").unwrap();

        fs::write(root.join("src/a.txt"), b"v2").unwrap();
        fs::create_dir_all(root.join("extra/nested")).unwrap();
        fs::write(root.join("extra/nested/temp.txt"), b"extra").unwrap();
        create(&store, root, "second").unwrap();

        let outcome = restore(&store, root, "1", None, false).unwrap();
        assert_eq!(outcome.restored, 1);
        assert_eq!(outcome.removed, 1);
        assert_eq!(fs::read(root.join("src/a.txt")).unwrap(), b"v1");
        assert!(!root.join("extra/nested/temp.txt").exists());
        assert!(!root.join("extra").exists());
    }

    #[test]
    fn single_file_restore_and_missing_file_error() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("a.txt"), b"one").unwrap();
        fs::write(root.join("b.txt"), b"two").unwrap();
        create(&store, root, "first").unwrap();

        fs::write(root.join("a.txt"), b"one-edited").unwrap();
        fs::write(root.join("b.txt"), b"two-edited").unwrap();

        let outcome = restore(&store, root, "1", Some("./a.txt"), false).unwrap();
        assert_eq!(outcome.restored, 1);
        assert_eq!(outcome.removed, 0);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"one");
        assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"two-edited");

        let err = restore(&store, root, "1", Some("missing.txt"), false).unwrap_err();
        assert_eq!(err.to_string(), "missing.txt is not in snapshot #1");
    }

    #[test]
    fn restoring_safety_snapshot_reverts_restore() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("a.txt"), b"original").unwrap();
        create(&store, root, "snap1").unwrap();

        fs::write(root.join("a.txt"), b"modified-uncommitted").unwrap();
        fs::write(root.join("new.txt"), b"untracked").unwrap();

        let outcome = restore(&store, root, "1", None, false).unwrap();
        let safety_id = outcome.safety_id.unwrap();
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"original");
        assert!(!root.join("new.txt").exists());

        restore(&store, root, &safety_id.to_string(), None, false).unwrap();
        assert_eq!(
            fs::read(root.join("a.txt")).unwrap(),
            b"modified-uncommitted"
        );
        assert_eq!(fs::read(root.join("new.txt")).unwrap(), b"untracked");
    }

    #[test]
    fn traversal_path_in_history_is_rejected() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();
        let blob = store.put_blob(b"evil").unwrap();

        for bad_path in [
            "../evil.txt",
            "/etc/passwd",
            ".rewind/history.json",
            "a//b.txt",
            "a\\b.txt",
        ] {
            let snap = Snapshot {
                id: 1,
                timestamp: Utc::now(),
                message: "tampered".to_string(),
                files: BTreeMap::from([(bad_path.to_string(), blob.clone())]),
            };
            store.save_history(&[snap]).unwrap();

            let err = restore(&store, root, "1", None, false).unwrap_err();
            assert!(err.to_string().contains("unsafe path in snapshot"));
        }
    }

    #[test]
    fn dry_run_changes_nothing() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("a.txt"), b"v1").unwrap();
        create(&store, root, "first").unwrap();

        fs::write(root.join("a.txt"), b"v2").unwrap();
        fs::write(root.join("extra.txt"), b"extra").unwrap();

        let outcome = restore(&store, root, "1", None, true).unwrap();
        assert_eq!(outcome.restored, 1);
        assert_eq!(outcome.removed, 1);
        assert!(outcome.safety_id.is_none());
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"v2");
        assert!(root.join("extra.txt").exists());
        assert_eq!(store.load_history().unwrap().len(), 1);
    }

    #[test]
    fn next_id_continues_after_prune() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("a.txt"), b"v1").unwrap();
        create(&store, root, "s1").unwrap();
        fs::write(root.join("a.txt"), b"v2").unwrap();
        create(&store, root, "s2").unwrap();
        fs::write(root.join("a.txt"), b"v3").unwrap();
        create(&store, root, "s3").unwrap();

        store.prune(1, false).unwrap();

        fs::write(root.join("a.txt"), b"v4").unwrap();
        let next = create(&store, root, "s4").unwrap().snapshot.unwrap();
        assert_eq!(next.id, 4);
    }
}
