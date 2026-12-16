use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path};

use anyhow::{Context, Result};
use ignore::WalkBuilder;

use crate::store::Store;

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
}
