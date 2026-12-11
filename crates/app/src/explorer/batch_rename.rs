//! The "Batch rename" dialog: find and replace (plain or regular), a format with placeholders,
//! numbering, a preview, and saved presets.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable as _, KeyDownEvent, Subscription,
    Window, anchored, deferred, div, point, prelude::*, px,
};
use rust_i18n::t;

use super::{AppEvent, Explorer, spawn_thread};
use crate::batch_rename::{Item, Planned, RenamePreset, Rule};
use crate::components::{
    Button, ButtonVariant, Checkbox, Dialog, DialogButtons, DialogWidth, IconButton, IconButtonSize,
};
use crate::net_dialog::{field, label};
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// Most preview rows the dialog draws.
const MAX_PREVIEW: usize = 100;
/// Most presets kept.
const MAX_PRESETS: usize = 10;

/// A dialog's number: dates read in the background only reach the dialog they were read for.
static NEXT_BATCH: AtomicU64 = AtomicU64::new(1);

pub(crate) struct DialogState {
    pub(crate) focus: FocusHandle,
    pub(crate) find: Entity<TextInput>,
    pub(crate) replace: Entity<TextInput>,
    pub(crate) format: Entity<TextInput>,
    pub(crate) start: Entity<TextInput>,
    pub(crate) digits: Entity<TextInput>,
    pub(crate) preset_name: Entity<TextInput>,
    pub(crate) regex: bool,
    pub(crate) saving_preset: bool,
    pub(crate) folder: PathBuf,
    pub(crate) items: Vec<Item>,
    pub(crate) planned: Vec<Planned>,
    pub(crate) token: u64,
    _inputs: Vec<Subscription>,
}

impl Explorer {
    /// Opens the batch rename dialog on the selected files and folders of the folder shown.
    pub(super) fn start_batch_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.archive.is_some() {
            self.notice.text = Some(t!("batch.real_files").into_owned());
            cx.notify();
            return;
        }
        if self.search.mode {
            return;
        }
        let Some(folder) = self.current_path().map(Path::to_path_buf) else {
            return;
        };
        let Some(view) = self.view() else { return };
        let items: Vec<Item> = self
            .selected_targets()
            .into_iter()
            .filter_map(|(path, name)| {
                let entry = view.iter().find(|entry| entry.name == name)?;
                Some(Item {
                    path,
                    name: name.to_string(),
                    is_dir: entry.is_dir_like(),
                    date: entry.modified.and_then(crate::platform::sys::local_date),
                })
            })
            .collect();
        if items.is_empty() {
            self.notice.text = Some(t!("batch.select_files").into_owned());
            cx.notify();
            return;
        }
        let find = Self::batch_input("batch-find", window, cx);
        let replace = Self::batch_input("batch-replace", window, cx);
        let format = Self::batch_input("batch-format", window, cx);
        format.update(cx, |input, cx| input.set_text("{name}", cx));
        let start = Self::batch_input("batch-start", window, cx);
        start.update(cx, |input, cx| input.set_text("1", cx));
        let digits = Self::batch_input("batch-digits", window, cx);
        digits.update(cx, |input, cx| input.set_text("2", cx));
        let preset_name = Self::batch_input("batch-preset-name", window, cx);
        let mut inputs = Vec::new();
        for input in [&find, &replace, &format, &start, &digits] {
            inputs.push(cx.subscribe_in(input, window, Self::batch_input_changed));
        }
        inputs.push(cx.subscribe_in(
            &preset_name,
            window,
            |this, _: &Entity<TextInput>, event: &InputEvent, _: &mut Window, cx| {
                if matches!(event, InputEvent::Confirm) {
                    this.save_rename_preset(cx);
                }
            },
        ));
        let focus = cx.focus_handle();
        let token = NEXT_BATCH.fetch_add(1, Ordering::Relaxed) + 1;
        let sources: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        self.batch_rename = Some(DialogState {
            focus,
            find: find.clone(),
            replace,
            format,
            start,
            digits,
            preset_name,
            regex: false,
            saving_preset: false,
            folder,
            items,
            planned: Vec::new(),
            token,
            _inputs: inputs,
        });
        let tx = self.events_tx.clone();
        spawn_thread("batch-dates", move || {
            let dates: Vec<(usize, (i32, u32, u32))> = sources
                .iter()
                .enumerate()
                .filter_map(|(ix, path)| {
                    crate::batch_rename::embedded_date(path).map(|date| (ix, date))
                })
                .collect();
            let _ = tx.send(AppEvent::BatchRenameDates { token, dates });
        });
        self.replan_batch_rename(cx);
        if let Some(state) = self.batch_rename.as_ref() {
            window.focus(&state.find.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn batch_input(
        _id: &'static str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        cx.new(|cx| TextInput::new("", cx).key_stop())
    }

    fn batch_input_changed(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed => self.replan_batch_rename(cx),
            InputEvent::Cancel => {
                self.close_batch_rename_to_list(cx);
                window.focus(&self.list_focus, cx);
            }
            InputEvent::Confirm => {
                if self.batch_rename_valid() {
                    self.apply_batch_rename(window, cx);
                }
            }
        }
    }

    pub(super) fn close_batch_rename_to_list(&mut self, cx: &mut Context<Self>) {
        if self.batch_rename.take().is_some() {
            cx.notify();
        }
    }

    /// The rule the fields say now.
    fn batch_rule(&self, cx: &App) -> Rule {
        let Some(state) = self.batch_rename.as_ref() else {
            return Rule::default();
        };
        Rule {
            find: state.find.read(cx).text().to_owned(),
            replace: state.replace.read(cx).text().to_owned(),
            regex: state.regex,
            format: state.format.read(cx).text().to_owned(),
            start: state
                .start
                .read(cx)
                .text()
                .trim()
                .parse()
                .unwrap_or(1)
                .max(1),
            digits: state
                .digits
                .read(cx)
                .text()
                .trim()
                .parse()
                .unwrap_or(2)
                .clamp(1, 9),
        }
    }

    pub(crate) fn replan_batch_rename(&mut self, cx: &mut Context<Self>) {
        let names: Vec<String> = self.view().map_or_else(Vec::new, |view| {
            view.iter().map(|entry| entry.name.to_string()).collect()
        });
        let Some(state) = self.batch_rename.as_mut() else {
            return;
        };
        let rule = Rule {
            find: state.find.read(cx).text().to_owned(),
            replace: state.replace.read(cx).text().to_owned(),
            regex: state.regex,
            format: state.format.read(cx).text().to_owned(),
            start: state
                .start
                .read(cx)
                .text()
                .trim()
                .parse()
                .unwrap_or(1)
                .max(1),
            digits: state
                .digits
                .read(cx)
                .text()
                .trim()
                .parse()
                .unwrap_or(2)
                .clamp(1, 9),
        };
        let taken = crate::batch_rename::taken(&state.items, &names);
        state.planned = crate::batch_rename::plan(&state.items, &rule, &taken);
        cx.notify();
    }

    fn batch_rename_valid(&self) -> bool {
        self.batch_rename.as_ref().is_some_and(|state| {
            !state.planned.is_empty()
                && state.planned.iter().all(|plan| plan.problem.is_none())
                && state.planned.iter().any(Planned::changes)
        })
    }

    pub(crate) fn apply_batch_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.batch_rename.take() else {
            return;
        };
        window.focus(&self.list_focus, cx);
        let items: Vec<(PathBuf, String)> = state
            .planned
            .iter()
            .filter(|plan| plan.changes())
            .map(|plan| (plan.path.clone(), plan.new.clone()))
            .collect();
        if items.is_empty() {
            return;
        }
        self.run_batch_rename(state.folder, items, cx);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the dialog's presets, fields, preview and buttons in one place"
    )]
    pub(super) fn render_batch_rename(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.batch_rename.as_ref()?;
        let valid = state.planned.iter().all(|plan| plan.problem.is_none())
            && state.planned.iter().any(Planned::changes);
        let message = t!(
            "batch.preview",
            count = arke_core::format::format_count(state.planned.len())
        )
        .into_owned();
        let mut body = div().flex().flex_col().gap(theme::s_8());
        // Presets.
        let presets: Vec<RenamePreset> = crate::settings::SettingsStore::global(cx)
            .read(cx)
            .settings
            .rename_presets
            .clone();
        if !presets.is_empty() {
            let mut row = div().flex().flex_wrap().items_center().gap(theme::s_4());
            row = row.child(label(t!("batch.presets")));
            for (ix, preset) in presets.iter().enumerate() {
                let name = preset.name.clone();
                let apply = name.clone();
                row = row.child(
                    Button::new(("batch-preset", ix), name.clone())
                        .variant(ButtonVariant::Subtle)
                        .key_stop()
                        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                            this.apply_rename_preset(apply.clone(), cx);
                        })),
                );
                row = row.child(
                    IconButton::new(
                        ("batch-preset-delete", ix),
                        crate::assets::Icon::Close,
                        t!("batch.delete_preset"),
                    )
                    .size(IconButtonSize::Small)
                    .quiet()
                    .on_click(cx.listener(
                        move |_this, _: &gpui::ClickEvent, _, cx| {
                            Self::delete_rename_preset(name.clone(), cx);
                        },
                    )),
                );
            }
            body = body.child(row);
        }
        if state.saving_preset {
            let save = Button::new("batch-preset-save", t!("batch.save_preset"))
                .key_stop()
                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                    this.save_rename_preset(cx);
                }));
            body = body.child(
                div()
                    .flex()
                    .items_end()
                    .gap(theme::s_4())
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .child(label(t!("batch.preset_name")))
                            .child(field(&state.preset_name, window, cx)),
                    )
                    .child(save),
            );
        } else {
            body = body.child(
                Button::new("batch-preset-new", t!("batch.new_preset"))
                    .variant(ButtonVariant::Subtle)
                    .key_stop()
                    .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                        if let Some(state) = this.batch_rename.as_mut() {
                            state.saving_preset = true;
                            let focus = state.preset_name.focus_handle(cx);
                            window.focus(&focus, cx);
                            cx.notify();
                        }
                    })),
            );
        }
        // Find, replace and regex.
        let this = cx.entity().downgrade();
        body = body
            .child(
                div()
                    .flex()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .child(label(t!("batch.find")))
                            .child(field(&state.find, window, cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .child(label(t!("batch.replace")))
                            .child(field(&state.replace, window, cx)),
                    ),
            )
            .child(
                Checkbox::new("batch-regex", t!("batch.regex"), state.regex)
                    .key_stop()
                    .on_toggle(move |checked, _, cx| {
                        let _ = this.update(cx, |this, cx| {
                            if let Some(state) = this.batch_rename.as_mut() {
                                state.regex = checked;
                            }
                            this.replan_batch_rename(cx);
                        });
                    }),
            );
        // Format and numbering.
        body = body
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(label(t!("batch.format")))
                    .child(field(&state.format, window, cx))
                    .child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_muted())
                            .child(t!("batch.tokens")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .w(px(90.))
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .child(label(t!("batch.start")))
                            .child(field(&state.start, window, cx)),
                    )
                    .child(
                        div()
                            .w(px(90.))
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .child(label(t!("batch.digits")))
                            .child(field(&state.digits, window, cx)),
                    ),
            );
        let mut list = div()
            .id("batch-preview")
            .max_h(px(220.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .border_t_1()
            .border_color(theme::line());
        for plan in state.planned.iter().take(MAX_PREVIEW) {
            let (tone, line) = match &plan.problem {
                Some(problem) => (
                    theme::danger(),
                    t!(
                        "batch.problem",
                        old = plan.old,
                        new = plan.new,
                        problem = problem
                    )
                    .into_owned(),
                ),
                None if plan.new == plan.old => (
                    theme::text_muted(),
                    t!("batch.same", name = plan.old).into_owned(),
                ),
                None => (
                    theme::text(),
                    t!("batch.change", old = plan.old, new = plan.new).into_owned(),
                ),
            };
            list = list.child(
                div()
                    .text_size(theme::fs_12())
                    .text_color(tone)
                    .truncate()
                    .child(line),
            );
        }
        body = body.child(list);
        let cancel = Button::new("batch-cancel", t!("confirm.cancel"))
            .key_stop()
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.close_batch_rename_to_list(cx);
                window.focus(&this.list_focus, cx);
            }));
        let rename = Button::new("batch-rename", t!("batch.rename"))
            .variant(ButtonVariant::Primary)
            .key_stop()
            .disabled(!valid)
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.apply_batch_rename(window, cx);
            }));
        let dialog = Dialog::new("batch-rename", t!("batch.title"))
            .width(DialogWidth::Form)
            .message(message)
            .child(body)
            .focus_scope(&state.focus)
            .buttons(DialogButtons::new(cancel, rename))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_batch_rename_to_list(cx);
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

    fn apply_rename_preset(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(preset) = crate::settings::SettingsStore::global(cx)
            .read(cx)
            .settings
            .rename_presets
            .iter()
            .find(|preset| preset.name == name)
            .cloned()
        else {
            return;
        };
        let rule = preset.rule();
        if let Some(state) = self.batch_rename.as_mut() {
            state
                .find
                .update(cx, |input, cx| input.set_text(&rule.find, cx));
            state
                .replace
                .update(cx, |input, cx| input.set_text(&rule.replace, cx));
            state
                .format
                .update(cx, |input, cx| input.set_text(&rule.format, cx));
            state
                .start
                .update(cx, |input, cx| input.set_text(rule.start.to_string(), cx));
            state
                .digits
                .update(cx, |input, cx| input.set_text(rule.digits.to_string(), cx));
            state.regex = rule.regex;
            state.saving_preset = false;
        }
        self.replan_batch_rename(cx);
    }

    /// Dates read from EXIF/ID3 arrived: put them in the items and plan again, if this is still
    /// the dialog they were read for.
    pub(super) fn batch_rename_dates(
        &mut self,
        token: u64,
        dates: Vec<(usize, (i32, u32, u32))>,
        cx: &mut Context<Self>,
    ) {
        {
            let Some(state) = self.batch_rename.as_mut() else {
                return;
            };
            if state.token != token {
                return;
            }
            for (ix, date) in dates {
                if let Some(item) = state.items.get_mut(ix) {
                    item.date = Some(date);
                }
            }
        }
        self.replan_batch_rename(cx);
    }

    fn save_rename_preset(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.batch_rename.as_ref() else {
            return;
        };
        let name = state.preset_name.read(cx).text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let rule = self.batch_rule(cx);
        let preset = RenamePreset {
            name: name.clone(),
            find: rule.find,
            replace: rule.replace,
            regex: rule.regex,
            format: rule.format,
            start: rule.start,
            digits: rule.digits,
        };
        crate::settings::SettingsStore::global(cx).update(cx, |store, cx| {
            store.update(
                |settings| {
                    if let Some(existing) = settings
                        .rename_presets
                        .iter_mut()
                        .find(|preset| preset.name.eq_ignore_ascii_case(&name))
                    {
                        *existing = preset;
                    } else {
                        settings.rename_presets.push(preset);
                        if settings.rename_presets.len() > MAX_PRESETS {
                            settings.rename_presets.remove(0);
                        }
                    }
                },
                cx,
            );
        });
        if let Some(state) = self.batch_rename.as_mut() {
            state.saving_preset = false;
            state
                .preset_name
                .update(cx, |input, cx| input.set_text("", cx));
        }
        cx.notify();
    }

    fn delete_rename_preset(name: String, cx: &mut Context<Self>) {
        crate::settings::SettingsStore::global(cx).update(cx, |store, cx| {
            store.update(
                |settings| settings.rename_presets.retain(|preset| preset.name != name),
                cx,
            );
        });
        cx.notify();
    }
}
