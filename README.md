# Muffin-Tidy

[中文文档](README_CN.md)

For persistent decisions, managed originals and offline recovery, build the separate [local library tool](crates/tidy-catalog/README.md). The default `mtidy` command continues to work without SQLite.

Keep exports and logs outside managed libraries and snapshots. Starting with v0.2.0, `mtidy` checks for `.muffin-root` and `bootstrap.json` in destination directories and their ancestors, including generated year/month folders.

A cross-platform command-line tool for organizing media files, written in Rust.

Scans source directories for photos and videos, intelligently detects iOS Live Photos and Android Motion Photos, deduplicates by content hash, and copies files into a clean date-based directory structure — **without ever modifying the source**.

## Features

- Organizes photos and videos by capture date (`YYYY/MM/Type-YYYYMMDDHHmmss-nn.ext`)
- Extracts timestamps from image EXIF or video metadata and falls back to file timestamps
- Detects and pairs **iOS Live Photos** (HEIC/JPEG + MOV) via `ContentIdentifier`
- Detects **Android Motion Photos** (embedded video in JPEG via XMP)
- SHA-256 content deduplication — skips exact duplicates
- Dry-run mode — preview what would happen without copying anything
- Spring Boot-style colored terminal logs with structured fields
- Progress bar and summary report
- Parallel hash computation via Rayon

## Supported Formats

**Images:** JPEG, PNG, GIF, BMP, TIFF, HEIC/HEIF, WebP, and RAW formats (CR2, CR3, NEF, NRW, ARW, DNG, ORF, RW2, RAF, PEF, RWL, SRW, ...)

**Videos:** MP4, MOV, AVI, MKV, 3GP, MPEG, WebM, WMV, FLV, MTS/AVCHD, ...

**Live Photos:** iOS Live Photo pairs, Android Motion Photos

## Installation

```bash
cargo install --path .
```

Or build manually:

```bash
cargo build --release --locked
# binary at: target/release/mtidy
```

Requires Rust 1.85+.

## Usage

```bash
# One positional argument exports the current directory to the given target
mtidy ../output --dry-run

# Two positional arguments specify source and target
mtidy ./photos ./output

# Explicit options
mtidy --source /path/to/photos --target /path/to/output

# Multiple source directories
mtidy --source /path/a --source /path/b --target /path/to/output

# Dry run (no files copied)
mtidy --source ./photos --target ./output --dry-run

# Set log level
MTIDY_LOG=debug mtidy --source ./photos --target ./output

# JSON log output
mtidy --source ./photos --target ./output --log-format json
```

## Safe operation

Windows volumes supporting delete-pending can reclaim uncommitted copies when the process stops. On other volumes, after power loss or during the brief handoff before publication, `.mtidy-*.partial` files may remain. The program never sweeps the directory to delete them. Archive years must be between 0001 and 9999. Invalid capture dates fall back to modification time. An out-of-range modification time causes a scan error.

Overlapping source paths are deduplicated before pairing Live Photos across roots. Existing XMP and JSON sidecars are left untouched. A sidecar without its media still reserves the filename sequence.

Filename-based pairing requires a same-directory MOV with a detectable video track and a duration of at most five seconds. Matching identifiers still require a video track. Android Motion Photos need a valid XMP range and MP4 header.

Hidden entries include dot-prefixed names and the Windows hidden attribute. Empty files count as scan errors. The exporter checks size and modification time before committing, then verifies content before skipping a file. Batch deduplication compares whole groups. Destination checks look at candidates with the same naming timestamp. JSON summaries are independent of log level and can be disabled with `--summary=false`.

Keep the target separate from all sources. Each new file is staged in its destination directory, read back, checked against the source SHA-256, and published without overwriting existing files. Live Photo pairs use the image time and a shared sequence number. A rerun can complete a matching half-pair. Keep the originals and check for incomplete pairs after interruptions.

Choose a new log file outside every source. A dry run writes only to the terminal. Explicit flags override TOML, including `--recursive=false` and `--progress=false`. Invalid configuration stops the run.

Exit status 0 indicates completion including identical files and intentional exclusions, 1 indicates partial failure, and 2 indicates invalid input or total failure.

## Output Structure

```
output/
└── 2024/
    └── 05/
        ├── Img-20240512143022-01.jpg
        ├── Vdo-20240512150000-01.mp4
        ├── Lpo-20240512160000-01.heic   ← Live Photo pair
        └── Lpo-20240512160000-01.mov    ← same sequence number
```

Types: `Img` (image), `Vdo` (video), `Lpo` (Live Photo / Motion Photo)

## Options

| Flag | Default | Description |
|------|---------|-------------|
| `-s, --source` | Positional or current directory | Source directory (repeatable) |
| `-t, --target` | Positional or explicit | Target directory, typically used with `-s` |
| `-c, --config` | `mtidy.toml` | Config file path |
| `--dry-run` | false | Preview only, no copying |
| `--no-dedup` | false | Skip in-batch deduplication |
| `--no-conflict-check` | false | Choose another sequence on collision without comparing contents |
| `--recursive` | true | Recurse into subdirectories |
| `--max-depth` | 0 (unlimited) | Max recursion depth |
| `--include-hidden` | false | Include hidden files/dirs |
| `--threads` | 0 (auto) | Hash workers, up to 4 automatically or 64 when specified |
| `--log-level` | info | error / warn / info / debug / trace |
| `--log-format` | text | text / json |
| `--log-file` | — | Also write logs to file |
| `--progress` | true | Show progress bar |
| `--summary` | true | Print summary report |

## Configuration File

```toml
[general]
recursive = true
max_depth = 0
include_hidden = false
threads = 0
dry_run = false

[logging]
level = "info"
format = "text"
file = ""
show_progress = true
show_summary = true

[export]
no_dedup = false
no_conflict_check = false

[filters]
include_extensions = []
exclude_extensions = []
min_file_size = 0
max_file_size = 0

[livephoto]
enabled = true
match_by_content_id = true
match_by_filename = true
android_motion_photo = true
```

## License

MIT
