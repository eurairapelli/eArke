//! File tags: names saved for a path in `%APPDATA%\Arke\tags.json`. The tag editor, the
//! `tag:` filter and the Details column read this store; it writes changes in the background,
//! atomically.
//!
//! The path is the key: Arke's own renames and moves update it (`move_path`), which covers what
//! the app does to files. The file's volume serial and index are kept beside the path so an
//! export can tell two files with the same name apart on the PC that made it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{App, AppContext, Entity, Global};
use serde::{Deserialize, Serialize};

/// Most tags one file may have.
pub(crate) const MAX_PER_FILE: usize = 32;
/// Longest tag, in characters.
pub(crate) const MAX_CHARS: usize = 64;
/// Most tagged paths kept; past this, adding tags to an untagged file is refused (never
/// truncating what is there).
pub(crate) const MAX_ENTRIES: usize = 100_000;
/// How long an entry whose file is gone is kept, so a file moved by another program gets its
/// tags back when it is tagged again by path.
const TOMBSTONE: Duration = Duration::from_hours(30 * 24);
/// The format written to `tags.json`.
const VERSION: u32 = 1;
/// How long startup waits for the file, so the first menu already has it.
const STARTUP_WAIT: Duration = Duration::from_millis(30);

/// The file on disk, as Windows identifies it: volume serial and index. Survives a rename or a
/// move on the same volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileId {
    pub(crate) volume: u32,
    pub(crate) file: u64,
}

impl From<(u32, u64)> for FileId {
    fn from((volume, file): (u32, u64)) -> Self {
        Self { volume, file }
    }
}

/// One tagged path.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TagEntry {
    /// The full path, as last known.
    pub(crate) path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<FileId>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    /// When it last changed, in Unix seconds.
    #[serde(default)]
    pub(crate) tagged: u64,
}

#[derive(Deserialize)]
struct TagFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    tags: Vec<TagEntry>,
}

#[derive(Serialize)]
struct TagFileOut<'a> {
    version: u32,
    tags: Vec<&'a TagEntry>,
}

/// Tags for the whole app, by path. A missing or damaged file is an empty store (the damaged one
/// is moved aside).
pub(crate) struct TagStore {
    /// By `arke_core::path::key`.
    entries: HashMap<String, TagEntry>,
    /// Bumped on every change, so a filter result made before it is recomputed.
    revision: u64,
    path: Option<PathBuf>,
    writer: Option<flume::Sender<Vec<TagEntry>>>,
}

pub(crate) struct GlobalTags(Entity<TagStore>);

impl Global for GlobalTags {}

impl TagStore {
    /// Reads `path` in the background. `path` is `None` for memory only (tests, benchmarks).
    pub(crate) fn init(path: Option<PathBuf>, cx: &mut App) -> Entity<Self> {
        let (writer, path) = match path {
            Some(path) => {
                let (tx, rx) = flume::unbounded::<Vec<TagEntry>>();
                let thread_path = path.clone();
                let spawned = std::thread::Builder::new()
                    .name("tags-save".into())
                    .spawn(move || save_loop(thread_path, rx));
                (spawned.ok().map(|_| tx), Some(path))
            }
            None => (None, None),
        };
        let store = cx.new(|_| Self {
            entries: HashMap::new(),
            revision: 0,
            path,
            writer,
        });
        cx.set_global(GlobalTags(store.clone()));
        let Some(path) = store.read(cx).path.clone() else {
            return store;
        };
        let (tx, rx) = flume::bounded::<Vec<TagEntry>>(1);
        let spawned = std::thread::Builder::new()
            .name("tags-load".into())
            .spawn(move || {
                let entries = load(&path);
                let _ = tx.send(entries);
            });
        if spawned.is_err() {
            return store;
        }
        if let Ok(entries) = rx.recv_timeout(STARTUP_WAIT) {
            store.update(cx, |store, cx| {
                store.set_entries(entries);
                cx.notify();
            });
            return store;
        }
        let weak = store.downgrade();
        cx.spawn(async move |cx| {
            let entries = rx.recv_async().await.unwrap_or_default();
            let _ = weak.update(cx, |store, cx| {
                store.set_entries(entries);
                cx.notify();
            });
        })
        .detach();
        store
    }

    /// The app-wide store; an empty in-memory one is made if nothing set it up (tests).
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        match cx.try_global::<GlobalTags>() {
            Some(g) => g.0.clone(),
            None => Self::init(None, cx),
        }
    }

    /// The store for drawing, when one is set up (tests without one draw no tags).
    pub(crate) fn get(cx: &App) -> Option<&Self> {
        cx.try_global::<GlobalTags>().map(|g| g.0.read(cx))
    }

    fn set_entries(&mut self, entries: Vec<TagEntry>) {
        self.entries.clear();
        for entry in entries {
            if entry.tags.is_empty() {
                continue;
            }
            self.entries
                .insert(arke_core::path::key(&entry.path), entry);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    /// Changes whenever the tags do; a filter result made for an older revision is stale.
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    /// The tags of `path`, in the order they were added.
    pub(crate) fn tags_for(&self, path: &Path) -> Vec<String> {
        self.entries
            .get(&arke_core::path::key(path))
            .map_or_else(Vec::new, |entry| entry.tags.clone())
    }

    /// The tags of `path` joined for a cell: `tax, client: Acme`. Empty when it has none.
    pub(crate) fn tags_text(&self, path: &Path) -> String {
        self.tags_for(path).join(", ")
    }

    /// For each of `paths`, how many of them have each tag (for a mixed check box).
    pub(crate) fn tag_states(&self, paths: &[PathBuf]) -> Vec<(String, usize)> {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for path in paths {
            let tags = self.tags_for(path);
            for tag in tags {
                match counts
                    .iter_mut()
                    .find(|(known, _)| known.eq_ignore_ascii_case(&tag))
                {
                    Some((_, count)) => *count += 1,
                    None => counts.push((tag, 1)),
                }
            }
        }
        counts.sort_by_key(|(tag, _)| tag.to_lowercase());
        counts
    }

    /// Every tag used by anything, for suggestions.
    pub(crate) fn all_tags(&self) -> Vec<String> {
        let mut all: Vec<String> = Vec::new();
        for entry in self.entries.values() {
            for tag in &entry.tags {
                if !all.iter().any(|known| known.eq_ignore_ascii_case(tag)) {
                    all.push(tag.clone());
                }
            }
        }
        all.sort_by_key(|tag| tag.to_lowercase());
        all
    }

    /// Whether `path` has every tag in `tags` (all of them, ignoring case).
    #[cfg(test)]
    pub(crate) fn has_all(&self, path: &Path, tags: &[String]) -> bool {
        self.entries
            .get(&arke_core::path::key(path))
            .is_some_and(|entry| has_tags(entry, tags))
    }

    /// Path keys of every tagged path that has all of `tags`, for filtering a listing without a
    /// lookup per entry.
    pub(crate) fn matching_paths(&self, tags: &[String]) -> std::collections::HashSet<String> {
        self.entries
            .iter()
            .filter(|(_, entry)| has_tags(entry, tags))
            .map(|(key, _)| key.clone())
            .collect()
    }

    /// Adds `add` to and removes `remove` from each of `paths`, then saves. Returns `false` when
    /// an untagged path was left out because the store is full.
    pub(crate) fn change(&mut self, paths: &[PathBuf], add: &[String], remove: &[String]) -> bool {
        let now = unix_seconds();
        let mut all = true;
        for path in paths {
            let key = arke_core::path::key(path);
            let known = self.entries.get(&key);
            if known.is_none() && add.is_empty() {
                continue;
            }
            if known.is_none() && self.entries.len() >= MAX_ENTRIES {
                log::warn!("tags: {MAX_ENTRIES} tagged paths is the limit");
                all = false;
                continue;
            }
            let mut tags = known.map_or_else(Vec::new, |entry| entry.tags.clone());
            tags.retain(|tag| !remove.iter().any(|gone| tag.eq_ignore_ascii_case(gone)));
            for tag in add {
                if tags.len() >= MAX_PER_FILE {
                    break;
                }
                if !tags.iter().any(|known| known.eq_ignore_ascii_case(tag)) {
                    tags.push(tag.clone());
                }
            }
            if tags.is_empty() {
                self.entries.remove(&key);
            } else {
                self.entries.insert(
                    key,
                    TagEntry {
                        path: path.clone(),
                        // A new entry's identity is read by the save thread, not here: tagging
                        // a thousand files must not open a thousand files on the UI thread.
                        id: known.and_then(|entry| entry.id),
                        tags,
                        tagged: now,
                    },
                );
            }
        }
        self.revision = self.revision.wrapping_add(1);
        self.save();
        all
    }

    /// A path changed without its tags (Arke's own rename or move): the entry moves with it.
    pub(crate) fn move_path(&mut self, old: &Path, new: &Path) {
        let old_key = arke_core::path::key(old);
        let Some(mut entry) = self.entries.remove(&old_key) else {
            return;
        };
        entry.path = new.to_path_buf();
        entry.tagged = unix_seconds();
        self.entries.insert(arke_core::path::key(new), entry);
        self.revision = self.revision.wrapping_add(1);
        self.save();
    }

    fn save(&self) {
        let Some(writer) = &self.writer else {
            return;
        };
        let entries: Vec<TagEntry> = self.entries.values().cloned().collect();
        // A full queue means a newer snapshot is already waiting; dropping this one is right.
        let _ = writer.try_send(entries);
    }
}

/// `%APPDATA%\Arke\tags.json`, next to the settings.
pub(crate) fn default_path() -> Option<PathBuf> {
    crate::paths::roaming_file("tags.json")
}

/// Reads and cleans the file. A file that isn't valid JSON is moved aside, never overwritten.
fn load(path: &Path) -> Vec<TagEntry> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            log::warn!("could not read {}: {err}", path.display());
            return Vec::new();
        }
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let file: TagFile = match serde_json::from_slice(bytes) {
        Ok(file) => file,
        Err(err) => {
            log::warn!("{} is not a tags file: {err}", path.display());
            let aside = path.with_extension(format!("bad-{}.json", unix_seconds()));
            let _ = std::fs::rename(path, aside);
            return Vec::new();
        }
    };
    if file.version > VERSION {
        log::warn!(
            "{} is a newer tags file (version {})",
            path.display(),
            file.version
        );
    }
    let mut entries: Vec<TagEntry> = file.tags.into_iter().filter_map(clean_entry).collect();
    // A tombstone whose file is gone goes after a month. Only old entries are checked, so a
    // startup doesn't stat every tagged file.
    let now = unix_seconds();
    entries.retain_mut(|entry| {
        if now.saturating_sub(entry.tagged) < TOMBSTONE.as_secs() || entry.path.exists() {
            if now.saturating_sub(entry.tagged) >= TOMBSTONE.as_secs() {
                entry.tagged = now;
            }
            return true;
        }
        false
    });
    entries.truncate(MAX_ENTRIES);
    entries
}

fn clean_entry(mut entry: TagEntry) -> Option<TagEntry> {
    entry.tags = entry
        .tags
        .into_iter()
        .filter_map(|tag| clean_tag(&tag))
        .take(MAX_PER_FILE)
        .collect();
    (!entry.tags.is_empty() && !entry.path.as_os_str().is_empty()).then_some(entry)
}

fn save_loop(path: PathBuf, rx: flume::Receiver<Vec<TagEntry>>) {
    while let Ok(mut entries) = rx.recv() {
        // The file's identity is written once, here: reading it on the UI thread while tagging
        // many files would open every one of them there.
        for entry in &mut entries {
            if entry.id.is_none() && !arke_core::remote::is_remote(&entry.path) {
                entry.id = crate::platform::sys::file_identity(&entry.path).map(FileId::from);
            }
        }
        let file = TagFileOut {
            version: VERSION,
            tags: entries.iter().collect(),
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&file) else {
            continue;
        };
        if let Some(parent) = path.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            log::warn!("could not make {}: {err}", parent.display());
            continue;
        }
        let tmp = path.with_extension("json.tmp");
        if let Err(err) = std::fs::write(&tmp, &bytes) {
            log::warn!("could not write {}: {err}", tmp.display());
            continue;
        }
        if let Err(err) = std::fs::rename(&tmp, &path) {
            log::warn!("could not replace {}: {err}", path.display());
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// A tag as it is stored: trimmed, spaces collapsed, legal, at most [`MAX_CHARS`].
pub(crate) fn clean_tag(tag: &str) -> Option<String> {
    let tag = tag.trim();
    if tag.chars().count() > MAX_CHARS || tag.chars().any(char::is_control) || tag.contains('\\') {
        return None;
    }
    let tag = tag.split_whitespace().collect::<Vec<_>>().join(" ");
    (!tag.is_empty()).then_some(tag)
}

/// The query without its `tag:` terms, and those tags. A tag with spaces is quoted:
/// `tag:"tax 2025"`.
pub(crate) fn split_tags(query: &str) -> (String, Vec<String>) {
    let mut core = Vec::new();
    let mut tags = Vec::new();
    let mut token_start = None;
    let mut quoted = false;
    for (at, ch) in query.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        }
        if ch.is_whitespace() && !quoted {
            if let Some(start) = token_start.take() {
                push_tag_token(&query[start..at], &mut core, &mut tags);
            }
        } else if token_start.is_none() {
            token_start = Some(at);
        }
    }
    if let Some(start) = token_start {
        push_tag_token(&query[start..], &mut core, &mut tags);
    }
    (core.join(" "), tags)
}

fn push_tag_token<'a>(token: &'a str, core: &mut Vec<&'a str>, tags: &mut Vec<String>) {
    let Some(value) = token
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("tag:"))
        .then(|| &token[4..])
    else {
        core.push(token);
        return;
    };
    let value = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value);
    if let Some(tag) = clean_tag(value) {
        tags.push(tag);
    }
}

fn has_tags(entry: &TagEntry, tags: &[String]) -> bool {
    tags.iter().all(|wanted| {
        entry
            .tags
            .iter()
            .any(|known| known.eq_ignore_ascii_case(wanted))
    })
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_cleaned_and_limited() {
        assert_eq!(clean_tag("  tax   2025 "), Some("tax 2025".into()));
        assert_eq!(clean_tag(""), None);
        assert_eq!(clean_tag("a\\b"), None);
        assert_eq!(clean_tag(&"x".repeat(MAX_CHARS + 1)), None);
    }

    #[test]
    fn the_query_keeps_its_other_terms() {
        let (core, tags) = split_tags("report tag:tax tag:\"tax 2025\" ext:pdf");
        assert_eq!(core, "report ext:pdf");
        assert_eq!(tags, ["tax", "tax 2025"]);
        let (core, tags) = split_tags("tagged:no tag: x");
        assert_eq!(core, "tagged:no x");
        assert!(tags.is_empty());
    }

    #[test]
    fn changing_tags_adds_removes_and_clears() {
        let mut store = TagStore {
            entries: HashMap::new(),
            revision: 0,
            path: None,
            writer: None,
        };
        let path = PathBuf::from(r"C:\a\one.txt");
        store.change(
            std::slice::from_ref(&path),
            &["tax".into(), "keep".into()],
            &[],
        );
        assert_eq!(store.tags_for(&path), ["tax", "keep"]);
        store.change(
            std::slice::from_ref(&path),
            &["tax".into()],
            &["keep".into()],
        );
        assert_eq!(store.tags_for(&path), ["tax"]);
        store.change(std::slice::from_ref(&path), &[], &["tax".into()]);
        assert!(store.tags_for(&path).is_empty());
        assert!(store.entries.is_empty());
    }

    #[test]
    fn renaming_moves_the_tags_to_the_new_path() {
        let mut store = TagStore {
            entries: HashMap::new(),
            revision: 0,
            path: None,
            writer: None,
        };
        let old = PathBuf::from(r"C:\a\one.txt");
        let new = PathBuf::from(r"C:\b\two.txt");
        store.change(std::slice::from_ref(&old), &["tax".into()], &[]);
        store.move_path(&old, &new);
        assert!(store.tags_for(&old).is_empty());
        assert_eq!(store.tags_for(&new), ["tax"]);
    }

    #[test]
    fn states_count_how_many_have_a_tag() {
        let mut store = TagStore {
            entries: HashMap::new(),
            revision: 0,
            path: None,
            writer: None,
        };
        let a = PathBuf::from(r"C:\a\one.txt");
        let b = PathBuf::from(r"C:\a\two.txt");
        store.change(
            std::slice::from_ref(&a),
            &["tax".into(), "keep".into()],
            &[],
        );
        store.change(std::slice::from_ref(&b), &["tax".into()], &[]);
        assert_eq!(
            store.tag_states(&[a, b]),
            [("keep".into(), 1), ("tax".into(), 2)]
        );
        assert!(store.has_all(Path::new(r"C:\a\one.txt"), &["tax".into()]));
        assert!(!store.has_all(Path::new(r"C:\a\one.txt"), &["nope".into()]));
    }

    #[test]
    fn a_damaged_file_is_moved_aside() {
        let dir = std::env::temp_dir().join(format!("arke-tags-{}", unix_seconds()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tags.json");
        std::fs::write(&path, b"{ broken").unwrap();
        assert!(load(&path).is_empty());
        assert!(!path.exists(), "the damaged file is moved aside");
        let moved: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(moved.len(), 1);
        assert!(moved[0].to_string_lossy().starts_with("tags.bad-"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tags_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("arke-tags-rt-{}", unix_seconds()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tags.json");
        let entry = TagEntry {
            path: PathBuf::from(r"C:\a\one.txt"),
            id: Some(FileId {
                volume: 7,
                file: 42,
            }),
            tags: vec!["tax 2025".into()],
            tagged: unix_seconds(),
        };
        let file = TagFileOut {
            version: VERSION,
            tags: vec![&entry],
        };
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        let entries = load(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].id,
            Some(FileId {
                volume: 7,
                file: 42
            })
        );
        assert_eq!(entries[0].tags, ["tax 2025"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
