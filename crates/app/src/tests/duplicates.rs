//! Finding duplicate files: the dialog lists the groups and deletes all but the kept copy.

use super::*;

fn file(name: &str, size: u64) -> Entry {
    Entry::new(name, EntryKind::File, size, None, 0)
}

#[gpui::test]
fn duplicates_are_grouped_and_the_others_are_deleted(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\d", vec![file("a.txt", 4), file("b.txt", 9)]);
    fs.insert_dir(r"C:\d\sub", vec![file("a.txt", 4)]);
    fs.set_content(r"C:\d\a.txt", b"same".to_vec());
    fs.set_content(r"C:\d\sub\a.txt", b"same".to_vec());
    fs.set_content(r"C:\d\b.txt", b"different".to_vec());
    let shell = Arc::new(FakeShell::default());
    let (view, cx) = setup(cx, fs, Arc::clone(&shell), r"C:\d");
    wait_until(cx, &view, "load", loaded(r"C:\d"));

    // The command starts the scan and opens its dialog.
    cx.dispatch_action(crate::explorer::FindDuplicates);
    wait_until(cx, &view, "scan done", |view| {
        view.dup_dialog
            .as_ref()
            .is_some_and(|dialog| !dialog.scanning)
    });
    // The dialog's appearing motion is over before its controls are clicked.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(500));
    cx.run_until_parked();
    let groups = view.update(cx, |view, _| {
        view.dup_dialog.as_ref().map_or_else(Vec::new, |dialog| {
            dialog
                .groups
                .iter()
                .map(|group| group.files.clone())
                .collect::<Vec<_>>()
        })
    });
    assert_eq!(groups.len(), 1, "{groups:?}");
    assert_eq!(groups[0].len(), 2);

    // The second copy's Keep button is drawn; keeping it makes the other one loose. (Clicks in a
    // modal are checked by hand: the test harness doesn't deliver them.)
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("duplicate-keep-0-1").is_some(),
        "the second copy's Keep button is drawn"
    );
    view.update(cx, |view, cx| view.keep_duplicate(0, 1, cx));
    let kept = view.update(cx, |view, _| {
        view.dup_dialog
            .as_ref()
            .and_then(|dialog| dialog.keep.first().copied())
    });
    assert_eq!(kept, Some(1));

    assert!(
        cx.debug_bounds("duplicates-delete").is_some(),
        "the delete button is drawn"
    );
    cx.update(|window, cx| {
        view.update(cx, |view, cx| view.delete_loose_duplicates(window, cx));
    });
    wait_shell_in(cx, "deleted", || !shell.ops().is_empty());
    assert_eq!(
        shell.ops(),
        [FileOp::Delete {
            paths: vec![PathBuf::from(r"C:\d\a.txt")],
            recycle: true,
        }]
    );
    assert!(
        view.update(cx, |view, _| view.dup_dialog.is_none()),
        "the dialog closed"
    );
}
