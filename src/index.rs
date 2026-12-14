//! A compact file index: a tree of names, as Everything keeps it.
//!
//! Each node stores its parent, its name, and its metadata in flat arrays.
//! Names live in one shared UTF-8 buffer, so a node costs about 37 bytes (or 25
//! bytes without `created`/attributes) plus its name once, instead of a full
//! path per file. Full paths and case-insensitive comparisons work on demand.
//!
//! Node ids stay stable while the index changes: removed nodes are marked dead
//! and skipped. When the index is built, ids follow the path order (see
//! [`crate::search::compare_paths`]), which makes sorting by path free until the
//! index changes.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::hash::Hasher;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rayon::prelude::*;

use crate::hash::{FastBuildHasher, FastHasher, FastMap};
use crate::model::Entry;
use crate::search::compare_paths;

/// Parent values with this bit name a root path instead of a node.
const ROOT: u32 = 1 << 31;
const NONE: u32 = u32::MAX;

const IS_DIR: u8 = 1;
const HAS_SIZE: u8 = 2;
const HAS_MODIFIED: u8 = 4;
const HAS_CREATED: u8 = 8;
const HAS_ATTRIBUTES: u8 = 16;
const DEAD: u8 = 32;
const NON_ASCII: u8 = 64;
const ENCODE_NO_EXTRA_META: u8 = 2;

/// The folder a node lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Parent {
    /// A root path, such as the scanned folder `C:\`.
    Root(u32),
    /// A folder node.
    Node(u32),
}

impl Parent {
    fn encode(self) -> u32 {
        match self {
            Self::Root(root) => ROOT | root,
            Self::Node(node) => node,
        }
    }

    fn decode(value: u32) -> Self {
        if value & ROOT != 0 {
            Self::Root(value & !ROOT)
        } else {
            Self::Node(value)
        }
    }
}

/// Metadata of one file or folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Meta {
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<u64>,
    pub created: Option<u64>,
    pub attributes: Option<u32>,
}

impl Meta {
    fn flags(&self) -> u8 {
        let mut flags = 0;
        flags |= if self.is_dir { IS_DIR } else { 0 };
        flags |= if self.size.is_some() { HAS_SIZE } else { 0 };
        flags |= if self.modified.is_some() { HAS_MODIFIED } else { 0 };
        flags |= if self.created.is_some() { HAS_CREATED } else { 0 };
        flags |= if self.attributes.is_some() { HAS_ATTRIBUTES } else { 0 };
        flags
    }
}

impl Entry {
    pub fn meta(&self) -> Meta {
        Meta {
            is_dir: self.is_dir,
            size: self.size,
            modified: self.modified,
            created: self.created,
            attributes: self.attributes,
        }
    }
}

/// Collects nodes for a [`SearchIndex`].
#[derive(Default)]
pub struct Nodes {
    parent: Vec<u32>,
    name_at: Vec<u32>,
    name_len: Vec<u16>,
    size: Vec<u64>,
    modified: Vec<u64>,
    created: Vec<u64>,
    attributes: Vec<u32>,
    flags: Vec<u8>,
    names: String,
    /// Exact names that are not valid Unicode, by node.
    exact: HashMap<u32, OsString>,
    roots: Vec<OsString>,
    /// MFT record number of each node, or empty when unknown.
    records: Vec<u32>,
    /// The record of the volume root folder and its root number.
    root_record: Option<(u32, u32)>,
    /// When true, `created` and `attributes` vectors stay empty to save RAM.
    omit_extra_meta: bool,
}

impl Nodes {
    pub fn with_capacity(nodes: usize, name_bytes: usize) -> Self {
        Self::with_capacity_options(nodes, name_bytes, false)
    }

    pub fn with_capacity_options(nodes: usize, name_bytes: usize, omit_extra_meta: bool) -> Self {
        Self {
            parent: Vec::with_capacity(nodes),
            name_at: Vec::with_capacity(nodes),
            name_len: Vec::with_capacity(nodes),
            size: Vec::with_capacity(nodes),
            modified: Vec::with_capacity(nodes),
            created: if omit_extra_meta { Vec::new() } else { Vec::with_capacity(nodes) },
            attributes: if omit_extra_meta { Vec::new() } else { Vec::with_capacity(nodes) },
            flags: Vec::with_capacity(nodes),
            names: String::with_capacity(name_bytes),
            omit_extra_meta,
            ..Self::default()
        }
    }

    /// Drops `created` timestamps and `attributes` arrays to reduce memory usage
    /// when the caller does not display or export them.
    pub fn strip_extra_meta(&mut self) {
        self.omit_extra_meta = true;
        self.created = Vec::new();
        self.attributes = Vec::new();
        for flags in &mut self.flags {
            *flags &= !(HAS_CREATED | HAS_ATTRIBUTES);
        }
    }

    /// Releases spare capacity across all internal buffers after bulk construction.
    pub fn shrink_to_fit(&mut self) {
        self.parent.shrink_to_fit();
        self.name_at.shrink_to_fit();
        self.name_len.shrink_to_fit();
        self.size.shrink_to_fit();
        self.modified.shrink_to_fit();
        self.created.shrink_to_fit();
        self.attributes.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.names.shrink_to_fit();
        self.records.shrink_to_fit();
    }

    pub fn len(&self) -> usize {
        self.parent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    /// Tells that MFT record `record` is root number `root`.
    pub fn set_root_record(&mut self, record: u32, root: u32) {
        self.root_record = Some((record, root));
    }

    /// Adds a root path and returns its number for [`Parent::Root`].
    pub fn add_root(&mut self, path: impl Into<OsString>) -> u32 {
        self.roots.push(path.into());
        (self.roots.len() - 1) as u32
    }

    /// Adds a node and returns its id.
    pub fn push(&mut self, parent: Parent, name: &OsStr, meta: Meta, record: Option<u32>) -> u32 {
        let id = self.parent.len() as u32;
        let non_ascii = match name.to_str() {
            Some(text) => self.push_name(text),
            None => {
                let lossy = name.to_string_lossy();
                let non_ascii = self.push_name(&lossy);
                self.exact.insert(id, name.to_owned());
                non_ascii
            }
        };
        self.push_rest(parent, meta, record, non_ascii);
        id
    }

    /// Adds a node whose name is valid Unicode.
    pub fn push_str(&mut self, parent: Parent, name: &str, meta: Meta, record: Option<u32>) -> u32 {
        let id = self.parent.len() as u32;
        let non_ascii = self.push_name(name);
        self.push_rest(parent, meta, record, non_ascii);
        id
    }

    fn push_name(&mut self, name: &str) -> bool {
        let name = truncate(name, u16::MAX as usize);
        self.name_at.push(self.names.len() as u32);
        self.name_len.push(name.len() as u16);
        self.names.push_str(name);
        !name.is_ascii()
    }

    fn push_rest(&mut self, parent: Parent, meta: Meta, record: Option<u32>, non_ascii: bool) {
        self.parent.push(parent.encode());
        self.size.push(meta.size.unwrap_or(0));
        self.modified.push(meta.modified.unwrap_or(0));
        let mut flags = meta.flags() | if non_ascii { NON_ASCII } else { 0 };
        if self.omit_extra_meta {
            flags &= !(HAS_CREATED | HAS_ATTRIBUTES);
        } else {
            self.created.push(meta.created.unwrap_or(0));
            self.attributes.push(meta.attributes.unwrap_or(0));
        }
        self.flags.push(flags);
        if let Some(record) = record {
            self.records.resize(self.parent.len() - 1, NONE);
            self.records.push(record);
        }
    }

    /// Builds nodes from full paths. Entries whose parent folder is not in
    /// the list hang below a root path. Ids follow the path order.
    pub fn from_entries(entries: Vec<Entry>) -> Self {
        let count = entries.len();
        if count == 0 {
            return Self::default();
        }
        let mut folders: FastMap<&OsStr, u32> =
            HashMap::with_capacity_and_hasher(count / 8, FastBuildHasher::default());
        let mut is_canonical_dir = vec![false; count];
        let mut dir_bucket = vec![NONE; count];
        let mut num_dirs = 0u32;
        for (id, entry) in entries.iter().enumerate() {
            if entry.is_dir {
                if let std::collections::hash_map::Entry::Vacant(slot) =
                    folders.entry(entry.path.as_os_str())
                {
                    slot.insert(id as u32);
                    is_canonical_dir[id] = true;
                    dir_bucket[id] = num_dirs;
                    num_dirs += 1;
                }
            }
        }
        let mut nodes = Self::with_capacity(count, count * 24);
        let mut root_ids: FastMap<&OsStr, u32> = FastMap::default();
        // Split paths and find parent folders in parallel; parents that are
        // not in the list become root paths afterwards.
        let split: Vec<(Option<u32>, &OsStr, &OsStr)> = entries
            .par_iter()
            .map(|entry| {
                let (parent, name) = match (entry.path.parent(), entry.path.file_name()) {
                    (Some(parent), Some(name)) => (parent.as_os_str(), name),
                    _ => (OsStr::new(""), entry.path.as_os_str()),
                };
                (folders.get(parent).copied(), parent, name)
            })
            .collect();
        let mut parents = Vec::with_capacity(count);
        let mut buckets = Vec::with_capacity(count);
        let mut names: Vec<&OsStr> = Vec::with_capacity(count);
        for &(folder, parent, name) in &split {
            match folder {
                Some(folder) => {
                    parents.push(folder);
                    buckets.push(dir_bucket[folder as usize]);
                }
                None => {
                    let next = root_ids.len() as u32;
                    let root_id = *root_ids.entry(parent).or_insert(next);
                    parents.push(ROOT | root_id);
                    buckets.push(num_dirs + root_id);
                }
            }
            names.push(name);
        }
        drop(split);
        drop(folders);

        let num_roots = root_ids.len();
        let mut roots: Vec<(&OsStr, u32)> = root_ids.into_iter().collect();
        roots.sort_by_key(|&(_, id)| id);
        let mut root_order: Vec<u32> = (0..num_roots as u32).collect();
        root_order.sort_by(|&a, &b| {
            compare_paths(Path::new(roots[a as usize].0), Path::new(roots[b as usize].0))
        });
        for &(path, _) in &roots {
            nodes.add_root(path.to_os_string());
        }

        // Group by parent bucket in O(N) using CSR counting sort, then sort each bucket in parallel.
        let num_buckets = num_dirs as usize + num_roots;
        let mut counts = vec![0u32; num_buckets];
        for &bucket in &buckets {
            counts[bucket as usize] += 1;
        }
        let mut offsets = Vec::with_capacity(num_buckets + 1);
        let mut total = 0u32;
        offsets.push(0);
        for &c in &counts {
            total += c;
            offsets.push(total);
        }
        let mut write_pos = offsets[..num_buckets].to_vec();
        let mut sorted = vec![0u32; count];
        for (id, &bucket) in buckets.iter().enumerate() {
            let pos = &mut write_pos[bucket as usize];
            sorted[*pos as usize] = id as u32;
            *pos += 1;
        }
        drop(write_pos);
        drop(buckets);

        let mut bucket_slices: Vec<&mut [u32]> = Vec::with_capacity(num_buckets);
        let mut rest = sorted.as_mut_slice();
        for &c in &counts {
            let (head, tail) = rest.split_at_mut(c as usize);
            if head.len() > 1 {
                bucket_slices.push(head);
            }
            rest = tail;
        }
        bucket_slices.into_par_iter().for_each(|group| {
            group.sort_unstable_by(|&a, &b| {
                names[a as usize]
                    .as_encoded_bytes()
                    .cmp(names[b as usize].as_encoded_bytes())
                    .then_with(|| a.cmp(&b))
            });
        });

        let bucket_range = |bucket: usize| (offsets[bucket] as usize, offsets[bucket + 1] as usize);
        let mut new_id = vec![NONE; count];
        for root in root_order {
            let mut stack = vec![bucket_range(num_dirs as usize + root as usize)];
            while let Some((next, end)) = stack.last_mut() {
                if next == end {
                    stack.pop();
                    continue;
                }
                let old = sorted[*next] as usize;
                *next += 1;
                let parent = match parents[old] {
                    parent if parent & ROOT != 0 => Parent::Root(parent & !ROOT),
                    parent => Parent::Node(new_id[parent as usize]),
                };
                new_id[old] = nodes.push(parent, names[old], entries[old].meta(), None);
                if is_canonical_dir[old] {
                    stack.push(bucket_range(dir_bucket[old] as usize));
                }
            }
        }
        drop((names, sorted));
        nodes.shrink_to_fit();
        // Freeing the paths takes a while; do it on another thread.
        std::thread::spawn(move || drop(entries));
        nodes
    }
}

fn truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The searchable index.
pub struct SearchIndex {
    nodes: Nodes,
    root_text: Vec<String>,
    root_lower: Vec<String>,
    dead_roots: Vec<bool>,
    /// Record number to first node, when records are known.
    by_record: Vec<u32>,
    /// More nodes of the same record (hard links), by record.
    more_links: FastMap<u32, Vec<u32>>,
    /// The record of the volume root folder and its root number.
    root_record: Option<(u32, u32)>,
    /// (parent, name hash) to node, built on the first path lookup.
    children: Option<FastMap<(u32, u64), u32>>,
    dead: usize,
    /// Whether a batch of changes is running (see [`Self::start_batch`]).
    batch: bool,
    /// Whether nodes below removed folders still need removing.
    sweep_needed: bool,
    /// Whether ids no longer follow the path order.
    mutated: bool,
    ranks: OnceLock<Vec<u32>>,
}

impl SearchIndex {
    /// Builds an index from full paths. `_need_paths` is kept for
    /// compatibility; full paths are built on demand.
    pub fn new(entries: Vec<Entry>, _need_paths: bool) -> Self {
        Self::from_nodes(Nodes::from_entries(entries), true)
    }

    /// Builds an index. `path_sorted` tells whether node ids follow the path order.
    pub fn from_nodes(mut nodes: Nodes, path_sorted: bool) -> Self {
        let count = nodes.len();
        if !nodes.records.is_empty() {
            nodes.records.resize(count, NONE);
        }
        nodes.shrink_to_fit();
        let root_text: Vec<String> = nodes.roots.iter().map(|root| root.to_string_lossy().into_owned()).collect();
        let root_lower = root_text.iter().map(|root| root.to_lowercase()).collect();
        let dead_roots = vec![false; nodes.roots.len()];
        let dead = nodes.flags.iter().filter(|&&flags| flags & DEAD != 0).count();
        let mut index = Self {
            nodes,
            root_text,
            root_lower,
            dead_roots,
            by_record: Vec::new(),
            more_links: FastMap::default(),
            root_record: None,
            children: None,
            dead,
            batch: false,
            sweep_needed: false,
            mutated: !path_sorted,
            ranks: OnceLock::new(),
        };
        index.root_record = index.nodes.root_record;
        index.build_records();
        index
    }

    /// Drops `created` timestamps and `attributes` to save RAM in views that do not use them.
    pub fn strip_extra_meta(&mut self) {
        self.nodes.strip_extra_meta();
    }

    fn build_records(&mut self) {
        self.by_record.clear();
        self.more_links.clear();
        let Some(&max) = self.nodes.records.iter().filter(|&&record| record != NONE).max() else {
            return;
        };
        self.by_record = vec![NONE; max as usize + 1];
        for id in 0..self.nodes.len() {
            let record = self.nodes.records[id];
            if record != NONE && self.is_live(id) {
                self.link_record(record, id as u32);
            }
        }
    }

    fn link_record(&mut self, record: u32, id: u32) {
        let index = record as usize;
        if self.by_record.len() <= index {
            self.by_record.resize(index + 1, NONE);
        }
        if self.by_record[index] == NONE {
            self.by_record[index] = id;
        } else {
            self.more_links.entry(record).or_default().push(id);
        }
    }

    fn unlink_record(&mut self, id: u32) {
        let Some(&record) = self.nodes.records.get(id as usize).filter(|&&record| record != NONE) else {
            return;
        };
        let index = record as usize;
        if self.by_record.get(index) == Some(&id) {
            let next = self.more_links.get_mut(&record).and_then(|more| more.pop());
            self.by_record[index] = next.unwrap_or(NONE);
        } else if let Some(more) = self.more_links.get_mut(&record) {
            more.retain(|&other| other != id);
        }
        if self.more_links.get(&record).is_some_and(Vec::is_empty) {
            self.more_links.remove(&record);
        }
    }

    /// Tells the index that MFT record `record` is root number `root`.
    pub fn set_root_record(&mut self, record: u32, root: u32) {
        self.root_record = Some((record, root));
    }

    /// Number of node slots, including removed ones.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live_len() == 0
    }

    /// Number of files and folders in the index.
    pub fn live_len(&self) -> usize {
        self.nodes.len() - self.dead
    }

    pub fn is_live(&self, id: usize) -> bool {
        self.nodes.flags[id] & DEAD == 0
    }

    /// The ids of all files and folders, in id order.
    pub fn ids(&self) -> Vec<usize> {
        if self.dead == 0 {
            return (0..self.len()).collect();
        }
        (0..self.len()).filter(|&id| self.is_live(id)).collect()
    }

    /// The `u32` ids of all files and folders, in id order.
    pub fn ids_u32(&self) -> Vec<u32> {
        if self.dead == 0 {
            return (0..self.len() as u32).collect();
        }
        (0..self.len())
            .filter(|&id| self.is_live(id))
            .map(|id| id as u32)
            .collect()
    }

    pub fn has_records(&self) -> bool {
        !self.nodes.records.is_empty()
    }

    #[inline]
    pub fn has_non_ascii(&self, id: usize) -> bool {
        self.nodes.flags[id] & NON_ASCII != 0
    }

    #[inline]
    pub fn name(&self, id: usize) -> &str {
        nodes_name(&self.nodes, id)
    }

    pub fn name_lower(&self, id: usize) -> Cow<'_, str> {
        let name = self.name(id);
        if !self.has_non_ascii(id) && !name.bytes().any(|b| b.is_ascii_uppercase()) {
            return Cow::Borrowed(name);
        }
        let mut lowered = String::with_capacity(name.len());
        push_lowercase(&mut lowered, name);
        Cow::Owned(lowered)
    }

    /// Appends the lowercased node name into `out`.
    #[inline]
    pub fn push_name_lower(&self, id: usize, out: &mut String) {
        push_lowercase(out, self.name(id));
    }

    /// The exact name, which can differ from [`Self::name`] for names that
    /// are not valid Unicode.
    pub fn name_os(&self, id: usize) -> &OsStr {
        match self.nodes.exact.get(&(id as u32)) {
            Some(exact) => exact,
            None => OsStr::new(self.name(id)),
        }
    }

    pub fn is_dir(&self, id: usize) -> bool {
        self.nodes.flags[id] & IS_DIR != 0
    }

    pub fn size(&self, id: usize) -> Option<u64> {
        (self.nodes.flags[id] & HAS_SIZE != 0).then(|| self.nodes.size[id])
    }

    pub fn modified(&self, id: usize) -> Option<u64> {
        (self.nodes.flags[id] & HAS_MODIFIED != 0).then(|| self.nodes.modified[id])
    }

    pub fn created(&self, id: usize) -> Option<u64> {
        (self.nodes.flags[id] & HAS_CREATED != 0).then(|| self.nodes.created[id])
    }

    pub fn attributes(&self, id: usize) -> Option<u32> {
        (self.nodes.flags[id] & HAS_ATTRIBUTES != 0).then(|| self.nodes.attributes[id])
    }

    pub fn meta(&self, id: usize) -> Meta {
        Meta {
            is_dir: self.is_dir(id),
            size: self.size(id),
            modified: self.modified(id),
            created: self.created(id),
            attributes: self.attributes(id),
        }
    }

    pub fn parent(&self, id: usize) -> Parent {
        Parent::decode(self.nodes.parent[id])
    }

    pub fn record(&self, id: usize) -> Option<u32> {
        self.nodes.records.get(id).copied().filter(|&record| record != NONE)
    }

    /// Ancestors of a node from the top: (root, nodes from the top down).
    fn chain(&self, id: usize, chain: &mut Vec<u32>) -> u32 {
        chain.clear();
        let mut current = id as u32;
        loop {
            chain.push(current);
            // Changes in a batch can leave a loop for a moment; never hang on it.
            if chain.len() > self.len() {
                chain.reverse();
                return 0;
            }
            match Parent::decode(self.nodes.parent[current as usize]) {
                Parent::Root(root) => {
                    chain.reverse();
                    return root;
                }
                Parent::Node(parent) => current = parent,
            }
        }
    }

    pub fn path(&self, id: usize) -> PathBuf {
        let mut chain = Vec::new();
        let root = self.chain(id, &mut chain);
        let mut path = self.nodes.roots[root as usize].clone();
        for &node in &chain {
            push_component(&mut path, self.name_os(node as usize));
        }
        PathBuf::from(path)
    }

    /// Writes the full path as text, original or lowercase, into `text`.
    pub fn write_path(&self, id: usize, lowercase: bool, chain: &mut Vec<u32>, text: &mut String) {
        if lowercase {
            self.write_paths(id, chain, None, Some(text));
        } else {
            self.write_paths(id, chain, Some(text), None);
        }
    }

    pub(crate) fn write_paths(
        &self,
        id: usize,
        chain: &mut Vec<u32>,
        original: Option<&mut String>,
        lowered: Option<&mut String>,
    ) {
        let root = self.chain(id, chain) as usize;
        if let Some(text) = original {
            self.format_chain(chain, &self.root_text[root], false, text);
        }
        if let Some(text) = lowered {
            self.format_chain(chain, &self.root_lower[root], true, text);
        }
    }

    fn format_chain(&self, chain: &[u32], root: &str, lowercase: bool, text: &mut String) {
        text.clear();
        text.push_str(root);
        for &node in chain {
            if !text.is_empty() && !text.ends_with(['\\', '/']) {
                text.push(std::path::MAIN_SEPARATOR);
            }
            if lowercase {
                push_lowercase(text, self.name(node as usize));
            } else {
                text.push_str(self.name(node as usize));
            }
        }
    }

    pub fn entry(&self, id: usize) -> Entry {
        let meta = self.meta(id);
        Entry {
            path: self.path(id),
            is_dir: meta.is_dir,
            size: meta.size,
            modified: meta.modified,
            created: meta.created,
            attributes: meta.attributes,
        }
    }

    /// All files and folders as entries with full paths.
    pub fn entries(&self) -> Vec<Entry> {
        self.ids().into_par_iter().map(|id| self.entry(id)).collect()
    }

    /// Whether node ids follow the path order.
    pub fn is_path_sorted(&self) -> bool {
        !self.mutated
    }

    /// Position of each node in path order, or `None` when it equals the id.
    pub fn path_ranks(&self) -> Option<&[u32]> {
        if !self.mutated {
            return None;
        }
        Some(self.ranks.get_or_init(|| self.compute_ranks()))
    }

    fn compute_ranks(&self) -> Vec<u32> {
        let ids = self.ids();
        let num_roots = self.nodes.roots.len();
        let mut dir_bucket = vec![NONE; self.len()];
        let mut num_dirs = 0u32;
        for &id in &ids {
            if self.is_dir(id) {
                dir_bucket[id] = num_dirs;
                num_dirs += 1;
            }
        }
        let num_buckets = num_dirs as usize + num_roots;
        let mut counts = vec![0u32; num_buckets];
        let mut buckets = Vec::with_capacity(ids.len());
        for &id in &ids {
            let bucket = match Parent::decode(self.nodes.parent[id]) {
                Parent::Root(root) => num_dirs + root,
                Parent::Node(parent) => dir_bucket[parent as usize],
            };
            buckets.push(bucket);
            if bucket != NONE {
                counts[bucket as usize] += 1;
            }
        }
        let mut offsets = Vec::with_capacity(num_buckets + 1);
        let mut total = 0u32;
        offsets.push(0);
        for &c in &counts {
            total += c;
            offsets.push(total);
        }
        let mut write_pos = offsets[..num_buckets].to_vec();
        let mut sorted = vec![0u32; total as usize];
        for (&id, &bucket) in ids.iter().zip(&buckets) {
            if bucket == NONE {
                continue;
            }
            let pos = &mut write_pos[bucket as usize];
            sorted[*pos as usize] = id as u32;
            *pos += 1;
        }
        drop((write_pos, buckets));

        let mut bucket_slices: Vec<&mut [u32]> = Vec::with_capacity(num_buckets);
        let mut rest = sorted.as_mut_slice();
        for &c in &counts {
            let (head, tail) = rest.split_at_mut(c as usize);
            if head.len() > 1 {
                bucket_slices.push(head);
            }
            rest = tail;
        }
        bucket_slices.into_par_iter().for_each(|group| {
            group.sort_unstable_by(|&a, &b| {
                let name = |id: u32| self.name_os(id as usize).as_encoded_bytes();
                name(a).cmp(name(b)).then_with(|| a.cmp(&b))
            });
        });

        let bucket_range = |bucket: usize| (offsets[bucket] as usize, offsets[bucket + 1] as usize);
        let mut roots: Vec<u32> = (0..num_roots as u32).collect();
        roots.sort_by(|&a, &b| {
            compare_paths(
                Path::new(&self.nodes.roots[a as usize]),
                Path::new(&self.nodes.roots[b as usize]),
            )
        });
        let mut ranks = vec![u32::MAX; self.len()];
        let mut next_rank = 0;
        for root in roots {
            let mut stack = vec![bucket_range(num_dirs as usize + root as usize)];
            while let Some((next, end)) = stack.last_mut() {
                if next == end {
                    stack.pop();
                    continue;
                }
                let id = sorted[*next];
                *next += 1;
                ranks[id as usize] = next_rank;
                next_rank += 1;
                let bucket = dir_bucket[id as usize];
                if bucket != NONE {
                    stack.push(bucket_range(bucket as usize));
                }
            }
        }
        ranks
    }

    /// Compares two nodes by full path.
    pub fn compare_by_path(&self, a: usize, b: usize) -> Ordering {
        if !self.mutated {
            return a.cmp(&b);
        }
        if let Some(ranks) = self.ranks.get() {
            return ranks[a].cmp(&ranks[b]);
        }
        compare_paths(&self.path(a), &self.path(b))
    }

    fn changed(&mut self) {
        self.mutated = true;
        self.ranks = OnceLock::new();
    }

    // ----- Changes -----

    fn ensure_children(&mut self) -> &FastMap<(u32, u64), u32> {
        if self.children.is_none() {
            let mut map = HashMap::with_capacity_and_hasher(self.live_len(), FastBuildHasher::default());
            for id in 0..self.len() {
                if self.is_live(id) {
                    map.insert((self.nodes.parent[id], name_hash(self.name_os(id))), id as u32);
                }
            }
            self.children = Some(map);
        }
        self.children.as_ref().expect("built above")
    }

    /// The child of `parent` named `name`.
    pub fn child(&mut self, parent: Parent, name: &OsStr) -> Option<usize> {
        self.ensure_children();
        self.child_in(self.children.as_ref().expect("built above"), parent, name)
    }

    #[inline]
    fn child_in(&self, children: &FastMap<(u32, u64), u32>, parent: Parent, name: &OsStr) -> Option<usize> {
        let key = (parent.encode(), name_hash(name));
        let id = *children.get(&key)? as usize;
        (self.is_live(id) && self.name_os(id) == name).then_some(id)
    }

    /// The node at `path`, if it is in the index.
    pub fn find(&mut self, path: &Path) -> Option<usize> {
        self.ensure_children();
        let children = self.children.as_ref().expect("built above");
        if self.nodes.roots.len() == 1 && !self.dead_roots[0] {
            let path_bytes = path.as_os_str().as_encoded_bytes();
            let root_bytes = self.nodes.roots[0].as_encoded_bytes();
            if let Some(rest) = strip_raw_prefix(path_bytes, root_bytes) {
                if !rest.contains(&b'.') {
                    let mut current = Parent::Root(0);
                    let mut found = None;
                    for part in rest.split(|&b| b == b'\\' || b == b'/') {
                        if part.is_empty() {
                            continue;
                        }
                        // SAFETY: `rest` is a valid WTF-8 slice from `OsStr` split on ASCII
                        // separator bytes `< 0x80`, so each sub-slice is valid WTF-8.
                        let name = unsafe { OsStr::from_encoded_bytes_unchecked(part) };
                        let id = self.child_in(children, current, name)?;
                        found = Some(id);
                        current = Parent::Node(id as u32);
                    }
                    return found;
                }
            }
        }
        let (parent, rest) = self.locate_root(path)?;
        let mut current = parent;
        let mut found = None;
        for component in rest.components() {
            let id = self.child_in(children, current, component.as_os_str())?;
            found = Some(id);
            current = Parent::Node(id as u32);
        }
        found
    }

    /// The deepest live root that contains `path`, and the rest of the path.
    fn locate_root<'p>(&self, path: &'p Path) -> Option<(Parent, &'p Path)> {
        if self.nodes.roots.len() == 1 {
            if self.dead_roots[0] {
                return None;
            }
            return path
                .strip_prefix(&self.nodes.roots[0])
                .ok()
                .map(|rest| (Parent::Root(0), rest));
        }
        let mut best: Option<(usize, &Path)> = None;
        for (root, root_path) in self.nodes.roots.iter().enumerate() {
            if self.dead_roots[root] {
                continue;
            }
            if let Ok(rest) = path.strip_prefix(root_path) {
                if best.is_none_or(|(best, _)| self.nodes.roots[best].len() < root_path.len()) {
                    best = Some((root, rest));
                }
            }
        }
        best.map(|(root, rest)| (Parent::Root(root as u32), rest))
    }

    /// The folder that holds `path`: an indexed folder or a root path.
    /// Adds a root path when the folder is not in the index.
    pub fn parent_for(&mut self, path: &Path) -> Parent {
        let folder = path.parent().unwrap_or(Path::new(""));
        if let Some(id) = self.find(folder).filter(|&id| self.is_dir(id)) {
            return Parent::Node(id as u32);
        }
        if let Some(root) = self.nodes.roots.iter().position(|root| Path::new(root) == folder) {
            if !self.dead_roots[root] {
                return Parent::Root(root as u32);
            }
        }
        let root = self.nodes.add_root(folder.as_os_str().to_owned());
        let text = folder.to_string_lossy().into_owned();
        self.root_lower.push(text.to_lowercase());
        self.root_text.push(text);
        self.dead_roots.push(false);
        self.changed();
        Parent::Root(root)
    }

    /// Adds a node and returns its id.
    pub fn insert(&mut self, parent: Parent, name: &OsStr, meta: Meta, record: Option<u32>) -> usize {
        if record.is_none() && !self.nodes.records.is_empty() {
            self.nodes.records.push(NONE);
        }
        if record.is_some() && self.nodes.records.len() < self.len() {
            self.nodes.records.resize(self.len(), NONE);
        }
        let id = self.nodes.push(parent, name, meta, record) as usize;
        if let Some(record) = record {
            self.link_record(record, id as u32);
        }
        let key = (parent.encode(), name_hash(name));
        if let Some(children) = self.children.as_mut() {
            children.insert(key, id as u32);
        }
        self.changed();
        id
    }

    /// Replaces the metadata of a node. Returns whether it changed.
    pub fn set_meta(&mut self, id: usize, meta: Meta) -> bool {
        if self.meta(id) == meta {
            return false;
        }
        let nodes = &mut self.nodes;
        let keep = nodes.flags[id] & (DEAD | NON_ASCII);
        let mut flags = meta.flags() | keep;
        if nodes.omit_extra_meta {
            flags &= !(HAS_CREATED | HAS_ATTRIBUTES);
        } else {
            nodes.created[id] = meta.created.unwrap_or(0);
            nodes.attributes[id] = meta.attributes.unwrap_or(0);
        }
        nodes.flags[id] = flags;
        nodes.size[id] = meta.size.unwrap_or(0);
        nodes.modified[id] = meta.modified.unwrap_or(0);
        true
    }

    /// Moves or renames a node. Its children move with it.
    pub fn rename(&mut self, id: usize, parent: Parent, name: &OsStr) -> bool {
        if self.parent(id) == parent && self.name_os(id) == name {
            return false;
        }
        let old_key = (self.nodes.parent[id], name_hash(self.name_os(id)));
        if let Some(children) = self.children.as_mut() {
            if children.get(&old_key) == Some(&(id as u32)) {
                children.remove(&old_key);
            }
        }
        self.nodes.exact.remove(&(id as u32));
        let text = match name.to_str() {
            Some(text) => Cow::Borrowed(text),
            None => {
                self.nodes.exact.insert(id as u32, name.to_owned());
                name.to_string_lossy()
            }
        };
        let text = truncate(&text, u16::MAX as usize);
        self.nodes.name_at[id] = self.nodes.names.len() as u32;
        self.nodes.name_len[id] = text.len() as u16;
        self.nodes.names.push_str(text);
        if text.is_ascii() {
            self.nodes.flags[id] &= !NON_ASCII;
        } else {
            self.nodes.flags[id] |= NON_ASCII;
        }
        self.nodes.parent[id] = parent.encode();
        if let Some(children) = self.children.as_mut() {
            children.insert((parent.encode(), name_hash(name)), id as u32);
        }
        self.changed();
        true
    }

    /// Starts a batch of changes: removing a folder no longer removes the
    /// nodes below it at once, which costs a pass over the whole index.
    /// [`Self::finish_batch`] does that once for the whole batch.
    pub fn start_batch(&mut self) {
        self.batch = true;
    }

    /// Ends a batch and removes the nodes below removed folders. Returns them.
    pub fn finish_batch(&mut self) -> Vec<usize> {
        self.batch = false;
        if std::mem::take(&mut self.sweep_needed) {
            self.remove_orphans()
        } else {
            Vec::new()
        }
    }

    /// Removes nodes and everything below them. Returns all removed ids;
    /// inside a batch, nodes below removed folders come from
    /// [`Self::finish_batch`] instead.
    pub fn remove(&mut self, ids: &[usize]) -> Vec<usize> {
        let mut removed = Vec::new();
        let mut folders = false;
        for &id in ids {
            if self.is_live(id) {
                folders |= self.is_dir(id);
                self.kill(id);
                removed.push(id);
            }
        }
        if folders {
            removed.extend(self.sweep());
        }
        removed
    }

    fn sweep(&mut self) -> Vec<usize> {
        if self.batch {
            self.sweep_needed = true;
            Vec::new()
        } else {
            self.remove_orphans()
        }
    }

    /// Whether `parent` is the folder `folder` or lies inside it.
    pub fn is_inside(&self, parent: Parent, folder: usize) -> bool {
        let mut current = parent;
        for _ in 0..=self.len() {
            match current {
                Parent::Root(_) => return false,
                Parent::Node(node) if node as usize == folder => return true,
                Parent::Node(node) => current = self.parent(node as usize),
            }
        }
        true
    }

    /// The full path of a folder or root path.
    pub fn parent_path(&self, parent: Parent) -> PathBuf {
        match parent {
            Parent::Root(root) => PathBuf::from(&self.nodes.roots[root as usize]),
            Parent::Node(node) => self.path(node as usize),
        }
    }

    /// Number of removed slots.
    pub fn dead_len(&self) -> usize {
        self.dead
    }

    /// Removes the node at `path`, everything below it, and every root path
    /// inside it. Returns all removed ids.
    pub fn remove_path(&mut self, path: &Path) -> Vec<usize> {
        let mut removed = match self.find(path) {
            Some(id) => self.remove(&[id]),
            None => Vec::new(),
        };
        let mut roots = false;
        for root in 0..self.nodes.roots.len() {
            if !self.dead_roots[root] && Path::new(&self.nodes.roots[root]).starts_with(path) {
                self.dead_roots[root] = true;
                roots = true;
            }
        }
        if roots {
            removed.extend(self.sweep());
        }
        removed
    }

    fn kill(&mut self, id: usize) {
        self.nodes.flags[id] |= DEAD;
        self.dead += 1;
        self.unlink_record(id as u32);
        let key = (self.nodes.parent[id], name_hash(self.name_os(id)));
        if let Some(children) = self.children.as_mut() {
            if children.get(&key) == Some(&(id as u32)) {
                children.remove(&key);
            }
        }
        self.changed();
    }

    /// Removes live nodes below removed folders or roots.
    fn remove_orphans(&mut self) -> Vec<usize> {
        const UNKNOWN: u8 = 0;
        const GONE: u8 = 1;
        const ALIVE: u8 = 2;
        const VISITING: u8 = 3;
        let mut state: Vec<u8> = self.nodes.flags.iter().map(|&flags| if flags & DEAD != 0 { GONE } else { UNKNOWN }).collect();
        let mut chain = Vec::new();
        let mut removed = Vec::new();
        for id in 0..self.len() {
            if state[id] != UNKNOWN {
                continue;
            }
            chain.clear();
            let mut current = id;
            let result = loop {
                chain.push(current);
                state[current] = VISITING;
                match Parent::decode(self.nodes.parent[current]) {
                    Parent::Root(root) => break if self.dead_roots[root as usize] { GONE } else { ALIVE },
                    Parent::Node(parent) => {
                        let parent = parent as usize;
                        match state[parent] {
                            UNKNOWN => current = parent,
                            // A loop is not reachable from any root.
                            VISITING => break GONE,
                            known => break known,
                        }
                    }
                }
            };
            for &node in &chain {
                state[node] = result;
                if result == GONE {
                    removed.push(node);
                }
            }
        }
        for &id in &removed {
            self.kill(id);
        }
        removed
    }

    /// Node of a folder MFT record, or the root path it stands for.
    pub fn folder_of_record(&self, record: u32) -> Option<Parent> {
        if let Some((root_record, root)) = self.root_record {
            if record == root_record {
                return Some(Parent::Root(root));
            }
        }
        let id = *self.by_record.get(record as usize)?;
        (id != NONE && self.is_dir(id as usize) && self.is_live(id as usize)).then_some(Parent::Node(id))
    }

    /// Live nodes of an MFT record (more than one for hard links).
    pub fn nodes_of_record(&self, record: u32) -> Vec<usize> {
        let mut nodes = Vec::new();
        if let Some(&first) = self.by_record.get(record as usize) {
            if first != NONE {
                nodes.push(first as usize);
            }
        }
        if let Some(more) = self.more_links.get(&record) {
            nodes.extend(more.iter().map(|&id| id as usize));
        }
        nodes.retain(|&id| self.is_live(id));
        nodes
    }

    /// Copies the live nodes into new [`Nodes`] in path order, so the
    /// result has no removed slots. Returns the nodes and the root record.
    pub fn compact(&self) -> Nodes {
        let mut order = self.ids();
        if let Some(ranks) = self.path_ranks() {
            order.par_sort_unstable_by_key(|&id| ranks[id]);
        }
        let mut new_id = vec![NONE; self.len()];
        let mut nodes = Nodes::with_capacity_options(
            order.len(),
            self.nodes.names.len(),
            self.nodes.omit_extra_meta,
        );
        for root in &self.nodes.roots {
            nodes.add_root(root.clone());
        }
        for &id in &order {
            let parent = match self.parent(id) {
                Parent::Root(root) => Parent::Root(root),
                Parent::Node(parent) => Parent::Node(new_id[parent as usize]),
            };
            new_id[id] = nodes.push(parent, self.name_os(id), self.meta(id), self.record(id));
        }
        nodes.root_record = self.root_record;
        nodes.shrink_to_fit();
        nodes
    }
}

/// Serialization for the saved index (see [`crate::cache`]).
impl SearchIndex {
    /// Writes the live nodes in path order, so a loaded index has no
    /// removed slots and its ids follow the path order again.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let _ = self.encode_writer(out);
    }

    /// Streams the live nodes in path order into `out`.
    pub fn encode_writer<W: Write>(&self, out: &mut W) -> io::Result<()> {
        let mut order = self.ids();
        if let Some(ranks) = self.path_ranks() {
            order.par_sort_unstable_by_key(|&id| ranks[id]);
        }
        let mut new_id = vec![NONE; self.len()];
        for (position, &id) in order.iter().enumerate() {
            new_id[id] = position as u32;
        }
        let records = self.has_records();
        let no_extra = self.nodes.omit_extra_meta;
        write_u32(out, order.len() as u32)?;
        write_u32(out, self.nodes.roots.len() as u32)?;
        for root in &self.nodes.roots {
            write_bytes(out, &native_bytes(root))?;
        }
        let mode = u8::from(records) | if no_extra { ENCODE_NO_EXTRA_META } else { 0 };
        out.write_all(&[mode])?;
        match self.root_record {
            Some((record, root)) => {
                out.write_all(&[1])?;
                write_u32(out, record)?;
                write_u32(out, root)?;
            }
            None => out.write_all(&[0])?,
        }
        let name_bytes: usize = order.iter().map(|&id| self.nodes.name_len[id] as usize).sum();
        write_u32(out, name_bytes as u32)?;
        for &id in &order {
            out.write_all(self.name(id).as_bytes())?;
        }
        let parent = |id: usize| match self.parent(id) {
            Parent::Root(root) => ROOT | root,
            Parent::Node(node) => new_id[node as usize],
        };
        for &id in &order {
            write_u32(out, parent(id))?;
        }
        for &id in &order {
            out.write_all(&self.nodes.name_len[id].to_le_bytes())?;
        }
        for &id in &order {
            out.write_all(&self.nodes.size[id].to_le_bytes())?;
        }
        for &id in &order {
            out.write_all(&self.nodes.modified[id].to_le_bytes())?;
        }
        if !no_extra {
            for &id in &order {
                out.write_all(&self.nodes.created[id].to_le_bytes())?;
            }
            for &id in &order {
                write_u32(out, self.nodes.attributes[id])?;
            }
        }
        for &id in &order {
            out.write_all(&[self.nodes.flags[id] & !(DEAD | NON_ASCII)])?;
        }
        if records {
            for &id in &order {
                write_u32(out, self.nodes.records[id])?;
            }
        }
        let exact: Vec<(u32, &OsString)> = self
            .nodes
            .exact
            .iter()
            .filter(|(&id, _)| self.is_live(id as usize))
            .map(|(&id, name)| (new_id[id as usize], name))
            .collect();
        write_u32(out, exact.len() as u32)?;
        for (id, name) in exact {
            write_u32(out, id)?;
            write_bytes(out, &native_bytes(name))?;
        }
        Ok(())
    }
}

impl Nodes {
    /// Reads nodes written by [`SearchIndex::encode`]. Returns them and the
    /// number of bytes read. Nodes come out in path order.
    pub fn decode(bytes: &[u8]) -> anyhow::Result<(Self, usize)> {
        let mut cursor = io::Cursor::new(bytes);
        let nodes = Self::decode_reader(&mut cursor, bytes.len() as u64)?;
        Ok((nodes, cursor.position() as usize))
    }

    /// Streams nodes written by [`SearchIndex::encode_writer`].
    pub fn decode_reader<R: Read>(reader: &mut R, total_bytes: u64) -> anyhow::Result<Self> {
        use anyhow::{ensure, Context};
        let count = read_u32(reader)? as usize;
        ensure!((count as u64) <= total_bytes / 20, "damaged index");
        let root_count = read_u32(reader)? as usize;
        ensure!((root_count as u64) <= total_bytes, "damaged index");
        let mut nodes = Nodes::default();
        for _ in 0..root_count {
            nodes.roots.push(from_native_bytes(&read_bytes(reader, total_bytes)?)?);
        }
        let mode = read_u8(reader)?;
        let records = mode & 1 != 0;
        let no_extra = mode & ENCODE_NO_EXTRA_META != 0;
        nodes.omit_extra_meta = no_extra;
        if read_u8(reader)? != 0 {
            let record = read_u32(reader)?;
            let root = read_u32(reader)?;
            ensure!((root as usize) < root_count, "damaged index");
            nodes.root_record = Some((record, root));
        }
        let name_bytes = read_u32(reader)? as usize;
        ensure!((name_bytes as u64) <= total_bytes, "damaged index");
        let mut name_buf = vec![0u8; name_bytes];
        reader.read_exact(&mut name_buf).context("damaged index")?;
        nodes.names = String::from_utf8(name_buf).context("damaged index")?;
        nodes.parent = read_u32_vec(reader, count)?;
        nodes.name_len = read_u16_vec(reader, count)?;
        nodes.size = read_u64_vec(reader, count)?;
        nodes.modified = read_u64_vec(reader, count)?;
        if !no_extra {
            nodes.created = read_u64_vec(reader, count)?;
            nodes.attributes = read_u32_vec(reader, count)?;
        }
        nodes.flags = vec![0u8; count];
        reader.read_exact(&mut nodes.flags).context("damaged index")?;
        if records {
            nodes.records = read_u32_vec(reader, count)?;
        }
        let exact_count = read_u32(reader)? as usize;
        ensure!(exact_count <= count, "damaged index");
        for _ in 0..exact_count {
            let id = read_u32(reader)?;
            ensure!((id as usize) < count, "damaged index");
            nodes.exact.insert(id, from_native_bytes(&read_bytes(reader, total_bytes)?)?);
        }
        // Check every reference, so a damaged file cannot cause a panic later.
        let mut at = 0u32;
        nodes.name_at = Vec::with_capacity(count);
        for (id, &length) in nodes.name_len.iter().enumerate() {
            let end = at as usize + length as usize;
            ensure!(
                end <= nodes.names.len() && nodes.names.is_char_boundary(end),
                "damaged index"
            );
            if !nodes.names.as_bytes()[at as usize..end].is_ascii() {
                nodes.flags[id] |= NON_ASCII;
            }
            if no_extra {
                nodes.flags[id] &= !(HAS_CREATED | HAS_ATTRIBUTES);
            }
            nodes.name_at.push(at);
            at = end as u32;
            let parent = nodes.parent[id];
            ensure!(
                if parent & ROOT != 0 { ((parent & !ROOT) as usize) < root_count } else { (parent as usize) < id },
                "damaged index"
            );
            ensure!(nodes.flags[id] & DEAD == 0, "damaged index");
        }
        ensure!(at as usize == nodes.names.len(), "damaged index");
        // Record numbers size a lookup table; keep them near the node count.
        let limit = 1 << 25;
        ensure!(
            nodes.records.iter().all(|&record| record == NONE || record < limit)
                && nodes.root_record.is_none_or(|(record, _)| record < limit),
            "damaged index"
        );
        Ok(nodes)
    }
}

fn read_u8<R: Read>(reader: &mut R) -> anyhow::Result<u8> {
    use anyhow::Context;
    let mut b = [0u8; 1];
    reader.read_exact(&mut b).context("damaged index")?;
    Ok(b[0])
}

fn read_u32<R: Read>(reader: &mut R) -> anyhow::Result<u32> {
    use anyhow::Context;
    let mut b = [0u8; 4];
    reader.read_exact(&mut b).context("damaged index")?;
    Ok(u32::from_le_bytes(b))
}

fn read_bytes<R: Read>(reader: &mut R, total_bytes: u64) -> anyhow::Result<Vec<u8>> {
    use anyhow::{ensure, Context};
    let length = read_u32(reader)? as usize;
    ensure!((length as u64) <= total_bytes, "damaged index");
    let mut buf = vec![0u8; length];
    reader.read_exact(&mut buf).context("damaged index")?;
    Ok(buf)
}

fn read_u16_vec<R: Read>(reader: &mut R, count: usize) -> anyhow::Result<Vec<u16>> {
    use anyhow::Context;
    let mut out = Vec::with_capacity(count);
    let mut buf = [0u8; 65536];
    let mut rem = count;
    while rem > 0 {
        let take = rem.min(buf.len() / 2);
        let slice = &mut buf[..take * 2];
        reader.read_exact(slice).context("damaged index")?;
        for chunk in slice.as_chunks::<2>().0 {
            out.push(u16::from_le_bytes(*chunk));
        }
        rem -= take;
    }
    Ok(out)
}

fn read_u32_vec<R: Read>(reader: &mut R, count: usize) -> anyhow::Result<Vec<u32>> {
    use anyhow::Context;
    let mut out = Vec::with_capacity(count);
    let mut buf = [0u8; 65536];
    let mut rem = count;
    while rem > 0 {
        let take = rem.min(buf.len() / 4);
        let slice = &mut buf[..take * 4];
        reader.read_exact(slice).context("damaged index")?;
        for chunk in slice.as_chunks::<4>().0 {
            out.push(u32::from_le_bytes(*chunk));
        }
        rem -= take;
    }
    Ok(out)
}

fn read_u64_vec<R: Read>(reader: &mut R, count: usize) -> anyhow::Result<Vec<u64>> {
    use anyhow::Context;
    let mut out = Vec::with_capacity(count);
    let mut buf = [0u8; 65536];
    let mut rem = count;
    while rem > 0 {
        let take = rem.min(buf.len() / 8);
        let slice = &mut buf[..take * 8];
        reader.read_exact(slice).context("damaged index")?;
        for chunk in slice.as_chunks::<8>().0 {
            out.push(u64::from_le_bytes(*chunk));
        }
        rem -= take;
    }
    Ok(out)
}

fn write_u32<W: Write>(out: &mut W, value: u32) -> io::Result<()> {
    out.write_all(&value.to_le_bytes())
}

fn write_bytes<W: Write>(out: &mut W, bytes: &[u8]) -> io::Result<()> {
    write_u32(out, bytes.len() as u32)?;
    out.write_all(bytes)
}

/// The path in UTF-16 (Windows) or raw bytes (other systems).
fn native_bytes(text: &OsStr) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        text.encode_wide().flat_map(u16::to_le_bytes).collect()
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::ffi::OsStrExt;
        text.as_bytes().to_vec()
    }
}

fn from_native_bytes(bytes: &[u8]) -> anyhow::Result<OsString> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        anyhow::ensure!(bytes.len().is_multiple_of(2), "damaged index");
        let wide: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        Ok(OsString::from_wide(&wide))
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(OsStr::from_bytes(bytes).to_owned())
    }
}

fn nodes_name(nodes: &Nodes, id: usize) -> &str {
    let start = nodes.name_at[id] as usize;
    &nodes.names[start..start + nodes.name_len[id] as usize]
}

fn push_lowercase(text: &mut String, name: &str) {
    if name.is_ascii() {
        text.reserve(name.len());
        // SAFETY: every byte in `name` is <= 0x7F and `to_ascii_lowercase()`
        // keeps bytes <= 0x7F, so the appended bytes are valid ASCII/UTF-8.
        unsafe {
            let vec = text.as_mut_vec();
            vec.extend(name.bytes().map(|byte| byte.to_ascii_lowercase()));
        }
    } else {
        for ch in name.chars() {
            text.extend(ch.to_lowercase());
        }
    }
}

fn push_component(path: &mut OsString, name: &OsStr) {
    let bytes = path.as_encoded_bytes();
    if !bytes.is_empty() && !matches!(bytes.last(), Some(b'\\' | b'/')) {
        path.push(std::path::MAIN_SEPARATOR_STR);
    }
    path.push(name);
}

fn strip_raw_prefix<'a>(path: &'a [u8], root: &[u8]) -> Option<&'a [u8]> {
    let rest = path.strip_prefix(root)?;
    if rest.is_empty() || matches!(root.last(), Some(b'\\' | b'/')) {
        Some(rest)
    } else if matches!(rest.first(), Some(b'\\' | b'/')) {
        Some(&rest[1..])
    } else {
        None
    }
}

fn name_hash(name: &OsStr) -> u64 {
    let mut hasher = FastHasher::default();
    hasher.write(name.as_encoded_bytes());
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, is_dir: bool, size: u64) -> Entry {
        Entry {
            path: PathBuf::from(path),
            is_dir,
            size: (!is_dir).then_some(size),
            modified: Some(size * 10),
            created: None,
            attributes: Some(if is_dir { 0x10 } else { 0x20 }),
        }
    }

    fn paths(index: &SearchIndex) -> Vec<PathBuf> {
        let mut ids = index.ids();
        if let Some(ranks) = index.path_ranks() {
            ids.sort_by_key(|&id| ranks[id]);
        }
        ids.iter().map(|&id| index.path(id)).collect()
    }

    fn path_list(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn entries_round_trip_in_path_order() {
        let entries = vec![
            entry("/r/b", true, 0),
            entry("/r/a b.txt", false, 3),
            entry("/r/b/c.txt", false, 5),
            entry("/r/a", true, 0),
            entry("/r/a/z", false, 1),
            entry("/other/x", false, 2),
            entry("/r/отчёт.txt", false, 7),
        ];
        let index = SearchIndex::new(entries.clone(), false);
        assert!(index.is_path_sorted());
        let mut expected: Vec<PathBuf> = entries.iter().map(|entry| entry.path.clone()).collect();
        expected.sort_by(|a, b| compare_paths(a, b));
        assert_eq!(paths(&index), expected);
        for original in &entries {
            let id = (0..index.len()).find(|&id| index.path(id) == original.path).unwrap();
            assert_eq!(&index.entry(id), original);
        }
        let id = (0..index.len()).find(|&id| index.name(id) == "отчёт.txt").unwrap();
        assert_eq!(index.name_lower(id), "отчёт.txt");
        let mut chain = Vec::new();
        let mut text = String::new();
        index.write_path(id, true, &mut chain, &mut text);
        assert_eq!(text, format!("/r{}отчёт.txt", std::path::MAIN_SEPARATOR));
    }

    #[test]
    fn changes_keep_children_and_paths_consistent() {
        let mut index = SearchIndex::new(
            vec![
                entry("/r/a", true, 0),
                entry("/r/a/x.txt", false, 1),
                entry("/r/a/sub", true, 0),
                entry("/r/a/sub/y.txt", false, 2),
                entry("/r/b.txt", false, 3),
            ],
            false,
        );
        let a = index.find(Path::new("/r/a")).unwrap();
        let root = index.parent(a);
        // Rename a folder: its children follow.
        index.rename(a, root, OsStr::new("renamed"));
        assert!(index.find(Path::new("/r/a/sub/y.txt")).is_none());
        let y = index.find(Path::new("/r/renamed/sub/y.txt")).unwrap();
        assert_eq!(index.size(y), Some(2));
        // Add a file in a new folder.
        let parent = index.parent_for(Path::new("/r/renamed/sub/new.txt"));
        let new = index.insert(parent, OsStr::new("new.txt"), entry("/x", false, 9).meta(), None);
        assert_eq!(index.path(new), PathBuf::from("/r/renamed/sub/new.txt"));
        // Remove a folder: everything below goes too.
        let removed = index.remove_path(Path::new("/r/renamed/sub"));
        assert_eq!(removed.len(), 3);
        assert_eq!(paths(&index), path_list(&["/r/b.txt", "/r/renamed", "/r/renamed/x.txt"]));
        assert_eq!(index.live_len(), 3);
        // Compacting keeps the same files in path order.
        let nodes = index.compact();
        let compact = SearchIndex::from_nodes(nodes, true);
        assert_eq!(paths(&compact), path_list(&["/r/b.txt", "/r/renamed", "/r/renamed/x.txt"]));
        assert_eq!(compact.len(), 3);
    }

    #[test]
    fn records_track_hard_links() {
        let mut nodes = Nodes::default();
        let root = nodes.add_root("/v");
        let folder = nodes.push_str(Parent::Root(root), "d", Meta { is_dir: true, ..Meta::default() }, Some(20));
        nodes.push_str(Parent::Node(folder), "one", Meta::default(), Some(30));
        nodes.push_str(Parent::Node(folder), "two", Meta::default(), Some(30));
        let mut index = SearchIndex::from_nodes(nodes, true);
        index.set_root_record(5, root);
        assert_eq!(index.nodes_of_record(30).len(), 2);
        assert_eq!(index.folder_of_record(20), Some(Parent::Node(folder)));
        assert_eq!(index.folder_of_record(5), Some(Parent::Root(root)));
        index.remove(&[1]);
        assert_eq!(index.nodes_of_record(30), [2]);
        index.remove(&[0]);
        assert!(index.nodes_of_record(30).is_empty());
        assert!(index.folder_of_record(20).is_none());
        assert_eq!(index.live_len(), 0);
    }

    #[test]
    fn strip_extra_meta_and_non_ascii_tracking_stay_consistent() {
        let mut entries = vec![
            entry("/r/README.md", false, 12),
            entry("/r/Отчёт.txt", false, 34),
        ];
        entries[0].created = Some(999);
        let mut index = SearchIndex::new(entries, false);
        index.strip_extra_meta();
        let readme = index.find(Path::new("/r/README.md")).unwrap();
        let report = index.find(Path::new("/r/Отчёт.txt")).unwrap();
        assert!(!index.has_non_ascii(readme));
        assert!(index.has_non_ascii(report));
        assert_eq!(index.name_lower(readme), "readme.md");
        assert_eq!(index.name_lower(report), "отчёт.txt");
        assert_eq!(index.created(readme), None);
        assert_eq!(index.attributes(readme), None);

        // Mutations after stripping extra metadata keep invariants intact.
        let parent = index.parent(readme);
        index.rename(readme, parent, OsStr::new("Заметка.md"));
        assert!(index.has_non_ascii(readme));
        assert_eq!(index.name_lower(readme), "заметка.md");
        assert!(index.set_meta(readme, Meta {
            is_dir: false,
            size: Some(77),
            modified: Some(88),
            created: Some(123),
            attributes: Some(0x20),
        }));
        assert_eq!(index.size(readme), Some(77));
        assert_eq!(index.created(readme), None);
        assert_eq!(index.attributes(readme), None);

        let compact = SearchIndex::from_nodes(index.compact(), true);
        let note = (0..compact.len()).find(|&id| compact.name(id) == "Заметка.md").unwrap();
        assert!(compact.has_non_ascii(note));
        assert_eq!(compact.created(note), None);
    }
}
