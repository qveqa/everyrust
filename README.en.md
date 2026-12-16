# EveryRust

[Русский](README.md) | English

Fast local file and folder search for Windows x64. EveryRust keeps a compact name-and-metadata tree in memory, reads NTFS MFT and USN journals directly, and filters or sorts hundreds of thousands of entries in milliseconds as you type. The repository includes the `everyrust-gui` desktop app, the `everyrust-installer` Windows setup wizard, the `everyrust` CLI tool, and the `everyrust` Rust library.

![EveryRust window showing file search results](assets/everyrust-window.png)

## Installation and Quick Start

Download `everyrust-v*-windows-x64-setup.exe` from **Releases** and run it. The installer:

- installs `everyrust-gui.exe` to `C:\Program Files\EveryRust` (or a custom directory);
- lets you store settings and the index cache in `%LOCALAPPDATA%\EveryRust` or the install folder;
- optionally creates Start Menu and Desktop shortcuts and configures launch at Windows startup;
- installs `uninstall.exe` and registers EveryRust in Windows Apps & Features.

By default, `everyrust-gui.exe` requests administrator privileges and indexes `C:\` directly from the NTFS MFT. To open a single folder with your current privileges without UAC elevation:

```powershell
.\everyrust-gui.exe --no-elevate 'D:\Work'
```

Right-click the search field to open a folder or an `.efu`, `.csv`, or `.txt` file list, toggle search filters, export results to `.txt`, access search history and bookmarks, switch between dark and light themes, or restart as administrator. Bookmarks and history persist for the current session.

## Working with Results

- **Sorting & columns**: click any column header to sort (defaults to Size descending); drag column dividers to resize.
- **Multi-item selection**:
  - **Click and drag** across the table to marquee-select rows (with automatic edge scrolling);
  - `Ctrl+click` and `Ctrl+drag` toggle or add to the selection;
  - `Shift+click`, `Shift+Up/Down`, and `Shift+PageUp/PageDown` extend a range;
  - `Ctrl+A` (when the search box is not focused) selects all items; clicking blank space clears the selection.
- **Actions**: double-click or press `Enter` to open the focused item; right-click for **Open Folder** and **Copy Path** / **Copy Paths (N)**.
- **Clipboard & delete**: `Ctrl+C` copies the selected path or all selected paths one per line (or copies highlighted text when the search box has a text selection). `Del` moves selected files to the Windows Recycle Bin.
- **Shortcuts**: `Ctrl+F` focuses the search box, `Ctrl+O` opens a folder, `F5` reindexes the current source, and `Esc` clears the search query.
- **Live updates**: NTFS volume changes (via the USN journal) and regular folder changes update the live index automatically.
- **Status bar**: displays total item count, inaccessible folder count, scan state, and either single-item details or selected item count and total file size.

## Search Queries

| Query | Matches |
|---|---|
| `report 2026` | Names containing both terms (AND) |
| `report\|invoice` | Names containing either term (OR) |
| `"report 2026"` | Exact phrase match |
| `*.pdf`, `?oo*` | Wildcard match over the file name |
| `/log[0-9]+/` | Regular expression |

Matching is case-insensitive by default. **Match Case**, **Match Whole Word**, **Match Path**, and **Regular Expression** are available under **Filters** in the search box context menu.

## Command Line

```powershell
$searchCli = '.\target\release\everyrust.exe'

# Search a folder
& $searchCli -root 'D:\Work' -search '*.pdf'

# Create an EFU file list
& $searchCli -create-file-list 'D:\Lists\work.efu' 'D:\Work'

# Show the ten largest PDFs in the list
& $searchCli -filelist 'D:\Lists\work.efu' -search '*.pdf' -sort size -desc -limit 10

# Print JSON or export matching paths to a text file
& $searchCli -root 'D:\Work' -search 'report' -match-path -json
& $searchCli -filelist 'D:\Lists\work.efu' -search '*.pdf' -export-txt 'results.txt'
```

The `-case`, `-whole-word`, `-match-path`, and `-regex` flags control matching. Run `& $searchCli --help` for all options.

EFU files store paths and optional size, timestamps, and attribute columns in UTF-8 CSV; relative paths resolve from the file list's directory.

## Build and Test

Tested on Windows x64 with Rust 1.100 and MinGW-w64 (WinLibs UCRT), requiring `gcc`, `dlltool`, and `windres` on `PATH`. MSVC builds require Visual Studio Build Tools with C++ support and the Windows SDK.

```powershell
cargo build --locked --release --bin everyrust --bin everyrust-gui
$env:EVERYRUST_INSTALLER_PAYLOAD = "$PWD\target\release\everyrust-gui.exe"
cargo build --locked --release --bin everyrust-installer
Remove-Item Env:EVERYRUST_INSTALLER_PAYLOAD

cargo test --locked --release --all-targets
```

Release binaries are written to `target\release\everyrust-gui.exe`, `target\release\everyrust-installer.exe`, and `target\release\everyrust.exe`. The source icon is [`assets/logo.ico`](assets/logo.ico).

## Project Layout

| File | Responsibility |
|---|---|
| [`src/scan.rs`](src/scan.rs) | Parallel directory scanning (`FindFirstFileExW`) and MFT dispatch |
| [`src/mft.rs`](src/mft.rs) | Direct NTFS Master File Table (MFT) reader and parser |
| [`src/index.rs`](src/index.rs) | Compact flat-array tree index without duplicate lowercase strings |
| [`src/usn.rs`](src/usn.rs) | NTFS change journal (USN) reader and incremental index updates |
| [`src/cache.rs`](src/cache.rs) | Streaming index persistence between launches |
| [`src/search.rs`](src/search.rs) | Query compiler, on-the-fly case-insensitive matcher, and parallel sort |
| [`src/efu.rs`](src/efu.rs) | EFU/CSV/TXT file list reader and writer |
| [`src/bin/gui.rs`](src/bin/gui.rs) | Main window, virtualized table, marquee selection, and file actions |
| [`src/bin/gui/live.rs`](src/bin/gui/live.rs) | Live filesystem/USN monitoring and batched result-order updates |
| [`src/bin/installer.rs`](src/bin/installer.rs) | Windows GUI installer and uninstaller |
| [`src/main.rs`](src/main.rs) | Command-line interface |

### Architecture & Performance

- **Direct MFT & USN indexing**: an NTFS drive root (`C:\`) launched with administrator rights is indexed straight from `$MFT`, including protected directories and reparse-point contents (such as OneDrive). Regular folders or non-elevated runs fall back to parallel `FindFirstFileExW` traversal. Set `EVERYRUST_NO_MFT` to disable MFT reads.
- **Lean RAM footprint**: [`Nodes`](src/index.rs) stores all names in a single shared UTF-8 buffer with no duplicate lowercase string store, builds full paths only on demand, uses `u32` IDs for GUI result lists, and drops unused `created`/`attributes` arrays in the GUI (`strip_extra_meta`).
- **Streaming disk cache**: the index and USN journal state stream to/from `%LOCALAPPDATA%\EveryRust` (disable via `EVERYRUST_NO_CACHE`). Subsequent launches load the cached index immediately and catch up via the USN journal without rescanning `$MFT`.

> Set environment variables in an elevated console; UAC self-relaunch does not inherit non-elevated shell variables.

### Benchmarks (real `C:\` volume, `764,681` entries)

- **Index memory in process**: `45.93 MB` (GUI slim mode) / `54.69 MB` (full CLI index with `created` & `attributes`).
- **Cache size & load time**: `38.39 MB` on disk, `29.55 ms` to load (`~72.6 MB` peak Working Set using 64 KiB streaming I/O).
- **Search latency (`764,681` entries)**: `3.38 ms` literal (`"system32"`), `1.88 ms` Unicode (`"отчёт"`), `2.55 ms` suffix glob (`"*.dll"`), `3.85 ms` contains glob (`"*config*"`), `18.39 ms` with `--match-path`, `43.45 ms` regex (`/\d{4}/`).
- **Full sort (`764,681` entries)**: `4.64 ms` by Path, `10.32 ms` by Date Modified, `12.77 ms` by Size, `40.58 ms` by Name.

Licensed under [MIT](LICENSE).
