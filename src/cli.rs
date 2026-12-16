use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};

use crate::diff;
use crate::run;
use crate::search;
use crate::snapshot::{self, Changes};
use crate::store::{Snapshot, Store};
use crate::ui;
use crate::watcher;

#[derive(Parser)]
#[command(name = "rewind", version, about = "Ctrl+Z for your project folder")]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Init,
    Save {
        message: Option<String>,
    },
    Log {
        #[arg(short = 'n', long)]
        limit: Option<usize>,
    },
    Diff {
        #[arg(value_name = "ref")]
        spec: String,
        file: Option<String>,
        #[arg(long, value_name = "ref")]
        to: Option<String>,
    },
    Restore {
        #[arg(value_name = "ref")]
        spec: String,
        file: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    Watch,
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    Status,
    Grep {
        text: String,
        #[arg(short = 'i', long)]
        ignore_case: bool,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

pub fn run(cli: Cli) -> Result<()> {
    let root = std::env::current_dir().context("failed to determine current directory")?;
    match cli.command {
        Command::Init => cmd_init(&root),
        Command::Save { message } => cmd_save(&root, message.as_deref()),
        Command::Log { limit } => cmd_log(&root, limit),
        Command::Diff { spec, file, to } => cmd_diff(&root, &spec, file.as_deref(), to.as_deref()),
        Command::Restore {
            spec,
            file,
            dry_run,
        } => cmd_restore(&root, &spec, file.as_deref(), dry_run),
        Command::Watch => cmd_watch(&root),
        Command::Run { command } => cmd_run(&root, &command),
        Command::Status => cmd_status(&root),
        Command::Grep {
            text,
            ignore_case,
            limit,
        } => cmd_grep(&root, &text, ignore_case, limit),
    }
}

fn cmd_init(root: &Path) -> Result<()> {
    if root.join(".rewind").exists() {
        println!("already initialized");
        return Ok(());
    }

    let store = Store::init(root)?;
    snapshot::write_default_ignore(root)?;
    let created = snapshot::create(&store, root, "initial snapshot")?;
    print_skipped(&created.skipped);

    let count = created.snapshot.as_ref().map_or(0, |s| s.files.len());
    println!(
        "Initialized .rewind (tracking {})",
        ui::plural(count, "file")
    );
    Ok(())
}

fn cmd_save(root: &Path, message: Option<&str>) -> Result<()> {
    let store = Store::open(root)?;
    let history = store.load_history()?;
    let msg = message.unwrap_or("manual save");
    let created = snapshot::create(&store, root, msg)?;
    print_skipped(&created.skipped);

    match created.snapshot {
        None => {
            let last_id = history.last().map_or(0, |s| s.id);
            println!("nothing changed since #{last_id}");
        }
        Some(snap) => {
            let empty = BTreeMap::new();
            let prev_files = history.last().map_or(&empty, |s| &s.files);
            let changes = snapshot::compare(prev_files, &snap.files);
            println!("{}", format_save_line(&snap, &changes));
        }
    }
    Ok(())
}

fn cmd_log(root: &Path, limit: Option<usize>) -> Result<()> {
    let store = Store::open(root)?;
    let history = store.load_history()?;
    if history.is_empty() {
        println!("no snapshots yet");
        return Ok(());
    }

    let now = Utc::now();
    let max_items = limit.unwrap_or(usize::MAX);
    for (idx, snap) in history.iter().enumerate().rev().take(max_items) {
        let changed = if idx == 0 {
            snap.files.len()
        } else {
            snapshot::compare(&history[idx - 1].files, &snap.files).total()
        };
        println!("{}", format_log_line(snap, changed, now));
    }
    Ok(())
}

fn cmd_diff(root: &Path, spec: &str, file: Option<&str>, to: Option<&str>) -> Result<()> {
    let store = Store::open(root)?;
    let diffs = diff::run(&store, root, spec, file, to)?;
    if diffs.is_empty() {
        println!("no differences");
    } else {
        println!("{}", diffs.join("\n"));
    }
    Ok(())
}

fn cmd_restore(root: &Path, spec: &str, file: Option<&str>, dry_run: bool) -> Result<()> {
    let store = Store::open(root)?;
    let outcome = snapshot::restore(&store, root, spec, file, dry_run)?;
    print_skipped(&outcome.skipped);

    if dry_run {
        if outcome.changes.is_empty() {
            println!("nothing would change");
            return Ok(());
        }
        for path in &outcome.changes.added {
            println!("{} {path}", ui::green("+"));
        }
        for path in &outcome.changes.modified {
            println!("{} {path}", ui::yellow("~"));
        }
        for path in &outcome.changes.deleted {
            println!("{} {path}", ui::red("-"));
        }
        println!(
            "Would restore {}, remove {}",
            ui::plural(outcome.restored, "file"),
            outcome.removed
        );
        return Ok(());
    }

    let summary = format!(
        "Restored {}, removed {}",
        ui::plural(outcome.restored, "file"),
        outcome.removed
    );
    match outcome.safety_id {
        Some(id) => println!("{summary} (undo: rewind restore {id})"),
        None => println!("{summary}"),
    }
    Ok(())
}

fn cmd_watch(root: &Path) -> Result<()> {
    let store = Store::open(root)?;
    watcher::watch(&store, root)
}

fn cmd_run(root: &Path, command: &[String]) -> Result<()> {
    let store = Store::open(root)?;
    let code = run::execute(&store, root, command)?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn cmd_status(root: &Path) -> Result<()> {
    let store = Store::open(root)?;
    let history = store.load_history()?;
    let Some(latest) = history.last() else {
        println!("no snapshots yet");
        return Ok(());
    };

    let scan = snapshot::scan(root, None)?;
    print_skipped(&scan.skipped);
    let changes = snapshot::compare(&latest.files, &scan.files);
    println!("{}", format_status_header(latest, &changes, Utc::now()));
    if !changes.is_empty() {
        ui::print_changes(&changes, usize::MAX);
    }
    Ok(())
}

fn cmd_grep(root: &Path, text: &str, ignore_case: bool, limit: usize) -> Result<()> {
    let store = Store::open(root)?;
    let history = store.load_history()?;
    let matches = search::run(&store, &history, text, ignore_case, limit)?;
    if matches.is_empty() {
        println!("no matches in {}", ui::plural(history.len(), "snapshot"));
        return Ok(());
    }
    let now = Utc::now();
    let blocks: Vec<String> = matches
        .iter()
        .map(|m| search::format_match(m, now))
        .collect();
    println!("{}", blocks.join("\n"));
    Ok(())
}

fn print_skipped(skipped: &[String]) {
    for item in skipped {
        eprintln!("skipped: {item}");
    }
}

pub fn format_save_line(snap: &Snapshot, changes: &Changes) -> String {
    format!(
        "Saved #{} \"{}\" ({} changed: +{} ~{} -{})",
        snap.id,
        snap.message,
        ui::plural(changes.total(), "file"),
        changes.added.len(),
        changes.modified.len(),
        changes.deleted.len(),
    )
}

pub fn format_log_line(snap: &Snapshot, changed_files: usize, now: DateTime<Utc>) -> String {
    let id = ui::yellow(&format!("#{}", snap.id));
    let time = ui::dim(&ui::relative_time(snap.timestamp, now));
    let count = ui::plural(changed_files, "file");
    format!("{id}  {time}  {}  ({count} changed)", snap.message)
}

pub fn format_status_header(snap: &Snapshot, changes: &Changes, now: DateTime<Utc>) -> String {
    if changes.is_empty() {
        format!("clean, matches #{}", snap.id)
    } else {
        format!(
            "On #{} ({})",
            snap.id,
            ui::relative_time(snap.timestamp, now)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sample_snapshot(id: u32, message: &str, timestamp: DateTime<Utc>) -> Snapshot {
        Snapshot {
            id,
            timestamp,
            message: message.to_string(),
            files: BTreeMap::new(),
        }
    }

    #[test]
    fn formats_save_summary_line() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let snap = sample_snapshot(3, "message", now);
        let changes = Changes {
            added: vec!["a.txt".into()],
            modified: vec!["b.txt".into()],
            deleted: Vec::new(),
        };
        assert_eq!(
            format_save_line(&snap, &changes),
            "Saved #3 \"message\" (2 files changed: +1 ~1 -0)"
        );
    }

    #[test]
    fn formats_save_summary_singular() {
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let snap = sample_snapshot(1, "initial snapshot", now);
        let changes = Changes {
            added: vec!["main.rs".into()],
            modified: Vec::new(),
            deleted: Vec::new(),
        };
        assert_eq!(
            format_save_line(&snap, &changes),
            "Saved #1 \"initial snapshot\" (1 file changed: +1 ~0 -0)"
        );
    }

    #[test]
    fn formats_log_entry_without_color() {
        colored::control::set_override(false);
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let then = now - chrono::Duration::minutes(5);
        let snap = sample_snapshot(2, "add cli", then);
        assert_eq!(
            format_log_line(&snap, 3, now),
            "#2  5m ago  add cli  (3 files changed)"
        );
    }

    #[test]
    fn formats_status_clean_and_dirty() {
        colored::control::set_override(false);
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let then = now - chrono::Duration::minutes(5);
        let snap = sample_snapshot(12, "work", then);

        let empty = Changes::default();
        assert_eq!(
            format_status_header(&snap, &empty, now),
            "clean, matches #12"
        );

        let dirty = Changes {
            added: vec!["new.rs".into()],
            modified: vec!["main.rs".into()],
            deleted: vec!["old.rs".into()],
        };
        assert_eq!(format_status_header(&snap, &dirty, now), "On #12 (5m ago)");
        assert_eq!(
            ui::format_changes(&dirty, usize::MAX),
            vec!["+ new.rs", "~ main.rs", "- old.rs"]
        );
    }
}
