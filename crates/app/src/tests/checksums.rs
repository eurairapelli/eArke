//! Checksums of a selection: copied in `sha256sum` format, and checked against a list.

use super::*;
use crate::checksums::ChecksumAction;

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    arke_core::format::hex(&sha2::Sha256::digest(bytes))
}

fn select(view: &Entity<Explorer>, cx: &mut VisualTestContext, names: &[&str]) {
    view.update(cx, |view, _| {
        view.selection
            .select_names(names.iter().map(|name| Arc::<str>::from(*name)));
    });
}

/// Selects `names` and opens the context menu on the first, as a right click does.
fn menu_on(view: &Entity<Explorer>, cx: &mut VisualTestContext, names: &[&str]) {
    select(view, cx, names);
    let row = view
        .update(cx, |view, _| {
            view.view().and_then(|entries| {
                entries
                    .iter()
                    .position(|entry| names.contains(&&*entry.name))
            })
        })
        .expect("first item is listed");
    right_click(view, cx, Some(row));
}

#[gpui::test]
fn copies_hashes_and_checks_a_list(cx: &mut TestAppContext) {
    use crate::shell::ClipboardData;

    let fs = FakeFs::new();
    let list = format!("{}  a.txt\n{}  b.txt", sha256(b"abc"), sha256(b"def"));
    fs.insert_dir(
        r"C:\c",
        vec![file("a.txt", 3), file("b.txt", 3), file("list.sha256", 0)],
    );
    fs.set_content(r"C:\c\a.txt", b"abc".to_vec());
    fs.set_content(r"C:\c\b.txt", b"def".to_vec());
    fs.set_content(r"C:\c\list.sha256", list.as_bytes().to_vec());
    let shell = Arc::new(FakeShell::default());
    let (view, cx) = setup(cx, fs, Arc::clone(&shell), r"C:\c");
    wait_until(cx, &view, "load", loaded(r"C:\c"));
    menu_on(&view, cx, &["a.txt", "b.txt"]);

    // Several files: one `hash  name` line each, in the selection's order.
    run_command(
        &view,
        cx,
        MenuCommand::Checksums(ChecksumAction::CopySha256),
    );
    wait_shell_in(cx, "hashes copied", || {
        shell.clipboard_text.lock().is_some()
    });
    let text = shell.clipboard_text.lock().clone().unwrap();
    assert_eq!(
        text,
        format!("{}  a.txt\n{}  b.txt", sha256(b"abc"), sha256(b"def"))
    );
    wait_until(cx, &view, "copied notice", |view| {
        view.notice.text.is_some()
    });

    // One file: just its hash, ready to paste anywhere.
    menu_on(&view, cx, &["a.txt"]);
    run_command(&view, cx, MenuCommand::Checksums(ChecksumAction::CopySha1));
    wait_shell_in(cx, "hash copied", || {
        shell
            .clipboard_text
            .lock()
            .as_deref()
            .is_some_and(|text| text.len() == 40)
    });
    assert_eq!(
        shell.clipboard_text.lock().as_deref(),
        Some("a9993e364706816aba3e25717850c26c9cd0d89d")
    );

    // A list on the clipboard: both files match.
    *shell.data_clipboard.lock() = Some(ClipboardData::Text(format!(
        "{}  a.txt\n{} *b.txt",
        sha256(b"abc"),
        sha256(b"def")
    )));
    menu_on(&view, cx, &["a.txt", "b.txt"]);
    run_command(&view, cx, MenuCommand::Checksums(ChecksumAction::Verify));
    wait_until(cx, &view, "checked", |view| {
        view.notice
            .text
            .as_deref()
            .is_some_and(|text| text.contains("All 2 checksums match"))
    });

    // A wrong hash is reported, with the file in the details.
    *shell.data_clipboard.lock() = Some(ClipboardData::Text(format!("{}  a.txt", "0".repeat(64))));
    menu_on(&view, cx, &["a.txt", "b.txt"]);
    run_command(&view, cx, MenuCommand::Checksums(ChecksumAction::Verify));
    wait_until(cx, &view, "mismatch", |view| view.error.is_some());
    let details = view.update(cx, |view, _| {
        view.error_failures
            .as_ref()
            .map(|(_, list)| std::sync::Arc::<[String]>::clone(&list.lines))
    });
    assert!(
        details
            .as_deref()
            .is_some_and(|lines| lines.iter().any(|line| line.contains("a.txt"))),
        "{details:?}"
    );

    // A checksum file selected in the list: its own folder is where the names are looked for.
    menu_on(&view, cx, &["list.sha256"]);
    run_command(&view, cx, MenuCommand::Checksums(ChecksumAction::Verify));
    wait_until(cx, &view, "file checked", |view| {
        view.error.is_none()
            && view
                .notice
                .text
                .as_deref()
                .is_some_and(|text| text.contains("All 2 checksums match"))
    });
}
