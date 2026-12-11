//! Batch rename: a rule turns the selection into new names, shown in the dialog before it runs.

use super::*;

#[gpui::test]
fn batch_rename_previews_and_renames(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\b",
        vec![file("a1.txt", 1), file("a2.txt", 1), file("keep.txt", 1)],
    );
    let shell = Arc::new(FakeShell::default());
    let (view, cx) = setup(cx, fs, Arc::clone(&shell), r"C:\b");
    wait_until(cx, &view, "load", loaded(r"C:\b"));
    view.update(cx, |view, _| {
        view.selection
            .select_names(["a1.txt", "a2.txt"].into_iter().map(Arc::<str>::from));
    });

    cx.dispatch_action(crate::explorer::BatchRename);
    wait_until(cx, &view, "dialog", |view| view.batch_rename.is_some());
    view.update(cx, |view, cx| {
        let dialog = view.batch_rename.as_ref().expect("dialog");
        dialog.find.update(cx, |input, cx| input.set_text("a", cx));
        dialog
            .replace
            .update(cx, |input, cx| input.set_text("Photo", cx));
        dialog
            .format
            .update(cx, |input, cx| input.set_text("{name}-{n}", cx));
        dialog
            .digits
            .update(cx, |input, cx| input.set_text("2", cx));
    });
    view.update(cx, Explorer::replan_batch_rename);
    cx.run_until_parked();
    let planned: Vec<(String, String)> = view.update(cx, |view, _| {
        view.batch_rename.as_ref().map_or_else(Vec::new, |dialog| {
            dialog
                .planned
                .iter()
                .map(|plan| (plan.old.clone(), plan.new.clone()))
                .collect()
        })
    });
    assert_eq!(
        planned,
        [
            ("a1.txt".to_owned(), "Photo1-01.txt".to_owned()),
            ("a2.txt".to_owned(), "Photo2-02.txt".to_owned())
        ]
    );

    view.update_in(cx, |view, window, cx| {
        view.apply_batch_rename(window, cx);
    });
    wait_shell_in(cx, "renamed", || !shell.ops().is_empty());
    assert_eq!(
        shell.ops(),
        [FileOp::RenameMany {
            items: vec![
                (PathBuf::from(r"C:\b\a1.txt"), "Photo1-01.txt".to_owned()),
                (PathBuf::from(r"C:\b\a2.txt"), "Photo2-02.txt".to_owned()),
            ],
        }]
    );
    assert!(view.update(cx, |view, _| view.batch_rename.is_none()));
}
