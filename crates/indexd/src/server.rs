//! The service's pipe server: accepts only allowed users, one thread per connection.
//!
//! - The pipe ACL grants only SYSTEM and the users named at install (read and write data, no
//!   creating instances). The first instance uses `FILE_FLAG_FIRST_PIPE_INSTANCE`, so startup
//!   fails if someone already squatted on the name.
//! - Local clients only. Each client is identified (identification only, never acting with its
//!   rights) to decide which profiles' changes it may receive ([`crate::changes::Privacy`]).
//! - Exits after a period without connections (the service is demand-started).

use parking_lot::Mutex;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::proto::{self, Reply, Request, VERSION, WireContentHit};
use crate::sec::{OwnedHandle, SecurityDescriptor, is_plain_sid, token_user_sid};
use arke_core::content_index::ContentIndexService;
use arke_core::index_query::{Clock, Query};
use arke_core::journal::{Cursor, Journal, JournalCallback, JournalEvent};
use arke_core::wide;
use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Security::{RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ,
    FILE_SHARE_MODE, FILE_WRITE_DATA, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, ImpersonateNamedPipeClient,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, PeekNamedPipe,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, OpenThreadToken, SetEvent,
};
use windows::Win32::UI::Shell::{GetProfilesDirectoryW, GetUserProfileDirectoryW};
use windows::core::{PCWSTR, PWSTR};

use crate::changes::{Cached, Privacy, to_changes};
use crate::content::{ClientAccess, ContentHost};
use crate::usn::{ReadError, Volume, Wait, Waiter};

/// While reading the MFT for a listing, how often to look whether the client is still there.
const CLIENT_CHECK: Duration = Duration::from_millis(100);
/// Max concurrent connections (one per drive from Arke, plus short cursor queries).
const MAX_CLIENTS: usize = 16;
/// Most content hits sent back, whatever the client asks for (they must fit in a frame).
const MAX_CONTENT_HITS: u32 = 5_000;
/// Journal poll interval when there are no new changes and waiting reads aren't available.
const POLL: Duration = Duration::from_millis(300);
/// A waiting read that keeps waking with nothing to read this many times in a row means it
/// doesn't really wait here; poll instead.
const MAX_EMPTY_WAKES: u32 = 3;
/// Ping interval when there are no changes.
const PING: Duration = Duration::from_secs(10);
/// Buffer size for one journal read.
const READ_BUF: usize = 64 * 1024;
/// Max items and approximate bytes per listing batch (a message is capped at 16 MB).
const LIST_BATCH: usize = 50_000;
const LIST_BATCH_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct Config {
    /// SIDs allowed to connect.
    pub(crate) allowed: Vec<String>,
    pub(crate) pipe_name: String,
    /// Exit after this long without connections; `None` never exits (console mode).
    pub(crate) idle: Option<Duration>,
    /// Also grant the account running the server full pipe access. Needed in console mode and
    /// tests, which don't run as SYSTEM and otherwise can't create the next pipe instance.
    pub(crate) owner_access: bool,
    /// Private folder for the content indexes; `None` keeps them in memory.
    pub(crate) content_dir: Option<PathBuf>,
}

pub(crate) struct Server {
    config: Config,
    stop: AtomicBool,
    active: AtomicUsize,
    last_active: Mutex<Instant>,
    /// Only one MFT read at a time (heavy on disk and memory).
    listing: Mutex<()>,
    /// Content trigram indexes hosted in the background service.
    content: ContentHost,
    /// Set on stop, waking journal followers blocked in a waiting read.
    stop_event: Option<OwnedHandle>,
    /// Tests only: profile folders of identified clients.
    #[cfg(test)]
    seen_profiles: Mutex<Vec<Option<PathBuf>>>,
}

impl Server {
    pub(crate) fn new(config: Config) -> Arc<Self> {
        let content = ContentHost::new(config.content_dir.clone(), &config.allowed);
        Arc::new(Self {
            config,
            stop: AtomicBool::new(false),
            listing: Mutex::new(()),
            content,
            // SAFETY: plain unnamed manual-reset event, closed by OwnedHandle.
            stop_event: unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .ok()
                .map(OwnedHandle),
            active: AtomicUsize::new(0),
            last_active: Mutex::new(Instant::now()),
            #[cfg(test)]
            seen_profiles: Mutex::new(Vec::new()),
        })
    }

    /// Asks the server to stop (from another thread) by briefly connecting to its own pipe to
    /// wake the accept loop.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.content.stop();
        if let Some(event) = &self.stop_event {
            // Logged only: followers blocked in a waiting read then see the stop at their next
            // timeout instead of right away.
            // SAFETY: event is a valid event handle owned by the server.
            let set = unsafe { SetEvent(event.0) };
            if let Err(err) = set {
                log::debug!("could not set the stop event: {err}");
            }
        }
        let name = wide(&self.config.pipe_name);
        // SAFETY: name is NUL-terminated and valid for the call; the handle is closed right away.
        if let Ok(h) = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        } {
            drop(OwnedHandle(h));
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Pipe ACL: SYSTEM gets full access; allowed users only read and write data (they can't
    /// create instances of the pipe).
    fn sddl(&self) -> Option<String> {
        let mut sddl = String::from("D:P(A;;GA;;;SY)");
        if self.config.owner_access {
            let me = crate::sec::current_user_sid()?;
            let _ = write!(sddl, "(A;;GA;;;{me})");
        }
        let user_access = FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0;
        for sid in &self.config.allowed {
            if !is_plain_sid(sid) {
                return None;
            }
            let _ = write!(sddl, "(A;;0x{user_access:x};;;{sid})");
        }
        Some(sddl)
    }

    fn create_instance(&self, sd: &SecurityDescriptor, first: bool) -> Option<OwnedHandle> {
        let name = wide(&self.config.pipe_name);
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0.0,
            bInheritHandle: false.into(),
        };
        let mut mode = PIPE_ACCESS_DUPLEX;
        if first {
            mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: name is NUL-terminated; attrs and sd are valid for the call.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                MAX_CLIENTS as u32 + 1,
                READ_BUF as u32,
                READ_BUF as u32,
                0,
                Some(&raw const attrs),
            )
        };
        if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
            log::warn!(
                "cannot create the pipe: {}",
                windows::core::Error::from_thread()
            );
            return None;
        }
        Some(OwnedHandle(handle))
    }

    /// Accepts connections until [`Server::stop`] or the idle timeout.
    pub(crate) fn run(self: &Arc<Self>) -> io::Result<()> {
        let sddl = self
            .sddl()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad SID"))?;
        let sd = SecurityDescriptor::from_sddl(&sddl).map_err(io::Error::other)?;
        let mut current = self.create_instance(&sd, true).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "pipe already exists (another server is running?)",
            )
        })?;
        // Without it a demand-started SYSTEM service would run until reboot. Failing instead is
        // safe: the first pipe instance closes, and the next client starts the service again.
        self.watch_idle()?;
        log::info!("listening on {}", self.config.pipe_name);
        loop {
            // SAFETY: current is a valid pipe handle in synchronous mode.
            let connected = unsafe { ConnectNamedPipe(current.0, None) };
            if self.stopped() {
                return Ok(());
            }
            if let Err(err) = connected
                && err.code() != ERROR_PIPE_CONNECTED.to_hresult()
            {
                log::warn!("connect failed: {err}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            let next = self
                .create_instance(&sd, false)
                .ok_or_else(|| io::Error::other("cannot create the next pipe instance"))?;
            let pipe = std::mem::replace(&mut current, next);
            if self.active.fetch_add(1, Ordering::SeqCst) >= MAX_CLIENTS {
                self.active.fetch_sub(1, Ordering::SeqCst);
                log::warn!("too many clients");
                continue;
            }
            let server = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("indexd-client".into())
                .spawn(move || {
                    if let Err(err) = server.serve(&pipe) {
                        log::debug!("client ended: {err}");
                    }
                    // Logged only: the client is done either way, and the handle is closed when
                    // `pipe` drops.
                    // SAFETY: pipe is a valid, connected pipe handle.
                    let flushed = unsafe { FlushFileBuffers(pipe.0) };
                    if let Err(err) = flushed {
                        log::debug!("pipe flush failed: {err}");
                    }
                    // SAFETY: pipe is a valid, connected pipe handle.
                    let disconnected = unsafe { DisconnectNamedPipe(pipe.0) };
                    if let Err(err) = disconnected {
                        log::debug!("pipe disconnect failed: {err}");
                    }
                    *server.last_active.lock() = Instant::now();
                    server.active.fetch_sub(1, Ordering::SeqCst);
                });
            if spawned.is_err() {
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    /// Starts the thread that stops the server after `config.idle` without clients.
    ///
    /// Fails when the thread can't be started.
    fn watch_idle(self: &Arc<Self>) -> io::Result<()> {
        let Some(idle) = self.config.idle else {
            return Ok(());
        };
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("indexd-idle".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(15));
                    let Some(server) = weak.upgrade() else {
                        return;
                    };
                    if server.stopped() {
                        return;
                    }
                    let quiet = server.active.load(Ordering::SeqCst) == 0
                        && server.content.is_empty()
                        && server.last_active.lock().elapsed() >= idle;
                    if quiet {
                        log::info!("idle, stopping");
                        server.stop();
                        return;
                    }
                }
            });
        // Detached: the thread ends on its own once the server stops or is gone.
        spawned.map(drop).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("cannot start the idle timeout thread: {err}"),
            )
        })
    }

    fn serve(&self, pipe: &OwnedHandle) -> io::Result<()> {
        let mut io = PipeIo(pipe);
        // The client can only be identified after data has been read from the pipe.
        let hello = read_request(&mut io)?;
        let client = identify(pipe).ok_or_else(|| io::Error::other("cannot identify client"))?;
        if !self.config.allowed.contains(&client.sid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "not allowed",
            ));
        }
        #[cfg(test)]
        self.seen_profiles.lock().push(client.profile.clone());
        if client.profile.is_none() {
            log::warn!("cannot find the profile folder of {}", client.sid);
        }
        let privacy = Privacy {
            profiles: profiles_dir(),
            mine: client.profile,
            everything: false,
        };
        // On a version mismatch still send our version so the client knows, then disconnect.
        write_reply(&mut io, &Reply::Hello { version: VERSION })?;
        if hello != (Request::Hello { version: VERSION }) {
            return Ok(());
        }
        loop {
            match read_request(&mut io)? {
                Request::Cursor { root } => {
                    let cursor = Volume::open(&root)
                        .and_then(|v| v.query())
                        .ok()
                        .map(|d| Cursor {
                            journal: d.id,
                            usn: d.next,
                        });
                    write_reply(&mut io, &Reply::Cursor(cursor))?;
                }
                Request::Follow { root, from } => {
                    return self.follow(&mut io, &root, from, &privacy);
                }
                Request::List { root, background } => {
                    return self.list(&mut io, &root, background, &privacy);
                }
                Request::ContentSync { enabled, options } => {
                    let reply = if self.content.sync(&client.sid, enabled, options) {
                        Reply::ContentAck
                    } else {
                        Reply::ListFailed("only folders on local drives are indexed".into())
                    };
                    write_reply(&mut io, &reply)?;
                }
                Request::ContentRebuild => {
                    if let Some(service) = self.content.get(&client.sid) {
                        service.rebuild();
                    }
                    write_reply(&mut io, &Reply::ContentAck)?;
                }
                Request::ContentStatus => {
                    let status = self.content.status(&client.sid);
                    write_reply(&mut io, &Reply::ContentStatus(status))?;
                }
                Request::ContentSearch {
                    query,
                    scope_root,
                    limit,
                } => {
                    let hits = self.content.get(&client.sid).and_then(|service| {
                        let access = ClientAccess {
                            token: &client.token,
                            privacy: &privacy,
                        };
                        content_search(&io, &service, &access, &query, scope_root, limit)
                    });
                    write_reply(&mut io, &Reply::ContentHits(hits))?;
                }
                Request::Hello { .. } => return Ok(()),
            }
        }
    }

    /// Reads the MFT and sends the whole root listing in batches, minus other users' profiles.
    fn list(
        &self,
        io: &mut PipeIo,
        root: &Path,
        background: bool,
        privacy: &Privacy,
    ) -> io::Result<()> {
        let _one = self.listing.lock();
        // A client that has given up (Arke counted the folder another way, the window closed)
        // closes the pipe: stop reading instead of reading the whole MFT for nobody.
        let checked = std::cell::Cell::new(Instant::now());
        let gone = || {
            if checked.get().elapsed() < CLIENT_CHECK {
                return false;
            }
            checked.set(Instant::now());
            io.client_gone()
        };
        let mut table =
            match crate::mft::read_volume(root, background, &|| self.stopped() || gone()) {
                Ok(table) => table,
                Err(why) => {
                    log::info!("{}: cannot list the MFT: {why}", root.display());
                    // The protocol carries the reason as text.
                    return write_reply(io, &Reply::ListFailed(why.to_string()));
                }
            };
        let mut batch = Vec::with_capacity(LIST_BATCH);
        let mut bytes = 0usize;
        let mut failed = None;
        let complete = crate::mft::listing(&mut table, root, privacy, |item| {
            bytes += item.name.len() + 32;
            batch.push(item);
            if batch.len() >= LIST_BATCH || bytes >= LIST_BATCH_BYTES {
                bytes = 0;
                if let Err(err) = write_reply(io, &Reply::Listing(std::mem::take(&mut batch))) {
                    failed = Some(err);
                    return false;
                }
            }
            !self.stopped()
        });
        drop(table);
        if let Some(err) = failed {
            return Err(err);
        }
        if !complete {
            return Ok(());
        }
        if !batch.is_empty() {
            write_reply(io, &Reply::Listing(batch))?;
        }
        write_reply(io, &Reply::ListDone)
    }

    /// Sends changes from `from`; once caught up, waits for new ones (a waiting journal read,
    /// woken by the file system; polling where that isn't available).
    fn follow(
        &self,
        io: &mut PipeIo,
        root: &Path,
        from: Cursor,
        privacy: &Privacy,
    ) -> io::Result<()> {
        let stopped = || self.stopped();
        let mut send = |reply: Reply| write_reply(io, &reply);
        follow_volume(
            root,
            from,
            privacy,
            &stopped,
            self.stop_event.as_ref(),
            &mut send,
        )
    }
}

/// Reads the journal of the drive `root` from `from` on, handing each reply to `send`, until
/// `stopped` or `send` fails.
fn follow_volume(
    root: &Path,
    from: Cursor,
    privacy: &Privacy,
    stopped: &dyn Fn() -> bool,
    stop_event: Option<&OwnedHandle>,
    send: &mut dyn FnMut(Reply) -> io::Result<()>,
) -> io::Result<()> {
    let Ok(volume) = Volume::open(root) else {
        return send(Reply::Lost);
    };
    let Ok(data) = volume.query() else {
        return send(Reply::Lost);
    };
    if from.journal != data.id || from.usn < data.first || from.usn > data.next {
        return send(Reply::Lost);
    }
    let mut usn = from.usn;
    let mut caught_up = false;
    let mut last_sent = Instant::now();
    let mut buf = vec![0u8; READ_BUF];
    let mut resolve = Cached::new(|frn| volume.path_of(frn));
    let mut waiter = stop_event.and_then(|_| {
        Waiter::open(root)
            .inspect_err(|err| {
                log::info!("{}: no waiting reads, polling: {err}", root.display());
            })
            .ok()
    });
    let mut empty_wakes = 0u32;
    loop {
        if stopped() {
            return Ok(());
        }
        let (next, records) = match volume.read(data.id, usn, &mut buf) {
            Ok(batch) => batch,
            Err(ReadError::Lost) => return send(Reply::Lost),
            Err(ReadError::Io(err)) => {
                send(Reply::Lost)?;
                return Err(io::Error::other(err));
            }
        };
        if records.is_empty() || next <= usn {
            if !caught_up {
                caught_up = true;
                send(Reply::CaughtUp)?;
                last_sent = Instant::now();
            } else if last_sent.elapsed() >= PING {
                send(Reply::Ping)?;
                last_sent = Instant::now();
            }
            match (&waiter, stop_event) {
                (Some(w), Some(stop)) => {
                    // Wake for the next ping at the latest (it also notices a gone client).
                    let left = PING
                        .saturating_sub(last_sent.elapsed())
                        .max(Duration::from_millis(50));
                    // Waking with nothing to read, or a failed wait, counts against the
                    // waiter; one poll interval is slept after a failure so it can't spin.
                    let failed = match w.wait(data.id, usn, left, stop.0) {
                        Ok(Wait::Ready) => None,
                        Ok(Wait::TimedOut | Wait::Stopped) => {
                            empty_wakes = 0;
                            continue;
                        }
                        Err(err) => {
                            std::thread::sleep(POLL);
                            Some(err)
                        }
                    };
                    empty_wakes += 1;
                    if empty_wakes > MAX_EMPTY_WAKES {
                        match failed {
                            Some(err) => log::info!(
                                "{}: waiting reads keep failing, polling: {err}",
                                root.display()
                            ),
                            None => log::info!(
                                "{}: waiting reads return early, polling",
                                root.display()
                            ),
                        }
                        waiter = None;
                    }
                }
                _ => std::thread::sleep(POLL),
            }
            continue;
        }
        empty_wakes = 0;
        usn = next;
        let changes = to_changes(&records, &mut resolve, privacy);
        if !changes.is_empty() {
            send(Reply::Changes {
                changes,
                cursor: Cursor {
                    journal: data.id,
                    usn,
                },
            })?;
            last_sent = Instant::now();
        }
    }
}

/// The drives' journal read in this process, for the content indexes the service hosts.
pub(crate) struct LocalJournal;

/// Ends a [`LocalJournal`] follower when dropped.
struct Following {
    stop: Arc<AtomicBool>,
    event: Arc<OwnedHandle>,
}

impl Drop for Following {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // SAFETY: a valid event handle, kept open by this value.
        if let Err(err) = unsafe { SetEvent(self.event.0) } {
            log::debug!("cannot wake a journal follower: {err}");
        }
    }
}

impl Journal for LocalJournal {
    fn cursor(&self, root: &Path) -> Option<Cursor> {
        let data = Volume::open(root).and_then(|v| v.query()).ok()?;
        Some(Cursor {
            journal: data.id,
            usn: data.next,
        })
    }

    fn follow(
        &self,
        root: &Path,
        from: Cursor,
        on_event: JournalCallback,
    ) -> io::Result<Box<dyn Send>> {
        // SAFETY: plain unnamed manual-reset event, closed by OwnedHandle.
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map(OwnedHandle)
            .map_err(io::Error::other)?;
        let following = Following {
            stop: Arc::new(AtomicBool::new(false)),
            event: Arc::new(event),
        };
        let (stop, event) = (Arc::clone(&following.stop), Arc::clone(&following.event));
        let root = root.to_path_buf();
        std::thread::Builder::new()
            .name("indexd-content-journal".into())
            .spawn(move || {
                // What a client may see is decided when it searches.
                let privacy = Privacy {
                    profiles: None,
                    mine: None,
                    everything: true,
                };
                let stopped = || stop.load(Ordering::SeqCst);
                let mut send = |reply: Reply| {
                    match reply {
                        Reply::Changes { changes, cursor } => {
                            on_event(JournalEvent::Changed { changes, cursor });
                        }
                        Reply::CaughtUp => on_event(JournalEvent::CaughtUp),
                        Reply::Lost => on_event(JournalEvent::Lost),
                        _ => {}
                    }
                    Ok(())
                };
                let ended = follow_volume(&root, from, &privacy, &stopped, Some(&event), &mut send);
                if let Err(err) = ended {
                    log::warn!("{}: journal not followed: {err}", root.display());
                }
            })?;
        Ok(Box::new(following))
    }
}

struct Client {
    sid: String,
    profile: Option<PathBuf>,
    token: OwnedHandle,
}

/// Identifies the user on the other end of the pipe, reverting to the service's own identity
/// right away.
fn identify(pipe: &OwnedHandle) -> Option<Client> {
    // SAFETY: pipe is a valid, connected pipe handle.
    unsafe { ImpersonateNamedPipeClient(pipe.0) }.ok()?;
    let mut token = HANDLE::default();
    // SAFETY: no arguments; the pseudo handle of this thread needs no closing.
    let thread = unsafe { GetCurrentThread() };
    // SAFETY: this thread is impersonating the client; asks for query access only and opens
    // the token as the service itself (OpenAsSelf).
    let opened = unsafe { OpenThreadToken(thread, TOKEN_QUERY, true, &raw mut token) };
    // SAFETY: plain Win32 call. If reverting fails we must not continue, since the thread would
    // still carry the client's identity.
    if unsafe { RevertToSelf() }.is_err() {
        std::process::abort();
    }
    opened.ok()?;
    let token = OwnedHandle(token);
    let sid = token_user_sid(token.0)?;
    let profile = user_profile(token.0);
    Some(Client {
        sid,
        profile,
        token,
    })
}

fn read_wide_path(f: impl Fn(PWSTR, *mut u32) -> bool) -> Option<PathBuf> {
    let mut len = 0u32;
    // Ignored: without a buffer the call fails by design; it only reports the length needed,
    // and `len` is checked below.
    let _ = f(PWSTR::null(), &raw mut len);
    if len == 0 || len > 32 * 1024 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    if !f(PWSTR(buf.as_mut_ptr()), &raw mut len) {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
}

fn user_profile(token: HANDLE) -> Option<PathBuf> {
    read_wide_path(|buf, len| {
        // SAFETY: token is a valid token; buf is null or holds at least *len u16s; len is valid.
        unsafe { GetUserProfileDirectoryW(token, Some(buf), len) }.is_ok()
    })
}

pub(crate) fn profiles_dir() -> Option<PathBuf> {
    read_wide_path(|buf, len| {
        // SAFETY: buf is null or holds at least *len u16s; len is a valid pointer.
        unsafe { GetProfilesDirectoryW(Some(buf), len) }.is_ok()
    })
}

/// Runs a content search, cancelling it if the client goes away.
fn content_search(
    io: &PipeIo,
    service: &ContentIndexService,
    access: &ClientAccess<'_>,
    query: &str,
    scope_root: Option<PathBuf>,
    limit: u32,
) -> Option<Vec<WireContentHit>> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs().cast_signed());
    let parsed = Query::parse(query, Clock { now, utc_offset: 0 });
    let limit = limit.min(MAX_CONTENT_HITS) as usize;
    let cancel = AtomicBool::new(false);
    std::thread::scope(|s| {
        let (done, finished) = flume::bounded::<()>(1);
        let cancel = &cancel;
        let search = s.spawn(move || {
            let _done = done;
            let open = |path: &Path| access.open(path);
            service.search_with(&open, &parsed, scope_root.as_deref(), limit, cancel)
        });
        while finished.recv_timeout(CLIENT_CHECK) == Err(flume::RecvTimeoutError::Timeout) {
            if io.client_gone() {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        let hits = search.join().ok().flatten()?;
        Some(hits.into_iter().map(WireContentHit::from).collect())
    })
}

struct PipeIo<'a>(&'a OwnedHandle);

impl PipeIo<'_> {
    /// Whether the client has closed its end of the pipe.
    fn client_gone(&self) -> bool {
        // SAFETY: valid pipe handle; nothing is read, it only asks what is waiting.
        unsafe { PeekNamedPipe(self.0.0, None, 0, None, None, None) }.is_err()
    }
}

impl Read for PipeIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read = 0u32;
        // SAFETY: buf is valid and writable for the call; read is a valid out pointer; sync handle.
        unsafe { ReadFile(self.0.0, Some(buf), Some(&raw mut read), None) }
            .map_err(io::Error::other)?;
        Ok(read as usize)
    }
}

impl Write for PipeIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut written = 0u32;
        // SAFETY: buf is valid for the call; written is a valid out pointer; sync handle.
        unsafe { WriteFile(self.0.0, Some(buf), Some(&raw mut written), None) }
            .map_err(io::Error::other)?;
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read_request(io: &mut PipeIo) -> io::Result<Request> {
    let frame = proto::read_frame(io)?;
    Request::decode(&frame).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad request"))
}

fn write_reply(io: &mut PipeIo, reply: &Reply) -> io::Result<()> {
    proto::write_frame(io, &reply.encode())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ServiceJournal;
    use crate::sec::current_user_sid;
    use arke_core::journal::{Journal, JournalEvent};

    fn test_pipe(tag: &str) -> String {
        format!(r"\\.\pipe\arke-indexd-test.{tag}.{}", std::process::id())
    }

    fn start(tag: &str, allowed: Vec<String>, owner_access: bool) -> (Arc<Server>, String) {
        let _ = env_logger::builder().is_test(true).try_init();
        let pipe_name = test_pipe(tag);
        let server = Server::new(Config {
            allowed,
            pipe_name: pipe_name.clone(),
            idle: None,
            owner_access,
            content_dir: None,
        });
        let running = Arc::clone(&server);
        let (tx, rx) = flume::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send(running.run().map_err(|e| e.to_string()));
        });
        if let Ok(result) = rx.recv_timeout(Duration::from_millis(300)) {
            panic!("server did not start: {result:?}");
        }
        // Wait for the pipe to appear.
        let name = wide(&pipe_name);
        let started = Instant::now();
        // SAFETY: name is NUL-terminated and valid for the call.
        while !unsafe { windows::Win32::System::Pipes::WaitNamedPipeW(PCWSTR(name.as_ptr()), 50) }
            .as_bool()
        {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "pipe did not appear"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        (server, pipe_name)
    }

    /// The whole way over the pipe: the client's token is only for identification, and must
    /// still be enough to check what it may read.
    #[test]
    fn content_search_returns_the_clients_own_files() {
        use crate::client::{receive, send, session};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.prw"), "FwExecAuto(x)").unwrap();
        let (server, pipe) = start("content", vec![current_user_sid().unwrap()], true);
        let pipe = session(Some(&pipe)).expect("session");
        let ask = |request: &Request| {
            send(&pipe, request).unwrap();
            receive(&pipe).unwrap()
        };
        let sync = Request::ContentSync {
            enabled: true,
            options: arke_core::content_index::ContentIndexOptions {
                roots: vec![dir.path().to_path_buf()],
                ..Default::default()
            },
        };
        assert_eq!(ask(&sync), Reply::ContentAck);
        let started = Instant::now();
        while matches!(ask(&Request::ContentStatus), Reply::ContentStatus(s) if s.building) {
            assert!(started.elapsed() < Duration::from_secs(20), "not built");
            std::thread::sleep(Duration::from_millis(10));
        }
        let search = Request::ContentSearch {
            query: "content:fwexecauto".into(),
            scope_root: None,
            limit: 10,
        };
        let Reply::ContentHits(Some(hits)) = ask(&search) else {
            panic!("no hits reply");
        };
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "a.prw");
        server.stop();
    }

    /// Needs no admin rights: exercises the pipe, ACL, identification and protocol. Without
    /// access to the volume the server reports unsupported or lost.
    #[test]
    fn allowed_user_talks_to_the_server() {
        let me = current_user_sid().unwrap();
        let (server, pipe) = start("ok", vec![me], true);
        let journal = ServiceJournal::at(&pipe);
        let cursor = journal.cursor(Path::new(r"C:\"));
        let elevated = cursor.is_some();
        assert_eq!(
            journal.cursor(Path::new(r"\\server\share\")),
            None,
            "only drive roots are accepted"
        );
        // Identification alone must still yield the profile folder, otherwise the privacy filter
        // would drop the user's own changes.
        let home = PathBuf::from(std::env::var_os("USERPROFILE").unwrap());
        let seen = server.seen_profiles.lock().clone();
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|p| p.as_deref() == Some(home.as_path())),
            "{seen:?}"
        );
        let privacy = Privacy {
            profiles: profiles_dir(),
            mine: seen[0].clone(),
            everything: false,
        };
        assert!(privacy.allows(&home.join(r"Desktop\a.txt")));

        // MFT listing: without admin it's unsupported (Arke walks instead); with admin the
        // user's own profile shows up.
        let mut found_home = false;
        let listed = journal.list(Path::new(r"C:\"), &mut |batch| {
            found_home |= batch.iter().any(|l| l.name.eq_ignore_ascii_case("Users"));
            true
        });
        if elevated {
            assert!(listed.is_ok() && found_home, "{listed:?}");
        } else {
            assert_eq!(listed.unwrap_err().kind(), io::ErrorKind::Unsupported);
        }
        assert_eq!(
            journal
                .list(Path::new(r"\\server\share\"), &mut |_| true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );

        // Unknown journal position: reported as lost right away.
        let (tx, rx) = flume::unbounded();
        let _guard = journal
            .follow(
                Path::new(r"C:\"),
                Cursor { journal: 1, usn: 0 },
                Box::new(move |e| {
                    let _ = tx.send(e);
                }),
            )
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            JournalEvent::Lost
        );

        // When the tests run elevated, also check that following works.
        if let Some(cursor) = cursor.filter(|_| elevated) {
            let (tx, rx) = flume::unbounded();
            let _guard = journal
                .follow(
                    Path::new(r"C:\"),
                    cursor,
                    Box::new(move |e| {
                        let _ = tx.send(e);
                    }),
                )
                .unwrap();
            let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(
                first,
                JournalEvent::Changed { .. } | JournalEvent::CaughtUp
            ));
        }
        server.stop();
    }

    /// A listing stops reading the MFT once the client has closed the pipe.
    #[test]
    fn a_closed_client_is_noticed() {
        let name = wide(test_pipe("gone"));
        // SAFETY: name is NUL-terminated; default security.
        let server = OwnedHandle(unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            )
        });
        assert!(!server.0.is_invalid());
        // SAFETY: name is NUL-terminated and valid for the call.
        let client = OwnedHandle(
            unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0,
                    FILE_SHARE_MODE(0),
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }
            .unwrap(),
        );
        assert!(!PipeIo(&server).client_gone());
        drop(client);
        assert!(PipeIo(&server).client_gone());
    }

    #[test]
    fn other_users_cannot_connect() {
        // Only SYSTEM allowed: the current user can't connect (the ACL rejects it before any
        // protocol).
        let (server, pipe) = start("deny", vec!["S-1-5-18".into()], false);
        let name = wide(&pipe);
        // SAFETY: name is NUL-terminated and valid for the call.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        };
        let err = opened
            .map(OwnedHandle)
            .err()
            .expect("connection should be refused");
        assert_eq!(
            err.code(),
            windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult()
        );
        assert_eq!(ServiceJournal::at(&pipe).cursor(Path::new(r"C:\")), None);
        // Nor can it squat on the same pipe name.
        assert!(
            Server::new(Config {
                allowed: vec![current_user_sid().unwrap()],
                pipe_name: pipe,
                idle: None,
                owner_access: true,
                content_dir: None,
            })
            .run()
            .is_err()
        );
        server.stop();
    }

    #[test]
    fn rejects_sids_that_would_rewrite_the_rules() {
        let server = Server::new(Config {
            allowed: vec!["S-1-5-18)(A;;GA;;;WD".into()],
            pipe_name: test_pipe("sddl"),
            idle: None,
            owner_access: false,
            content_dir: None,
        });
        assert!(server.run().is_err());
    }
}
