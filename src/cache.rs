//! Saves an index to a file and loads it back, so the app can show the last
//! index at once and then bring it up to date from the change journal.
//!
//! The file holds a short header (the indexed root and the journal position)
//! followed by the index nodes as flat arrays (see [`SearchIndex::encode`]).

use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{ensure, Context, Result};

use crate::index::{Nodes, SearchIndex};
use crate::usn::JournalState;

const MAGIC: &[u8; 8] = b"EVRIDX\0\x02";

/// A loaded index file.
pub struct Saved {
    pub index: SearchIndex,
    /// The journal position the index matches, for indexes read from the MFT.
    pub journal: Option<JournalState>,
}

/// Encodes the index of `root`.
pub fn encode(root: &Path, index: &SearchIndex, journal: Option<JournalState>) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = encode_writer(root, index, journal, &mut out);
    out
}

/// Streams the encoded index of `root` directly into `out`.
pub fn encode_writer<W: Write>(
    root: &Path,
    index: &SearchIndex,
    journal: Option<JournalState>,
    out: &mut W,
) -> Result<()> {
    out.write_all(MAGIC)?;
    let root = root.as_os_str().as_encoded_bytes();
    out.write_all(&(root.len() as u32).to_le_bytes())?;
    out.write_all(root)?;
    match journal {
        Some(journal) => {
            out.write_all(&[1])?;
            out.write_all(&journal.id.to_le_bytes())?;
            out.write_all(&journal.next_usn.to_le_bytes())?;
        }
        None => out.write_all(&[0])?,
    }
    index.encode_writer(out)?;
    Ok(())
}

/// Decodes a file made by [`encode`]. Fails when the file is damaged or
/// belongs to another root.
pub fn decode(root: &Path, bytes: &[u8]) -> Result<Saved> {
    let mut cursor = std::io::Cursor::new(bytes);
    decode_reader(root, &mut cursor, bytes.len() as u64)
}

/// Streams and decodes a file made by [`encode`] or [`save_index`].
pub fn decode_reader<R: Read>(root: &Path, reader: &mut R, total_bytes: u64) -> Result<Saved> {
    let mut magic = [0u8; MAGIC.len()];
    reader.read_exact(&mut magic).context("damaged index file")?;
    ensure!(&magic == MAGIC, "not an index file");
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).context("damaged index file")?;
    let root_length = u32::from_le_bytes(len_buf) as usize;
    ensure!((root_length as u64) <= total_bytes, "damaged index file");
    let mut root_buf = vec![0u8; root_length];
    reader.read_exact(&mut root_buf).context("damaged index file")?;
    ensure!(
        root_buf == root.as_os_str().as_encoded_bytes(),
        "the index file is for another folder"
    );
    let mut has_journal = [0u8; 1];
    reader.read_exact(&mut has_journal).context("damaged index file")?;
    let journal = if has_journal[0] != 0 {
        let mut buf = [0u8; 16];
        reader.read_exact(&mut buf).context("damaged index file")?;
        Some(JournalState {
            id: u64::from_le_bytes(buf[..8].try_into()?),
            next_usn: i64::from_le_bytes(buf[8..].try_into()?),
        })
    } else {
        None
    };
    let nodes = Nodes::decode_reader(reader, total_bytes)?;
    let mut trailing = [0u8; 1];
    ensure!(reader.read(&mut trailing)? == 0, "damaged index file");
    Ok(Saved {
        index: SearchIndex::from_nodes(nodes, true),
        journal,
    })
}

/// Writes the file through a temporary file, so a crash never leaves a
/// half-written file behind.
pub fn save(file: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let temporary = file.with_extension("tmp");
    let mut out = std::fs::File::create(&temporary)?;
    out.write_all(bytes)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&temporary, file)?;
    Ok(())
}

/// Streams the index directly to disk via a 64 KiB buffer without allocating
/// the full serialized image in RAM.
pub fn save_index(file: &Path, root: &Path, index: &SearchIndex, journal: Option<JournalState>) -> Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let temporary = file.with_extension("tmp");
    {
        let out_file = std::fs::File::create(&temporary)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, out_file);
        encode_writer(root, index, journal, &mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    std::fs::rename(&temporary, file)?;
    Ok(())
}

/// Reads and decodes the index file of `root` by streaming through a 64 KiB buffer.
pub fn load(file: &Path, root: &Path) -> Result<Saved> {
    let file_handle = std::fs::File::open(file)?;
    let total_bytes = file_handle.metadata()?.len();
    let mut reader = BufReader::with_capacity(64 * 1024, file_handle);
    decode_reader(root, &mut reader, total_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Meta, Parent};
    use crate::model::Entry;
    use std::path::PathBuf;

    fn entry(path: &str, is_dir: bool) -> Entry {
        Entry {
            path: PathBuf::from(path),
            is_dir,
            size: (!is_dir).then_some(u64::MAX - 3),
            modified: Some(133_000_000_000_000_000),
            created: None,
            attributes: Some(0x20),
        }
    }

    fn listing(index: &SearchIndex) -> Vec<(PathBuf, Meta, Option<u32>)> {
        let mut list: Vec<_> = index.ids().iter().map(|&id| (index.path(id), index.meta(id), index.record(id))).collect();
        list.sort();
        list
    }

    #[test]
    fn round_trip_keeps_every_field() {
        let mut entries = vec![
            entry("/c/Windows", true),
            entry("/c/Windows/notepad.exe", false),
            entry("/c/Windows/отчёт 😀.txt", false),
            entry("/d", true),
        ];
        entries[3].attributes = None;
        for index in 0..1000 {
            entries.push(entry(&format!("/c/many/{index:06}"), false));
        }
        let mut index = SearchIndex::new(entries, false);
        // Changes leave removed slots; the file holds only live nodes.
        let removed = index.find(Path::new("/c/Windows/notepad.exe")).unwrap();
        index.remove(&[removed]);
        let parent = index.parent_for(Path::new("/c/Windows/new.txt"));
        index.insert(parent, "new.txt".as_ref(), entry("/x", false).meta(), None);
        let journal = Some(JournalState { id: 7, next_usn: -2 });
        let bytes = encode(Path::new("/c"), &index, journal);
        let saved = decode(Path::new("/c"), &bytes).unwrap();
        assert_eq!(saved.journal, journal);
        assert_eq!(listing(&saved.index), listing(&index));
        assert_eq!(saved.index.len(), index.live_len());
        assert!(saved.index.is_path_sorted());
        assert!(decode(Path::new("/other"), &bytes).is_err());
    }

    #[test]
    fn records_survive_and_damaged_files_are_rejected() {
        let mut nodes = Nodes::default();
        let root = nodes.add_root("/v");
        nodes.set_root_record(5, root);
        let folder = nodes.push_str(Parent::Root(root), "d", Meta { is_dir: true, ..Meta::default() }, Some(40));
        nodes.push_str(Parent::Node(folder), "a", Meta::default(), Some(41));
        let index = SearchIndex::from_nodes(nodes, true);
        let bytes = encode(Path::new("/v"), &index, None);
        let saved = decode(Path::new("/v"), &bytes).unwrap();
        assert_eq!(saved.index.nodes_of_record(41).len(), 1);
        assert_eq!(saved.index.folder_of_record(5), Some(Parent::Root(0)));
        for length in 0..bytes.len() {
            assert!(decode(Path::new("/v"), &bytes[..length]).is_err(), "length {length}");
        }
        for position in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[position] ^= 0xFF;
            let _ = decode(Path::new("/v"), &damaged);
        }
    }

    #[test]
    fn streaming_save_index_and_slim_mode_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.bin");
        let mut e1 = entry("/c/Alpha.txt", false);
        e1.created = Some(555);
        let e2 = entry("/c/Папка", true);
        let mut index = SearchIndex::new(vec![e1, e2], false);
        index.strip_extra_meta();
        let journal = Some(JournalState { id: 42, next_usn: 1024 });
        save_index(&path, Path::new("/c"), &index, journal).unwrap();
        let saved = load(&path, Path::new("/c")).unwrap();
        assert_eq!(saved.journal, journal);
        assert_eq!(listing(&saved.index), listing(&index));
        let alpha = (0..saved.index.len()).find(|&i| saved.index.name(i) == "Alpha.txt").unwrap();
        assert_eq!(saved.index.created(alpha), None);
        assert_eq!(saved.index.attributes(alpha), None);
        assert!(!saved.index.has_non_ascii(alpha));
        let folder = (0..saved.index.len()).find(|&i| saved.index.name(i) == "Папка").unwrap();
        assert!(saved.index.has_non_ascii(folder));
    }
}
