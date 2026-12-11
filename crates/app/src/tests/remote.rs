//! GPUI tests for remote locations, end to end against a real SFTP server on 127.0.0.1
//! (`arke_remote::testing`): the add dialog with host key confirmation, browsing, new folder,
//! permanent delete with confirmation, and upload by copying in.

use super::network::{alerts, field_text, press, type_in};
use super::screen::{self, Screen};
use super::*;
use crate::net_dialog::NetDialogKind;
use crate::settings::SettingsStore;
use arke_remote::mtp::Portable;
use arke_remote::testing::{PASSWORD, USER, serve_sftp};
use std::sync::Arc;

/// A folder of its own, and the guard that deletes it when dropped.
fn temp_dir(tag: &str) -> (PathBuf, tempfile::TempDir) {
    let guard = tempfile::Builder::new()
        .prefix(&format!("arke-app-remote-{tag}-"))
        .tempdir()
        .unwrap();
    (guard.path().to_path_buf(), guard)
}

fn setup_remote<'a>(
    cx: &'a mut TestAppContext,
    fs: Arc<FakeFs>,
    start: &str,
) -> (Entity<Workspace>, &'a mut VisualTestContext) {
    setup_remote_with(cx, fs, start, crate::remote_shell::test_remotes())
}

fn setup_remote_with<'a>(
    cx: &'a mut TestAppContext,
    fs: Arc<FakeFs>,
    start: &str,
    remotes: Arc<arke_remote::hub::Remotes>,
) -> (Entity<Workspace>, &'a mut VisualTestContext) {
    arke_core::fs::mark_ui_thread();
    rust_i18n::set_locale("en");
    cx.executor().allow_parking();
    cx.update(|cx| {
        crate::commands::init(&crate::settings::SettingsStore::global(cx), cx);
    });
    let services = Services {
        fs: Arc::new(arke_remote::RoutingFs::new(fs, Arc::clone(&remotes))),
        shell: Arc::new(crate::remote_shell::RemoteShell::new(
            Arc::new(FakeShell::default()),
            Arc::clone(&remotes),
        )),
        remotes,
    };
    let start = PathBuf::from(start);
    cx.add_window_view(move |window, cx| {
        Workspace::new(
            services,
            start,
            false,
            None,
            None,
            Instant::now(),
            window,
            cx,
        )
    })
}

/// Reads the window as a screen reader does from now on.
fn connect(cx: &mut VisualTestContext) {
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
    screen::connect(cx);
}

/// The host key the dialog asks about: whether it says so (and how), and the fingerprint it reads
/// out.
fn host_key(cx: &mut VisualTestContext) -> Option<(String, String)> {
    let titles = [t!("net.key_new_title"), t!("net.key_changed_title")];
    let title = alerts(cx)
        .into_iter()
        .find(|a| titles.iter().any(|t| t == a))?;
    let screen = Screen::read(cx);
    let fingerprint = screen
        .with_role("Label")
        .filter_map(|n| n.label().split_once(' ').map(|(_, f)| f.to_owned()))
        .find(|f| f.starts_with("SHA256:"))
        .unwrap_or_default();
    Some((title, fingerprint))
}

fn wait(cx: &mut VisualTestContext, what: &str, done: &dyn Fn(&mut VisualTestContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The app's shell is the local one wrapped for remote locations: what Windows says about Quick
/// Access pins and recent files must come through it, not the trait's defaults.
#[test]
fn the_wrapped_shell_answers_like_the_local_one() {
    let local = Arc::new(FakeShell::default());
    *local.quick_access.lock() = Some(vec![PathBuf::from(r"C:\w\pinned")]);
    local.recent_off.store(true, Ordering::Relaxed);
    let shell = crate::remote_shell::RemoteShell::new(local, crate::remote_shell::test_remotes());
    let (pins, recent) =
        std::thread::spawn(move || (shell.quick_access_pinned(), shell.recent_files_enabled()))
            .join()
            .unwrap();
    assert_eq!(pins, Some(vec![PathBuf::from(r"C:\w\pinned")]));
    assert!(!recent);
}

#[gpui::test]
fn adds_an_sftp_location_and_works_in_it(cx: &mut TestAppContext) {
    let (root, _root) = temp_dir("root");
    std::fs::write(root.join("hello.txt"), b"hi").unwrap();
    std::fs::create_dir(root.join("docs")).unwrap();
    let port = serve_sftp(root.clone(), 3);
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let (ws, cx) = setup_remote(cx, fs, r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    connect(cx);

    cx.update(|window, cx| {
        ws.update(cx, |ws, cx| {
            ws.open_net_dialog(NetDialogKind::Map { letters: vec!['Z'] }, None, window, cx);
        });
    });
    assert!(ws.update(cx, |ws, _| ws.net_dialog_for_test()).is_some());
    press(cx, &t!("net.proto_sftp"));
    type_in(cx, &t!("net.host"), "127.0.0.1");
    type_in(cx, &t!("net.port"), &port.to_string());
    type_in(cx, &t!("net.user"), USER);
    type_in(cx, &t!("net.password_or_agent"), PASSWORD);
    cx.simulate_keystrokes("enter");

    // First connection: the fingerprint is shown, nothing connects yet.
    wait(cx, "host key prompt", &|cx| host_key(cx).is_some());
    let (title, fingerprint) = host_key(cx).unwrap();
    assert!(fingerprint.starts_with("SHA256:"), "{fingerprint}");
    assert_eq!(
        title,
        t!("net.key_new_title"),
        "a new key, not a changed one"
    );
    assert_eq!(
        view.update(cx, |v, _| v.current_path().map(Path::to_path_buf)),
        Some(PathBuf::from(r"C:\o"))
    );

    // Trust and connect: the dialog closes, the location is saved and the tab opens it.
    press(cx, &t!("net.key_trust"));
    wait(cx, "dialog closes", &|cx| {
        ws.update(cx, |ws, _| ws.net_dialog_for_test()).is_none()
    });
    let url = format!("sftp://{USER}@127.0.0.1:{port}");
    wait_until(cx, &view, "server root listed", loaded(&url));
    let mut listed = view.update(cx, |v, _| names(v));
    listed.sort();
    assert_eq!(listed, ["docs", "hello.txt"]);
    let saved = cx.update(|_, cx| {
        SettingsStore::global(cx)
            .read(cx)
            .settings
            .remote_places
            .clone()
    });
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].url, PathBuf::from(&url));

    // New folder is created on the server and shows up (relisted: no watcher on servers).
    cx.simulate_keystrokes("ctrl-shift-n");
    let new_folder = t!("ops.new_folder_name").into_owned();
    wait(cx, "new folder on the server", &|_| {
        root.join(&new_folder).is_dir()
    });
    wait_until(cx, &view, "new folder listed", |v| {
        names(v).contains(&new_folder)
    });

    // Delete on a server is permanent: it asks first, then removes it.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    view.update(cx, |v, cx| {
        let ix = v
            .view()
            .unwrap()
            .iter()
            .position(|e| e.name.as_ref() == "hello.txt")
            .unwrap();
        v.select_index(ix, cx);
    });
    cx.dispatch_action(DeleteFiles);
    cx.run_until_parked();
    assert!(
        view.update(cx, |v, _| v.confirm_title()).is_some(),
        "no confirmation before a permanent delete"
    );
    assert!(root.join("hello.txt").exists());
    cx.simulate_keystrokes("enter");
    wait(cx, "deleted on the server", &|_| {
        !root.join("hello.txt").exists()
    });
    wait_until(cx, &view, "gone from the list", |v| {
        !names(v).contains(&"hello.txt".to_owned())
    });
}

/// An address typed without a user asks to sign in; after signing in with a user the pane
/// reopens that folder as that user (the password is saved for the user, not for the bare
/// address), instead of asking again.
#[gpui::test]
fn signing_in_to_an_address_without_a_user_opens_the_folder(cx: &mut TestAppContext) {
    let (root, _root) = temp_dir("signin");
    std::fs::write(root.join("hello.txt"), b"hi").unwrap();
    let port = serve_sftp(root, 3);
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let (ws, cx) = setup_remote(cx, fs, r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    connect(cx);

    view.update(cx, |v, cx| {
        v.navigate(
            PathBuf::from(format!("sftp://127.0.0.1:{port}")),
            NavKind::New,
            cx,
        );
    });
    wait(cx, "sign-in is offered", &|cx| {
        view.update(cx, |v, _| {
            matches!(v.error_action, Some(crate::explorer::ErrorAction::Login(_)))
        })
    });
    cx.update(|window, cx| {
        view.update(cx, |v, cx| v.run_error_action(window, cx));
    });
    assert!(ws.update(cx, |ws, _| ws.net_dialog_for_test()).is_some());
    // The server and port come from the address; the user and password are typed.
    type_in(cx, &t!("net.user"), USER);
    type_in(cx, &t!("net.password_or_agent"), PASSWORD);
    cx.simulate_keystrokes("enter");
    wait(cx, "host key prompt", &|cx| host_key(cx).is_some());
    press(cx, &t!("net.key_trust"));
    wait(cx, "dialog closes", &|cx| {
        ws.update(cx, |ws, _| ws.net_dialog_for_test()).is_none()
    });

    wait_until(
        cx,
        &view,
        "folder listed",
        loaded(&format!("sftp://{USER}@127.0.0.1:{port}")),
    );
    assert_eq!(view.update(cx, |v, _| names(v)), ["hello.txt"]);
}

/// Plain http with a password is refused until the user allows it for that location: the dialog
/// warns first, and allowing lets the sign-in go on. The test hub has no HTTP, so the attempt
/// after allowing fails with its own message, which also takes the consent back (it was not used).
#[gpui::test]
fn plain_http_sign_in_asks_before_sending_the_password(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let (ws, cx) = setup_remote(cx, fs, r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    connect(cx);
    cx.update(|window, cx| {
        ws.update(cx, |ws, cx| {
            ws.open_net_dialog(NetDialogKind::Map { letters: vec!['Z'] }, None, window, cx);
        });
    });
    assert!(ws.update(cx, |ws, _| ws.net_dialog_for_test()).is_some());
    press(cx, &t!("net.proto_dav"));
    type_in(cx, &t!("net.host"), "http://nas.invalid/");
    type_in(cx, &t!("net.user_dav"), "u");
    type_in(cx, &t!("net.password"), "pw");
    cx.simulate_keystrokes("enter");
    let warning = t!("net.insecure_title").into_owned();
    wait(cx, "plain http warning", &|cx| {
        alerts(cx).contains(&warning)
    });
    // The warning only: no error.
    assert_eq!(alerts(cx), std::slice::from_ref(&warning));

    // Allow for this location: the sign-in goes on (and fails here for lack of HTTP).
    press(cx, &t!("net.insecure_allow"));
    wait(cx, "the sign-in was tried", &|cx| {
        alerts(cx).iter().any(|a| *a != warning)
    });
    let shown = alerts(cx);
    assert!(!shown.contains(&warning), "{shown:?}");
    assert!(
        !shown.contains(&arke_remote::RemoteError::Insecure.to_string()),
        "{shown:?}"
    );
    // Nothing is remembered from a sign-in that did not work.
    let allowed = cx.update(|_, cx| {
        SettingsStore::global(cx)
            .read(cx)
            .settings
            .insecure_http
            .clone()
    });
    assert!(allowed.is_empty(), "{allowed:?}");
}

#[gpui::test]
fn unreachable_server_fails_fast_with_retry(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let (ws, cx) = setup_remote(cx, fs, r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let started = Instant::now();
    view.update(cx, |v, cx| {
        v.navigate(
            PathBuf::from(format!("sftp://u@127.0.0.1:{port}/x")),
            NavKind::New,
            cx,
        );
    });
    wait_until(cx, &view, "error shown", |v| {
        v.error.is_some() || v.failed.is_some()
    });
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(
        view.update(cx, |v, _| v.error_action.clone()),
        Some(crate::explorer::ErrorAction::Retry(_))
    ));
    // The toast gives the reason only: with the path in front it ran past its four lines.
    if let Some(error) = view.update(cx, |v, _| v.error.clone()) {
        assert!(!error.contains("sftp://"), "{error}");
    }
}

/// The routing file system passes link targets (the Link target column) through to the local file
/// system and refuses them on servers.
#[test]
fn routing_fs_reads_local_link_targets_only() {
    use arke_core::fs::Fs as _;
    let local = FakeFs::new();
    local.insert_link(r"C:\l\docs", r"D:\docs");
    let fs = arke_remote::RoutingFs::new(local, crate::remote_shell::test_remotes());
    assert_eq!(
        fs.read_link(Path::new(r"C:\l\docs")).ok(),
        Some(PathBuf::from(r"D:\docs"))
    );
    assert!(fs.read_link(Path::new("sftp://u@h/docs")).is_err());
}

/// A whole URL in the Server field wins over the Port and folder fields: they show the URL's port
/// and path instead (dimmed), keep what was typed for when the URL goes, and the location is the
/// same as before.
#[gpui::test]
fn a_url_in_the_server_field_shows_its_port_and_path(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![file("a.txt", 1)]);
    let (ws, cx) = setup_remote(cx, fs, r"C:\o");
    connect(cx);
    cx.update(|window, cx| {
        ws.update(cx, |ws, cx| {
            ws.open_net_dialog(NetDialogKind::Map { letters: vec!['Z'] }, None, window, cx);
        });
    });
    let dialog = ws.update(cx, |ws, _| ws.net_dialog_for_test()).unwrap();
    let (port, folder) = (t!("net.port"), t!("net.remote_path"));
    // The Port and folder fields as shown: what they hold while they can be typed in, else the
    // URL's values, dimmed in their place.
    let shown = |cx: &mut VisualTestContext, value: &str| {
        Screen::read(cx).find(&format!("{port}, {value}")).is_some()
    };
    press(cx, &t!("net.proto_dav"));
    type_in(cx, &t!("net.host"), "nas");
    type_in(cx, &port, "8443");
    type_in(cx, &folder, "/mine");
    assert_eq!(field_text(cx, &port).as_deref(), Some("8443"));
    assert_eq!(field_text(cx, &folder).as_deref(), Some("/mine"));

    type_in(cx, &t!("net.host"), "http://nas:8080/dav");
    assert_eq!(
        field_text(cx, &port),
        None,
        "the URL's port is shown instead"
    );
    assert!(shown(cx, "8080"));
    assert!(Screen::read(cx).find(&format!("{folder}, /dav")).is_some());
    let url = dialog
        .update(cx, |d, cx| d.remote_url_for_test(cx))
        .unwrap();
    assert_eq!((url.port, url.path.as_str()), (8080, "/dav"));

    // No port in the URL: the scheme's own.
    type_in(cx, &t!("net.host"), "http://nas");
    assert!(shown(cx, "80"));
    assert!(Screen::read(cx).find(&format!("{folder}, /")).is_some());

    // The "://" goes: the typed values apply again, kept in the fields while the URL won.
    type_in(cx, &t!("net.host"), "nas");
    assert_eq!(field_text(cx, &port).as_deref(), Some("8443"));
    assert_eq!(field_text(cx, &folder).as_deref(), Some("/mine"));
    let url = dialog
        .update(cx, |d, cx| d.remote_url_for_test(cx))
        .unwrap();
    assert_eq!((url.port, url.path.as_str()), (8443, "/mine"));
}

/// A fake phone whose reads are counted.
struct CountingPhone {
    devices: arke_remote::testing_mtp::FakeDevices,
    reads: std::sync::atomic::AtomicUsize,
}

impl Portable for CountingPhone {
    fn devices(&self) -> arke_remote::RemoteResult<Vec<arke_remote::mtp::Device>> {
        self.devices.devices()
    }
    fn list(
        &self,
        device: &str,
        path: &str,
    ) -> arke_remote::RemoteResult<Vec<arke_remote::mtp::Object>> {
        self.devices.list(device, path)
    }
    fn stat(
        &self,
        device: &str,
        path: &str,
    ) -> arke_remote::RemoteResult<arke_remote::mtp::Object> {
        self.devices.stat(device, path)
    }
    fn read(
        &self,
        device: &str,
        path: &str,
        out: &mut dyn std::io::Write,
        max: u64,
        sink: &dyn arke_remote::TransferSink,
    ) -> arke_remote::RemoteResult<u64> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.devices.read(device, path, out, max, sink)
    }
    fn mkdir(&self, device: &str, path: &str) -> arke_remote::RemoteResult<()> {
        self.devices.mkdir(device, path)
    }
    fn create_file(
        &self,
        device: &str,
        path: &str,
        data: &mut dyn std::io::Read,
        len: u64,
        sink: &dyn arke_remote::TransferSink,
    ) -> arke_remote::RemoteResult<()> {
        self.devices.create_file(device, path, data, len, sink)
    }
    fn delete(&self, device: &str, path: &str) -> arke_remote::RemoteResult<()> {
        self.devices.delete(device, path)
    }
    fn rename(&self, device: &str, from: &str, to: &str) -> arke_remote::RemoteResult<()> {
        self.devices.rename(device, from, to)
    }
}

/// Copying a phone's folder puts it on the clipboard (as virtual files, for other programs)
/// without reading a byte from the phone or staging anything (#529); pasting it in Arke copies
/// the originals straight from the phone, with progress in bytes.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one copy followed from the clipboard to the pasted tree"
)]
fn copying_from_a_phone_downloads_nothing_and_pasting_downloads_with_progress() {
    use arke_remote::testing_mtp::Node;
    let devices = arke_remote::testing_mtp::FakeDevices::default();
    devices.plug(
        "phone",
        "Phone",
        Node::folder([(
            "Internal",
            Node::folder([(
                "DCIM",
                Node::folder([
                    ("a.jpg", Node::file(b"jpeg bytes")),
                    (
                        "Camera",
                        Node::folder([("c.jpg", Node::file(b"camera bytes"))]),
                    ),
                ]),
            )]),
        )]),
    );
    let phone = Arc::new(CountingPhone {
        devices,
        reads: std::sync::atomic::AtomicUsize::new(0),
    });
    let (cache, _cache) = temp_dir("cache");
    let (dest, _dest) = temp_dir("paste");
    let remotes = crate::remote_shell::test_remotes_with(
        Arc::clone(&phone) as Arc<dyn Portable>,
        cache.clone(),
    );
    let local = Arc::new(FakeShell::default());
    let shell =
        crate::remote_shell::RemoteShell::new(Arc::clone(&local) as Arc<dyn Shell>, remotes);
    let dcim = PathBuf::from("mtp://phone/Internal/DCIM");

    let seq = shell
        .set_clipboard_files(&ClipboardFiles {
            paths: vec![dcim.clone()],
            cut: false,
        })
        .unwrap();
    assert_eq!(
        phone.reads.load(Ordering::Relaxed),
        0,
        "nothing was downloaded"
    );
    assert!(!cache.join("staged").exists(), "nothing was staged");
    assert!(
        local.clipboard.lock().is_none(),
        "no local copies on the clipboard"
    );
    let (items, _) = local.remote_clipboard.lock().clone().unwrap();
    assert_eq!(items.sources, std::slice::from_ref(&dcim));
    assert!(!items.cut);
    assert!(items.listed().is_none(), "nor listed, until a program asks");
    assert!(shell.clipboard_has_files());

    // Paste, as `paste_files` does it: what is on the clipboard, then a tracked copy into the
    // folder (the job the progress center draws).
    let (files, got) = shell.clipboard_files().unwrap().unwrap();
    assert_eq!(got, seq);
    assert_eq!(files.paths, std::slice::from_ref(&dcim));
    assert!(!files.cut);
    let progress = Arc::new(crate::shell::OpProgress::default());
    let op = FileOp::Copy {
        sources: files.paths,
        dest: dest.clone(),
    };
    let (result, undo) = shell.file_op_tracked(&op, None, &progress);
    assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
    assert!(undo.is_none());
    assert_eq!(
        std::fs::read(dest.join(r"DCIM\a.jpg")).unwrap(),
        b"jpeg bytes"
    );
    assert_eq!(
        std::fs::read(dest.join(r"DCIM\Camera\c.jpg")).unwrap(),
        b"camera bytes"
    );
    assert_eq!(
        phone.reads.load(Ordering::Relaxed),
        2,
        "each file read once"
    );
    assert!(progress.work_in_bytes.load(Ordering::Relaxed));
    assert_eq!(progress.bytes_total.load(Ordering::Relaxed), 22);
    assert_eq!(progress.bytes.load(Ordering::Relaxed), 22);

    // A cut is pasted as a move of the originals.
    shell
        .set_clipboard_files(&ClipboardFiles {
            paths: vec![dcim.join("a.jpg")],
            cut: true,
        })
        .unwrap();
    let (files, _) = shell.clipboard_files().unwrap().unwrap();
    assert_eq!(files.paths, [dcim.join("a.jpg")]);
    assert!(files.cut);
    assert_eq!(phone.reads.load(Ordering::Relaxed), 2);

    // Something else copied: that is what a paste takes.
    let other = PathBuf::from(r"C:\o\a.txt");
    shell
        .set_clipboard_files(&ClipboardFiles {
            paths: vec![other.clone()],
            cut: false,
        })
        .unwrap();
    let (files, _) = shell.clipboard_files().unwrap().unwrap();
    assert_eq!(files.paths, [other]);
}

/// A folder moved to a server with a folder link in it, which isn't followed: what can be copied
/// is, and the original stays, with the reason. Without one it goes to the Recycle Bin.
#[test]
fn a_moved_folder_with_a_link_in_it_stays() {
    use crate::shell::{Landing, Placed, SettledOp};
    let (tmp, _tmp) = temp_dir("links");
    let root = tmp.join("root");
    std::fs::create_dir(&root).unwrap();
    for folder in ["linked", "plain"] {
        std::fs::create_dir(tmp.join(folder)).unwrap();
        std::fs::write(tmp.join(folder).join("a.txt"), "a").unwrap();
    }
    let made = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(tmp.join(r"linked\link"))
        .arg(tmp.join("plain"))
        .output()
        .unwrap();
    assert!(made.status.success(), "junction");
    let (url, remotes) = crate::remote_shell::tests::server(&root, &tmp.join("cache"));
    let inner = Arc::new(FakeShell::default());
    let shell =
        crate::remote_shell::RemoteShell::new(Arc::clone(&inner) as Arc<dyn Shell>, remotes);
    let placed = |name: &str| Placed {
        source: tmp.join(name),
        folder: url.to_path(),
        landing: Landing::Free,
    };
    let op = SettledOp {
        items: vec![placed("linked"), placed("plain")],
        ..SettledOp::plain(FileOp::Move {
            sources: vec![tmp.join("linked"), tmp.join("plain")],
            dest: url.to_path(),
        })
    };
    let (result, _) =
        shell.file_op_settled(&op, None, &Arc::new(crate::shell::OpProgress::default()));
    let Err(ShellError::Items { failed }) = result else {
        panic!("the link is reported: {result:?}");
    };
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].path, tmp.join("linked"));
    assert!(root.join(r"linked\a.txt").is_file() && root.join(r"plain\a.txt").is_file());
    assert_eq!(
        inner.ops(),
        [FileOp::Delete {
            paths: vec![tmp.join("plain")],
            recycle: true,
        }]
    );
}

/// Copying to a phone's root asks which storage first, then copies into it; a phone with one
/// storage skips the question.
#[gpui::test]
fn copying_to_a_phone_root_chooses_a_storage(cx: &mut TestAppContext) {
    use arke_core::remote::RemoteUrl;
    use arke_remote::testing_mtp::{FakeDevices, Node};

    let devices = Arc::new(FakeDevices::default());
    devices.plug(
        "phone",
        "Phone",
        Node::folder([
            ("Internal", Node::folder([])),
            ("SD card", Node::folder([])),
        ]),
    );
    let (cache, _cache) = temp_dir("phone-root");
    let remotes =
        crate::remote_shell::test_remotes_with(Arc::clone(&devices) as Arc<dyn Portable>, cache);
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![]);
    let (source, _source) = temp_dir("phone-root-src");
    std::fs::write(source.join("a.txt"), b"hi").unwrap();
    let (ws, cx) = setup_remote_with(cx, fs, r"C:\o", Arc::clone(&remotes));
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));

    view.update(cx, |view, cx| {
        view.run_op(
            FileOp::Copy {
                sources: vec![source.join("a.txt")],
                dest: PathBuf::from("mtp://phone"),
            },
            crate::explorer::OpFollowUp::default(),
            cx,
        );
    });
    wait_until(cx, &view, "the storage dialog", |view| {
        view.confirm_title().is_some()
    });
    // The second storage is chosen with Down, then Enter confirms.
    cx.simulate_keystrokes("down enter");
    let copied = RemoteUrl::from_path(Path::new("mtp://phone/SD card/a.txt")).unwrap();
    wait_until(cx, &view, "the copy on the SD card", |_| {
        remotes.stat(&copied).is_ok()
    });
    assert_eq!(remotes.read_head(&copied, 10).unwrap(), b"hi");
    let internal = RemoteUrl::from_path(Path::new("mtp://phone/Internal/a.txt")).unwrap();
    assert!(matches!(
        remotes.stat(&internal),
        Err(arke_remote::RemoteError::NotFound)
    ));

    // The chosen storage is remembered: the next copy to the root asks nothing.
    std::fs::write(source.join("c.txt"), b"again").unwrap();
    view.update(cx, |view, cx| {
        view.run_op(
            FileOp::Copy {
                sources: vec![source.join("c.txt")],
                dest: PathBuf::from("mtp://phone"),
            },
            crate::explorer::OpFollowUp::default(),
            cx,
        );
    });
    let remembered = RemoteUrl::from_path(Path::new("mtp://phone/SD card/c.txt")).unwrap();
    wait_until(cx, &view, "the remembered storage", |_| {
        remotes.stat(&remembered).is_ok()
    });
    assert!(
        view.update(cx, |view, _| view.confirm_title().is_none()),
        "a remembered storage asks nothing"
    );

    // One storage needs no question: the copy goes into it.
    devices.plug("solo", "Solo", Node::folder([("Only", Node::folder([]))]));
    std::fs::write(source.join("b.txt"), b"there").unwrap();
    view.update(cx, |view, cx| {
        view.run_op(
            FileOp::Copy {
                sources: vec![source.join("b.txt")],
                dest: PathBuf::from("mtp://solo"),
            },
            crate::explorer::OpFollowUp::default(),
            cx,
        );
    });
    let copied = RemoteUrl::from_path(Path::new("mtp://solo/Only/b.txt")).unwrap();
    wait_until(cx, &view, "the copy in the only storage", |_| {
        remotes.stat(&copied).is_ok()
    });
    assert_eq!(remotes.read_head(&copied, 10).unwrap(), b"there");
    assert!(
        view.update(cx, |view, _| view.confirm_title().is_none()),
        "a phone with one storage asks nothing"
    );
}

/// Copying a folder to a phone uploads its files through the same calls as a server; a rename
/// and a delete on the phone go there, not through a staging copy.
#[test]
fn copying_to_a_phone_uploads_and_changes_it() {
    use crate::shell::OpProgress;
    use arke_core::remote::RemoteUrl;
    use arke_remote::testing_mtp::{FakeDevices, Node};

    let devices = Arc::new(FakeDevices::default());
    devices.plug(
        "phone",
        "Phone",
        Node::folder([(
            "Internal",
            Node::folder([("DCIM", Node::folder([])), ("Pictures", Node::folder([]))]),
        )]),
    );
    let (cache, _cache) = temp_dir("cache");
    let remotes =
        crate::remote_shell::test_remotes_with(Arc::clone(&devices) as Arc<dyn Portable>, cache);
    let local = Arc::new(FakeShell::default());
    let shell = crate::remote_shell::RemoteShell::new(
        Arc::clone(&local) as Arc<dyn Shell>,
        Arc::clone(&remotes),
    );
    let (source, _source) = temp_dir("upload");
    std::fs::create_dir(source.join("album")).unwrap();
    std::fs::write(source.join("album").join("a.txt"), b"hello").unwrap();
    let dcim = PathBuf::from("mtp://phone/Internal/DCIM");
    let progress = Arc::new(OpProgress::default());
    let (result, undo) = shell.file_op_tracked(
        &FileOp::Copy {
            sources: vec![source.join("album")],
            dest: dcim.clone(),
        },
        None,
        &progress,
    );
    assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
    assert!(undo.is_none());
    let file = dcim.join("album").join("a.txt");
    assert_eq!(
        remotes
            .read(&RemoteUrl::from_path(&file).unwrap(), 100)
            .unwrap(),
        b"hello"
    );
    assert_eq!(progress.bytes.load(Ordering::Relaxed), 5);

    // A phone that says it has no room is refused before the upload starts.
    devices.set_free_space(Some(0));
    std::fs::write(source.join("too.bin"), b"xxx").unwrap();
    let (result, _) = shell.file_op_tracked(
        &FileOp::Copy {
            sources: vec![source.join("too.bin")],
            dest: dcim.clone(),
        },
        None,
        &progress,
    );
    assert!(matches!(
        result,
        Err(crate::shell::ShellError::Remote(
            arke_remote::RemoteError::NoSpace
        ))
    ));
    devices.set_free_space(None);

    // Renaming on the phone is a rename, not a copy out and in.
    let renamed = dcim.join("album").join("b.txt");
    let (result, _) = shell.file_op_tracked(
        &FileOp::Rename {
            path: file,
            new_name: "b.txt".into(),
        },
        None,
        &progress,
    );
    assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
    assert_eq!(
        remotes
            .read(&RemoteUrl::from_path(&renamed).unwrap(), 100)
            .unwrap(),
        b"hello"
    );

    // Deleting the folder takes the file with it.
    let (result, _) = shell.file_op_tracked(
        &FileOp::Delete {
            paths: vec![dcim.join("album")],
            recycle: false,
        },
        None,
        &progress,
    );
    assert!(matches!(result, Ok(OpOutcome::Done)), "{result:?}");
    assert!(matches!(
        remotes.stat(&RemoteUrl::from_path(&renamed).unwrap()),
        Err(arke_remote::RemoteError::NotFound)
    ));
}

/// A program moved cut remote items out of a folder (#529): every pane showing that folder
/// relists, the way panes do after Arke's own operations on a server (which sends no change
/// notifications). The folder is a fake local one here; the relist only compares paths.
#[gpui::test]
fn a_folder_changed_outside_arke_is_relisted_where_it_shows(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\o", vec![dir("moved"), file("a.txt", 1)]);
    let (ws, cx) = setup_workspace(cx, Arc::clone(&fs), r"C:\o");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\o"));
    assert!(
        view.update(cx, |v, _| names(v))
            .contains(&"moved".to_owned())
    );

    // Gone without a change notification, as on a server.
    fs.remove(Path::new(r"C:\o"), "moved");
    cx.cx
        .update(|cx| crate::workspace::reload_remote_everywhere(Path::new(r"C:\elsewhere"), cx));
    cx.run_until_parked();
    assert!(
        view.update(cx, |v, _| names(v))
            .contains(&"moved".to_owned()),
        "a pane showing another folder is left alone"
    );
    cx.cx
        .update(|cx| crate::workspace::reload_remote_everywhere(Path::new(r"C:\o"), cx));
    wait_until(cx, &view, "relisted", |v| {
        !names(v).contains(&"moved".to_owned())
    });
}
