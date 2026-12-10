//! Inverted trigram index for fast, Windows-Search-like (and faster) content search across
//! user-selected folders and file extensions (e.g. `.tlpp`, `.prw`, `.prx`, `.ahu`).
//!
//! - Stores only the paths, metadata, and a case-insensitive 3-byte trigram posting list per
//!   indexed file (no full text copy in memory).
//! - Queries of 3+ bytes intersect the rarest trigram posting lists in microseconds and then verify
//!   the exact match + extract the line snippet with [`crate::content::ContentMatcher`].
//! - Incremental refreshes reuse unchanged `(path, size, modified)` entries without re-reading them
//!   from disk.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};

use crate::content::{ContentMatcher, MAX_CONTENT_FILE};
use crate::entry::{Entry, EntryKind};
use crate::fs::Fs;
use crate::index::{is_build_dir, is_skipped_dir};
use crate::index_query::{Kind, Query};
use crate::journal::Journal;
use crate::path::is_within;

/// Default source-code extensions indexed for content search.
pub const DEFAULT_CONTENT_EXTENSIONS: &[&str] = &["tlpp", "prw", "prx", "ahu"];

/// Binary cache magic header and format version.
const MAGIC: &[u8; 4] = b"ARKC";
const FORMAT_VERSION: u32 = 4;
/// Worker threads used when reading and tokenizing files during an index build.
const INDEX_THREADS: usize = 4;
/// Most threads reading candidate files for one search.
const SEARCH_THREADS: usize = 4;
/// Files read between checks of the segment's size.
const READ_BATCH: usize = 64;
/// Postings gathered before a segment is written (8 bytes each while gathering: 24 MiB).
const FLUSH_PAIRS: usize = 3 * 1024 * 1024;
/// More segments than this are merged.
const MAX_SEGMENTS: usize = 8;
/// Segments a build may pile up before merging them on the way.
const MAX_BUILD_SEGMENTS: usize = 64;
/// Files above this size are read one at a time: several at once would add up in memory.
const LARGE_FILE: u64 = 2 * 1024 * 1024;

/// Puts this thread in Windows' background mode (lowest CPU and disk priority) until dropped,
/// so that indexing a whole folder gives way to whatever the user is doing.
struct Background {
    #[cfg(windows)]
    entered: bool,
}

#[cfg(windows)]
impl Background {
    fn enter() -> Self {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        // SAFETY: returns a pseudo handle that needs no closing.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: changes only the calling thread. Fails if it is in background mode already,
        // and then the one who entered leaves it.
        let entered = unsafe { SetThreadPriority(thread, THREAD_MODE_BACKGROUND_BEGIN) }.is_ok();
        Self { entered }
    }
}

#[cfg(windows)]
impl Drop for Background {
    fn drop(&mut self) {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END,
        };
        if !self.entered {
            return;
        }
        // SAFETY: returns a pseudo handle that needs no closing.
        let thread = unsafe { GetCurrentThread() };
        // SAFETY: ends the mode this value began on this thread.
        if let Err(err) = unsafe { SetThreadPriority(thread, THREAD_MODE_BACKGROUND_END) } {
            log::debug!("content index: still in background mode: {err}");
        }
    }
}

#[cfg(not(windows))]
impl Background {
    const fn enter() -> Self {
        Self {}
    }
}

/// Opens a candidate file for a search; `None` if it must not or cannot be read.
pub type Open<'a> = dyn Fn(&Path) -> Option<Box<dyn Read>> + Sync + 'a;

mod follow;
mod segment;

use segment::{FileRec, Segment};
/// Longest string accepted from a cache file (a path or an extension).
const MAX_CACHED_STR: usize = 128 * 1024;

/// Configuration for which folders and extensions are content-indexed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentIndexOptions {
    /// Root folders whose contents are indexed.
    pub roots: Vec<PathBuf>,
    /// Subfolders excluded from content indexing.
    pub excluded: Vec<PathBuf>,
    /// Lowercase extensions without a leading dot (e.g. `"tlpp"`, `"prw"`).
    pub extensions: Vec<String>,
    /// Skip common build/VCS directories (`node_modules`, `target`, `.git`, ...).
    pub skip_build_dirs: bool,
}

impl Default for ContentIndexOptions {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            excluded: Vec::new(),
            extensions: DEFAULT_CONTENT_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            skip_build_dirs: true,
        }
    }
}

/// Normalizes a list of extensions: trims whitespace/dots, lowercases ASCII, deduplicates, sorts.
pub fn normalize_extensions(exts: &[String]) -> Vec<String> {
    let mut set = HashSet::new();
    let mut out = Vec::new();
    for raw in exts {
        let cleaned = raw.trim().trim_start_matches('.').to_ascii_lowercase();
        if !cleaned.is_empty() && set.insert(cleaned.clone()) {
            out.push(cleaned);
        }
    }
    out.sort();
    out
}

/// Parses a comma/semicolon/whitespace-separated extension list (e.g. `"tlpp, prw; .prx ahu"`).
pub fn parse_extensions_input(raw: &str) -> Vec<String> {
    let parts: Vec<String> = raw
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    normalize_extensions(&parts)
}

/// Metadata of one content-indexed file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedContentFile {
    /// Full path on disk.
    pub path: PathBuf,
    /// File name (last path component).
    pub name: String,
    /// File size in bytes.
    pub size: u64,
    /// Last-modified Unix timestamp in seconds.
    pub modified_secs: i64,
}

impl IndexedContentFile {
    /// Builds an [`Entry`] from this indexed file's metadata.
    pub fn to_entry(&self) -> Entry {
        let name: Arc<str> = self.name.as_str().into();
        let sort_key: Arc<str> = self.name.to_ascii_lowercase().into();
        Entry {
            name,
            sort_key,
            kind: EntryKind::File,
            size: self.size,
            modified: Some(
                UNIX_EPOCH + Duration::from_secs(self.modified_secs.max(0).cast_unsigned()),
            ),
            created: None,
            attributes: 0,
            collation: OnceLock::new(),
            shown: None,
        }
    }
}

/// One search hit returned from [`ContentIndex::search`].
#[derive(Clone, Debug)]
pub struct ContentSearchHit {
    /// Full path to the matched file.
    pub path: PathBuf,
    /// File entry metadata.
    pub entry: Entry,
    /// First matching line snippet.
    pub snippet: String,
}

/// Snapshot of content-index progress and size for the UI.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentIndexStatus {
    /// Whether an index build/refresh is currently running.
    pub building: bool,
    /// Number of indexed files.
    pub files: usize,
    /// Number of distinct trigrams in the inverted index.
    pub trigrams: usize,
    /// Unix timestamp (seconds) of the last completed build, if any.
    pub last_built_secs: Option<i64>,
}

/// A segment and the ids in it whose files changed or are gone.
#[derive(Clone, Debug)]
struct Part {
    segment: Arc<Segment>,
    dead: Arc<HashSet<u32>>,
}

impl Part {
    fn live(&self) -> impl Iterator<Item = (u32, FileRec<'_>)> {
        (0..u32::try_from(self.segment.file_count()).unwrap_or(u32::MAX))
            .filter(|id| !self.dead.contains(id))
            .filter_map(|id| Some((id, self.segment.record(id)?)))
    }

    fn live_count(&self) -> usize {
        self.segment.file_count() - self.dead.len()
    }

    /// Ids of the files holding every trigram, ascending; all of them without trigrams.
    fn candidates(&self, trigrams: &[u32]) -> Vec<u32> {
        let segment = &self.segment;
        let mut lists = Vec::with_capacity(trigrams.len());
        for &trigram in trigrams {
            let Some(at) = segment.find(trigram) else {
                return Vec::new();
            };
            lists.push(at);
        }
        lists.sort_unstable_by_key(|&at| segment.count(at));
        let Some((&first, rest)) = lists.split_first() else {
            return Vec::new();
        };
        let mut ids: Vec<u32> = segment.ids(first).collect();
        for &at in rest {
            let mut other = segment.ids(at).peekable();
            ids.retain(|&id| {
                while other.next_if(|&o| o < id).is_some() {}
                other.peek() == Some(&id)
            });
            if ids.is_empty() {
                break;
            }
        }
        ids.retain(|id| !self.dead.contains(id));
        ids
    }
}

/// An immutable trigram index over files matching the configured extensions, made of segments:
/// a change adds a small one and marks the old copies dead, so the rest isn't rewritten.
#[derive(Clone, Debug)]
pub struct ContentIndex {
    parts: Vec<Part>,
    extensions: Vec<String>,
    skip_build_dirs: bool,
    last_built_secs: i64,
    files: usize,
    trigrams: usize,
}

impl ContentIndex {
    fn new(
        parts: Vec<Part>,
        extensions: Vec<String>,
        skip_build_dirs: bool,
        last_built_secs: i64,
    ) -> Self {
        let files = parts
            .iter()
            .map(|p| p.live().filter(|(_, f)| f.indexed).count())
            .sum();
        let trigrams = match parts.as_slice() {
            [] => 0,
            [only] => only.segment.dict_len(),
            many => many
                .iter()
                .flat_map(|p| (0..p.segment.dict_len()).filter_map(|at| p.segment.trigram(at)))
                .collect::<HashSet<u32>>()
                .len(),
        };
        Self {
            parts,
            extensions,
            skip_build_dirs,
            last_built_secs,
            files,
            trigrams,
        }
    }

    /// Number of indexed files.
    pub fn file_count(&self) -> usize {
        self.files
    }

    /// Number of unique trigrams in the index.
    pub fn trigram_count(&self) -> usize {
        self.trigrams
    }

    /// Unix timestamp when the index was last built.
    pub fn last_built_secs(&self) -> i64 {
        self.last_built_secs
    }

    /// Whether `path` is covered by one of the index roots and not excluded.
    pub fn path_covered(path: &Path, roots: &[PathBuf], excluded: &[PathBuf]) -> bool {
        if !roots.iter().any(|r| is_within(path, r)) {
            return false;
        }
        !excluded.iter().any(|e| is_within(path, e))
    }

    /// Builds or incrementally refreshes an index in memory. See [`Self::build_in`].
    pub fn build(
        fs: &dyn Fs,
        options: &ContentIndexOptions,
        prev: Option<&Self>,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        Self::build_in(fs, options, prev, None, cancel)
    }

    /// Builds or incrementally refreshes an index. Only files whose size or time changed since
    /// `prev` are read; with nothing changed the segments of `prev` are reused as they are. New
    /// segments are written beside `store` (the manifest path), or kept in memory without it.
    ///
    /// `None` if cancelled or a segment couldn't be written.
    pub fn build_in(
        fs: &dyn Fs,
        options: &ContentIndexOptions,
        prev: Option<&Self>,
        store: Option<&Path>,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let extensions = normalize_extensions(&options.extensions);
        let reusable = prev
            .filter(|p| p.extensions == extensions && p.skip_build_dirs == options.skip_build_dirs);
        let mut parts = reusable.map_or_else(Vec::new, |p| p.parts.clone());

        // Hashes rather than paths: this is all the memory a refresh needs per known file.
        let hasher = RandomState::new();
        let mut known: HashMap<u64, (u32, u32)> = HashMap::new();
        let mut clashed = Vec::new();
        for (at, part) in (0u32..).zip(&parts) {
            for (id, file) in part.live() {
                clashed.extend(known.insert(hasher.hash_one(file.path), (at, id)));
            }
        }
        // Two paths with one hash (all but impossible): index the earlier one again.
        for (at, id) in clashed {
            Arc::make_mut(&mut parts[at as usize].dead).insert(id);
        }

        let _background = Background::enter();
        let mut pending = Pending::new(store, true);
        if !options.roots.is_empty() && !extensions.is_empty() {
            let ext_set: HashSet<&str> = extensions.iter().map(String::as_str).collect();
            let known_parts = parts.len();
            walk_matching_files(
                fs,
                &options.roots,
                &options.excluded,
                &ext_set,
                options.skip_build_dirs,
                cancel,
                &mut |item| {
                    let path = item.path.to_string_lossy();
                    let hash = hasher.hash_one(&*path);
                    let unchanged = known.get(&hash).is_some_and(|&(at, id)| {
                        parts[at as usize].segment.record(id).is_some_and(|old| {
                            old.path == path
                                && old.size == item.size
                                && old.modified_secs == item.modified_secs
                        })
                    });
                    if unchanged {
                        known.remove(&hash);
                    } else {
                        pending.add(fs, item, cancel, &mut parts, known_parts)?;
                    }
                    Some(())
                },
            )?;
        }

        // What is left in `known` changed or is gone.
        let mut gone: HashMap<u32, Vec<u32>> = HashMap::new();
        for (at, id) in known.into_values() {
            gone.entry(at).or_default().push(id);
        }
        // Before merging: positions are those of the parts the walk started with.
        pending.finish(fs, cancel, &mut parts, gone)?;
        compact(&mut parts, store, cancel)?;

        Some(Self::new(
            parts,
            extensions,
            options.skip_build_dirs,
            now_unix_secs(),
        ))
    }

    /// Brings `self` up to date with the `changed` paths (`true` for a folder moved in), without
    /// walking the rest. A folder that already has indexed files is left alone unless moved in:
    /// what changes inside it is reported by itself.
    ///
    /// `None` if cancelled or a segment couldn't be written.
    pub fn update(
        &self,
        fs: &dyn Fs,
        options: &ContentIndexOptions,
        changed: &HashMap<PathBuf, bool>,
        store: Option<&Path>,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let extensions = normalize_extensions(&options.extensions);
        if extensions != self.extensions || options.skip_build_dirs != self.skip_build_dirs {
            return Self::build_in(fs, options, Some(self), store, cancel);
        }
        let ext_set: HashSet<&str> = extensions.iter().map(String::as_str).collect();

        let mut targets = look_at(fs, options, changed, &ext_set);
        let mut parts = self.parts.clone();
        mark_stale(&mut parts, &mut targets);

        let mut found: HashMap<PathBuf, IndexedContentFile> = HashMap::new();
        for now in targets.into_values() {
            match now {
                Now::File(Some(item)) => {
                    found.insert(item.path.clone(), item);
                }
                Now::Dir {
                    path,
                    moved_in,
                    known,
                } if moved_in || !known => {
                    walk_matching_files(
                        fs,
                        &[path],
                        &options.excluded,
                        &ext_set,
                        options.skip_build_dirs,
                        cancel,
                        &mut |item| {
                            found.insert(item.path.clone(), item);
                            Some(())
                        },
                    )?;
                }
                _ => {}
            }
        }

        let fixed = parts.len();
        let mut pending = Pending::new(store, false);
        for item in found.into_values() {
            pending.add(fs, item, cancel, &mut parts, fixed)?;
        }
        pending.finish(fs, cancel, &mut parts, HashMap::new())?;
        compact(&mut parts, store, cancel)?;

        Some(Self::new(
            parts,
            extensions,
            options.skip_build_dirs,
            now_unix_secs(),
        ))
    }

    /// Whether both hold the same files, so there is nothing new to save.
    fn same_as(&self, other: &Self) -> bool {
        self.extensions == other.extensions
            && self.skip_build_dirs == other.skip_build_dirs
            && self.parts.len() == other.parts.len()
            && self
                .parts
                .iter()
                .zip(&other.parts)
                .all(|(a, b)| Arc::ptr_eq(&a.segment, &b.segment) && a.dead.len() == b.dead.len())
    }

    /// Lets the segment files `next` no longer uses be deleted once nothing reads them.
    fn retire(&self, next: &Self) {
        for old in &self.parts {
            if !next
                .parts
                .iter()
                .any(|p| Arc::ptr_eq(&p.segment, &old.segment))
            {
                old.segment.keep.store(false, Ordering::Relaxed);
            }
        }
    }

    /// Searches the index, reading candidate files through `fs`. See [`Self::search_with`].
    pub fn search(
        &self,
        fs: &dyn Fs,
        query: &Query,
        scope_root: Option<&Path>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Vec<ContentSearchHit> {
        let open = |path: &Path| -> Option<Box<dyn Read>> {
            Some(Box::new(fs.open_sequential(path).ok()?))
        };
        self.search_with(&open, query, scope_root, limit, cancel)
    }

    /// Searches the index:
    /// 1. Looks up trigrams of the needle and intersects their posting lists.
    /// 2. Applies the name and metadata filters of the query.
    /// 3. Reads the candidates with `open`, several at once, to confirm the match and extract a
    ///    snippet. A file `open` refuses is never a hit.
    ///
    /// A needle too short for the index (see [`needle_long_enough`]) finds nothing.
    pub fn search_with(
        &self,
        open: &Open<'_>,
        query: &Query,
        scope_root: Option<&Path>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Vec<ContentSearchHit> {
        if query.kind == Some(Kind::Folder) {
            return Vec::new();
        }
        let Some(needle) = query.content.as_deref().filter(|n| needle_long_enough(n)) else {
            return Vec::new();
        };
        let Some(matcher) = ContentMatcher::new(needle) else {
            return Vec::new();
        };
        let trigrams = extract_unique_trigrams(needle.trim());

        let mut candidates: Vec<(&Segment, u32)> = Vec::new();
        for part in &self.parts {
            if cancel.load(Ordering::Relaxed) {
                return Vec::new();
            }
            for id in part.candidates(&trigrams) {
                let Some(file) = part.segment.record(id) else {
                    continue;
                };
                let path = Path::new(file.path);
                if scope_root.is_some_and(|root| !is_within(path, root)) {
                    continue;
                }
                let name = file_name(path);
                if query.accepts(&name, false, file.size, file.modified_secs)
                    && name_matches(&name, query)
                {
                    candidates.push((&part.segment, id));
                }
            }
        }

        verify(open, &matcher, &candidates, limit, cancel)
    }

    /// Saves the manifest to `path` atomically, and any segment not on disk yet beside it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut manifest = Vec::new();
        manifest.write_all(MAGIC)?;
        write_u32(&mut manifest, FORMAT_VERSION)?;
        write_i64(&mut manifest, self.last_built_secs)?;
        manifest.write_all(&[u8::from(self.skip_build_dirs)])?;

        write_u32(
            &mut manifest,
            u32::try_from(self.extensions.len()).unwrap_or(0),
        )?;
        for ext in &self.extensions {
            write_str(&mut manifest, ext)?;
        }

        write_u32(&mut manifest, u32::try_from(self.parts.len()).unwrap_or(0))?;
        for part in &self.parts {
            let file = match part.segment.file.get() {
                Some(file) if file.parent() == path.parent() => file.clone(),
                _ => {
                    let file = segment::save_bytes(path, part.segment.bytes())?;
                    // Already set when the segment is saved somewhere else; this copy stays.
                    let _ = part.segment.file.set(file.clone());
                    file
                }
            };
            write_str(&mut manifest, &file_name(&file))?;
            write_u32(&mut manifest, u32::try_from(part.dead.len()).unwrap_or(0))?;
            for &id in part.dead.iter() {
                write_u32(&mut manifest, id)?;
            }
        }

        let tmp = path.with_extension("bin.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&manifest)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        for part in &self.parts {
            part.segment.keep.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Loads an index from `path` if present and valid, and removes segment files beside it that
    /// it doesn't use (left by an interrupted build or an older format).
    pub fn load(path: &Path) -> Option<Self> {
        let loaded = Self::read_manifest(path);
        let used: HashSet<String> = loaded
            .iter()
            .flat_map(|i| &i.parts)
            .filter_map(|p| p.segment.file.get())
            .map(|f| file_name(f))
            .collect();
        remove_unused_segments(path, &used);
        loaded
    }

    fn read_manifest(path: &Path) -> Option<Self> {
        let mut r = BufReader::new(File::open(path).ok()?);

        let mut magic = [0u8; 4];
        r.read_exact(&mut magic).ok()?;
        if &magic != MAGIC || read_u32(&mut r).ok()? != FORMAT_VERSION {
            return None;
        }
        let last_built_secs = read_i64(&mut r).ok()?;
        let mut skip_buf = [0u8; 1];
        r.read_exact(&mut skip_buf).ok()?;

        let ext_count = read_u32(&mut r).ok()? as usize;
        let mut extensions = Vec::with_capacity(ext_count.min(4096));
        for _ in 0..ext_count {
            extensions.push(read_str(&mut r).ok()?);
        }

        let part_count = read_u32(&mut r).ok()?;
        let mut parts = Vec::new();
        for _ in 0..part_count {
            let name = read_str(&mut r).ok()?;
            let segment = Segment::open(&path.with_file_name(name))?;
            let dead_count = read_u32(&mut r).ok()?;
            let mut dead = HashSet::new();
            for _ in 0..dead_count {
                let id = read_u32(&mut r).ok()?;
                if id as usize >= segment.file_count() {
                    return None;
                }
                dead.insert(id);
            }
            parts.push(Part {
                segment: Arc::new(segment),
                dead: Arc::new(dead),
            });
        }

        Some(Self::new(
            parts,
            extensions,
            skip_buf[0] != 0,
            last_built_secs,
        ))
    }
}

fn remove_unused_segments(manifest: &Path, used: &HashSet<String>) {
    let Some(entries) = manifest.parent().and_then(|p| std::fs::read_dir(p).ok()) else {
        return;
    };
    let prefix = segment::segment_prefix(manifest);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix)
            && !used.contains(&name)
            && let Err(err) = std::fs::remove_file(entry.path())
        {
            log::debug!("cannot remove {}: {err}", entry.path().display());
        }
    }
}

/// A file waiting to be written to a segment.
struct Row {
    path: String,
    size: u64,
    modified_secs: i64,
    indexed: bool,
}

/// The files and postings gathered for the next segment. Its size is bounded, so that memory
/// use doesn't grow with the number of files.
struct Pending<'a> {
    store: Option<&'a Path>,
    /// Read at background priority.
    background: bool,
    batch: Vec<IndexedContentFile>,
    rows: Vec<Row>,
    /// Trigram in the high half, position in `rows` in the low.
    pairs: Vec<u64>,
}

impl<'a> Pending<'a> {
    const fn new(store: Option<&'a Path>, background: bool) -> Self {
        Self {
            store,
            background,
            batch: Vec::new(),
            rows: Vec::new(),
            pairs: Vec::new(),
        }
    }

    /// Queues a new or changed file. `fixed` is how many leading parts must stay where they are.
    fn add(
        &mut self,
        fs: &dyn Fs,
        file: IndexedContentFile,
        cancel: &AtomicBool,
        parts: &mut Vec<Part>,
        fixed: usize,
    ) -> Option<()> {
        self.batch.push(file);
        if self.batch.len() >= READ_BATCH {
            self.read(fs, cancel, parts)?;
            if parts.len() - fixed > MAX_BUILD_SEGMENTS {
                let mut new = parts.split_off(fixed);
                compact(&mut new, self.store, cancel)?;
                parts.append(&mut new);
            }
        }
        Some(())
    }

    fn read(&mut self, fs: &dyn Fs, cancel: &AtomicBool, parts: &mut Vec<Part>) -> Option<()> {
        let batch = std::mem::take(&mut self.batch);
        let read = extract_trigrams_parallel(fs, &batch, self.background, cancel)?;
        for (file, text) in batch.into_iter().zip(read) {
            // A file that couldn't be read is left out, to be tried again next time.
            let trigrams = match text {
                Text::Unreadable => continue,
                Text::Binary => None,
                Text::Trigrams(t) => Some(t),
            };
            let id = u64::from(u32::try_from(self.rows.len()).ok()?);
            self.rows.push(Row {
                path: file.path.to_string_lossy().into_owned(),
                size: file.size,
                modified_secs: file.modified_secs,
                indexed: trigrams.is_some(),
            });
            self.pairs.extend(
                trigrams
                    .into_iter()
                    .flatten()
                    .map(|t| u64::from(t) << 32 | id),
            );
            if self.pairs.len() >= FLUSH_PAIRS {
                self.write(parts)?;
            }
        }
        Some(())
    }

    fn write(&mut self, parts: &mut Vec<Part>) -> Option<()> {
        if self.rows.is_empty() {
            return Some(());
        }
        self.pairs.sort_unstable();
        let files = self.rows.iter().map(|r| FileRec {
            path: &r.path,
            size: r.size,
            modified_secs: r.modified_secs,
            indexed: r.indexed,
        });
        let pairs = &self.pairs;
        let segment = segment::create(self.store, files, |out| {
            let mut ids = Vec::new();
            for run in pairs.chunk_by(|a, b| a >> 32 == b >> 32) {
                ids.clear();
                ids.extend(run.iter().map(|&p| p as u32));
                out.push((run[0] >> 32) as u32, &ids)?;
            }
            Ok(())
        })
        .inspect_err(|err| log::warn!("content index: cannot write a segment: {err}"))
        .ok()?;
        parts.push(Part {
            segment: Arc::new(segment),
            dead: Arc::default(),
        });
        self.rows.clear();
        self.pairs.clear();
        Some(())
    }

    /// Writes what is left and marks `gone`, ids by position in `parts`, as dead.
    fn finish(
        &mut self,
        fs: &dyn Fs,
        cancel: &AtomicBool,
        parts: &mut Vec<Part>,
        gone: HashMap<u32, Vec<u32>>,
    ) -> Option<()> {
        for (at, ids) in gone {
            Arc::make_mut(&mut parts.get_mut(at as usize)?.dead).extend(ids);
        }
        self.read(fs, cancel, parts)?;
        self.write(parts)
    }
}

/// Drops emptied segments, and merges the small and mostly dead ones when there are too many.
fn compact(parts: &mut Vec<Part>, store: Option<&Path>, cancel: &AtomicBool) -> Option<()> {
    parts.retain(|p| p.live_count() > 0);
    let wasteful = |p: &Part| p.dead.len() > p.segment.file_count() / 2;
    if parts.len() <= MAX_SEGMENTS && !parts.iter().any(wasteful) {
        return Some(());
    }
    // Mostly dead first, then smallest: the large segments are rewritten as rarely as possible.
    parts.sort_by_key(|p| (!wasteful(p), p.live_count()));
    let mut take = parts.iter().take_while(|p| wasteful(p)).count();
    if parts.len() > MAX_SEGMENTS {
        // Segments of a similar size only, so that a few changed files don't rewrite a large one.
        let mut gathered: usize = parts[..take].iter().map(Part::live_count).sum();
        while parts
            .get(take)
            .is_some_and(|p| take < 2 || p.live_count() <= (gathered * 4).max(1024))
        {
            gathered += parts[take].live_count();
            take += 1;
        }
    }
    let merged = merge(&parts[..take], store, cancel)?;
    parts.drain(..take);
    parts.push(Part {
        segment: Arc::new(merged),
        dead: Arc::default(),
    });
    Some(())
}

/// One segment holding the live files of `parts`, streaming their lists in trigram order.
fn merge(parts: &[Part], store: Option<&Path>, cancel: &AtomicBool) -> Option<Segment> {
    // For each part, the new id of each old one (`u32::MAX` for a dead one).
    let mut remap: Vec<Vec<u32>> = Vec::with_capacity(parts.len());
    let mut count = 0u32;
    for part in parts {
        let mut ids = vec![u32::MAX; part.segment.file_count()];
        for (old, _) in part.live() {
            ids[old as usize] = count;
            count = count.checked_add(1)?;
        }
        remap.push(ids);
    }
    let files = parts.iter().flat_map(|p| p.live().map(|(_, file)| file));

    segment::create(store, files, |out| {
        let mut next = vec![0usize; parts.len()];
        let mut ids = Vec::new();
        loop {
            let Some(trigram) = parts
                .iter()
                .zip(&next)
                .filter_map(|(p, &at)| p.segment.trigram(at))
                .min()
            else {
                return Ok(());
            };
            if cancel.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            ids.clear();
            // New ids grow from part to part, so appending keeps the list sorted.
            for ((part, at), remap) in parts.iter().zip(&mut next).zip(&remap) {
                if part.segment.trigram(*at) == Some(trigram) {
                    ids.extend(
                        part.segment
                            .ids(*at)
                            .filter_map(|old| remap.get(old as usize).copied())
                            .filter(|&new| new != u32::MAX),
                    );
                    *at += 1;
                }
            }
            out.push(trigram, &ids)?;
        }
    })
    .inspect_err(|err| log::debug!("content index: segments not merged: {err}"))
    .ok()
}

/// Reads the candidates on several threads until `limit` of them matched; the hits are in
/// candidate order.
fn verify(
    open: &Open<'_>,
    matcher: &ContentMatcher,
    candidates: &[(&Segment, u32)],
    limit: usize,
    cancel: &AtomicBool,
) -> Vec<ContentSearchHit> {
    let next = AtomicUsize::new(0);
    let found = AtomicUsize::new(0);
    let hits: Mutex<Vec<(usize, ContentSearchHit)>> = Mutex::new(Vec::new());
    let large = Mutex::new(());
    let work = || {
        while !cancel.load(Ordering::Relaxed) && found.load(Ordering::Relaxed) < limit {
            let at = next.fetch_add(1, Ordering::Relaxed);
            let Some(&(segment, id)) = candidates.get(at) else {
                return;
            };
            let Some(file) = segment.record(id) else {
                continue;
            };
            let path = Path::new(file.path);
            let one_at_a_time = (file.size > LARGE_FILE).then(|| large.lock());
            let snippet = open(path)
                .and_then(read_text)
                .and_then(|text| matcher.find(&mut text.as_bytes(), cancel).ok().flatten());
            drop(one_at_a_time);
            if let Some(snippet) = snippet {
                let entry = IndexedContentFile {
                    path: path.to_path_buf(),
                    name: file_name(path),
                    size: file.size,
                    modified_secs: file.modified_secs,
                }
                .to_entry();
                hits.lock().push((
                    at,
                    ContentSearchHit {
                        path: path.to_path_buf(),
                        entry,
                        snippet,
                    },
                ));
                found.fetch_add(1, Ordering::Relaxed);
            }
        }
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(SEARCH_THREADS)
        .min(candidates.len());
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(work);
        }
        work();
    });
    let mut hits = hits.into_inner();
    // Every candidate before the last one read was read too, so these are the first matches.
    hits.sort_unstable_by_key(|(at, _)| *at);
    hits.into_iter().take(limit).map(|(_, hit)| hit).collect()
}

/// Thread-safe background service managing [`ContentIndex`] lifecycle and queries.
pub struct ContentIndexService {
    fs: Arc<dyn Fs>,
    cache_path: Option<PathBuf>,
    options: RwLock<ContentIndexOptions>,
    index: RwLock<Option<Arc<ContentIndex>>>,
    building: AtomicBool,
    cancel: Mutex<Option<Arc<AtomicBool>>>,
    /// One build at a time: a superseded one may still be finishing, and two would double the
    /// memory and disk work.
    build_lock: Mutex<()>,
    /// The drives' change journal, where the process may read it (the search service).
    journal: Option<Arc<dyn Journal>>,
}

impl ContentIndexService {
    /// Creates a new service. The first [`Self::rebuild`] loads the cache at `cache_path` and
    /// walks the folders; after that they are watched and only what changed is read, for as
    /// long as the service lives. Without a path the index stays in memory.
    pub fn new(
        fs: Arc<dyn Fs>,
        cache_path: Option<PathBuf>,
        options: ContentIndexOptions,
    ) -> Arc<Self> {
        Self::spawn(fs, None, cache_path, options)
    }

    /// A service that follows the drives' change journal: it starts by itself, and after a
    /// restart applies only what changed meanwhile.
    pub fn following(
        fs: Arc<dyn Fs>,
        journal: Arc<dyn Journal>,
        cache_path: Option<PathBuf>,
        options: ContentIndexOptions,
    ) -> Arc<Self> {
        Self::spawn(fs, Some(journal), cache_path, options)
    }

    fn spawn(
        fs: Arc<dyn Fs>,
        journal: Option<Arc<dyn Journal>>,
        cache_path: Option<PathBuf>,
        options: ContentIndexOptions,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            fs,
            cache_path,
            options: RwLock::new(options),
            index: RwLock::new(None),
            // Busy until the follower has loaded or walked.
            building: AtomicBool::new(journal.is_some()),
            cancel: Mutex::new(None),
            build_lock: Mutex::new(()),
            journal,
        });
        follow::spawn(Arc::downgrade(&service));
        service
    }

    /// Cancels the build under way.
    pub fn stop(&self) {
        let current = self.cancel.lock().take();
        if let Some(cancel) = current {
            cancel.store(true, Ordering::Relaxed);
        }
        self.building.store(false, Ordering::Relaxed);
    }

    /// Whether a build or refresh is running.
    pub fn is_building(&self) -> bool {
        self.building.load(Ordering::Relaxed)
    }

    /// Returns current status for UI display.
    pub fn status(&self) -> ContentIndexStatus {
        let guard = self.index.read();
        match guard.as_deref() {
            Some(idx) => ContentIndexStatus {
                building: self.building.load(Ordering::Relaxed),
                files: idx.file_count(),
                trigrams: idx.trigram_count(),
                last_built_secs: Some(idx.last_built_secs()),
            },
            None => ContentIndexStatus {
                building: self.building.load(Ordering::Relaxed),
                files: 0,
                trigrams: 0,
                last_built_secs: None,
            },
        }
    }

    /// Updates indexing options; triggers a background rebuild if they changed.
    pub fn update_options(self: &Arc<Self>, new_options: ContentIndexOptions) {
        let changed = {
            let mut guard = self.options.write();
            if *guard == new_options {
                false
            } else {
                *guard = new_options;
                true
            }
        };
        if !changed {
            return;
        }
        if self.journal.is_some() {
            // The follower takes the journal positions before it walks.
            self.building.store(true, Ordering::Relaxed);
        } else {
            self.rebuild();
        }
    }

    /// Triggers an asynchronous incremental rebuild of the content index.
    pub fn rebuild(self: &Arc<Self>) {
        let cancel = self.begin_build();
        let svc = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("arke-content-index".to_string())
            .spawn(move || svc.run_build(&cancel));
        if spawned.is_err() {
            self.building.store(false, Ordering::Relaxed);
        }
    }

    /// Marks a build as under way, cancelling the one before.
    fn begin_build(&self) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        // The build replaced here is cancelled and leaves the flag to this one.
        let previous = self.cancel.lock().replace(Arc::clone(&cancel));
        if let Some(previous) = previous {
            previous.store(true, Ordering::Relaxed);
        }
        self.building.store(true, Ordering::Relaxed);
        cancel
    }

    /// Walks the folders on this thread. `false` if it was cancelled or failed.
    fn walk_now(&self) -> bool {
        let cancel = self.begin_build();
        self.run_build(&cancel)
    }

    /// Reads the saved index, if none is loaded yet. `false` if there is none.
    fn load_cached(&self) -> bool {
        let _building = self.build_lock.lock();
        if self.index.read().is_none()
            && let Some(cached) = self.cache_path.as_deref().and_then(ContentIndex::load)
        {
            *self.index.write() = Some(Arc::new(cached));
        }
        self.index.read().is_some()
    }

    /// Applies changed paths on this thread. `false` if a walk is needed instead.
    fn update_now(&self, changed: &HashMap<PathBuf, bool>) -> bool {
        let building = self.build_lock.lock();
        let Some(prev) = self.index.read().clone() else {
            return false;
        };
        let options = self.options.read().clone();
        let store = self.cache_path.as_deref();
        // Stopping drops the service; there is nothing else to cancel a few files for.
        let cancel = AtomicBool::new(false);
        let Some(built) = prev.update(&*self.fs, &options, changed, store, &cancel) else {
            return false;
        };
        let saved = self.publish(Some(&prev), built);
        drop(building);
        saved
    }

    /// Saves what differs from `prev` and makes `built` the index searched.
    fn publish(&self, prev: Option<&ContentIndex>, built: ContentIndex) -> bool {
        let unchanged = prev.is_some_and(|p| p.same_as(&built));
        let mut saved = true;
        if !unchanged && let Some(path) = self.cache_path.as_deref() {
            match built.save(path) {
                Ok(()) => {
                    if let Some(prev) = prev {
                        prev.retire(&built);
                    }
                }
                Err(err) => {
                    log::warn!("content index: cannot save {}: {err}", path.display());
                    saved = false;
                }
            }
        }
        *self.index.write() = Some(Arc::new(built));
        saved
    }

    fn run_build(&self, cancel: &Arc<AtomicBool>) -> bool {
        let building = self.build_lock.lock();
        let done = !cancel.load(Ordering::Relaxed) && self.refresh(cancel);
        // Held until here: one build at a time.
        drop(building);

        let latest = self
            .cancel
            .lock()
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, cancel));
        if latest {
            self.building.store(false, Ordering::Relaxed);
        }
        done
    }

    fn refresh(&self, cancel: &AtomicBool) -> bool {
        if self.index.read().is_none()
            && let Some(cached) = self.cache_path.as_deref().and_then(ContentIndex::load)
        {
            *self.index.write() = Some(Arc::new(cached));
        }
        let options = self.options.read().clone();
        let prev = self.index.read().clone();
        let store = self.cache_path.as_deref();
        let Some(built) =
            ContentIndex::build_in(&*self.fs, &options, prev.as_deref(), store, cancel)
        else {
            return false;
        };
        !cancel.load(Ordering::Relaxed) && self.publish(prev.as_deref(), built)
    }

    /// Queries the current content index if available.
    pub fn search(
        &self,
        query: &Query,
        scope_root: Option<&Path>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Option<Vec<ContentSearchHit>> {
        let idx = self.index.read().clone()?;
        Some(idx.search(&*self.fs, query, scope_root, limit, cancel))
    }

    /// [`Self::search`] reading the files through `open`, for a caller that decides which of
    /// them may be read.
    pub fn search_with(
        &self,
        open: &Open<'_>,
        query: &Query,
        scope_root: Option<&Path>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Option<Vec<ContentSearchHit>> {
        let idx = self.index.read().clone()?;
        Some(idx.search_with(open, query, scope_root, limit, cancel))
    }

    /// Returns whether `path` is covered by the configured roots & exclusions.
    pub fn covers_path(&self, path: &Path) -> bool {
        let opts = self.options.read();
        ContentIndex::path_covered(path, &opts.roots, &opts.excluded)
    }
}

/// Whether a change at `path` can matter: a file with one of the extensions, or anything that
/// isn't a file now (a folder, or what was removed or renamed).
fn could_be_indexed(path: &Path, extensions: &[String], excluded: &[PathBuf]) -> bool {
    if excluded.iter().any(|x| is_within(path, x)) {
        return false;
    }
    let listed = path.extension().is_some_and(|e| {
        let e = e.to_string_lossy().to_ascii_lowercase();
        extensions.contains(&e)
    });
    listed || !path.is_file()
}

/// Whether a walk of the roots would reach `path` (a folder when `is_dir`).
fn reached_by_walk(path: &Path, is_dir: bool, options: &ContentIndexOptions) -> bool {
    if options.excluded.iter().any(|x| is_within(path, x)) {
        return false;
    }
    options.roots.iter().any(|root| {
        if !is_within(path, root) {
            return false;
        }
        let below = path.components().skip(root.components().count());
        let mut dirs: Vec<_> = below.collect();
        if !is_dir {
            dirs.pop();
        }
        dirs.iter().all(|c| {
            let name = c.as_os_str().to_string_lossy().to_ascii_lowercase();
            let build = || is_build_dir(&name, &mut std::iter::empty());
            !(is_skipped_dir(&name) || options.skip_build_dirs && build())
        })
    })
}

/// A changed path, as it is now.
enum Now {
    Gone,
    /// `None` once found unchanged, or if it isn't one to index.
    File(Option<IndexedContentFile>),
    Dir {
        path: PathBuf,
        moved_in: bool,
        /// Some indexed file is under it, so it isn't new.
        known: bool,
    },
}

/// What each changed path is now, by its lowercase spelling.
fn look_at(
    fs: &dyn Fs,
    options: &ContentIndexOptions,
    changed: &HashMap<PathBuf, bool>,
    ext_set: &HashSet<&str>,
) -> HashMap<String, Now> {
    let mut targets = HashMap::new();
    for (path, &moved_in) in changed {
        let now = match fs.stat(path) {
            Ok(entry) => match entry.kind {
                EntryKind::Dir if reached_by_walk(path, true, options) => Now::Dir {
                    path: path.clone(),
                    moved_in,
                    known: false,
                },
                EntryKind::File if reached_by_walk(path, false, options) => {
                    Now::File(indexable(path.clone(), &entry, ext_set))
                }
                _ => Now::Gone,
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Now::Gone,
            // Busy or denied: keep what is known.
            Err(_) => continue,
        };
        let mut key = String::new();
        lowercase_into(&mut key, &path.to_string_lossy());
        targets.insert(key, now);
    }
    targets
}

/// Marks the records the changes replace, in one pass over them: no map of every path is needed.
fn mark_stale(parts: &mut [Part], targets: &mut HashMap<String, Now>) {
    let mut key = String::new();
    for part in parts {
        let mut dead = Vec::new();
        for (id, file) in part.live() {
            lowercase_into(&mut key, file.path);
            // The path itself or the closest changed folder above it.
            let mut at = key.as_str();
            let target = loop {
                if targets.contains_key(at) {
                    break Some(at);
                }
                match at.rfind(std::path::MAIN_SEPARATOR) {
                    Some(cut) => at = &at[..cut],
                    None => break None,
                }
            };
            let Some(target) = target else {
                continue;
            };
            let exact = target.len() == key.len();
            let stale = match targets.get_mut(target) {
                Some(Now::File(item)) if exact => {
                    let same = item.as_ref().is_some_and(|i| {
                        i.size == file.size
                            && i.modified_secs == file.modified_secs
                            && i.path.to_string_lossy() == file.path
                    });
                    if same {
                        *item = None;
                    }
                    !same
                }
                Some(Now::Dir {
                    moved_in, known, ..
                }) if !exact => {
                    *known = true;
                    *moved_in
                }
                _ => true,
            };
            if stale {
                dead.push(id);
            }
        }
        if !dead.is_empty() {
            Arc::make_mut(&mut part.dead).extend(dead);
        }
    }
}

fn lowercase_into(out: &mut String, path: &str) {
    out.clear();
    out.extend(path.chars().flat_map(char::to_lowercase));
}

/// The file as the index records it, if it is one to index.
fn indexable(path: PathBuf, entry: &Entry, ext_set: &HashSet<&str>) -> Option<IndexedContentFile> {
    if entry.is_cloud_placeholder() || entry.size == 0 || entry.size > MAX_CONTENT_FILE {
        return None;
    }
    let name = path.file_name()?.to_string_lossy().into_owned();
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    ext_set.contains(ext.as_str()).then(|| IndexedContentFile {
        path,
        name,
        size: entry.size,
        modified_secs: entry
            .modified
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)),
    })
}

/// A source file's text, `None` if unreadable or binary. UTF-8 and UTF-16 (by BOM); anything
/// else that isn't valid UTF-8 is read as Windows-1252, the usual encoding of AdvPL sources.
fn read_text(file: Box<dyn Read + '_>) -> Option<String> {
    let mut bytes = Vec::new();
    file.take(MAX_CONTENT_FILE).read_to_end(&mut bytes).ok()?;
    decode_text(bytes)
}

fn decode_text(mut bytes: Vec<u8>) -> Option<String> {
    let utf16 = match bytes.get(..2) {
        Some([0xFF, 0xFE]) => Some(u16::from_le_bytes as fn([u8; 2]) -> u16),
        Some([0xFE, 0xFF]) => Some(u16::from_be_bytes as fn([u8; 2]) -> u16),
        _ => None,
    };
    if let Some(unit) = utf16 {
        let units = bytes[2..].as_chunks::<2>().0.iter().map(|&p| unit(p));
        return Some(
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect(),
        );
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        bytes.drain(..3);
    }
    if bytes.contains(&0) {
        return None;
    }
    Some(
        String::from_utf8(bytes)
            .unwrap_or_else(|e| e.as_bytes().iter().map(|&b| windows_1252(b)).collect()),
    )
}

fn windows_1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}',
        '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}',
        '\u{2014}', '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}',
        '\u{178}',
    ];
    match byte {
        0x80..=0x9F => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

fn walk_matching_files(
    fs: &dyn Fs,
    roots: &[PathBuf],
    excluded: &[PathBuf],
    ext_set: &HashSet<&str>,
    skip_build_dirs: bool,
    cancel: &AtomicBool,
    found: &mut dyn FnMut(IndexedContentFile) -> Option<()>,
) -> Option<()> {
    let mut stack: Vec<PathBuf> = roots.to_vec();
    let mut visited = HashSet::new();

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if excluded.iter().any(|e| is_within(&dir, e)) {
            continue;
        }
        let key = dir.to_string_lossy().to_ascii_lowercase();
        if !visited.insert(key) {
            continue;
        }
        let Ok(iter) = fs.read_dir(&dir) else {
            continue;
        };
        for item in iter.flatten() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let child_path = dir.join(&*item.name);
            match item.kind {
                EntryKind::Dir => {
                    let name = item.name.to_ascii_lowercase();
                    if is_skipped_dir(&name) {
                        continue;
                    }
                    if skip_build_dirs && is_build_dir(&name, &mut std::iter::empty()) {
                        continue;
                    }
                    stack.push(child_path);
                }
                EntryKind::File => {
                    if item.is_cloud_placeholder() || item.size == 0 || item.size > MAX_CONTENT_FILE
                    {
                        continue;
                    }
                    let ext = item.extension().to_ascii_lowercase();
                    if !ext_set.contains(ext.as_str()) {
                        continue;
                    }
                    let modified_secs = item
                        .modified
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
                    found(IndexedContentFile {
                        path: child_path,
                        name: item.name.to_string(),
                        size: item.size,
                        modified_secs,
                    })?;
                }
                EntryKind::Link { .. } => {}
            }
        }
    }
    Some(())
}

enum Text {
    Unreadable,
    Binary,
    Trigrams(Vec<u32>),
}

fn extract_trigrams_parallel(
    fs: &dyn Fs,
    files: &[IndexedContentFile],
    background: bool,
    cancel: &AtomicBool,
) -> Option<Vec<Text>> {
    let results: Vec<Mutex<Text>> = files.iter().map(|_| Mutex::new(Text::Unreadable)).collect();
    let next_idx = AtomicUsize::new(0);
    let workers = INDEX_THREADS.min(files.len());
    let large = Mutex::new(());

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let _background = background.then(Background::enter);
                while !cancel.load(Ordering::Relaxed) {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(idx) else {
                        return;
                    };
                    let _one_at_a_time = (file.size > LARGE_FILE).then(|| large.lock());
                    let mut bytes = Vec::new();
                    let read = fs
                        .open_sequential(&file.path)
                        .and_then(|f| f.take(MAX_CONTENT_FILE).read_to_end(&mut bytes));
                    if read.is_ok() {
                        *results[idx].lock() = decode_text(bytes).map_or(Text::Binary, |text| {
                            Text::Trigrams(extract_unique_trigrams(&text))
                        });
                    }
                }
            });
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    Some(results.into_iter().map(Mutex::into_inner).collect())
}

fn pack_trigram(w: &[u8]) -> u32 {
    (u32::from(w[0]) << 16) | (u32::from(w[1]) << 8) | u32::from(w[2])
}

/// Sorted trigrams of the lowercased text.
fn extract_unique_trigrams(text: &str) -> Vec<u32> {
    /// Windows gathered between removals of the repeated ones.
    const STEP: usize = 256 * 1024;
    let lower = text.to_lowercase();
    let mut tris: Vec<u32> = Vec::new();
    let mut windows = lower.as_bytes().windows(3).map(pack_trigram).peekable();
    while windows.peek().is_some() {
        tris.extend(windows.by_ref().take(STEP));
        tris.sort_unstable();
        tris.dedup();
    }
    tris.shrink_to_fit();
    tris
}

/// Whether a `content:` text is long enough to search the index with: at least three letters,
/// or fewer in a script whose characters take several bytes each (a two-character CJK word).
pub fn needle_long_enough(needle: &str) -> bool {
    let needle = needle.trim();
    needle.len() >= 3 && (needle.chars().count() >= 3 || !needle.bytes().any(|b| b.is_ascii()))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

fn name_matches(name: &str, query: &Query) -> bool {
    if query.text.trim().is_empty() {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    query
        .text
        .split_whitespace()
        .all(|term| lower.contains(&term.to_ascii_lowercase()))
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn write_u32(w: &mut impl Write, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_i64(w: &mut impl Write, v: i64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_str(w: &mut impl Write, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    write_u32(w, u32::try_from(bytes.len()).unwrap_or(u32::MAX))?;
    w.write_all(bytes)
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_i64(r: &mut impl Read) -> io::Result<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(i64::from_le_bytes(b))
}

fn read_str(r: &mut impl Read) -> io::Result<String> {
    let len = read_u32(r)? as usize;
    if len > MAX_CACHED_STR {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::index_query::{Clock, Query};
    use tempfile::tempdir;

    #[test]
    fn indexes_configured_extensions_and_respects_exclusions() {
        let dir = tempdir().unwrap();
        let advpl = dir.path().join("advpl");
        let excluded = advpl.join("Ambipar");
        std::fs::create_dir_all(&excluded).unwrap();

        std::fs::write(
            advpl.join("MATA010.tlpp"),
            "User Function MATA010()\n  FwExecAuto({|x| MATA010(x)})\nReturn\n",
        )
        .unwrap();
        std::fs::write(
            advpl.join("ROTINA.prw"),
            "User Function ROTINA()\n  Local cFilAnt := '01'\nReturn\n",
        )
        .unwrap();
        std::fs::write(advpl.join("EXTRA.ahu"), "Custom AHU config: FwExecAuto\n").unwrap();
        // Should be ignored because .txt is not in extensions:
        std::fs::write(advpl.join("notes.txt"), "FwExecAuto in txt\n").unwrap();
        // Should be ignored because it's inside excluded subfolder:
        std::fs::write(excluded.join("SKIP.prx"), "FwExecAuto in excluded\n").unwrap();

        let opts = ContentIndexOptions {
            roots: vec![advpl],
            excluded: vec![excluded],
            extensions: vec!["tlpp".into(), "prw".into(), "prx".into(), "ahu".into()],
            skip_build_dirs: true,
        };

        let cancel = AtomicBool::new(false);
        let idx = ContentIndex::build(&RealFs, &opts, None, &cancel).unwrap();
        assert_eq!(idx.file_count(), 3);

        let q = Query::parse("content:fwexecauto", Clock::default());
        let hits = idx.search(&RealFs, &q, None, 100, &cancel);
        assert_eq!(hits.len(), 2);
        let names: Vec<&str> = hits.iter().map(|h| &*h.entry.name).collect();
        assert!(names.contains(&"MATA010.tlpp"));
        assert!(names.contains(&"EXTRA.ahu"));
        assert!(hits.iter().all(|h| h.snippet.contains("FwExecAuto")));
    }

    #[test]
    fn incremental_refresh_and_persistence_roundtrip() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        let f1 = root.join("A.tlpp");
        let f2 = root.join("B.prw");
        std::fs::write(&f1, "Function Alpha()\nReturn\n").unwrap();
        std::fs::write(&f2, "Function Beta()\nReturn\n").unwrap();

        let opts = ContentIndexOptions {
            roots: vec![root],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let idx1 = ContentIndex::build(&RealFs, &opts, None, &cancel).unwrap();
        assert_eq!(idx1.file_count(), 2);

        let cache = dir.path().join("content-index.bin");
        idx1.save(&cache).unwrap();
        let loaded = ContentIndex::load(&cache).unwrap();
        assert_eq!(loaded.file_count(), 2);

        // Modify B.prw and remove A.tlpp
        std::fs::remove_file(&f1).unwrap();
        std::fs::write(&f2, "Function GammaUpdated()\nReturn\n").unwrap();

        let idx2 = ContentIndex::build(&RealFs, &opts, Some(&loaded), &cancel).unwrap();
        assert_eq!(idx2.file_count(), 1);

        let q_old = Query::parse("content:Alpha", Clock::default());
        assert!(idx2.search(&RealFs, &q_old, None, 10, &cancel).is_empty());

        let q_new = Query::parse("content:GammaUpdated", Clock::default());
        let hits = idx2.search(&RealFs, &q_new, None, 10, &cancel);
        assert_eq!(hits.len(), 1);
        assert_eq!(&*hits[0].entry.name, "B.prw");
    }

    #[test]
    fn finds_accents_in_windows_1252_sources_after_a_skipped_binary_file() {
        let dir = tempdir().unwrap();
        // A binary file among the sources must not shift the ids of the others.
        std::fs::write(dir.path().join("A.prw"), b"\0\0binary").unwrap();
        // "// Gera\u{e7}\u{e3}o da NOTA" in Windows-1252.
        std::fs::write(dir.path().join("B.prw"), b"// Gera\xE7\xE3o da NOTA\r\n").unwrap();
        std::fs::write(dir.path().join("C.prw"), b"// outra coisa\r\n").unwrap();

        let opts = ContentIndexOptions {
            roots: vec![dir.path().to_path_buf()],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let idx = ContentIndex::build(&RealFs, &opts, None, &cancel).unwrap();
        assert_eq!(idx.file_count(), 2);

        for needle in [
            "content:gera\u{e7}\u{e3}o",
            "content:GERA\u{c7}\u{c3}O",
            "content:nota",
        ] {
            let q = Query::parse(needle, Clock::default());
            let hits = idx.search(&RealFs, &q, None, 10, &cancel);
            assert_eq!(hits.len(), 1, "{needle}");
            assert_eq!(&*hits[0].entry.name, "B.prw", "{needle}");
        }
    }

    #[test]
    fn short_needles_are_not_searched() {
        for (needle, long) in [("ab", false), ("abc", true), (" ab ", false), ("é", false)] {
            assert_eq!(needle_long_enough(needle), long, "{needle:?}");
        }
        assert!(needle_long_enough("\u{4e2d}\u{6587}"));
    }

    #[test]
    fn unchanged_files_reuse_the_segments_and_changes_add_one() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("A.prw"), "Function Alpha()").unwrap();
        std::fs::write(root.join("B.prw"), "Function Beta()").unwrap();
        std::fs::write(root.join("C.prw"), b"\0\0binary").unwrap();
        let opts = ContentIndexOptions {
            roots: vec![root.clone()],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let first = ContentIndex::build(&RealFs, &opts, None, &cancel).unwrap();

        let same = ContentIndex::build(&RealFs, &opts, Some(&first), &cancel).unwrap();
        assert!(first.same_as(&same), "nothing changed, nothing rebuilt");

        std::fs::write(root.join("B.prw"), "Function BetaChanged()").unwrap();
        let next = ContentIndex::build(&RealFs, &opts, Some(&first), &cancel).unwrap();
        assert_eq!(next.parts.len(), 2);
        assert!(Arc::ptr_eq(&next.parts[0].segment, &first.parts[0].segment));
        assert_eq!(next.file_count(), 2);
    }

    #[test]
    fn many_refreshes_are_merged_and_old_segment_files_removed() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        let cache = dir.path().join("content-index.bin");
        let opts = ContentIndexOptions {
            roots: vec![root.clone()],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let mut index: Option<ContentIndex> = None;
        for n in 0..MAX_SEGMENTS * 3 {
            std::fs::write(root.join(format!("F{n}.prw")), format!("needle number{n};")).unwrap();
            let next =
                ContentIndex::build_in(&RealFs, &opts, index.as_ref(), Some(&cache), &cancel)
                    .unwrap();
            next.save(&cache).unwrap();
            if let Some(prev) = index.replace(next) {
                prev.retire(index.as_ref().unwrap());
            }
        }
        let index = index.unwrap();
        assert!(index.parts.len() <= MAX_SEGMENTS);

        let files = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".seg-"))
            .count();
        assert_eq!(files, index.parts.len(), "no segment file left behind");

        let loaded = ContentIndex::load(&cache).unwrap();
        assert_eq!(loaded.file_count(), MAX_SEGMENTS * 3);
        let all = Query::parse("content:needle", Clock::default());
        assert_eq!(
            loaded.search(&RealFs, &all, None, 100, &cancel).len(),
            MAX_SEGMENTS * 3
        );
        assert_eq!(loaded.search(&RealFs, &all, None, 5, &cancel).len(), 5);
        let one = Query::parse("content:number17;", Clock::default());
        let hits = loaded.search(&RealFs, &one, None, 100, &cancel);
        assert_eq!(hits.len(), 1);
        assert_eq!(&*hits[0].entry.name, "F17.prw");
    }

    #[test]
    fn a_refused_file_is_never_a_hit() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("A.prw"), "secret text").unwrap();
        let opts = ContentIndexOptions {
            roots: vec![dir.path().to_path_buf()],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let idx = ContentIndex::build(&RealFs, &opts, None, &cancel).unwrap();
        let q = Query::parse("content:secret", Clock::default());
        assert!(idx.search_with(&|_| None, &q, None, 10, &cancel).is_empty());
    }

    /// Memory and time on a real folder:
    /// `ARKE_BENCH_ROOT=<folder;folder> cargo test --release -p arke-core --lib
    /// content_index_benchmark -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs ARKE_BENCH_ROOT"]
    #[expect(clippy::print_stdout, reason = "a benchmark reports its numbers")]
    fn content_index_benchmark() {
        use windows::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;
        // (private bytes now, peak private bytes), in MiB.
        fn memory() -> (usize, usize) {
            let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
            let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            // SAFETY: returns a pseudo handle that needs no closing.
            let me = unsafe { GetCurrentProcess() };
            let out = (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>();
            // SAFETY: the extended structure starts with the plain one and `size` is its size.
            unsafe { GetProcessMemoryInfo(me, out, size) }.unwrap();
            (
                counters.PrivateUsage >> 20,
                counters.PeakPagefileUsage >> 20,
            )
        }

        let roots = std::env::var("ARKE_BENCH_ROOT").unwrap();
        let opts = ContentIndexOptions {
            roots: roots.split(';').map(PathBuf::from).collect(),
            ..Default::default()
        };
        let dir = tempdir().unwrap();
        let cache = dir.path().join("content-index.bin");
        let cancel = AtomicBool::new(false);
        let report = |what: &str, since: std::time::Instant| {
            let (now, peak) = memory();
            println!(
                "{what}: {:.1?}, private {now} MiB, peak so far {peak} MiB",
                since.elapsed()
            );
        };

        let t = std::time::Instant::now();
        report("start", t);
        let built = ContentIndex::build_in(&RealFs, &opts, None, Some(&cache), &cancel).unwrap();
        built.save(&cache).unwrap();
        report("first build", t);
        let disk: u64 = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.metadata().map_or(0, |m| m.len()))
            .sum();
        println!(
            "{} files, {} segments, {} MiB on disk",
            built.file_count(),
            built.parts.len(),
            disk >> 20
        );
        drop(built);

        let t = std::time::Instant::now();
        let loaded = ContentIndex::load(&cache).unwrap();
        report("load", t);
        let t = std::time::Instant::now();
        let next = ContentIndex::build_in(&RealFs, &opts, Some(&loaded), Some(&cache), &cancel);
        assert!(next.is_some());
        report("refresh", t);
        // One changed file, as a save reports it (not really changed here: nothing is written).
        let one = loaded.parts[0]
            .live()
            .next()
            .map(|(_, f)| PathBuf::from(f.path));
        let changed = one.into_iter().map(|p| (p, false)).collect();
        let t = std::time::Instant::now();
        let next = loaded.update(&RealFs, &opts, &changed, Some(&cache), &cancel);
        assert!(next.is_some());
        report("update of one file", t);
        for needle in ["MsExecAuto", "RecLock", "zzz_not_there_zzz"] {
            let query = Query::parse(&format!("content:{needle}"), Clock::default());
            let t = std::time::Instant::now();
            let hits = loaded.search(&RealFs, &query, None, 1000, &cancel);
            report(&format!("search {needle} ({} hits)", hits.len()), t);
        }
    }

    #[test]
    fn only_changes_that_could_matter_ask_for_a_refresh() {
        let extensions = vec!["prw".to_string()];
        let excluded = vec![PathBuf::from(r"C:\src\old")];
        let could = |p: &str| could_be_indexed(Path::new(p), &extensions, &excluded);
        assert!(could(r"C:\src\A.PRW"));
        assert!(could(r"C:\src\folder"));
        assert!(
            could(r"C:\src\folder.v1"),
            "not a file now: maybe a folder renamed"
        );
        assert!(!could(r"C:\src\old\A.prw"));
    }

    #[test]
    fn an_update_reads_only_the_changed_paths() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(root.join("old.v1")).unwrap();
        std::fs::write(root.join("A.prw"), "needle alpha").unwrap();
        std::fs::write(root.join("B.prw"), "needle beta").unwrap();
        std::fs::write(root.join("old.v1").join("C.prw"), "needle gamma").unwrap();
        let opts = ContentIndexOptions {
            roots: vec![root.clone()],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let first = ContentIndex::build(&RealFs, &opts, None, &cancel).unwrap();
        let names = |index: &ContentIndex| {
            let q = Query::parse("content:needle", Clock::default());
            let mut names: Vec<String> = index
                .search(&RealFs, &q, None, 100, &cancel)
                .iter()
                .map(|h| h.entry.name.to_string())
                .collect();
            names.sort();
            names
        };
        let update = |index: &ContentIndex, paths: &[(&Path, bool)]| {
            let changed = paths.iter().map(|&(p, m)| (p.to_path_buf(), m)).collect();
            index
                .update(&RealFs, &opts, &changed, None, &cancel)
                .unwrap()
        };

        // Not reported, so not seen: nothing else is walked.
        std::fs::write(root.join("unseen.prw"), "needle unseen").unwrap();
        std::fs::remove_file(root.join("A.prw")).unwrap();
        std::fs::write(root.join("D.prw"), "needle delta").unwrap();
        let next = update(
            &first,
            &[
                (&root.join("A.prw"), false),
                (&root.join("D.prw"), false),
                (&root, false),
            ],
        );
        assert_eq!(names(&next), ["B.prw", "C.prw", "D.prw"]);

        // A renamed folder: the old name is gone, the new one walked.
        std::fs::rename(root.join("old.v1"), root.join("new.v2")).unwrap();
        let renamed = update(
            &next,
            &[(&root.join("old.v1"), false), (&root.join("new.v2"), true)],
        );
        assert_eq!(names(&renamed), ["B.prw", "C.prw", "D.prw"]);
        assert_eq!(renamed.file_count(), 3);

        let same = update(&renamed, &[(&root.join("B.prw"), false)]);
        assert!(renamed.same_as(&same), "an untouched file isn't read again");
    }

    #[test]
    fn a_saved_file_shows_up_without_a_walk() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("A.prw"), "first").unwrap();
        let opts = ContentIndexOptions {
            roots: vec![root.clone()],
            ..Default::default()
        };
        let service = ContentIndexService::new(Arc::new(RealFs), None, opts);
        service.rebuild();
        let q = Query::parse("content:appears-later", Clock::default());
        let cancel = AtomicBool::new(false);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while service.is_building() {
            assert!(std::time::Instant::now() < deadline, "not built");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Written over and over until the watcher, set up on its own thread, has seen it.
        while service
            .search(&q, None, 10, &cancel)
            .is_none_or(|hits| hits.is_empty())
        {
            assert!(std::time::Instant::now() < deadline, "change not applied");
            std::fs::write(root.join("B.prw"), "appears-later").unwrap();
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// A journal whose events the test sends itself.
    #[derive(Default)]
    struct TestJournal {
        follower: Mutex<Option<(i64, Arc<crate::journal::JournalCallback>)>>,
    }

    impl Journal for TestJournal {
        fn cursor(&self, _root: &Path) -> Option<crate::journal::Cursor> {
            Some(crate::journal::Cursor {
                journal: 1,
                usn: 10,
            })
        }

        fn follow(
            &self,
            _root: &Path,
            from: crate::journal::Cursor,
            on_event: crate::journal::JournalCallback,
        ) -> io::Result<Box<dyn Send>> {
            *self.follower.lock() = Some((from.usn, Arc::new(on_event)));
            Ok(Box::new(()))
        }
    }

    #[test]
    fn after_a_restart_only_the_journals_changes_are_read() {
        use crate::journal::{Change, Cursor, JournalEvent};
        let dir = tempdir().unwrap();
        let root = dir.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("A.prw"), "needle one").unwrap();
        let cache = dir.path().join("content-index.bin");
        let opts = ContentIndexOptions {
            roots: vec![root.clone()],
            ..Default::default()
        };
        let query = Query::parse("content:needle", Clock::default());
        let cancel = AtomicBool::new(false);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let wait = |ready: &dyn Fn() -> bool, what: &str| {
            while !ready() {
                assert!(std::time::Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let hits = |service: &ContentIndexService| {
            service
                .search(&query, None, 10, &cancel)
                .map_or(0, |h| h.len())
        };
        let start = |journal: &Arc<TestJournal>| {
            ContentIndexService::following(
                Arc::new(RealFs),
                Arc::clone(journal) as Arc<dyn Journal>,
                Some(cache.clone()),
                opts.clone(),
            )
        };

        let journal = Arc::new(TestJournal::default());
        let first = start(&journal);
        wait(
            &|| cache.with_extension("cursor").exists(),
            "position saved",
        );
        assert_eq!(hits(&first), 1);
        first.stop();
        drop(first);

        // Changed while stopped. A walk would find both files; the journal reports one.
        std::fs::write(root.join("B.prw"), "needle two").unwrap();
        std::fs::write(root.join("C.prw"), "needle three").unwrap();
        let journal = Arc::new(TestJournal::default());
        let second = start(&journal);
        wait(
            &|| journal.follower.lock().is_some() && !second.is_building(),
            "followed",
        );
        assert_eq!(hits(&second), 1, "loaded without walking");

        let (from, send) = journal.follower.lock().clone().unwrap();
        assert_eq!(from, 10, "from the saved position");
        send(JournalEvent::Changed {
            changes: vec![Change {
                path: root.join("B.prw"),
                moved_in: false,
            }],
            cursor: Cursor {
                journal: 1,
                usn: 20,
            },
        });
        wait(&|| hits(&second) == 2, "change applied");
    }

    #[test]
    fn parse_extensions_handles_dots_and_separators() {
        assert_eq!(
            parse_extensions_input(".TLPP, prw; .prx  ahu tlpp"),
            vec!["ahu", "prw", "prx", "tlpp"]
        );
    }
}
