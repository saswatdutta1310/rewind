use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

const ZSTD_LEVEL: i32 = 3;
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const STALE_LOCK_AGE: Duration = Duration::from_secs(60);
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub id: u32,
    pub timestamp: DateTime<Utc>,
    pub message: String,
    pub files: BTreeMap<String, String>,
}

pub struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub struct Store {
    root: PathBuf,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    pub snapshots: usize,
    pub objects: usize,
    pub freed_bytes: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub snapshots: usize,
    pub latest_files: usize,
    pub objects: usize,
    pub disk_bytes: u64,
    pub logical_bytes: u64,
}

impl Store {
    pub fn init(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let objects = objects_dir(&root);
        fs::create_dir_all(&objects)
            .with_context(|| format!("failed to create {}", objects.display()))?;
        let store = Self { root };
        store.save_history(&[])?;
        Ok(store)
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        if !rewind_dir(&root).is_dir() {
            bail!("not a rewind folder (run: rewind init)");
        }
        Ok(Self { root })
    }

    pub fn put_blob(&self, bytes: &[u8]) -> Result<String> {
        let hash = blake3::hash(bytes).to_hex().to_string();
        let dest = self.object_path(&hash);
        if dest.exists() {
            return Ok(hash);
        }

        let compressed =
            zstd::stream::encode_all(bytes, ZSTD_LEVEL).context("failed to compress blob")?;
        write_atomic(&objects_dir(&self.root), &dest, &hash, &compressed, true)?;
        Ok(hash)
    }

    pub fn get_blob(&self, hash: &str) -> Result<Vec<u8>> {
        if !is_valid_hash(hash) {
            bail!("invalid object hash: {hash}");
        }
        let path = self.object_path(hash);
        let compressed =
            fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
        zstd::stream::decode_all(compressed.as_slice())
            .with_context(|| format!("failed to decompress {}", path.display()))
    }

    pub fn load_history(&self) -> Result<Vec<Snapshot>> {
        let path = history_path(&self.root);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse history file {}", path.display()))
    }

    pub fn save_history(&self, snapshots: &[Snapshot]) -> Result<()> {
        let path = history_path(&self.root);
        let json =
            serde_json::to_string_pretty(snapshots).context("failed to serialize history")?;
        write_atomic(
            &rewind_dir(&self.root),
            &path,
            "history",
            json.as_bytes(),
            false,
        )
    }

    pub fn lock(&self) -> Result<LockGuard> {
        self.lock_with_timeout(LOCK_TIMEOUT)
    }

    pub fn lock_with_timeout(&self, timeout: Duration) -> Result<LockGuard> {
        let path = lock_path(&self.root);
        let deadline = Instant::now() + timeout;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(LockGuard { path }),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    if remove_if_stale(&path) {
                        continue;
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        bail!("another rewind process is using this folder");
                    }
                    thread::sleep(LOCK_RETRY_INTERVAL.min(deadline - now));
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("failed to create lock {}", path.display()));
                }
            }
        }
    }

    fn object_path(&self, hash: &str) -> PathBuf {
        objects_dir(&self.root).join(hash)
    }

    pub fn prune(&self, keep_last: usize, dry_run: bool) -> Result<PruneOutcome> {
        if keep_last == 0 {
            bail!("--keep-last must be at least 1");
        }
        let _lock = self.lock()?;
        let history = self.load_history()?;
        let drop_count = history.len().saturating_sub(keep_last);
        let kept = &history[drop_count..];

        let referenced: HashSet<&str> = kept
            .iter()
            .flat_map(|snap| snap.files.values().map(String::as_str))
            .collect();

        let obj_dir = objects_dir(&self.root);
        let entries = fs::read_dir(&obj_dir)
            .with_context(|| format!("failed to read {}", obj_dir.display()))?;

        let mut unreferenced = Vec::new();
        let mut freed_bytes = 0u64;
        for entry_res in entries {
            let entry =
                entry_res.with_context(|| format!("failed to read {}", obj_dir.display()))?;
            let path = entry.path();
            let meta = entry
                .metadata()
                .with_context(|| format!("failed to stat {}", path.display()))?;
            if meta.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".tmp-") && !is_stale_meta(&meta) {
                continue;
            }
            if !referenced.contains(name_str.as_ref()) {
                freed_bytes += meta.len();
                unreferenced.push(path);
            }
        }

        if !dry_run {
            if drop_count > 0 {
                self.save_history(kept)?;
            }
            for path in &unreferenced {
                fs::remove_file(path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
            }
        }

        Ok(PruneOutcome {
            snapshots: drop_count,
            objects: unreferenced.len(),
            freed_bytes,
        })
    }

    pub fn stats(&self) -> Result<StoreStats> {
        let history = self.load_history()?;
        let latest_files = history.last().map_or(0, |s| s.files.len());

        let obj_dir = objects_dir(&self.root);
        let entries = fs::read_dir(&obj_dir)
            .with_context(|| format!("failed to read {}", obj_dir.display()))?;
        let mut objects = 0usize;
        let mut disk_bytes = 0u64;
        for entry_res in entries {
            let entry =
                entry_res.with_context(|| format!("failed to read {}", obj_dir.display()))?;
            let path = entry.path();
            let meta = entry
                .metadata()
                .with_context(|| format!("failed to stat {}", path.display()))?;
            if meta.is_dir() || entry.file_name().to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            objects += 1;
            disk_bytes += meta.len();
        }

        let mut decoded_sizes: HashMap<&str, u64> = HashMap::new();
        let mut logical_bytes = 0u64;
        for snap in &history {
            for hash in snap.files.values() {
                let size = match decoded_sizes.get(hash.as_str()) {
                    Some(&sz) => sz,
                    None => {
                        let sz = self.get_blob(hash)?.len() as u64;
                        decoded_sizes.insert(hash.as_str(), sz);
                        sz
                    }
                };
                logical_bytes += size;
            }
        }

        Ok(StoreStats {
            snapshots: history.len(),
            latest_files,
            objects,
            disk_bytes,
            logical_bytes,
        })
    }
}

fn rewind_dir(root: &Path) -> PathBuf {
    root.join(".rewind")
}

fn objects_dir(root: &Path) -> PathBuf {
    rewind_dir(root).join("objects")
}

fn history_path(root: &Path) -> PathBuf {
    rewind_dir(root).join("history.json")
}

fn lock_path(root: &Path) -> PathBuf {
    rewind_dir(root).join("lock")
}

fn remove_if_stale(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    is_stale_meta(&meta) && fs::remove_file(path).is_ok()
}

fn is_stale_meta(meta: &fs::Metadata) -> bool {
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let Ok(age) = SystemTime::now().duration_since(modified) else {
        return false;
    };
    age > STALE_LOCK_AGE
}

fn is_valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn write_atomic(
    dir: &Path,
    dest: &Path,
    label: &str,
    data: &[u8],
    ignore_existing: bool,
) -> Result<()> {
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{label}-{pid}-{seq}"));

    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        file.write_all(data)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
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
        // Another writer may have placed the identical content-addressed object first.
        if ignore_existing && dest.exists() {
            return Ok(());
        }
        return Err(err)
            .with_context(|| format!("failed to rename {} to {}", tmp.display(), dest.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn round_trip_blob() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let data = b"hello rewind blob storage";

        let hash = store.put_blob(data).unwrap();
        assert_eq!(hash.len(), 64);

        let reopened = Store::open(dir.path()).unwrap();
        assert_eq!(reopened.get_blob(&hash).unwrap(), data);
    }

    #[test]
    fn same_bytes_stored_twice_leave_one_object() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let data = b"duplicate content";

        let h1 = store.put_blob(data).unwrap();
        let h2 = store.put_blob(data).unwrap();
        assert_eq!(h1, h2);

        let entries: Vec<_> = fs::read_dir(objects_dir(dir.path()))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn empty_input_round_trip() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();

        let hash = store.put_blob(b"").unwrap();
        assert_eq!(store.get_blob(&hash).unwrap(), b"");
    }

    #[test]
    fn invalid_hash_rejected() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();

        let bad_hashes = [
            "",
            "abc",
            "000000000000000000000000000000000000000000000000000000000000000g",
            "000000000000000000000000000000000000000000000000000000000000000A",
            "../../../../etc/passwd000000000000000000000000000000000000000000",
        ];
        for bad in bad_hashes {
            let err = store.get_blob(bad).unwrap_err();
            assert!(err.to_string().contains("invalid object hash"));
        }
    }

    #[test]
    fn open_fails_on_uninitialised_folder() {
        let dir = TempDir::new().unwrap();
        let err = Store::open(dir.path()).err().unwrap();
        assert_eq!(err.to_string(), "not a rewind folder (run: rewind init)");
    }

    #[test]
    fn save_and_load_history_round_trip() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        assert!(store.load_history().unwrap().is_empty());

        let mut files = BTreeMap::new();
        files.insert("src/main.rs".to_string(), "a".repeat(64));
        let snap = Snapshot {
            id: 1,
            timestamp: Utc::now(),
            message: "initial".to_string(),
            files,
        };

        store.save_history(std::slice::from_ref(&snap)).unwrap();
        assert_eq!(store.load_history().unwrap(), vec![snap]);
    }

    #[test]
    fn missing_history_returns_empty() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        fs::remove_file(history_path(dir.path())).unwrap();
        assert!(store.load_history().unwrap().is_empty());
    }

    #[test]
    fn invalid_history_json_names_file() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let path = history_path(dir.path());
        fs::write(&path, "{not valid json").unwrap();

        let err = store.load_history().unwrap_err();
        assert!(err.to_string().contains("history.json"));
    }

    #[test]
    fn lock_blocks_second_caller_until_dropped() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();

        let guard = store.lock().unwrap();
        let err = store
            .lock_with_timeout(Duration::from_millis(80))
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "another rewind process is using this folder"
        );

        drop(guard);
        let _guard2 = store.lock_with_timeout(Duration::from_millis(80)).unwrap();
    }

    #[test]
    fn prune_keeps_newest_and_shared_objects_and_rejects_zero() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();

        let shared = store.put_blob(b"shared content").unwrap();
        let only_old = store.put_blob(b"old only content").unwrap();
        let only_new = store.put_blob(b"new only content").unwrap();

        let now = Utc::now();
        store
            .save_history(&[
                Snapshot {
                    id: 1,
                    timestamp: now,
                    message: "s1".into(),
                    files: BTreeMap::from([
                        ("shared.txt".into(), shared.clone()),
                        ("old.txt".into(), only_old.clone()),
                    ]),
                },
                Snapshot {
                    id: 2,
                    timestamp: now,
                    message: "s2".into(),
                    files: BTreeMap::from([("shared.txt".into(), shared.clone())]),
                },
                Snapshot {
                    id: 3,
                    timestamp: now,
                    message: "s3".into(),
                    files: BTreeMap::from([
                        ("shared.txt".into(), shared.clone()),
                        ("new.txt".into(), only_new.clone()),
                    ]),
                },
            ])
            .unwrap();

        let fresh_tmp = objects_dir(dir.path()).join(".tmp-fresh-1-0");
        fs::write(&fresh_tmp, b"partial").unwrap();

        let err = store.prune(0, false).unwrap_err();
        assert!(err.to_string().contains("at least 1"));

        let dry = store.prune(2, true).unwrap();
        assert_eq!(dry.snapshots, 1);
        assert_eq!(dry.objects, 1);
        assert!(dry.freed_bytes > 0);
        assert_eq!(store.load_history().unwrap().len(), 3);
        assert!(objects_dir(dir.path()).join(&only_old).exists());

        let real = store.prune(2, false).unwrap();
        assert_eq!(real, dry);
        let kept = store.load_history().unwrap();
        assert_eq!(kept.iter().map(|s| s.id).collect::<Vec<_>>(), vec![2, 3]);
        assert!(!objects_dir(dir.path()).join(&only_old).exists());
        assert!(objects_dir(dir.path()).join(&shared).exists());
        assert!(objects_dir(dir.path()).join(&only_new).exists());
        assert!(fresh_tmp.exists());
    }

    #[test]
    fn stats_counts_objects_and_logical_size() {
        let dir = TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let data = vec![b'x'; 4096];
        let hash = store.put_blob(&data).unwrap();
        let now = Utc::now();

        store
            .save_history(&[
                Snapshot {
                    id: 1,
                    timestamp: now,
                    message: "s1".into(),
                    files: BTreeMap::from([
                        ("a.txt".into(), hash.clone()),
                        ("b.txt".into(), hash.clone()),
                    ]),
                },
                Snapshot {
                    id: 2,
                    timestamp: now,
                    message: "s2".into(),
                    files: BTreeMap::from([("a.txt".into(), hash)]),
                },
            ])
            .unwrap();

        let stats = store.stats().unwrap();
        assert_eq!(stats.snapshots, 2);
        assert_eq!(stats.latest_files, 1);
        assert_eq!(stats.objects, 1);
        assert!(stats.disk_bytes > 0);
        assert_eq!(stats.logical_bytes, 3 * 4096);
    }
}
