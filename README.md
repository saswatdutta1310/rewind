# rewind

Ctrl+Z for your project folder.

Git requires deliberate staging and commits, so uncommitted edits between commits are easy to lose. `rewind` records snapshots of your project folder automatically or on demand without changing your Git history.

## Install

Install from a local clone:

```sh
cargo install --path .
```

Or build from source:

```sh
git clone https://github.com/saswatdutta1310/rewind.git
cd rewind
cargo build --release
```

The compiled binary is at `target/release/rewind` (`target\release\rewind.exe` on Windows).

## Quick start

```sh
$ rewind init
Initialized .rewind (tracking 3 files)

$ rewind save "update notes"
Saved #2 "update notes" (1 file changed: +0 ~1 -0)

$ rewind log
#2  just now  update notes  (1 file changed)
#1  just now  initial snapshot  (3 files changed)

$ rewind diff 1 --to 2
--- --- a/notes.txt
+++ +++ b/notes.txt
@@ -1 +1,2 @@
 hello
+world

$ rewind restore 1
Restored 1 file, removed 0
```

## Command reference

| Command | Arguments / Flags | Description |
| --- | --- | --- |
| `rewind init` | | Initialize `.rewind/`, write default `.rewindignore`, and take snapshot `#1` |
| `rewind save` | `[message]` | Save a snapshot (default message: `manual save`) |
| `rewind log` | `-n`, `--limit <N>` | List snapshots newest first |
| `rewind diff` | `<ref> [file] [--to <ref>]` | Show unified diff against working tree or `--to <ref>` |
| `rewind restore` | `<ref> [file] [--dry-run]` | Restore a file or the whole tree from `<ref>` |
| `rewind watch` | | Watch the project root and save `auto` snapshots on file changes |

Snapshot references (`<ref>`) accept an id (`2` or `#2`), `@` for the latest snapshot, or `@~N` for `N` snapshots before the latest.

## How it works

- **Store layout**: `.rewind/objects/<blake3>` stores file contents; `.rewind/history.json` stores the sequential snapshot index (`id`, `timestamp`, `message`, `files`).
- **Deduplication**: Files are hashed with BLAKE3. Identical file contents across snapshots or files share a single object.
- **Compression**: Object blobs are compressed with zstd and written atomically via temporary files.
- **Safety snapshot before restore**: Whole-tree restores save a `"before restore to #<id>"` snapshot first so a restore can itself be reverted.

## Limitations

- Commands must be run from the project root (the directory containing `.rewind/`).
- Snapshots track regular file contents only; file permissions, ownership, and symlinks are not preserved.
- Files larger than 50 MB are skipped during scanning.
- On Windows, colored output requires a terminal that supports ANSI virtual terminal sequences (otherwise set `NO_COLOR=1`).

## License

MIT. See [LICENSE](LICENSE).
