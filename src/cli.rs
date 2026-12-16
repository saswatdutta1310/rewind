use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};

use crate::diff;
use crate::run;
use crate::search;
use crate::snapshot::{self, Changes};
use crate::store::{Snapshot, Store, StoreStats};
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
        #[arg(long)]
        stat: bool,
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
    History {
        file: String,
    },
    Show {
        #[arg(value_name = "ref")]
        spec: String,
        file: String,
    },
    Prune {
        #[arg(long, value_name = "N")]
        keep_last: usize,
        #[arg(long)]
        dry_run: bool,
    },
    Stats,
    Completions {
        shell: Shell,
    },
}

pub fn run(cli: Cli) -> Result<()> {
    let root = std::env::current_dir().context("failed to determine current directory")?;
    match cli.command {
        Command::Init => cmd_init(&root),
        Command::Save { message } => cmd_save(&root, message.as_deref()),
        Command::Log { limit } => cmd_log(&root, limit),
        Command::Diff {
            spec,
            file,
            to,
            stat,
        } => cmd_diff(&root, &spec, file.as_deref(), to.as_deref(), stat),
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
        Command::History { file } => cmd_history(&root, &file),
        Command::Show { spec, file } => cmd_show(&root, &spec, &file),
        Command::Prune { keep_last, dry_run } => cmd_prune(&root, keep_last, dry_run),
        Command::Stats => cmd_stats(&root),
        Command::Completions { shell } => {
            generate_completions(shell, &mut std::io::stdout());
            Ok(())
        }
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

fn cmd_diff(
    root: &Path,
    spec: &str,
    file: Option<&str>,
    to: Option<&str>,
    stat: bool,
) -> Result<()> {
    let store = Store::open(root)?;
    let lines = if stat {
        diff::run_stat(&store, root, spec, file, to)?
    } else {
        diff::run(&store, root, spec, file, to)?
    };
    if lines.is_empty() {
        println!("no differences");
    } else {
        println!("{}", lines.join("\n"));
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

fn cmd_history(root: &Path, file: &str) -> Result<()> {
    let store = Store::open(root)?;
    let history = store.load_history()?;
    let rel = snapshot::normalize_rel(file);
    let lines = file_history_lines(&store, &history, &rel, Utc::now())?;
    if lines.is_empty() {
        println!("{rel} has no history");
    } else {
        println!("{}", lines.join("\n"));
    }
    Ok(())
}

fn file_history_lines(
    store: &Store,
    history: &[Snapshot],
    rel: &str,
    now: DateTime<Utc>,
) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut prev_hash: Option<&str> = None;

    for snap in history {
        let curr_hash = snap.files.get(rel).map(String::as_str);
        if curr_hash == prev_hash {
            continue;
        }
        let change = match (prev_hash, curr_hash) {
            (None, Some(_)) => String::from("added"),
            (Some(_), None) => String::from("deleted"),
            (Some(old_h), Some(new_h)) => {
                let old_bytes = store.get_blob(old_h)?;
                let new_bytes = store.get_blob(new_h)?;
                if diff::is_binary(&old_bytes) || diff::is_binary(&new_bytes) {
                    String::from("binary")
                } else {
                    let old_str = std::str::from_utf8(&old_bytes)?;
                    let new_str = std::str::from_utf8(&new_bytes)?;
                    let (ins, del) = diff::line_counts(old_str, new_str);
                    format!("+{ins} -{del}")
                }
            }
            (None, None) => continue,
        };
        let id = ui::yellow(&format!("#{}", snap.id));
        let time = ui::dim(&ui::relative_time(snap.timestamp, now));
        lines.push(format!("{id}  {time}  {change}  {}", snap.message));
        prev_hash = curr_hash;
    }

    lines.reverse();
    Ok(lines)
}

fn cmd_show(root: &Path, spec: &str, file: &str) -> Result<()> {
    let store = Store::open(root)?;
    let bytes = read_file_at(&store, spec, file)?;
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(&bytes)
        .context("failed to write to stdout")?;
    stdout.flush().context("failed to flush stdout")?;
    Ok(())
}

fn read_file_at(store: &Store, spec: &str, file: &str) -> Result<Vec<u8>> {
    let history = store.load_history()?;
    let snap = snapshot::resolve_ref(&history, spec)?;
    let rel = snapshot::normalize_rel(file);
    let hash = snap
        .files
        .get(&rel)
        .with_context(|| format!("{rel} not found in #{}", snap.id))?;
    if hash.is_empty() {
        bail!("{rel} not found in #{}", snap.id);
    }
    store.get_blob(hash)
}

fn cmd_prune(root: &Path, keep_last: usize, dry_run: bool) -> Result<()> {
    let store = Store::open(root)?;
    let outcome = store.prune(keep_last, dry_run)?;
    if outcome.snapshots == 0 && outcome.objects == 0 {
        println!("nothing to prune");
        return Ok(());
    }
    let summary = format!(
        "{} and {}, freed {}",
        ui::plural(outcome.snapshots, "snapshot"),
        ui::plural(outcome.objects, "object"),
        ui::human_size(outcome.freed_bytes),
    );
    if dry_run {
        println!("would remove {summary}");
    } else {
        println!("Removed {summary}");
    }
    Ok(())
}

fn cmd_stats(root: &Path) -> Result<()> {
    let store = Store::open(root)?;
    let stats = store.stats()?;
    println!("{}", format_stats(&stats));
    Ok(())
}

pub fn format_stats(stats: &StoreStats) -> String {
    let full = if stats.disk_bytes > 0 {
        let ratio = stats.logical_bytes as f64 / stats.disk_bytes as f64;
        if ratio >= 1.1 {
            format!(
                "{} as full copies ({ratio:.1}x smaller)",
                ui::human_size(stats.logical_bytes)
            )
        } else {
            format!("{} as full copies", ui::human_size(stats.logical_bytes))
        }
    } else {
        format!("{} as full copies", ui::human_size(stats.logical_bytes))
    };

    format!(
        "{} | {} | {} | history {} on disk | {full}",
        ui::plural(stats.snapshots, "snapshot"),
        ui::plural(stats.latest_files, "file"),
        ui::plural(stats.objects, "object"),
        ui::human_size(stats.disk_bytes),
    )
}

fn generate_completions(shell: Shell, out: &mut dyn Write) {
    let mut cmd = Cli::command();
    generate(shell, &mut cmd, "rewind", out);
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

    #[test]
    fn file_history_tracks_add_edit_and_delete() {
        colored::control::set_override(false);
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let h1 = store.put_blob(b"one\ntwo\n").unwrap();
        let h2 = store.put_blob(b"one\nTWO\nthree\n").unwrap();

        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let history = vec![
            Snapshot {
                id: 1,
                timestamp: now - chrono::Duration::days(3),
                message: "create".into(),
                files: BTreeMap::from([(String::from("a.txt"), h1)]),
            },
            Snapshot {
                id: 2,
                timestamp: now - chrono::Duration::hours(2),
                message: "edit".into(),
                files: BTreeMap::from([(String::from("a.txt"), h2)]),
            },
            Snapshot {
                id: 3,
                timestamp: now - chrono::Duration::minutes(5),
                message: "remove".into(),
                files: BTreeMap::new(),
            },
        ];

        let lines = file_history_lines(&store, &history, "a.txt", now).unwrap();
        assert_eq!(
            lines,
            vec![
                "#3  5m ago  deleted  remove",
                "#2  2h ago  +2 -1  edit",
                "#1  3d ago  added  create",
            ]
        );
        assert!(
            file_history_lines(&store, &history, "missing.txt", now)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn show_returns_exact_bytes_and_errors_when_missing() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Store::init(dir.path()).unwrap();
        let raw = b"\x00\xffno-newline";
        let hash = store.put_blob(raw).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let history = vec![Snapshot {
            id: 1,
            timestamp: now,
            message: "bin".into(),
            files: BTreeMap::from([(String::from("dir/bin.dat"), hash)]),
        }];
        store.save_history(&history).unwrap();

        assert_eq!(read_file_at(&store, "1", "./dir\\bin.dat").unwrap(), raw);
        assert!(read_file_at(&store, "1", "missing.txt").is_err());
        assert!(read_file_at(&store, "99", "dir/bin.dat").is_err());
    }

    #[test]
    fn formats_stats_sizes_and_ratio() {
        let with_ratio = StoreStats {
            snapshots: 12,
            latest_files: 340,
            objects: 85,
            disk_bytes: 4_300_000,
            logical_bytes: 64_800_000,
        };
        assert_eq!(
            format_stats(&with_ratio),
            "12 snapshots | 340 files | 85 objects | history 4.1 MB on disk | 61.8 MB as full copies (15.1x smaller)"
        );

        let small_ratio = StoreStats {
            snapshots: 1,
            latest_files: 1,
            objects: 1,
            disk_bytes: 1000,
            logical_bytes: 1050,
        };
        assert_eq!(
            format_stats(&small_ratio),
            "1 snapshot | 1 file | 1 object | history 1000 B on disk | 1.0 KB as full copies"
        );

        let zero_disk = StoreStats::default();
        assert_eq!(
            format_stats(&zero_disk),
            "0 snapshots | 0 files | 0 objects | history 0 B on disk | 0 B as full copies"
        );
    }

    #[test]
    fn generates_non_empty_completions_for_every_shell() {
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Elvish,
        ] {
            let mut buf = Vec::new();
            generate_completions(shell, &mut buf);
            let script = String::from_utf8(buf).unwrap();
            assert!(!script.is_empty(), "empty completion for {shell:?}");
            assert!(
                script.contains("rewind"),
                "missing 'rewind' in completion for {shell:?}"
            );
        }
    }
}
