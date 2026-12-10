//! Keeps a [`ContentIndexService`] up to date from what changed, instead of walking its folders.
//!
//! With a journal (the search service reads the NTFS USN journal) the position is saved beside
//! the index, so a restart applies only what happened meanwhile. Without one the folders are
//! watched while Arke runs, after the one walk made at startup.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::{ContentIndexOptions, ContentIndexService, could_be_indexed, normalize_extensions};
use crate::fs::{Fs, WatchCallback, WatchEvent};
use crate::journal::{Cursor, Journal, JournalCallback, JournalEvent};
use crate::path::is_within;

/// How often what arrived is looked at.
const TICK: Duration = Duration::from_secs(1);
/// Least time between two updates, for folders that change all the time.
const APART: Duration = Duration::from_secs(3);
/// A walk without any change seen, in case a watcher lost a notification.
const WALK_ANYWAY: Duration = Duration::from_hours(6);
/// A walk this often when the folders can't be watched at all.
const WALK_UNWATCHED: Duration = Duration::from_mins(10);
/// How often a journal position that moved without any relevant change is saved.
const SAVE_POSITION: Duration = Duration::from_mins(1);
/// With more changed paths than this, walking is cheaper.
const MAX_CHANGES: usize = 20_000;

const CURSOR_MAGIC: &[u8; 4] = b"ARKJ";

/// A journal position for each drive.
type Cursors = HashMap<PathBuf, Cursor>;

/// What arrived since the last update.
#[derive(Default)]
struct Inbox {
    /// Changed paths; `true` for a folder moved in.
    paths: HashMap<PathBuf, bool>,
    /// Something was lost: walk everything.
    walk: bool,
    /// Positions after everything in `paths`.
    cursors: Cursors,
    moved: bool,
}

impl Inbox {
    fn add(&mut self, path: PathBuf, moved_in: bool) {
        if self.paths.len() >= MAX_CHANGES {
            self.walk = true;
        } else {
            *self.paths.entry(path).or_default() |= moved_in;
        }
    }
}

/// Where changes come from, for one set of options.
struct Source {
    options: ContentIndexOptions,
    inbox: Arc<Mutex<Inbox>>,
    guards: Vec<Box<dyn Send>>,
    journaled: bool,
}

pub(super) fn spawn(service: Weak<ContentIndexService>) {
    // Without this thread the index still follows settings changes and "rebuild now".
    let spawned = std::thread::Builder::new()
        .name("arke-content-follow".to_string())
        .spawn(move || run(&service));
    if let Err(err) = spawned {
        log::warn!("content index: changes won't be followed: {err}");
    }
}

fn run(service: &Weak<ContentIndexService>) {
    let mut source: Option<Source> = None;
    let mut walked = Instant::now();
    let mut updated = Instant::now();
    let mut saved = Instant::now();
    while let Some(service) = service.upgrade() {
        let options = service.options.read().clone();
        if source.as_ref().is_none_or(|s| s.options != options) {
            let first = source.is_none();
            // The old watches end before the new ones begin.
            drop(source.take());
            source = Some(start(&service, options, first));
        }
        let Some(source) = &source else {
            return;
        };

        let limit = if source.guards.is_empty() {
            WALK_UNWATCHED
        } else {
            WALK_ANYWAY
        };
        let overdue = !source.journaled && walked.elapsed() >= limit;
        if !service.is_building() {
            let mut inbox = source.inbox.lock();
            if inbox.walk || overdue {
                inbox.walk = false;
                inbox.paths.clear();
                let cursors = inbox.cursors.clone();
                drop(inbox);
                walked = Instant::now();
                if service.walk_now() && source.journaled {
                    save_cursors(&service, &source.options, &cursors);
                }
            } else if !inbox.paths.is_empty() && updated.elapsed() >= APART {
                let paths = std::mem::take(&mut inbox.paths);
                let cursors = inbox.cursors.clone();
                inbox.moved = false;
                drop(inbox);
                updated = Instant::now();
                if !service.update_now(&paths) {
                    source.inbox.lock().walk = true;
                } else if source.journaled {
                    save_cursors(&service, &source.options, &cursors);
                }
            } else if source.journaled && inbox.moved && saved.elapsed() >= SAVE_POSITION {
                inbox.moved = false;
                let cursors = inbox.cursors.clone();
                drop(inbox);
                saved = Instant::now();
                save_cursors(&service, &source.options, &cursors);
            }
        }
        drop(service);
        std::thread::sleep(TICK);
    }
}

/// Follows the options' folders. `first` is the service's start.
fn start(service: &ContentIndexService, options: ContentIndexOptions, first: bool) -> Source {
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let Some(journal) = &service.journal else {
        let guards = watch_roots(&*service.fs, &options, &inbox);
        // At startup the owner asks for the walk itself.
        return Source {
            options,
            inbox,
            guards,
            journaled: false,
        };
    };

    // Positions saved with this index: nothing to walk.
    let saved = (first && service.load_cached())
        .then(|| load_cursors(service, &options))
        .flatten();
    let resumed = saved.is_some();
    let cursors = saved.or_else(|| current_cursors(&**journal, &options));
    let guards = cursors
        .as_ref()
        .and_then(|c| follow_drives(&**journal, &options, c, &inbox));

    let source = if let Some(guards) = guards {
        let mut waiting = inbox.lock();
        waiting.cursors = cursors.unwrap_or_default();
        waiting.walk = !resumed;
        drop(waiting);
        Source {
            options,
            inbox,
            guards,
            journaled: true,
        }
    } else {
        // Not NTFS, or no rights to the journal: watch the folders instead.
        let guards = watch_roots(&*service.fs, &options, &inbox);
        inbox.lock().walk = true;
        Source {
            options,
            inbox,
            guards,
            journaled: false,
        }
    };
    service.building.store(false, Ordering::Relaxed);
    source
}

fn drive_of(root: &Path) -> Option<PathBuf> {
    root.ancestors().last().map(Path::to_path_buf)
}

fn current_cursors(journal: &dyn Journal, options: &ContentIndexOptions) -> Option<Cursors> {
    let mut cursors = Cursors::new();
    for drive in options.roots.iter().filter_map(|r| drive_of(r)) {
        if let Entry::Vacant(slot) = cursors.entry(drive) {
            let cursor = journal.cursor(slot.key())?;
            slot.insert(cursor);
        }
    }
    Some(cursors)
}

fn follow_drives(
    journal: &dyn Journal,
    options: &ContentIndexOptions,
    cursors: &Cursors,
    inbox: &Arc<Mutex<Inbox>>,
) -> Option<Vec<Box<dyn Send>>> {
    let mut guards = Vec::new();
    for (drive, &from) in cursors {
        let inbox = Arc::clone(inbox);
        let filter = Filter::new(options);
        let key = drive.clone();
        let on_event: JournalCallback = Box::new(move |event| match event {
            JournalEvent::Changed { changes, cursor } => {
                let relevant: Vec<_> = changes
                    .into_iter()
                    .filter(|c| filter.wants(&c.path))
                    .collect();
                let mut inbox = inbox.lock();
                for change in relevant {
                    inbox.add(change.path, change.moved_in);
                }
                inbox.cursors.insert(key.clone(), cursor);
                inbox.moved = true;
            }
            JournalEvent::CaughtUp => {}
            JournalEvent::Lost | JournalEvent::Disconnected => inbox.lock().walk = true,
        });
        let guard = journal
            .follow(drive, from, on_event)
            .inspect_err(|err| log::info!("content index: {}: {err}", drive.display()))
            .ok()?;
        guards.push(guard);
    }
    Some(guards)
}

/// Which changed paths can matter to the index.
struct Filter {
    roots: Vec<PathBuf>,
    excluded: Vec<PathBuf>,
    extensions: Vec<String>,
}

impl Filter {
    fn new(options: &ContentIndexOptions) -> Self {
        Self {
            roots: options.roots.clone(),
            excluded: options.excluded.clone(),
            extensions: normalize_extensions(&options.extensions),
        }
    }

    fn wants(&self, path: &Path) -> bool {
        self.roots.iter().any(|r| is_within(path, r))
            && could_be_indexed(path, &self.extensions, &self.excluded)
    }
}

/// Reports what changes under each root. Empty unless every root is watched.
fn watch_roots(
    fs: &dyn Fs,
    options: &ContentIndexOptions,
    inbox: &Arc<Mutex<Inbox>>,
) -> Vec<Box<dyn Send>> {
    let mut guards = Vec::new();
    for root in &options.roots {
        let inbox = Arc::clone(inbox);
        let filter = Filter::new(options);
        let on_event: WatchCallback = Box::new(move |event| match event {
            WatchEvent::Changed(paths) => {
                let relevant: Vec<_> = paths.into_iter().filter(|p| filter.wants(p)).collect();
                let mut inbox = inbox.lock();
                for path in relevant {
                    inbox.add(path, false);
                }
            }
            WatchEvent::Rescan => inbox.lock().walk = true,
        });
        match fs.watch_tree(root, on_event) {
            Ok(guard) => guards.push(guard),
            Err(err) => {
                log::debug!("content index: cannot watch {}: {err}", root.display());
                return Vec::new();
            }
        }
    }
    guards
}

fn cursor_path(service: &ContentIndexService) -> Option<PathBuf> {
    Some(service.cache_path.as_ref()?.with_extension("cursor"))
}

/// The settings a position belongs to: with others, the saved index covers other files.
fn options_key(options: &ContentIndexOptions) -> String {
    format!(
        "{:?}|{:?}|{:?}|{}",
        options.roots, options.excluded, options.extensions, options.skip_build_dirs
    )
}

fn save_cursors(service: &ContentIndexService, options: &ContentIndexOptions, cursors: &Cursors) {
    let Some(path) = cursor_path(service) else {
        return;
    };
    let key = options_key(options);
    let mut out = CURSOR_MAGIC.to_vec();
    let mut put = |bytes: &[u8]| {
        out.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(bytes);
    };
    put(key.as_bytes());
    for (drive, cursor) in cursors {
        put(drive.to_string_lossy().as_bytes());
        put(&cursor.journal.to_le_bytes());
        put(&cursor.usn.to_le_bytes());
    }
    let tmp = path.with_extension("cursor.tmp");
    if let Err(err) = std::fs::write(&tmp, out).and_then(|()| std::fs::rename(&tmp, &path)) {
        log::warn!("content index: cannot save {}: {err}", path.display());
    }
}

fn load_cursors(service: &ContentIndexService, options: &ContentIndexOptions) -> Option<Cursors> {
    let mut bytes = Vec::new();
    std::fs::File::open(cursor_path(service)?)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    let mut rest = bytes.strip_prefix(CURSOR_MAGIC)?;
    let mut take = || {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let (value, tail) = tail.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        rest = tail;
        Some(value)
    };
    if take()? != options_key(options).as_bytes() {
        return None;
    }
    let mut cursors = Cursors::new();
    while let Some(drive) = take() {
        let drive = PathBuf::from(std::str::from_utf8(drive).ok()?);
        let journal = u64::from_le_bytes(take()?.try_into().ok()?);
        let usn = i64::from_le_bytes(take()?.try_into().ok()?);
        cursors.insert(drive, Cursor { journal, usn });
    }
    (!cursors.is_empty()).then_some(cursors)
}
