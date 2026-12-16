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
        files: BTreeMap<String, String>,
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
    let (old_side, new_side, paths) = load_sides(store, root, spec, file, to)?;
    let mut outputs = Vec::new();
    for path in paths {
        if same_hash(old_side.files(), new_side.files(), &path) {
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

#[derive(Debug, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub insertions: usize,
    pub deletions: usize,
    pub binary: bool,
}

pub fn run_stat(
    store: &Store,
    root: &Path,
    spec: &str,
    file: Option<&str>,
    to: Option<&str>,
) -> Result<Vec<String>> {
    let (old_side, new_side, paths) = load_sides(store, root, spec, file, to)?;
    let mut stats = Vec::new();
    for path in paths {
        if same_hash(old_side.files(), new_side.files(), &path) {
            continue;
        }
        let old_bytes = old_side.read(&path)?;
        let new_bytes = new_side.read(&path)?;
        if old_bytes == new_bytes {
            continue;
        }
        if is_binary(&old_bytes) || is_binary(&new_bytes) {
            stats.push(FileStat {
                path,
                insertions: 0,
                deletions: 0,
                binary: true,
            });
        } else {
            let old_str = std::str::from_utf8(&old_bytes).unwrap_or("");
            let new_str = std::str::from_utf8(&new_bytes).unwrap_or("");
            let (insertions, deletions) = line_counts(old_str, new_str);
            stats.push(FileStat {
                path,
                insertions,
                deletions,
                binary: false,
            });
        }
    }
    Ok(format_stat(&stats))
}

pub fn format_stat(stats: &[FileStat]) -> Vec<String> {
    const MAX_BAR: usize = 40;
    if stats.is_empty() {
        return Vec::new();
    }
    let width = stats.iter().map(|s| s.path.len()).max().unwrap_or(0);
    let mut lines = Vec::with_capacity(stats.len() + 1);
    let mut total_ins = 0;
    let mut total_del = 0;

    for s in stats {
        if s.binary {
            lines.push(format!("{:<width$} | binary", s.path));
            continue;
        }
        total_ins += s.insertions;
        total_del += s.deletions;
        let total = s.insertions + s.deletions;
        let (plus, minus) = scale_bar(s.insertions, s.deletions, MAX_BAR);
        let bar = format!(
            "{}{}",
            ui::green(&"+".repeat(plus)),
            ui::red(&"-".repeat(minus))
        );
        lines.push(format!("{:<width$} | {total} {bar}", s.path));
    }

    lines.push(format!(
        "{} changed, {}(+), {}(-)",
        ui::plural(stats.len(), "file"),
        ui::plural(total_ins, "insertion"),
        ui::plural(total_del, "deletion"),
    ));
    lines
}

fn scale_bar(insertions: usize, deletions: usize, max_width: usize) -> (usize, usize) {
    let total = insertions + deletions;
    if total <= max_width {
        return (insertions, deletions);
    }
    if insertions == 0 {
        return (0, max_width);
    }
    if deletions == 0 {
        return (max_width, 0);
    }
    let plus = ((insertions * max_width + total / 2) / total).clamp(1, max_width - 1);
    (plus, max_width - plus)
}

fn load_sides<'a>(
    store: &'a Store,
    root: &'a Path,
    spec: &str,
    file: Option<&str>,
    to: Option<&str>,
) -> Result<(Side<'a>, Side<'a>, Vec<String>)> {
    let history = store.load_history()?;
    let old_snap = snapshot::resolve_ref(&history, spec)?;
    let old_files = old_snap.files.clone();
    let old_side = Side::Snapshot {
        store,
        files: old_files,
    };

    let new_side = match to {
        Some(to_spec) => {
            let new_snap = snapshot::resolve_ref(&history, to_spec)?;
            Side::Snapshot {
                store,
                files: new_snap.files.clone(),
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
    Ok((old_side, new_side, paths))
}

fn same_hash(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>, path: &str) -> bool {
    matches!((old.get(path), new.get(path)), (Some(h1), Some(h2)) if h1 == h2)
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

    #[test]
    fn stat_scales_bar_and_formats_summary_without_color() {
        colored::control::set_override(false);
        let stats = vec![
            FileStat {
                path: "src/main.rs".into(),
                insertions: 6,
                deletions: 6,
                binary: false,
            },
            FileStat {
                path: "big.txt".into(),
                insertions: 99,
                deletions: 1,
                binary: false,
            },
            FileStat {
                path: "logo.png".into(),
                insertions: 0,
                deletions: 0,
                binary: true,
            },
        ];

        let lines = format_stat(&stats);
        assert_eq!(lines[0], "src/main.rs | 12 ++++++------");
        assert_eq!(lines[1], format!("big.txt     | 100 {}-", "+".repeat(39)));
        assert_eq!(lines[2], "logo.png    | binary");
        assert_eq!(
            lines[3],
            "3 files changed, 105 insertions(+), 7 deletions(-)"
        );
    }
}
