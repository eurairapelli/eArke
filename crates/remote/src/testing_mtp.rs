//! A fake phone for tests (#292): devices and their files in memory, behind the same
//! [`Portable`] trait the WPD backend implements, so everything above it is tested without a
//! phone.

#![expect(missing_docs, reason = "test support: a failure should stop the test")]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::time::SystemTime;

use parking_lot::Mutex;

use crate::error::{RemoteError, RemoteResult};
use crate::hub::TransferSink;
use crate::mtp::{Device, Object, Portable, segments, split_name};

/// A file or folder on a fake device.
#[derive(Clone, Debug)]
pub enum Node {
    File(Vec<u8>),
    Folder(BTreeMap<String, Self>),
}

impl Node {
    /// A folder holding `items`.
    pub fn folder<const N: usize>(items: [(&str, Self); N]) -> Self {
        Self::Folder(items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }

    /// A file holding `bytes`.
    pub fn file(bytes: &[u8]) -> Self {
        Self::File(bytes.to_vec())
    }

    fn at(&self, path: &str) -> Option<&Self> {
        let mut node = self;
        for name in segments(path) {
            match node {
                Self::Folder(items) => node = items.get(name)?,
                Self::File(_) => return None,
            }
        }
        Some(node)
    }

    fn at_mut(&mut self, path: &str) -> Option<&mut Self> {
        let mut node = self;
        for name in segments(path) {
            match node {
                Self::Folder(items) => node = items.get_mut(name)?,
                Self::File(_) => return None,
            }
        }
        Some(node)
    }

    fn object(name: &str, node: &Self) -> Object {
        Object {
            name: name.to_owned(),
            is_folder: matches!(node, Self::Folder(_)),
            size: match node {
                Self::File(bytes) => bytes.len() as u64,
                Self::Folder(_) => 0,
            },
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
        }
    }
}

/// The folder at `path`, or why it can't hold anything.
fn folder_at_mut<'a>(
    root: &'a mut Node,
    path: &str,
) -> RemoteResult<&'a mut BTreeMap<String, Node>> {
    match root.at_mut(path) {
        Some(Node::Folder(items)) => Ok(items),
        Some(Node::File(_)) => Err(RemoteError::Server("not a folder".into())),
        None => Err(RemoteError::NotFound),
    }
}

/// The name and folder of `path`, refusing the device root (which holds storages, not files).
fn new_item(path: &str) -> RemoteResult<(&str, String)> {
    match split_name(path) {
        Some((_, parent)) if parent == "/" => Err(RemoteError::Denied),
        Some(item) => Ok(item),
        None => Err(RemoteError::Server("the device root has no name".into())),
    }
}

/// Fake devices: plug them in and out, lock their screens.
#[derive(Default)]
pub struct FakeDevices {
    devices: Mutex<Vec<(Device, Node, bool)>>,
    /// What [`Portable::free_space`] answers, when set.
    free_space: Mutex<Option<u64>>,
}

impl FakeDevices {
    /// Connects a device named `name` with key `key` holding `root` (its storages).
    pub fn plug(&self, key: &str, name: &str, root: Node) {
        self.devices.lock().push((
            Device {
                key: key.to_owned(),
                name: name.to_owned(),
            },
            root,
            false,
        ));
    }

    /// Disconnects the device `key`.
    pub fn unplug(&self, key: &str) {
        self.devices.lock().retain(|(d, _, _)| d.key != key);
    }

    /// Locks or unlocks the device's screen (locked devices refuse access).
    pub fn set_locked(&self, key: &str, locked: bool) {
        for (d, _, l) in self.devices.lock().iter_mut() {
            if d.key == key {
                *l = locked;
            }
        }
    }

    /// What the fake phone says its storage has free (`None`: unknown).
    pub fn set_free_space(&self, bytes: Option<u64>) {
        *self.free_space.lock() = bytes;
    }

    fn with<T>(&self, key: &str, f: impl FnOnce(&Node) -> RemoteResult<T>) -> RemoteResult<T> {
        let (root, locked) = self
            .devices
            .lock()
            .iter()
            .find(|(d, _, _)| d.key == key)
            .map(|(_, root, locked)| (root.clone(), *locked))
            .ok_or(RemoteError::DeviceGone)?;
        if locked {
            return Err(RemoteError::Locked);
        }
        f(&root)
    }

    #[expect(
        clippy::significant_drop_tightening,
        reason = "the device stays locked while its tree is changed"
    )]
    fn with_mut<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Node) -> RemoteResult<T>,
    ) -> RemoteResult<T> {
        let mut devices = self.devices.lock();
        let (_, root, locked) = devices
            .iter_mut()
            .find(|(d, _, _)| d.key == key)
            .ok_or(RemoteError::DeviceGone)?;
        if *locked {
            return Err(RemoteError::Locked);
        }
        f(root)
    }
}

impl Portable for FakeDevices {
    fn devices(&self) -> RemoteResult<Vec<Device>> {
        Ok(self
            .devices
            .lock()
            .iter()
            .map(|(d, _, _)| d.clone())
            .collect())
    }

    fn list(&self, device: &str, path: &str) -> RemoteResult<Vec<Object>> {
        self.with(device, |root| match root.at(path) {
            Some(Node::Folder(items)) => {
                Ok(items.iter().map(|(k, v)| Node::object(k, v)).collect())
            }
            Some(Node::File(_)) => Err(RemoteError::Server("not a folder".into())),
            None => Err(RemoteError::NotFound),
        })
    }

    fn stat(&self, device: &str, path: &str) -> RemoteResult<Object> {
        self.with(device, |root| {
            let node = root.at(path).ok_or(RemoteError::NotFound)?;
            let name = segments(path).last().copied().unwrap_or_default();
            Ok(Node::object(name, node))
        })
    }

    fn free_space(&self, _: &str, _: &str) -> RemoteResult<Option<u64>> {
        Ok(*self.free_space.lock())
    }

    fn read(
        &self,
        device: &str,
        path: &str,
        out: &mut dyn Write,
        max: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<u64> {
        let bytes = self.with(device, |root| match root.at(path) {
            Some(Node::File(bytes)) => Ok(bytes.clone()),
            Some(Node::Folder(_)) => Err(RemoteError::Server("not a file".into())),
            None => Err(RemoteError::NotFound),
        })?;
        let n = bytes.len().min(usize::try_from(max).unwrap_or(usize::MAX));
        for chunk in bytes[..n].chunks(4) {
            if sink.cancelled() {
                return Err(RemoteError::Cancelled);
            }
            out.write_all(chunk)?;
            sink.add_bytes(chunk.len() as u64);
        }
        Ok(n as u64)
    }

    fn mkdir(&self, device: &str, path: &str) -> RemoteResult<()> {
        let (name, parent) = new_item(path)?;
        self.with_mut(device, |root| {
            if root.at(path).is_some() {
                return Err(RemoteError::Exists);
            }
            folder_at_mut(root, &parent)?.insert(name.to_owned(), Node::Folder(BTreeMap::new()));
            Ok(())
        })
    }

    fn create_file(
        &self,
        device: &str,
        path: &str,
        data: &mut dyn Read,
        len: u64,
        sink: &dyn TransferSink,
    ) -> RemoteResult<()> {
        let (name, parent) = new_item(path)?;
        self.with_mut(device, |root| {
            if root.at(path).is_some() {
                return Err(RemoteError::Exists);
            }
            // The folder is checked before the bytes are read, as a device does.
            if !matches!(root.at(&parent), Some(Node::Folder(_))) {
                return match root.at(&parent) {
                    Some(_) => Err(RemoteError::Server("not a folder".into())),
                    None => Err(RemoteError::NotFound),
                };
            }
            let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
            let mut left = len;
            let mut buf = [0u8; 4096];
            while left > 0 {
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
                bytes.extend_from_slice(&buf[..n]);
                sink.add_bytes(n as u64);
                left -= n as u64;
            }
            folder_at_mut(root, &parent)?.insert(name.to_owned(), Node::File(bytes));
            Ok(())
        })
    }

    fn delete(&self, device: &str, path: &str) -> RemoteResult<()> {
        let (name, parent) = new_item(path)?;
        self.with_mut(device, |root| {
            let items = folder_at_mut(root, &parent)?;
            items.remove(name).map(|_| ()).ok_or(RemoteError::NotFound)
        })
    }

    fn rename(&self, device: &str, from: &str, to: &str) -> RemoteResult<()> {
        if from == to {
            return Ok(());
        }
        let (from_name, from_parent) = new_item(from)?;
        let (to_name, to_parent) = new_item(to)?;
        self.with_mut(device, |root| {
            if root.at(to).is_some() {
                return Err(RemoteError::Exists);
            }
            if !matches!(root.at(&to_parent), Some(Node::Folder(_))) {
                return match root.at(&to_parent) {
                    Some(_) => Err(RemoteError::Server("not a folder".into())),
                    None => Err(RemoteError::NotFound),
                };
            }
            let node = folder_at_mut(root, &from_parent)?
                .remove(from_name)
                .ok_or(RemoteError::NotFound)?;
            folder_at_mut(root, &to_parent)?.insert(to_name.to_owned(), node);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use arke_core::fs::Fs as _;
    use arke_core::remote::RemoteUrl;

    use super::*;
    use crate::hub::{NoProgress, Remotes, RemotesConfig};

    struct NoHttp;

    impl crate::dav::Transport for NoHttp {
        fn send(
            &self,
            _: crate::dav::Request<'_>,
            _: &mut dyn Write,
            _: crate::dav::Progress<'_>,
        ) -> RemoteResult<u16> {
            Err(RemoteError::Server("no http".into()))
        }
    }

    fn phone() -> (Arc<FakeDevices>, Arc<Remotes>) {
        let devices = Arc::new(FakeDevices::default());
        devices.plug(
            "pixel-7-3fa2c1",
            "Pixel 7",
            Node::folder([(
                "Internal shared storage",
                Node::folder([(
                    "DCIM",
                    Node::folder([("IMG_0001.jpg", Node::file(b"jpeg bytes"))]),
                )]),
            )]),
        );
        let remotes = Remotes::new(RemotesConfig {
            known_hosts: None,
            cache_dir: std::env::temp_dir().join(format!("arke-mtp-test-{}", std::process::id())),
            secrets: Arc::new(crate::creds::NoSecrets),
            transport: Arc::new(NoHttp),
            portable: Arc::clone(&devices) as Arc<dyn Portable>,
        });
        (devices, remotes)
    }

    fn url(s: &str) -> RemoteUrl {
        RemoteUrl::from_path(Path::new(s)).unwrap()
    }

    /// Browsing and copying off the phone go through the same calls as any remote location.
    #[test]
    fn a_phone_is_browsed_and_read_like_a_remote_folder() {
        let (_, remotes) = phone();
        assert_eq!(remotes.portable_devices().unwrap()[0].name, "Pixel 7");
        let fs = crate::RoutingFs::new(Arc::new(arke_core::RealFs), Arc::clone(&remotes));
        let root: Vec<String> = fs
            .read_dir(Path::new("mtp://pixel-7-3fa2c1"))
            .unwrap()
            .map(|e| e.unwrap().name.to_string())
            .collect();
        assert_eq!(root, ["Internal shared storage"]);
        let photo = url("mtp://pixel-7-3fa2c1/Internal shared storage/DCIM/IMG_0001.jpg");
        let entry = remotes.stat(&photo).unwrap();
        assert_eq!((entry.size, entry.is_dir_like()), (10, false));
        assert_eq!(remotes.read_head(&photo, 4).unwrap(), b"jpeg");
        let tmp_dir = tempfile::tempdir().unwrap();
        let dest = tmp_dir.path().join("copy.jpg");
        remotes.download_file(&photo, &dest, &NoProgress).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"jpeg bytes");
    }

        assert_eq!(names, ["ok.txt"]);
    }

    /// New folders and files, renames, moves and deletes go through the same calls as on a
    /// server; a name that is taken is refused, never written over.
    #[test]
    fn a_phone_takes_new_folders_files_renames_and_deletes() {
        use std::io::Cursor;

        let (_, remotes) = phone();
        let dcim = url("mtp://pixel-7-3fa2c1/Internal shared storage/DCIM");
        let album = dcim.join("Albums");
        remotes.mkdir(&album).unwrap();
        assert!(remotes.stat(&album).unwrap().is_dir_like());
        assert!(matches!(remotes.mkdir(&album), Err(RemoteError::Exists)));

        // Copying in uploads the bytes.
        let photo = album.join("new.jpg");
        remotes
            .upload_file(
                Path::new("new.jpg"),
                &photo,
                &mut Cursor::new(b"new photo"),
                9,
                &NoProgress,
            )
            .unwrap();
        assert_eq!(remotes.read_head(&photo, 100).unwrap(), b"new photo");

        // An empty file is an upload of no bytes.
        let empty = album.join("empty.txt");
        remotes.create_empty(&empty).unwrap();
        assert_eq!(remotes.stat(&empty).unwrap().size, 0);

        // Renaming and moving on the phone are the same call.
        let renamed = album.join("renamed.jpg");
        remotes.rename(&photo, &renamed).unwrap();
        assert!(matches!(remotes.stat(&photo), Err(RemoteError::NotFound)));
        assert_eq!(remotes.read_head(&renamed, 100).unwrap(), b"new photo");
        let moved = dcim.join("moved.jpg");
        remotes.rename(&renamed, &moved).unwrap();
        assert_eq!(remotes.read_head(&moved, 100).unwrap(), b"new photo");

        // A folder goes with what is in it.
        remotes.delete(&album, &NoProgress).unwrap();
        assert!(matches!(remotes.stat(&album), Err(RemoteError::NotFound)));

        // A name already on the phone is refused.
        let photo = dcim.join("IMG_0001.jpg");
        assert!(matches!(
            remotes.upload_file(
                Path::new("IMG_0001.jpg"),
                &photo,
                &mut Cursor::new(b"other"),
                5,
                &NoProgress,
            ),
            Err(RemoteError::Exists)
        ));
        assert_eq!(remotes.read_head(&photo, 100).unwrap(), b"jpeg bytes");

        // The device root holds the storages, so nothing is made beside them.
        let root = url("mtp://pixel-7-3fa2c1");
        assert!(matches!(
            remotes.mkdir(&root.join("new")),
            Err(RemoteError::Denied)
        ));
    }

    /// A locked phone and a pulled cable say what happened, for writes as for reads.
    #[test]
    fn a_locked_or_unplugged_phone_says_so() {
        let (devices, remotes) = phone();
        let root = url("mtp://pixel-7-3fa2c1");
        let dcim = root.join("Internal shared storage").join("DCIM");
        devices.set_locked("pixel-7-3fa2c1", true);
        assert!(matches!(remotes.list(&root), Err(RemoteError::Locked)));
        assert!(matches!(
            remotes.mkdir(&dcim.join("new")),
            Err(RemoteError::Locked)
        ));
        devices.set_locked("pixel-7-3fa2c1", false);
        assert!(remotes.list(&root).is_ok());
        devices.unplug("pixel-7-3fa2c1");
        assert!(matches!(remotes.list(&root), Err(RemoteError::DeviceGone)));
        assert!(matches!(
            remotes.delete(&dcim.join("IMG_0001.jpg"), &NoProgress),
            Err(RemoteError::DeviceGone)
        ));
        assert!(remotes.portable_devices().unwrap().is_empty());
    }
}
