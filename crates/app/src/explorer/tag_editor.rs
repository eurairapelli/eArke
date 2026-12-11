//! The "Tags" dialog (Alt+T): the tags on the selection as check boxes, a field for a new one.
//! Changes go to the tag store at once, so closing the dialog never loses them.

use std::path::PathBuf;

use gpui::{
    AnyElement, Context, Entity, FocusHandle, Focusable as _, KeyDownEvent, Subscription, Window,
    anchored, deferred, div, point, prelude::*, px,
};
use rust_i18n::t;

use super::Explorer;
use crate::components::{
    Button, ButtonVariant, CheckState, Checkbox, Dialog, DialogButtons, DialogWidth,
};
use crate::net_dialog::{field, label};
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// Most paths the editor takes at once; a tag change on more is rare and slow to show.
const MAX_PATHS: usize = 5_000;

pub(crate) struct State {
    pub(crate) focus: FocusHandle,
    pub(crate) input: Entity<TextInput>,
    pub(crate) paths: Vec<PathBuf>,
    /// Every tag on any of `paths`, and how many of them have it.
    pub(crate) tags: Vec<(String, usize)>,
    _input: Subscription,
}

impl Explorer {
    /// Alt+T: the tag editor for the selection.
    pub(super) fn edit_tags_action(
        &mut self,
        _: &super::EditTags,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_tag_editor(window, cx);
    }

    /// Opens the tag editor on the selection.
    pub(super) fn start_tag_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.archive.is_some() {
            self.notice.text = Some(t!("tags.real_files").into_owned());
            cx.notify();
            return;
        }
        let mut paths: Vec<PathBuf> = self
            .selected_targets()
            .into_iter()
            .map(|(path, _)| path)
            .take(MAX_PATHS)
            .collect();
        // Nothing picked: the folder shown, as Properties would.
        if paths.is_empty()
            && let Some(folder) = self.current_path()
        {
            paths.push(folder.to_path_buf());
        }
        if paths.is_empty() {
            return;
        }
        let tags = crate::tags::TagStore::global(cx)
            .read(cx)
            .tag_states(&paths);
        let input = cx.new(|cx| TextInput::new("", cx).key_stop());
        let input_sub = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Confirm => this.add_typed_tag(cx),
                InputEvent::Cancel => {
                    this.close_tag_editor(cx);
                    window.focus(&this.list_focus, cx);
                }
                InputEvent::Changed => {}
            },
        );
        let focus = cx.focus_handle();
        self.tag_editor = Some(State {
            focus,
            input: input.clone(),
            paths,
            tags,
            _input: input_sub,
        });
        window.focus(&input.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn close_tag_editor(&mut self, cx: &mut Context<Self>) {
        if self.tag_editor.take().is_some() {
            cx.notify();
        }
    }

    /// Adds what the field says (Enter) to every selected path.
    fn add_typed_tag(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.tag_editor.as_ref() else {
            return;
        };
        let Some(tag) = crate::tags::clean_tag(state.input.read(cx).text()) else {
            return;
        };
        self.change_tags(&[tag], &[], cx);
        if let Some(state) = self.tag_editor.as_ref() {
            state.input.update(cx, |input, cx| input.set_text("", cx));
        }
    }

    /// A check box was clicked: every path gets the tag, or loses it.
    fn toggle_tag(&mut self, tag: String, add: bool, cx: &mut Context<Self>) {
        if add {
            self.change_tags(&[tag], &[], cx);
        } else {
            self.change_tags(&[], &[tag], cx);
        }
    }

    fn change_tags(&mut self, add: &[String], remove: &[String], cx: &mut Context<Self>) {
        let Some(state) = self.tag_editor.as_ref() else {
            return;
        };
        let paths = state.paths.clone();
        let added = crate::tags::TagStore::global(cx).update(cx, |store, cx| {
            let added = store.change(&paths, add, remove);
            cx.notify();
            added
        });
        if !added {
            self.notice.text = Some(t!("tags.full", max = crate::tags::MAX_ENTRIES).into_owned());
        }
        if let Some(state) = self.tag_editor.as_mut() {
            state.tags = crate::tags::TagStore::global(cx)
                .read(cx)
                .tag_states(&state.paths);
        }
        // A `tag:` filter on screen may now match another set of files.
        self.ensure_filtered(cx);
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one dialog: the tags, the other tags and the field, in one place"
    )]
    pub(super) fn render_tag_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.tag_editor.as_ref()?;
        let message = t!(
            "tags.count",
            count = arke_core::format::format_count(state.paths.len())
        )
        .into_owned();
        let mut body = div().flex().flex_col().gap(theme::s_8());
        if state.tags.is_empty() {
            body = body.child(
                div()
                    .text_size(theme::fs_12())
                    .text_color(theme::text_muted())
                    .child(t!("tags.none")),
            );
        } else {
            let mut list = div()
                .id("tag-editor-list")
                .max_h(px(240.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(label(t!("tags.on_selection")));
            let this = cx.entity().downgrade();
            for (ix, (tag, count)) in state.tags.iter().enumerate() {
                let check = if *count == state.paths.len() {
                    CheckState::Checked
                } else if *count == 0 {
                    CheckState::Unchecked
                } else {
                    CheckState::Mixed
                };
                let name = tag.clone();
                let add = *count != state.paths.len();
                let handle = this.clone();
                list = list.child(
                    Checkbox::new(("tag-editor", ix), tag.clone(), check)
                        .key_stop()
                        .on_toggle(move |_checked, _, cx| {
                            let _ = handle.update(cx, |this, cx| {
                                this.toggle_tag(name.clone(), add, cx);
                            });
                        }),
                );
            }
            body = body.child(list);
        }
        // Tags used elsewhere: one click adds them, so a name already in use is spelled the same.
        let all = crate::tags::TagStore::global(cx).read(cx).all_tags();
        let extra: Vec<String> = all
            .into_iter()
            .filter(|tag| {
                !state
                    .tags
                    .iter()
                    .any(|(known, _)| known.eq_ignore_ascii_case(tag))
            })
            .take(12)
            .collect();
        if !extra.is_empty() {
            let this = cx.entity().downgrade();
            let mut row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(theme::s_4())
                .child(label(t!("tags.all")));
            for (ix, tag) in extra.into_iter().enumerate() {
                let name = tag.clone();
                let handle = this.clone();
                row = row.child(
                    Button::new(("tag-editor-all", ix), tag)
                        .variant(ButtonVariant::Subtle)
                        .key_stop()
                        .on_click(move |_, _, cx| {
                            let _ = handle.update(cx, |this, cx| {
                                this.toggle_tag(name.clone(), true, cx);
                            });
                        }),
                );
            }
            body = body.child(row);
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(label(t!("tags.add")))
                .child(field(&state.input, window, cx))
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_subtle())
                        .child(t!("tags.hint")),
                ),
        );
        let close = Button::new("tags-close", t!("confirm.cancel"))
            .key_stop()
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.close_tag_editor(cx);
                window.focus(&this.list_focus, cx);
            }));
        let done = Button::new("tags-done", t!("tags.done"))
            .variant(ButtonVariant::Primary)
            .key_stop()
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.close_tag_editor(cx);
                window.focus(&this.list_focus, cx);
            }));
        let dialog = Dialog::new("tag-editor", t!("tags.title"))
            .width(DialogWidth::Form)
            .message(message)
            .child(body)
            .focus_scope(&state.focus)
            .buttons(DialogButtons::new(close, done))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_tag_editor(cx);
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
