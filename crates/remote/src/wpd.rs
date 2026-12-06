//! [`Portable`] over Windows Portable Devices (#292): the WPD API, Windows' own interface to
//! phones and cameras over MTP. See `mtp.rs` for what this version does and doesn't do.
//!
//! WPD is COM. Everything runs on one thread of its own in the multithreaded apartment: MTP
//! does one thing at a time anyway, and the opened devices and the object ids learnt so far live
//! there. Callers hand it jobs and wait with a timeout ([`STEP_TIMEOUT`]); a file comes back in
//! chunks, each with its own timeout ([`CHUNK_TIMEOUT`]), so a big video isn't cut short and a
//! stuck device doesn't hang the caller.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::time::{Duration, Instant, SystemTime};

use arke_core::wide;
use windows::Win32::Devices::PortableDevices::{
    E_WPD_DEVICE_NOT_OPEN, IPortableDevice, IPortableDeviceContent, IPortableDeviceDataStream,
    IPortableDeviceKeyCollection, IPortableDeviceManager, IPortableDevicePropVariantCollection,
    IPortableDeviceProperties, IPortableDeviceValues, PORTABLE_DEVICE_DELETE_WITH_RECURSION,
    PortableDeviceFTM, PortableDeviceKeyCollection, PortableDeviceManager, PortableDeviceValues,
    WPD_CLIENT_NAME, WPD_CONTENT_TYPE_FOLDER, WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT,
    WPD_CONTENT_TYPE_GENERIC_FILE, WPD_DEVICE_OBJECT_ID, WPD_FUNCTIONAL_CATEGORY_STORAGE,
    WPD_FUNCTIONAL_OBJECT_CATEGORY, WPD_OBJECT_CONTENT_TYPE, WPD_OBJECT_DATE_MODIFIED,
    WPD_OBJECT_FORMAT, WPD_OBJECT_FORMAT_PROPERTIES_ONLY, WPD_OBJECT_ID, WPD_OBJECT_NAME,
    WPD_OBJECT_ORIGINAL_FILE_NAME, WPD_OBJECT_PARENT_ID, WPD_OBJECT_SIZE, WPD_RESOURCE_DEFAULT,
    WPD_RESOURCE_THUMBNAIL,
};
use windows::Win32::Foundation::{E_ACCESSDENIED, FILETIME, PROPERTYKEY, SYSTEMTIME};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc,
    CoTaskMemFree, IStream, STGC_DEFAULT, STGM_READ,
};
use windows::Win32::System::Variant::{VT_DATE, VT_ERROR, VT_LPWSTR};
use windows::core::{GUID, HRESULT, Interface, PCWSTR, PWSTR};

use crate::error::{RemoteError, RemoteResult};
use crate::hub::TransferSink;
use crate::mtp::{
    Device, DeviceInfo, Object, Portable, device_key, is_portable, segments, split_name,
};

/// One request to a device: listing a big folder over MTP can take a minute, after
/// [`bulk::SILENCE`] on a device that doesn't answer when asked for all of it at once.
const STEP_TIMEOUT: Duration = Duration::from_secs(60 + bulk::SILENCE.as_secs());
/// One chunk of a file.
const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
/// Deleting a folder with everything in it, which a phone can take minutes over.
const WRITE_TIMEOUT: Duration = Duration::from_mins(10);
/// Children asked for at a time while listing.
const BATCH: usize = 64;
/// The most read of the thumbnail a device has for a file; they are some tens of KB.
const MAX_THUMBNAIL: u64 = 4 * 1024 * 1024;

mod bulk;

/// The CLSID of WPD's PROPVARIANT collection, which the Windows crate has no name for.
const CLSID_PROP_VARIANT_COLLECTION: GUID =
    GUID::from_u128(0x08a9_9e2f_6d6d_4b80_af5a_baf2_bcbe_4cb9);

/// Devices that went away: unplugged, or the phone left "File transfer".
const GONE: [HRESULT; 4] = [
    E_WPD_DEVICE_NOT_OPEN,
    // ERROR_DEVICE_NOT_CONNECTED, ERROR_GEN_FAILURE, ERROR_NOT_FOUND
    HRESULT(0x8007_048F_u32.cast_signed()),
    HRESULT(0x8007_001F_u32.cast_signed()),
    HRESULT(0x8007_0490_u32.cast_signed()),
];

/// A name on the device is taken: ERROR_FILE_EXISTS, ERROR_ALREADY_EXISTS and
/// ERROR_OBJECT_ALREADY_EXISTS.
const EXISTS: [HRESULT; 3] = [
    HRESULT(0x8007_0050_u32.cast_signed()),
    HRESULT(0x8007_00B7_u32.cast_signed()),
    HRESULT(0x8007_1392_u32.cast_signed()),
];

/// The object is not there: ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
/// ERROR_OBJECT_NOT_FOUND and E_WPD_OBJECT_NOT_ATTACHED_TO_DEVICE.
const MISSING: [HRESULT; 4] = [
    HRESULT(0x8007_0002_u32.cast_signed()),
    HRESULT(0x8007_0003_u32.cast_signed()),
    HRESULT(0x8007_10D8_u32.cast_signed()),
    HRESULT(0x802A_0004_u32.cast_signed()),
];

type Job = Box<dyn FnOnce(&mut State) + Send>;

/// The WPD backend; cheap to share, the work happens on its thread.
pub struct Wpd {
    jobs: flume::Sender<Job>,
}

impl Wpd {
    /// Starts the WPD thread. Touches no device until asked.
    pub fn new() -> Self {
        let (jobs, rx) = flume::unbounded::<Job>();
        let spawned = std::thread::Builder::new()
            .name("wpd".into())
            .spawn(move || {
                // SAFETY: first COM call on this thread, which stays in the MTA for its life.
                let joined = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                if let Err(err) = joined.ok() {
                    log::warn!("portable devices: cannot join the MTA: {err}");
                    return;
                }
                let mut state = State::default();
                for job in rx {
                    job(&mut state);
                }
            });
        if let Err(err) = spawned {
            log::warn!("portable devices: cannot start the thread: {err}");
        }
        Self { jobs }
    }

    /// Runs `job` on the WPD thread and waits for it, [`STEP_TIMEOUT`] at most.
    fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut State) -> RemoteResult<T> + Send + 'static,
    ) -> RemoteResult<T> {
        self.run_for(STEP_TIMEOUT, job)
    }

    /// Runs `job` on the WPD thread and waits for it, `limit` at most.
    fn run_for<T: Send + 'static>(
        &self,
        limit: Duration,
        job: impl FnOnce(&mut State) -> RemoteResult<T> + Send + 'static,
    ) -> RemoteResult<T> {
        let (tx, rx) = flume::bounded(1);
        let sent = self.jobs.send(Box::new(move |state| {
            let _ = tx.send(job(state));
        }));
        if sent.is_err() {
            // The WPD thread couldn't start.
            return Err(RemoteError::DeviceGone);
        }
        rx.recv_timeout(limit).unwrap_or(Err(RemoteError::Timeout))
    }
}

impl Default for Wpd {
    fn default() -> Self {
        Self::new()
    }
}

impl Portable for Wpd {
    fn devices(&self) -> RemoteResult<Vec<Device>> {
        self.run(State::devices)
    }

    fn list(&self, device: &str, path: &str) -> RemoteResult<Vec<Object>> {
        let (device, path) = (device.to_owned(), path.to_owned());
        self.run(move |state| {
            state.on(&device, |open| {
                let parent = open.resolve(&path)?;
                let at_root = segments(&path).is_empty();
                let children = open.children(&parent, &path)?;
                Ok(children
                    .into_iter()
                    // The device root also lists functional objects that hold no files.
                    .filter(|o| !at_root || o.storage)
                    .map(|o| o.object)
                    .collect())
            })
        })
    }

    fn stat(&self, device: &str, path: &str) -> RemoteResult<Object> {
        let (device, path) = (device.to_owned(), path.to_owned());
        self.run(move |state| {
            state.on(&device, |open| {
                let names = segments(&path);
                let Some((name, parent)) = names.split_last() else {
                    return Ok(Object {
                        name: String::new(),
                        is_folder: true,
                        size: 0,
                        modified: None,
                    });
                };
                let parent_path = format!("/{}", parent.join("/"));
                let parent_id = open.resolve(&parent_path)?;
                open.children(&parent_id, &parent_path)?
                    .into_iter()
                    .find(|o| o.object.name == *name)
                    .map(|o| o.object)
                    .ok_or(RemoteError::NotFound)
            })
        })
    }

    fn thumbnail(&self, device: &str, path: &str) -> RemoteResult<Option<Vec<u8>>> {
        let (device, path) = (device.to_owned(), path.to_owned());
        self.run(move |state| {
            state.on(&device, |open| {
                let id = open.resolve(&path)?;
                let mut picture = Vec::new();
                let read = open.stream(
                    &id,
                    &WPD_RESOURCE_THUMBNAIL,
                    MAX_THUMBNAIL,
                    &mut |mut chunk| {
                        picture.append(&mut chunk);
                        true
                    },
                );
                match read {
                    Ok(()) => Ok((!picture.is_empty()).then_some(picture)),
                    // The device says in its own ways that a file has none.
                    Err(RemoteError::Server(_) | RemoteError::NotFound) => Ok(None),
                    Err(err) => Err(err),
                }
            })
        })
    }

    fn read(
        &self,
        device: &str,
        path: &str,
        out: &mut dyn Write,
        max: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<u64> {
        // The WPD thread reads and hands chunks over; dropping the receiver (cancel, timeout)
        // stops it at its next chunk.
        let (tx, rx) = flume::bounded::<RemoteResult<Vec<u8>>>(4);
        let (device, path) = (device.to_owned(), path.to_owned());
        let sent = self.jobs.send(Box::new(move |state| {
            let streamed = state.on(&device, |open| {
                let id = open.resolve(&path)?;
                open.stream(&id, &WPD_RESOURCE_DEFAULT, max, &mut |chunk| {
                    tx.send(Ok(chunk)).is_ok()
                })
            });
            if let Err(err) = streamed {
                let _ = tx.send(Err(err));
            }
        }));
        if sent.is_err() {
            return Err(RemoteError::DeviceGone);
        }
        let mut copied = 0u64;
        loop {
            if sink.cancelled() {
                return Err(RemoteError::Cancelled);
            }
            match rx.recv_timeout(CHUNK_TIMEOUT) {
                Ok(Ok(chunk)) => {
                    out.write_all(&chunk)?;
                    copied += chunk.len() as u64;
                    sink.add_bytes(chunk.len() as u64);
                }
                Ok(Err(err)) => return Err(err),
                Err(flume::RecvTimeoutError::Disconnected) => return Ok(copied),
                Err(flume::RecvTimeoutError::Timeout) => return Err(RemoteError::Timeout),
            }
        }
    }

    fn mkdir(&self, device: &str, path: &str) -> RemoteResult<()> {
        let (device, path) = (device.to_owned(), path.to_owned());
        self.run(move |state| state.on(&device, |open| open.mkdir(&path)))
    }

    fn create_file(
        &self,
        device: &str,
        path: &str,
        data: &mut dyn Read,
        len: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<()> {
        // The WPD thread makes the object and writes the chunks; this thread reads them off the
        // local file, so a big video is never held in memory.
        let (chunks, incoming) = flume::bounded::<Option<Vec<u8>>>(2);
        let (ready, started) = flume::bounded::<Result<u32, ()>>(1);
        let (done, finished) = flume::bounded::<RemoteResult<()>>(1);
        let (progress, moved) = flume::unbounded::<u64>();
        let (device, path) = (device.to_owned(), path.to_owned());
        let sent = self.jobs.send(Box::new(move |state| {
            let outcome = state.on(&device, |open| {
                open.write(&path, len, &incoming, &ready, &progress)
            });
            if outcome.is_err() {
                // The caller is waiting for the object to be there; tell it why it isn't.
                let _ = ready.try_send(Err(()));
            }
            let _ = done.send(outcome);
        }));
        if sent.is_err() {
            return Err(RemoteError::DeviceGone);
        }
        let size = match started.recv_timeout(STEP_TIMEOUT) {
            Ok(Ok(size)) => usize::try_from(size).unwrap_or(64 * 1024),
            Ok(Err(())) => {
                return finished
                    .recv_timeout(STEP_TIMEOUT)
                    .unwrap_or(Err(RemoteError::Timeout));
            }
            Err(_) => return Err(RemoteError::Timeout),
        };
        let result = (|| {
            let mut left = len;
            let mut buf = vec![0u8; size];
            while left > 0 {
                drain(&moved, sink);
                if sink.cancelled() {
                    return Err(RemoteError::Cancelled);
                }
                let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
                let n = data.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(RemoteError::Local(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "the file ended early",
                    )));
                }
                match chunks.send_timeout(Some(buf[..n].to_vec()), CHUNK_TIMEOUT) {
                    Ok(()) => left -= n as u64,
                    Err(flume::SendTimeoutError::Timeout(_)) => return Err(RemoteError::Timeout),
                    Err(flume::SendTimeoutError::Disconnected(_)) => {
                        return finished
                            .recv_timeout(CHUNK_TIMEOUT)
                            .unwrap_or(Err(RemoteError::Lost));
                    }
                }
            }
            match chunks.send_timeout(None, CHUNK_TIMEOUT) {
                Ok(()) => {}
                Err(flume::SendTimeoutError::Timeout(_)) => return Err(RemoteError::Timeout),
                Err(flume::SendTimeoutError::Disconnected(_)) => {
                    return finished
                        .recv_timeout(CHUNK_TIMEOUT)
                        .unwrap_or(Err(RemoteError::Lost));
                }
            }
            finished
                .recv_timeout(STEP_TIMEOUT)
                .unwrap_or(Err(RemoteError::Timeout))
        })();
        drain(&moved, sink);
        result
    }

    fn delete(&self, device: &str, path: &str) -> RemoteResult<()> {
        let (device, path) = (device.to_owned(), path.to_owned());
        self.run_for(WRITE_TIMEOUT, move |state| {
            state.on(&device, |open| open.delete(&path))
        })
    }

    fn rename(&self, device: &str, from: &str, to: &str) -> RemoteResult<()> {
        let (device, from, to) = (device.to_owned(), from.to_owned(), to.to_owned());
        self.run(move |state| state.on(&device, |open| open.rename(&from, &to)))
    }
}

/// Hands writes the device reported to the sink; called on the uploading thread.
fn drain(progress: &flume::Receiver<u64>, sink: &dyn TransferSink) {
    for n in progress.try_iter() {
        sink.add_bytes(n);
    }
}

/// What lives on the WPD thread.
#[derive(Default)]
struct State {
    manager: Option<IPortableDeviceManager>,
    /// Device key -> PnP id, from the last device list.
    ids: HashMap<String, String>,
    /// Opened devices by key.
    open: HashMap<String, Open>,
}

impl State {
    fn manager(&mut self) -> RemoteResult<IPortableDeviceManager> {
        if let Some(manager) = &self.manager {
            return Ok(manager.clone());
        }
        // SAFETY: plain COM activation on this MTA thread.
        let manager: IPortableDeviceManager =
            unsafe { CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER) }
                .map_err(wpd_error)?;
        self.manager = Some(manager.clone());
        Ok(manager)
    }

    fn devices(&mut self) -> RemoteResult<Vec<Device>> {
        let manager = self.manager()?;
        let mut ids = Vec::new();
        // The two-call pattern: count, then that many ids, each freed after copying.
        // SAFETY: a COM call on the WPD thread.
        unsafe { manager.RefreshDeviceList() }.map_err(wpd_error)?;
        let mut count = 0u32;
        // SAFETY: a null buffer only asks for the count, written to a valid out pointer.
        unsafe { manager.GetDevices(std::ptr::null_mut(), &raw mut count) }.map_err(wpd_error)?;
        let mut raw = vec![PWSTR::null(); count as usize];
        // SAFETY: `raw` has room for `count` ids; the out pointer is valid.
        unsafe { manager.GetDevices(raw.as_mut_ptr(), &raw mut count) }.map_err(wpd_error)?;
        for id in raw.into_iter().take(count as usize) {
            // SAFETY: each id is a NUL-terminated string the call allocated.
            if let Ok(text) = unsafe { id.to_string() } {
                ids.push(text);
            }
            // SAFETY: the id was allocated with CoTaskMemAlloc for this caller and is not used
            // after this.
            unsafe { CoTaskMemFree(Some(id.0.cast_const().cast())) };
        }
        let mut out = Vec::new();
        self.ids.clear();
        for id in ids {
            // Disk volumes WPD also lists are drives, shown under This PC already (#437).
            if !is_portable(&DeviceInfo { pnp_id: id.clone() }) {
                continue;
            }
            let name = friendly_name(&manager, &id).unwrap_or_else(|| id.clone());
            let key = device_key(&name, &id);
            self.ids.insert(key.clone(), id);
            out.push(Device { key, name });
        }
        // Devices gone since are closed.
        self.open.retain(|key, _| out.iter().any(|d| d.key == *key));
        Ok(out)
    }

    /// Runs `f` on the opened device `key`, opening it first; a device that went away is
    /// forgotten so the next request opens it afresh.
    fn on<T>(
        &mut self,
        key: &str,
        f: impl FnOnce(&mut Open) -> RemoteResult<T>,
    ) -> RemoteResult<T> {
        if !self.open.contains_key(key) {
            if !self.ids.contains_key(key) {
                self.devices()?;
            }
            let id = self.ids.get(key).ok_or(RemoteError::DeviceGone)?.clone();
            let opened = Open::new(&id)?;
            self.open.insert(key.to_owned(), opened);
        }
        let open = self.open.get_mut(key).ok_or(RemoteError::DeviceGone)?;
        let result = f(open);
        if matches!(result, Err(RemoteError::DeviceGone)) {
            self.open.remove(key);
        }
        result
    }
}

fn friendly_name(manager: &IPortableDeviceManager, id: &str) -> Option<String> {
    let id = wide(id);
    let mut len = 0u32;
    // The two-call pattern: the length, then a buffer of the size asked for.
    // SAFETY: id is NUL-terminated and outlives the call; a null buffer only asks for the length.
    unsafe { manager.GetDeviceFriendlyName(PCWSTR(id.as_ptr()), PWSTR::null(), &raw mut len) }
        .ok()?;
    let mut buf = vec![0u16; len as usize + 1];
    // SAFETY: id is NUL-terminated and outlives the call; buf has room for `len` characters.
    unsafe {
        manager.GetDeviceFriendlyName(PCWSTR(id.as_ptr()), PWSTR(buf.as_mut_ptr()), &raw mut len)
    }
    .ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let name = String::from_utf16_lossy(&buf[..end]);
    (!name.trim().is_empty()).then(|| name.trim().to_owned())
}

/// A child object as listed.
struct Child {
    id: String,
    object: Object,
    /// A storage (what the device root holds).
    storage: bool,
}

/// An opened device.
struct Open {
    device: IPortableDevice,
    content: IPortableDeviceContent,
    properties: IPortableDeviceProperties,
    keys: IPortableDeviceKeyCollection,
    /// Whether a folder's properties are asked for at once ([`bulk`]); not once that failed.
    bulk: bool,
    /// Object ids by path, learnt while listing.
    ids: HashMap<String, String>,
    /// Folders whose children are all in `ids` and `known`.
    listed: HashSet<String>,
    /// Lowercased paths of the children known to be there, for case-insensitive checks.
    known: HashSet<String>,
}

impl Open {
    fn new(pnp_id: &str) -> RemoteResult<Self> {
        let id = wide(pnp_id);
        // SAFETY: plain COM activation on the WPD thread.
        let device: IPortableDevice =
            unsafe { CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER) }
                .map_err(wpd_error)?;
        // SAFETY: plain COM activation on the WPD thread.
        let client: IPortableDeviceValues =
            unsafe { CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER) }
                .map_err(wpd_error)?;
        // SAFETY: a COM call on the WPD thread; the key and the string are static.
        unsafe { client.SetStringValue(&WPD_CLIENT_NAME, windows::core::w!("Arke")) }
            .map_err(wpd_error)?;
        // SAFETY: a COM call on the WPD thread; id is NUL-terminated and outlives it.
        unsafe { device.Open(PCWSTR(id.as_ptr()), &client) }.map_err(wpd_error)?;
        // SAFETY: a COM call on the WPD thread.
        let content = unsafe { device.Content() }.map_err(wpd_error)?;
        // SAFETY: a COM call on the WPD thread.
        let properties = unsafe { content.Properties() }.map_err(wpd_error)?;
        // SAFETY: plain COM activation on the WPD thread.
        let keys: IPortableDeviceKeyCollection =
            unsafe { CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER) }
                .map_err(wpd_error)?;
        for key in [
            WPD_OBJECT_ID,
            WPD_OBJECT_ORIGINAL_FILE_NAME,
            WPD_OBJECT_NAME,
            WPD_OBJECT_CONTENT_TYPE,
            WPD_OBJECT_SIZE,
            WPD_OBJECT_DATE_MODIFIED,
            WPD_FUNCTIONAL_OBJECT_CATEGORY,
        ] {
            // SAFETY: a COM call on the WPD thread; key outlives it.
            unsafe { keys.Add(&raw const key) }.map_err(wpd_error)?;
        }
        // SAFETY: a static NUL-terminated string.
        let root = unsafe { WPD_DEVICE_OBJECT_ID.to_string() }.unwrap_or_default();
        log::info!("portable device opened");
        Ok(Self {
            device,
            content,
            properties,
            keys,
            bulk: true,
            ids: HashMap::from([("/".to_owned(), root)]),
            listed: HashSet::new(),
            known: HashSet::new(),
        })
    }

    /// The object id at `path`, listing the folders above it that weren't listed yet.
    fn resolve(&mut self, path: &str) -> RemoteResult<String> {
        let names = segments(path);
        let mut at = "/".to_owned();
        let mut id = self.ids.get(&at).cloned().ok_or(RemoteError::NotFound)?;
        for name in names {
            let next = if at == "/" {
                format!("/{name}")
            } else {
                format!("{at}/{name}")
            };
            if !self.ids.contains_key(&next) {
                self.children(&id, &at)?;
            }
            id = self.ids.get(&next).cloned().ok_or(RemoteError::NotFound)?;
            at = next;
        }
        Ok(id)
    }

    /// The children of the object `parent` (at `path`), remembering their ids.
    fn children(&mut self, parent: &str, path: &str) -> RemoteResult<Vec<Child>> {
        let started = Instant::now();
        let parent_w = wide(parent);
        let mut ids = Vec::new();
        // SAFETY: a COM call on the WPD thread; parent_w is NUL-terminated and outlives it.
        let objects = unsafe { self.content.EnumObjects(0, PCWSTR(parent_w.as_ptr()), None) }
            .map_err(wpd_error)?;
        loop {
            let mut batch = [PWSTR::null(); BATCH];
            let mut fetched = 0u32;
            // SAFETY: a COM call on the WPD thread; batch has room for BATCH ids.
            let hr = unsafe { objects.Next(&mut batch, &raw mut fetched) };
            for id in batch.iter().take(fetched as usize) {
                // SAFETY: each id is a NUL-terminated string the call allocated.
                if let Ok(text) = unsafe { id.to_string() } {
                    ids.push(text);
                }
                // SAFETY: the id was allocated with CoTaskMemAlloc for this caller and is not
                // used after this.
                unsafe { CoTaskMemFree(Some(id.0.cast_const().cast())) };
            }
            hr.ok().map_err(wpd_error)?;
            if (fetched as usize) < BATCH {
                break;
            }
        }
        let enumerated = started.elapsed();
        let mut bulk = if self.bulk && ids.len() >= bulk::WORTH_IT {
            bulk::children(&self.properties, &self.keys, parent).unwrap_or_else(|| {
                // Not asked again on this device.
                self.bulk = false;
                HashMap::new()
            })
        } else {
            HashMap::new()
        };
        let (count, at_once) = (ids.len(), bulk.len());
        let mut out = Vec::with_capacity(count);
        for id in ids {
            let child = match bulk.remove(&id) {
                Some(child) => child,
                None => match self.child(&id)? {
                    Some(child) => child,
                    None => continue,
                },
            };
            let full = if path == "/" {
                format!("/{}", child.object.name)
            } else {
                format!("{path}/{}", child.object.name)
            };
            // Two objects of one name (MTP allows it): the first one is the one shown.
            self.known.insert(full.to_lowercase());
            self.ids.entry(full).or_insert_with(|| child.id.clone());
            out.push(child);
        }
        if count >= bulk::WORTH_IT {
            // Timings and counts only, so a report of a slow phone says which part was slow.
            log::info!(
                "portable device: {count} objects listed in {} ms (ids {} ms, {at_once} at once)",
                started.elapsed().as_millis(),
                enumerated.as_millis()
            );
        }
        // Everything this folder holds is known now, so new names need no second listing.
        self.listed.insert(path.to_owned());
        Ok(out)
    }

    /// One object's properties; `None` for what isn't a file, folder or storage.
    fn child(&self, id: &str) -> RemoteResult<Option<Child>> {
        let id_w = wide(id);
        // SAFETY: a COM call on the WPD thread; id_w is NUL-terminated and outlives it.
        let values = unsafe { self.properties.GetValues(PCWSTR(id_w.as_ptr()), &self.keys) }
            .map_err(wpd_error)?;
        Ok(child_from(id, &values))
    }

    /// Reads the object `id` (or another `resource` of it, its thumbnail) and hands it to `chunk`
    /// piece by piece, at most `max` bytes; stops when `chunk` returns `false`.
    fn stream(
        &self,
        id: &str,
        resource: &PROPERTYKEY,
        max: u64,
        chunk: &mut dyn FnMut(Vec<u8>) -> bool,
    ) -> RemoteResult<()> {
        let id_w = wide(id);
        // SAFETY: a COM call on the WPD thread.
        let resources = unsafe { self.content.Transfer() }.map_err(wpd_error)?;
        let mut optimal = 0u32;
        let mut stream: Option<IStream> = None;
        // SAFETY: a COM call on the WPD thread; id_w is NUL-terminated and outlives it, and the
        // out pointers are valid.
        unsafe {
            resources.GetStream(
                PCWSTR(id_w.as_ptr()),
                resource,
                STGM_READ.0,
                &raw mut optimal,
                &raw mut stream,
            )
        }
        .map_err(wpd_error)?;
        let stream = stream.ok_or(RemoteError::NotFound)?;
        let size = (optimal as usize).clamp(64 * 1024, 1024 * 1024);
        let mut left = max;
        while left > 0 {
            let mut buf = vec![0u8; size.min(usize::try_from(left).unwrap_or(size))];
            let mut read = 0u32;
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: a COM call on the WPD thread into a buffer of `len` bytes.
            unsafe { stream.Read(buf.as_mut_ptr().cast(), len, Some(&raw mut read)) }
                .ok()
                .map_err(wpd_error)?;
            if read == 0 {
                break;
            }
            buf.truncate(read as usize);
            left -= u64::from(read);
            if !chunk(buf) {
                return Err(RemoteError::Cancelled);
            }
        }
        Ok(())
    }

    /// Creates the folder at `path`, which must not be there yet.
    fn mkdir(&mut self, path: &str) -> RemoteResult<()> {
        let Some((name, parent_path)) = split_name(path) else {
            return Err(RemoteError::Server("the device root has no name".into()));
        };
        if parent_path == "/" {
            // The device root holds storages; files go into one of them.
            return Err(RemoteError::Denied);
        }
        let parent_id = self.resolve(&parent_path)?;
        if self.has_child(&parent_id, &parent_path, name)? {
            return Err(RemoteError::Exists);
        }
        let values = object_values(&parent_id, name, true, 0)?;
        let mut created = PWSTR::null();
        // SAFETY: a COM call on the WPD thread; `values` lives through it, and the out pointer
        // is valid.
        let made = unsafe {
            self.content
                .CreateObjectWithPropertiesOnly(&values, &raw mut created)
        };
        let id = take_string(created);
        made.map_err(wpd_error)?;
        if !id.is_empty() {
            self.ids.insert(path.to_owned(), id);
        }
        self.known.insert(path.to_lowercase());
        Ok(())
    }

    /// Creates the file at `path` and writes `len` bytes from `chunks` into it; `ready` gets the
    /// buffer size the device wants, or `Err` when the object can't be made (the reason comes
    /// back with the operation).
    fn write(
        &mut self,
        path: &str,
        len: u64,
        chunks: &flume::Receiver<Option<Vec<u8>>>,
        ready: &flume::Sender<Result<u32, ()>>,
        progress: &flume::Sender<u64>,
    ) -> RemoteResult<()> {
        let (size, stream) = match self.start_write(path, len) {
            Ok(started) => started,
            Err(err) => {
                let _ = ready.send(Err(()));
                return Err(err);
            }
        };
        if ready.send(Ok(size)).is_err() {
            // The caller timed out or was cancelled before the object was made.
            abort(&stream);
            return Err(RemoteError::Cancelled);
        }
        let result = loop {
            match chunks.recv() {
                Ok(Some(buf)) => {
                    if let Err(err) = write_all(&stream, &buf) {
                        break Err(err);
                    }
                    let _ = progress.send(buf.len() as u64);
                }
                // Off the device's stream, then no more bytes: commit it.
                Ok(None) => break Ok(()),
                // The uploading side gave up (cancel, timeout, error).
                Err(_) => break Err(RemoteError::Cancelled),
            }
        };
        match result {
            Ok(()) => {
                // SAFETY: a COM call on the WPD thread.
                match unsafe { stream.Commit(STGC_DEFAULT) } {
                    Ok(()) => {
                        // The object exists only now; its id is for the cache, not for the copy.
                        if let Some(id) = committed_id(&stream) {
                            self.ids.insert(path.to_owned(), id);
                        }
                        self.known.insert(path.to_lowercase());
                        Ok(())
                    }
                    Err(err) => {
                        abort(&stream);
                        Err(wpd_error(err))
                    }
                }
            }
            Err(err) => {
                abort(&stream);
                Err(err)
            }
        }
    }

    /// Makes the object for [`Self::write`] and hands back its stream and the buffer size the
    /// device asked for.
    fn start_write(&mut self, path: &str, len: u64) -> RemoteResult<(u32, IStream)> {
        let Some((name, parent_path)) = split_name(path) else {
            return Err(RemoteError::Server("the device root has no name".into()));
        };
        if parent_path == "/" {
            // The device root holds storages; files go into one of them.
            return Err(RemoteError::Denied);
        }
        let parent_id = self.resolve(&parent_path)?;
        if self.has_child(&parent_id, &parent_path, name)? {
            return Err(RemoteError::Exists);
        }
        let values = object_values(&parent_id, name, false, len)?;
        let mut stream: Option<IStream> = None;
        let mut optimal = 0u32;
        let mut cookie = PWSTR::null();
        // SAFETY: a COM call on the WPD thread; the values and out pointers live through it.
        let created = unsafe {
            self.content.CreateObjectWithPropertiesAndData(
                &values,
                &raw mut stream,
                &raw mut optimal,
                &raw mut cookie,
            )
        };
        free_string(cookie);
        created.map_err(wpd_error)?;
        let stream = stream.ok_or(RemoteError::DeviceGone)?;
        let size = (optimal as usize).clamp(64 * 1024, 1024 * 1024);
        Ok((u32::try_from(size).unwrap_or(1024 * 1024), stream))
    }

    /// Deletes the item at `path`, a folder with everything in it.
    fn delete(&mut self, path: &str) -> RemoteResult<()> {
        let Some((name, parent_path)) = split_name(path) else {
            return Err(RemoteError::Server("the device root has no name".into()));
        };
        let parent_id = self.resolve(&parent_path)?;
        let child = self
            .children(&parent_id, &parent_path)?
            .into_iter()
            .find(|c| same_name(&c.object.name, name))
            .ok_or(RemoteError::NotFound)?;
        if child.storage {
            // A storage is the phone's disk, never something to delete.
            return Err(RemoteError::Denied);
        }
        let ids = Self::collection(&child.id)?;
        let mut results = None;
        // SAFETY: a COM call on the WPD thread; the collection and out pointer live through it.
        unsafe {
            self.content.Delete(
                PORTABLE_DEVICE_DELETE_WITH_RECURSION.0 as u32,
                &ids,
                &raw mut results,
            )
        }
        .map_err(wpd_error)?;
        check_results(results)?;
        self.forget(path);
        Ok(())
    }

    /// Moves and/or renames `from` to `to`; nothing is written over.
    fn rename(&mut self, from: &str, to: &str) -> RemoteResult<()> {
        let Some((from_name, from_parent)) = split_name(from) else {
            return Err(RemoteError::Server("the device root has no name".into()));
        };
        let Some((to_name, to_parent)) = split_name(to) else {
            return Err(RemoteError::Server("the device root has no name".into()));
        };
        if to_parent == "/" {
            // The device root holds storages; items move within one of them.
            return Err(RemoteError::Denied);
        }
        if to.starts_with(&format!("{}/", from.trim_end_matches('/'))) {
            // A folder can't go inside itself.
            return Err(RemoteError::Denied);
        }
        let from_id = self.resolve(from)?;
        if self.child(&from_id)?.is_some_and(|c| c.storage) {
            return Err(RemoteError::Denied);
        }
        let (to_parent_id, moves) = if from_parent == to_parent {
            (self.resolve(&from_parent)?, false)
        } else {
            (self.resolve(&to_parent)?, true)
        };
        if let Some(existing) = self
            .children(&to_parent_id, &to_parent)?
            .into_iter()
            .find(|c| same_name(&c.object.name, to_name))
            && existing.id != from_id
        {
            return Err(RemoteError::Exists);
        }
        if moves {
            let ids = Self::collection(&from_id)?;
            let dest = wide(&to_parent_id);
            let mut results = None;
            // SAFETY: a COM call on the WPD thread; the strings and out pointer live through it.
            unsafe {
                self.content
                    .Move(&ids, PCWSTR(dest.as_ptr()), &raw mut results)
            }
            .map_err(wpd_error)?;
            check_results(results)?;
        }
        if from_name != to_name {
            let values = rename_values(to_name)?;
            let id = wide(&from_id);
            // SAFETY: a COM call on the WPD thread; the strings and values live through it.
            let results = unsafe { self.properties.SetValues(PCWSTR(id.as_ptr()), &values) }
                .map_err(wpd_error)?;
            // S_FALSE says the property didn't take, with the reason in the results.
            // SAFETY: a COM call on the WPD thread.
            if let Ok(code) = unsafe { results.GetErrorValue(&WPD_OBJECT_ORIGINAL_FILE_NAME) }
                && code.is_err()
            {
                return Err(wpd_error(code.into()));
            }
        }
        // Every path below a moved folder changed with it.
        self.ids.retain(|path, _| path == "/");
        self.listed.clear();
        self.known.clear();
        Ok(())
    }

    /// Whether `parent` has a child called `name`, whatever its case.
    fn has_child(&mut self, parent_id: &str, parent_path: &str, name: &str) -> RemoteResult<bool> {
        if !self.listed.contains(parent_path) {
            self.children(parent_id, parent_path)?;
        }
        let full = if parent_path == "/" {
            format!("/{name}")
        } else {
            format!("{parent_path}/{name}")
        };
        Ok(self.known.contains(&full.to_lowercase()))
    }

    /// A one-item collection for the calls that take object ids.
    fn collection(id: &str) -> RemoteResult<IPortableDevicePropVariantCollection> {
        // SAFETY: plain COM activation on the WPD thread.
        let ids: IPortableDevicePropVariantCollection =
            unsafe { CoCreateInstance(&CLSID_PROP_VARIANT_COLLECTION, None, CLSCTX_INPROC_SERVER) }
                .map_err(wpd_error)?;
        // A PROPVARIANT's string belongs to OLE, not to Rust: a Rust buffer freed by
        // `PropVariantClear` would corrupt the heap.
        let text = wide(id);
        let bytes = text.len() * size_of::<u16>();
        // SAFETY: a plain allocation of `bytes` bytes, as OLE asks for.
        let raw = unsafe { CoTaskMemAlloc(bytes) }.cast::<u16>();
        if raw.is_null() {
            return Err(RemoteError::Local(std::io::Error::other(
                "no memory for the object id",
            )));
        }
        // SAFETY: `raw` has room for `text.len()` units, and the buffers don't overlap.
        unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), raw, text.len()) };
        let mut value = PROPVARIANT::default();
        // SAFETY: `value` is zeroed by `default`, so the union holds the tagged value.
        let tagged = unsafe { &mut value.Anonymous.Anonymous };
        tagged.vt = VT_LPWSTR;
        // Writing a union field is safe; `vt` says it is the string `raw`.
        tagged.Anonymous.pwszVal = PWSTR(raw);
        // SAFETY: a COM call on the WPD thread; the value lives through it.
        unsafe { ids.Add(&raw const value) }.map_err(wpd_error)?;
        // SAFETY: `value` is the local copy `Add` copied, with a string from CoTaskMemAlloc;
        // it is freed once here and never used again.
        let _ = unsafe { PropVariantClear(&raw mut value) };
        Ok(ids)
    }

    /// Forgets `path` and everything under it.
    fn forget(&mut self, path: &str) {
        let prefix = format!("{path}/");
        self.ids
            .retain(|known, _| known != path && !known.starts_with(&prefix));
        let lower = path.to_lowercase();
        let lower_prefix = format!("{lower}/");
        self.known
            .retain(|known| known != &lower && !known.starts_with(&lower_prefix));
        self.listed
            .retain(|listed| listed != path && !listed.starts_with(&prefix));
    }
}

/// The values a new folder or file is made with.
fn object_values(
    parent_id: &str,
    name: &str,
    folder: bool,
    size: u64,
) -> RemoteResult<IPortableDeviceValues> {
    // SAFETY: plain COM activation on the WPD thread.
    let values: IPortableDeviceValues =
        unsafe { CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER) }
            .map_err(wpd_error)?;
    let parent = wide(parent_id);
    let name_w = wide(name);
    // SAFETY: a COM call on the WPD thread; the string lives through it.
    unsafe { values.SetStringValue(&WPD_OBJECT_PARENT_ID, PCWSTR(parent.as_ptr())) }
        .map_err(wpd_error)?;
    // SAFETY: a COM call on the WPD thread; the string lives through it.
    unsafe { values.SetStringValue(&WPD_OBJECT_NAME, PCWSTR(name_w.as_ptr())) }
        .map_err(wpd_error)?;
    // SAFETY: a COM call on the WPD thread; the string lives through it.
    unsafe { values.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, PCWSTR(name_w.as_ptr())) }
        .map_err(wpd_error)?;
    let kind = if folder {
        WPD_CONTENT_TYPE_FOLDER
    } else {
        WPD_CONTENT_TYPE_GENERIC_FILE
    };
    // SAFETY: a COM call on the WPD thread; `kind` lives through it.
    unsafe { values.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &raw const kind) }.map_err(wpd_error)?;
    if folder {
        // A folder holds no data of its own.
        let format = WPD_OBJECT_FORMAT_PROPERTIES_ONLY;
        // SAFETY: a COM call on the WPD thread; `format` lives through it.
        unsafe { values.SetGuidValue(&WPD_OBJECT_FORMAT, &raw const format) }.map_err(wpd_error)?;
    } else {
        // SAFETY: a COM call on the WPD thread.
        unsafe { values.SetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE, size) }
            .map_err(wpd_error)?;
    }
    Ok(values)
}

/// The values that rename an object.
fn rename_values(name: &str) -> RemoteResult<IPortableDeviceValues> {
    // SAFETY: plain COM activation on the WPD thread.
    let values: IPortableDeviceValues =
        unsafe { CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER) }
            .map_err(wpd_error)?;
    let name_w = wide(name);
    // SAFETY: a COM call on the WPD thread; the string lives through it.
    unsafe { values.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, PCWSTR(name_w.as_ptr())) }
        .map_err(wpd_error)?;
    Ok(values)
}

/// Abandons a transfer; the object is only made on the device by `Commit`.
fn abort(stream: &IStream) {
    // SAFETY: a COM call on the WPD thread.
    let _ = unsafe { stream.Revert() };
}

/// The id of an object just committed, when the device hands one over.
fn committed_id(stream: &IStream) -> Option<String> {
    let data = stream.cast::<IPortableDeviceDataStream>().ok()?;
    // SAFETY: a COM call on the WPD thread.
    let raw = unsafe { data.GetObjectID() }.ok()?;
    Some(take_string(raw))
}

/// Writes all of `buf` to the object's stream.
fn write_all(stream: &IStream, mut buf: &[u8]) -> RemoteResult<()> {
    while !buf.is_empty() {
        let mut written = 0u32;
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: a COM call on the WPD thread into `buf`, of `len` bytes.
        unsafe { stream.Write(buf.as_ptr().cast(), len, Some(&raw mut written)) }
            .ok()
            .map_err(wpd_error)?;
        if written == 0 {
            return Err(RemoteError::Lost);
        }
        let n = usize::try_from(written).unwrap_or(buf.len()).min(buf.len());
        buf = &buf[n..];
    }
    Ok(())
}

/// Frees a string WPD allocated for this caller.
fn free_string(text: PWSTR) {
    if !text.is_null() {
        // SAFETY: the string was allocated with CoTaskMemAlloc for this caller and isn't used
        // after this.
        unsafe { CoTaskMemFree(Some(text.0.cast_const().cast())) };
    }
}

/// Takes a string WPD allocated for this caller and frees it.
fn take_string(text: PWSTR) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: WPD allocated a NUL-terminated string.
    let value = unsafe { text.to_string() }.unwrap_or_default();
    free_string(text);
    value
}

/// Reads the per-object results of a Delete or Move call: an object that failed says why.
fn check_results(results: Option<IPortableDevicePropVariantCollection>) -> RemoteResult<()> {
    let Some(results) = results else {
        return Ok(());
    };
    let mut count = 0u32;
    // SAFETY: a COM call on the WPD thread, into a valid out pointer.
    unsafe { results.GetCount(&raw mut count) }.map_err(wpd_error)?;
    for index in 0..count {
        let mut value = PROPVARIANT::default();
        // SAFETY: a COM call on the WPD thread, into a valid out pointer.
        unsafe { results.GetAt(index, &raw mut value) }.map_err(wpd_error)?;
        // SAFETY: every PROPVARIANT the call returns is the tagged variant.
        let tagged = unsafe { &value.Anonymous.Anonymous };
        let code = if tagged.vt == VT_ERROR {
            // SAFETY: a VT_ERROR value holds the error code.
            Some(unsafe { tagged.Anonymous.scode })
        } else {
            None
        };
        // SAFETY: `value` is the PROPVARIANT the call filled in, cleared once.
        let _ = unsafe { PropVariantClear(&raw mut value) };
        if let Some(code) = code
            && code < 0
        {
            return Err(wpd_error(windows::core::Error::from(HRESULT(code))));
        }
    }
    Ok(())
}

/// Whether two names are the same to the user, whatever their case.
fn same_name(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

impl Drop for Open {
    fn drop(&mut self) {
        // Ignored: the device is let go of either way, and nothing is left to do.
        // SAFETY: closes the device this struct opened.
        let _ = unsafe { self.device.Close() };
    }
}

/// A string among an object's properties, `None` when missing or empty.
fn text_value(values: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: a COM call on the thread that got the values.
    let raw = unsafe { values.GetStringValue(key) }.ok()?;
    // SAFETY: a NUL-terminated string the call allocated.
    let text = unsafe { raw.to_string() }.ok();
    // SAFETY: the string was allocated with CoTaskMemAlloc for this caller and is not used after
    // this.
    unsafe { CoTaskMemFree(Some(raw.0.cast_const().cast())) };
    text.filter(|t| !t.is_empty())
}

/// The object `id` with these properties; `None` for what isn't a file, folder or storage.
fn child_from(id: &str, values: &IPortableDeviceValues) -> Option<Child> {
    // SAFETY: a COM call on the thread that got the values.
    let kind: GUID = unsafe { values.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) }.unwrap_or_default();
    let functional = kind == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT;
    let storage = functional && {
        // SAFETY: a COM call on the thread that got the values.
        let category = unsafe { values.GetGuidValue(&WPD_FUNCTIONAL_OBJECT_CATEGORY) };
        category.is_ok_and(|c| c == WPD_FUNCTIONAL_CATEGORY_STORAGE)
    };
    if functional && !storage {
        return None;
    }
    let name = text_value(values, &WPD_OBJECT_ORIGINAL_FILE_NAME)
        .or_else(|| text_value(values, &WPD_OBJECT_NAME))?;
    let is_folder = storage || kind == WPD_CONTENT_TYPE_FOLDER;
    let size = if is_folder {
        0
    } else {
        // SAFETY: a COM call on the thread that got the values.
        unsafe { values.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE) }.unwrap_or(0)
    };
    // SAFETY: a COM call on the thread that got the values.
    let modified = unsafe { values.GetValue(&WPD_OBJECT_DATE_MODIFIED) }
        .ok()
        .and_then(|mut value| {
            // SAFETY: every PROPVARIANT the call returns is the tagged variant.
            let tagged = unsafe { &value.Anonymous.Anonymous };
            let date = (tagged.vt == VT_DATE).then(|| {
                // SAFETY: a VT_DATE value holds a date.
                unsafe { tagged.Anonymous.date }
            });
            // Ignored: the date is copied out already, and nothing is left to do.
            // SAFETY: value is the PROPVARIANT the call filled in, cleared once.
            let _ = unsafe { PropVariantClear(&raw mut value) };
            date.and_then(ole_date)
        });
    Some(Child {
        id: id.to_owned(),
        object: Object {
            name,
            is_folder,
            size,
            modified,
        },
        storage,
    })
}

/// A WPD failure as what the user should know.
fn wpd_error(err: windows::core::Error) -> RemoteError {
    let code = err.code();
    if code == E_ACCESSDENIED {
        RemoteError::Locked
    } else if GONE.contains(&code) {
        RemoteError::DeviceGone
    } else if MISSING.contains(&code) {
        RemoteError::NotFound
    } else if EXISTS.contains(&code) {
        RemoteError::Exists
    } else {
        RemoteError::Server(err.message())
    }
}

/// An OLE date (days since 1899-12-30, local time, as WPD gives dates) as a point in time.
fn ole_date(days: f64) -> Option<SystemTime> {
    if !days.is_finite() || days < 1.0 {
        return None;
    }
    let local = ole_to_systemtime(days)?;
    let mut utc = SYSTEMTIME::default();
    let mut file = FILETIME::default();
    // SAFETY: a plain conversion between stack values.
    unsafe {
        windows::Win32::System::Time::TzSpecificLocalTimeToSystemTime(
            None,
            &raw const local,
            &raw mut utc,
        )
    }
    .ok()?;
    // SAFETY: a plain conversion between stack values.
    unsafe { windows::Win32::System::Time::SystemTimeToFileTime(&raw const utc, &raw mut file) }
        .ok()?;
    let ticks = (u64::from(file.dwHighDateTime) << 32) | u64::from(file.dwLowDateTime);
    // Before 1970 counts as unknown, as it always did.
    arke_core::time::system_time_from_filetime(ticks).filter(|t| *t >= SystemTime::UNIX_EPOCH)
}

/// The calendar date and time an OLE date stands for.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "days and seconds are checked to be positive and in range"
)]
fn ole_to_systemtime(days: f64) -> Option<SYSTEMTIME> {
    let whole = days.floor();
    let seconds = ((days - whole) * 86_400.0).round() as u32;
    // OLE day 0 is 1899-12-30.
    let date = jiff::civil::date(1899, 12, 30)
        .checked_add(jiff::Span::new().try_days(whole as i64).ok()?)
        .ok()?;
    Some(SYSTEMTIME {
        wYear: u16::try_from(date.year()).ok()?,
        wMonth: u16::from(date.month().cast_unsigned()),
        wDay: u16::from(date.day().cast_unsigned()),
        wHour: u16::try_from((seconds / 3600).min(23)).ok()?,
        wMinute: u16::try_from((seconds / 60) % 60).ok()?,
        wSecond: u16::try_from(seconds % 60).ok()?,
        ..SYSTEMTIME::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ole_dates_become_calendar_dates() {
        // 2026-11-23 12:00 local.
        let t = ole_to_systemtime(46_349.5).unwrap();
        assert_eq!(
            (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute),
            (2026, 11, 23, 12, 0)
        );
        let t = ole_to_systemtime(25_569.0).unwrap();
        assert_eq!((t.wYear, t.wMonth, t.wDay), (1970, 1, 1));
        assert!(ole_date(0.0).is_none());
        assert!(ole_date(f64::NAN).is_none());
    }

    #[test]
    fn a_locked_phone_and_a_pulled_cable_say_so() {
        assert!(matches!(
            wpd_error(windows::core::Error::from(E_ACCESSDENIED)),
            RemoteError::Locked
        ));
        assert!(matches!(
            wpd_error(windows::core::Error::from(E_WPD_DEVICE_NOT_OPEN)),
            RemoteError::DeviceGone
        ));
        assert!(matches!(
            wpd_error(windows::core::Error::from(HRESULT(
                0x8007_1392_u32.cast_signed()
            ))),
            RemoteError::Exists
        ));
        assert!(matches!(
            wpd_error(windows::core::Error::from(HRESULT(
                0x8007_10D8_u32.cast_signed()
            ))),
            RemoteError::NotFound
        ));
    }

    #[test]
    fn a_one_item_collection_hands_back_its_id() {
        // SAFETY: first COM call on this test thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let ids = Open::collection("DEVICE").unwrap();
        let mut count = 0u32;
        // SAFETY: a COM call on this test thread, into a valid out pointer.
        unsafe { ids.GetCount(&raw mut count) }.unwrap();
        assert_eq!(count, 1);
        let mut value = PROPVARIANT::default();
        // SAFETY: a COM call on this test thread, into a valid out pointer.
        unsafe { ids.GetAt(0, &raw mut value) }.unwrap();
        // SAFETY: every PROPVARIANT the call returns is the tagged variant.
        let tagged = unsafe { &value.Anonymous.Anonymous };
        assert_eq!(tagged.vt, VT_LPWSTR);
        // SAFETY: a VT_LPWSTR value holds the string pointer.
        let text = unsafe { tagged.Anonymous.pwszVal };
        // SAFETY: the pointer is a NUL-terminated string owned by `value`.
        let text = unsafe { text.to_string() }.unwrap();
        assert_eq!(text, "DEVICE");
        // SAFETY: `value` is the PROPVARIANT the call filled in, cleared once.
        let _ = unsafe { PropVariantClear(&raw mut value) };
    }

    #[test]
    fn failed_delete_results_say_why() {
        // SAFETY: first COM call on this test thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // SAFETY: plain COM activation on this test thread.
        let results: IPortableDevicePropVariantCollection =
            unsafe { CoCreateInstance(&CLSID_PROP_VARIANT_COLLECTION, None, CLSCTX_INPROC_SERVER) }
                .unwrap();
        let mut value = PROPVARIANT::default();
        // SAFETY: `value` is zeroed by `default`, so the union holds the tagged value.
        let tagged = unsafe { &mut value.Anonymous.Anonymous };
        tagged.vt = VT_ERROR;
        tagged.Anonymous.scode = E_ACCESSDENIED.0;
        // SAFETY: a COM call on this test thread; the value lives through it.
        unsafe { results.Add(&raw const value) }.unwrap();
        assert!(matches!(
            check_results(Some(results)),
            Err(RemoteError::Locked)
        ));
    }

    #[test]
    fn names_match_whatever_their_case() {
        assert!(same_name("IMG_0001.JPG", "img_0001.jpg"));
        assert!(same_name("Фото.JPG", "фото.jpg"));
        assert!(!same_name("a.jpg", "b.jpg"));
    }

    /// Lists whatever devices this PC has (none on CI); only checks the calls don't fail.
    #[test]
    fn lists_the_devices_on_this_pc() {
        let wpd = Wpd::new();
        let devices = wpd.devices().unwrap();
        for d in &devices {
            assert!(!d.key.is_empty() && !d.name.is_empty());
        }
    }
}
