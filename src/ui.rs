use chrono::{DateTime, Utc};
use colored::Colorize;
use std::io::IsTerminal;

use crate::snapshot::Changes;

pub fn init() {
    #[cfg(windows)]
    let _ = colored::control::set_virtual_terminal(true);

    if !std::io::stdout().is_terminal() || std::env::var_os("NO_COLOR").is_some() {
        colored::control::set_override(false);
    }
}

#[allow(dead_code)]
pub fn green(s: &str) -> String {
    s.green().to_string()
}

#[allow(dead_code)]
pub fn red(s: &str) -> String {
    s.red().to_string()
}

#[allow(dead_code)]
pub fn yellow(s: &str) -> String {
    s.yellow().to_string()
}

#[allow(dead_code)]
pub fn dim(s: &str) -> String {
    s.dimmed().to_string()
}

#[allow(dead_code)]
pub fn bold(s: &str) -> String {
    s.bold().to_string()
}

pub fn cyan(s: &str) -> String {
    s.cyan().to_string()
}

#[allow(dead_code)]
pub fn relative_time(then: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - then).num_seconds().max(0);
    if secs < 45 {
        return String::from("just now");
    }
    if secs < 3600 {
        let mins = (secs / 60).max(1);
        return format!("{mins}m ago");
    }
    if secs < 86_400 {
        let hours = secs / 3600;
        return format!("{hours}h ago");
    }
    let days = secs / 86_400;
    if days < 7 {
        return format!("{days}d ago");
    }
    if days < 60 {
        let weeks = days / 7;
        return format!("{weeks}w ago");
    }
    then.format("%Y-%m-%d").to_string()
}

#[allow(dead_code)]
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

pub fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

pub fn format_changes(changes: &Changes, max: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let total = changes.total();
    let entries = changes
        .added
        .iter()
        .map(|p| green(&format!("+ {p}")))
        .chain(changes.modified.iter().map(|p| yellow(&format!("~ {p}"))))
        .chain(changes.deleted.iter().map(|p| red(&format!("- {p}"))));

    for line in entries.take(max) {
        lines.push(line);
    }
    if total > max {
        lines.push(dim(&format!("... and {} more", total - max)));
    }
    lines
}

pub fn print_changes(changes: &Changes, max: usize) {
    for line in format_changes(changes, max) {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::{Changes, human_size, plural, relative_time};
    use chrono::{TimeZone, Utc};

    #[test]
    fn formats_relative_time() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();

        assert_eq!(relative_time(now, now), "just now");
        assert_eq!(
            relative_time(now - chrono::Duration::seconds(44), now),
            "just now"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::seconds(45), now),
            "1m ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::minutes(5), now),
            "5m ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::hours(3), now),
            "3h ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::days(2), now),
            "2d ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::days(21), now),
            "3w ago"
        );
        assert_eq!(
            relative_time(now - chrono::Duration::days(60), now),
            "2026-04-16"
        );
        assert_eq!(
            relative_time(now + chrono::Duration::seconds(10), now),
            "just now"
        );
    }

    #[test]
    fn formats_human_size() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(19_293_798), "18.4 MB");
        assert_eq!(human_size(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn formats_plural() {
        assert_eq!(plural(0, "file"), "0 files");
        assert_eq!(plural(1, "file"), "1 file");
        assert_eq!(plural(3, "file"), "3 files");
    }

    #[test]
    fn formats_and_truncates_changes() {
        colored::control::set_override(false);
        let changes = Changes {
            added: vec!["a.txt".into(), "b.txt".into()],
            modified: vec!["c.txt".into()],
            deleted: vec!["d.txt".into()],
        };
        let lines = super::format_changes(&changes, 2);
        assert_eq!(lines, vec!["+ a.txt", "+ b.txt", "... and 2 more"]);
    }
}
