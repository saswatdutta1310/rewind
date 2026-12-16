use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};

const ZSTD_LEVEL: i32 = 3;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn init(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let objects = objects_dir(&root);
        fs::create_dir_all(&objects)
            .with_context(|| format!("failed to create {}", objects.display()))?;
        Ok(Self { root })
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
        write_atomic(&objects_dir(&self.root), &dest, &hash, &compressed)?;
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

    fn object_path(&self, hash: &str) -> PathBuf {
        objects_dir(&self.root).join(hash)
    }
}

fn rewind_dir(root: &Path) -> PathBuf {
    root.join(".rewind")
}

fn objects_dir(root: &Path) -> PathBuf {
    rewind_dir(root).join("objects")
}

fn is_valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn write_atomic(dir: &Path, dest: &Path, hash: &str, data: &[u8]) -> Result<()> {
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{hash}-{pid}-{seq}"));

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
        if dest.exists() {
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
}
