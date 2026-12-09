//! Tags: the `tag:` filter over the folder shown and the subfolder search, and the editor.

use super::*;

fn tag(cx: &mut VisualTestContext, paths: &[&str], tags: &[&str]) {
    let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let tags: Vec<String> = tags.iter().map(|t| (*t).to_owned()).collect();
    cx.update(|_, cx| {
        crate::tags::TagStore::global(cx).update(cx, |store, cx| {
            store.change(&paths, &tags, &[]);
            cx.notify();
        });
    });
}

fn tags_of(cx: &mut VisualTestContext, path: &str) -> Vec<String> {
    cx.update(|_, cx| {
        crate::tags::TagStore::global(cx)
            .read(cx)
            .tags_for(Path::new(path))
    })
}

#[gpui::test]
fn the_tag_filter_keeps_only_tagged_files(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(
        r"C:\t",
        vec![file("a.txt", 1), file("b.txt", 1), dir("sub")],
    );
    fs.insert_dir(r"C:\t\sub", vec![file("c.txt", 1)]);
    let (view, cx) = setup(cx, fs, Arc::default(), r"C:\t");
    wait_until(cx, &view, "load", loaded(r"C:\t"));
    tag(cx, &[r"C:\t\a.txt"], &["tax"]);

    cx.dispatch_action(FocusFilter);
    cx.simulate_input("tag:tax");
    wait_until(cx, &view, "filtered", |view| view_names(view) == ["a.txt"]);
    // A name term still applies, next to the tag.
    cx.simulate_input(" b");
    wait_until(cx, &view, "name and tag", |view| {
        view_names(view).is_empty()
    });
    assert_eq!(tags_of(cx, r"C:\t\a.txt"), vec!["tax".to_owned()]);
}

#[gpui::test]
fn the_subfolder_search_finds_tagged_files(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\s", vec![file("a.txt", 1), file("b.txt", 1)]);
    fs.insert_dir(r"C:\s\sub", vec![file("c.txt", 1)]);
    let (view, cx) = setup(cx, fs, Arc::default(), r"C:\s");
    wait_until(cx, &view, "load", loaded(r"C:\s"));
    tag(cx, &[r"C:\s\a.txt", r"C:\s\sub\c.txt"], &["tax"]);

    cx.dispatch_action(FocusSearch);
    cx.simulate_input("tag:tax");
    wait_until(cx, &view, "results", |view| {
        view.search.results.as_ref().is_some_and(|results| {
            !results.searching
                && results.hits.len() == 2
                && results.hits.iter().all(|hit| hit.rel.ends_with(".txt"))
        })
    });
    let mut hits: Vec<String> = view.update(cx, |view, _| {
        view.search
            .results
            .as_ref()
            .map_or_else(Vec::new, |results| {
                results.hits.iter().map(|hit| hit.rel.to_string()).collect()
            })
    });
    hits.sort();
    assert_eq!(hits, ["a.txt", r"sub\c.txt"]);
}

#[gpui::test]
fn the_editor_adds_a_typed_tag(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\e", vec![file("a.txt", 1), file("b.txt", 1)]);
    let (view, cx) = setup(cx, fs, Arc::default(), r"C:\e");
    wait_until(cx, &view, "load", loaded(r"C:\e"));
    tag(cx, &[r"C:\e\a.txt"], &["tax"]);
    view.update(cx, |view, _| {
        view.selection
            .select_names(["a.txt"].into_iter().map(Arc::<str>::from));
    });

    cx.dispatch_action(crate::explorer::EditTags);
    wait_until(cx, &view, "editor", |view| view.tag_editor.is_some());
    let shown = view.update(cx, |view, _| {
        view.tag_editor
            .as_ref()
            .map_or_else(Vec::new, |state| state.tags.clone())
    });
    assert_eq!(shown, [("tax".to_owned(), 1)]);

    view.update(cx, |view, cx| {
        let state = view.tag_editor.as_ref().expect("editor");
        state
            .input
            .update(cx, |input, cx| input.set_text("new tag", cx));
    });
    cx.simulate_keystrokes("enter");
    wait_until(cx, &view, "tag added", |view| {
        view.tag_editor.as_ref().is_some_and(|state| {
            state
                .tags
                .iter()
                .any(|(tag, count)| tag == "new tag" && *count == 1)
        })
    });
    assert_eq!(
        tags_of(cx, r"C:\e\a.txt"),
        vec!["tax".to_owned(), "new tag".to_owned()]
    );
    // The field is empty again, ready for the next tag.
    let text = view.update(cx, |view, cx| {
        view.tag_editor
            .as_ref()
            .map_or_else(String::new, |state| state.input.read(cx).text().to_owned())
    });
    assert!(text.is_empty());
}
