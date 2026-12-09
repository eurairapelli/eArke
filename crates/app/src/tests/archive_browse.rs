//! Browsing an archive as a virtual folder (#515).

use std::io::{Cursor, Write};
use std::sync::Arc;

use super::*;
use arke_core::NavKind;

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    for (name, bytes) in entries {
        if name.ends_with('/') {
            zip.add_directory(*name, options).unwrap();
        } else {
            zip.start_file(*name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
    }
    zip.finish().unwrap().into_inner()
}

fn names(view: &Entity<Explorer>, cx: &mut VisualTestContext) -> Vec<String> {
    view.update(cx, |v, _| {
        v.view()
            .map_or_default(|entries| entries.iter().map(|e| e.name.to_string()).collect())
    })
}

/// A zip opens in the tab as folders and files; entering a folder and going up works like a real
/// folder, and up from its root leaves the archive.
#[gpui::test]
fn a_zip_opens_as_virtual_folders(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    let shell = Arc::new(FakeShell::default());
    fs.insert_dir(r"C:\z", vec![file("a.zip", 100), file("plain.txt", 1)]);
    fs.set_content(
        r"C:\z\a.zip",
        zip_bytes(&[("dir/", b""), ("dir/one.txt", b"one"), ("top.txt", b"top")]),
    );
    let (view, cx) = setup(cx, fs, Arc::clone(&shell), r"C:\z");
    wait_until(cx, &view, "load", loaded(r"C:\z"));

    // Enter on the zip opens its contents, as a folder would.
    cx.simulate_keystrokes("home enter");
    wait_until(cx, &view, "archive", loaded(r"C:\z\a.zip"));
    assert_eq!(names(&view, cx), ["dir", "top.txt"]);
    assert_eq!(
        view.update(cx, |v, _| v.tab_title().to_string()),
        "a.zip",
        "the tab says it is the archive"
    );

    view.update(cx, |v, cx| {
        v.navigate(PathBuf::from(r"C:\z\a.zip\dir"), NavKind::New, cx);
    });
    wait_until(cx, &view, "folder", loaded(r"C:\z\a.zip\dir"));
    assert_eq!(names(&view, cx), ["one.txt"]);
    assert_eq!(
        view.update(cx, |v, _| v.tab_title().to_string()),
        "dir — a.zip"
    );

    // Enter on a file extracts that entry to the temp folder and hands it to its program.
    cx.simulate_keystrokes("home enter");
    wait_until_app(cx, &view, "entry extracted", |_, _| {
        !shell.opened.lock().is_empty()
    });
    let opened = shell.opened.lock().pop().expect("opened");
    assert!(
        opened.starts_with(std::env::temp_dir()),
        "opened from the temp folder: {}",
        opened.display()
    );
    assert_eq!(std::fs::read(&opened).unwrap(), b"one");
    let _ = std::fs::remove_file(&opened);

    // Copying puts real temp files on the clipboard, so another program can paste them.
    cx.simulate_keystrokes("ctrl-c");
    wait_until_app(cx, &view, "entry copied", |_, _| {
        shell.clipboard.lock().is_some()
    });
    let (files, _) = shell.clipboard.lock().clone().expect("clipboard files");
    assert_eq!(files.paths.len(), 1);
    assert!(!files.cut);
    assert_eq!(std::fs::read(&files.paths[0]).unwrap(), b"one");
    let _ = std::fs::remove_file(&files.paths[0]);

    cx.simulate_keystrokes("alt-up");
    wait_until(cx, &view, "root", loaded(r"C:\z\a.zip"));
    assert_eq!(view.update(cx, |v, _| v.tab_title().to_string()), "a.zip");

    // A whole folder comes out with its contents.
    *shell.clipboard.lock() = None;
    cx.simulate_keystrokes("home ctrl-c");
    wait_until_app(cx, &view, "folder copied", |_, _| {
        shell.clipboard.lock().is_some()
    });
    let (files, _) = shell.clipboard.lock().clone().expect("clipboard files");
    assert_eq!(files.paths.len(), 1);
    assert!(
        files.paths[0].is_dir(),
        "the folder itself is on the clipboard"
    );
    assert_eq!(
        std::fs::read(files.paths[0].join("one.txt")).unwrap(),
        b"one"
    );
    let _ = std::fs::remove_dir_all(&files.paths[0]);

    cx.simulate_keystrokes("alt-up");
    wait_until(cx, &view, "left the archive", loaded(r"C:\z"));
    assert_eq!(
        view.update(cx, |v, _| v.tab_title().to_string()),
        "z",
        "back to the real folder"
    );
    assert_eq!(names(&view, cx), ["a.zip", "plain.txt"]);
}

/// Dragging an entry out of an archive hands other programs real files: the entry is extracted
/// to the temp folder first. Inside Arke an archive drag is no drop, its names aren't files.
#[gpui::test]
fn an_entry_dragged_out_of_an_archive_is_extracted_first(cx: &mut TestAppContext) {
    use gpui::{Modifiers, MouseButton, point, px};
    let fs = FakeFs::new();
    let shell = Arc::new(FakeShell::default());
    fs.insert_dir(r"C:\z", vec![file("a.zip", 100)]);
    fs.set_content(
        r"C:\z\a.zip",
        zip_bytes(&[("dir/", b""), ("dir/one.txt", b"one"), ("top.txt", b"top")]),
    );
    let (ws, cx) = setup_workspace_with(cx, fs, Arc::clone(&shell), r"C:\z");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\z"));
    cx.simulate_keystrokes("home enter");
    wait_until(cx, &view, "archive", loaded(r"C:\z\a.zip"));
    assert_eq!(names(&view, cx), ["dir", "top.txt"]);

    let (bounds, row) = view.update(cx, |v, _| (v.list_bounds_for_test(), v.row_height()));
    let start = point(bounds.left() + px(60.), bounds.top() + row * 1.5);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        start + point(px(30.), px(4.)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    cx.run_until_parked();
    // The entry is extracted in the background; the drag can leave once it is there.
    wait_until_app(cx, &view, "entry extracted", |_, cx| {
        cx.has_global::<crate::explorer::PendingDragOut>()
    });
    let dragged = crate::explorer::DraggedFiles::from_list(view.downgrade(), 1);
    view.update(cx, |_, cx| {
        assert!(
            crate::explorer::FileDrag::files(&dragged, cx).is_none(),
            "an archive entry is not a file inside Arke"
        );
    });
    cx.simulate_mouse_move(
        point(px(-20.), start.y),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    wait_shell_in(cx, "drag out", || !shell.dragged_out.lock().is_empty());
    let paths = shell.dragged_out.lock().last().cloned().expect("paths");
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].file_name().unwrap(), "top.txt");
    assert!(
        paths[0].starts_with(std::env::temp_dir().join("Arke").join("drag")),
        "extracted to the temp folder: {}",
        paths[0].display()
    );
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"top");
    let _ = std::fs::remove_dir_all(paths[0].parent().unwrap());
}
