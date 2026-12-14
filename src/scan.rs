//! Parallel directory scanner.
//!
//! The scanner walks a root folder and produces one [`Entry`] per file and
//! directory below it (the root itself is not included). Directories are
//! scheduled as they are found. Reparse points (junctions, symlinks) are
//! recorded but not descended into, which keeps the walk cycle-free on Windows.
//!
//! On Windows, a drive root such as `C:\` is read from the NTFS Master File
//! Table instead (see [`crate::mft`]) when the process can open the raw volume.
//! Set `EVERYRUST_NO_MFT` to always use the directory walk.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::index::{Meta, Nodes, Parent, SearchIndex};
use crate::model::Entry;
use crate::timeutil;
use crate::usn::JournalState;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// How a scan went.
#[derive(Debug, Default, Clone)]
pub struct ScanStats {
    /// Number of read errors encountered during the directory walk.
    pub unreadable: usize,
    /// Whether the index came from the NTFS Master File Table. Its nodes
    /// then carry MFT record numbers for the change journal.
    pub used_mft: bool,
    /// The change journal position from just before the MFT was read.
    pub journal: Option<JournalState>,
}

/// Scans `root` recursively.
pub fn scan(root: &Path) -> Result<Vec<Entry>> {
    scan_with_stats(root).map(|(entries, _stats)| entries)
}

/// Scans `root` recursively into an index.
pub fn scan_index(root: &Path) -> Result<(SearchIndex, ScanStats)> {
    match scan_source(root, true)? {
        Source::Nodes(nodes, stats) => Ok((SearchIndex::from_nodes(*nodes, true), stats)),
        Source::Entries(entries, stats) => Ok((SearchIndex::new(entries, false), stats)),
    }
}

/// Scans `root` recursively, also reporting unreadable entries.
pub fn scan_with_stats(root: &Path) -> Result<(Vec<Entry>, ScanStats)> {
    match scan_source(root, false)? {
        Source::Nodes(nodes, stats) => Ok((SearchIndex::from_nodes(*nodes, true).entries(), stats)),
        Source::Entries(entries, stats) => Ok((entries, stats)),
    }
}

enum Source {
    Nodes(Box<Nodes>, ScanStats),
    Entries(Vec<Entry>, ScanStats),
}

/// Reads one path's metadata without following a symlink or junction.
pub fn read_entry(path: PathBuf) -> std::io::Result<Entry> {
    let metadata = fs::symlink_metadata(&path)?;
    let is_dir = metadata.is_dir() || metadata_info(&metadata) & FILE_ATTRIBUTE_DIRECTORY != 0;
    Ok(entry_with_metadata(path, Some(metadata), is_dir))
}

fn scan_source(root: &Path, want_nodes: bool) -> Result<Source> {
    let metadata = fs::symlink_metadata(root)
        .with_context(|| format!("cannot read {}: no such file or directory", root.display()))?;

    if !metadata.is_dir() {
        let entries = vec![entry_with_metadata(root.to_path_buf(), Some(metadata), false)];
        return Ok(Source::Entries(entries, ScanStats::default()));
    }

    if let Some(Ok((nodes, journal))) = scan_drive_root(root) {
        let stats = ScanStats {
            used_mft: true,
            journal,
            ..ScanStats::default()
        };
        return Ok(Source::Nodes(Box::new(nodes), stats));
    }

    // Walk through an extended-length (`\\?\`) root so files deeper than
    // MAX_PATH are still reachable without a longPathAware manifest.
    #[cfg(windows)]
    let directory = extended_path(&std::path::absolute(root)?);
    #[cfg(not(windows))]
    let directory = root.to_path_buf();

    if want_nodes {
        let (nodes, stats) = scan_directories_nodes(directory);
        Ok(Source::Nodes(Box::new(nodes), stats))
    } else {
        let (entries, stats) = scan_directories(directory);
        Ok(Source::Entries(entries, stats))
    }
}

const NO_CHILD: u32 = u32::MAX;

trait ScanSink: Default + Send {
    #[cfg(windows)]
    fn push_wide(
        &mut self,
        parent_dir: u32,
        child_dir: Option<u32>,
        display_dir: &Path,
        name: &[u16],
        name_os: Option<&OsStr>,
        meta: Meta,
    );

    #[cfg(not(windows))]
    fn push_os(
        &mut self,
        parent_dir: u32,
        child_dir: Option<u32>,
        display_dir: &Path,
        name: &OsStr,
        meta: Meta,
    );
}

#[derive(Default)]
struct ScanWorker<S> {
    sink: S,
    unreadable: usize,
    #[cfg(windows)]
    pattern: Vec<u16>,
}

#[derive(Default)]
struct EntrySink {
    entries: Vec<Entry>,
}

impl ScanSink for EntrySink {
    #[cfg(windows)]
    fn push_wide(
        &mut self,
        _parent_dir: u32,
        _child_dir: Option<u32>,
        display_dir: &Path,
        name: &[u16],
        name_os: Option<&OsStr>,
        meta: Meta,
    ) {
        use std::os::windows::ffi::OsStringExt;
        let owned;
        let name = match name_os {
            Some(os) => os,
            None => {
                owned = OsString::from_wide(name);
                &owned
            }
        };
        self.entries.push(Entry {
            path: display_dir.join(name),
            is_dir: meta.is_dir,
            size: meta.size,
            modified: meta.modified,
            created: meta.created,
            attributes: meta.attributes,
        });
    }

    #[cfg(not(windows))]
    fn push_os(
        &mut self,
        _parent_dir: u32,
        _child_dir: Option<u32>,
        display_dir: &Path,
        name: &OsStr,
        meta: Meta,
    ) {
        self.entries.push(Entry {
            path: display_dir.join(name),
            is_dir: meta.is_dir,
            size: meta.size,
            modified: meta.modified,
            created: meta.created,
            attributes: meta.attributes,
        });
    }
}

struct ScannedItem {
    parent_dir: u32,
    child_dir: u32,
    name_start: u32,
    name_len: u16,
    exact_idx: u32,
    meta: Meta,
}

#[derive(Default)]
struct NodeSink {
    items: Vec<ScannedItem>,
    names: String,
    exact: Vec<OsString>,
}

impl NodeSink {
    #[cfg(not(windows))]
    fn push_str_name(&mut self, parent_dir: u32, child_dir: Option<u32>, name: &str, meta: Meta) {
        let len = truncate_len(name, u16::MAX as usize);
        let start = self.names.len() as u32;
        self.names.push_str(&name[..len]);
        self.items.push(ScannedItem {
            parent_dir,
            child_dir: child_dir.unwrap_or(NO_CHILD),
            name_start: start,
            name_len: len as u16,
            exact_idx: NO_CHILD,
            meta,
        });
    }

    #[cfg(not(windows))]
    fn push_os_name(&mut self, parent_dir: u32, child_dir: Option<u32>, name: &OsStr, meta: Meta) {
        if let Some(text) = name.to_str() {
            self.push_str_name(parent_dir, child_dir, text, meta);
        } else {
            let exact_idx = self.exact.len() as u32;
            self.exact.push(name.to_owned());
            self.items.push(ScannedItem {
                parent_dir,
                child_dir: child_dir.unwrap_or(NO_CHILD),
                name_start: 0,
                name_len: 0,
                exact_idx,
                meta,
            });
        }
    }

    fn item_bytes(&self, item: &ScannedItem) -> &[u8] {
        if item.exact_idx == NO_CHILD {
            let start = item.name_start as usize;
            &self.names.as_bytes()[start..start + item.name_len as usize]
        } else {
            self.exact[item.exact_idx as usize].as_encoded_bytes()
        }
    }
}

impl ScanSink for NodeSink {
    #[cfg(windows)]
    fn push_wide(
        &mut self,
        parent_dir: u32,
        child_dir: Option<u32>,
        _display_dir: &Path,
        name: &[u16],
        name_os: Option<&OsStr>,
        meta: Meta,
    ) {
        use std::os::windows::ffi::OsStringExt;
        let start = self.names.len();
        if name.iter().all(|&unit| unit < 0x80) {
            let len = name.len().min(u16::MAX as usize);
            self.names.reserve(len);
            // SAFETY: every unit is < 0x80, so truncating to u8 produces valid ASCII/UTF-8.
            unsafe {
                self.names.as_mut_vec().extend(name[..len].iter().map(|&unit| unit as u8));
            }
            self.items.push(ScannedItem {
                parent_dir,
                child_dir: child_dir.unwrap_or(NO_CHILD),
                name_start: start as u32,
                name_len: len as u16,
                exact_idx: NO_CHILD,
                meta,
            });
            return;
        }
        let mut valid = true;
        for unit in char::decode_utf16(name.iter().copied()) {
            match unit {
                Ok(ch) => self.names.push(ch),
                Err(_) => {
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            let len = truncate_len(&self.names[start..], u16::MAX as usize);
            self.names.truncate(start + len);
            self.items.push(ScannedItem {
                parent_dir,
                child_dir: child_dir.unwrap_or(NO_CHILD),
                name_start: start as u32,
                name_len: len as u16,
                exact_idx: NO_CHILD,
                meta,
            });
        } else {
            self.names.truncate(start);
            let owned;
            let os = match name_os {
                Some(os) => os,
                None => {
                    owned = OsString::from_wide(name);
                    &owned
                }
            };
            let exact_idx = self.exact.len() as u32;
            self.exact.push(os.to_owned());
            self.items.push(ScannedItem {
                parent_dir,
                child_dir: child_dir.unwrap_or(NO_CHILD),
                name_start: 0,
                name_len: 0,
                exact_idx,
                meta,
            });
        }
    }

    #[cfg(not(windows))]
    fn push_os(
        &mut self,
        parent_dir: u32,
        child_dir: Option<u32>,
        _display_dir: &Path,
        name: &OsStr,
        meta: Meta,
    ) {
        self.push_os_name(parent_dir, child_dir, name, meta);
    }
}

fn truncate_len(text: &str, max: usize) -> usize {
    if text.len() <= max {
        return text.len();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn run_scan_workers<S: ScanSink>(directory: PathBuf) -> (Vec<ScanWorker<S>>, u32) {
    let workers: Vec<Mutex<ScanWorker<S>>> = (0..rayon::current_num_threads())
        .map(|_| Mutex::new(ScanWorker::default()))
        .collect();
    let debug_scan = std::env::var_os("EVERYRUST_DEBUG_SCAN").is_some();
    let next_dir = AtomicU32::new(1);
    rayon::scope_fifo(|scope| {
        schedule_directory(scope, 0, directory, &workers, &next_dir, debug_scan);
    });
    let batches = workers
        .into_iter()
        .map(|batch| batch.into_inner().unwrap())
        .collect();
    (batches, next_dir.load(Ordering::Relaxed))
}

fn scan_directories(directory: PathBuf) -> (Vec<Entry>, ScanStats) {
    let (batches, _) = run_scan_workers::<EntrySink>(directory);
    let count = batches.iter().map(|batch| batch.sink.entries.len()).sum();
    let mut entries = Vec::with_capacity(count);
    let mut stats = ScanStats::default();
    for mut batch in batches {
        entries.append(&mut batch.sink.entries);
        stats.unreadable += batch.unreadable;
    }
    (entries, stats)
}

fn scan_directories_nodes(directory: PathBuf) -> (Nodes, ScanStats) {
    let display_root = strip_extended(&directory);
    let (batches, dir_count) = run_scan_workers::<NodeSink>(directory);
    let mut stats = ScanStats::default();
    let mut total_items = 0usize;
    let mut name_bytes = 0usize;
    for batch in &batches {
        stats.unreadable += batch.unreadable;
        total_items += batch.sink.items.len();
        name_bytes += batch.sink.names.len();
    }
    if total_items == 0 {
        return (Nodes::default(), stats);
    }

    let dir_count = dir_count as usize;
    let mut counts = vec![0u32; dir_count];
    for batch in &batches {
        for item in &batch.sink.items {
            counts[item.parent_dir as usize] += 1;
        }
    }
    let mut offsets = Vec::with_capacity(dir_count + 1);
    let mut total = 0u32;
    offsets.push(0);
    for &c in &counts {
        total += c;
        offsets.push(total);
    }
    let mut write_pos = offsets[..dir_count].to_vec();
    let mut sorted = vec![(0u16, 0u32); total_items];
    for (batch_idx, batch) in batches.iter().enumerate() {
        for (item_idx, item) in batch.sink.items.iter().enumerate() {
            let pos = &mut write_pos[item.parent_dir as usize];
            sorted[*pos as usize] = (batch_idx as u16, item_idx as u32);
            *pos += 1;
        }
    }
    drop(write_pos);

    let mut bucket_slices: Vec<&mut [(u16, u32)]> = Vec::with_capacity(dir_count);
    let mut rest = sorted.as_mut_slice();
    for &c in &counts {
        let (head, tail) = rest.split_at_mut(c as usize);
        if head.len() > 1 {
            bucket_slices.push(head);
        }
        rest = tail;
    }
    bucket_slices.into_par_iter().for_each(|group| {
        group.sort_unstable_by(|&(b1, i1), &(b2, i2)| {
            let s1 = &batches[b1 as usize].sink;
            let s2 = &batches[b2 as usize].sink;
            s1.item_bytes(&s1.items[i1 as usize])
                .cmp(s2.item_bytes(&s2.items[i2 as usize]))
                .then_with(|| b1.cmp(&b2))
                .then_with(|| i1.cmp(&i2))
        });
    });

    let mut nodes = Nodes::with_capacity(total_items, name_bytes);
    let root = nodes.add_root(display_root);
    let mut dir_nodes = vec![NO_CHILD; dir_count];
    let range = |dir: usize| (offsets[dir] as usize, offsets[dir + 1] as usize);
    let mut stack = vec![(0usize, range(0))];
    while let Some((dir, (next, end))) = stack.last_mut() {
        if next == end {
            stack.pop();
            continue;
        }
        let parent = if *dir == 0 {
            Parent::Root(root)
        } else {
            Parent::Node(dir_nodes[*dir])
        };
        let (batch_idx, item_idx) = sorted[*next];
        *next += 1;
        let sink = &batches[batch_idx as usize].sink;
        let item = &sink.items[item_idx as usize];
        let id = if item.exact_idx == NO_CHILD {
            let start = item.name_start as usize;
            nodes.push_str(
                parent,
                &sink.names[start..start + item.name_len as usize],
                item.meta,
                None,
            )
        } else {
            nodes.push(
                parent,
                &sink.exact[item.exact_idx as usize],
                item.meta,
                None,
            )
        };
        if item.child_dir != NO_CHILD {
            let child = item.child_dir as usize;
            dir_nodes[child] = id;
            let r = range(child);
            if r.0 < r.1 {
                stack.push((child, r));
            }
        }
    }
    (nodes, stats)
}

fn schedule_directory<'scope, S: ScanSink>(
    scope: &rayon::ScopeFifo<'scope>,
    dir_id: u32,
    directory: PathBuf,
    workers: &'scope [Mutex<ScanWorker<S>>],
    next_dir: &'scope AtomicU32,
    debug_scan: bool,
) {
    scope.spawn_fifo(move |scope| {
        let worker = rayon::current_thread_index().expect("directory scan ran outside Rayon");
        let mut batch = workers[worker].lock().unwrap();
        batch.read_dir(dir_id, &directory, next_dir, debug_scan, |child_id, child| {
            schedule_directory(scope, child_id, child, workers, next_dir, debug_scan);
        });
    });
}

impl<S: ScanSink> ScanWorker<S> {
    /// Lists one folder with `FindFirstFileExW`. Large fetches return many
    /// entries per system call, and the find data already holds the size,
    /// timestamps, and attributes, so no file is opened.
    #[cfg(windows)]
    fn read_dir(
        &mut self,
        dir_id: u32,
        directory: &Path,
        next_dir: &AtomicU32,
        debug_scan: bool,
        mut visit_directory: impl FnMut(u32, PathBuf),
    ) {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
            FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
        };

        self.pattern.clear();
        self.pattern.extend(directory.as_os_str().encode_wide());
        if self.pattern.last() != Some(&u16::from(b'\\')) {
            self.pattern.push(u16::from(b'\\'));
        }
        self.pattern.extend([u16::from(b'*'), 0]);
        let mut data = WIN32_FIND_DATAW::default();
        let handle = unsafe {
            FindFirstFileExW(
                self.pattern.as_ptr(),
                FindExInfoBasic,
                (&raw mut data).cast(),
                FindExSearchNameMatch,
                std::ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32) {
                self.record_error(directory, &error, debug_scan);
            }
            return;
        }
        let display_directory = strip_extended(directory);
        loop {
            let length = data.cFileName.iter().position(|&unit| unit == 0).unwrap_or(data.cFileName.len());
            let name_wide = &data.cFileName[..length];
            if name_wide != [u16::from(b'.')] && name_wide != [u16::from(b'.'), u16::from(b'.')] {
                let attributes = data.dwFileAttributes;
                let is_dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
                let mut child_dir = None;
                let mut name_os = None;
                if is_dir && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                    let os = OsString::from_wide(name_wide);
                    let id = next_dir.fetch_add(1, Ordering::Relaxed);
                    visit_directory(id, directory.join(&os));
                    child_dir = Some(id);
                    name_os = Some(os);
                }
                let filetime = |time: windows_sys::Win32::Foundation::FILETIME| {
                    u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)
                };
                let meta = Meta {
                    is_dir,
                    size: (!is_dir).then(|| u64::from(data.nFileSizeHigh) << 32 | u64::from(data.nFileSizeLow)),
                    modified: Some(filetime(data.ftLastWriteTime)),
                    created: Some(filetime(data.ftCreationTime)),
                    attributes: Some(attributes),
                };
                self.sink.push_wide(
                    dir_id,
                    child_dir,
                    &display_directory,
                    name_wide,
                    name_os.as_deref(),
                    meta,
                );
            }
            if unsafe { FindNextFileW(handle, &mut data) } == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
                    self.record_error(directory, &error, debug_scan);
                }
                break;
            }
        }
        unsafe { FindClose(handle) };
    }

    #[cfg(not(windows))]
    fn read_dir(
        &mut self,
        dir_id: u32,
        directory: &Path,
        next_dir: &AtomicU32,
        debug_scan: bool,
        mut visit_directory: impl FnMut(u32, PathBuf),
    ) {
        let children = match fs::read_dir(directory) {
            Ok(children) => children,
            Err(error) => {
                self.record_error(directory, &error, debug_scan);
                return;
            }
        };
        let display_directory = strip_extended(directory);
        for child in children {
            let child = match child {
                Ok(child) => child,
                Err(error) => {
                    self.record_error(directory, &error, debug_scan);
                    continue;
                }
            };
            let name = child.file_name();
            let path = display_directory.join(&name);
            // On Windows DirEntry can supply metadata from the directory
            // enumeration itself, so no second pass reopens each path.
            let metadata = match child.metadata() {
                Ok(metadata) => Some(metadata),
                Err(error) => {
                    self.record_error(&path, &error, debug_scan);
                    None
                }
            };
            let attributes = metadata.as_ref().map(metadata_info);
            let is_dir = match &metadata {
                Some(metadata) => {
                    metadata.is_dir() || attributes.unwrap_or(0) & FILE_ATTRIBUTE_DIRECTORY != 0
                }
                None => child.file_type().is_ok_and(|kind| kind.is_dir()),
            };
            let mut child_dir = None;
            if is_dir && attributes.unwrap_or(0) & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                let id = next_dir.fetch_add(1, Ordering::Relaxed);
                visit_directory(id, directory.join(&name));
                child_dir = Some(id);
            }
            let entry = entry_with_metadata(path, metadata, is_dir);
            self.sink.push_os(dir_id, child_dir, &display_directory, &name, entry.meta());
        }
    }

    fn record_error(&mut self, path: &Path, error: &std::io::Error, debug_scan: bool) {
        self.unreadable += 1;
        if debug_scan {
            eprintln!("unreadable: {}: {error}", path.display());
        }
    }
}

/// Reads a drive root through its MFT. `None` when the root is not a drive
/// root or MFT reading is turned off, and an error when the MFT cannot be
/// read; the caller then walks the directories.
#[cfg(windows)]
fn scan_drive_root(root: &Path) -> Option<Result<(Nodes, Option<JournalState>)>> {
    if std::env::var_os("EVERYRUST_NO_MFT").is_some() {
        return None;
    }
    let root = std::path::absolute(root).ok()?;
    let letter = crate::mft::drive_root_letter(&root)?;
    let debug = std::env::var_os("EVERYRUST_DEBUG_SCAN").is_some();
    // Take the journal position first, so changes made during the scan are
    // replayed later rather than lost.
    let journal = crate::usn::Journal::open(letter).and_then(|journal| journal.state());
    if debug {
        if let Err(error) = &journal {
            eprintln!("change journal unavailable: {error:#}");
        }
    }
    let started = std::time::Instant::now();
    let result = crate::mft::scan_volume_root(&root);
    if debug {
        match &result {
            Ok((nodes, report)) => eprintln!("MFT read {} entries in {:?}: {report}", nodes.len(), started.elapsed()),
            Err(error) => eprintln!("MFT unavailable for {}: {error:#}", root.display()),
        }
    }
    Some(result.map(|(nodes, _)| (nodes, journal.ok())))
}

#[cfg(not(windows))]
fn scan_drive_root(_root: &Path) -> Option<Result<(Nodes, Option<JournalState>)>> {
    None
}

/// `C:\dir` -> `\\?\C:\dir` so the Windows API accepts paths over MAX_PATH.
#[cfg_attr(not(windows), allow(dead_code))]
fn extended_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text.starts_with(r"\\?\") {
        return path.to_path_buf();
    }
    if let Some(unc) = text.strip_prefix(r"\\") {
        return PathBuf::from(format!(r"\\?\UNC\{unc}"));
    }
    PathBuf::from(format!(r"\\?\{text}"))
}

/// `\\?\C:\dir` -> `C:\dir` for display and for shell actions.
#[cfg(windows)]
fn strip_extended(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

#[cfg(not(windows))]
fn strip_extended(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn entry_with_metadata(path: PathBuf, metadata: Option<fs::Metadata>, is_dir: bool) -> Entry {
    let metadata = metadata.as_ref();
    let size = if is_dir {
        None
    } else {
        metadata.map(fs::Metadata::len)
    };
    let modified = metadata
        .and_then(|m| m.modified().ok())
        .and_then(timeutil::system_time_to_filetime);
    let created = metadata
        .and_then(|m| m.created().ok())
        .and_then(timeutil::system_time_to_filetime);
    let attributes = metadata.map(metadata_info);
    Entry {
        path,
        is_dir,
        size,
        modified,
        created,
        attributes,
    }
}

fn metadata_info(metadata: &fs::Metadata) -> u32 {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_a_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub").join("deep")).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("sub").join("b.md"), "bb").unwrap();
        std::fs::write(root.join("sub").join("deep").join("c.txt"), "ccc").unwrap();

        let entries = scan(root).unwrap();
        let names: Vec<String> = entries.iter().map(|e| e.name_string()).collect();
        assert_eq!(entries.len(), 5, "entries: {names:?}");
        assert!(names.contains(&"sub".to_string()));
        assert!(names.contains(&"deep".to_string()));
        assert!(names.contains(&"a.txt".to_string()));
        assert!(names.contains(&"b.md".to_string()));
        assert!(names.contains(&"c.txt".to_string()));

        let a = entries.iter().find(|e| e.name_string() == "a.txt").unwrap();
        assert_eq!(a.size, Some(1));
        assert!(!a.is_dir);
        assert!(a.modified.is_some());

        let deep = entries.iter().find(|e| e.name_string() == "deep").unwrap();
        assert!(deep.is_dir);
        assert_eq!(deep.size, None);

        let (index, _) = scan_index(root).unwrap();
        assert!(index.is_path_sorted());
        fn key(e: &Entry) -> (&Path, bool, Option<u64>, Option<u32>) {
            (&e.path, e.is_dir, e.size, e.attributes)
        }
        let mut expected = entries;
        expected.sort_by(|a, b| crate::search::compare_paths(&a.path, &b.path));
        let got = index.entries();
        assert_eq!(got.iter().map(key).collect::<Vec<_>>(), expected.iter().map(key).collect::<Vec<_>>());
    }

    #[test]
    fn scans_a_single_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("only.txt");
        std::fs::write(&file, "x").unwrap();
        let entries = scan(&file).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, file);
    }

    #[test]
    fn missing_root_is_an_error() {
        let err = scan(Path::new("C:\\definitely\\not\\here\\12345")).unwrap_err();
        assert!(err.to_string().contains("no such file"));
    }
}
