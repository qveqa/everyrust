//! Query parsing and matching for local file search.
//!
//! Supported syntax:
//!
//! - space-separated terms are AND-ed: `foo bar`;
//! - `|` separates alternatives (OR): `foo|bar`;
//! - double quotes group a phrase: `"report 2026"`;
//! - `*` and `?` wildcards match the whole name: `*.txt`, `?oo*`;
//! - `/pattern/` is a regular expression: `/\d{4}/`;
//! - by default terms match the file name; `--match-path` matches the full path;
//! - matching is case-insensitive unless `--case` is given;
//! - `--whole-word` requires word boundaries around literal terms.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::path::Path;

use anyhow::{bail, Context, Result};
use memchr::memmem::Finder;
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};

pub use crate::index::SearchIndex;
use crate::model::Entry;

/// Result ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    #[default]
    Name,
    Path,
    Size,
    Modified,
}

/// Matching behaviour for a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub match_path: bool,
    pub regex: bool,
}

/// A parsed query: a disjunction of conjunctions of terms.
#[derive(Clone)]
pub struct Query {
    options: SearchOptions,
    alternatives: Vec<Vec<Term>>,
    needs_original: bool,
    needs_lowered: bool,
}

#[derive(Clone)]
enum GlobKind {
    Suffix(Vec<u8>),
    Prefix(Vec<u8>),
    PrefixSuffix(Vec<u8>, Vec<u8>),
    Contains(Box<Finder<'static>>),
}

#[derive(Clone)]
struct GlobPattern {
    kind: GlobKind,
    fallback: Regex,
}

#[derive(Clone)]
enum Term {
    Literal(Box<Finder<'static>>),
    AnyLine,
    Glob(Box<GlobPattern>),
    /// Wildcard, regular expression, or whole-word pattern.
    Regex(Regex),
}

impl Query {
    /// Parses `text` into a query. Errors on empty input or invalid regexes.
    pub fn parse(text: &str, options: SearchOptions) -> Result<Self> {
        let text = text.trim();
        if text.is_empty() {
            bail!("empty search query");
        }
        if options.regex {
            return Ok(Self {
                options,
                alternatives: vec![vec![Term::Regex(build_regex(text, options.case_sensitive)?)]],
                needs_original: true,
                needs_lowered: false,
            });
        }

        let mut alternatives = Vec::new();
        for part in split_alternatives(text) {
            let mut terms = Vec::new();
            for raw in tokenize(&part) {
                terms.push(compile_term(&raw, options)?);
            }
            if !terms.is_empty() {
                alternatives.push(terms);
            }
        }
        if alternatives.is_empty() {
            bail!("empty search query");
        }
        let (needs_original, needs_lowered) = required_forms(&alternatives, options.case_sensitive);
        Ok(Self {
            options,
            alternatives,
            needs_original,
            needs_lowered,
        })
    }

    /// Whether entry `index` matches one of the alternatives.
    pub fn matches(&self, index: &SearchIndex, entry_index: usize) -> bool {
        if !index.is_live(entry_index) {
            return false;
        }
        if !self.options.match_path {
            return self.matches_text(index.name(entry_index), index.name_lower(entry_index));
        }
        thread_local! {
            static BUFFERS: RefCell<(Vec<u32>, String, String)> = RefCell::default();
        }
        BUFFERS.with(|buffers| {
            let (chain, original, lowered) = &mut *buffers.borrow_mut();
            self.matches_path(index, entry_index, chain, original, lowered)
        })
    }

    #[inline]
    fn matches_path(
        &self,
        index: &SearchIndex,
        entry_index: usize,
        chain: &mut Vec<u32>,
        original: &mut String,
        lowered: &mut String,
    ) -> bool {
        index.write_paths(
            entry_index,
            chain,
            self.needs_original.then_some(original),
            self.needs_lowered.then_some(lowered),
        );
        self.matches_text(
            if self.needs_original { original } else { "" },
            if self.needs_lowered { lowered } else { "" },
        )
    }

    #[inline]
    fn matches_text(&self, original: &str, lowered: &str) -> bool {
        self.alternatives.iter().any(|terms| {
            terms
                .iter()
                .all(|term| term.matches(original, lowered, self.options.case_sensitive))
        })
    }
}

fn required_forms(alternatives: &[Vec<Term>], case_sensitive: bool) -> (bool, bool) {
    let mut needs_original = false;
    let mut needs_lowered = false;
    let mut has_any_line = false;
    for term in alternatives.iter().flatten() {
        match term {
            Term::Literal(_) => {
                if case_sensitive {
                    needs_original = true;
                } else {
                    needs_lowered = true;
                }
            }
            Term::Glob(glob) => {
                needs_original = true;
                if matches!(glob.kind, GlobKind::Contains(_)) && !case_sensitive {
                    needs_lowered = true;
                }
            }
            Term::Regex(_) => needs_original = true,
            Term::AnyLine => has_any_line = true,
        }
    }
    if has_any_line && !needs_lowered {
        needs_original = true;
    }
    (needs_original, needs_lowered)
}

impl GlobPattern {
    #[inline]
    fn matches(&self, original: &str, lowered: &str, case_sensitive: bool) -> bool {
        if !original.is_ascii() {
            return self.fallback.is_match(original);
        }
        let bytes = original.as_bytes();
        let matched = match &self.kind {
            GlobKind::Suffix(suffix) => {
                bytes.len() >= suffix.len()
                    && ascii_bytes_match(&bytes[bytes.len() - suffix.len()..], suffix, case_sensitive)
            }
            GlobKind::Prefix(prefix) => {
                bytes.len() >= prefix.len()
                    && ascii_bytes_match(&bytes[..prefix.len()], prefix, case_sensitive)
            }
            GlobKind::PrefixSuffix(prefix, suffix) => {
                bytes.len() >= prefix.len() + suffix.len()
                    && ascii_bytes_match(&bytes[..prefix.len()], prefix, case_sensitive)
                    && ascii_bytes_match(&bytes[bytes.len() - suffix.len()..], suffix, case_sensitive)
            }
            GlobKind::Contains(finder) => {
                let hay = if case_sensitive { original } else { lowered };
                finder.find(hay.as_bytes()).is_some()
            }
        };
        matched && memchr::memchr(b'\n', bytes).is_none()
    }
}

#[inline]
fn ascii_bytes_match(hay: &[u8], needle: &[u8], case_sensitive: bool) -> bool {
    if case_sensitive {
        hay == needle
    } else {
        hay.eq_ignore_ascii_case(needle)
    }
}

impl Term {
    #[inline]
    fn matches(&self, original: &str, lowered: &str, case_sensitive: bool) -> bool {
        match self {
            Term::Literal(finder) => {
                let text = if case_sensitive { original } else { lowered };
                finder.find(text.as_bytes()).is_some()
            }
            Term::AnyLine => {
                let text = if !original.is_empty() { original } else { lowered };
                memchr::memchr(b'\n', text.as_bytes()).is_none()
            }
            Term::Glob(glob) => glob.matches(original, lowered, case_sensitive),
            Term::Regex(regex) => regex.is_match(original),
        }
    }
}

/// Runs a query over the index and returns matching entries.
///
/// Results are sorted by `sort` in the requested direction and truncated to
/// `limit`. Size sorting keeps directories and unknown sizes at the end.
pub fn search(
    index: &SearchIndex,
    query: &Query,
    sort: SortKey,
    descending: bool,
    limit: Option<usize>,
) -> Vec<Entry> {
    search_indices(index, query, sort, descending, limit)
        .into_par_iter()
        .map(|i| index.entry(i))
        .collect()
}

/// Like [`search`], but returns indexes into [`SearchIndex::entries`] instead
/// of borrows, which is what a UI needs for virtualized result lists.
pub fn search_indices(
    index: &SearchIndex,
    query: &Query,
    sort: SortKey,
    descending: bool,
    limit: Option<usize>,
) -> Vec<usize> {
    if limit == Some(0) {
        return Vec::new();
    }
    let mut hits = filter_indices(index, query, (0..index.len()).into_par_iter());
    if let Some(limit) = limit.filter(|&limit| limit < hits.len()) {
        let _ = index.path_ranks();
        let compare = |a: &usize, b: &usize| {
            compare_entries(index, *a, *b, sort, descending).then_with(|| a.cmp(b))
        };
        hits.select_nth_unstable_by(limit, compare);
        hits.truncate(limit);
        hits.par_sort_unstable_by(compare);
    } else {
        sort_hits(index, &mut hits, sort, descending);
    }
    hits
}

/// Filters a list of entry indexes while preserving its existing order.
pub fn filter_ordered_indices(index: &SearchIndex, query: &Query, order: &[usize]) -> Vec<usize> {
    filter_indices(index, query, order.par_iter().copied())
}

fn filter_indices(
    index: &SearchIndex,
    query: &Query,
    indices: impl IndexedParallelIterator<Item = usize>,
) -> Vec<usize> {
    let uses_regex = query
        .alternatives
        .iter()
        .flatten()
        .any(|term| matches!(term, Term::Regex(_) | Term::Glob(_)));
    let indices = indices.with_min_len(4096);
    if query.options.match_path {
        indices
            .map_init(
                || (query.clone(), Vec::new(), String::new(), String::new()),
                |(query, chain, original, lowered), i| {
                    (index.is_live(i) && query.matches_path(index, i, chain, original, lowered))
                        .then_some(i)
                },
            )
            .filter_map(|hit| hit)
            .collect()
    } else if uses_regex {
        // Each worker gets its own regex scratch space.
        indices
            .map_init(|| query.clone(), |query, i| query.matches(index, i).then_some(i))
            .filter_map(|hit| hit)
            .collect()
    } else {
        indices.filter(|&i| query.matches(index, i)).collect()
    }
}

/// Sorts hit indexes according to `sort`; ties break by path so the order is
/// deterministic across runs.
///
/// Each hit gets a numeric sort key first. Most comparisons then use only that
/// key, which avoids reading the entries and keeps the sort cache-friendly.
pub fn sort_hits(index: &SearchIndex, hits: &mut [usize], sort: SortKey, descending: bool) {
    if hits.len() <= 1 {
        return;
    }
    let direct = |ordering: Ordering| if descending { ordering.reverse() } else { ordering };
    let ranks = index.path_ranks();
    let path_order = |a: usize, b: usize| match ranks {
        Some(ranks) => ranks[a].cmp(&ranks[b]),
        None => a.cmp(&b),
    };
    const PAR_THRESHOLD: usize = 4096;
    if sort == SortKey::Path {
        let cmp = |&a: &usize, &b: &usize| direct(path_order(a, b)).then_with(|| a.cmp(&b));
        if hits.len() >= PAR_THRESHOLD {
            hits.par_sort_unstable_by(cmp);
        } else {
            hits.sort_unstable_by(cmp);
        }
        return;
    }
    let mut keyed: Vec<SortEntry> = if hits.len() >= PAR_THRESHOLD {
        hits.par_iter()
            .map(|&hit| sort_entry(index, hit, sort, descending))
            .collect()
    } else {
        hits.iter()
            .map(|&hit| sort_entry(index, hit, sort, descending))
            .collect()
    };
    if sort == SortKey::Name && hits.len() >= PAR_THRESHOLD {
        sort_by_name_msd(index, &mut keyed, ranks, descending, 0);
        hits.par_iter_mut()
            .zip(keyed.par_iter())
            .for_each(|(hit, sorted)| *hit = sorted.id as usize);
        return;
    }
    let cmp = |left: &SortEntry, right: &SortEntry| {
        left.missing
            .cmp(&right.missing)
            .then_with(|| left.key.cmp(&right.key))
            .then_with(|| {
                let a = left.id as usize;
                let b = right.id as usize;
                let tie = match sort {
                    SortKey::Name => index.name_lower(a).cmp(index.name_lower(b)),
                    _ => Ordering::Equal,
                };
                direct(tie.then_with(|| path_order(a, b))).then_with(|| a.cmp(&b))
            })
    };
    if hits.len() >= PAR_THRESHOLD {
        keyed.par_sort_unstable_by(cmp);
        hits.par_iter_mut()
            .zip(keyed.par_iter())
            .for_each(|(hit, sorted)| *hit = sorted.id as usize);
    } else {
        keyed.sort_unstable_by(cmp);
        for (hit, sorted) in hits.iter_mut().zip(&keyed) {
            *hit = sorted.id as usize;
        }
    }
}

fn sort_by_name_msd(
    index: &SearchIndex,
    slice: &mut [SortEntry],
    ranks: Option<&[u32]>,
    descending: bool,
    offset: usize,
) {
    if slice.len() <= 1 {
        return;
    }
    if offset > 0 {
        for entry in slice.iter_mut() {
            let name = index.name_lower(entry.id as usize).as_bytes();
            let mut prefix = [0u8; 8];
            if offset < name.len() {
                let tail = &name[offset..];
                let len = tail.len().min(8);
                prefix[..len].copy_from_slice(&tail[..len]);
            }
            let raw = u64::from_be_bytes(prefix);
            entry.key = if descending { !raw } else { raw };
        }
    }
    if slice.len() >= 4096 {
        slice.par_sort_unstable_by_key(|entry| entry.key);
    } else {
        slice.sort_unstable_by_key(|entry| entry.key);
    }

    let path_order = |a: usize, b: usize| match ranks {
        Some(ranks) => ranks[a].cmp(&ranks[b]),
        None => a.cmp(&b),
    };
    let direct = |ordering: Ordering| if descending { ordering.reverse() } else { ordering };

    // Process runs with equal 8-byte keys.
    let mut sub_slices: Vec<&mut [SortEntry]> = Vec::new();
    let mut rest = slice;
    while !rest.is_empty() {
        let key = rest[0].key;
        let run_len = rest.iter().position(|e| e.key != key).unwrap_or(rest.len());
        let (run, tail) = rest.split_at_mut(run_len);
        rest = tail;
        if run.len() <= 1 {
            continue;
        }
        let raw_key = if descending { !key } else { key };
        let last_byte = (raw_key & 0xFF) as u8;
        if last_byte == 0 && !run.iter().any(|e| index.name_lower(e.id as usize).as_bytes().contains(&0)) {
            // All names in this run ended cleanly within this 8-byte chunk; only break ties by path.
            let tie_cmp = |left: &SortEntry, right: &SortEntry| {
                let (a, b) = (left.id as usize, right.id as usize);
                direct(path_order(a, b)).then_with(|| a.cmp(&b))
            };
            if run.len() >= 4096 {
                run.par_sort_unstable_by(tie_cmp);
            } else {
                run.sort_unstable_by(tie_cmp);
            }
        } else if run.len() < 64 || offset >= 64 {
            run.sort_unstable_by(|left, right| {
                let (a, b) = (left.id as usize, right.id as usize);
                let tail_a = index.name_lower(a).as_bytes();
                let tail_b = index.name_lower(b).as_bytes();
                let cmp = tail_a.get(offset..).unwrap_or(&[]).cmp(tail_b.get(offset..).unwrap_or(&[]));
                direct(cmp.then_with(|| path_order(a, b))).then_with(|| a.cmp(&b))
            });
        } else {
            sub_slices.push(run);
        }
    }
    if sub_slices.len() > 1 {
        sub_slices
            .into_par_iter()
            .for_each(|run| sort_by_name_msd(index, run, ranks, descending, offset + 8));
    } else if let Some(run) = sub_slices.into_iter().next() {
        sort_by_name_msd(index, run, ranks, descending, offset + 8);
    }
}

#[derive(Clone, Copy)]
struct SortEntry {
    key: u64,
    id: u32,
    missing: bool,
}

const _: () = assert!(std::mem::size_of::<SortEntry>() == 16);

/// A key whose ascending order matches [`compare_entries`] up to its tie-break.
#[inline]
fn sort_entry(index: &SearchIndex, id: usize, sort: SortKey, descending: bool) -> SortEntry {
    let direct = |value: u64| if descending { !value } else { value };
    match sort {
        // Directories and unknown sizes come last in both directions.
        SortKey::Size => match index.size(id).filter(|_| !index.is_dir(id)) {
            Some(size) => SortEntry {
                key: direct(size),
                id: id as u32,
                missing: false,
            },
            None => SortEntry {
                key: 0,
                id: id as u32,
                missing: true,
            },
        },
        SortKey::Modified => SortEntry {
            key: direct(index.modified(id).unwrap_or(0)),
            id: id as u32,
            missing: false,
        },
        SortKey::Name => {
            // The first eight bytes, zero-padded, order like the whole name.
            let mut prefix = [0; 8];
            let name = index.name_lower(id).as_bytes();
            let length = name.len().min(8);
            prefix[..length].copy_from_slice(&name[..length]);
            SortEntry {
                key: direct(u64::from_be_bytes(prefix)),
                id: id as u32,
                missing: false,
            }
        }
        SortKey::Path => SortEntry {
            key: 0,
            id: id as u32,
            missing: false,
        },
    }
}

/// Orders paths component by component, like `Path::cmp` does for normalized
/// paths, but works on the raw bytes. A separator sorts before every other
/// byte, so a folder is followed directly by everything inside it. Unlike
/// `Path::cmp`, drive letters compare by case.
pub fn compare_paths(left: &Path, right: &Path) -> Ordering {
    let left = left.as_os_str().as_encoded_bytes();
    let right = right.as_os_str().as_encoded_bytes();
    let mut offset = 0;
    while let Some(position) = first_difference(&left[offset..], &right[offset..]) {
        let position = offset + position;
        let ordering = separator_rank(left[position]).cmp(&separator_rank(right[position]));
        if ordering != Ordering::Equal {
            return ordering;
        }
        // `/` and `\` are the same separator; keep comparing after it.
        offset = position + 1;
    }
    left.len().cmp(&right.len())
}

fn separator_rank(byte: u8) -> u16 {
    if std::path::is_separator(char::from(byte)) {
        0
    } else {
        u16::from(byte) + 1
    }
}

/// Index of the first differing byte within the shorter length.
fn first_difference(left: &[u8], right: &[u8]) -> Option<usize> {
    let length = left.len().min(right.len());
    let mut offset = 0;
    while offset + 8 <= length {
        let a = u64::from_le_bytes(left[offset..offset + 8].try_into().unwrap());
        let b = u64::from_le_bytes(right[offset..offset + 8].try_into().unwrap());
        if a != b {
            return Some(offset + ((a ^ b).trailing_zeros() / 8) as usize);
        }
        offset += 8;
    }
    (offset..length).find(|&position| left[position] != right[position])
}

/// Inserts new or changed entries into an existing sorted order.
pub fn insert_sorted_indices(
    index: &SearchIndex,
    order: &mut Vec<usize>,
    updated: &[usize],
    sort: SortKey,
    descending: bool,
) {
    if updated.is_empty() {
        return;
    }
    let compare = |a: usize, b: usize| compare_entries(index, a, b, sort, descending).then_with(|| a.cmp(&b));
    let mut updated = updated.to_vec();
    updated.sort_by(|&a, &b| compare(a, b));
    // Find each position by binary search, then merge in one pass.
    let positions: Vec<usize> = updated
        .iter()
        .map(|&new| order.partition_point(|&existing| compare(existing, new) != Ordering::Greater))
        .collect();
    let mut merged = Vec::with_capacity(order.len() + updated.len());
    let mut last = 0;
    for (&new, &position) in updated.iter().zip(&positions) {
        merged.extend_from_slice(&order[last..position]);
        merged.push(new);
        last = position;
    }
    merged.extend_from_slice(&order[last..]);
    *order = merged;
}

fn compare_entries(
    index: &SearchIndex,
    a: usize,
    b: usize,
    sort: SortKey,
    descending: bool,
) -> Ordering {
    let ordering = match sort {
        SortKey::Name => index.name_lower(a).cmp(index.name_lower(b)),
        SortKey::Path => Ordering::Equal,
        SortKey::Size => {
            let left_size = index.size(a).filter(|_| !index.is_dir(a));
            let right_size = index.size(b).filter(|_| !index.is_dir(b));
            match (left_size, right_size) {
                (Some(left), Some(right)) => left.cmp(&right),
                (None, None) => Ordering::Equal,
                _ => return left_size.is_none().cmp(&right_size.is_none()),
            }
        }
        SortKey::Modified => index.modified(a).unwrap_or(0).cmp(&index.modified(b).unwrap_or(0)),
    };
    let ordering = ordering.then_with(|| index.compare_by_path(a, b));
    if descending {
        ordering.reverse()
    } else {
        ordering
    }
}

fn build_regex(pattern: &str, case_sensitive: bool) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .build()
        .with_context(|| format!("invalid regular expression: {pattern}"))
}

fn split_alternatives(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in text.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '|' if !in_quotes => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    parts.push(current);
    parts
}

fn tokenize(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in text.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ch if ch.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    terms.push(std::mem::take(&mut current));
                }
            }
            ch => current.push(ch),
        }
    }
    if !current.is_empty() {
        terms.push(current);
    }
    terms
}

fn compile_term(raw: &str, options: SearchOptions) -> Result<Term> {
    if raw.len() >= 2 && raw.starts_with('/') && raw.ends_with('/') {
        return Ok(Term::Regex(build_regex(
            &raw[1..raw.len() - 1],
            options.case_sensitive,
        )?));
    }
    if !raw.is_empty() && raw.bytes().all(|byte| byte == b'*') {
        // This is the same single-line match as the corresponding anchored glob.
        return Ok(Term::AnyLine);
    }
    if raw.contains('*') || raw.contains('?') {
        let fallback = build_regex(&glob_to_regex(raw), options.case_sensitive)?;
        if let Some(kind) = compile_ascii_glob(raw, options.case_sensitive) {
            return Ok(Term::Glob(Box::new(GlobPattern { kind, fallback })));
        }
        return Ok(Term::Regex(fallback));
    }
    if options.whole_word {
        let escaped = regex::escape(raw);
        let pattern = format!(r"(?:^|[^\p{{L}}\p{{N}}_]){escaped}(?:[^\p{{L}}\p{{N}}_]|$)");
        return Ok(Term::Regex(build_regex(&pattern, options.case_sensitive)?));
    }
    let literal = if options.case_sensitive {
        std::borrow::Cow::Borrowed(raw)
    } else {
        std::borrow::Cow::Owned(raw.to_lowercase())
    };
    Ok(Term::Literal(Box::new(Finder::new(literal.as_bytes()).into_owned())))
}

fn compile_ascii_glob(raw: &str, case_sensitive: bool) -> Option<GlobKind> {
    if !raw.is_ascii() || raw.contains('?') {
        return None;
    }
    let stars = raw.bytes().filter(|&b| b == b'*').count();
    let to_needle = |s: &str| {
        if case_sensitive {
            s.as_bytes().to_vec()
        } else {
            s.to_ascii_lowercase().into_bytes()
        }
    };
    if stars == 1 {
        if let Some(suffix) = raw.strip_prefix('*') {
            return Some(GlobKind::Suffix(to_needle(suffix)));
        }
        if let Some(prefix) = raw.strip_suffix('*') {
            return Some(GlobKind::Prefix(to_needle(prefix)));
        }
        let (prefix, suffix) = raw.split_once('*')?;
        return Some(GlobKind::PrefixSuffix(to_needle(prefix), to_needle(suffix)));
    }
    if stars == 2 && raw.starts_with('*') && raw.ends_with('*') {
        let inner = &raw[1..raw.len() - 1];
        if !inner.is_empty() && !inner.contains('*') {
            let needle = to_needle(inner);
            return Some(GlobKind::Contains(Box::new(Finder::new(&needle).into_owned())));
        }
    }
    None
}

fn glob_to_regex(glob: &str) -> String {
    let mut pattern = String::with_capacity(glob.len() + 2);
    pattern.push('^');
    let mut utf8 = [0u8; 4];
    for ch in glob.chars() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            ch => pattern.push_str(&regex::escape(ch.encode_utf8(&mut utf8))),
        }
    }
    pattern.push('$');
    pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(paths: &[&str]) -> Vec<Entry> {
        paths
            .iter()
            .map(|p| Entry {
                path: std::path::PathBuf::from(p),
                is_dir: false,
                size: Some(1),
                modified: None,
                created: None,
                attributes: None,
            })
            .collect()
    }

    fn options() -> SearchOptions {
        SearchOptions::default()
    }

    fn run(paths: &[&str], query: &str, opts: SearchOptions) -> Vec<String> {
        let index = SearchIndex::new(entries(paths), opts.match_path);
        let query = Query::parse(query, opts).unwrap();
        search(&index, &query, SortKey::Name, false, None)
            .into_iter()
            .map(|e| e.name_string())
            .collect()
    }

    #[test]
    fn tokenize_handles_quotes_and_whitespace() {
        assert_eq!(tokenize(r#"foo "bar baz" qux"#), vec!["foo", "bar baz", "qux"]);
    }

    #[test]
    fn literal_substring_and_and_logic() {
        let paths = ["report.txt", "report_final.txt", "notes.txt"];
        assert_eq!(run(&paths, "report", options()), ["report.txt", "report_final.txt"]);
        assert_eq!(run(&paths, "report final", options()), ["report_final.txt"]);
        assert!(run(&paths, "report missing", options()).is_empty());
    }

    #[test]
    fn quotes_match_phrases() {
        let paths = ["my report.txt", "myreport.txt"];
        assert_eq!(run(&paths, r#""my report""#, options()), ["my report.txt"]);
    }

    #[test]
    fn or_alternatives() {
        let paths = ["a.txt", "b.md", "c.rs"];
        let mut found = run(&paths, "*.txt|*.rs", options());
        found.sort();
        assert_eq!(found, ["a.txt", "c.rs"]);
    }

    #[test]
    fn wildcards_match_whole_name() {
        let paths = ["a.txt", "b.txt", "c.md", "atxt"];
        assert_eq!(run(&paths, "*.txt", options()), ["a.txt", "b.txt"]);
        assert_eq!(run(&paths, "?.txt", options()), ["a.txt", "b.txt"]);
        assert_eq!(run(&paths, "a*", options()), ["a.txt", "atxt"]);
        assert!(run(&paths, "x*", options()).is_empty());
    }

    #[test]
    fn case_sensitivity_is_off_by_default() {
        let paths = ["README.md", "readme.txt"];
        assert_eq!(run(&paths, "readme", options()).len(), 2);
        let mut case_sensitive = options();
        case_sensitive.case_sensitive = true;
        assert_eq!(
            run(&paths, "readme", case_sensitive),
            ["readme.txt"]
        );
    }

    #[test]
    fn whole_word_needs_boundaries() {
        let paths = ["report.txt", "reporter.txt", "my-report.md"];
        let mut opts = options();
        opts.whole_word = true;
        assert_eq!(
            run(&paths, "report", opts),
            ["my-report.md", "report.txt"]
        );
        assert!(run(&["reporter.txt"], "report", opts).is_empty());
    }

    #[test]
    fn match_path_uses_full_path() {
        let paths = [r"C:\docs\a.txt", r"C:\music\a.txt", r"C:\docs\b.md"];
        let mut opts = options();
        opts.match_path = true;
        assert_eq!(run(&paths, r"docs\a.txt", opts), ["a.txt"]);
        assert_eq!(run(&paths, r"docs", opts).len(), 2);
        assert!(run(&paths, r"music\a.txt", options()).is_empty());
    }

    #[test]
    fn regex_terms() {
        let paths = ["report-2024.txt", "report-2026.txt", "notes.txt"];
        let found = run(&paths, r"/\d{4}/", options());
        assert_eq!(found, ["report-2024.txt", "report-2026.txt"]);
    }

    #[test]
    fn regex_mode_uses_whole_query() {
        let paths = ["a1.txt", "a.txt", "b2.txt"];
        let mut opts = options();
        opts.regex = true;
        assert_eq!(
            run(&paths, r"^[ab]\d\.txt$", opts),
            ["a1.txt", "b2.txt"]
        );
    }

    #[test]
    fn results_are_sorted_and_limited() {
        let paths = ["b.txt", "a.txt", "c.txt"];
        let index = SearchIndex::new(entries(&paths), false);
        let query = Query::parse("*.txt", options()).unwrap();
        let hits = search(&index, &query, SortKey::Name, false, Some(2));
        let names: Vec<String> = hits.iter().map(|e| e.name_string()).collect();
        assert_eq!(names, ["a.txt", "b.txt"]);

        let hits = search(&index, &query, SortKey::Name, true, None);
        let names: Vec<String> = hits.iter().map(|e| e.name_string()).collect();
        assert_eq!(names, ["c.txt", "b.txt", "a.txt"]);
    }

    #[test]
    fn size_sort_keeps_directories_and_unknown_sizes_last() {
        let mut files = entries(&["small", "largest", "unknown", "folder", "empty"]);
        files[1].size = Some(u64::MAX);
        files[2].size = None;
        files[3].is_dir = true;
        files[4].size = Some(0);
        let index = SearchIndex::new(files, false);
        let mut hits = [0, 1, 2, 3, 4];
        let names = |hits: &[usize]| hits.iter().map(|&hit| index.name(hit).to_owned()).collect::<Vec<_>>();

        sort_hits(&index, &mut hits, SortKey::Size, true);
        assert_eq!(names(&hits), ["largest", "small", "empty", "unknown", "folder"]);

        sort_hits(&index, &mut hits, SortKey::Size, false);
        assert_eq!(names(&hits), ["empty", "small", "largest", "folder", "unknown"]);
    }

    #[test]
    fn cached_order_and_limited_search_match_full_sort() {
        let mut files = entries(&["report.txt", "report.txt", "notes.txt"]);
        files[1].modified = Some(13);
        for _ in 0..3000 {
            files.extend(entries(&["report2.txt", "draft.txt", "report1.txt"]));
        }
        let index = SearchIndex::new(files, false);
        let query = Query::parse("*.txt|missing", options()).unwrap();
        let sort = SortKey::Name;
        let full = search_indices(&index, &query, sort, true, None);
        let limited = search_indices(&index, &query, sort, true, Some(3010));
        assert_eq!(limited, full[..3010]);

        let query = Query::parse("report*.txt", options()).unwrap();
        let mut order: Vec<usize> = (0..index.len()).collect();
        sort_hits(&index, &mut order, sort, true);
        assert_eq!(
            filter_ordered_indices(&index, &query, &order),
            search_indices(&index, &query, sort, true, None),
        );
    }

    #[test]
    fn path_order_matches_components_and_sorted_indexes_agree() {
        let paths = ["/a b", "/a/x", "/a", "/ab", "/a/x/y", "/a-b/c", "/"];
        let mut sorted: Vec<&Path> = paths.iter().map(Path::new).collect();
        sorted.sort_by(|a, b| compare_paths(a, b));
        let mut expected: Vec<&Path> = paths.iter().map(Path::new).collect();
        expected.sort();
        assert_eq!(sorted, expected);

        let mut files = entries(&["/d/b", "/d/a", "/c", "/d", "/a"]);
        files[0].size = Some(5);
        files[3].is_dir = true;
        let shuffled = SearchIndex::new(files.clone(), false);
        files.sort_by(|a, b| compare_paths(&a.path, &b.path));
        let ordered = SearchIndex::new(files, false);
        assert!(ordered.is_path_sorted());
        for sort in [SortKey::Name, SortKey::Path, SortKey::Size, SortKey::Modified] {
            for descending in [false, true] {
                let names = |index: &SearchIndex| {
                    let mut hits: Vec<usize> = (0..index.len()).collect();
                    sort_hits(index, &mut hits, sort, descending);
                    hits.iter().map(|&hit| index.path(hit)).collect::<Vec<_>>()
                };
                assert_eq!(names(&shuffled), names(&ordered), "{sort:?} {descending}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn mixed_separators_compare_like_path_cmp() {
        let pairs = [(r"C:\a\z", "C:/a/b"), (r"C:\a/b", r"C:/a\b"), (r"C:\a b", "C:/a/b")];
        for (left, right) in pairs {
            assert_eq!(
                compare_paths(Path::new(left), Path::new(right)),
                Path::new(left).cmp(Path::new(right)),
                "{left} vs {right}"
            );
        }
    }

    #[test]
    fn star_glob_keeps_single_line_regex_semantics() {
        assert_eq!(run(&["one.txt", "two\nlines.txt"], "*", options()), ["one.txt"]);
    }

    #[test]
    fn ascii_glob_variants_and_non_ascii_names_match_regex_semantics() {
        let paths = [
            "report_2026.txt",
            "Report_final.TXT",
            "отчёт_2026.txt",
            "bad\nname.txt",
            "sub_report_end.log",
        ];
        assert_eq!(
            run(&paths, "report*.txt", options()),
            ["report_2026.txt", "Report_final.TXT"]
        );
        assert_eq!(
            run(&paths, "*report*", options()),
            ["report_2026.txt", "Report_final.TXT", "sub_report_end.log"]
        );
        assert_eq!(
            run(&paths, "*.txt", options()),
            ["report_2026.txt", "Report_final.TXT", "отчёт_2026.txt"]
        );
        let mut cs = options();
        cs.case_sensitive = true;
        assert_eq!(run(&paths, "Report*.TXT", cs), ["Report_final.TXT"]);
        let mut mp = options();
        mp.match_path = true;
        assert_eq!(run(&[r"C:\work\отчёт.dll", r"C:\work\a\b\n.dll"], "*.dll", mp), ["n.dll", "отчёт.dll"]);
    }
}
