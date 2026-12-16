use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::snapshot::{self, Changes};
use crate::store::Store;
use crate::ui;

const MAX_DISPLAY_CHANGES: usize = 10;

pub fn execute(store: &Store, root: &Path, command: &[String]) -> Result<i32> {
    let cmd_str = command.join(" ");
    let before_created = snapshot::create(store, root, &format!("before: {cmd_str}"))?;
    for item in &before_created.skipped {
        eprintln!("skipped: {item}");
    }

    let before_snap = match before_created.snapshot {
        Some(snap) => snap,
        None => store
            .load_history()?
            .pop()
            .context("history is empty after snapshot")?,
    };
    eprintln!("rewind: saved #{}, running: {cmd_str}", before_snap.id);

    let start = Instant::now();
    let status = run_child(&command[0], &command[1..], root)?;
    let elapsed = start.elapsed();
    let exit_code = status.code().unwrap_or(1);

    let after_scan = snapshot::scan(root, None)?;
    let changes = snapshot::compare(&before_snap.files, &after_scan.files);
    if !changes.is_empty() {
        let _ = snapshot::create(store, root, &format!("after: {cmd_str}"))?;
    }

    eprintln!(
        "{}",
        format_summary(elapsed, exit_code, &changes, before_snap.id)
    );
    ui::print_changes(&changes, MAX_DISPLAY_CHANGES);
    Ok(exit_code)
}

pub fn format_summary(
    elapsed: Duration,
    exit_code: i32,
    changes: &Changes,
    undo_id: u32,
) -> String {
    format!(
        "rewind: finished in {:.1}s, exit {} | {} changed (+{} ~{} -{}) | undo: rewind restore {}",
        elapsed.as_secs_f64(),
        exit_code,
        ui::plural(changes.total(), "file"),
        changes.added.len(),
        changes.modified.len(),
        changes.deleted.len(),
        undo_id,
    )
}

fn run_child(program: &str, args: &[String], root: &Path) -> Result<ExitStatus> {
    match spawn_direct(program, args, root) {
        Ok(status) => Ok(status),
        #[cfg(windows)]
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                && has_windows_batch_shim(program, root) =>
        {
            let mut cmd_args = Vec::with_capacity(args.len() + 2);
            cmd_args.push("/C".to_string());
            cmd_args.push(program.to_string());
            cmd_args.extend(args.iter().cloned());
            spawn_direct("cmd", &cmd_args, root)
                .with_context(|| format!("failed to start {program}"))
        }
        Err(err) => Err(err).with_context(|| format!("failed to start {program}")),
    }
}

#[cfg(windows)]
fn has_windows_batch_shim(program: &str, root: &Path) -> bool {
    let has_batch_ext = |p: &Path| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
            && p.is_file()
    };

    let prog_path = Path::new(program);
    if program.contains('/') || program.contains('\\') {
        let candidate = if prog_path.is_absolute() {
            prog_path.to_path_buf()
        } else {
            root.join(prog_path)
        };
        return has_batch_ext(&candidate)
            || candidate.with_extension("cmd").is_file()
            || candidate.with_extension("bat").is_file();
    }

    let check_dir = |dir: &Path| {
        dir.join(format!("{program}.cmd")).is_file() || dir.join(format!("{program}.bat")).is_file()
    };
    if check_dir(root) {
        return true;
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| check_dir(&dir)))
}

fn spawn_direct(program: &str, args: &[String], root: &Path) -> std::io::Result<ExitStatus> {
    Command::new(program)
        .args(args)
        .current_dir(root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn formats_summary_line() {
        let changes = Changes {
            added: vec!["a".into(), "b".into(), "c".into()],
            modified: vec!["m".into(); 8],
            deleted: vec!["d".into()],
        };
        let summary = format_summary(Duration::from_millis(4200), 0, &changes, 14);
        assert_eq!(
            summary,
            "rewind: finished in 4.2s, exit 0 | 12 files changed (+3 ~8 -1) | undo: rewind restore 14"
        );
    }

    #[test]
    fn propagates_exit_code_and_records_after_snapshot() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();
        fs::write(root.join("a.txt"), b"init").unwrap();

        #[cfg(unix)]
        let cmd = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo updated > a.txt; exit 3".to_string(),
        ];
        #[cfg(windows)]
        let cmd = vec![
            "cmd".to_string(),
            "/C".to_string(),
            "echo updated> a.txt & exit 3".to_string(),
        ];

        let code = execute(&store, root, &cmd).unwrap();
        assert_eq!(code, 3);

        let history = store.load_history().unwrap();
        assert_eq!(history.len(), 2);
        assert!(history[0].message.starts_with("before: "));
        assert!(history[1].message.starts_with("after: "));
    }

    #[test]
    fn missing_program_returns_error_naming_program() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();

        let cmd = vec!["rewind-nonexistent-binary-12345".to_string()];
        let err = execute(&store, root, &cmd).unwrap_err();
        assert!(err.to_string().contains("rewind-nonexistent-binary-12345"));
    }
}
