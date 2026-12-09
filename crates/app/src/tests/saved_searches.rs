//! Saved searches: saving the box's search, opening it again, renaming and removing it.

use super::*;

fn saved(cx: &mut VisualTestContext) -> Vec<crate::settings::SavedSearch> {
    cx.update(|_, cx| {
        crate::settings::SettingsStore::global(cx)
            .read(cx)
            .settings
            .saved_searches
            .clone()
    })
}

#[gpui::test]
fn a_search_is_saved_opened_renamed_and_removed(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\ss", vec![file("report.txt", 1)]);
    let (view, cx) = setup(cx, fs, Arc::default(), r"C:\ss");
    wait_until(cx, &view, "load", loaded(r"C:\ss"));

    cx.dispatch_action(FocusFilter);
    cx.simulate_input("report");
    cx.dispatch_action(crate::explorer::SaveSearch);
    wait_until(cx, &view, "save dialog", |view| {
        view.saved_searches.is_some()
    });
    // The name starts as the search itself; type another one and press Enter.
    let prefilled = view.update(cx, |view, cx| {
        view.saved_searches
            .as_ref()
            .map_or_else(String::new, |state| state.name.read(cx).text().to_owned())
    });
    assert_eq!(prefilled, "report");
    view.update(cx, |view, cx| {
        let state = view.saved_searches.as_ref().expect("dialog");
        state
            .name
            .update(cx, |input, cx| input.set_text("My report", cx));
    });
    cx.simulate_keystrokes("enter");
    wait_until(cx, &view, "saved", |view| {
        view.saved_searches
            .as_ref()
            .is_some_and(|state| state.entries.len() == 1)
    });
    let entry = saved(cx).remove(0);
    assert_eq!(entry.name, "My report");
    assert_eq!(entry.query, "report");
    assert_eq!(entry.scope, Some(PathBuf::from(r"C:\ss")));
    assert!(view.update(cx, |view, _| {
        view.saved_searches
            .as_ref()
            .is_some_and(|state| state.entries.len() == 1)
    }));

    // Opening it puts the query back in the box and searches the folder below it.
    view.update_in(cx, |view, window, cx| {
        view.saved_searches.as_mut().expect("dialog").selected = Some(0);
        view.open_saved_search(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(view.update(cx, |view, _| view.query.clone()), "report");
    assert!(view.update(cx, |view, _| view.search.mode));
    assert_eq!(
        view.update(cx, |view, _| view.active_scope()),
        crate::explorer::scope::Scope::Subfolders
    );
    assert!(view.update(cx, |view, _| view.saved_searches.is_none()));

    // Renaming writes the settings.
    cx.dispatch_action(crate::explorer::SavedSearches);
    wait_until(cx, &view, "list", |view| view.saved_searches.is_some());
    view.update(cx, |view, cx| {
        let state = view.saved_searches.as_mut().expect("dialog");
        state.selected = Some(0);
        let name = state.name.clone();
        name.update(cx, |input, cx| input.set_text("Renamed", cx));
        view.rename_saved_search(cx);
    });
    assert_eq!(saved(cx)[0].name, "Renamed");

    // Removing it leaves no saved searches (and no entry in the dialog).
    view.update(cx, Explorer::remove_saved_search);
    assert!(saved(cx).is_empty());
    assert!(view.update(cx, |view, _| {
        view.saved_searches
            .as_ref()
            .is_some_and(|state| state.entries.is_empty())
    }));
}
