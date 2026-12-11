//! Checksums for a selection: SHA-256, SHA-1 and MD5, copied in `sha256sum` format or checked
//! against a list from a checksum file or the clipboard.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use rust_i18n::t;

use crate::properties::hash::{HashAlgorithm, hash_file};
use crate::shell::OpProgress;

/// A checksum action the menus offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChecksumAction {
    CopySha256,
    CopySha1,
    CopyMd5,
    /// Check files against a checksum file or the clipboard.
    Verify,
}

impl ChecksumAction {
    pub(crate) const fn algorithm(self) -> Option<HashAlgorithm> {
        match self {
            Self::CopySha256 => Some(HashAlgorithm::Sha256),
            Self::CopySha1 => Some(HashAlgorithm::Sha1),
            Self::CopyMd5 => Some(HashAlgorithm::Md5),
            Self::Verify => None,
        }
    }
}

/// One line of a checksum list: the hash and the file it is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChecksumLine {
    pub(crate) hash: String,
    pub(crate) name: String,
}

/// What hashing the selection did.
pub(crate) struct Hashed {
    pub(crate) hashes: Vec<(PathBuf, Result<String, String>)>,
    pub(crate) cancelled: bool,
}

/// What verifying a list found.
pub(crate) struct VerifyReport {
    /// Files the list named and that were hashed.
    pub(crate) checked: usize,
    /// Of those, the ones that matched.
    pub(crate) matched: usize,
    /// One localized line per file that didn't match or couldn't be read.
    pub(crate) problems: Vec<String>,
}

/// What a checksum request did, for the UI thread.
pub(crate) enum Outcome {
    /// Hashes are on the clipboard; `failed` files couldn't be read.
    Copied {
        files: usize,
        failed: usize,
    },
    Verified(VerifyReport),
    Cancelled,
}

/// The checksum algorithm a file name suggests: a `.sha256`, `.sha1` or `.md5` list (also the
/// `*sum` spellings).
pub(crate) fn algorithm_for_name(name: &str) -> Option<HashAlgorithm> {
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    [
        HashAlgorithm::Sha256,
        HashAlgorithm::Sha1,
        HashAlgorithm::Md5,
    ]
    .into_iter()
    .find(|algorithm| algorithm.extensions().contains(&ext.as_str()))
}

/// The algorithm a hash's length belongs to.
pub(crate) fn algorithm_of_hash(hash: &str) -> Option<HashAlgorithm> {
    match hash.len() {
        64 => Some(HashAlgorithm::Sha256),
        40 => Some(HashAlgorithm::Sha1),
        32 => Some(HashAlgorithm::Md5),
        _ => None,
    }
}

/// Reads checksum lines: `sha256sum`'s `hash  name` and `hash *name`, and BSD's
/// `SHA256 (name) = hash`. Unknown lines are left out.
pub(crate) fn parse_list(text: &str) -> Vec<ChecksumLine> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(one) = parse_bsd(line).or_else(|| parse_gnu(line)) {
            lines.push(one);
        }
    }
    lines
}

fn parse_gnu(line: &str) -> Option<ChecksumLine> {
    let (hash, rest) = line.split_once(char::is_whitespace)?;
    check_hash(hash)?;
    let rest = rest.trim_start();
    let name = rest.strip_prefix('*').unwrap_or(rest).trim();
    let name = name.trim_matches('"').trim();
    (!name.is_empty()).then(|| ChecksumLine {
        hash: hash.to_ascii_lowercase(),
        name: name.to_owned(),
    })
}

fn parse_bsd(line: &str) -> Option<ChecksumLine> {
    let (_, rest) = line.split_once(" (")?;
    let close = rest.rfind(") = ")?;
    let name = rest[..close].trim();
    let hash = rest[close + 4..].trim();
    check_hash(hash)?;
    (!name.is_empty()).then(|| ChecksumLine {
        hash: hash.to_ascii_lowercase(),
        name: name.to_owned(),
    })
}

fn check_hash(hash: &str) -> Option<()> {
    (matches!(hash.len(), 32 | 40 | 64) && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some(())
}

/// Hashes `paths` in order. Cancelling leaves `cancelled` set and what was done so far.
pub(crate) fn hash_paths(
    fs: &dyn arke_core::Fs,
    paths: &[PathBuf],
    algorithm: HashAlgorithm,
    progress: &OpProgress,
) -> Hashed {
    let mut hashes = Vec::with_capacity(paths.len());
    for path in paths {
        if progress.cancel.load(Ordering::Relaxed) {
            return Hashed {
                hashes,
                cancelled: true,
            };
        }
        let size = fs.stat(path).map_or(0, |entry| entry.size);
        match hash_file(fs, path, size, algorithm, &progress.cancel, &mut |_| {}) {
            Ok(Some(hash)) => hashes.push((path.clone(), Ok(hash))),
            Ok(None) => {
                return Hashed {
                    hashes,
                    cancelled: true,
                };
            }
            Err(error) => hashes.push((path.clone(), Err(error.to_string()))),
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    Hashed {
        hashes,
        cancelled: false,
    }
}

/// The clipboard text for `hashes` in `sha256sum` format: the hash alone for one file, else the
/// hash, two spaces and the file's name.
pub(crate) fn copied_text(hashes: &[(PathBuf, Result<String, String>)]) -> (String, usize, usize) {
    let good: Vec<(&PathBuf, &String)> = hashes
        .iter()
        .filter_map(|(path, hash)| hash.as_ref().ok().map(|hash| (path, hash)))
        .collect();
    let failed = hashes.len() - good.len();
    let text = if let [(_, hash)] = good.as_slice() {
        (*hash).clone()
    } else {
        good.iter()
            .map(|(path, hash)| {
                let name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );
                format!("{hash}  {name}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    (text, good.len(), failed)
}

/// Checks the files `lines` names in `base`, hashing each with `algorithm`.
pub(crate) fn verify(
    fs: &dyn arke_core::Fs,
    base: &Path,
    lines: &[ChecksumLine],
    algorithm: HashAlgorithm,
    progress: &OpProgress,
) -> VerifyReport {
    let mut report = VerifyReport {
        checked: 0,
        matched: 0,
        problems: Vec::new(),
    };
    for line in lines {
        if progress.cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(path) = inside(base, &line.name) else {
            report.problems.push(
                t!(
                    "checksum.outside",
                    name = line.name,
                    base = base.display().to_string()
                )
                .into_owned(),
            );
            continue;
        };
        let Ok(entry) = fs.stat(&path) else {
            report
                .problems
                .push(t!("checksum.missing", name = line.name).into_owned());
            continue;
        };
        if entry.kind == arke_core::EntryKind::Dir {
            report
                .problems
                .push(t!("checksum.is_folder", name = line.name).into_owned());
            continue;
        }
        match hash_file(
            fs,
            &path,
            entry.size,
            algorithm,
            &progress.cancel,
            &mut |_| {},
        ) {
            Ok(Some(hash)) => {
                report.checked += 1;
                if hash.eq_ignore_ascii_case(&line.hash) {
                    report.matched += 1;
                } else {
                    report.problems.push(
                        t!(
                            "checksum.mismatch",
                            name = line.name,
                            expected = line.hash,
                            got = hash
                        )
                        .into_owned(),
                    );
                }
            }
            Ok(None) => break,
            Err(error) => {
                report.checked += 1;
                report.problems.push(
                    t!(
                        "checksum.unreadable",
                        name = line.name,
                        error = error.to_string()
                    )
                    .into_owned(),
                );
            }
        }
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    report
}

/// `base` joined with the relative name `name`, if it stays inside `base` (a checksum file can
/// name `..\..\something`).
fn inside(base: &Path, name: &str) -> Option<PathBuf> {
    let name = name.trim_start_matches("./").trim_start_matches(".\\");
    let mut relative = PathBuf::new();
    for part in Path::new(name).components() {
        match part {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then(|| base.join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnu_bsd_and_comments_parse() {
        let text = "\u{feff}# a comment\n\
            e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  empty.txt\n\
            da39a3ee5e6b4b0d3255bfef95601890afd80709 *star file.bin\n\
            MD5 (one.txt) = 900150983cd24fb0d6963f7d28e17f72\n\
            nonsense\n";
        let lines = parse_list(text);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].name, "empty.txt");
        assert_eq!(lines[1].name, "star file.bin");
        assert_eq!(lines[2].name, "one.txt");
        assert_eq!(lines[2].hash, "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn a_hash_length_names_its_algorithm() {
        assert_eq!(
            algorithm_of_hash(&"a".repeat(64)),
            Some(HashAlgorithm::Sha256)
        );
        assert_eq!(
            algorithm_of_hash(&"a".repeat(40)),
            Some(HashAlgorithm::Sha1)
        );
        assert_eq!(algorithm_of_hash(&"a".repeat(32)), Some(HashAlgorithm::Md5));
        assert_eq!(algorithm_of_hash("abc"), None);
        assert_eq!(algorithm_for_name("x.sha256"), Some(HashAlgorithm::Sha256));
        assert_eq!(algorithm_for_name("x.md5sum"), Some(HashAlgorithm::Md5));
        assert_eq!(algorithm_for_name("x.txt"), None);
    }

    #[test]
    fn one_file_copies_its_hash_alone() {
        let paths = [
            PathBuf::from(r"C:\a\one.txt"),
            PathBuf::from(r"C:\a\two.txt"),
        ];
        let hashes = vec![
            (paths[0].clone(), Ok("aa".to_owned())),
            (paths[1].clone(), Err("no".to_owned())),
        ];
        assert_eq!(copied_text(&hashes), ("aa".to_owned(), 1, 1));
        let hashes = vec![
            (paths[0].clone(), Ok("aa".to_owned())),
            (paths[1].clone(), Ok("bb".to_owned())),
        ];
        assert_eq!(
            copied_text(&hashes),
            ("aa  one.txt\nbb  two.txt".to_owned(), 2, 0)
        );
    }

    #[test]
    fn checksum_names_stay_inside_the_folder() {
        let base = Path::new(r"C:\a");
        assert_eq!(
            inside(base, "sub/one.txt"),
            Some(PathBuf::from(r"C:\a\sub\one.txt"))
        );
        assert_eq!(
            inside(base, "./two.txt"),
            Some(PathBuf::from(r"C:\a\two.txt"))
        );
        assert_eq!(inside(base, r"..\two.txt"), None);
        assert_eq!(inside(base, r"C:\two.txt"), None);
        assert_eq!(inside(base, ""), None);
    }
}
