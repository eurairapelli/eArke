//! The checksums the user asks for: the file is read on one thread and hashed on another, so disk
//! and CPU work overlap.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use md5::Md5;
use sha1::Sha1;
use sha2::digest::DynDigest;
use sha2::{Digest, Sha256};

/// How much of a file a checksum reads at a time.
const HASH_BUFFER: usize = 1024 * 1024;
/// Buffers passed between the thread that reads a file and the one that hashes it.
const HASH_BUFFERS: usize = 3;

/// A checksum the app can compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HashAlgorithm {
    Sha256,
    Sha1,
    Md5,
}

impl HashAlgorithm {
    /// The file extensions a checksum list for it usually has.
    pub(crate) const fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Sha256 => &["sha256", "sha256sum"],
            Self::Sha1 => &["sha1", "sha1sum"],
            Self::Md5 => &["md5", "md5sum"],
        }
    }
}

/// The hash of a file, in lowercase hex; `Ok(None)` when cancelled. `progress` gets the percent
/// read whenever it changes. Background thread.
pub(crate) fn hash_file(
    fs: &dyn arke_core::Fs,
    path: &Path,
    total: u64,
    algorithm: HashAlgorithm,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u8),
) -> std::io::Result<Option<String>> {
    hash_reader(
        fs.open_sequential(path)?,
        total,
        algorithm,
        cancel,
        progress,
    )
}

/// Fills `buf` from `reader`; shorter only at the end of the data.
fn read_full(reader: &mut impl std::io::Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

/// The hash of everything `reader` yields. One thread reads into a few big buffers while this one
/// hashes the previous, so disk and CPU work overlap. `total` only scales `progress`.
fn hash_reader<R: std::io::Read + Send>(
    mut reader: R,
    total: u64,
    algorithm: HashAlgorithm,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u8),
) -> std::io::Result<Option<String>> {
    use std::sync::mpsc;
    type Filled = std::io::Result<(Vec<u8>, usize)>;
    std::thread::scope(|scope| {
        let (full_tx, full_rx) = mpsc::sync_channel::<Filled>(HASH_BUFFERS);
        let (free_tx, free_rx) = mpsc::channel::<Vec<u8>>();
        for _ in 0..HASH_BUFFERS {
            let _ = free_tx.send(vec![0u8; HASH_BUFFER]);
        }
        scope.spawn(move || {
            // Ends when the other side drops its channel ends (done, failed or cancelled).
            while let Ok(mut buf) = free_rx.recv() {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                match read_full(&mut reader, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if full_tx.send(Ok((buf, n))).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = full_tx.send(Err(err));
                        break;
                    }
                }
            }
        });
        let mut hasher: Box<dyn DynDigest> = match algorithm {
            HashAlgorithm::Sha256 => Box::new(Sha256::new()),
            HashAlgorithm::Sha1 => Box::new(Sha1::new()),
            HashAlgorithm::Md5 => Box::new(Md5::new()),
        };
        let (mut read, mut shown) = (0u64, 0u8);
        // The reader hanging up (end of the file) ends the loop.
        while let Ok(filled) = full_rx.recv() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let (buf, n) = filled?;
            hasher.update(&buf[..n]);
            let _ = free_tx.send(buf);
            read += n as u64;
            let percent =
                u8::try_from((read * 100).checked_div(total).unwrap_or(0).min(99)).unwrap_or(99);
            if percent != shown {
                shown = percent;
                progress(percent);
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(Some(arke_core::format::hex(&hasher.finalize())))
    })
}

#[cfg(test)]
mod hash_tests {
    use super::*;
    use std::io::{Cursor, Read};

    fn expected(data: &[u8], algorithm: HashAlgorithm) -> String {
        let digest: Vec<u8> = match algorithm {
            HashAlgorithm::Sha256 => Sha256::digest(data).to_vec(),
            HashAlgorithm::Sha1 => Sha1::digest(data).to_vec(),
            HashAlgorithm::Md5 => Md5::digest(data).to_vec(),
        };
        arke_core::format::hex(&digest)
    }

    fn hash(data: &[u8], algorithm: HashAlgorithm) -> String {
        let cancel = AtomicBool::new(false);
        hash_reader(
            Cursor::new(data.to_vec()),
            data.len() as u64,
            algorithm,
            &cancel,
            &mut |_| {},
        )
        .expect("hashes")
        .expect("not cancelled")
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn known_vectors() {
        assert_eq!(
            hash(b"", HashAlgorithm::Sha256),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hash(b"abc", HashAlgorithm::Sha256),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash(b"abc", HashAlgorithm::Sha1),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hash(b"abc", HashAlgorithm::Md5),
            "900150983cd24fb0d6963f7d28e17f72"
        );
    }

    #[test]
    fn sizes_around_the_buffer_match_a_plain_hash() {
        for len in [
            0,
            1,
            HASH_BUFFER - 1,
            HASH_BUFFER,
            HASH_BUFFER + 1,
            2 * HASH_BUFFER,
            // More buffers than the pipeline holds, so they are recycled several times.
            (HASH_BUFFERS * 3) * HASH_BUFFER + 17,
        ] {
            let data = pattern(len);
            for algorithm in [
                HashAlgorithm::Sha256,
                HashAlgorithm::Sha1,
                HashAlgorithm::Md5,
            ] {
                assert_eq!(
                    hash(&data, algorithm),
                    expected(&data, algorithm),
                    "{len} bytes"
                );
            }
        }
    }

    /// A reader that returns a few bytes per call.
    struct Trickle(Cursor<Vec<u8>>);

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(4099);
            self.0.read(&mut buf[..n])
        }
    }

    #[test]
    fn short_reads_still_fill_the_buffers() {
        let data = pattern(HASH_BUFFER + 12345);
        let cancel = AtomicBool::new(false);
        let got = hash_reader(
            Trickle(Cursor::new(data.clone())),
            0,
            HashAlgorithm::Sha256,
            &cancel,
            &mut |_| {},
        )
        .expect("hashes")
        .expect("not cancelled");
        assert_eq!(got, expected(&data, HashAlgorithm::Sha256));
    }

    #[test]
    fn progress_climbs_and_stays_below_100() {
        let data = pattern(5 * HASH_BUFFER);
        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        hash_reader(
            Cursor::new(data.clone()),
            data.len() as u64,
            HashAlgorithm::Sha256,
            &cancel,
            &mut |p| seen.push(p),
        )
        .expect("hashes");
        assert!(!seen.is_empty());
        assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
        assert!(seen.iter().all(|&p| p <= 99), "{seen:?}");
    }

    #[test]
    fn cancelled_before_start_gives_none() {
        let cancel = AtomicBool::new(true);
        let data = pattern(3 * HASH_BUFFER);
        let got = hash_reader(
            Cursor::new(data),
            0,
            HashAlgorithm::Sha256,
            &cancel,
            &mut |_| {},
        )
        .expect("no error");
        assert_eq!(got, None);
    }

    #[test]
    fn cancelled_midway_gives_none() {
        let data = pattern(20 * HASH_BUFFER);
        let cancel = AtomicBool::new(false);
        let got = hash_reader(
            Cursor::new(data.clone()),
            data.len() as u64,
            HashAlgorithm::Sha256,
            &cancel,
            &mut |_| cancel.store(true, Ordering::Relaxed),
        )
        .expect("no error");
        assert_eq!(got, None);
    }

    /// Serves some bytes, then fails.
    struct Breaks(usize);

    impl Read for Breaks {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::other("disk gone"));
            }
            let n = buf.len().min(self.0);
            buf[..n].fill(7);
            self.0 -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_read_error_is_returned() {
        let cancel = AtomicBool::new(false);
        let err = hash_reader(
            Breaks(HASH_BUFFER + 5),
            0,
            HashAlgorithm::Sha256,
            &cancel,
            &mut |_| {},
        )
        .expect_err("fails");
        assert_eq!(err.to_string(), "disk gone");
    }
}
