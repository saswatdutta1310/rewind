use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use similar::{ChangeTag, TextDiff};

use crate::snapshot;
use crate::store::Store;
use crate::ui;

const BINARY_PREFIX_LEN: usize = 8192;

pub fn diff_text(old: &str, new: &str, path: &str) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("--- a/{path}"), &format!("+++ b/{path}"))
        .to_string()
}

pub fn line_counts(old: &str, new: &str) -> (usize, usize) {
    let mut inserted = 0;
    let mut deleted = 0;
    for change in TextDiff::from_lines(old, new).iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => inserted += 1,
            ChangeTag::Delete => deleted += 1,
            ChangeTag::Equal => {}
        }
    }
    (inserted, deleted)
}

pub fn is_binary(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(BINARY_PREFIX_LEN)];
    prefix.contains(&0) || std::str::from_utf8(bytes).is_err()
}

pub fn colorize(diff: &str) -> String {
    diff.lines()
        .map(colorize_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn colorize_line(line: &str) -> String {
    if line.starts_with("--- ") || line.starts_with("+++ ") {
        ui::bold(line)
    } else if line.starts_with("@@") {
        ui::cyan(line)
    } else if line.starts_with('+') {
        ui::green(line)
    } else if line.starts_with('-') {
        ui::red(line)
    } else {
        line.to_string()
    }
}

pub fn format_file_diff(old: &[u8], new: &[u8], path: &str) -> Option<String> {
    if old == new {
        return None;
    }
    if is_binary(old) || is_binary(new) {
        return Some(format!("Binary file {path} differs"));
    }
    let old_str = std::str::from_utf8(old).ok()?;
    let new_str = std::str::from_utf8(new).ok()?;
    let raw = diff_text(old_str, new_str, path);
    if raw.is_empty() {
        None
    } else {
        Some(colorize(&raw))
    }
}

enum Side<'a> {
    Snapshot {
        store: &'a Store,
        files: &'a BTreeMap<String, String>,
    },
    WorkingTree {
        root: &'a Path,
        files: BTreeMap<String, String>,
    },
}

impl Side<'_> {
    fn files(&self) -> &BTreeMap<String, String> {
        match self {
            Side::Snapshot { files, .. } => files,
            Side::WorkingTree { files, .. } => files,
        }
    }

    fn read(&self, rel: &str) -> Result<Vec<u8>> {
        match self {
            Side::Snapshot { store, files } => match files.get(rel) {
                Some(hash) => store.get_blob(hash),
                None => Ok(Vec::new()),
            },
            Side::WorkingTree { root, files } => {
                if !files.contains_key(rel) {
                    return Ok(Vec::new());
                }
                let path = root.join(rel);
                fs::read(&path).with_context(|| format!("failed to read {}", path.display()))
            }
        }
    }
}

pub fn run(
    store: &Store,
    root: &Path,
    spec: &str,
    file: Option<&str>,
    to: Option<&str>,
) -> Result<Vec<String>> {
    let history = store.load_history()?;
    let old_snap = snapshot::resolve_ref(&history, spec)?;
    let old_side = Side::Snapshot {
        store,
        files: &old_snap.files,
    };

    let new_side = match to {
        Some(to_spec) => {
            let new_snap = snapshot::resolve_ref(&history, to_spec)?;
            Side::Snapshot {
                store,
                files: &new_snap.files,
            }
        }
        None => {
            let scan = snapshot::scan(root, None)?;
            Side::WorkingTree {
                root,
                files: scan.files,
            }
        }
    };

    let paths = collect_paths(old_side.files(), new_side.files(), file);
    let mut outputs = Vec::new();
    for path in paths {
        if let (Some(h1), Some(h2)) = (old_side.files().get(&path), new_side.files().get(&path))
            && h1 == h2
        {
            continue;
        }
        let old_bytes = old_side.read(&path)?;
        let new_bytes = new_side.read(&path)?;
        if let Some(rendered) = format_file_diff(&old_bytes, &new_bytes, &path) {
            outputs.push(rendered);
        }
    }
    Ok(outputs)
}

fn collect_paths(
    old: &BTreeMap<String, String>,
    new: &BTreeMap<String, String>,
    file: Option<&str>,
) -> Vec<String> {
    if let Some(arg) = file {
        return vec![snapshot::normalize_rel(arg)];
    }
    let changes = snapshot::compare(old, new);
    let mut all = BTreeSet::new();
    all.extend(changes.added);
    all.extend(changes.modified);
    all.extend(changes.deleted);
    all.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_text_without_colors() {
        colored::control::set_override(false);
        let old = "one\ntwo\nthree\n";
        let new = "one\nTWO\nthree\n";
        let raw = diff_text(old, new, "src/lib.rs");
        assert!(raw.contains("--- a/src/lib.rs\n"));
        assert!(raw.contains("+++ b/src/lib.rs\n"));
        assert!(raw.contains("-two\n"));
        assert!(raw.contains("+TWO\n"));
        assert_eq!(colorize(&raw), raw.trim_end_matches('\n'));
    }

    #[test]
    fn detects_binary_content() {
        assert!(!is_binary(b"hello world\n"));
        assert!(is_binary(b"abc\0def"));
        assert!(is_binary(&[0xff, 0xfe, 0xfd]));

        let mut nul_after_8k = vec![b'a'; 8192];
        nul_after_8k.push(0);
        assert!(!is_binary(&nul_after_8k));

        assert_eq!(
            format_file_diff(b"text", b"bin\0", "img.png").as_deref(),
            Some("Binary file img.png differs")
        );
    }

    #[test]
    fn handles_added_and_deleted_files() {
        colored::control::set_override(false);
        let added = format_file_diff(b"", b"hello\n", "new.txt").unwrap();
        assert!(added.contains("--- a/new.txt"));
        assert!(added.contains("+++ b/new.txt"));
        assert!(added.contains("+hello"));

        let deleted = format_file_diff(b"bye\n", b"", "old.txt").unwrap();
        assert!(deleted.contains("--- a/old.txt"));
        assert!(deleted.contains("+++ b/old.txt"));
        assert!(deleted.contains("-bye"));
    }

    #[test]
    fn counts_inserted_and_deleted_lines() {
        assert_eq!(line_counts("a\nb\nc\n", "a\nb\nc\n"), (0, 0));
        assert_eq!(line_counts("a\nb\nc\n", "a\nx\ny\nc\n"), (2, 1));
        assert_eq!(line_counts("", "one\ntwo\n"), (2, 0));
    }
}
