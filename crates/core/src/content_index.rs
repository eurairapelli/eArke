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
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use parking_lot::{Mutex, RwLock};

use crate::content::{ContentMatcher, MAX_CONTENT_FILE};
use crate::entry::{Entry, EntryKind};
use crate::fs::Fs;
use crate::index::{is_build_dir, is_skipped_dir};
use crate::index_query::{Kind, Query};
use crate::path::is_within;

/// Default source-code extensions indexed for content search.
pub const DEFAULT_CONTENT_EXTENSIONS: &[&str] = &["tlpp", "prw", "prx", "ahu"];

/// Binary cache magic header and format version.
const MAGIC: &[u8; 4] = b"ARKC";
const FORMAT_VERSION: u32 = 2;
/// Worker threads used when reading and tokenizing files during an index build.
const INDEX_THREADS: usize = 4;
/// How often the service looks for new, changed and removed files.
const REFRESH_EVERY: Duration = Duration::from_mins(5);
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
    fn to_entry(&self) -> Entry {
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

/// In-memory inverted trigram index over selected folders and extensions.
#[derive(Clone, Debug)]
pub struct ContentIndex {
    entries: Vec<IndexedContentFile>,
    postings: HashMap<u32, Vec<u32>>,
    extensions: Vec<String>,
    skip_build_dirs: bool,
    last_built_secs: i64,
}

impl ContentIndex {
    /// Number of indexed files.
    pub fn file_count(&self) -> usize {
        self.entries.len()
    }

    /// Number of distinct trigrams.
    pub fn trigram_count(&self) -> usize {
        self.postings.len()
    }

    /// Unix timestamp of the last build.
    pub fn last_built_secs(&self) -> i64 {
        self.last_built_secs
    }

    /// Returns whether `path` falls under one of `roots` and not under `excluded`.
    pub fn path_covered(path: &Path, roots: &[PathBuf], excluded: &[PathBuf]) -> bool {
        if !roots.iter().any(|r| is_within(path, r)) {
            return false;
        }
        !excluded.iter().any(|e| is_within(path, e))
    }

    /// Builds a fresh index or incrementally refreshes `prev` using `fs`.
    ///
    /// Returns `None` if cancelled via `cancel`.
    pub fn build(
        fs: &dyn Fs,
        options: &ContentIndexOptions,
        prev: Option<&Self>,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let extensions = normalize_extensions(&options.extensions);
        if options.roots.is_empty() || extensions.is_empty() {
            return Some(Self {
                entries: Vec::new(),
                postings: HashMap::new(),
                extensions,
                skip_build_dirs: options.skip_build_dirs,
                last_built_secs: now_unix_secs(),
            });
        }

        let ext_set: HashSet<&str> = extensions.iter().map(String::as_str).collect();
        let discovered = walk_matching_files(
            fs,
            &options.roots,
            &options.excluded,
            &ext_set,
            options.skip_build_dirs,
            cancel,
        )?;

        // Check whether we can incrementally reuse unchanged files from `prev`.
        let reusable_prev = prev
            .filter(|p| p.extensions == extensions && p.skip_build_dirs == options.skip_build_dirs);

        let mut prev_lookup: HashMap<PathBuf, u32> = HashMap::new();
        if let Some(p) = reusable_prev {
            for (idx, entry) in p.entries.iter().enumerate() {
                if let Ok(id) = u32::try_from(idx) {
                    prev_lookup.insert(entry.path.clone(), id);
                }
            }
        }

        let mut kept_old_ids: HashSet<u32> = HashSet::new();
        let mut kept_entries: Vec<(u32, IndexedContentFile)> = Vec::new();
        let mut to_index: Vec<IndexedContentFile> = Vec::new();

        for item in discovered {
            if let Some(p) = reusable_prev
                && let Some(&old_id) = prev_lookup.get(&item.path)
                && let Some(old_entry) = p.entries.get(old_id as usize)
                && old_entry.size == item.size
                && old_entry.modified_secs == item.modified_secs
            {
                kept_old_ids.insert(old_id);
                kept_entries.push((old_id, item));
            } else {
                to_index.push(item);
            }
        }

        // Remap kept old IDs to contiguous 0..kept_entries.len().
        let mut old_to_new: HashMap<u32, u32> = HashMap::with_capacity(kept_entries.len());
        let mut entries: Vec<IndexedContentFile> =
            Vec::with_capacity(kept_entries.len() + to_index.len());
        for (old_id, entry) in kept_entries {
            let new_id = u32::try_from(entries.len()).unwrap_or(u32::MAX);
            old_to_new.insert(old_id, new_id);
            entries.push(entry);
        }

        let mut postings: HashMap<u32, Vec<u32>> = HashMap::new();
        if let Some(p) = reusable_prev
            && !old_to_new.is_empty()
        {
            for (&trigram, old_list) in &p.postings {
                let mut remapped = Vec::new();
                for &old_id in old_list {
                    if let Some(&new_id) = old_to_new.get(&old_id) {
                        remapped.push(new_id);
                    }
                }
                if !remapped.is_empty() {
                    remapped.sort_unstable();
                    postings.insert(trigram, remapped);
                }
            }
        }

        // Extract trigrams from new/modified files in parallel.
        let new_trigrams = extract_trigrams_parallel(fs, &to_index, cancel)?;
        for (file_meta, trigrams) in to_index.into_iter().zip(new_trigrams) {
            let Some(trigrams) = trigrams else {
                continue;
            };
            let file_id = u32::try_from(entries.len()).unwrap_or(u32::MAX);
            entries.push(file_meta);
            for trigram in trigrams {
                postings.entry(trigram).or_default().push(file_id);
            }
        }

        // Ensure all posting lists are sorted & deduplicated.
        for list in postings.values_mut() {
            list.sort_unstable();
            list.dedup();
        }

        Some(Self {
            entries,
            postings,
            extensions,
            skip_build_dirs: options.skip_build_dirs,
            last_built_secs: now_unix_secs(),
        })
    }

    /// Searches indexed files for `query`, optionally restricted to `scope_root`.
    ///
    /// Uses trigram intersection when `query.content` is at least 3 UTF-8 bytes, then verifies
    /// each candidate with [`ContentMatcher`] to produce exact line snippets.
    pub fn search(
        &self,
        fs: &dyn Fs,
        query: &Query,
        scope_root: Option<&Path>,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Vec<ContentSearchHit> {
        if query.kind == Some(Kind::Folder) {
            return Vec::new();
        }
        let Some(needle) = query.content.as_deref().filter(|s| !s.is_empty()) else {
            return Vec::new();
        };

        let candidate_ids: Vec<u32> = if let Some(q_trigrams) = query_trigrams(needle) {
            let mut lists: Vec<&[u32]> = Vec::with_capacity(q_trigrams.len());
            for tri in q_trigrams {
                let Some(list) = self.postings.get(&tri) else {
                    return Vec::new();
                };
                lists.push(list.as_slice());
            }
            intersect_sorted_lists(&mut lists)
        } else {
            // Query < 3 bytes: fall back to scanning all indexed file IDs.
            (0..u32::try_from(self.entries.len()).unwrap_or(u32::MAX)).collect()
        };

        let Some(matcher) = ContentMatcher::new(needle) else {
            return Vec::new();
        };
        let mut hits = Vec::new();

        for file_id in candidate_ids {
            if cancel.load(Ordering::Relaxed) || hits.len() >= limit {
                break;
            }
            let Some(meta) = self.entries.get(file_id as usize) else {
                continue;
            };
            if let Some(root) = scope_root
                && !is_within(&meta.path, root)
            {
                continue;
            }
            if !query.accepts(&meta.name, false, meta.size, meta.modified_secs) {
                continue;
            }
            if !name_matches(&meta.name, query) {
                continue;
            }
            let entry = meta.to_entry();

            let snippet = read_text(fs, &meta.path)
                .and_then(|text| matcher.find(&mut text.as_bytes(), cancel).ok().flatten());
            if let Some(snippet) = snippet {
                hits.push(ContentSearchHit {
                    path: meta.path.clone(),
                    entry,
                    snippet,
                });
            }
        }

        hits
    }

    /// Saves the index atomically to `path` using zlib compression.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("bin.tmp");
        let file = File::create(&tmp)?;
        let mut encoder = BufWriter::new(ZlibEncoder::new(file, Compression::fast()));

        encoder.write_all(MAGIC)?;
        write_u32(&mut encoder, FORMAT_VERSION)?;
        write_i64(&mut encoder, self.last_built_secs)?;
        encoder.write_all(&[u8::from(self.skip_build_dirs)])?;

        write_u32(
            &mut encoder,
            u32::try_from(self.extensions.len()).unwrap_or(0),
        )?;
        for ext in &self.extensions {
            write_str(&mut encoder, ext)?;
        }

        write_u32(&mut encoder, u32::try_from(self.entries.len()).unwrap_or(0))?;
        for e in &self.entries {
            write_str(&mut encoder, &e.path.to_string_lossy())?;
            write_u64(&mut encoder, e.size)?;
            write_i64(&mut encoder, e.modified_secs)?;
        }

        write_u32(
            &mut encoder,
            u32::try_from(self.postings.len()).unwrap_or(0),
        )?;
        for (&tri, list) in &self.postings {
            write_u32(&mut encoder, tri)?;
            write_u32(&mut encoder, u32::try_from(list.len()).unwrap_or(0))?;
            for &id in list {
                write_u32(&mut encoder, id)?;
            }
        }

        let file = encoder
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .finish()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Loads a previously saved index from `path`. Returns `None` on missing/corrupt files.
    pub fn load(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let mut decoder = BufReader::new(ZlibDecoder::new(file));

        let mut magic = [0u8; 4];
        decoder.read_exact(&mut magic).ok()?;
        if &magic != MAGIC {
            return None;
        }
        let version = read_u32(&mut decoder).ok()?;
        if version != FORMAT_VERSION {
            return None;
        }
        let last_built_secs = read_i64(&mut decoder).ok()?;
        let mut skip_buf = [0u8; 1];
        decoder.read_exact(&mut skip_buf).ok()?;
        let skip_build_dirs = skip_buf[0] != 0;

        let ext_count = read_u32(&mut decoder).ok()? as usize;
        let mut extensions = Vec::with_capacity(ext_count.min(4096));
        for _ in 0..ext_count {
            extensions.push(read_str(&mut decoder).ok()?);
        }

        let entry_count = read_u32(&mut decoder).ok()? as usize;
        let mut entries = Vec::with_capacity(entry_count.min(1_000_000));
        for _ in 0..entry_count {
            let p_str = read_str(&mut decoder).ok()?;
            let path = PathBuf::from(p_str);
            let name = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            let size = read_u64(&mut decoder).ok()?;
            let modified_secs = read_i64(&mut decoder).ok()?;
            entries.push(IndexedContentFile {
                path,
                name,
                size,
                modified_secs,
            });
        }

        let posting_count = read_u32(&mut decoder).ok()? as usize;
        let mut postings = HashMap::with_capacity(posting_count.min(2_000_000));
        for _ in 0..posting_count {
            let tri = read_u32(&mut decoder).ok()?;
            let len = read_u32(&mut decoder).ok()? as usize;
            let mut list = Vec::with_capacity(len.min(1_000_000));
            for _ in 0..len {
                list.push(read_u32(&mut decoder).ok()?);
            }
            postings.insert(tri, list);
        }

        Some(Self {
            entries,
            postings,
            extensions,
            skip_build_dirs,
            last_built_secs,
        })
    }
}

/// Thread-safe background service managing [`ContentIndex`] lifecycle and queries.
pub struct ContentIndexService {
    fs: Arc<dyn Fs>,
    cache_path: Option<PathBuf>,
    options: RwLock<ContentIndexOptions>,
    index: RwLock<Option<Arc<ContentIndex>>>,
    building: AtomicBool,
    cancel: Mutex<Option<Arc<AtomicBool>>>,
    /// Held while a build is saved and published, so an older one can't overwrite a newer.
    publish: Mutex<()>,
}

impl ContentIndexService {
    /// Creates a new service. The first [`Self::rebuild`] loads the cache at `cache_path`; after
    /// that the index is refreshed every few minutes for as long as the service lives. Without a
    /// path the index stays in memory.
    pub fn new(
        fs: Arc<dyn Fs>,
        cache_path: Option<PathBuf>,
        options: ContentIndexOptions,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            fs,
            cache_path,
            options: RwLock::new(options),
            index: RwLock::new(None),
            building: AtomicBool::new(false),
            cancel: Mutex::new(None),
            publish: Mutex::new(()),
        });
        spawn_refresh(Arc::downgrade(&service));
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
        if changed {
            self.rebuild();
        }
    }

    /// Triggers an asynchronous incremental rebuild of the content index.
    pub fn rebuild(self: &Arc<Self>) {
        let cancel = Arc::new(AtomicBool::new(false));
        // The build replaced here is cancelled and leaves the flag to this one.
        let previous = self.cancel.lock().replace(Arc::clone(&cancel));
        if let Some(previous) = previous {
            previous.store(true, Ordering::Relaxed);
        }
        self.building.store(true, Ordering::Relaxed);
        let svc = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("arke-content-index".to_string())
            .spawn(move || svc.run_build(&cancel));
        if spawned.is_err() {
            self.building.store(false, Ordering::Relaxed);
        }
    }

    fn run_build(&self, cancel: &Arc<AtomicBool>) {
        if self.index.read().is_none()
            && let Some(cached) = self.cache_path.as_deref().and_then(ContentIndex::load)
        {
            *self.index.write() = Some(Arc::new(cached));
        }
        let options = self.options.read().clone();
        let prev = self.index.read().clone();
        let built = ContentIndex::build(&*self.fs, &options, prev.as_deref(), cancel);
        let publish = self.publish.lock();
        if let Some(built) = built
            && !cancel.load(Ordering::Relaxed)
        {
            let unchanged = prev
                .is_some_and(|p| p.extensions == built.extensions && p.entries == built.entries);
            // A failed save only costs a full read at the next start.
            if !unchanged && let Some(path) = &self.cache_path {
                let _ = built.save(path);
            }
            *self.index.write() = Some(Arc::new(built));
        }
        drop(publish);
        // A superseded build leaves the flag to the newer one.
        let current = self.cancel.lock();
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, cancel)) {
            self.building.store(false, Ordering::Relaxed);
        }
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

    /// Returns whether `path` is covered by the configured roots & exclusions.
    pub fn covers_path(&self, path: &Path) -> bool {
        let opts = self.options.read();
        ContentIndex::path_covered(path, &opts.roots, &opts.excluded)
    }
}

fn spawn_refresh(service: Weak<ContentIndexService>) {
    // Without this thread the index still follows settings changes and "rebuild now".
    let _ = std::thread::Builder::new()
        .name("arke-content-refresh".to_string())
        .spawn(move || {
            loop {
                std::thread::sleep(REFRESH_EVERY);
                let Some(service) = service.upgrade() else {
                    return;
                };
                if !service.is_building() {
                    service.rebuild();
                }
            }
        });
}

/// A source file's text, `None` if unreadable or binary. UTF-8 and UTF-16 (by BOM); anything
/// else that isn't valid UTF-8 is read as Windows-1252, the usual encoding of AdvPL sources.
fn read_text(fs: &dyn Fs, path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    fs.open_sequential(path)
        .ok()?
        .take(MAX_CONTENT_FILE)
        .read_to_end(&mut bytes)
        .ok()?;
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
) -> Option<Vec<IndexedContentFile>> {
    let mut out = Vec::new();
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
                    out.push(IndexedContentFile {
                        path: child_path,
                        name: item.name.to_string(),
                        size: item.size,
                        modified_secs,
                    });
                }
                EntryKind::Link { .. } => {}
            }
        }
    }
    Some(out)
}

fn extract_trigrams_parallel(
    fs: &dyn Fs,
    files: &[IndexedContentFile],
    cancel: &AtomicBool,
) -> Option<Vec<Option<Vec<u32>>>> {
    if files.is_empty() {
        return Some(Vec::new());
    }
    let results: Vec<Mutex<Option<Vec<u32>>>> =
        (0..files.len()).map(|_| Mutex::new(None)).collect();
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let workers = INDEX_THREADS.min(files.len());

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while !cancel.load(Ordering::Relaxed) {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = files.get(idx) else {
                        return;
                    };
                    if let Some(text) = read_text(fs, &file.path) {
                        *results[idx].lock() = Some(extract_unique_trigrams(&text));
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
    let lower = text.to_lowercase();
    let mut tris: Vec<u32> = lower.as_bytes().windows(3).map(pack_trigram).collect();
    tris.sort_unstable();
    tris.dedup();
    tris.shrink_to_fit();
    tris
}

/// `None` for a needle too short to have a trigram.
fn query_trigrams(needle: &str) -> Option<Vec<u32>> {
    let tris = extract_unique_trigrams(needle.trim());
    (!tris.is_empty()).then_some(tris)
}

fn intersect_sorted_lists(lists: &mut [&[u32]]) -> Vec<u32> {
    if lists.is_empty() {
        return Vec::new();
    }
    // Start with the shortest posting list for maximum pruning.
    lists.sort_unstable_by_key(|l| l.len());
    let mut current: Vec<u32> = lists[0].to_vec();
    for &other in &lists[1..] {
        if current.is_empty() {
            break;
        }
        current.retain(|id| other.binary_search(id).is_ok());
    }
    current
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

fn write_u64(w: &mut impl Write, v: u64) -> io::Result<()> {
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

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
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
    fn parse_extensions_handles_dots_and_separators() {
        assert_eq!(
            parse_extensions_input(".TLPP, prw; .prx  ahu tlpp"),
            vec!["ahu", "prw", "prx", "tlpp"]
        );
    }
}
