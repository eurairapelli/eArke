//! One immutable piece of the content index: a file table and, for each trigram, the files that
//! contain it as delta-coded varints. Saved segments are memory-mapped and read in place, so
//! neither the table nor the lists are held in the heap.
//!
//! Layout: magic, file records, record offsets, posting lists, dictionary (sorted by trigram),
//! footer.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 4] = b"ARKS";
/// Trigram, file count, offset of the list.
const DICT_ENTRY: usize = 16;
/// Offset of the record offsets, number of files, offset of the dictionary, number of entries,
/// magic.
const FOOTER: usize = 28;

/// A file as a segment knows it; its id is its position in the table.
#[derive(Clone, Copy, Debug)]
pub(super) struct FileRec<'a> {
    pub(super) path: &'a str,
    pub(super) size: u64,
    pub(super) modified_secs: i64,
    /// `false` for a file with no text (binary). It is remembered so that it isn't read again
    /// until it changes.
    pub(super) indexed: bool,
}

#[derive(Debug)]
enum Data {
    Mapped(memmap2::Mmap),
    Owned(Vec<u8>),
}

impl Data {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Mapped(map) => map,
            Self::Owned(bytes) => bytes,
        }
    }
}

#[derive(Debug)]
pub(super) struct Segment {
    /// `None` only while dropping: a mapped file can't be deleted.
    data: Option<Data>,
    /// Where the offsets of the file records start, and how many there are.
    table_at: usize,
    file_count: usize,
    dict_at: usize,
    dict_len: usize,
    /// Where the segment is saved, once it is.
    pub(super) file: OnceLock<PathBuf>,
    /// Set once a saved manifest names the file; otherwise it is deleted with the segment.
    pub(super) keep: AtomicBool,
}

impl Drop for Segment {
    fn drop(&mut self) {
        self.data = None;
        if !self.keep.load(Ordering::Relaxed)
            && let Some(file) = self.file.get()
            && let Err(err) = std::fs::remove_file(file)
        {
            log::debug!("cannot remove {}: {err}", file.display());
        }
    }
}

impl Segment {
    pub(super) fn bytes(&self) -> &[u8] {
        self.data.as_ref().map_or(&[], Data::bytes)
    }

    fn parse(data: Data) -> Option<Self> {
        let bytes = data.bytes();
        let footer_at = bytes.len().checked_sub(FOOTER)?;
        let mut footer = Reader(bytes.get(footer_at..)?);
        let table_at = usize::try_from(footer.u64()?).ok()?;
        let file_count = footer.u32()? as usize;
        let dict_at = usize::try_from(footer.u64()?).ok()?;
        let dict_len = footer.u32()? as usize;
        if footer.take(4)? != MAGIC
            || bytes.get(..4)? != MAGIC
            || table_at.checked_add(file_count.checked_mul(8)?)? > dict_at
            || dict_at.checked_add(dict_len.checked_mul(DICT_ENTRY)?)? != footer_at
        {
            return None;
        }

        Some(Self {
            data: Some(data),
            table_at,
            file_count,
            dict_at,
            dict_len,
            file: OnceLock::new(),
            keep: AtomicBool::new(false),
        })
    }

    pub(super) fn file_count(&self) -> usize {
        self.file_count
    }

    /// The record of file `id`, read in place.
    pub(super) fn record(&self, id: u32) -> Option<FileRec<'_>> {
        let id = id as usize;
        if id >= self.file_count {
            return None;
        }
        let bytes = self.bytes();
        let at = self.table_at + id * 8;
        let at = usize::try_from(Reader(bytes.get(at..at + 8)?).u64()?).ok()?;
        let mut r = Reader(bytes.get(at..self.table_at)?);
        let len = r.u32()? as usize;
        let path = std::str::from_utf8(r.take(len)?).ok()?;
        Some(FileRec {
            path,
            size: r.u64()?,
            modified_secs: r.u64()?.cast_signed(),
            indexed: r.take(1)? != [0],
        })
    }

    /// Maps a saved segment. It is kept on disk when dropped.
    pub(super) fn open(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        // SAFETY: Read-only mapping. Only Arke writes these files, and a segment is written under
        // a temporary name and never changed once renamed into place.
        let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
        let segment = Self::parse(Data::Mapped(map))?;
        segment.keep.store(true, Ordering::Relaxed);
        segment.file.set(path.to_path_buf()).ok()?;
        Some(segment)
    }

    pub(super) fn dict_len(&self) -> usize {
        self.dict_len
    }

    /// The `at`th dictionary entry: trigram, number of files and offset of the list.
    fn entry(&self, at: usize) -> Option<(u32, u32, usize)> {
        let start = self.dict_at + at.checked_mul(DICT_ENTRY)?;
        let mut r = Reader(self.bytes().get(start..start + DICT_ENTRY)?);
        Some((r.u32()?, r.u32()?, usize::try_from(r.u64()?).ok()?))
    }

    pub(super) fn trigram(&self, at: usize) -> Option<u32> {
        (at < self.dict_len)
            .then(|| self.entry(at))
            .flatten()
            .map(|e| e.0)
    }

    /// The ids in the `at`th list, in ascending order.
    pub(super) fn ids(&self, at: usize) -> Ids<'_> {
        let list = self
            .entry(at)
            .and_then(|(_, count, offset)| Some((self.bytes().get(offset..self.dict_at)?, count)));
        let (bytes, left) = list.unwrap_or((&[], 0));
        Ids {
            bytes,
            left,
            last: 0,
        }
    }

    /// Position of a trigram in the dictionary.
    pub(super) fn find(&self, trigram: u32) -> Option<usize> {
        let (mut low, mut high) = (0, self.dict_len);
        while low < high {
            let mid = low.midpoint(high);
            match self.entry(mid)?.0.cmp(&trigram) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// Number of files in the `at`th list.
    pub(super) fn count(&self, at: usize) -> u32 {
        self.entry(at).map_or(0, |e| e.1)
    }
}

/// Decodes one posting list.
pub(super) struct Ids<'a> {
    bytes: &'a [u8],
    left: u32,
    last: u32,
}

impl Iterator for Ids<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        self.left = self.left.checked_sub(1)?;
        let mut delta = 0u32;
        for shift in (0..32).step_by(7) {
            let (&byte, rest) = self.bytes.split_first()?;
            self.bytes = rest;
            delta |= u32::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                break;
            }
        }
        self.last = self.last.wrapping_add(delta);
        Some(self.last)
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

/// Streams a segment out: the file table first, then each list in ascending trigram order.
pub(super) struct SegmentWriter<'a> {
    out: &'a mut dyn Write,
    written: u64,
    table_at: u64,
    file_count: u32,
    dict: Vec<u8>,
    list: Vec<u8>,
}

impl<'a> SegmentWriter<'a> {
    fn new<'f>(
        out: &'a mut dyn Write,
        files: impl Iterator<Item = FileRec<'f>>,
    ) -> io::Result<Self> {
        let mut this = Self {
            out,
            written: 0,
            table_at: 0,
            file_count: 0,
            dict: Vec::new(),
            list: Vec::new(),
        };
        this.put(MAGIC)?;
        let mut offsets = Vec::new();
        for f in files {
            offsets.extend_from_slice(&this.written.to_le_bytes());
            this.put(&len_u32(f.path.len())?.to_le_bytes())?;
            this.put(f.path.as_bytes())?;
            this.put(&f.size.to_le_bytes())?;
            this.put(&f.modified_secs.to_le_bytes())?;
            this.put(&[u8::from(f.indexed)])?;
        }
        this.table_at = this.written;
        this.file_count = len_u32(offsets.len() / 8)?;
        this.put(&offsets)?;
        Ok(this)
    }

    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Adds a trigram's files: `ids` ascending, `trigram` above the previous one.
    pub(super) fn push(&mut self, trigram: u32, ids: &[u32]) -> io::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.dict.extend_from_slice(&trigram.to_le_bytes());
        self.dict
            .extend_from_slice(&len_u32(ids.len())?.to_le_bytes());
        self.dict.extend_from_slice(&self.written.to_le_bytes());

        let mut list = std::mem::take(&mut self.list);
        list.clear();
        let mut previous = 0;
        for &id in ids {
            let mut delta = id - previous;
            previous = id;
            while delta >= 0x80 {
                list.push((delta & 0x7F) as u8 | 0x80);
                delta >>= 7;
            }
            list.push(delta as u8);
        }
        let put = self.put(&list);
        self.list = list;
        put
    }

    fn finish(mut self) -> io::Result<()> {
        let dict_at = self.written;
        let dict = std::mem::take(&mut self.dict);
        self.put(&dict)?;
        self.put(&self.table_at.to_le_bytes())?;
        self.put(&self.file_count.to_le_bytes())?;
        self.put(&dict_at.to_le_bytes())?;
        self.put(&len_u32(dict.len() / DICT_ENTRY)?.to_le_bytes())?;
        self.put(MAGIC)
    }
}

fn len_u32(len: usize) -> io::Result<u32> {
    u32::try_from(len).map_err(io::Error::other)
}

/// A new file name for a segment of the manifest at `manifest`.
fn segment_path(manifest: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(
        "{}{nanos:x}-{}",
        segment_prefix(manifest),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    manifest.with_file_name(name)
}

/// What the names of a manifest's segment files start with.
pub(super) fn segment_prefix(manifest: &Path) -> String {
    let name = manifest.file_name().unwrap_or_default().to_string_lossy();
    format!("{name}.seg-")
}

/// Writes `bytes` of a segment held in memory beside the manifest.
pub(super) fn save_bytes(manifest: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let path = segment_path(manifest);
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Builds a segment: on disk beside `manifest` and mapped, or in memory without one.
pub(super) fn create<'f>(
    manifest: Option<&Path>,
    files: impl Iterator<Item = FileRec<'f>>,
    fill: impl FnOnce(&mut SegmentWriter<'_>) -> io::Result<()>,
) -> io::Result<Segment> {
    let write = move |out: &mut dyn Write| {
        let mut writer = SegmentWriter::new(out, files)?;
        fill(&mut writer)?;
        writer.finish()
    };
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "unreadable segment");

    let Some(manifest) = manifest else {
        let mut bytes = Vec::new();
        write(&mut bytes)?;
        return Segment::parse(Data::Owned(bytes)).ok_or_else(bad);
    };

    if let Some(parent) = manifest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let path = segment_path(manifest);
    let tmp = path.with_extension("tmp");
    let written = (|| {
        let mut out = BufWriter::new(File::create(&tmp)?);
        write(&mut out)?;
        out.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    let segment = Segment::open(&path).ok_or_else(bad)?;
    // Not part of a saved manifest yet.
    segment.keep.store(false, Ordering::Relaxed);
    Ok(segment)
}
