# rewind

Ctrl+Z for your project folder.

Git requires deliberate staging and commits, so uncommitted edits between commits are easy to lose. `rewind` records snapshots of your project folder automatically or on demand without changing your Git history.

## Quick start

```sh
rewind init
rewind run -- <command>
rewind restore <id>
```

## Install

Download a prebuilt archive (`tar.gz` on Linux/macOS, `zip` on Windows) from [GitHub Releases](https://github.com/saswatdutta1310/rewind/releases), extract the `rewind` binary, and place it on your `PATH`.

Or install from a local clone:

```sh
cargo install --path .
```

Or build from source:

```sh
git clone https://github.com/saswatdutta1310/rewind.git
cd rewind
cargo build --release --locked
```

The compiled binary is at `target/release/rewind` (`target\release\rewind.exe` on Windows).

## Run a command, then undo it

`rewind run -- <command>` saves a snapshot before running the command, forwards the command's output and exit code, and saves an `after:` snapshot if files changed.

```sh
$ rewind init
Initialized .rewind (tracking 3 files)

$ rewind run -- sh -c 'echo "fn main() {}" > main.rs && echo "extra" > temp.txt'
rewind: saved #1, running: sh -c echo "fn main() {}" > main.rs && echo "extra" > temp.txt
rewind: finished in 0.0s, exit 0 | 2 files changed (+1 ~1 -0) | undo: rewind restore 1
+ temp.txt
~ main.rs

$ rewind restore 1
Restored 1 file, removed 1 (undo: rewind restore 3)
```

## Find deleted code

Search across every snapshot (and the current working tree) with `grep`:

```sh
$ rewind grep parse_config
main.rs  #1 (just now)
  1: fn parse_config() -> bool { true }
```

Use `-i` for case-insensitive matching and `--limit <N>` to change the maximum number of results (default 20).

## Snapshot references

Commands that take `<ref>` (`diff`, `restore`, `show`) accept:

- `<id>` or `#<id>` — a specific snapshot number (for example `1` or `#1`)
- `@` — the latest snapshot
- `@~N` — `N` snapshots before the latest (for example `@~1`)

## Commands

### `status`

Show uncommitted changes in the working tree compared to the latest snapshot:

```sh
$ rewind status
On #2 (just now)
~ notes.txt
```

### `diff --stat`

Summarize line insertions and deletions per file instead of printing full hunks:

```sh
$ rewind diff 1 --to 2 --stat
main.rs  | 3 +--
temp.txt | 1 +
2 files changed, 2 insertions(+), 2 deletions(-)
```

### `history`

List snapshots where a given file was added, modified, or deleted:

```sh
$ rewind history main.rs
#2  just now  +1 -2  after: sh -c echo "fn main() {}" > main.rs && echo "extra" > temp.txt
#1  just now  added  initial snapshot
```

### `show`

Write the exact bytes of a file at a given snapshot to stdout (binary-safe, with no added newline):

```sh
$ rewind show 1 main.rs
fn parse_config() -> bool { true }
fn main() { println!("ok"); }
```

### `stats`

Report snapshot count, tracked files, stored objects, disk usage, and logical size:

```sh
$ rewind stats
3 snapshots | 4 files | 6 objects | history 248 B on disk | 454 B as full copies (1.8x smaller)
```

### `prune`

Keep the `N` newest snapshots and delete unreferenced objects (use `--dry-run` to preview):

```sh
$ rewind prune --keep-last 2 --dry-run
would remove 1 snapshot and 1 object, freed 74 B

$ rewind prune --keep-last 2
Removed 1 snapshot and 1 object, freed 74 B
```

### `completions`

Generate shell completions for `bash`, `elvish`, `fish`, `powershell`, or `zsh`:

```sh
rewind completions zsh > _rewind
```

### Command reference

| Command | Arguments / Flags | Description |
| --- | --- | --- |
| `rewind init` | | Initialize `.rewind/`, write default `.rewindignore`, and take snapshot `#1` |
| `rewind save` | `[message]` | Save a snapshot (default message: `manual save`) |
| `rewind log` | `-n`, `--limit <N>` | List snapshots newest first |
| `rewind status` | | Show changes since the latest snapshot |
| `rewind diff` | `<ref> [file] [--to <ref>] [--stat]` | Show unified diff or `--stat` against working tree or `--to <ref>` |
| `rewind restore` | `<ref> [file] [--dry-run]` | Restore a file or the whole tree from `<ref>` |
| `rewind watch` | | Watch the project root and save `auto` snapshots on file changes |
| `rewind run` | `-- <command>...` | Snapshot before and after running `<command>` |
| `rewind grep` | `<text> [-i] [--limit <N>]` | Search text across snapshots and working tree |
| `rewind history` | `<file>` | Show snapshot history for a single file |
| `rewind show` | `<ref> <file>` | Print raw bytes of `<file>` at `<ref>` |
| `rewind prune` | `--keep-last <N> [--dry-run]` | Remove old snapshots and unreferenced objects |
| `rewind stats` | | Report storage usage and deduplication savings |
| `rewind completions` | `<shell>` | Generate shell completions |

## How it works

- **Store layout**: `.rewind/objects/<blake3>` stores file contents; `.rewind/history.json` stores the sequential snapshot index (`id`, `timestamp`, `message`, `files`).
- **Deduplication**: Files are hashed with BLAKE3. Identical file contents across snapshots or files share a single object.
- **Compression**: Object blobs are compressed with zstd and written atomically via temporary files.
- **Safety snapshot before restore**: Whole-tree restores save a `"before restore to #<id>"` snapshot first so a restore can itself be reverted.

## Limitations

- Commands must be run from the project root (the directory containing `.rewind/`).
- Snapshots track regular file contents only; file permissions, ownership, and symlinks are not preserved.
- Files larger than 50 MB are skipped during scanning.
- Pressing `Ctrl-C` during `rewind run` skips the `after` snapshot, though the `before` snapshot id was already printed and can still be restored.
- On Windows, colored output requires a terminal that supports ANSI virtual terminal sequences (otherwise set `NO_COLOR=1`).

## License

MIT. See [LICENSE](LICENSE).
