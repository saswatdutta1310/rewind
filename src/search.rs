use std::cmp::Reverse;
use std::collections::HashMap;

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::diff;
use crate::store::{Snapshot, Store};
use crate::ui;

const MAX_LINES_PER_VERSION: usize = 3;

#[derive(Debug, PartialEq, Eq)]
pub struct LineMatch {
    pub line_num: usize,
    pub text: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub path: String,
    pub min_id: u32,
    pub max_id: u32,
    pub timestamp: DateTime<Utc>,
    pub current: bool,
    pub lines: Vec<LineMatch>,
}

struct VersionEntry {
    path: String,
    hash: String,
    min_id: u32,
    max_id: u32,
    timestamp: DateTime<Utc>,
    current: bool,
}

pub fn run(
    store: &Store,
    history: &[Snapshot],
    query: &str,
    ignore_case: bool,
    limit: usize,
) -> Result<Vec<SearchMatch>> {
    if history.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    let versions = collect_versions(history);
    let needle = if ignore_case {
        query.to_lowercase()
    } else {
        query.to_string()
    };

    let mut blob_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut matches = Vec::new();

    for ver in versions {
        let text = match cached_text(store, &ver.hash, &mut blob_cache)? {
            Some(t) => t,
            None => continue,
        };

        let lines = find_matching_lines(text, &needle, ignore_case);
        if lines.is_empty() {
            continue;
        }

        matches.push(SearchMatch {
            path: ver.path,
            min_id: ver.min_id,
            max_id: ver.max_id,
            timestamp: ver.timestamp,
            current: ver.current,
            lines,
        });

        if matches.len() >= limit {
            break;
        }
    }

    Ok(matches)
}

pub fn format_match(m: &SearchMatch, now: DateTime<Utc>) -> String {
    let range = if m.min_id == m.max_id {
        format!("#{}", m.max_id)
    } else {
        format!("#{}-#{}", m.min_id, m.max_id)
    };
    let time = ui::relative_time(m.timestamp, now);
    let current_tag = if m.current {
        format!(" {}", ui::green("(current)"))
    } else {
        String::new()
    };
    let header = format!(
        "{}  {} ({time}){current_tag}",
        ui::bold(&m.path),
        ui::yellow(&range)
    );

    let mut out = vec![header];
    for line in &m.lines {
        out.push(format!(
            "  {}: {}",
            ui::dim(&line.line_num.to_string()),
            line.text
        ));
    }
    out.join("\n")
}

fn collect_versions(history: &[Snapshot]) -> Vec<VersionEntry> {
    let latest_files = &history[history.len() - 1].files;
    let mut by_key: HashMap<(String, String), VersionEntry> = HashMap::new();

    for snap in history {
        for (path, hash) in &snap.files {
            let key = (path.clone(), hash.clone());
            by_key
                .entry(key)
                .and_modify(|entry| {
                    entry.min_id = entry.min_id.min(snap.id);
                    if snap.id >= entry.max_id {
                        entry.max_id = snap.id;
                        entry.timestamp = snap.timestamp;
                    }
                })
                .or_insert_with(|| VersionEntry {
                    path: path.clone(),
                    hash: hash.clone(),
                    min_id: snap.id,
                    max_id: snap.id,
                    timestamp: snap.timestamp,
                    current: latest_files.get(path) == Some(hash),
                });
        }
    }

    let mut versions: Vec<VersionEntry> = by_key.into_values().collect();
    versions.sort_by(|a, b| (Reverse(a.max_id), &a.path).cmp(&(Reverse(b.max_id), &b.path)));
    versions
}

fn cached_text<'a>(
    store: &Store,
    hash: &str,
    cache: &'a mut HashMap<String, Option<String>>,
) -> Result<Option<&'a str>> {
    if !cache.contains_key(hash) {
        let bytes = store.get_blob(hash)?;
        let decoded = if diff::is_binary(&bytes) {
            None
        } else {
            String::from_utf8(bytes).ok()
        };
        cache.insert(hash.to_string(), decoded);
    }
    Ok(cache.get(hash).and_then(|opt| opt.as_deref()))
}

fn find_matching_lines(text: &str, needle: &str, ignore_case: bool) -> Vec<LineMatch> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            if ignore_case {
                line.to_lowercase().contains(needle)
            } else {
                line.contains(needle)
            }
        })
        .take(MAX_LINES_PER_VERSION)
        .map(|(idx, line)| LineMatch {
            line_num: idx + 1,
            text: line.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    use crate::snapshot;

    #[test]
    fn finds_removed_text_with_id_range_and_current_tag() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("auth.rs"), "fn login(user: &str) {}\n").unwrap();
        snapshot::create(&store, root, "s1").unwrap();

        fs::write(root.join("other.rs"), "fn helper() {}\n").unwrap();
        snapshot::create(&store, root, "s2").unwrap();

        fs::write(root.join("auth.rs"), "fn sign_in(user: &str) {}\n").unwrap();
        snapshot::create(&store, root, "s3").unwrap();

        let history = store.load_history().unwrap();
        let old_hits = run(&store, &history, "fn login", false, 20).unwrap();
        assert_eq!(old_hits.len(), 1);
        assert_eq!(old_hits[0].path, "auth.rs");
        assert_eq!(old_hits[0].min_id, 1);
        assert_eq!(old_hits[0].max_id, 2);
        assert!(!old_hits[0].current);
        assert_eq!(old_hits[0].lines[0].line_num, 1);

        let cur_hits = run(&store, &history, "fn sign_in", false, 20).unwrap();
        assert_eq!(cur_hits.len(), 1);
        assert!(cur_hits[0].current);
        assert_eq!(cur_hits[0].min_id, 3);
        assert_eq!(cur_hits[0].max_id, 3);
    }

    #[test]
    fn ignore_case_flag_matches_case_insensitively() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("readme.txt"), "Hello Rewind\n").unwrap();
        snapshot::create(&store, root, "s1").unwrap();
        let history = store.load_history().unwrap();

        assert!(
            run(&store, &history, "hello rewind", false, 20)
                .unwrap()
                .is_empty()
        );
        let hits = run(&store, &history, "hello rewind", true, 20).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn binary_files_are_skipped() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("data.bin"), b"secret\x00binary").unwrap();
        snapshot::create(&store, root, "s1").unwrap();
        let history = store.load_history().unwrap();

        let hits = run(&store, &history, "secret", false, 20).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn limit_caps_returned_results() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        fs::write(root.join("a.txt"), "needle\n").unwrap();
        fs::write(root.join("b.txt"), "needle\n").unwrap();
        fs::write(root.join("c.txt"), "needle\n").unwrap();
        snapshot::create(&store, root, "s1").unwrap();
        let history = store.load_history().unwrap();

        let hits = run(&store, &history, "needle", false, 2).unwrap();
        assert_eq!(hits.len(), 2);
    }
}
