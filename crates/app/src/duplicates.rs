//! Finding duplicate files: same name and size first, then the same SHA-256. Hardlinks are one
//! file, so they are left out: deleting one frees no space.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use arke_core::EntryKind;

use crate::properties::hash::{HashAlgorithm, hash_file};
use crate::shell::OpProgress;

/// Most entries a scan walks; a runaway folder is stopped there.
const MAX_ENTRIES: usize = 200_000;

/// How deep a scan goes.
const MAX_DEPTH: usize = 64;

/// Files that are the same, the first one the suggested keep.
pub(crate) struct Group {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) size: u64,
}

/// What a scan found, and what it skipped.
pub(crate) struct Scan {
    /// Biggest waste of space first.
    pub(crate) groups: Vec<Group>,
    /// Files looked at.
    pub(crate) scanned: usize,
    /// Files that looked alike but couldn't be read.
    pub(crate) failed: usize,
    /// Files left out because they are another hardlink of one already counted.
    pub(crate) hardlinks: usize,
    pub(crate) cancelled: bool,
}

/// Walks `root` (folders and all), hashes the files that share a name and size, and groups what
/// matches. Background thread; `progress` cancels and counts.
pub(crate) fn scan(
    fs: &dyn arke_core::Fs,
    root: &Path,
    progress: &OpProgress,
) -> Result<Scan, String> {
    let mut scan = Scan {
        groups: Vec::new(),
        scanned: 0,
        failed: 0,
        hardlinks: 0,
        cancelled: false,
    };
    let mut by_name_size: HashMap<(String, u64), Vec<PathBuf>> = HashMap::new();
    walk(fs, root, 0, &mut by_name_size, &mut scan, progress)?;
    if scan.cancelled {
        return Ok(scan);
    }
    let candidates: Vec<Vec<PathBuf>> = by_name_size
        .into_values()
        .filter(|files| files.len() > 1)
        .collect();
    let to_hash: usize = candidates.iter().map(Vec::len).sum();
    progress.work_total.store(to_hash as u64, Ordering::Relaxed);
    let mut groups = Vec::new();
    let mut tried = 0u64;
    for files in candidates {
        // Hardlinks are one file: keep the first and leave its other names out.
        let mut ids = HashSet::new();
        let mut files: Vec<PathBuf> = files
            .into_iter()
            .filter(|path| {
                if arke_core::remote::is_remote(path) {
                    return true;
                }
                match crate::platform::sys::file_identity(path) {
                    Some(id) if !ids.insert(id) => {
                        scan.hardlinks += 1;
                        false
                    }
                    _ => true,
                }
            })
            .collect();
        if files.len() < 2 {
            continue;
        }
        let size = fs.stat(&files[0]).map_or(0, |entry| entry.size);
        let mut by_hash: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for path in files.drain(..) {
            if progress.cancel.load(Ordering::Relaxed) {
                scan.cancelled = true;
                return Ok(scan);
            }
            match hash_file(
                fs,
                &path,
                size,
                HashAlgorithm::Sha256,
                &progress.cancel,
                &mut |_| {},
            ) {
                Ok(Some(hash)) => by_hash.entry(hash).or_default().push(path),
                Ok(None) => {
                    scan.cancelled = true;
                    return Ok(scan);
                }
                Err(_) => scan.failed += 1,
            }
            tried += 1;
            progress.work_done.store(tried, Ordering::Relaxed);
            progress.done.fetch_add(1, Ordering::Relaxed);
        }
        for (_, mut files) in by_hash {
            if files.len() > 1 {
                files.sort();
                groups.push(Group { files, size });
            }
        }
    }
    groups.sort_by_key(|group| std::cmp::Reverse(group.size * (group.files.len() as u64 - 1)));
    scan.groups = groups;
    Ok(scan)
}

fn walk(
    fs: &dyn arke_core::Fs,
    dir: &Path,
    depth: usize,
    by_name_size: &mut HashMap<(String, u64), Vec<PathBuf>>,
    scan: &mut Scan,
    progress: &OpProgress,
) -> Result<(), String> {
    if depth > MAX_DEPTH || scan.scanned >= MAX_ENTRIES || progress.cancel.load(Ordering::Relaxed) {
        scan.cancelled |= progress.cancel.load(Ordering::Relaxed);
        return Ok(());
    }
    let entries = fs
        .read_dir(dir)
        .map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        if scan.scanned >= MAX_ENTRIES || progress.cancel.load(Ordering::Relaxed) {
            scan.cancelled |= progress.cancel.load(Ordering::Relaxed);
            break;
        }
        match entry.kind {
            EntryKind::Dir => {
                walk(
                    fs,
                    &dir.join(&*entry.name),
                    depth + 1,
                    by_name_size,
                    scan,
                    progress,
                )?;
            }
            EntryKind::File => {
                if entry.size == 0 {
                    continue;
                }
                scan.scanned += 1;
                progress.done.fetch_add(1, Ordering::Relaxed);
                by_name_size
                    .entry((entry.name.to_lowercase(), entry.size))
                    .or_default()
                    .push(dir.join(&*entry.name));
            }
            EntryKind::Link { .. } => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arke_core::Entry;
    use arke_core::fake::FakeFs;

    fn file(name: &str, size: u64) -> Entry {
        Entry::new(name, EntryKind::File, size, None, 0)
    }

    fn run(fs: &FakeFs) -> Scan {
        scan(fs, Path::new(r"C:\d"), &OpProgress::default()).unwrap()
    }

    #[test]
    fn same_name_size_and_content_make_a_group() {
        let fs = FakeFs::new();
        fs.insert_dir(
            r"C:\d",
            vec![file("a.txt", 4), file("copy.txt", 4), file("other.txt", 9)],
        );
        fs.insert_dir(r"C:\d\sub", vec![file("a.txt", 4)]);
        fs.set_content(r"C:\d\a.txt", b"same".to_vec());
        fs.set_content(r"C:\d\sub\a.txt", b"same".to_vec());
        fs.set_content(r"C:\d\copy.txt", b"diff".to_vec());
        fs.set_content(r"C:\d\other.txt", b"different".to_vec());
        let scan = run(&fs);
        assert_eq!(scan.groups.len(), 1);
        assert_eq!(scan.groups[0].files.len(), 2);
        assert!(
            scan.groups[0]
                .files
                .iter()
                .all(|path| path.ends_with("a.txt"))
        );
        assert_eq!(scan.scanned, 4);
    }

    #[test]
    fn different_content_of_one_size_is_not_a_group() {
        let fs = FakeFs::new();
        fs.insert_dir(r"C:\d", vec![file("a.txt", 3), file("b.txt", 3)]);
        fs.insert_dir(r"C:\d\sub", vec![file("a.txt", 3)]);
        fs.set_content(r"C:\d\a.txt", b"one".to_vec());
        fs.set_content(r"C:\d\sub\a.txt", b"two".to_vec());
        fs.set_content(r"C:\d\b.txt", b"one".to_vec());
        assert!(run(&fs).groups.is_empty());
    }
}
