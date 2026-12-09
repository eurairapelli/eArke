//! Saved searches: named queries in `settings.json`, with the folder each starts in. The dialog
//! lists them, runs one, and saves, renames or removes them.

use std::path::PathBuf;

use gpui::{
    AnyElement, Context, Entity, FocusHandle, Focusable as _, KeyDownEvent, Subscription, Window,
    anchored, deferred, div, point, prelude::*, px,
};
use rust_i18n::t;

use super::{Explorer, scope::Scope};
use crate::components::{Button, ButtonVariant, Dialog, DialogButtons, DialogWidth};
use crate::net_dialog::{field, label};
use crate::settings::{MAX_SAVED_SEARCHES, SavedSearch, SettingsStore};
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

pub(crate) struct State {
    pub(crate) focus: FocusHandle,
    pub(crate) name: Entity<TextInput>,
    pub(crate) entries: Vec<SavedSearch>,
    pub(crate) selected: Option<usize>,
    /// Opened to save the current search: Enter in the name field saves it.
    pub(crate) saving: bool,
    _name: Subscription,
}

impl Explorer {
    /// The saved searches dialog (`save_new`: the name field starts with the current search).
    pub(super) fn start_saved_searches(
        &mut self,
        save_new: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = SettingsStore::global(cx)
            .read(cx)
            .settings
            .saved_searches
            .clone();
        let name = cx.new(|cx| TextInput::new("", cx).key_stop());
        if save_new && !self.query.trim().is_empty() {
            let text = self.query.clone();
            name.update(cx, |input, cx| input.set_text(text, cx));
        }
        let name_sub =
            cx.subscribe_in(
                &name,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Confirm => this.saved_search_confirmed(window, cx),
                    InputEvent::Cancel => {
                        this.close_saved_searches(cx);
                        window.focus(&this.list_focus, cx);
                    }
                    InputEvent::Changed => {}
                },
            );
        let focus = cx.focus_handle();
        self.saved_searches = Some(State {
            focus,
            name: name.clone(),
            entries,
            selected: None,
            saving: save_new,
            _name: name_sub,
        });
        window.focus(&name.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn close_saved_searches(&mut self, cx: &mut Context<Self>) {
        if self.saved_searches.take().is_some() {
            cx.notify();
        }
    }

    /// Enter in the name field: save when the dialog was opened for that, else rename the selected
    /// search, or run it when nothing is selected.
    fn saved_search_confirmed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (saving, selected) = self
            .saved_searches
            .as_ref()
            .map_or((false, None), |state| (state.saving, state.selected));
        if saving {
            self.save_current_search(cx);
        } else if selected.is_some() {
            self.rename_saved_search(cx);
        } else {
            self.open_saved_search(window, cx);
        }
    }

    /// The query and scope the current box would save.
    fn search_to_save(&self) -> (String, Option<PathBuf>) {
        let scope = if self.active_scope() == Scope::Computer {
            None
        } else {
            self.search
                .within
                .clone()
                .or_else(|| self.current_path().map(PathBuf::from))
        };
        (self.query.clone(), scope)
    }

    /// "Save this search": the name typed, or the query itself.
    pub(crate) fn save_current_search(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.saved_searches.as_ref() else {
            return;
        };
        let typed = state.name.read(cx).text().trim().to_owned();
        let (query, scope) = self.search_to_save();
        let query = query.trim().to_owned();
        if query.is_empty() {
            self.notice.text = Some(t!("saved.nothing_to_save").into_owned());
            cx.notify();
            return;
        }
        if state.entries.len() >= MAX_SAVED_SEARCHES {
            self.notice.text = Some(t!("saved.full", max = MAX_SAVED_SEARCHES).into_owned());
            cx.notify();
            return;
        }
        let name = if typed.is_empty() {
            query.trim_matches('*').trim().to_owned()
        } else {
            typed
        };
        let name = clean_name(&name).unwrap_or_else(|| query.clone());
        let entry = SavedSearch {
            name: name.clone(),
            query,
            scope,
        };
        let name_input = if let Some(state) = self.saved_searches.as_mut() {
            state.entries.push(entry);
            state.selected = Some(state.entries.len() - 1);
            state.saving = false;
            Some(state.name.clone())
        } else {
            None
        };
        if let Some(input) = name_input {
            input.update(cx, |input, cx| input.set_text("", cx));
        }
        self.store_saved_searches(cx);
        self.notice.text = Some(t!("saved.saved", name = name.as_str()).into_owned());
        cx.notify();
    }

    pub(crate) fn rename_saved_search(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.saved_searches.as_mut() else {
            return;
        };
        let Some(ix) = state.selected else { return };
        let Some(name) = clean_name(state.name.read(cx).text()) else {
            self.notice.text = Some(t!("saved.name_empty").into_owned());
            cx.notify();
            return;
        };
        if let Some(entry) = state.entries.get_mut(ix) {
            entry.name = name;
        }
        self.store_saved_searches(cx);
        cx.notify();
    }

    pub(crate) fn remove_saved_search(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.saved_searches.as_mut() else {
            return;
        };
        let Some(ix) = state.selected else { return };
        if ix < state.entries.len() {
            state.entries.remove(ix);
        }
        state.selected = if state.entries.is_empty() {
            None
        } else {
            Some(ix.min(state.entries.len() - 1))
        };
        self.store_saved_searches(cx);
        cx.notify();
    }

    /// Runs the selected search in this tab: its folder, its query, its scope.
    pub(crate) fn open_saved_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self
            .saved_searches
            .as_ref()
            .and_then(|state| state.selected)
        else {
            return;
        };
        let Some(entry) = self
            .saved_searches
            .as_ref()
            .and_then(|state| state.entries.get(ix))
            .cloned()
        else {
            return;
        };
        let global = entry.scope.is_none();
        // Going to the folder clears the box: set it after.
        if let Some(folder) = &entry.scope {
            self.navigate(folder.clone(), arke_core::NavKind::New, cx);
        }
        self.filter_input
            .update(cx, |input, cx| input.set_text(entry.query.clone(), cx));
        self.query = entry.query;
        self.search.within = entry.scope.clone();
        if !self.search.mode {
            self.set_search_mode(true, cx);
        }
        self.update_search(cx);
        self.set_scope(
            if global {
                Scope::Computer
            } else {
                Scope::Subfolders
            },
            cx,
        );
        self.close_saved_searches(cx);
        window.focus(&self.list_focus, cx);
    }

    fn store_saved_searches(&self, cx: &mut Context<Self>) {
        let entries = self
            .saved_searches
            .as_ref()
            .map_or_else(Vec::new, |state| state.entries.clone());
        SettingsStore::global(cx).update(cx, |store, cx| {
            store.update(|settings| settings.saved_searches = entries, cx);
        });
    }

    pub(super) fn saved_searches_action(
        &mut self,
        _: &super::SavedSearches,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_saved_searches(false, window, cx);
    }

    pub(super) fn save_search_action(
        &mut self,
        _: &super::SaveSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_saved_searches(true, window, cx);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one dialog: the list, the name and the buttons in one place"
    )]
    pub(super) fn render_saved_searches(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.saved_searches.as_ref()?;
        let message = t!(
            "saved.count",
            count = arke_core::format::format_count(state.entries.len())
        )
        .into_owned();
        let mut body = div().flex().flex_col().gap(theme::s_8());
        if state.entries.is_empty() {
            body = body.child(
                div()
                    .text_size(theme::fs_12())
                    .text_color(theme::text_muted())
                    .child(t!("saved.empty")),
            );
        } else {
            let mut list = div()
                .id("saved-searches")
                .max_h(px(260.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(theme::s_4());
            let this = cx.entity().downgrade();
            for (ix, entry) in state.entries.iter().enumerate() {
                let selected = state.selected == Some(ix);
                let label = format!("{} - {}", entry.name, entry.query);
                let handle = this.clone();
                list = list.child(
                    Button::new(("saved-search", ix), label)
                        .variant(if selected {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Subtle
                        })
                        .key_stop()
                        .on_click(move |_, _, cx| {
                            let _ = handle.update(cx, |this, cx| {
                                if let Some(state) = this.saved_searches.as_mut() {
                                    state.selected = Some(ix);
                                }
                                cx.notify();
                            });
                        }),
                );
            }
            body = body.child(list);
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(label(t!("saved.name")))
                .child(field(&state.name, window, cx))
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_subtle())
                        .child(t!("saved.hint")),
                ),
        );
        let selected = state.selected.is_some();
        let save = Button::new("saved-search-save", t!("saved.save_current"))
            .variant(ButtonVariant::Subtle)
            .key_stop()
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.save_current_search(cx);
            }));
        let rename = Button::new("saved-search-rename", t!("saved.rename"))
            .variant(ButtonVariant::Subtle)
            .key_stop()
            .disabled(!selected)
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.rename_saved_search(cx);
            }));
        let remove = Button::new("saved-search-remove", t!("saved.remove"))
            .variant(ButtonVariant::Subtle)
            .key_stop()
            .disabled(!selected)
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                this.remove_saved_search(cx);
            }));
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(theme::s_4())
                .child(save)
                .child(rename)
                .child(remove),
        );
        let close = Button::new("saved-search-close", t!("confirm.cancel"))
            .key_stop()
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.close_saved_searches(cx);
                window.focus(&this.list_focus, cx);
            }));
        let open = Button::new("saved-search-open", t!("saved.open"))
            .variant(ButtonVariant::Primary)
            .key_stop()
            .disabled(!selected)
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.open_saved_search(window, cx);
                window.focus(&this.list_focus, cx);
            }));
        let dialog = Dialog::new("saved-searches-dialog", t!("saved.title"))
            .width(DialogWidth::Form)
            .message(message)
            .child(body)
            .focus_scope(&state.focus)
            .buttons(DialogButtons::new(close, open))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_saved_searches(cx);
                    window.focus(&this.list_focus, cx);
                    cx.stop_propagation();
                }
            }));
        Some(
            deferred(anchored().position(point(px(0.), px(0.))).child(dialog))
                .with_priority(2)
                .into_any_element(),
        )
    }
}

/// A name as stored: trimmed and collapsed, at most 80 characters.
fn clean_name(name: &str) -> Option<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    (!name.is_empty() && name.chars().count() <= 80).then_some(name)
}
