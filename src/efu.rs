//! EFU file list (EFU) reading and writing.
//!
//! EFU is a UTF-8 CSV file whose first line defines the columns; `Filename` is
//! required and `Size`, `Date Modified`, `Date Created`, `Attributes` are
//! optional. Dates are either Windows FILETIMEs or ISO 8601; attributes are
//! decimal or `0x`-prefixed hexadecimal.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::hash::Hasher;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::hash::{FastBuildHasher, FastHasher, FastMap};
use crate::model::Entry;
use crate::timeutil;

const HEADER: [&str; 5] = [
    "Filename",
    "Size",
    "Date Modified",
    "Date Created",
    "Attributes",
];

/// Reads an EFU file list.
///
/// Accepts `.efu` / `.csv` (CSV with a `Filename` column) and `.txt` (one path
/// per line). Relative paths are resolved against the list's own directory.
pub fn read_file_list(path: &Path) -> Result<Vec<Entry>> {
    let base = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let is_plain_text = path
        .extension()
        .map(|e| e.eq_ignore_ascii_case("txt"))
        .unwrap_or(false);
    if is_plain_text {
        return read_plain_text(path, base);
    }

    let bytes = std::fs::read(path)
        .with_context(|| format!("cannot read file list {}", path.display()))?;
    let text = std::str::from_utf8(strip_bom(&bytes))
        .with_context(|| format!("file list {} is not valid UTF-8", path.display()))?;
    parse_csv(text, base).with_context(|| format!("cannot parse file list {}", path.display()))
}

/// Writes entries as an EFU file with the canonical five columns.
pub fn write_file_list(path: &Path, entries: &[Entry]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
    }
    let file = File::create(path)
        .with_context(|| format!("cannot create file list {}", path.display()))?;
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .terminator(csv::Terminator::CRLF)
        .from_writer(BufWriter::new(file));

    writer.write_record(HEADER).context("cannot write EFU header")?;
    let mut record = csv::ByteRecord::new();
    let mut path_buf = String::with_capacity(260);
    let mut num_buf = [0u8; 20];
    for entry in entries {
        record.clear();
        let filename_bytes = match entry.path.to_str() {
            Some(text) if !entry.is_dir || text.ends_with(['\\', '/']) => text.as_bytes(),
            Some(text) => {
                path_buf.clear();
                path_buf.push_str(text);
                path_buf.push('\\');
                path_buf.as_bytes()
            }
            None => {
                path_buf.clear();
                let _ = write!(path_buf, "{}", entry.path.display());
                if entry.is_dir && !path_buf.ends_with(['\\', '/']) {
                    path_buf.push('\\');
                }
                path_buf.as_bytes()
            }
        };
        record.push_field(filename_bytes);
        record.push_field(format_opt_u64(entry.size, &mut num_buf));
        record.push_field(format_opt_u64(entry.modified, &mut num_buf));
        record.push_field(format_opt_u64(entry.created, &mut num_buf));
        record.push_field(format_opt_u64(entry.attributes.map(u64::from), &mut num_buf));
        writer
            .write_byte_record(&record)
            .context("cannot write EFU record")?;
    }
    writer.flush().context("cannot flush EFU writer")?;
    Ok(())
}

fn read_plain_text(path: &Path, base: &Path) -> Result<Vec<Entry>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read file list {}", path.display()))?;
    let mut entries = Vec::with_capacity(text.len() / 48);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (path, trailing_dir) = resolve(base, line);
        entries.push(Entry {
            path,
            is_dir: trailing_dir,
            size: None,
            modified: None,
            created: None,
            attributes: None,
        });
    }
    Ok(entries)
}

fn parse_csv(text: &str, base: &Path) -> Result<Vec<Entry>> {
    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .from_reader(text.as_bytes());
    let headers = reader.headers().context("missing CSV header")?.clone();

    let column = |name: &str| {
        headers
            .iter()
            .position(|header| header.trim().eq_ignore_ascii_case(name))
    };
    let filename_idx = match column("Filename") {
        Some(idx) => idx,
        None => bail!("EFU header has no Filename column"),
    };
    let size_idx = column("Size");
    let modified_idx = column("Date Modified");
    let created_idx = column("Date Created");
    let attributes_idx = column("Attributes");

    // A later entry replaces an earlier entry for the same path.
    let estimated = text.len() / 64;
    let mut entries: Vec<Entry> = Vec::with_capacity(estimated);
    let mut by_hash: FastMap<u64, usize> =
        HashMap::with_capacity_and_hasher(estimated, FastBuildHasher::default());
    let mut collisions: HashMap<String, usize> = HashMap::new();
    let mut record = csv::ByteRecord::new();
    while reader.read_byte_record(&mut record).context("invalid CSV record")? {
        let Some(raw) = cell(&record, Some(filename_idx)) else {
            continue;
        };
        let (path, trailing_dir) = resolve(base, raw);
        let attributes = cell(&record, attributes_idx).and_then(parse_attributes);
        let is_dir = trailing_dir || attributes.map(|a| a & 0x10 != 0).unwrap_or(false);
        let entry = Entry {
            path,
            is_dir,
            size: cell(&record, size_idx).and_then(|s| s.parse().ok()),
            modified: cell(&record, modified_idx).and_then(parse_datetime),
            created: cell(&record, created_idx).and_then(parse_datetime),
            attributes,
        };
        let hash = dedup_hash(&entry.path);
        match by_hash.entry(hash) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(entries.len());
                entries.push(entry);
            }
            std::collections::hash_map::Entry::Occupied(slot) => {
                let existing = *slot.get();
                if paths_eq_ignore_case(&entries[existing].path, &entry.path) {
                    entries[existing] = entry;
                } else {
                    let key = dedup_key(&entry.path);
                    match collisions.entry(key) {
                        std::collections::hash_map::Entry::Vacant(cslot) => {
                            cslot.insert(entries.len());
                            entries.push(entry);
                        }
                        std::collections::hash_map::Entry::Occupied(cslot) => {
                            entries[*cslot.get()] = entry;
                        }
                    }
                }
            }
        }
    }
    Ok(entries)
}

fn cell(record: &csv::ByteRecord, idx: Option<usize>) -> Option<&str> {
    let bytes = record.get(idx?)?;
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty()).then_some(text)
}

fn parse_datetime(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        timeutil::parse_iso8601(text)
    }
}

fn parse_attributes(text: &str) -> Option<u32> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        text.parse().ok()
    }
}

/// Resolves an EFU filename against the list's directory, returning whether the
/// name was written as a folder (trailing separator).
fn resolve(base: &Path, raw: &str) -> (PathBuf, bool) {
    let trailing_dir = raw.ends_with('\\') || raw.ends_with('/');
    let path = Path::new(raw);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if raw.starts_with('\\') || raw.starts_with('/') {
        // A leading separator means "relative to the list's root".
        let root = base
            .ancestors()
            .last()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("\\"));
        root.join(raw.trim_start_matches(['\\', '/']))
    } else {
        base.join(raw)
    };
    (joined, trailing_dir)
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn dedup_hash(path: &Path) -> u64 {
    let mut hasher = FastHasher::default();
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_ascii() {
        for &byte in bytes {
            hasher.write_u8(byte.to_ascii_lowercase());
        }
    } else {
        hasher.write(dedup_key(path).as_bytes());
    }
    hasher.finish()
}

fn paths_eq_ignore_case(left: &Path, right: &Path) -> bool {
    let left_bytes = left.as_os_str().as_encoded_bytes();
    let right_bytes = right.as_os_str().as_encoded_bytes();
    if left_bytes.is_ascii() && right_bytes.is_ascii() {
        left_bytes.eq_ignore_ascii_case(right_bytes)
    } else {
        dedup_key(left) == dedup_key(right)
    }
}

fn dedup_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn format_opt_u64(value: Option<u64>, buf: &mut [u8; 20]) -> &[u8] {
    let Some(mut n) = value else {
        return b"";
    };
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    &buf[pos..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_csv() -> String {
        let mut text = String::from("Filename,Size,Date Modified,Date Created,Attributes\r\n");
        text.push_str("\"C:\\data\\a.txt\",12,134346726600000000,,32\r\n");
        text.push_str("\"C:\\data\\with,comma.txt\",5,,,\r\n");
        text.push_str("\"C:\\data\\say \"\"hi\"\".txt\",3,,,0x20\r\n");
        text.push_str("\"C:\\data\\подпапка\\\",,,,16\r\n");
        text.push_str("\"C:\\data\\iso.md\",7,2026-09-23T21:31:00,2026-09-23,32\r\n");
        text
    }

    #[test]
    fn parses_all_columns() {
        let entries = parse_csv(&sample_csv(), Path::new("C:\\lists")).unwrap();
        let by_name: HashMap<String, Entry> = entries
            .into_iter()
            .map(|e| (e.name_string(), e))
            .collect();

        assert_eq!(by_name.len(), 5);
        let a = &by_name["a.txt"];
        assert_eq!(a.size, Some(12));
        assert_eq!(a.attributes, Some(32));
        assert_eq!(a.modified, Some(134_346_726_600_000_000));

        let comma = &by_name["with,comma.txt"];
        assert_eq!(comma.size, Some(5));

        let quoted = &by_name["say \"hi\".txt"];
        assert_eq!(quoted.attributes, Some(0x20));

        let folder = &by_name["подпапка"];
        assert!(folder.is_dir);

        let iso = &by_name["iso.md"];
        assert_eq!(iso.modified, Some(134_346_726_600_000_000));
        assert_eq!(
            iso.created,
            Some(134_346_726_600_000_000 - 77_460 * 10_000_000)
        );
    }

    #[test]
    fn relative_filenames_resolve_against_list_directory() {
        let text = "Filename\nsub\\file.txt\n";
        let entries = parse_csv(text, Path::new("C:\\lists")).unwrap();
        assert_eq!(entries[0].path, PathBuf::from("C:\\lists\\sub\\file.txt"));
    }

    #[test]
    fn duplicate_filenames_keep_the_last_entry() {
        let text = "Filename,Size\na.txt,1\na.txt,2\n";
        let entries = parse_csv(text, Path::new("C:\\lists")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size, Some(2));
    }

    #[test]
    fn header_is_required() {
        assert!(parse_csv("Size\n12\n", Path::new("C:\\lists")).is_err());
    }

    #[test]
    fn bom_is_supported() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"Filename\nx.txt\n");
        let text = std::str::from_utf8(strip_bom(&bytes)).unwrap();
        let entries = parse_csv(text, Path::new("C:\\lists")).unwrap();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn writes_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let efu = dir.path().join("list.efu");
        let entries = vec![
            Entry {
                path: PathBuf::from("C:\\data\\a.txt"),
                is_dir: false,
                size: Some(12),
                modified: Some(134_346_726_600_000_000),
                created: None,
                attributes: Some(32),
            },
            Entry {
                path: PathBuf::from("C:\\data\\folder"),
                is_dir: true,
                size: None,
                modified: None,
                created: None,
                attributes: Some(16),
            },
        ];
        write_file_list(&efu, &entries).unwrap();
        let text = std::fs::read_to_string(&efu).unwrap();
        assert!(text.starts_with("Filename,Size,Date Modified,Date Created,Attributes"));
        assert!(text.contains("C:\\data\\folder\\"));

        let mut reloaded = read_file_list(&efu).unwrap();
        reloaded.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded[0].path, PathBuf::from("C:\\data\\a.txt"));
        assert!(reloaded[1].is_dir);
        assert_eq!(reloaded[1].attributes, Some(16));
    }

    #[test]
    fn plain_text_lists_are_supported() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("files.txt");
        std::fs::write(&list, "one.txt\nsub\\two.txt\n").unwrap();
        let entries = read_file_list(&list).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, dir.path().join("one.txt"));
    }
}
