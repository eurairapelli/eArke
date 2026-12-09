//! Importing photos and videos from a phone (#?): the folder is walked, pictures are copied
//! into `Pictures\Phone\<year>\<month>` by the date they were last changed, and files already
//! imported there are left out.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use arke_core::filetype::{FileKind, file_kind};
use arke_core::remote::RemoteUrl;
use arke_remote::{Remotes, TransferSink};

use crate::platform::sys;
use crate::shell::OpProgress;

/// Most files one import walks: a runaway folder shouldn't fill memory.
const MAX_FILES: usize = 20_000;

/// How far into a phone's folders an import walks.
const MAX_DEPTH: usize = 32;

/// A photo or video found on the phone.
struct Found {
    url: RemoteUrl,
    name: String,
    size: u64,
    modified: Option<SystemTime>,
}

/// What one import did.
pub(crate) struct ImportSummary {
    pub(crate) copied: usize,
    pub(crate) skipped: usize,
    pub(crate) failed: usize,
    pub(crate) cancelled: bool,
    /// Where the pictures went.
    pub(crate) dest: PathBuf,
}

/// Copies the photos and videos under `sources` (phone folders) into `dest_root\<year>\<month>`.
/// Files already there with the same size and time are skipped; a taken name gets a number.
/// Background thread; `progress` cancels and counts.
pub(crate) fn import(
    remotes: &Arc<Remotes>,
    sources: &[PathBuf],
    dest_root: &Path,
    progress: &OpProgress,
) -> Result<ImportSummary, String> {
    let mut found = Vec::new();
    for source in sources {
        let Some(url) = RemoteUrl::from_path(source) else {
            continue;
        };
        walk(remotes, &url, 0, progress, &mut found)?;
        if found.len() >= MAX_FILES {
            break;
        }
    }
    let total: u64 = found.iter().map(|item| item.size).sum();
    progress.bytes_total.store(total, Ordering::Relaxed);
    progress.work_total.store(total, Ordering::Relaxed);
    progress.work_in_bytes.store(total > 0, Ordering::Relaxed);
    let mut summary = ImportSummary {
        copied: 0,
        skipped: 0,
        failed: 0,
        cancelled: false,
        dest: dest_root.to_path_buf(),
    };
    for item in found {
        if progress.cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            break;
        }
        match copy_one(remotes, &item, dest_root, progress) {
            Ok(true) => summary.copied += 1,
            Ok(false) => summary.skipped += 1,
            Err(error) => {
                summary.failed += 1;
                log::info!("{} not imported: {error}", item.url);
                // The bytes it would have moved still count, or the bar never fills.
                progress.work_done.fetch_add(item.size, Ordering::Relaxed);
            }
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    Ok(summary)
}

/// Walks `url` for pictures and videos, folders and all.
fn walk(
    remotes: &Remotes,
    url: &RemoteUrl,
    depth: usize,
    progress: &OpProgress,
    out: &mut Vec<Found>,
) -> Result<(), String> {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES || progress.cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    let entries = remotes.list(url).map_err(|error| error.to_string())?;
    for entry in entries {
        if out.len() >= MAX_FILES || progress.cancel.load(Ordering::Relaxed) {
            break;
        }
        match entry.kind {
            arke_core::EntryKind::Dir => {
                let child = url.join(&entry.name);
                walk(remotes, &child, depth + 1, progress, out)?;
            }
            arke_core::EntryKind::File
                if matches!(file_kind(&entry), FileKind::Image | FileKind::Video) =>
            {
                out.push(Found {
                    url: url.join(&entry.name),
                    name: entry.name.to_string(),
                    size: entry.size,
                    modified: entry.modified,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Copies one file into its date folder; `Ok(false)` when it is already there.
fn copy_one(
    remotes: &Remotes,
    item: &Found,
    dest_root: &Path,
    progress: &OpProgress,
) -> Result<bool, String> {
    let (year, month) = date_of(item.modified);
    let folder = dest_root
        .join(format!("{year:04}"))
        .join(format!("{month:02}"));
    let name = safe_name(&item.name);
    let dest = folder.join(&name);
    if let Ok(meta) = std::fs::metadata(&dest) {
        let same_size = meta.len() == item.size;
        let same_time = match (item.modified, meta.modified().ok()) {
            (Some(wanted), Some(have)) => close(have, wanted),
            (None, _) => true,
            _ => false,
        };
        if same_size && same_time {
            log::debug!("{} is already at {}", item.url, dest.display());
            progress.work_done.fetch_add(item.size, Ordering::Relaxed);
            progress.bytes.fetch_add(item.size, Ordering::Relaxed);
            return Ok(false);
        }
    }
    // A different file of the same name: give it a number.
    let (name, dest) = free_name(&folder, &name);
    std::fs::create_dir_all(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    let tmp = folder.join(format!(".{name}.arke-import"));
    let result = (|| -> Result<(), String> {
        let file =
            std::fs::File::create(&tmp).map_err(|error| format!("{}: {error}", tmp.display()))?;
        let mut out = BufWriter::new(file);
        remotes
            .download_to(&item.url, &mut out, &Sink(progress))
            .map_err(|error| error.to_string())?;
        out.flush().map_err(|error| error.to_string())?;
        if let Some(modified) = item.modified {
            out.get_ref()
                .set_modified(modified)
                .map_err(|error| error.to_string())?;
        }
        drop(out);
        std::fs::rename(&tmp, &dest).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| true)
}

/// `year` and `month` in local time, or today when the phone doesn't say.
fn date_of(modified: Option<SystemTime>) -> (i32, u32) {
    modified
        .and_then(sys::local_date)
        .or_else(|| sys::local_date(SystemTime::now()))
        .map_or((1970, 1), |(year, month, _)| (year, month))
}

/// The source name as a legal Windows file name.
fn safe_name(name: &str) -> String {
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
        "photo".to_owned()
    } else {
        name.to_owned()
    }
}

/// The free name `name` gets in `folder`, and its path: the name itself, or " (2)" and so on.
fn free_name(folder: &Path, name: &str) -> (String, PathBuf) {
    let candidate = folder.join(name);
    if std::fs::symlink_metadata(&candidate).is_err() {
        return (name.to_owned(), candidate);
    }
    let (stem, ext) = split_extension(name);
    let free = if ext.is_empty() {
        arke_core::path::unique_name(name, |candidate| folder.join(candidate).exists())
    } else {
        arke_core::path::unique_file_name(stem, ext, |candidate| folder.join(candidate).exists())
    };
    let path = folder.join(&free);
    (free, path)
}

/// A name split at its last dot, unless the dot starts it (".gitignore") or ends it.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 && at + 1 < name.len() => (&name[..at], &name[at + 1..]),
        _ => (name, ""),
    }
}

/// Whether two times are the same for a duplicate check: phones round times to seconds.
fn close(a: SystemTime, b: SystemTime) -> bool {
    a.duration_since(b)
        .or_else(|_| b.duration_since(a))
        .is_ok_and(|diff| diff <= Duration::from_secs(2))
}

/// Hands a download's bytes to the operation's progress, and its Cancel.
struct Sink<'a>(&'a OpProgress);

impl TransferSink for Sink<'_> {
    fn cancelled(&self) -> bool {
        self.0.cancel.load(Ordering::Relaxed)
    }

    fn add_bytes(&self, n: u64) {
        self.0.work_done.fetch_add(n, Ordering::Relaxed);
        self.0.bytes.fetch_add(n, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arke_remote::testing_mtp::{FakeDevices, Node};

    fn phone() -> (Arc<FakeDevices>, Arc<Remotes>, tempfile::TempDir) {
        let devices = Arc::new(FakeDevices::default());
        devices.plug(
            "phone",
            "Phone",
            Node::folder([
                ("notes.txt", Node::file(b"text")),
                (
                    "DCIM",
                    Node::folder([(
                        "Camera",
                        Node::folder([
                            ("IMG_1.jpg", Node::file(b"jpeg")),
                            ("clip.mp4", Node::file(b"video")),
                        ]),
                    )]),
                ),
            ]),
        );
        let cache = tempfile::Builder::new()
            .prefix("arke-phone-import-")
            .tempdir()
            .unwrap();
        let remotes = crate::remote_shell::test_remotes_with(
            Arc::<FakeDevices>::clone(&devices),
            cache.path().to_path_buf(),
        );
        (devices, remotes, cache)
    }

    #[test]
    fn imports_pictures_into_date_folders_and_skips_them_next_time() {
        let (_devices, remotes, _cache) = phone();
        let dest = tempfile::Builder::new()
            .prefix("arke-phone-pictures-")
            .tempdir()
            .unwrap();
        let progress = OpProgress::default();
        let source = PathBuf::from("mtp://phone/DCIM");
        let first = import(
            &remotes,
            std::slice::from_ref(&source),
            dest.path(),
            &progress,
        )
        .unwrap();
        assert_eq!((first.copied, first.skipped, first.failed), (2, 0, 0));
        let mut files = Vec::new();
        for year in std::fs::read_dir(dest.path()).unwrap() {
            let year = year.unwrap();
            for month in std::fs::read_dir(year.path()).unwrap() {
                let month = month.unwrap();
                for file in std::fs::read_dir(month.path()).unwrap() {
                    files.push(file.unwrap().path());
                }
            }
        }
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|path| path.ends_with("IMG_1.jpg")));
        assert!(files.iter().any(|path| path.ends_with("clip.mp4")));

        // Second run: both are already there, with their sizes and times.
        let progress = OpProgress::default();
        let again = import(&remotes, &[source], dest.path(), &progress).unwrap();
        assert_eq!((again.copied, again.skipped), (0, 2));
    }

    #[test]
    fn names_are_legal_and_unique() {
        assert_eq!(safe_name("a:b?.jpg"), "a_b_.jpg");
        assert_eq!(safe_name(".."), "photo");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.jpg"), b"old").unwrap();
        let (name, path) = free_name(dir.path(), "a.jpg");
        assert_eq!(name, "a (2).jpg");
        assert_eq!(path, dir.path().join("a (2).jpg"));
    }

    #[test]
    fn walk_finds_pictures_and_videos_only() {
        let (_devices, remotes, _cache) = phone();
        let mut found = Vec::new();
        walk(
            &remotes,
            &RemoteUrl::from_path(Path::new("mtp://phone")).unwrap(),
            0,
            &OpProgress::default(),
            &mut found,
        )
        .unwrap();
        let mut names: Vec<&str> = found.iter().map(|item| item.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["IMG_1.jpg", "clip.mp4"]);
    }
}
