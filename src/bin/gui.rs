//! Desktop GUI for `everyrust`.
//!
//! A search toolbar, a virtualized table with sortable columns, and a status bar.
//! Scans run in the background so the window stays responsive.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use eframe::egui;
use egui::emath::GuiRounding;
use egui::epaint::text::{HintingTarget, SmoothHinting};
use egui::{
    Align, Align2, Color32, FontId, Key, PointerButton, Pos2, Rect, RichText, Sense, Stroke, Vec2,
};

use everyrust::efu;
use everyrust::model::Entry;
use everyrust::scan;
use everyrust::search::{self, Query, SearchIndex, SearchOptions, SortKey};
use everyrust::usn::JournalState;
use everyrust::timeutil;

#[path = "gui/live.rs"]
mod live;

const ROW_STRIDE: f32 = 19.0;
const ROW_ICON_SIZE: f32 = 16.0;
const HEADER_HEIGHT: f32 = 24.0;
const FONT_SIZE: f32 = 12.0;
const COLUMN_GRIP: f32 = 4.0;
const MARQUEE_THRESHOLD: f32 = 4.0;
const ACCENT: Color32 = Color32::WHITE;
const SEARCH_FIELD_ID: &str = "search_field";

fn main() -> eframe::Result<()> {
    // Elevation allows the scanner to read more protected folders.
    let arguments: Vec<String> = std::env::args().collect();
    let no_elevate = arguments.iter().any(|argument| argument == "--no-elevate");
    if !no_elevate && !is_elevated() && relaunch_as_admin(&arguments[1..]) {
        return Ok(());
    }

    let title = if is_elevated() {
        "EveryRust [Administrator]"
    } else {
        "EveryRust"
    };
    let options = eframe::NativeOptions {
        run_and_return: false,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1060.0, 700.0])
            .with_min_inner_size([720.0, 420.0])
            .with_icon(app_icon())
            .with_title(title),
        ..Default::default()
    };
    eframe::run_native(
        title,
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

fn app_icon() -> egui::IconData {
    let image = image::load_from_memory_with_format(
        include_bytes!("../../assets/logo.ico"),
        image::ImageFormat::Ico,
    )
    .expect("decode bundled EveryRust icon")
    .into_rgba8();
    egui::IconData {
        width: image.width(),
        height: image.height(),
        rgba: image.into_raw(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    OpenFolder,
    OpenFileList,
    Export,
    Reindex,
    OpenSelected,
    CopySelectedPath,
    RestartAsAdmin,
}

/// Compact multi-row selection stored as sorted, disjoint inclusive row ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Selection {
    ranges: Vec<(usize, usize)>,
    anchor: Option<usize>,
    focus: Option<usize>,
}

impl Selection {
    fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    fn len(&self) -> usize {
        self.ranges.iter().map(|&(a, b)| b - a + 1).sum()
    }

    fn clear(&mut self) {
        self.ranges.clear();
        self.anchor = None;
        self.focus = None;
    }

    fn contains(&self, row: usize) -> bool {
        let idx = self.ranges.partition_point(|&(a, _)| a <= row);
        idx > 0 && row <= self.ranges[idx - 1].1
    }

    fn primary(&self) -> Option<usize> {
        self.focus
            .filter(|&row| self.contains(row))
            .or_else(|| self.ranges.first().map(|&(a, _)| a))
    }

    fn set_single(&mut self, row: usize) {
        self.ranges.clear();
        self.ranges.push((row, row));
        self.anchor = Some(row);
        self.focus = Some(row);
    }

    fn add_range(&mut self, a: usize, b: usize) {
        let (mut lo, mut hi) = if a <= b { (a, b) } else { (b, a) };
        let start_idx = self
            .ranges
            .partition_point(|&(_, end)| end.saturating_add(1) < lo);
        let mut remove_end = start_idx;
        while remove_end < self.ranges.len() && self.ranges[remove_end].0 <= hi.saturating_add(1) {
            lo = lo.min(self.ranges[remove_end].0);
            hi = hi.max(self.ranges[remove_end].1);
            remove_end += 1;
        }
        self.ranges.splice(start_idx..remove_end, std::iter::once((lo, hi)));
    }

    fn remove_row(&mut self, row: usize) {
        let idx = self.ranges.partition_point(|&(a, _)| a <= row);
        if idx == 0 {
            return;
        }
        let slot = idx - 1;
        let (a, b) = self.ranges[slot];
        if row > b {
            return;
        }
        if a == b {
            self.ranges.remove(slot);
        } else if row == a {
            self.ranges[slot].0 = a + 1;
        } else if row == b {
            self.ranges[slot].1 = b - 1;
        } else {
            self.ranges[slot].1 = row - 1;
            self.ranges.insert(slot + 1, (row + 1, b));
        }
    }

    fn toggle(&mut self, row: usize) {
        if self.contains(row) {
            self.remove_row(row);
        } else {
            self.add_range(row, row);
        }
        self.anchor = Some(row);
        self.focus = Some(row);
    }

    fn select_range_to(&mut self, row: usize, additive: bool) {
        let anchor = self.anchor.unwrap_or(row);
        if !additive {
            self.ranges.clear();
        }
        self.add_range(anchor, row);
        self.anchor = Some(anchor);
        self.focus = Some(row);
    }

    fn select_all(&mut self, len: usize) {
        self.ranges.clear();
        if len > 0 {
            self.ranges.push((0, len - 1));
            self.anchor = Some(0);
            self.focus = Some(0);
        } else {
            self.anchor = None;
            self.focus = None;
        }
    }

    fn iter_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.ranges.iter().flat_map(|&(a, b)| a..=b)
    }
}

#[derive(Debug, Clone)]
struct MarqueeDrag {
    origin_in_table: Pos2,
    current_in_table: Pos2,
    active: bool,
    base: Selection,
}

struct SelectionSnapshot {
    ids: HashSet<u32>,
    focus_id: Option<u32>,
    anchor_id: Option<u32>,
}

struct App {
    index: Option<SearchIndex>,
    hits: Vec<u32>,
    hits_filtered: bool,
    result_order: Vec<u32>,
    deleted_files: HashSet<PathBuf>,
    watch: Option<live::Watch>,
    live_warning: Option<String>,
    order_sort: (SortKey, bool),
    date_labels: HashMap<u64, String>,
    query: String,
    last_query: String,
    options: SearchOptions,
    last_options: SearchOptions,
    sort: SortKey,
    descending: bool,
    column_widths: [f32; 4],
    selection: Selection,
    marquee: Option<MarqueeDrag>,
    search_time: Option<Duration>,
    scanning: bool,
    receiver: Option<Receiver<ScanMessage>>,
    /// Whether the index on screen comes from the saved index file.
    showing_saved: bool,
    /// The saved index file and the root it belongs to.
    saved_file: Option<(PathBuf, PathBuf)>,
    /// The change journal position the index matches.
    journal: Option<JournalState>,
    /// Whether the index changed since it was saved.
    dirty: bool,
    status_error: Option<String>,
    unreadable: usize,
    elevated: bool,
    dark: bool,
    show_about: bool,
    focus_search: bool,
    scroll_to_selection: bool,
    pending: Option<Action>,
    last_scan_source: Option<PathBuf>,
    recent_searches: Vec<String>,
    bookmarks: Vec<String>,
    icons: IconCache,
}

enum ScanMessage {
    /// The saved index, shown while the fresh scan runs.
    Saved(IndexedScan),
    Done(Result<IndexedScan, String>),
}

struct IndexedScan {
    index: SearchIndex,
    unreadable: usize,
    order: Vec<u32>,
    sort: (SortKey, bool),
    watch: Option<live::Watch>,
    warning: Option<String>,
    journal: Option<JournalState>,
    /// Whether the index differs from the saved file.
    dirty: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        load_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx, true);
        disable_window_rounding();

        let mut app = Self {
            index: None,
            hits: Vec::new(),
            hits_filtered: false,
            result_order: Vec::new(),
            deleted_files: HashSet::new(),
            watch: None,
            live_warning: None,
            order_sort: (SortKey::Size, true),
            date_labels: HashMap::new(),
            query: String::new(),
            last_query: String::new(),
            options: SearchOptions::default(),
            last_options: SearchOptions::default(),
            sort: SortKey::Size,
            descending: true,
            column_widths: [244.0, 280.0, 108.0, 150.0],
            selection: Selection::default(),
            marquee: None,
            search_time: None,
            scanning: false,
            receiver: None,
            showing_saved: false,
            saved_file: None,
            journal: None,
            dirty: false,
            status_error: None,
            unreadable: 0,
            elevated: is_elevated(),
            dark: true,
            show_about: false,
            focus_search: true,
            scroll_to_selection: false,
            pending: None,
            last_scan_source: None,
            recent_searches: Vec::new(),
            bookmarks: Vec::new(),
            icons: IconCache::new(),
        };

        let start = std::env::args_os()
            .skip(1)
            .map(PathBuf::from)
            .find(|path| path.is_dir());
        if let Some(root) = start {
            app.start_scan(root, &cc.egui_ctx);
        } else {
            app.start_scan_default(&cc.egui_ctx);
        }
        app
    }

    fn start_scan(&mut self, root: PathBuf, ctx: &egui::Context) {
        let root = std::path::absolute(&root).unwrap_or(root);
        self.last_scan_source = Some(root.clone());
        self.saved_file = saved_index_file(&root).map(|file| (file, root.clone()));
        let saved_file = self.saved_file.clone();
        let show_saved = self.index.is_none();
        let elevated = self.elevated;
        self.start_indexing(move |sort, ctx, sender| {
            let mut saved = None;
            if let Some((file, root)) = saved_file.as_ref().filter(|_| show_saved) {
                saved = everyrust::cache::load(file, root).ok();
            }
            // An index from the MFT only needs the changes from the journal.
            if let Some(saved) = saved.as_mut() {
                if let Some(scan) = catch_up(&root, saved, sort, ctx) {
                    let _ = sender.send(ScanMessage::Done(Ok(scan)));
                    return;
                }
            }
            if let Some(mut saved) = saved {
                saved.index.strip_extra_meta();
                let scan = build_scan(saved.index, 0, sort, None, None, None, false);
                if sender.send(ScanMessage::Saved(scan)).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
            // Watch folders from the start, so no change during the walk is lost.
            // Drives read from the MFT use the change journal instead.
            // Without administrator rights the MFT cannot be read; then the
            // walk needs notifications from the start too.
            let drive = everyrust::mft::drive_root_letter(&root).filter(|_| cfg!(windows) && elevated);
            let (mut watch, mut warning) = match drive {
                Some(_) => (None, None),
                None => live::Watch::start(std::slice::from_ref(&root), ctx.clone()),
            };
            let (mut index, stats) = match scan::scan_index(&root) {
                Ok(result) => result,
                Err(error) => {
                    let _ = sender.send(ScanMessage::Done(Err(format!("{error:#}"))));
                    return;
                }
            };
            index.strip_extra_meta();
            if drive.is_some() {
                (watch, warning) = start_watch(&root, stats.journal, ctx);
            }
            let journal = stats.journal.filter(|_| watch.as_ref().is_some_and(live::Watch::is_journal));
            if let Some((file, root)) = &saved_file {
                // Stream the cache file straight to disk without a 40 MiB RAM buffer.
                let _ = everyrust::cache::save_index(file, root, &index, journal);
            }
            let scan = build_scan(index, stats.unreadable, sort, watch, warning, journal, false);
            if sender.send(ScanMessage::Done(Ok(scan))).is_ok() {
                ctx.request_repaint();
            }
        }, ctx);
    }

    /// Indexes drive `C:\` when no folder is given on the command line.
    fn start_scan_default(&mut self, ctx: &egui::Context) {
        match default_scan_root() {
            Some(root) => self.start_scan(root, ctx),
            None => self.status_error = Some("Cannot determine a folder to index".to_owned()),
        }
    }

    fn start_load_file_list(&mut self, path: PathBuf, ctx: &egui::Context) {
        self.last_scan_source = Some(path.clone());
        self.saved_file = None;
        self.start_indexing(move |sort, _ctx, sender| {
            let result = efu::read_file_list(&path)
                .map(|entries| {
                    let mut index = SearchIndex::new(entries, false);
                    index.strip_extra_meta();
                    build_scan(index, 0, sort, None, None, None, false)
                })
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(ScanMessage::Done(result));
        }, ctx);
    }

    /// Runs `load` on a background thread. It sends the saved index, if any,
    /// and then the fresh one.
    fn start_indexing(
        &mut self,
        load: impl FnOnce((SortKey, bool), &egui::Context, &mpsc::Sender<ScanMessage>) + Send + 'static,
        ctx: &egui::Context,
    ) {
        self.watch = None;
        self.deleted_files.clear();
        self.live_warning = None;
        self.scanning = true;
        self.status_error = None;
        self.unreadable = 0;
        self.selection.clear();
        self.marquee = None;
        self.journal = None;
        let sort = (self.sort, self.descending);
        let ctx = ctx.clone();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            load(sort, &ctx, &sender);
            ctx.request_repaint();
        });
        self.receiver = Some(receiver);
    }

    fn poll_scan(&mut self) {
        let Some(receiver) = &self.receiver else {
            return;
        };
        match receiver.try_recv() {
            Ok(ScanMessage::Saved(scan)) => {
                self.show_scan(scan);
                self.showing_saved = true;
            }
            Ok(ScanMessage::Done(Ok(scan))) => {
                self.show_scan(scan);
                self.showing_saved = false;
                self.receiver = None;
                self.scanning = false;
            }
            Ok(ScanMessage::Done(Err(error))) => {
                self.receiver = None;
                self.scanning = false;
                self.showing_saved = false;
                self.status_error = Some(error);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.receiver = None;
                self.scanning = false;
                self.showing_saved = false;
            }
        }
    }

    fn active_hits(&self) -> &[u32] {
        if self.hits_filtered {
            &self.hits
        } else {
            &self.result_order
        }
    }

    fn show_scan(&mut self, scan: IndexedScan) {
        let selected_path = self.selected_entry().map(|entry| entry.path);
        let selected_record = self
            .selection
            .primary()
            .and_then(|row| self.active_hits().get(row))
            .and_then(|&id| self.index.as_ref()?.record(id as usize));
        self.hits = Vec::new();
        self.hits_filtered = false;
        self.selection.clear();
        self.marquee = None;
        self.date_labels.clear();
        // Freeing millions of entries takes a while; keep the UI responsive.
        if let Some(previous) = self.index.replace(scan.index) {
            std::thread::spawn(move || drop(previous));
        }
        self.result_order = scan.order;
        self.watch = scan.watch;
        self.live_warning = scan.warning;
        self.order_sort = scan.sort;
        self.unreadable = scan.unreadable;
        self.journal = scan.journal;
        self.dirty = scan.dirty;
        self.recompute();
        // Keep the selection when the fresh index replaces the saved one.
        // MFT indexes find it by record, which needs no path lookup table.
        if let (Some(path), Some(index)) = (selected_path, self.index.as_mut()) {
            let id = match selected_record {
                Some(record) => index.nodes_of_record(record).into_iter().find(|&id| index.path(id) == path),
                None if !index.has_records() => index.find(&path),
                None => None,
            };
            if let Some(id) = id {
                let target = id as u32;
                if let Some(row) = self.active_hits().iter().position(|&hit| hit == target) {
                    self.selection.set_single(row);
                }
            }
        }
    }

    fn poll_live(&mut self) {
        let Some(watch) = &self.watch else {
            return;
        };
        let mut changes = HashMap::new();
        let mut journal_changes = Vec::new();
        while let Ok(update) = watch.poll() {
            match update {
                live::Update::Paths(paths) => changes.extend(paths),
                live::Update::Journal(batch, state) => {
                    journal_changes.extend(batch);
                    self.journal = Some(state);
                }
                live::Update::Warning(warning) => self.live_warning = Some(warning),
                live::Update::Rescan => {
                    self.pending = Some(Action::Reindex);
                    return;
                }
            }
        }
        // The watcher may have captured an update before a file was recycled.
        changes.retain(|path, entry| {
            if !self.deleted_files.remove(path) {
                return true;
            }
            if entry.is_some() {
                let Ok(current) = scan::read_entry(path.clone()) else {
                    return false;
                };
                *entry = Some(current);
            }
            true
        });
        if !journal_changes.is_empty() {
            if let Some(index) = self.index.as_mut() {
                let applied = everyrust::usn::apply(index, journal_changes, |path| path.symlink_metadata().is_ok());
                self.apply_changes(applied);
            }
        }
        if !changes.is_empty() {
            if let Some(index) = self.index.as_mut() {
                let applied = live::apply_paths(index, changes);
                self.apply_changes(applied);
            }
        }
    }

    /// Updates the result order and the view after index changes.
    fn apply_changes(&mut self, applied: everyrust::usn::Applied) {
        if applied.is_empty() {
            return;
        }
        self.dirty = true;
        let snapshot = self.snapshot_selection();
        let selected_id = snapshot.focus_id;
        let Some(index) = self.index.as_mut() else {
            return;
        };
        // Removed slots and old names add up in a long session; rebuild the
        // index without them once they outweigh the live files.
        if index.dead_len() > 50_000 && index.dead_len() > index.live_len() {
            let nodes = index.compact();
            let selected_path = selected_id.map(|id| index.path(id as usize));
            let selected_record = selected_id.and_then(|id| index.record(id as usize));
            *index = SearchIndex::from_nodes(nodes, true);
            self.result_order = index.ids_u32();
            search::sort_hits_u32(index, &mut self.result_order, self.order_sort.0, self.order_sort.1);
            self.hits = Vec::new();
            self.hits_filtered = false;
            self.selection.clear();
            self.recompute();
            if let (Some(path), Some(index)) = (selected_path, self.index.as_mut()) {
                let id = match selected_record {
                    Some(record) => index.nodes_of_record(record).into_iter().find(|&id| index.path(id) == path),
                    None => index.find(&path),
                };
                if let Some(id) = id {
                    let target = id as u32;
                    if let Some(row) = self.active_hits().iter().position(|&hit| hit == target) {
                        self.selection.set_single(row);
                    }
                }
            }
            return;
        }
        live::update_order(index, &mut self.result_order, self.order_sort, &applied);
        self.selection.clear();
        self.hits = Vec::new();
        self.hits_filtered = false;
        self.recompute();
        self.restore_selection(snapshot);
    }

    fn snapshot_selection(&self) -> SelectionSnapshot {
        let hits = self.active_hits();
        let focus_id = self.selection.primary().and_then(|r| hits.get(r)).copied();
        let anchor_id = self.selection.anchor.and_then(|r| hits.get(r)).copied();
        let ids = if !self.selection.is_empty() && self.selection.len() <= 4096 {
            self.selection
                .iter_rows()
                .filter_map(|row| hits.get(row).copied())
                .collect()
        } else {
            HashSet::new()
        };
        SelectionSnapshot {
            ids,
            focus_id,
            anchor_id,
        }
    }

    fn restore_selection(&mut self, snapshot: SelectionSnapshot) {
        self.selection.clear();
        let hits = if self.hits_filtered {
            &self.hits
        } else {
            &self.result_order
        };
        if snapshot.ids.is_empty() {
            if let Some(focus_id) = snapshot.focus_id {
                if let Some(row) = hits.iter().position(|&hit| hit == focus_id) {
                    self.selection.set_single(row);
                }
            }
            return;
        }
        let mut focus = None;
        let mut anchor = None;
        let mut run_start: Option<usize> = None;
        let mut run_end = 0usize;
        for (row, &id) in hits.iter().enumerate() {
            if snapshot.ids.contains(&id) {
                match run_start {
                    Some(_) if row == run_end + 1 => run_end = row,
                    Some(start) => {
                        self.selection.ranges.push((start, run_end));
                        run_start = Some(row);
                        run_end = row;
                    }
                    None => {
                        run_start = Some(row);
                        run_end = row;
                    }
                }
                if snapshot.focus_id == Some(id) {
                    focus = Some(row);
                }
                if snapshot.anchor_id == Some(id) {
                    anchor = Some(row);
                }
            }
        }
        if let Some(start) = run_start {
            self.selection.ranges.push((start, run_end));
        }
        self.selection.focus = focus.or_else(|| self.selection.ranges.first().map(|&(a, _)| a));
        self.selection.anchor = anchor.or(self.selection.focus);
    }

    /// Saves the index when it changed, so the next start can use it.
    fn save_index(&mut self) {
        if !self.dirty {
            return;
        }
        if let (Some((file, root)), Some(index)) = (&self.saved_file, &self.index) {
            if everyrust::cache::save_index(file, root, index, self.journal).is_ok() {
                self.dirty = false;
            }
        }
    }

    fn recompute(&mut self) {
        let Some(index) = &self.index else {
            self.hits = Vec::new();
            self.hits_filtered = false;
            self.selection.clear();
            return;
        };
        let started = Instant::now();
        let trimmed = self.query.trim();
        let query = if trimmed.is_empty() {
            None
        } else {
            match Query::parse(trimmed, self.options) {
                Ok(query) => Some(query),
                Err(error) => {
                    self.status_error = Some(format!("{error:#}"));
                    return;
                }
            }
        };
        let sort = (self.sort, self.descending);
        if self.order_sort != sort {
            // Rebuild from index order to keep ties stable as sort keys change.
            self.result_order = index.ids_u32();
            search::sort_hits_u32(index, &mut self.result_order, sort.0, sort.1);
            self.order_sort = sort;
        }
        let snapshot = self.snapshot_selection();
        if let Some(query) = &query {
            self.hits = search::filter_ordered_u32(index, query, &self.result_order);
            self.hits_filtered = true;
        } else {
            self.hits = Vec::new();
            self.hits_filtered = false;
        }
        self.status_error = None;
        self.search_time = Some(started.elapsed());
        self.restore_selection(snapshot);
    }

    fn move_selection(&mut self, delta: isize, extend: bool) {
        let len = self.active_hits().len();
        if len == 0 {
            return;
        }
        let current = self.selection.primary().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, len as isize - 1) as usize;
        if extend {
            self.selection.select_range_to(next, false);
        } else {
            self.selection.set_single(next);
        }
        self.scroll_to_selection = true;
    }

    fn selected_entry(&self) -> Option<Entry> {
        let index = self.index.as_ref()?;
        let position = self.selection.primary()?;
        let entry_index = *self.active_hits().get(position)? as usize;
        Some(index.entry(entry_index))
    }

    fn copy_selected_paths(&self, ctx: &egui::Context) {
        let Some(index) = &self.index else {
            return;
        };
        if self.selection.is_empty() {
            return;
        }
        let hits = self.active_hits();
        let separator = if cfg!(windows) { "\r\n" } else { "\n" };
        let mut text = String::new();
        for row in self.selection.iter_rows() {
            if let Some(&id) = hits.get(row) {
                if !text.is_empty() {
                    text.push_str(separator);
                }
                text.push_str(&index.path(id as usize).display().to_string());
            }
        }
        if !text.is_empty() {
            ctx.copy_text(text);
        }
    }

    fn selected_summary(&self) -> (usize, u64, bool) {
        let Some(index) = &self.index else {
            return (0, 0, false);
        };
        let hits = self.active_hits();
        let count = self.selection.len();
        let mut total_size = 0u64;
        let mut has_file_size = false;
        // Summarize total size across selected files; cap work for huge Ctrl+A selections.
        for row in self.selection.iter_rows().take(100_000) {
            if let Some(&id) = hits.get(row) {
                let id = id as usize;
                if !index.is_dir(id) {
                    if let Some(size) = index.size(id) {
                        total_size = total_size.saturating_add(size);
                        has_file_size = true;
                    }
                }
            }
        }
        (count, total_size, has_file_size)
    }

    fn record_search(&mut self) {
        let query = self.query.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.recent_searches.retain(|existing| existing != &query);
        self.recent_searches.insert(0, query);
        self.recent_searches.truncate(10);
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let (
            down,
            up,
            page_down,
            page_up,
            shift,
            enter,
            ctrl_f,
            f5,
            escape,
            copy,
            open_folder,
            select_all,
        ) = ctx.input(|input| {
            let ctrl = input.modifiers.command || input.modifiers.ctrl;
            (
                input.key_pressed(Key::ArrowDown),
                input.key_pressed(Key::ArrowUp),
                input.key_pressed(Key::PageDown),
                input.key_pressed(Key::PageUp),
                input.modifiers.shift,
                input.key_pressed(Key::Enter),
                ctrl && input.key_pressed(Key::F),
                input.key_pressed(Key::F5),
                input.key_pressed(Key::Escape),
                // egui-winit reports Ctrl+C as a Copy event, not as a key press.
                input.events.iter().any(|event| matches!(event, egui::Event::Copy))
                    || ctrl && input.key_pressed(Key::C),
                ctrl && input.key_pressed(Key::O),
                ctrl && input.key_pressed(Key::A),
            )
        });

        if ctrl_f {
            self.focus_search = true;
        }
        if open_folder {
            self.pending = Some(Action::OpenFolder);
        }
        if f5 {
            self.pending = Some(Action::Reindex);
        }
        if escape {
            self.query.clear();
            self.focus_search = true;
        }
        if down {
            self.move_selection(1, shift);
        }
        if up {
            self.move_selection(-1, shift);
        }
        if page_down {
            self.move_selection(15, shift);
        }
        if page_up {
            self.move_selection(-15, shift);
        }
        if (down || up || page_down || page_up) && !self.selection.is_empty() {
            ctx.memory_mut(|memory| memory.surrender_focus(egui::Id::unique(SEARCH_FIELD_ID)));
        }
        let search_focused =
            ctx.memory(|memory| memory.has_focus(egui::Id::unique(SEARCH_FIELD_ID)));
        if select_all && !search_focused && !self.show_about {
            self.selection.select_all(self.active_hits().len());
        }
        if enter {
            self.record_search();
            self.pending = Some(Action::OpenSelected);
        }
        // Text selected in the search box is copied by the text field itself.
        if copy && !search_field_has_selection(ctx) {
            self.pending = Some(Action::CopySelectedPath);
        }
        if self.pending.is_none()
            && !self.scanning
            && !self.show_about
            && !self.focus_search
            && !search_focused
            && ctx.input(|input| {
                input.events.iter().any(|event| matches!(
                    event,
                    egui::Event::Key {
                        key: Key::Delete,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                        ..
                    }
                ))
            })
        {
            self.delete_selected_files();
        }
    }

    fn delete_selected_files(&mut self) {
        let Some(index) = &self.index else {
            return;
        };
        let hits = self.active_hits();
        let mut targets: Vec<(usize, PathBuf)> = Vec::new();
        for row in self.selection.iter_rows() {
            let Some(&raw_id) = hits.get(row) else {
                continue;
            };
            let id = raw_id as usize;
            if !index.is_dir(id) {
                targets.push((id, index.path(id)));
            }
        }
        if targets.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = targets.iter().map(|(_, path)| path.clone()).collect();
        match recycle_files(&paths) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                self.status_error = Some(format!("Could not delete selected files: {error}"));
                return;
            }
        }
        if self.watch.as_ref().is_some_and(|watch| !watch.is_journal()) {
            for path in paths {
                self.deleted_files.insert(path);
            }
        }
        let ids: Vec<usize> = targets.into_iter().map(|(id, _)| id).collect();
        if let Some(index) = self.index.as_mut() {
            let applied = everyrust::usn::Applied {
                removed: index.remove(&ids),
                ..Default::default()
            };
            self.apply_changes(applied);
        }
    }

    fn actions_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        for (label, action) in [
            ("Open Folder…", Action::OpenFolder),
            ("Open File List…", Action::OpenFileList),
            ("Export Results…", Action::Export),
            ("Reindex (F5)", Action::Reindex),
        ] {
            if ui.button(label).clicked() {
                self.pending = Some(action);
                ui.close();
            }
        }

        ui.separator();
        ui.menu_button("History", |ui| {
            if self.recent_searches.is_empty() {
                ui.weak("No search history");
            }
            for query in &self.recent_searches {
                if ui.button(query).clicked() {
                    self.query.clone_from(query);
                    self.focus_search = true;
                    ui.close();
                }
            }
        });
        ui.menu_button("Bookmarks", |ui| {
            let query = self.query.trim();
            if ui
                .add_enabled(!query.is_empty(), egui::Button::new("Add Current Search"))
                .clicked()
            {
                if !self.bookmarks.iter().any(|bookmark| bookmark == query) {
                    self.bookmarks.push(query.to_owned());
                }
                ui.close();
            }
            for bookmark in &self.bookmarks {
                if ui.button(bookmark).clicked() {
                    self.query.clone_from(bookmark);
                    self.focus_search = true;
                    ui.close();
                }
            }
        });

        ui.separator();
        if ui.checkbox(&mut self.dark, "Dark Theme").changed() {
            apply_theme(ctx, self.dark);
        }
        if !self.elevated && ui.button("Restart as Administrator…").clicked() {
            self.pending = Some(Action::RestartAsAdmin);
            ui.close();
        }
        if ui.button("About").clicked() {
            self.show_about = true;
            ui.close();
        }
    }

    fn apply_pending(&mut self, ctx: &egui::Context) {
        let Some(action) = self.pending.take() else {
            return;
        };
        match action {
            Action::OpenFolder => {
                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                    self.start_scan(folder, ctx);
                }
            }
            Action::OpenFileList => {
                if let Some(file) = rfd::FileDialog::new()
                    .add_filter("File lists (EFU, CSV, TXT)", &["efu", "csv", "txt"])
                    .pick_file()
                {
                    self.start_load_file_list(file, ctx);
                }
            }
            Action::Export => {
                if let Some(file) = rfd::FileDialog::new()
                    .set_file_name("everyrust-results.txt")
                    .add_filter("Text", &["txt"])
                    .save_file()
                {
                    if let Some(index) = &self.index {
                        let write_export = || -> std::io::Result<()> {
                            use std::io::{BufWriter, Write};
                            let out = std::fs::File::create(&file)?;
                            let mut writer = BufWriter::new(out);
                            for &hit in self.active_hits() {
                                writeln!(writer, "{}", index.path(hit as usize).display())?;
                            }
                            writer.flush()
                        };
                        if let Err(error) = write_export() {
                            self.status_error =
                                Some(format!("Could not export to {}: {error}", file.display()));
                        }
                    }
                }
            }
            Action::Reindex => {
                if let Some(source) = self.last_scan_source.clone() {
                    if source.is_dir() {
                        self.start_scan(source, ctx);
                    } else {
                        self.start_load_file_list(source, ctx);
                    }
                }
            }
            Action::OpenSelected => {
                if let Some(entry) = self.selected_entry() {
                    open_path(&entry.path);
                }
            }
            Action::CopySelectedPath => {
                self.copy_selected_paths(ctx);
            }
            Action::RestartAsAdmin => {
                let arguments: Vec<String> = std::env::args().skip(1).collect();
                relaunch_as_admin(&arguments);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root_ui.ctx().clone();
        if ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        self.poll_scan();
        if self.pending.is_none() {
            self.poll_live();
        }
        self.handle_keys(&ctx);

        if self.query != self.last_query || self.options != self.last_options {
            self.last_query = self.query.clone();
            self.last_options = self.options;
            self.recompute();
        }

        let palette = Palette::new(self.dark);
        egui::Panel::top("toolbar")
            .frame(
                egui::Frame::new()
                    .fill(palette.header_bg)
                    .inner_margin(egui::Margin::symmetric(5, 4)),
            )
            .show(root_ui, |ui| {
                let response = ui.add_sized(
                    [ui.available_width(), 24.0],
                    egui::TextEdit::singleline(&mut self.query)
                        .id(egui::Id::unique(SEARCH_FIELD_ID))
                        .align(Align2::LEFT_CENTER)
                        .margin(egui::Margin::symmetric(6, 2))
                        .desired_width(f32::INFINITY),
                );
                if self.focus_search {
                    response.request_focus();
                    self.focus_search = false;
                }
                response.context_menu(|ui| {
                    ui.menu_button("Filters", |ui| {
                        ui.checkbox(&mut self.options.case_sensitive, "Match Case");
                        ui.checkbox(&mut self.options.whole_word, "Match Whole Word");
                        ui.checkbox(&mut self.options.match_path, "Match Path");
                        ui.checkbox(&mut self.options.regex, "Regular Expression");
                    });
                    if ui.button("Clear Search").clicked() {
                        self.query.clear();
                        self.focus_search = true;
                        ui.close();
                    }
                    ui.separator();
                    self.actions_menu(ui, &ctx);
                });
            });

        egui::Panel::bottom("statusbar")
            .frame(
                egui::Frame::new()
                    .fill(palette.header_bg)
                    .inner_margin(egui::Margin::symmetric(8, 2)),
            )
            .show(root_ui, |ui| {
                ui.horizontal(|ui| {
                    let count = self.active_hits().len();
                    ui.label(
                        RichText::new(format!(
                            "{} item{}",
                            format_count(count as u64),
                            if count == 1 { "" } else { "s" }
                        ))
                        .size(12.0),
                    );
                    if self.unreadable > 0 {
                        ui.label(
                            RichText::new(format!(
                                "· {} inaccessible",
                                format_count(self.unreadable as u64),
                            ))
                            .size(12.0)
                            .weak(),
                        );
                    }
                    if let Some(error) = &self.status_error {
                        ui.label(RichText::new(error).size(12.0).color(Color32::from_rgb(190, 40, 40)));
                    }
                    if let Some(warning) = &self.live_warning {
                        ui.weak(warning);
                    }
                    if self.scanning {
                        ui.spinner();
                        ui.weak(if self.showing_saved { "Updating…" } else { "Scanning…" });
                    }
                    let (sel_count, sel_bytes, has_sel_size) = self.selected_summary();
                    if sel_count > 1 {
                        ui.label(
                            RichText::new(format!("· {} selected", format_count(sel_count as u64)))
                                .size(12.0),
                        );
                        if has_sel_size {
                            ui.separator();
                            ui.label(format!("Total size: {}", status_size(sel_bytes)));
                        }
                    } else if let Some(entry) = self.selected_entry() {
                        if let Some(bytes) = entry.size.filter(|_| !entry.is_dir) {
                            ui.separator();
                            ui.label(format!("Size: {}", status_size(bytes)));
                        }
                        if let Some(date) = entry.modified {
                            let date = local_datetime(date);
                            if !date.is_empty() {
                                ui.separator();
                                ui.label(format!("Date Modified: {date}"));
                            }
                        }
                        ui.separator();
                        ui.add(
                            egui::Label::new(format!("Path: {}", status_folder(&entry))).truncate(),
                        );
                    }
                });
            });

        let sort = self.sort;
        let descending = self.descending;
        let scroll_to_selection = self.scroll_to_selection;
        self.scroll_to_selection = false;
        let event = egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette.bg))
            .show(root_ui, |ui| match &self.index {
                None => {
                    ui.centered_and_justified(|ui| {
                        let text = if self.scanning {
                            "Scanning the folder…"
                        } else {
                            "Right-click the search field to open a folder or file list."
                        };
                        ui.label(RichText::new(text).size(14.0).weak());
                    });
                    TableEvent::default()
                }
                Some(index) => {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let width = ui
                        .available_width()
                        .max(self.column_widths.iter().sum());
                    let active_hits = if self.hits_filtered {
                        &self.hits
                    } else {
                        &self.result_order
                    };
                    let no_drag_scroll = egui::scroll_area::ScrollSource {
                        drag: egui::scroll_area::DragScroll::Never,
                        ..Default::default()
                    };
                    egui::ScrollArea::horizontal()
                        .auto_shrink([false, false])
                        .scroll_source(no_drag_scroll)
                        .show(ui, |ui| {
                            ui.set_min_width(width);
                            draw_table(
                                ui,
                                index,
                                active_hits,
                                &mut self.selection,
                                &mut self.marquee,
                                sort,
                                descending,
                                &palette,
                                width,
                                &mut self.column_widths,
                                scroll_to_selection,
                                &self.icons,
                                &mut self.date_labels,
                            )
                        })
                        .inner
                }
            })
            .inner;

        if let Some(clicked) = event.sort_click {
            if clicked == self.sort {
                self.descending = !self.descending;
            } else {
                self.sort = clicked;
                self.descending = clicked == SortKey::Size;
            }
            self.recompute();
        }
        if event.focus_table {
            ctx.memory_mut(|memory| memory.surrender_focus(egui::Id::unique(SEARCH_FIELD_ID)));
        }
        if let Some(row) = event.open {
            self.selection.set_single(row);
            self.record_search();
            if let Some(entry) = self.selected_entry() {
                open_path(&entry.path);
            }
        }
        if let Some(row) = event.open_containing {
            if !self.selection.contains(row) {
                self.selection.set_single(row);
            }
            if let Some(&id) = self.active_hits().get(row) {
                if let Some(index) = &self.index {
                    let entry = index.entry(id as usize);
                    if entry.is_dir {
                        let _ = std::process::Command::new("explorer").arg(&entry.path).spawn();
                    } else {
                        reveal_path(&entry.path);
                    }
                }
            }
        }
        if event.copy_selected {
            self.copy_selected_paths(&ctx);
        }

        if self.show_about {
            let last_search = self.search_time;
            egui::Window::new("About")
                .collapsible(false)
                .resizable(false)
                .open(&mut self.show_about)
                .show(&ctx, |ui| {
                    ui.heading("EveryRust");
                    ui.label("Fast local file search.");
                    ui.label(format!("everyrust {}", env!("CARGO_PKG_VERSION")));
                    if let Some(took) = last_search {
                        ui.label(format!(
                            "Last search took {:.2} ms",
                            took.as_secs_f64() * 1000.0
                        ));
                    }
                });
        }

        self.apply_pending(&ctx);

        if self.scanning {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.watch = None;
        self.receiver = None;
        self.save_index();
    }
}

#[derive(Default)]
struct TableEvent {
    focus_table: bool,
    open: Option<usize>,
    open_containing: Option<usize>,
    copy_selected: bool,
    sort_click: Option<SortKey>,
}

#[derive(Clone, Copy)]
struct Palette {
    bg: Color32,
    text: Color32,
    header_bg: Color32,
    header_text: Color32,
    active_header_bg: Color32,
    border: Color32,
    hover: Color32,
    sorted_column_bg: Color32,
    selected_bg: Color32,
    selected_text: Color32,
    selected_outline: Color32,
}

impl Palette {
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                bg: Color32::BLACK,
                text: Color32::from_rgb(228, 233, 239),
                header_bg: Color32::from_gray(23),
                header_text: Color32::from_rgb(197, 206, 217),
                active_header_bg: Color32::from_gray(40),
                border: Color32::from_gray(49),
                hover: Color32::from_gray(34),
                sorted_column_bg: Color32::from_gray(15),
                selected_bg: Color32::from_gray(99),
                selected_text: Color32::WHITE,
                selected_outline: Color32::from_gray(235),
            }
        } else {
            Self {
                bg: Color32::WHITE,
                text: Color32::from_rgb(30, 30, 30),
                header_bg: Color32::from_rgb(243, 243, 243),
                header_text: Color32::from_rgb(30, 30, 30),
                active_header_bg: Color32::from_gray(66),
                border: Color32::from_rgb(214, 214, 214),
                hover: Color32::from_gray(232),
                sorted_column_bg: Color32::from_gray(245),
                selected_bg: Color32::from_gray(224),
                selected_text: Color32::from_gray(22),
                selected_outline: Color32::from_gray(68),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_table(
    ui: &mut egui::Ui,
    index: &SearchIndex,
    hits: &[u32],
    selection: &mut Selection,
    marquee: &mut Option<MarqueeDrag>,
    sort: SortKey,
    descending: bool,
    palette: &Palette,
    width: f32,
    column_widths: &mut [f32; 4],
    scroll_to_selection: bool,
    icons: &IconCache,
    date_labels: &mut HashMap<u64, String>,
) -> TableEvent {
    let mut event = TableEvent::default();
    let widths = *column_widths;
    let table_width: f32 = widths.iter().sum();
    let cap_galley = ui.painter().layout_no_wrap(
        "H0".to_owned(),
        FontId::proportional(FONT_SIZE),
        Color32::TRANSPARENT,
    );
    let cap_center_y = if cap_galley.mesh_bounds.is_positive() {
        cap_galley.mesh_bounds.center().y
    } else {
        cap_galley.size().y / 2.0
    };

    let (header_rect, _) = ui.allocate_exact_size(Vec2::new(width, HEADER_HEIGHT), Sense::hover());
    let blank_header = Rect::from_min_max(
        header_rect.left_top() + Vec2::new(table_width, 0.0),
        header_rect.right_bottom(),
    );
    if blank_header.is_positive()
        && ui
            .interact(
                blank_header,
                ui.make_persistent_id("blank-header"),
                Sense::click(),
            )
            .clicked()
    {
        selection.clear();
    }
    let painter = ui.painter();
    painter.rect_filled(header_rect, 0.0, palette.header_bg);
    painter.line_segment(
        [header_rect.left_bottom(), header_rect.right_bottom()],
        Stroke::new(1.0, palette.border),
    );

    let mut x = header_rect.left();
    for (column, ((key, label, min_width), column_width)) in [
        (SortKey::Name, "Name", 84.0),
        (SortKey::Path, "Path", 80.0),
        (SortKey::Size, "Size", 76.0),
        (SortKey::Modified, "Date Modified", 120.0),
    ]
    .into_iter()
    .zip(widths)
    .enumerate()
    {
        let cell = Rect::from_min_size(
            Pos2::new(x, header_rect.top()),
            Vec2::new(column_width, header_rect.height()),
        );
        let mut button_rect = cell;
        button_rect.max.x -= COLUMN_GRIP;
        if column > 0 {
            button_rect.min.x += COLUMN_GRIP;
        }
        let response = ui.interact(
            button_rect,
            ui.make_persistent_id(("column-header", column)),
            Sense::click(),
        );
        let grip = Rect::from_center_size(
            cell.right_center(),
            Vec2::new(COLUMN_GRIP * 2.0, HEADER_HEIGHT),
        );
        let resize = ui
            .interact(
                grip,
                ui.make_persistent_id(("column-grip", column)),
                Sense::drag(),
            )
            .on_hover_and_drag_cursor(egui::CursorIcon::ResizeColumn);
        if resize.hovered() || resize.dragged() {
            ui.ctx().set_cursor_image(Some(column_resize_cursor().clone()));
        }
        if resize.dragged() {
            column_widths[column] = (column_width + resize.drag_delta().x).max(min_width);
            ui.ctx().request_repaint();
        }
        let active = sort == key;
        if active {
            ui.painter().rect_filled(cell, 0.0, palette.active_header_bg);
        } else if response.hovered() {
            ui.painter().rect_filled(cell, 0.0, palette.hover);
        }
        if active {
            let column_body = Rect::from_min_max(
                cell.left_bottom(),
                Pos2::new(cell.right(), ui.max_rect().bottom()),
            );
            ui.painter().rect_filled(column_body, 0.0, palette.sorted_column_bg);
            let arrow_center = Pos2::new(cell.center().x, cell.top() + 5.0);
            let direction = if descending { 1.0 } else { -1.0 };
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    arrow_center + Vec2::new(-3.0, -2.0 * direction),
                    arrow_center + Vec2::new(3.0, -2.0 * direction),
                    arrow_center + Vec2::new(0.0, 2.0 * direction),
                ],
                ACCENT,
                Stroke::NONE,
            ));
        }
        let divider = if resize.hovered() || resize.dragged() {
            ACCENT
        } else {
            palette.border
        };
        ui.painter().line_segment(
            [cell.right_top(), cell.right_bottom()],
            Stroke::new(1.0, divider),
        );
        let (text_x, align) = if key == SortKey::Size {
            (cell.right() - 6.0, Align2::RIGHT_TOP)
        } else {
            (cell.left() + 6.0, Align2::LEFT_TOP)
        };
        let text_y = (cell.center().y - cap_center_y).round_to_pixels(ui.pixels_per_point());
        ui.painter().text(
            Pos2::new(text_x, text_y),
            align,
            label,
            FontId::proportional(FONT_SIZE),
            if active { ACCENT } else { palette.header_text },
        );
        if response.clicked() {
            event.sort_click = Some(key);
        }
        x += column_width;
    }

    if hits.is_empty() {
        ui.centered_and_justified(|ui| ui.weak("No results"));
        return event;
    }

    // Reuse formatted local timestamps across frames without retaining a
    // label for every entry in the index.
    if date_labels.len() >= 4096 {
        date_labels.clear();
    }
    let no_drag_scroll = egui::scroll_area::ScrollSource {
        drag: egui::scroll_area::DragScroll::Never,
        ..Default::default()
    };
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .scroll_source(no_drag_scroll)
        .show_viewport(ui, |ui, viewport| {
            let start = ui.max_rect().min;
            let width = ui.available_width();
            let rows_height = hits.len() as f32 * ROW_STRIDE;
            ui.set_height(rows_height);
            let visible = viewport.translate(start.to_vec2()).intersect(ui.clip_rect());
            let (primary_down, primary_pressed, press_origin, pointer_pos, modifiers) = ui.input(|i| {
                (
                    i.pointer.primary_down(),
                    i.pointer.button_pressed(PointerButton::Primary),
                    i.pointer.press_origin(),
                    i.pointer.latest_pos().or(i.pointer.interact_pos()),
                    i.modifiers,
                )
            });
            let popup_open = egui::Popup::is_any_open(ui.ctx());
            let mut suppress_click = false;
            if primary_pressed && !popup_open {
                if let Some(pos) = press_origin.or(pointer_pos).filter(|&p| {
                    visible.contains(p)
                        && ui
                            .ctx()
                            .layer_id_at(p)
                            .is_none_or(|layer| layer == ui.layer_id())
                }) {
                    let origin_in_table = Pos2::new(pos.x - start.x, pos.y - start.y);
                    let additive = modifiers.ctrl || modifiers.command || modifiers.shift;
                    let base = if additive {
                        selection.clone()
                    } else {
                        Selection::default()
                    };
                    *marquee = Some(MarqueeDrag {
                        origin_in_table,
                        current_in_table: origin_in_table,
                        active: false,
                        base,
                    });
                }
            }
            if primary_down {
                if let Some(drag) = marquee.as_mut() {
                    if let Some(pos) = pointer_pos {
                        drag.current_in_table = Pos2::new(pos.x - start.x, pos.y - start.y);
                        if !drag.active
                            && (drag.current_in_table - drag.origin_in_table).length()
                                > MARQUEE_THRESHOLD
                        {
                            drag.active = true;
                            event.focus_table = true;
                        }
                        if drag.active {
                            *selection = drag.base.clone();
                            if let Some((first, last)) = marquee_row_range(
                                drag.origin_in_table,
                                drag.current_in_table,
                                table_width,
                                hits.len(),
                            ) {
                                selection.add_range(first, last);
                                let dragging_down =
                                    drag.current_in_table.y >= drag.origin_in_table.y;
                                selection.anchor = Some(if dragging_down { first } else { last });
                                selection.focus = Some(if dragging_down { last } else { first });
                            }
                            let edge = 14.0;
                            let mut scroll_delta = 0.0f32;
                            if pos.y < visible.top() + edge {
                                scroll_delta =
                                    ((visible.top() + edge - pos.y) * 0.8).clamp(2.0, 24.0);
                            } else if pos.y > visible.bottom() - edge {
                                scroll_delta =
                                    -((pos.y - (visible.bottom() - edge)) * 0.8).clamp(2.0, 24.0);
                            }
                            if scroll_delta != 0.0 {
                                ui.scroll_with_delta_animation(
                                    Vec2::new(0.0, scroll_delta),
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                            ui.ctx().request_repaint();
                        }
                    }
                }
            } else if let Some(drag) = marquee.take() {
                if drag.active {
                    suppress_click = true;
                }
            }
            let marquee_active = marquee.as_ref().is_some_and(|m| m.active);
            let blank_areas = [
                (
                    "below-results",
                    Rect::from_min_max(
                        Pos2::new(visible.left(), start.y + rows_height),
                        visible.max,
                    ),
                ),
                (
                    "beside-results",
                    Rect::from_min_max(
                        Pos2::new(start.x + table_width, visible.top()),
                        Pos2::new(visible.right(), start.y + rows_height),
                    ),
                ),
            ];
            let mut clear_on_blank = false;
            for (id, area) in blank_areas {
                let area = area.intersect(visible);
                if area.is_positive() {
                    clear_on_blank |= ui
                        .interact(area, ui.make_persistent_id(id), Sense::click())
                        .clicked();
                }
            }
            if clear_on_blank
                && !suppress_click
                && !marquee_active
                && !modifiers.ctrl
                && !modifiers.command
                && !modifiers.shift
            {
                selection.clear();
            }
            let range = visible_rows(viewport.y_range(), hits.len());
            if let Some(row) = selection.primary().filter(|_| scroll_to_selection) {
                let row_rect = Rect::from_min_size(
                    start + Vec2::new(0.0, row as f32 * ROW_STRIDE),
                    Vec2::new(width, ROW_STRIDE),
                );
                ui.scroll_to_rect(row_rect, Some(Align::Center));
            }
            let visible_rect = Rect::from_min_max(
                start + Vec2::new(0.0, range.start as f32 * ROW_STRIDE),
                start + Vec2::new(width, range.end as f32 * ROW_STRIDE),
            );
            let focus_row = selection.primary();
            ui.scope_builder(egui::UiBuilder::new().max_rect(visible_rect), |ui| {
                ui.skip_ahead_auto_ids(range.start);
                for row in range {
                    let hit_id = hits[row] as usize;
                    let entry = index.entry(hit_id);
                    let (rect, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), ROW_STRIDE),
                        Sense::hover(),
                    );
                    let content_rect = Rect::from_min_size(
                        rect.min,
                        Vec2::new(table_width, rect.height()),
                    );
                    let response = ui.interact(
                        content_rect,
                        ui.make_persistent_id(("file", hits[row])),
                        Sense::click(),
                    );
                    let is_selected = selection.contains(row);
                    let is_focused = is_selected && focus_row == Some(row);
                    let hovered = response.hovered() && !is_selected && !marquee_active;
                    let background = if is_selected {
                        palette.selected_bg
                    } else if hovered {
                        palette.hover
                    } else {
                        Color32::TRANSPARENT
                    };
                    let highlight_rect = Rect::from_min_max(
                        Pos2::new(
                            (rect.left() + ROW_ICON_SIZE + 4.0).min(content_rect.right()),
                            content_rect.top(),
                        ),
                        content_rect.right_bottom(),
                    );
                    if background != Color32::TRANSPARENT && highlight_rect.is_positive() {
                        ui.painter().rect_filled(highlight_rect, 0.0, background);
                    }
                    if is_focused && highlight_rect.is_positive() {
                        paint_selection_outline(ui, highlight_rect, palette.selected_outline);
                    }
                    let color = if is_selected {
                        palette.selected_text
                    } else {
                        palette.text
                    };

                    let icon_rect = Rect::from_min_size(
                        Pos2::new(
                            rect.left() + 3.0,
                            rect.center().y - ROW_ICON_SIZE / 2.0,
                        ),
                        Vec2::splat(ROW_ICON_SIZE),
                    );
                    let icon_rect = icon_rect.round_to_pixels(ui.pixels_per_point());
                    let opacity = 255;
                    if let Some(texture) = icons.texture_id(ui.ctx(), &entry) {
                        ui.painter().image(
                            texture,
                            icon_rect,
                            egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::from_white_alpha(opacity),
                        );
                    } else {
                        paint_icon(ui, icon_rect, entry.is_dir, opacity);
                    }

                    let mut x = rect.left();
                    let values = [
                        entry.name_string(),
                        containing_folder(&entry).display().to_string(),
                        human_size(entry.size, entry.is_dir),
                        entry
                            .modified
                            .map(|time| {
                                date_labels.entry(time).or_insert_with(|| local_datetime(time)).clone()
                            })
                            .unwrap_or_default(),
                    ];
                    for (column, (value, column_width)) in values.into_iter().zip(widths).enumerate() {
                        if !value.is_empty() {
                            let inset = if column == 0 {
                                ROW_ICON_SIZE + 6.0
                            } else {
                                6.0
                            };
                            let mut job = egui::text::LayoutJob::simple_singleline(
                                value,
                                FontId::proportional(FONT_SIZE),
                                color,
                            );
                            job.wrap = egui::text::TextWrapping::truncate_at_width(
                                column_width - inset - 6.0,
                            );
                            let galley = ui.painter().layout_job(job);
                            let text_x = if column == 2 {
                                x + column_width - 6.0 - galley.size().x
                            } else {
                                x + inset
                            };
                            let text_y = rect.center().y - cap_center_y;
                            let origin = Pos2::new(text_x, text_y).round_to_pixels(ui.pixels_per_point());
                            ui.painter().galley(origin, galley, color);
                        }
                        x += column_width;
                    }

                    if !suppress_click && !marquee_active && response.clicked() {
                        let ctrl = modifiers.ctrl || modifiers.command;
                        if modifiers.shift {
                            selection.select_range_to(row, ctrl);
                        } else if ctrl {
                            selection.toggle(row);
                        } else {
                            selection.set_single(row);
                        }
                        event.focus_table = true;
                    }
                    if response.secondary_clicked() && !selection.contains(row) {
                        selection.set_single(row);
                        event.focus_table = true;
                    }
                    if response.double_clicked() {
                        event.open = Some(row);
                    }
                    let copy_label = if selection.len() > 1 {
                        format!("Copy Paths ({})", selection.len())
                    } else {
                        "Copy Path".to_owned()
                    };
                    egui::Popup::context_menu(&response)
                        .width(146.0)
                        .frame(
                            egui::Frame::new()
                                .fill(palette.header_bg)
                                .stroke(Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::symmetric(2, 3)),
                        )
                        .show(|ui| {
                            ui.set_width(142.0);
                            ui.spacing_mut().item_spacing.y = 0.0;
                            let open_button = egui::Button::new("Open Folder")
                                .frame_when_inactive(false)
                                .min_size(Vec2::new(ui.available_width(), 23.0));
                            if ui.add(open_button).clicked() {
                                event.open_containing = Some(row);
                                ui.close();
                            }
                            let copy_button = egui::Button::new(copy_label)
                                .frame_when_inactive(false)
                                .min_size(Vec2::new(ui.available_width(), 23.0));
                            if ui.add(copy_button).clicked() {
                                event.copy_selected = true;
                                ui.close();
                            }
                        });
                }
            });
            if let Some(drag) = marquee.as_ref().filter(|d| d.active) {
                let rect = Rect::from_two_pos(
                    start + drag.origin_in_table.to_vec2(),
                    start + drag.current_in_table.to_vec2(),
                )
                .intersect(visible);
                if rect.is_positive() {
                    let painter = ui.painter().with_clip_rect(visible);
                    painter.rect_filled(
                        rect,
                        0.0,
                        Color32::from_rgba_unmultiplied(0, 120, 215, 45),
                    );
                    painter.rect_stroke(
                        rect,
                        0.0,
                        Stroke::new(1.0, Color32::from_rgb(0, 120, 215)),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        });

    event
}

fn marquee_row_range(
    origin_in_table: Pos2,
    current_in_table: Pos2,
    table_width: f32,
    total: usize,
) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    let x_min = origin_in_table.x.min(current_in_table.x);
    let x_max = origin_in_table.x.max(current_in_table.x);
    if x_max < 0.0 || x_min > table_width {
        return None;
    }
    let y_min = origin_in_table.y.min(current_in_table.y);
    let y_max = origin_in_table.y.max(current_in_table.y);
    let rows_height = total as f32 * ROW_STRIDE;
    if y_max < 0.0 || y_min >= rows_height {
        return None;
    }
    let first = ((y_min.max(0.0) / ROW_STRIDE).floor() as usize).min(total - 1);
    let clamped_max = y_max.min(rows_height - 0.001).max(0.0);
    let last = ((clamped_max / ROW_STRIDE).floor() as usize).min(total - 1);
    (first <= last).then_some((first, last))
}

fn visible_rows(viewport: egui::emath::Rangef, total: usize) -> std::ops::Range<usize> {
    let stride = f64::from(ROW_STRIDE);
    let first = ((f64::from(viewport.min) / stride).floor() as usize).min(total);
    if viewport.max <= viewport.min {
        return first..first;
    }
    let end = ((f64::from(viewport.max) / stride).ceil() as usize).min(total);
    first..end
}

fn column_resize_cursor() -> &'static egui::CustomCursorImage {
    static CURSOR: OnceLock<egui::CustomCursorImage> = OnceLock::new();
    CURSOR.get_or_init(|| {
        const INK: [&str; 13] = [
            "........#........",
            "........#........",
            "........#........",
            "....#...#...#....",
            "...##...#...##...",
            "..###...#...###..",
            ".######.#.######.",
            "..###...#...###..",
            "...##...#...##...",
            "....#...#...#....",
            "........#........",
            "........#........",
            "........#........",
        ];
        let width = INK[0].len() + 2;
        let height = INK.len() + 2;
        let mut rgba = vec![0; width * height * 4];
        let mut ink_pixels = Vec::new();
        for (y, row) in INK.iter().enumerate() {
            for (x, byte) in row.bytes().enumerate() {
                if byte == b'#' {
                    ink_pixels.push((x + 1, y + 1));
                }
            }
        }
        // Outline the cursor in white so it stays legible over dark rows.
        for &(x, y) in &ink_pixels {
            for outline_y in y - 1..=y + 1 {
                let start = 4 * (outline_y * width + x - 1);
                rgba[start..start + 12].fill(255);
            }
        }
        for (x, y) in ink_pixels {
            let start = 4 * (y * width + x);
            rgba[start..start + 4].copy_from_slice(&[0, 0, 0, 255]);
        }
        egui::CustomCursorImage {
            rgba: rgba.into(),
            size: [width as u16, height as u16],
            hotspot: [(width / 2) as u16, (height / 2) as u16],
        }
    })
}

fn paint_selection_outline(ui: &egui::Ui, rect: Rect, color: Color32) {
    let scale = ui.pixels_per_point();
    let bounds = rect.round_to_pixels(scale);
    let width = (bounds.width() * scale).round() as usize;
    let height = (bounds.height() * scale).round() as usize;
    if width == 0 || height < 2 {
        return;
    }
    let pixel = 1.0 / scale;
    let mut mesh = egui::Mesh::default();
    let mut dot = |x, y| {
        let origin = bounds.min + Vec2::new(x as f32 * pixel, y as f32 * pixel);
        mesh.add_colored_rect(Rect::from_min_size(origin, Vec2::splat(pixel)), color);
    };
    for x in (0..width).step_by(2) {
        dot(x, 0);
        dot(x, height - 1);
    }
    for y in (2..height - 1).step_by(2) {
        dot(0, y);
        dot(width - 1, y);
    }
    ui.painter().add(egui::Shape::mesh(mesh));
}

fn paint_icon(ui: &egui::Ui, rect: Rect, is_dir: bool, opacity: u8) {
    let mut painter = ui.painter().clone();
    painter.set_opacity(f32::from(opacity) / 255.0);
    if is_dir {
        let tab = Rect::from_min_size(
            rect.left_top() + Vec2::new(0.0, 1.0),
            Vec2::new(rect.width() * 0.5, 3.5),
        );
        painter.rect_filled(tab, 1.0, Color32::from_rgb(222, 168, 42));
        let body = Rect::from_min_size(
            rect.left_top() + Vec2::new(0.0, 3.5),
            Vec2::new(rect.width(), rect.height() - 3.5),
        );
        painter.rect_filled(body, 1.5, Color32::from_rgb(247, 196, 61));
        let highlight = Rect::from_min_size(
            body.left_top() + Vec2::new(1.0, 1.0),
            Vec2::new(body.width() - 2.0, 1.5),
        );
        painter.rect_filled(highlight, 1.0, Color32::from_rgb(255, 219, 110));
    } else {
        let page = rect.shrink2(Vec2::new(1.5, 0.5));
        painter.rect_filled(page, 1.0, Color32::from_rgb(238, 238, 238));
        painter.rect_filled(
            Rect::from_min_size(page.left_top(), Vec2::new(1.0, page.height())),
            0.0,
            Color32::from_rgb(170, 170, 170),
        );
        painter.rect_filled(
            Rect::from_min_size(page.right_top() - Vec2::new(1.0, 0.0), Vec2::new(1.0, page.height())),
            0.0,
            Color32::from_rgb(170, 170, 170),
        );
        painter.rect_filled(
            Rect::from_min_size(page.left_top(), Vec2::new(page.width(), 1.0)),
            0.0,
            Color32::from_rgb(170, 170, 170),
        );
        let fold = 4.0;
        painter.add(egui::Shape::convex_polygon(
            vec![
                page.right_top() + Vec2::new(-fold, 0.0),
                page.right_top() + Vec2::new(0.0, fold),
                page.right_top(),
            ],
            Color32::from_rgb(200, 200, 200),
            Stroke::NONE,
        ));
    }
}

fn format_count(mut count: u64) -> String {
    let mut digits = [0u8; 20];
    let mut pos = digits.len();
    loop {
        pos -= 1;
        digits[pos] = b'0' + (count % 10) as u8;
        count /= 10;
        if count == 0 {
            break;
        }
    }
    let slice = &digits[pos..];
    let mut result = String::with_capacity(slice.len() + slice.len() / 3);
    for (index, &byte) in slice.iter().enumerate() {
        if index > 0 && (slice.len() - index).is_multiple_of(3) {
            result.push(' ');
        }
        result.push(char::from(byte));
    }
    result
}

fn containing_folder(entry: &Entry) -> &Path {
    entry.path.parent().unwrap_or(&entry.path)
}

fn status_folder(entry: &Entry) -> String {
    let mut folder = containing_folder(entry).display().to_string();
    if matches!(folder.as_bytes(), [letter, b':', b'\\' | b'/'] if letter.is_ascii_alphabetic()) {
        folder.truncate(2);
    }
    folder
}

fn human_size(size: Option<u64>, is_dir: bool) -> String {
    if is_dir {
        return String::new();
    }
    let Some(bytes) = size else {
        return String::new();
    };
    let kilobytes = bytes.div_ceil(1024);
    format!("{} KB", format_count(kilobytes))
}

fn status_size(bytes: u64) -> String {
    for (factor, unit) in [(1 << 40, "TB"), (1 << 30, "GB"), (1 << 20, "MB"), (1 << 10, "KB")] {
        if bytes >= factor {
            let value = format!("{:.2}", bytes as f64 / factor as f64).replace('.', ",");
            return format!("{value} {unit}");
        }
    }
    format!("{bytes} B")
}

fn local_datetime(filetime: u64) -> String {
    let seconds = timeutil::filetime_to_unix_secs(filetime);
    match chrono::DateTime::from_timestamp(seconds, 0) {
        Some(utc) => {
            let local: chrono::DateTime<chrono::Local> = utc.into();
            local.format("%d.%m.%Y %H:%M").to_string()
        }
        None => String::new(),
    }
}

/// Builds the initial result order for a loaded index.
fn build_scan(
    mut index: SearchIndex,
    unreadable: usize,
    sort: (SortKey, bool),
    watch: Option<live::Watch>,
    warning: Option<String>,
    journal: Option<JournalState>,
    dirty: bool,
) -> IndexedScan {
    index.strip_extra_meta();
    let mut order = index.ids_u32();
    search::sort_hits_u32(&index, &mut order, sort.0, sort.1);
    IndexedScan {
        index,
        unreadable,
        order,
        sort,
        watch,
        warning,
        journal,
        dirty,
    }
}

/// Brings a saved MFT index up to date from the change journal. `None` when
/// the journal cannot be used; then the caller scans again.
#[cfg(windows)]
fn catch_up(
    root: &Path,
    saved: &mut everyrust::cache::Saved,
    sort: (SortKey, bool),
    ctx: &egui::Context,
) -> Option<IndexedScan> {
    let state = saved.journal?;
    if !saved.index.has_records() {
        return None;
    }
    let letter = everyrust::mft::drive_root_letter(root)?;
    let journal = everyrust::usn::Journal::open(letter).ok()?;
    let (changes, state) = journal.read(state).ok()?;
    let index = std::mem::replace(&mut saved.index, SearchIndex::new(Vec::new(), false));
    let mut index = index;
    let applied = everyrust::usn::apply(&mut index, changes, |path| path.symlink_metadata().is_ok());
    let watch = live::Watch::journal(journal, state, ctx.clone());
    Some(build_scan(index, 0, sort, Some(watch), None, Some(state), !applied.is_empty()))
}

#[cfg(not(windows))]
fn catch_up(
    _root: &Path,
    _saved: &mut everyrust::cache::Saved,
    _sort: (SortKey, bool),
    _ctx: &egui::Context,
) -> Option<IndexedScan> {
    None
}

/// Live updates after a full scan of a drive: the change journal when the
/// MFT was read, else file system notifications.
#[cfg(windows)]
fn start_watch(root: &Path, journal: Option<JournalState>, ctx: &egui::Context) -> (Option<live::Watch>, Option<String>) {
    if let (Some(state), Some(letter)) = (journal, everyrust::mft::drive_root_letter(root)) {
        if let Ok(journal) = everyrust::usn::Journal::open(letter) {
            return (Some(live::Watch::journal(journal, state, ctx.clone())), None);
        }
    }
    live::Watch::start(&[root.to_path_buf()], ctx.clone())
}

#[cfg(not(windows))]
fn start_watch(root: &Path, _journal: Option<JournalState>, ctx: &egui::Context) -> (Option<live::Watch>, Option<String>) {
    live::Watch::start(&[root.to_path_buf()], ctx.clone())
}

/// Where the index of `root` is saved between runs, or `None` when saving
/// is turned off with `EVERYRUST_NO_CACHE`.
fn saved_index_file(root: &Path) -> Option<PathBuf> {
    if std::env::var_os("EVERYRUST_NO_CACHE").is_some() {
        return None;
    }
    let folder = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    // FNV-1a of the root path gives each source its own file.
    let hash = root
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3));
    Some(folder.join("EveryRust").join(format!("index-{hash:016x}.bin")))
}

fn search_field_has_selection(ctx: &egui::Context) -> bool {
    let id = egui::Id::unique(SEARCH_FIELD_ID);
    ctx.memory(|memory| memory.has_focus(id))
        && egui::text_edit::TextEditState::load(ctx, id)
            .and_then(|state| state.cursor.char_range())
            .is_some_and(|range| !range.is_empty())
}

/// `C:\` on Windows; the home folder elsewhere or when `C:\` is missing.
fn default_scan_root() -> Option<PathBuf> {
    let system_drive = PathBuf::from("C:\\");
    if cfg!(windows) && system_drive.is_dir() {
        return Some(system_drive);
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Opens a file or folder with its default handler. The path goes to the
/// Shell as one argument, so characters such as `&` are never run as commands.
#[cfg(windows)]
fn open_path(path: &Path) {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    std::thread::spawn(move || {
        use std::ptr::null;
        use windows_sys::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };

        // The Shell can use COM for some file handlers.
        let initialized = unsafe {
            CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32)
        } >= 0;
        shell_execute("open", path.as_os_str(), None);
        if initialized {
            unsafe { CoUninitialize() };
        }
    });
}

#[cfg(not(windows))]
fn open_path(path: &Path) {
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}

/// Runs `ShellExecuteW`. Returns whether the Shell accepted the request.
#[cfg(windows)]
fn shell_execute(operation: &str, file: &std::ffi::OsStr, parameters: Option<&str>) -> bool {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }
    const SW_SHOWNORMAL: i32 = 1;

    let file: Vec<u16> = file.encode_wide().chain(std::iter::once(0)).collect();
    if file[..file.len() - 1].contains(&0) {
        return false;
    }
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let operation = wide(operation);
    let parameters = parameters.map(wide);
    let result = unsafe {
        ShellExecuteW(
            0,
            operation.as_ptr(),
            file.as_ptr(),
            parameters.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    result > 32
}

/// Quotes one argument so `CommandLineToArgvW` reads it back unchanged.
#[cfg_attr(not(windows), allow(dead_code))]
fn quote_windows_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    let mut backslashes = 0;
    for ch in argument.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are escaped, then the quote itself.
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(ch);
                backslashes = 0;
            }
        }
    }
    // Trailing backslashes are doubled so they do not escape the closing quote.
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(windows)]
fn is_elevated() -> bool {
    #[link(name = "shell32")]
    extern "system" {
        fn IsUserAnAdmin() -> i32;
    }
    unsafe { IsUserAnAdmin() != 0 }
}

#[cfg(not(windows))]
fn is_elevated() -> bool {
    false
}

#[cfg(windows)]
fn relaunch_as_admin(arguments: &[String]) -> bool {
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    let parameters = arguments
        .iter()
        .filter(|argument| argument.as_str() != "--no-elevate")
        .map(|argument| quote_windows_argument(argument))
        .collect::<Vec<_>>()
        .join(" ");
    shell_execute("runas", executable.as_os_str(), Some(&parameters))
}

#[cfg(not(windows))]
fn relaunch_as_admin(_arguments: &[String]) -> bool {
    false
}

#[cfg(windows)]
fn reveal_path(path: &Path) {
    use std::ffi::OsString;
    use std::os::windows::process::CommandExt;

    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    std::thread::spawn(move || {
        if open_and_select_in_explorer(&path) {
            return;
        }

        let path = path.as_os_str();
        if path.as_encoded_bytes().contains(&b'"') {
            return;
        }

        // Explorer expects quotes around the path after the comma.
        let mut argument = OsString::from("/select,\"");
        argument.push(path);
        argument.push("\"");

        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(argument)
            .spawn();
    });
}

#[cfg(windows)]
fn open_and_select_in_explorer(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;

    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};

    let mut path: Vec<u16> = path.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return false;
    }
    path.push(0);

    // The Shell call runs on a dedicated STA thread and opens the parent
    // folder with the item selected and scrolled into view.
    unsafe {
        if CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) < 0 {
            return false;
        }
        let item = ILCreateFromPathW(path.as_ptr());
        let opened = if item.is_null() {
            false
        } else {
            let result = SHOpenFolderAndSelectItems(item, 0, null(), 0);
            ILFree(item);
            result >= 0
        };
        CoUninitialize();
        opened
    }
}

#[cfg(not(windows))]
fn reveal_path(_path: &Path) {}

#[cfg(windows)]
fn recycle_files(paths: &[PathBuf]) -> anyhow::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    use windows_sys::Win32::UI::Shell::{
        FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_NO_CONNECTED_ELEMENTS,
        FOF_WANTNUKEWARNING, FO_DELETE, SHFILEOPSTRUCTW, SHFileOperationW,
    };

    let mut source: Vec<u16> = Vec::new();
    for path in paths {
        for component in path.components() {
            if let Component::Normal(name) = component {
                let bytes = name.as_encoded_bytes();
                anyhow::ensure!(
                    !bytes.ends_with(b".") && !bytes.ends_with(b" ")
                        && !bytes.iter().any(|&byte| matches!(byte, 0..=31 | b':' | b'*' | b'?')),
                    "Windows Shell cannot safely recycle this path"
                );
            }
        }
        let path = std::path::absolute(path)?;
        let ordinary_path = matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(..))
        );
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        anyhow::ensure!(
            ordinary_path && !wide.iter().any(|&unit| matches!(unit, 0 | 42 | 63)),
            "Windows Shell cannot safely recycle this path"
        );
        match scan::read_entry(path) {
            Ok(entry) if entry.is_dir => anyhow::bail!("The path now points to a folder"),
            Ok(_) => {
                source.extend(wide);
                source.push(0);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if source.is_empty() {
        return Ok(true);
    }

    // The Shell expects a double-NUL-terminated list of full paths.
    source.push(0);
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: source.as_ptr(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI
            | FOF_NO_CONNECTED_ELEMENTS | FOF_WANTNUKEWARNING) as u16,
        ..Default::default()
    };
    let result = unsafe { SHFileOperationW(&mut operation) };
    if result == 0 && operation.fAnyOperationsAborted != 0 {
        return Ok(false);
    }
    anyhow::ensure!(result == 0, "Windows Shell error {result:#x}");
    Ok(true)
}

#[cfg(not(windows))]
fn recycle_files(_paths: &[PathBuf]) -> anyhow::Result<bool> {
    anyhow::bail!("Moving files to the Recycle Bin requires Windows");
}

fn load_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for candidate in [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(candidate) {
            let mut font = egui::FontData::from_owned(bytes);
            font.tweak.hinting = Some(true);
            font.tweak.hinting_target = HintingTarget::Smooth(SmoothHinting {
                symmetric_rendering: false,
                preserve_linear_metrics: false,
                ..Default::default()
            });
            font.tweak.subpixel_binning = Some(false);
            fonts
                .font_data
                .insert("ui".to_owned(), font.into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "ui".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("ui".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    let theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    let mut style = (*ctx.style_of(theme)).clone();
    let palette = Palette::new(dark);
    style.spacing.item_spacing = Vec2::new(6.0, 4.0);
    style.spacing.button_padding = Vec2::new(8.0, 3.0);
    style.spacing.scroll.fade.strength = 0.0;
    style.spacing.scroll.fade.size = 0.0;
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = if dark {
        palette.header_bg
    } else {
        Color32::from_rgb(250, 250, 250)
    };
    visuals.window_fill = visuals.panel_fill;
    visuals.extreme_bg_color = palette.bg;
    visuals.faint_bg_color = if dark {
        Color32::from_rgb(32, 32, 32)
    } else {
        Color32::from_rgb(243, 243, 243)
    };
    visuals.selection.bg_fill = palette.selected_bg;
    visuals.selection.stroke.color = if dark { ACCENT } else { palette.selected_outline };
    visuals.text_cursor.stroke.color = visuals.selection.stroke.color;
    if dark {
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(48, 48, 48));
        visuals.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(208, 208, 208);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(95, 95, 95));
        visuals.widgets.inactive.fg_stroke.color = Color32::from_rgb(240, 240, 240);
        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(42, 42, 42);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(127, 127, 127));
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(51, 51, 51);
        visuals.widgets.active.weak_bg_fill = Color32::from_rgb(64, 64, 64);
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.bg_fill = palette.header_bg;
        }
    }
    style.visuals = visuals;
    style.visuals.menu_corner_radius = egui::CornerRadius::ZERO;
    style.visuals.window_corner_radius = egui::CornerRadius::ZERO;
    for widget in [
        &mut style.visuals.widgets.noninteractive,
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::ZERO;
    }
    for (text_style, size) in [
        (egui::TextStyle::Body, FONT_SIZE),
        (egui::TextStyle::Button, FONT_SIZE),
        (egui::TextStyle::Small, 11.5),
    ] {
        style
            .text_styles
            .insert(text_style, FontId::proportional(size));
    }
    ctx.set_style_of(theme, style);
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
}

#[cfg(windows)]
fn disable_window_rounding() {
    use std::ffi::c_void;

    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_DONOTROUND: u32 = 1;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn EnumThreadWindows(
            thread_id: u32,
            callback: extern "system" fn(isize, isize) -> i32,
            lparam: isize,
        ) -> i32;
    }
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            value: *const c_void,
            size: u32,
        ) -> i32;
    }

    extern "system" fn set_sharp(hwnd: isize, _lparam: isize) -> i32 {
        let preference = DWMWCP_DONOTROUND;
        // SAFETY: `hwnd` is a valid window handle passed by `EnumThreadWindows`,
        // and `preference` is a 4-byte `u32` matching `DWMWA_WINDOW_CORNER_PREFERENCE`.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const preference).cast(),
                std::mem::size_of::<u32>() as u32,
            );
        }
        1
    }

    // SAFETY: `GetCurrentThreadId` and `EnumThreadWindows` with a valid static callback
    // are safe Win32 calls; any non-DWM or Windows 10 window ignores attribute 33.
    unsafe {
        EnumThreadWindows(GetCurrentThreadId(), set_sharp, 0);
    }
}

#[cfg(not(windows))]
fn disable_window_rounding() {}

#[cfg(windows)]
struct IconCache {
    inner: std::cell::RefCell<shell_icons::IconCache>,
}

#[cfg(windows)]
impl IconCache {
    fn new() -> Self {
        Self {
            inner: std::cell::RefCell::new(shell_icons::IconCache::default()),
        }
    }

    fn texture_id(&self, ctx: &egui::Context, entry: &Entry) -> Option<egui::TextureId> {
        self.inner.borrow_mut().texture_id(ctx, entry)
    }
}

#[cfg(not(windows))]
struct IconCache;

#[cfg(not(windows))]
impl IconCache {
    fn new() -> Self {
        Self
    }

    fn texture_id(&self, _ctx: &egui::Context, _entry: &Entry) -> Option<egui::TextureId> {
        None
    }
}

/// Real shell icons straight from Windows: `SHGetFileInfoW` for the icon of a
/// file type / folder, then `HICON` -> RGBA via a top-down 32bpp DIB.
#[cfg(windows)]
mod shell_icons {
    use std::collections::HashMap;
    use std::ffi::c_void;

    use everyrust::model::Entry;
    use eframe::egui;

    const SHGFI_ICON: u32 = 0x100;
    const SHGFI_SMALLICON: u32 = 0x1;
    const SHGFI_USEFILEATTRIBUTES: u32 = 0x10;

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

    const DIB_RGB_COLORS: u32 = 0;
    const DI_NORMAL: u32 = 0x0003;

    #[repr(C)]
    struct ShFileInfoW {
        h_icon: isize,
        i_icon: i32,
        attributes: u32,
        display_name: [u16; 260],
        type_name: [u16; 80],
    }

    impl Default for ShFileInfoW {
        fn default() -> Self {
            Self {
                h_icon: 0,
                i_icon: 0,
                attributes: 0,
                display_name: [0; 260],
                type_name: [0; 80],
            }
        }
    }

    #[repr(C)]
    struct BitmapInfoHeader {
        bi_size: u32,
        bi_width: i32,
        bi_height: i32,
        bi_planes: u16,
        bi_bit_count: u16,
        bi_compression: u32,
        bi_size_image: u32,
        bi_x_pels_per_meter: i32,
        bi_y_pels_per_meter: i32,
        bi_clr_used: u32,
        bi_clr_important: u32,
    }

    #[repr(C)]
    struct BitmapInfo {
        header: BitmapInfoHeader,
        colors: [u32; 1],
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetFileInfoW(
            psz_path: *const u16,
            dw_file_attributes: u32,
            psfi: *mut ShFileInfoW,
            cb_file_info: u32,
            u_flags: u32,
        ) -> usize;
    }

    #[link(name = "user32")]
    extern "system" {
        fn DestroyIcon(hicon: isize) -> i32;
        fn GetDC(hwnd: isize) -> isize;
        fn ReleaseDC(hwnd: isize, hdc: isize) -> i32;
        fn DrawIconEx(
            hdc: isize,
            x: i32,
            y: i32,
            hicon: isize,
            cx: i32,
            cy: i32,
            istep_if_ani: u32,
            hbr_flicker_free: isize,
            di_flags: u32,
        ) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateDIBSection(
            hdc: isize,
            pbmi: *const BitmapInfo,
            usage: u32,
            bits: *mut *mut c_void,
            section: isize,
            offset: u32,
        ) -> isize;
        fn CreateCompatibleDC(hdc: isize) -> isize;
        fn SelectObject(hdc: isize, object: isize) -> isize;
        fn GdiFlush() -> i32;
        fn DeleteDC(hdc: isize) -> i32;
        fn DeleteObject(object: isize) -> i32;
    }

    #[derive(Default)]
    pub struct IconCache {
        dir: [Option<Option<egui::TextureHandle>>; 2],
        small: HashMap<String, Option<egui::TextureHandle>>,
        large: HashMap<String, Option<egui::TextureHandle>>,
    }

    impl IconCache {
        pub fn texture_id(
            &mut self,
            ctx: &egui::Context,
            entry: &Entry,
        ) -> Option<egui::TextureId> {
            let use_small_icon = super::ROW_ICON_SIZE * ctx.pixels_per_point() <= 16.0;
            if entry.is_dir {
                let slot = &mut self.dir[usize::from(use_small_icon)];
                let handle = slot.get_or_insert_with(|| {
                    let image = load_icon("", true, use_small_icon)?;
                    Some(ctx.load_texture("dir", image, egui::TextureOptions::LINEAR))
                });
                return handle.as_ref().map(egui::TextureHandle::id);
            }

            let mut stack_buf = [0u8; 32];
            let heap_ext: String;
            let ext: &str = match entry.path.extension().and_then(|e| e.to_str()) {
                Some(raw) if raw.is_ascii() && raw.len() <= stack_buf.len() => {
                    for (dst, &src) in stack_buf.iter_mut().zip(raw.as_bytes()) {
                        *dst = src.to_ascii_lowercase();
                    }
                    std::str::from_utf8(&stack_buf[..raw.len()]).expect("ASCII")
                }
                Some(raw) => {
                    heap_ext = raw.to_lowercase();
                    &heap_ext
                }
                None => match entry.path.extension() {
                    Some(raw) => {
                        heap_ext = raw.to_string_lossy().to_lowercase();
                        &heap_ext
                    }
                    None => "noext",
                },
            };

            let map = if use_small_icon {
                &mut self.small
            } else {
                &mut self.large
            };
            if let Some(cached) = map.get(ext) {
                return cached.as_ref().map(egui::TextureHandle::id);
            }
            let image = load_icon(ext, false, use_small_icon);
            let handle = image.map(|img| ctx.load_texture(ext, img, egui::TextureOptions::LINEAR));
            let id = handle.as_ref().map(egui::TextureHandle::id);
            map.insert(ext.to_owned(), handle);
            id
        }
    }

    fn load_icon(extension: &str, is_dir: bool, use_small_icon: bool) -> Option<egui::ColorImage> {
        let fake_name = if is_dir {
            "folder".to_owned()
        } else if !extension.is_empty() && extension != "noext" {
            format!("file.{extension}")
        } else {
            "file".to_owned()
        };
        let wide: Vec<u16> = fake_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let mut info = ShFileInfoW::default();
        let attributes = if is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        let (size, size_flag) = if use_small_icon { (16, SHGFI_SMALLICON) } else { (32, 0) };
        let flags = SHGFI_ICON | SHGFI_USEFILEATTRIBUTES | size_flag;
        let result = unsafe {
            SHGetFileInfoW(
                wide.as_ptr(),
                attributes,
                &mut info,
                std::mem::size_of::<ShFileInfoW>() as u32,
                flags,
            )
        };
        if result == 0 || info.h_icon == 0 {
            return None;
        }

        let rgba = unsafe { icon_to_rgba(info.h_icon, size) };
        unsafe {
            DestroyIcon(info.h_icon);
        }
        rgba.map(|rgba| {
            egui::ColorImage::from_rgba_premultiplied(
                [size as usize, size as usize],
                &rgba,
            )
        })
    }

    unsafe fn icon_to_rgba(hicon: isize, size: u32) -> Option<Vec<u8>> {
        let screen = GetDC(0);
        if screen == 0 {
            return None;
        }

        let info = BitmapInfo {
            header: BitmapInfoHeader {
                bi_size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                bi_width: size as i32,
                bi_height: -(size as i32),
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: 0, // BI_RGB
                bi_size_image: 0,
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            colors: [0],
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(screen, &info, DIB_RGB_COLORS, &mut bits, 0, 0);
        let mut rgba = None;

        if bitmap != 0 && !bits.is_null() {
            let memory = CreateCompatibleDC(screen);
            if memory != 0 {
                let old = SelectObject(memory, bitmap);
                rgba = render_rgba(memory, hicon, bits.cast(), size);
                SelectObject(memory, old);
                DeleteDC(memory);
            }
            DeleteObject(bitmap);
        }
        ReleaseDC(0, screen);
        rgba
    }

    unsafe fn render_rgba(dc: isize, icon: isize, bits: *mut u8, size: u32) -> Option<Vec<u8>> {
        let len = (size * size * 4) as usize;
        let render = |background| {
            std::ptr::write_bytes(bits, background, len);
            let drawn = DrawIconEx(dc, 0, 0, icon, size as i32, size as i32, 0, 0, DI_NORMAL);
            GdiFlush();
            (drawn != 0).then(|| std::slice::from_raw_parts(bits, len).to_vec())
        };
        // The difference between white and black reveals transparency even
        // for older icons whose mask is applied without writing an alpha byte.
        let mut rgba = render(0)?;
        let on_white = render(255)?;
        for (pixel, white) in rgba
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(on_white.as_chunks::<4>().0.iter())
        {
            let transparency = white[0]
                .saturating_sub(pixel[0])
                .min(white[1].saturating_sub(pixel[1]))
                .min(white[2].saturating_sub(pixel[2]));
            pixel.swap(0, 2);
            pixel[3] = 255 - transparency;
        }
        Some(rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_logo_decodes_to_an_rgba_window_icon() {
        let icon = app_icon();
        assert!(icon.width > 0 && icon.height > 0);
        assert_eq!(icon.rgba.len(), icon.width as usize * icon.height as usize * 4);
        assert!(icon.rgba.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0));
    }

    #[test]
    fn visible_rows_include_partial_rows_without_overscan() {
        assert_eq!(visible_rows(egui::emath::Rangef::new(19.0, 57.0), 10), 1..3);
        assert_eq!(visible_rows(egui::emath::Rangef::new(20.0, 58.0), 10), 1..4);
        assert_eq!(visible_rows(egui::emath::Rangef::new(175.0, 300.0), 10), 9..10);
        assert_eq!(visible_rows(egui::emath::Rangef::new(20.0, 20.0), 10), 1..1);
    }

    #[test]
    fn size_display_rounds_partial_kilobytes_up() {
        assert_eq!(human_size(Some(0), false), "0 KB");
        assert_eq!(human_size(Some(1), false), "1 KB");
        assert_eq!(human_size(Some(1024), false), "1 KB");
        assert_eq!(human_size(Some(1025), false), "2 KB");
        assert_eq!(human_size(Some(u64::MAX), false), "18 014 398 509 481 984 KB");
        assert_eq!(human_size(Some(1024), true), "");
        assert_eq!(human_size(None, false), "");
    }

    #[test]
    fn status_size_uses_readable_units_and_decimal_comma() {
        assert_eq!(status_size(17), "17 B");
        assert_eq!(status_size(1536), "1,50 KB");
        assert_eq!(status_size(5 << 30), "5,00 GB");
    }

    #[test]
    fn windows_arguments_are_quoted_for_command_line_to_argv() {
        assert_eq!(quote_windows_argument(r"D:\Work"), r"D:\Work");
        assert_eq!(quote_windows_argument(r"D:\My Work"), r#""D:\My Work""#);
        assert_eq!(quote_windows_argument(r"D:\My Work\"), r#""D:\My Work\\""#);
        assert_eq!(quote_windows_argument(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_windows_argument(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_windows_argument(""), r#""""#);
        assert_eq!(quote_windows_argument(r"a&b"), r"a&b");
    }

    #[test]
    fn selection_merges_splits_and_iterates_ranges() {
        let mut sel = Selection::default();
        assert!(sel.is_empty());
        sel.add_range(5, 2);
        sel.add_range(6, 8);
        sel.add_range(12, 15);
        assert_eq!(sel.ranges, vec![(2, 8), (12, 15)]);
        assert_eq!(sel.len(), 11);
        assert!(sel.contains(5));
        assert!(!sel.contains(10));

        sel.toggle(5);
        assert_eq!(sel.ranges, vec![(2, 4), (6, 8), (12, 15)]);
        assert!(!sel.contains(5));

        sel.select_range_to(10, false);
        assert_eq!(sel.ranges, vec![(5, 10)]);
        assert_eq!(sel.focus, Some(10));

        sel.select_all(100);
        assert_eq!(sel.ranges, vec![(0, 99)]);
        assert_eq!(sel.len(), 100);
        assert_eq!(sel.iter_rows().take(3).collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn marquee_row_range_handles_bounds_and_blank_areas() {
        let range = |x0, y0, x1, y1, total| {
            marquee_row_range(Pos2::new(x0, y0), Pos2::new(x1, y1), 500.0, total)
        };
        assert_eq!(range(10.0, 0.0, 100.0, 10.0, 0), None);
        assert_eq!(range(10.0, -30.0, 100.0, -1.0, 10), None);
        assert_eq!(range(10.0, 190.0, 100.0, 240.0, 10), None);
        assert_eq!(range(550.0, 10.0, 620.0, 100.0, 10), None);
        assert_eq!(range(-50.0, 10.0, -1.0, 100.0, 10), None);
        assert_eq!(range(550.0, 20.0, 480.0, 50.0, 10), Some((1, 2)));
        assert_eq!(range(10.0, 0.0, 10.0, 0.0, 10), Some((0, 0)));
        assert_eq!(range(10.0, 18.0, 100.0, 20.0, 10), Some((0, 1)));
        assert_eq!(range(10.0, 150.0, 100.0, 250.0, 10), Some((7, 9)));
        assert_eq!(range(10.0, -10.0, 100.0, 25.0, 10), Some((0, 1)));
    }

    #[test]
    fn marquee_drag_in_egui_selects_rows() {
        let entries: Vec<Entry> = (0..10)
            .map(|i| Entry {
                path: PathBuf::from(format!(r"C:\test\file_{i}.txt")),
                is_dir: false,
                size: Some(100 + i),
                modified: None,
                created: None,
                attributes: None,
            })
            .collect();
        let index = SearchIndex::new(entries, false);
        let hits = index.ids_u32();
        let mut selection = Selection::default();
        let mut marquee = None;
        let mut column_widths = [200.0, 200.0, 100.0, 120.0];
        let icons = IconCache::new();
        let mut date_labels = HashMap::new();
        let palette = Palette::new(true);

        let ctx = egui::Context::default();
        let mut run_frame = |events: Vec<egui::Event>| -> Vec<(usize, usize)> {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0))),
                events,
                ..Default::default()
            };
            raw.time = Some(0.1);
            let _ = ctx.run_ui(raw, |root_ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(root_ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let width = ui.available_width().max(column_widths.iter().sum());
                        let no_drag_scroll = egui::scroll_area::ScrollSource {
                            drag: egui::scroll_area::DragScroll::Never,
                            ..Default::default()
                        };
                        egui::ScrollArea::horizontal()
                            .auto_shrink([false, false])
                            .scroll_source(no_drag_scroll)
                            .show(ui, |ui| {
                            ui.set_min_width(width);
                            draw_table(
                                ui,
                                &index,
                                &hits,
                                &mut selection,
                                &mut marquee,
                                SortKey::Name,
                                false,
                                &palette,
                                width,
                                &mut column_widths,
                                false,
                                &icons,
                                &mut date_labels,
                            )
                        });
                });
            });
            selection.ranges.clone()
        };

        // Frame 0: initial layout
        run_frame(vec![]);
        let p_start = Pos2::new(100.0, HEADER_HEIGHT + 1.5 * ROW_STRIDE);
        let p_end = Pos2::new(100.0, HEADER_HEIGHT + 4.5 * ROW_STRIDE);
        // Frame 1: press primary at row 1
        run_frame(vec![
            egui::Event::PointerMoved(p_start),
            egui::Event::PointerButton {
                pos: p_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        // Frame 2: drag to row 4
        let dragging_ranges = run_frame(vec![egui::Event::PointerMoved(p_end)]);
        assert_eq!(dragging_ranges, vec![(1, 4)], "while dragging");
        // Frame 3: release at row 4
        let released_ranges = run_frame(vec![egui::Event::PointerButton {
            pos: p_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(released_ranges, vec![(1, 4)], "after release");

        // Frame 4-6: Ctrl+drag from row 6 to row 8 keeps (1, 4) and adds (6, 8)
        let p_ctrl_start = Pos2::new(100.0, HEADER_HEIGHT + 6.5 * ROW_STRIDE);
        let p_ctrl_end = Pos2::new(100.0, HEADER_HEIGHT + 8.5 * ROW_STRIDE);
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        run_frame(vec![
            egui::Event::ModifiersChanged(ctrl),
            egui::Event::PointerMoved(p_ctrl_start),
            egui::Event::PointerButton {
                pos: p_ctrl_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: ctrl,
            },
        ]);
        let ctrl_dragging = run_frame(vec![egui::Event::PointerMoved(p_ctrl_end)]);
        assert_eq!(ctrl_dragging, vec![(1, 4), (6, 8)], "ctrl+drag");
        let ctrl_released = run_frame(vec![
            egui::Event::PointerButton {
                pos: p_ctrl_end,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: ctrl,
            },
            egui::Event::ModifiersChanged(egui::Modifiers::NONE),
        ]);
        assert_eq!(ctrl_released, vec![(1, 4), (6, 8)], "ctrl+release");

        // Frame 7-9: dragging purely in empty margin to the right of table_width (620.0) selects nothing
        let p_margin_start = Pos2::new(660.0, HEADER_HEIGHT + 1.5 * ROW_STRIDE);
        let p_margin_end = Pos2::new(720.0, HEADER_HEIGHT + 4.5 * ROW_STRIDE);
        run_frame(vec![
            egui::Event::PointerMoved(p_margin_start),
            egui::Event::PointerButton {
                pos: p_margin_start,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let margin_dragging = run_frame(vec![egui::Event::PointerMoved(p_margin_end)]);
        assert_eq!(margin_dragging, Vec::<(usize, usize)>::new(), "margin drag should not hit rows");
        let margin_released = run_frame(vec![egui::Event::PointerButton {
            pos: p_margin_end,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(margin_released, Vec::<(usize, usize)>::new());
    }

    #[test]
    fn search_field_cursor_is_vertically_centered() {
        let ctx = egui::Context::default();
        load_fonts(&ctx);
        apply_theme(&ctx, true);
        let mut query = String::new();
        let mut box_rect = Rect::NOTHING;
        let mut cursor_rect = None;

        for frame in 0..2 {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
                ..Default::default()
            };
            raw.time = Some(frame as f64 * 0.1);
            let output = ctx.run_ui(raw, |root_ui| {
                egui::Panel::top("toolbar")
                    .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(5, 4)))
                    .show(root_ui, |ui| {
                        let response = ui.add_sized(
                            [ui.available_width(), 24.0],
                            egui::TextEdit::singleline(&mut query)
                                .id(egui::Id::unique(SEARCH_FIELD_ID))
                                .align(Align2::LEFT_CENTER)
                                .margin(egui::Margin::symmetric(6, 2))
                                .desired_width(f32::INFINITY),
                        );
                        response.request_focus();
                        box_rect = response.rect;
                    });
            });
            cursor_rect = output.platform_output.ime.map(|ime| ime.cursor_rect);
        }

        let cursor = cursor_rect.expect("focused search field must report IME cursor_rect");
        let top_gap = cursor.top() - box_rect.top();
        let bottom_gap = box_rect.bottom() - cursor.bottom();
        assert!(
            (top_gap - bottom_gap).abs() <= 1.0,
            "cursor not centered: top_gap={top_gap}, bottom_gap={bottom_gap}, box={box_rect:?}, cursor={cursor:?}"
        );
    }
}
