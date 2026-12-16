use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

struct CmdResult {
    status_ok: bool,
    stdout: String,
    stderr: String,
}

fn run_rewind(dir: &Path, args: &[&str]) -> CmdResult {
    let output: Output = Command::new(env!("CARGO_BIN_EXE_rewind"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to run rewind binary");

    CmdResult {
        status_ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn assert_ok(dir: &Path, args: &[&str]) -> String {
    let res = run_rewind(dir, args);
    assert!(
        res.status_ok,
        "command {:?} failed:\nstdout: {}\nstderr: {}",
        args, res.stdout, res.stderr
    );
    res.stdout
}

fn assert_err(dir: &Path, args: &[&str]) -> String {
    let res = run_rewind(dir, args);
    assert!(
        !res.status_ok,
        "command {:?} unexpectedly succeeded:\nstdout: {}",
        args, res.stdout
    );
    res.stderr
}

fn extract_undo_id(stdout: &str) -> String {
    let marker = "(undo: rewind restore ";
    let start = stdout
        .find(marker)
        .expect("expected undo hint in restore output")
        + marker.len();
    let rest = &stdout[start..];
    let end = rest.find(')').expect("expected closing paren in undo hint");
    rest[..end].to_string()
}

#[test]
fn init_save_twice_edit_and_log_shows_three_snapshots() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("notes.txt"), "v1\n").unwrap();

    let init_out = assert_ok(root, &["init"]);
    assert!(init_out.contains("Initialized .rewind"));

    fs::write(root.join("notes.txt"), "v2\n").unwrap();
    let save1 = assert_ok(root, &["save", "second"]);
    assert!(save1.contains("Saved #2"));

    let save_noop = assert_ok(root, &["save"]);
    assert!(save_noop.contains("nothing changed since #2"));

    fs::write(root.join("notes.txt"), "v3\n").unwrap();
    let save2 = assert_ok(root, &["save", "third"]);
    assert!(save2.contains("Saved #3"));

    let log_out = assert_ok(root, &["log"]);
    let lines: Vec<&str> = log_out.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].contains("#3") && lines[0].contains("third"));
    assert!(lines[1].contains("#2") && lines[1].contains("second"));
    assert!(lines[2].contains("#1") && lines[2].contains("initial snapshot"));
}

#[test]
fn diff_working_tree_single_file_and_between_snapshots() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("a.txt"), "alpha\n").unwrap();
    fs::write(root.join("b.txt"), "beta\n").unwrap();

    assert_ok(root, &["init"]);

    fs::write(root.join("a.txt"), "alpha-2\n").unwrap();
    fs::write(root.join("b.txt"), "beta-2\n").unwrap();
    assert_ok(root, &["save", "edit both"]);

    fs::write(root.join("a.txt"), "alpha-3\n").unwrap();
    let wt_diff = assert_ok(root, &["diff", "2"]);
    assert!(wt_diff.contains("a.txt"));
    assert!(wt_diff.contains("-alpha-2"));
    assert!(wt_diff.contains("+alpha-3"));

    let single_diff = assert_ok(root, &["diff", "1", "a.txt"]);
    assert!(single_diff.contains("a.txt"));
    assert!(!single_diff.contains("b.txt"));

    let between = assert_ok(root, &["diff", "1", "--to", "2"]);
    assert!(between.contains("a.txt"));
    assert!(between.contains("b.txt"));
    assert!(between.contains("+alpha-2"));
    assert!(between.contains("+beta-2"));
}

#[test]
fn restore_single_whole_dry_run_and_undo() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("a.txt"), "a1\n").unwrap();
    fs::write(root.join("b.txt"), "b1\n").unwrap();
    assert_ok(root, &["init"]);

    fs::write(root.join("a.txt"), "a2\n").unwrap();
    fs::write(root.join("b.txt"), "b2\n").unwrap();
    fs::write(root.join("extra.txt"), "extra\n").unwrap();

    let dry = assert_ok(root, &["restore", "1", "--dry-run"]);
    assert!(dry.contains("Would restore"));
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a2\n");
    assert!(root.join("extra.txt").exists());

    assert_ok(root, &["restore", "1", "a.txt"]);
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a1\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b2\n");

    fs::write(root.join("a.txt"), "a3\n").unwrap();
    let whole = assert_ok(root, &["restore", "1"]);
    let undo_id = extract_undo_id(&whole);
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a1\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b1\n");
    assert!(!root.join("extra.txt").exists());

    assert_ok(root, &["restore", &undo_id]);
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a3\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b2\n");
    assert!(root.join("extra.txt").exists());
}

#[test]
fn commands_outside_initialised_folder_fail_with_hint() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    for args in [
        &["save"][..],
        &["log"][..],
        &["diff", "1"][..],
        &["restore", "1"][..],
    ] {
        let stderr = assert_err(root, args);
        assert!(
            stderr.contains("run: rewind init"),
            "missing init hint for {:?}: {stderr}",
            args
        );
    }
}

#[test]
fn ignored_folders_never_appear_in_snapshots() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "ignored\n").unwrap();
    fs::write(root.join("app.js"), "console.log(1);\n").unwrap();

    assert_ok(root, &["init"]);
    fs::write(root.join("node_modules/pkg/index.js"), "changed\n").unwrap();

    let save_out = assert_ok(root, &["save"]);
    assert!(save_out.contains("nothing changed"));

    let history = fs::read_to_string(root.join(".rewind/history.json")).unwrap();
    assert!(!history.contains("node_modules"));
    assert!(history.contains("app.js"));
}
