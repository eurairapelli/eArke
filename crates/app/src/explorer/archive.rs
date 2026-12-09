//! Read-only archive browsing (#515): a zip, tar or 7z opened in a tab shows its folders as
//! virtual folders. Entries are listed from the archive off the UI thread; a file opens by being
//! extracted to the temp folder, which is also what Windows hands to its program.

use rust_i18n::t;

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arke_core::archive::{
    ArchiveError, ArchiveKind, ArchiveListing, archive_kind, extract_entry, extract_entry_path,
    list, list_path,
};
use arke_core::{Entry, EntryKind, Gen, NavKind};
use gpui::{Context, SharedString};

use super::{AppEvent, Explorer, spawn_thread};
use crate::shell::ClipboardFiles;

/// Most entries one archive listing keeps: browsing a huge archive stops there (a notice says
/// so), rather than holding millions of names.
const MAX_ITEMS: usize = 100_000;

/// A temp file name for an archive entry, with the characters Windows forbids replaced.
fn temp_name(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim_end_matches(['.', ' ']);
    if name.is_empty() {
        "file".to_owned()
    } else {
        name.to_owned()
    }
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

/// Extracts one entry for browsing: from `fs` (a server or the fake one included), or from the
/// disk for the kinds Windows' libarchive reads (RAR and the compressed tars).
fn extract_one(
    fs: &dyn arke_core::Fs,
    kind: ArchiveKind,
    file: &Path,
    inside: &str,
    dest: &Path,
    decode: &dyn Fn(&[u8]) -> String,
) -> Result<bool, ArchiveError> {
    if kind.needs_path() {
        if arke_core::remote::is_remote(file) {
            return Err(ArchiveError::NeedsFile {
                format: kind.label(),
            });
        }
        return extract_entry_path(kind, file, inside, dest, decode);
    }
    match fs.open(file) {
        Ok(reader) => extract_entry(kind, reader, inside, dest, decode),
        Err(source) => Err(ArchiveError::Open {
            path: file.to_path_buf(),
            source,
        }),
    }
}

/// A safe relative destination for an entry's path: every component is made a legal Windows file
/// name, and `.`/`..` are refused (an archive can hold either).
fn safe_relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        out.push(temp_name(part));
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// The archive whose contents the list shows, and the folder inside it.
pub(super) struct Archive {
    pub(super) file: PathBuf,
    pub(super) kind: ArchiveKind,
    /// `/`-separated path in the archive; empty at the root.
    pub(super) folder: String,
    /// The whole listing, kept for later folder steps without rereading the archive.
    pub(super) listing: Arc<ArchiveListing>,
}

/// Where a navigation wants to go inside the open archive.
pub(super) struct ArchiveTarget {
    file: PathBuf,
    kind: ArchiveKind,
    folder: String,
    /// The path the list should show (`C:\a.zip\sub`).
    path: PathBuf,
}

/// Entries to extract out of an archive: every file to write, every folder to make, and the
/// top-level entries as they are named.
pub(super) struct ExtractPlan {
    /// Archive path → where it goes under the destination, and whether it is a folder.
    pub(super) wanted: BTreeMap<String, (PathBuf, bool)>,
    /// The top-level entries: their names, where they go, and whether each is a folder.
    pub(super) top: Vec<(String, PathBuf, bool)>,
}

/// The real files a drag out of an archive carries: its entries extracted to a temp folder.
pub(super) struct StagedDrag {
    /// The top-level paths under the temp folder.
    pub(super) paths: Vec<PathBuf>,
    /// Each top-level path with whether it is a folder.
    pub(super) items: Vec<(PathBuf, bool)>,
    /// The temp folder, to remove when the drag ended before the files were needed.
    pub(super) root: PathBuf,
}

/// Extracts `plan`'s entries to a new folder under the temp folder, for a drag out (#515):
/// other programs take real paths, not names inside an archive. Background thread; the error is
/// what to tell the person.
pub(super) fn stage_drag(
    fs: &dyn arke_core::Fs,
    kind: ArchiveKind,
    file: &Path,
    plan: &ExtractPlan,
    decode: &dyn Fn(&[u8]) -> String,
) -> Result<StagedDrag, String> {
    let root = std::env::temp_dir().join("Arke").join("drag").join(format!(
        "{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(source) = std::fs::create_dir_all(&root) {
        let error = ArchiveError::Create { path: root, source };
        return Err(error.to_string());
    }
    let mut done: HashSet<PathBuf> = HashSet::new();
    for (inside, (rel, is_dir)) in &plan.wanted {
        let dest = root.join(rel);
        if *is_dir {
            if let Err(source) = std::fs::create_dir_all(&dest) {
                let error = ArchiveError::Create { path: dest, source };
                return Err(error.to_string());
            }
            continue;
        }
        if !done.insert(dest.clone()) {
            continue;
        }
        match extract_one(fs, kind, file, inside, &dest, decode) {
            Ok(true) => {}
            Ok(false) => {
                return Err(t!("archive.entry_missing", name = inside).into_owned());
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    let items: Vec<(PathBuf, bool)> = plan
        .top
        .iter()
        .map(|(_, rel, is_dir)| (root.join(rel), *is_dir))
        .collect();
    let paths = items.iter().map(|(path, _)| path.clone()).collect();
    Ok(StagedDrag { paths, items, root })
}

impl Explorer {
    /// Opens `file`'s contents in this tab as a read-only folder. A folder that merely ends in
    /// `.zip` is never taken for an archive: only a file opened here gets this far.
    pub(crate) fn open_archive(&mut self, file: PathBuf, cx: &mut Context<Self>) {
        let Some(kind) = file
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(archive_kind)
        else {
            self.open_file(file, cx);
            return;
        };
        // The folder that was open keeps a watcher otherwise, with events for a list this replaces.
        self.dir_service.cancel();
        self.archive = Some(Archive {
            file: file.clone(),
            kind,
            folder: String::new(),
            listing: Arc::default(),
        });
        self.navigate(file, NavKind::New, cx);
    }

    /// Where `path` goes inside the open archive, if it is the archive or a folder in it.
    pub(super) fn archive_target(&self, path: &Path) -> Option<ArchiveTarget> {
        let archive = self.archive.as_ref()?;
        let inside = path.strip_prefix(&archive.file).ok()?;
        let mut folder = Vec::new();
        for part in inside.components() {
            match part {
                Component::Normal(name) => folder.push(name.to_string_lossy()),
                Component::CurDir => {}
                // `..`, a drive or a root: not a folder inside the archive.
                _ => return None,
            }
        }
        Some(ArchiveTarget {
            file: archive.file.clone(),
            kind: archive.kind,
            folder: folder.join("/"),
            path: path.to_path_buf(),
        })
    }

    /// Starts listing `target` in the background; `generation` keeps older answers out.
    pub(super) fn start_archive_listing(
        &self,
        target: ArchiveTarget,
        generation: Gen,
        cx: &mut Context<Self>,
    ) {
        let fs = Arc::clone(&self.services.fs);
        let shell = Arc::clone(&self.services.shell);
        let tx = self.events_tx.clone();
        let ArchiveTarget {
            file,
            kind,
            folder,
            path,
        } = target;
        spawn_thread("archive-list", move || {
            let decode = |bytes: &[u8]| shell.decode_ansi(bytes);
            let result = if kind.needs_path() {
                // RAR and the compressed tars are read by Windows' libarchive, which opens the
                // file itself; a server path can't be listed that way.
                if arke_core::remote::is_remote(&file) {
                    Err(ArchiveError::NeedsFile {
                        format: kind.label(),
                    })
                } else {
                    list_path(kind, &file, MAX_ITEMS, &decode)
                }
            } else {
                match fs.open(&file) {
                    Ok(reader) => list(kind, reader, MAX_ITEMS, &decode),
                    Err(source) => Err(ArchiveError::Open {
                        path: file.clone(),
                        source,
                    }),
                }
            };
            let _ = tx.send(AppEvent::ArchiveListing {
                generation,
                path,
                file,
                kind,
                folder,
                result,
            });
        });
        let _ = cx;
    }

    /// An archive listing arrived. The pending navigation is committed and the folder's entries
    /// are put in the model, like a real listing.
    pub(super) fn handle_archive_listing(
        &mut self,
        generation: Gen,
        path: PathBuf,
        file: PathBuf,
        kind: ArchiveKind,
        folder: String,
        result: Result<ArchiveListing, ArchiveError>,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .pending
            .as_ref()
            .is_some_and(|p| p.generation == generation && p.path == path);
        if !matches {
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        let listing = match result {
            Ok(listing) => listing,
            Err(error) => {
                self.list_failed(path, error.to_string(), arke_core::net::FailKind::Other, cx);
                return;
            }
        };
        let entries = archive_entries(&listing, &folder);
        self.archive = Some(Archive {
            file,
            kind,
            folder,
            listing: Arc::new(listing),
        });
        let sorted_by = self.list_sort();
        let stepped = self.commit_navigation(pending, &path, sorted_by);
        cx.emit(super::ExplorerEvent::Navigated {
            path: path.clone(),
            stepped,
            kind: NavKind::New,
        });
        if let Some(model) = self.model.as_mut() {
            model.set_snapshot(Arc::new(entries), sorted_by, true);
        }
        self.hidden_count = 0;
        self.showing_cached = false;
        if let Some(view) = self.view() {
            self.selection.adopt_case(&view);
            self.selection.retain_existing(&view);
        }
        self.after_content_change(cx);
        cx.notify();
    }

    /// Opens an entry of the archive shown: extract it to the temp folder, then let Windows open
    /// it, as a real file would. Read-only: the archive itself is never changed.
    pub(super) fn open_archive_entry(&self, path: PathBuf) {
        let Some(archive) = self.archive.as_ref() else {
            return;
        };
        let Some(inside) = path.strip_prefix(&archive.file).ok().and_then(|p| {
            let parts: Option<Vec<_>> = p
                .components()
                .map(|c| match c {
                    Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                    Component::CurDir => Some(String::new()),
                    _ => None,
                })
                .collect();
            parts
        }) else {
            return;
        };
        let inside = inside
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        let name = path
            .file_name()
            .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
        let file = archive.file.clone();
        let kind = archive.kind;
        let fs = Arc::clone(&self.services.fs);
        let shell = Arc::clone(&self.services.shell);
        let tx = self.events_tx.clone();
        spawn_thread("archive-entry", move || {
            let dir = std::env::temp_dir()
                .join("Arke")
                .join("archive")
                .join(format!(
                    "{}-{}",
                    std::process::id(),
                    NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
                ));
            if let Err(source) = std::fs::create_dir_all(&dir) {
                let error = ArchiveError::Create { path: dir, source };
                let _ = tx.send(AppEvent::Notice(Err(error.to_string())));
                return;
            }
            let dest = dir.join(temp_name(&name));
            let decode = |bytes: &[u8]| shell.decode_ansi(bytes);
            let result = extract_one(fs.as_ref(), kind, &file, &inside, &dest, &decode);
            match result {
                Ok(true) => {
                    if let Err(error) = shell.open(&dest, None) {
                        let _ = tx.send(AppEvent::OpenFailed { path: dest, error });
                    }
                }
                Ok(false) => {
                    let _ = tx.send(AppEvent::Notice(Err(t!(
                        "archive.entry_missing",
                        name = name
                    )
                    .into_owned())));
                }
                Err(error) => {
                    let _ = tx.send(AppEvent::Notice(Err(error.to_string())));
                }
            }
        });
    }

    /// The plan for extracting `selected` (paths inside the open archive, each with whether it
    /// is a folder) to a folder outside it: every file to write, every folder to make, and the
    /// top-level entries. `None` when the selection holds nothing of the archive.
    pub(super) fn archive_extract_plan(&self, selected: &[(PathBuf, bool)]) -> Option<ExtractPlan> {
        let archive = self.archive.as_ref()?;
        let mut wanted = BTreeMap::new();
        let mut top = Vec::new();
        for (path, is_dir) in selected {
            let Some(rest) = path.strip_prefix(&archive.file).ok() else {
                continue;
            };
            let parts: Option<Vec<String>> = rest
                .components()
                .map(|part| match part {
                    Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                    Component::CurDir => Some(String::new()),
                    _ => None,
                })
                .collect();
            let Some(parts) = parts else {
                continue;
            };
            let inside = parts
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("/");
            let Some(name) = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            let Some(top_rel) = safe_relative(&name) else {
                continue;
            };
            top.push((name, top_rel.clone(), *is_dir));
            if *is_dir {
                let prefix = format!("{inside}/");
                wanted.insert(inside, (top_rel.clone(), true));
                for item in archive
                    .listing
                    .items
                    .iter()
                    .filter(|item| item.path.starts_with(&prefix))
                {
                    let Some(sub) = item.path.strip_prefix(&prefix) else {
                        continue;
                    };
                    let Some(rel) = safe_relative(sub) else {
                        continue;
                    };
                    wanted.insert(item.path.clone(), (top_rel.join(rel), item.is_dir));
                }
            } else {
                wanted.insert(inside, (top_rel, false));
            }
        }
        (!wanted.is_empty()).then_some(ExtractPlan { wanted, top })
    }

    /// Copies (or cuts) the selected entries out of the archive: they are extracted to the temp
    /// folder first, then put on the clipboard as real files, so any program can paste them.
    pub(super) fn copy_archive_entries(&self, cut: bool, cx: &mut Context<Self>) {
        let Some(archive) = self.archive.as_ref() else {
            return;
        };
        let view = self.view();
        let selected: Vec<(PathBuf, bool)> = self
            .selected_targets()
            .into_iter()
            .map(|(path, name)| {
                let is_dir = view.as_ref().is_some_and(|entries| {
                    entries
                        .iter()
                        .find(|entry| entry.name == name)
                        .is_some_and(Entry::is_dir_like)
                });
                (path, is_dir)
            })
            .collect();
        let Some(ExtractPlan { wanted, top }) = self.archive_extract_plan(&selected) else {
            return;
        };

        let file = archive.file.clone();
        let kind = archive.kind;
        let fs = Arc::clone(&self.services.fs);
        let shell = Arc::clone(&self.services.shell);
        let tx = self.events_tx.clone();
        spawn_thread("archive-copy", move || {
            let root = std::env::temp_dir()
                .join("Arke")
                .join("clipboard")
                .join(format!(
                    "{}-{}",
                    std::process::id(),
                    NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
                ));
            if let Err(source) = std::fs::create_dir_all(&root) {
                let error = ArchiveError::Create { path: root, source };
                let _ = tx.send(AppEvent::Notice(Err(error.to_string())));
                return;
            }
            let decode = |bytes: &[u8]| shell.decode_ansi(bytes);
            let mut done: HashSet<PathBuf> = HashSet::new();
            for (inside, (rel, is_dir)) in &wanted {
                let dest = root.join(rel);
                if *is_dir {
                    if let Err(source) = std::fs::create_dir_all(&dest) {
                        let error = ArchiveError::Create { path: dest, source };
                        let _ = tx.send(AppEvent::Notice(Err(error.to_string())));
                        return;
                    }
                    continue;
                }
                if !done.insert(dest.clone()) {
                    continue;
                }
                let result = extract_one(fs.as_ref(), kind, &file, inside, &dest, &decode);
                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = tx.send(AppEvent::Notice(Err(t!(
                            "archive.entry_missing",
                            name = inside
                        )
                        .into_owned())));
                        return;
                    }
                    Err(error) => {
                        let _ = tx.send(AppEvent::Notice(Err(error.to_string())));
                        return;
                    }
                }
            }
            let paths: Vec<PathBuf> = top.iter().map(|(_, rel, _)| root.join(rel)).collect();
            let names: HashSet<Arc<str>> = top
                .iter()
                .map(|(name, _, _)| Arc::<str>::from(name.as_str()))
                .collect();
            let count = paths.len();
            let files = ClipboardFiles { paths, cut };
            let result = shell.set_clipboard_files(&files);
            let _ = tx.send(AppEvent::ClipboardSet {
                result,
                cut,
                count,
                parent: root,
                names,
            });
        });
        let _ = cx;
    }

    /// Says that archive contents are read-only for now.
    pub(super) fn archive_read_only(&mut self, cx: &mut Context<Self>) {
        self.notice.text = Some(t!("archive.read_only").into_owned());
        cx.notify();
    }

    /// The tab's title when an archive is shown: its name, and the folder inside it.
    pub(super) fn archive_title(&self) -> Option<SharedString> {
        let archive = self.archive.as_ref()?;
        let base = archive.file.file_name().map_or_else(
            || archive.file.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        Some(if archive.folder.is_empty() {
            base.into()
        } else {
            format!(
                "{} — {base}",
                archive.folder.rsplit('/').next().unwrap_or_default()
            )
            .into()
        })
    }
}

/// The entries directly in `folder`, from an archive listing: folders implied by a path count
/// too. Names are deduplicated (a file and a folder can share one in a malformed archive).
fn archive_entries(listing: &ArchiveListing, folder: &str) -> Vec<Entry> {
    let prefix = if folder.is_empty() {
        String::new()
    } else {
        format!("{folder}/")
    };
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for item in &listing.items {
        let Some(rest) = item.path.strip_prefix(&prefix) else {
            continue;
        };
        let (name, is_dir) = match rest.split_once('/') {
            Some((name, _)) => (name, true),
            None => (rest, item.is_dir),
        };
        if name.is_empty() || !seen.insert(name.to_owned()) {
            continue;
        }
        entries.push(Entry::new(
            name,
            if is_dir {
                EntryKind::Dir
            } else {
                EntryKind::File
            },
            if is_dir { 0 } else { item.size },
            None,
            0,
        ));
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_the_folders_direct_children() {
        let listing = ArchiveListing {
            items: vec![
                arke_core::archive::ArchiveItem {
                    path: "dir".into(),
                    size: 0,
                    is_dir: true,
                },
                arke_core::archive::ArchiveItem {
                    path: "dir/a.txt".into(),
                    size: 3,
                    is_dir: false,
                },
                arke_core::archive::ArchiveItem {
                    path: "top.txt".into(),
                    size: 1,
                    is_dir: false,
                },
            ],
            ..ArchiveListing::default()
        };
        let entries = archive_entries(&listing, "");
        let names: Vec<&str> = entries.iter().map(|e| &*e.name).collect();
        assert_eq!(names, ["dir", "top.txt"]);
        assert!(entries[0].is_dir_like());
        assert_eq!(entries[1].size, 1);
        let entries = archive_entries(&listing, "dir");
        assert_eq!(entries.len(), 1);
        assert_eq!(&*entries[0].name, "a.txt");
    }

    #[test]
    fn temp_names_are_safe() {
        assert_eq!(temp_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(temp_name("folder."), "folder");
        assert_eq!(temp_name(""), "file");
    }
}
