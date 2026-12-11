//! Fallback when archiveint.dll is missing (Windows 10, Server 2019/2022): `System32\tar.exe`.
//!
//! tar.exe is used only as a decoder: `tar.exe --format pax -cf - @-` reads the archive from stdin
//! and writes every entry back out as a pax tar on stdout, which the tar crate reads with the same
//! checks as a plain `.tar` (safe paths, no overwrite, links skipped). Letting tar.exe extract
//! itself (`-x -k`) was rejected: it can't skip links, and it reports neither skipped existing files
//! nor what it refused except as ANSI text on stderr.
//!
//! Known limits, all from tar.exe's ANSI front end or its age:
//! - stdin is the archive's own file handle: tar.exe reads command-line paths in the ANSI code
//!   page (a path outside it fails to open), and RAR needs a seekable input. pax names on stdout
//!   are UTF-8, so every name that fits the code page comes out exact.
//! - A name that doesn't fit the ANSI code page makes tar.exe crash; that is reported as
//!   [`ArchiveError::TarNames`] (files before it are kept).
//! - Windows 10's tar.exe has no RAR5, xz or zstd: [`ArchiveError::SystemUnsupported`].
//! - Only the first volume of a multi-volume RAR is read.

use super::system::system_dir;
use super::{
    ArchiveError, ArchiveKind, ArchiveListing, ExtractOptions, ExtractSummary, SystemReaderError,
    display_name,
};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;

/// No console window flashes up for the child.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// NTSTATUS of an access violation, as an exit code.
const STATUS_ACCESS_VIOLATION: u32 = 0xC000_0005;
/// How much of tar.exe's stderr is kept for the error message.
const STDERR_LIMIT: u64 = 16 * 1024;

/// `System32\tar.exe`, if present. Never `tar` from `PATH`: Git for Windows puts GNU tar there,
/// which has no RAR support and different options.
pub(super) fn tar_exe() -> Option<PathBuf> {
    let path = system_dir()?.join("tar.exe");
    path.is_file().then_some(path)
}

/// The decoding command: `archive` on stdin, pax on stdout.
fn command(tar: &Path, archive: File) -> Command {
    let mut cmd = Command::new(tar);
    cmd.args(["--format", "pax", "-cf", "-", "@-"])
        // bsdtar applies these to every run; a user's setting must not change our stream.
        .env_remove("TAR_READER_OPTIONS")
        .env_remove("TAR_WRITER_OPTIONS")
        // The file itself, not a pipe: libarchive's RAR reader needs to seek, and from a pipe
        // tar.exe silently outputs no entries and exits 0.
        .stdin(Stdio::from(archive))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// tar.exe's stdout, noting whether the stream reached its end-of-archive block. The tar reader
/// stops at a zero block (the end tar.exe writes once every entry is out) and also, without an
/// error, at the end of the stream between two entries (tar.exe stopped early): only the first
/// means every entry came through.
struct Marked<R> {
    inner: R,
    /// How many zero bytes the stream read so far ends with (a pipe may hand a block over in
    /// pieces).
    trailing_zeros: usize,
    /// A read returned nothing: the stream ended.
    ended: bool,
}

impl<R> Marked<R> {
    const fn new(inner: R) -> Self {
        Self {
            inner,
            trailing_zeros: 0,
            ended: false,
        }
    }

    /// The reader stopped at the end-of-archive block, not at the stream's end.
    const fn whole(&self) -> bool {
        self.trailing_zeros >= 512 && !self.ended
    }
}

impl<R: Read> Read for Marked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let got = &buf[..n];
        if n == 0 {
            self.ended = !buf.is_empty();
        } else if got.iter().all(|b| *b == 0) {
            self.trailing_zeros += n;
        } else {
            self.trailing_zeros = got.iter().rev().take_while(|b| **b == 0).count();
        }
        Ok(n)
    }
}

/// A running tar.exe decoding one archive. Dropping it kills the process (cancel, or enough
/// entries listed).
struct Decoder {
    child: Child,
    stdout: ChildStdout,
    /// A duplicate of tar.exe's stdin handle. Duplicates share the file position, so this tells
    /// how far tar.exe has read (progress).
    position: File,
    stderr: Option<JoinHandle<Vec<u8>>>,
    done: bool,
}

impl Decoder {
    fn spawn(tar: &Path, archive: &Path) -> Result<Self, ArchiveError> {
        let open_error = |source| ArchiveError::Open {
            path: archive.to_path_buf(),
            source,
        };
        let file = File::open(archive).map_err(open_error)?;
        let position = file.try_clone().map_err(open_error)?;
        let run_error = |source| ArchiveError::RunTar {
            path: tar.to_path_buf(),
            source,
        };
        let mut child = command(tar, file).spawn().map_err(run_error)?;
        let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(run_error(io::Error::other("tar.exe pipes")));
        };
        // Drained on its own thread so a chatty tar.exe never blocks on a full stderr pipe.
        let stderr = std::thread::Builder::new()
            .name("tar-stderr".into())
            .spawn(move || {
                let mut kept = Vec::new();
                let _ = (&mut stderr).take(STDERR_LIMIT).read_to_end(&mut kept);
                let _ = io::copy(&mut stderr, &mut io::sink());
                kept
            })
            .ok();
        Ok(Self {
            child,
            stdout,
            position,
            stderr,
            done: false,
        })
    }

    /// Reads the rest of stdout, waits for tar.exe and turns a failure into an error.
    fn finish(
        mut self,
        kind: ArchiveKind,
        decode_legacy: &dyn Fn(&[u8]) -> String,
    ) -> Result<(), ArchiveError> {
        // The pax end-of-archive padding may still be in the pipe; tar.exe can't exit until
        // it's read.
        let _ = io::copy(&mut self.stdout, &mut io::sink());
        let status = self.child.wait();
        self.done = true;
        let stderr = self
            .stderr
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
        let message = match std::str::from_utf8(&stderr) {
            Ok(s) => s.trim().to_owned(),
            Err(_) => decode_legacy(&stderr).trim().to_owned(),
        };
        status_error(kind, code, message).map_or(Ok(()), Err)
    }

    /// [`Self::finish`] after every entry came through (`whole`): a failure exit that only means
    /// warnings is no failure then. Some tar.exe versions warn about every entry of some RAR5
    /// archives ("Truncated write; file may have grown while being archived", worded differently
    /// from one version to another) and exit with an error, though the stream is complete.
    fn finish_whole(
        self,
        kind: ArchiveKind,
        decode_legacy: &dyn Fn(&[u8]) -> String,
        whole: bool,
    ) -> Result<(), ArchiveError> {
        match self.finish(kind, decode_legacy) {
            Err(ArchiveError::TarFailed { source }) if whole => {
                log::warn!(
                    "tar.exe exited {} after a complete stream; taken as warnings: {}",
                    source.code,
                    source
                        .message
                        .lines()
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
                Ok(())
            }
            other => other,
        }
    }

    /// [`Self::finish`] after our reader failed on the stream (`ours`): tar.exe's own error says
    /// more when it crashed or can't read the archive, ours when it only warned (the stream broke
    /// on our side, and a list of its warnings would hide where).
    fn finish_broken(
        self,
        kind: ArchiveKind,
        decode_legacy: &dyn Fn(&[u8]) -> String,
        ours: ArchiveError,
    ) -> ArchiveError {
        match self.finish(kind, decode_legacy) {
            Err(ArchiveError::TarFailed { source }) => {
                log::warn!(
                    "the stream from tar.exe broke ({ours}); tar.exe exited {}: {}",
                    source.code,
                    source
                        .message
                        .lines()
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
                ours
            }
            Err(theirs) => theirs,
            Ok(()) => ours,
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // Ends once the process is gone (the pipe breaks).
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
    }
}

/// Maps tar.exe's exit code and stderr to an error; `None` on success.
fn status_error(kind: ArchiveKind, code: i32, message: String) -> Option<ArchiveError> {
    if code == 0 {
        return None;
    }
    // Exit codes are NTSTATUS values for crashes; compare the bit pattern.
    let source = SystemReaderError { code, message };
    let lower = source.message.to_ascii_lowercase();
    Some(if code.cast_unsigned() == STATUS_ACCESS_VIOLATION {
        ArchiveError::TarNames { source }
    } else if lower.contains("encrypt") {
        ArchiveError::Encrypted
    } else if lower.contains("unrecognized archive format")
        || lower.contains("not supported")
        || lower.contains("unsupported")
        || lower.contains("can't initialize filter")
    {
        ArchiveError::SystemUnsupported {
            format: kind.label(),
            source,
        }
    } else {
        ArchiveError::TarFailed { source }
    })
}

/// Lists through tar.exe, stopping (and killing it) at item `max`.
/// Extracts one entry by its displayed path through tar.exe's pax stream, stopping at it.
pub(super) fn extract_entry(
    tar_exe: &Path,
    _kind: ArchiveKind,
    archive: &Path,
    entry: &str,
    dest: &Path,
    decode_legacy: &dyn Fn(&[u8]) -> String,
) -> Result<bool, ArchiveError> {
    let mut decoder = Decoder::spawn(tar_exe, archive)?;
    let mut stream = tar::Archive::new(&mut decoder.stdout);
    let entries = stream
        .entries()
        .map_err(|source| ArchiveError::NotTar { source })?;
    for file in entries {
        let mut file = file.map_err(|source| ArchiveError::CorruptTar { source })?;
        if file.header().entry_type() == tar::EntryType::Directory
            || display_name(&file.path_bytes(), decode_legacy) != entry
        {
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|source| ArchiveError::Create {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut out = File::create(dest).map_err(|source| ArchiveError::Create {
            path: dest.to_path_buf(),
            source,
        })?;
        io::copy(&mut file, &mut out).map_err(|source| ArchiveError::Read {
            path: dest.to_path_buf(),
            source,
        })?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn list(
    tar: &Path,
    kind: ArchiveKind,
    path: &Path,
    max: usize,
    decode_legacy: &dyn Fn(&[u8]) -> String,
) -> Result<ArchiveListing, ArchiveError> {
    let mut decoder = Decoder::spawn(tar, path)?;
    let mut stdout = Marked::new(&mut decoder.stdout);
    let listed = super::list_tar(&mut stdout, max, decode_legacy);
    let whole = stdout.whole();
    match listed {
        Ok(listing) if !listing.complete => Ok(listing),
        Ok(listing) => decoder
            .finish_whole(kind, decode_legacy, whole)
            .map(|()| listing),
        Err(e) => Err(decoder.finish_broken(kind, decode_legacy, e)),
    }
}

/// Extracts through tar.exe; progress is how far tar.exe has read the archive.
pub(super) fn extract(
    tar: &Path,
    kind: ArchiveKind,
    archive: &Path,
    dest: &Path,
    opts: &ExtractOptions<'_>,
) -> Result<ExtractSummary, ArchiveError> {
    let total = fs::metadata(archive).map_or(0, |m| m.len());
    let mut decoder = Decoder::spawn(tar, archive)?;
    let Decoder {
        stdout, position, ..
    } = &mut decoder;
    let read = || (&*position).stream_position().unwrap_or(0);
    let mut stdout = Marked::new(stdout);
    let extracted = super::extract_tar_with_counter(&mut stdout, &read, total, dest, opts);
    let whole = stdout.whole();
    match extracted {
        // Dropping the decoder kills tar.exe.
        Ok(summary) if summary.cancelled => Ok(summary),
        Ok(summary) => decoder
            .finish_whole(kind, opts.decode_legacy, whole)
            .map(|()| summary),
        Err(
            e @ (ArchiveError::NotTar { .. }
            | ArchiveError::CorruptTar { .. }
            | ArchiveError::Read { .. }),
        ) => Err(decoder.finish_broken(kind, opts.decode_legacy, e)),
        // Our side failed (e.g. the destination is full): stop tar.exe instead of draining it.
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_through_system_tar_with_stdin_and_no_window() {
        let tar = PathBuf::from(r"C:\Windows\System32\tar.exe");
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        fs::write(&input, b"").unwrap();
        let cmd = command(&tar, File::open(&input).unwrap());
        assert_eq!(cmd.get_program(), tar.as_os_str());
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        // `@-`: the archive comes from stdin, never as an ANSI command-line path; no `-P`.
        assert_eq!(args, ["--format", "pax", "-cf", "-", "@-"]);
        let removed: Vec<_> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(removed.contains(&"TAR_READER_OPTIONS".to_owned()));
        drop(cmd);
        if let Some(found) = tar_exe() {
            let found = found.to_string_lossy().to_ascii_lowercase();
            assert!(found.ends_with(r"\system32\tar.exe"), "{found}");
        }
    }

    /// A stream read up to its end-of-archive block is whole; one that ends between two entries
    /// (tar.exe stopped early) isn't, even if the reader saw no error. The end block may come in
    /// pieces, as from a pipe.
    #[test]
    fn a_stream_is_whole_only_up_to_its_end_block() {
        /// Hands the stream over 100 bytes at a time.
        struct Pieces<'a>(&'a [u8]);
        impl Read for Pieces<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = buf.len().min(self.0.len()).min(100);
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut built = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_cksum();
        built
            .append_data(&mut header, "a.txt", &b"abc"[..])
            .unwrap();
        let complete = built.into_inner().unwrap();
        let cut = complete[..1024].to_vec();
        let names = |stream: &mut Marked<Pieces<'_>>| {
            tar::Archive::new(stream)
                .entries()
                .unwrap()
                .map(|e| e.unwrap().path().unwrap().display().to_string())
                .collect::<Vec<_>>()
        };
        let mut whole = Marked::new(Pieces(&complete));
        assert_eq!(names(&mut whole), ["a.txt"]);
        assert!(whole.whole());
        let mut early = Marked::new(Pieces(&cut));
        assert_eq!(names(&mut early), ["a.txt"], "no error either");
        assert!(!early.whole());
    }

    #[test]
    fn maps_tar_exe_failures() {
        let kind = ArchiveKind::Rar;
        assert!(status_error(kind, 0, String::new()).is_none());
        assert!(matches!(
            status_error(kind, STATUS_ACCESS_VIOLATION.cast_signed(), String::new()),
            Some(ArchiveError::TarNames { .. })
        ));
        assert!(matches!(
            status_error(kind, 1, "tar.exe: Unrecognized archive format".into()),
            Some(ArchiveError::SystemUnsupported { format: "RAR", .. })
        ));
        assert!(matches!(
            status_error(kind, 1, "tar.exe: Encrypted file is unsupported".into()),
            Some(ArchiveError::Encrypted)
        ));
        let other = status_error(kind, 2, "tar.exe: Truncated input file".into());
        assert!(
            matches!(&other, Some(ArchiveError::TarFailed { source }) if source.code == 2),
            "{other:?}"
        );
    }
}
