//! The content indexes the service hosts, and what a client may get back from them.
//!
//! The service reads as LocalSystem, so nothing a client sends decides where it writes, and a hit
//! is returned only from a file that client could open itself:
//! - each user has an own index, saved in a folder the service picks and only administrators read;
//! - roots must be folders on local drives, reached without a link;
//! - a candidate is checked on the handle it is then read from, against the client's token
//!   (identification is enough for [`AccessCheck`]) and the same privacy rule as listings.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;

use arke_core::content_index::{ContentIndexOptions, ContentIndexService, ContentIndexStatus};
use arke_core::fs::RealFs;
use arke_core::wide;
use parking_lot::Mutex;
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows::Win32::Security::{
    AccessCheck, DACL_SECURITY_INFORMATION, GENERIC_MAPPING, GROUP_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PRIVILEGE_SET, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_NAME_NORMALIZED, FILE_READ_DATA, GetFinalPathNameByHandleW,
};
use windows::core::{BOOL, PCWSTR};

use crate::changes::Privacy;
use crate::proto::Request;
use crate::sec::{OwnedHandle, SecurityDescriptor, is_plain_sid};
use crate::server::LocalJournal;

/// Creates the folder for the indexes, readable by LocalSystem and administrators only. Its
/// parent must be one that other users can't write to (the install folder), so that nobody can
/// have put something else there first.
pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let sd = SecurityDescriptor::from_sddl("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
        .map_err(std::io::Error::other)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0.0,
        bInheritHandle: false.into(),
    };
    let name = wide(dir);
    // SAFETY: name is NUL-terminated; attrs and its descriptor are valid for the call.
    unsafe { CreateDirectoryW(PCWSTR(name.as_ptr()), Some(&raw const attrs)) }
        .map_err(std::io::Error::other)
}

/// Whether the service may walk `root`: a folder on a drive letter, with no link on the way.
/// Walking a network path would sign in to it with the computer's account.
fn is_local_folder(root: &Path) -> bool {
    let on_a_drive = matches!(
        root.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    );
    on_a_drive
        && root.has_root()
        && !root.components().any(|c| c == Component::ParentDir)
        && !root
            .ancestors()
            .any(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink()))
}

/// One content index per user.
pub(crate) struct ContentHost {
    /// Where indexes and settings are saved; without it they live in memory.
    dir: Option<PathBuf>,
    services: Mutex<HashMap<String, Arc<ContentIndexService>>>,
}

impl ContentHost {
    /// Starts the indexes the `allowed` users had enabled when the service last ran.
    pub(crate) fn new(dir: Option<PathBuf>, allowed: &[String]) -> Self {
        let host = Self {
            dir,
            services: Mutex::default(),
        };
        for sid in allowed {
            if let Some(options) = host.saved_options(sid) {
                host.start(sid, options);
            }
        }
        host
    }

    fn file(&self, sid: &str, extension: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        is_plain_sid(sid).then(|| dir.join(format!("{sid}.{extension}")))
    }

    fn saved_options(&self, sid: &str) -> Option<ContentIndexOptions> {
        let bytes = std::fs::read(self.file(sid, "cfg")?).ok()?;
        match Request::decode(&bytes)? {
            Request::ContentSync {
                enabled: true,
                options,
            } => Some(options),
            _ => None,
        }
    }

    fn start(&self, sid: &str, options: ContentIndexOptions) {
        let mut services = self.services.lock();
        if let Some(service) = services.get(sid) {
            service.update_options(options);
            return;
        }
        let cache = self.file(sid, "idx");
        let journal = Arc::new(LocalJournal);
        let service = ContentIndexService::following(Arc::new(RealFs), journal, cache, options);
        services.insert(sid.to_string(), service);
    }

    /// Applies a user's settings. `false` if the service can't index those folders, so Arke
    /// indexes them itself.
    pub(crate) fn sync(&self, sid: &str, enabled: bool, options: ContentIndexOptions) -> bool {
        let hosted = enabled && options.roots.iter().all(|r| is_local_folder(r));
        if let Some(path) = self.file(sid, "cfg") {
            let saved = if hosted {
                let request = Request::ContentSync {
                    enabled,
                    options: options.clone(),
                };
                std::fs::write(&path, request.encode())
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(err) = saved
                && err.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!("cannot update {}: {err}", path.display());
            }
        }
        if hosted {
            self.start(sid, options);
        } else {
            let removed = self.services.lock().remove(sid);
            if let Some(service) = removed {
                service.stop();
            }
        }
        hosted || !enabled
    }

    pub(crate) fn get(&self, sid: &str) -> Option<Arc<ContentIndexService>> {
        self.services.lock().get(sid).map(Arc::clone)
    }

    pub(crate) fn status(&self, sid: &str) -> ContentIndexStatus {
        self.get(sid)
            .map_or_else(ContentIndexStatus::default, |s| s.status())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.services.lock().is_empty()
    }

    pub(crate) fn stop(&self) {
        for (_, service) in self.services.lock().drain() {
            service.stop();
        }
    }
}

/// What one client may read.
pub(crate) struct ClientAccess<'a> {
    /// The client's impersonation token, opened for query.
    pub(crate) token: &'a OwnedHandle,
    pub(crate) privacy: &'a Privacy,
}

impl ClientAccess<'_> {
    /// Opens `path` if the client could read it. The checks are made on the open handle, so
    /// the file read is the file checked.
    pub(crate) fn open(&self, path: &Path) -> Option<Box<dyn Read>> {
        let file = File::open(path).ok()?;
        self.may_read(&file)
            .then(|| Box::new(file) as Box<dyn Read>)
    }

    fn may_read(&self, file: &File) -> bool {
        let handle = HANDLE(file.as_raw_handle());
        final_path(handle).is_some_and(|path| self.privacy.allows(&path))
            && token_may_read(handle, self.token.0)
    }
}

/// Where the open file really is, links and short names resolved.
fn final_path(file: HANDLE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32 * 1024];
    // SAFETY: file is an open handle; buf is writable for its whole length.
    let len = unsafe { GetFinalPathNameByHandleW(file, &mut buf, FILE_NAME_NORMALIZED) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let path = String::from_utf16(&buf[..len]).ok()?;
    Some(PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(&path)))
}

/// Whether the file's permissions let `token`'s user read its data.
fn token_may_read(file: HANDLE, token: HANDLE) -> bool {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: file is an open handle with read-control access; sd is a valid out pointer.
    let got = unsafe {
        GetSecurityInfo(
            file,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&raw mut sd),
        )
    };
    if got.is_err() {
        return false;
    }
    let mapping = GENERIC_MAPPING {
        GenericRead: FILE_GENERIC_READ.0,
        GenericWrite: FILE_GENERIC_WRITE.0,
        GenericExecute: FILE_GENERIC_EXECUTE.0,
        GenericAll: FILE_ALL_ACCESS.0,
    };
    // Room for the privileges the check may report; none is asked for.
    let mut privileges = [0u64; 32];
    let mut privileges_len = size_of_val(&privileges) as u32;
    let mut granted = 0u32;
    let mut status = BOOL::default();
    // SAFETY: sd was filled above, token is an impersonation token opened for query, and every
    // out pointer is valid; privileges is aligned and privileges_len is its size in bytes.
    let checked = unsafe {
        AccessCheck(
            sd,
            token,
            FILE_READ_DATA.0,
            &raw const mapping,
            Some(privileges.as_mut_ptr().cast::<PRIVILEGE_SET>()),
            &raw mut privileges_len,
            &raw mut granted,
            &raw mut status,
        )
    };
    // SAFETY: GetSecurityInfo allocated sd for this function, which no longer uses it.
    let _ = unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    checked.is_ok() && status.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_folders_on_local_drives_are_hosted() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_local_folder(dir.path()));
        for root in [
            r"\\server\share\src",
            r"\\?\UNC\server\share",
            r"\\.\pipe\x",
            r"C:relative",
            r"C:\src\..\..\x",
            "src",
        ] {
            assert!(!is_local_folder(Path::new(root)), "{root}");
        }
    }

    /// An impersonation token of this user at identification level, as a client's is.
    fn my_token() -> OwnedHandle {
        use windows::Win32::Security::{
            DuplicateTokenEx, SecurityIdentification, TOKEN_DUPLICATE, TOKEN_QUERY,
            TokenImpersonation,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut process = HANDLE::default();
        // SAFETY: GetCurrentProcess returns a pseudo handle that needs no closing.
        let me = unsafe { GetCurrentProcess() };
        // SAFETY: valid process handle and out pointer.
        unsafe { OpenProcessToken(me, TOKEN_DUPLICATE | TOKEN_QUERY, &raw mut process) }.unwrap();
        let process = OwnedHandle(process);
        let mut copy = HANDLE::default();
        // SAFETY: valid token opened for duplication and a valid out pointer.
        unsafe {
            DuplicateTokenEx(
                process.0,
                TOKEN_QUERY,
                None,
                SecurityIdentification,
                TokenImpersonation,
                &raw mut copy,
            )
        }
        .unwrap();
        OwnedHandle(copy)
    }

    #[test]
    fn the_files_permissions_decide_what_a_token_may_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.prw");
        std::fs::write(&path, "text").unwrap();
        // Opened before the permissions change, as the service can open what its client can't.
        let file = File::open(&path).unwrap();
        let handle = HANDLE(file.as_raw_handle());
        let token = my_token();
        assert!(token_may_read(handle, token.0));

        // Leave only LocalSystem and explicitly deny Everyone read so even SYSTEM/runneradmin tokens fail AccessCheck.
        let done = std::process::Command::new("icacls")
            .arg(&path)
            .args([
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:F",
                "/deny",
                "*S-1-1-0:(R)",
            ])
            .output()
            .unwrap();
        assert!(done.status.success());
        assert!(!token_may_read(handle, token.0));
    }

    #[test]
    fn a_network_root_is_refused_and_nothing_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let host = ContentHost::new(Some(dir.path().to_path_buf()), &[]);
        let options = ContentIndexOptions {
            roots: vec![PathBuf::from(r"\\server\share")],
            ..Default::default()
        };
        assert!(!host.sync("S-1-5-21-1", true, options));
        assert!(host.is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
