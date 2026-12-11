//! The "Find duplicate files…" dialog: the groups a scan found, one copy kept per group, and a
//! button that deletes the rest.

use gpui::{
    AnyElement, Context, FocusHandle, KeyDownEvent, Window, anchored, deferred, div, point,
    prelude::*, px,
};
use rust_i18n::t;

use super::Explorer;
use crate::components::{Button, ButtonVariant, Dialog, DialogButtons, DialogWidth};
use crate::duplicates::Group;
use crate::theme;

/// Most groups the dialog draws: a scan of a huge folder can find more than a person reads.
const MAX_GROUPS: usize = 200;
/// Most file rows it draws.
const MAX_ROWS: usize = 2_000;

/// The dialog's state while it scans and after.
pub(crate) struct DialogState {
    pub(crate) groups: Vec<Group>,
    /// Per group, the copy kept; the rest are deleted.
    pub(crate) keep: Vec<usize>,
    pub(crate) focus: FocusHandle,
    pub(crate) scanning: bool,
    pub(crate) scanned: usize,
    pub(crate) hardlinks: usize,
    pub(crate) cancelled: bool,
}

impl Explorer {
    /// The duplicates dialog, over the list.
    #[expect(
        clippy::too_many_lines,
        reason = "the dialog's message, its groups and their controls in one place"
    )]
    pub(super) fn render_duplicates(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.dup_dialog.as_ref()?;
        let keep = &state.keep;
        let groups = &state.groups;
        let rows = groups.iter().map(|group| group.files.len()).sum::<usize>();
        let extra: usize = groups
            .iter()
            .map(|group| group.files.len().saturating_sub(1))
            .sum();
        let wasted: u64 = groups
            .iter()
            .map(|group| group.size * (group.files.len() as u64 - 1))
            .sum();
        let message = if state.scanning {
            t!(
                "duplicates.scanning",
                count = arke_core::format::format_count(state.scanned)
            )
            .into_owned()
        } else if state.cancelled {
            t!("duplicates.cancelled").into_owned()
        } else if groups.is_empty() {
            t!("duplicates.none").into_owned()
        } else {
            t!(
                "duplicates.summary",
                groups = arke_core::format::format_count(groups.len()),
                copies = arke_core::format::format_count(extra),
                size = arke_core::format::format_size(wasted)
            )
            .into_owned()
        };
        let mut list = div()
            .id("duplicate-groups")
            .max_h(px(420.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(theme::s_8());
        let mut drawn = 0usize;
        for (gi, group) in groups.iter().enumerate().take(MAX_GROUPS) {
            if drawn >= MAX_ROWS {
                break;
            }
            list = list.child(
                div()
                    .px(theme::s_8())
                    .pt(theme::s_4())
                    .text_size(theme::fs_12())
                    .font_weight(theme::FW_STRONG)
                    .child(
                        t!(
                            "duplicates.group",
                            count = arke_core::format::format_count(group.files.len()),
                            size = arke_core::format::format_size(group.size)
                        )
                        .into_owned(),
                    ),
            );
            let chosen = keep.get(gi).copied().unwrap_or(0);
            for (fi, file) in group.files.iter().enumerate() {
                if drawn >= MAX_ROWS {
                    break;
                }
                drawn += 1;
                list = list.child(
                    div()
                        .id(("duplicate-row", gi * MAX_ROWS + fi))
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .px(theme::s_8())
                        .py(theme::s_4())
                        .rounded(theme::r_4())
                        .when(fi == chosen, |row| row.bg(theme::list_selection(true)))
                        .child(
                            div()
                                .flex_none()
                                .size(px(10.))
                                .rounded(theme::R_FULL)
                                .border_1()
                                .border_color(theme::line())
                                .when(fi == chosen, |dot| {
                                    dot.bg(theme::signal()).border_color(theme::signal())
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(theme::fs_12())
                                .child(file.display().to_string()),
                        )
                        .child(
                            Button::new(
                                ("duplicate-keep", gi * MAX_ROWS + fi),
                                if fi == chosen {
                                    t!("duplicates.kept")
                                } else {
                                    t!("duplicates.keep")
                                },
                            )
                            .variant(ButtonVariant::Subtle)
                            .selector(format!("duplicate-keep-{gi}-{fi}"))
                            .key_stop()
                            .disabled(fi == chosen)
                            .on_click(cx.listener(
                                move |this, _: &gpui::ClickEvent, _, cx| {
                                    this.keep_duplicate(gi, fi, cx);
                                },
                            )),
                        ),
                );
            }
        }
        if groups.len() > MAX_GROUPS || rows > MAX_ROWS {
            list = list.child(
                div()
                    .px(theme::s_8())
                    .py(theme::s_4())
                    .text_size(theme::fs_12())
                    .text_color(theme::text_muted())
                    .child(
                        t!(
                            "duplicates.more",
                            count = arke_core::format::format_count(
                                groups.len().saturating_sub(MAX_GROUPS)
                            )
                        )
                        .into_owned(),
                    ),
            );
        }
        let close = Button::new("duplicates-close", t!("duplicates.close"))
            .key_stop()
            .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                this.close_duplicates(window, cx);
            }));
        let delete = Button::new(
            "duplicates-delete",
            t!(
                "duplicates.delete",
                count = arke_core::format::format_count(extra)
            ),
        )
        .variant(ButtonVariant::Danger)
        .key_stop()
        .disabled(state.scanning || groups.is_empty())
        .on_click(cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
            this.delete_loose_duplicates(window, cx);
        }));
        let dialog = Dialog::new("duplicates", t!("duplicates.title"))
            .width(DialogWidth::Form)
            .message(message)
            .child(list)
            .focus_scope(&state.focus)
            .buttons(DialogButtons::new(close, delete))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_duplicates(window, cx);
                    cx.stop_propagation();
                }
            }));
        Some(
            deferred(anchored().position(point(px(0.), px(0.))).child(dialog))
                .with_priority(2)
                .into_any_element(),
        )
    }

    pub(crate) fn keep_duplicate(&mut self, group: usize, file: usize, cx: &mut Context<Self>) {
        if let Some(state) = self.dup_dialog.as_mut()
            && let Some(slot) = state.keep.get_mut(group)
        {
            *slot = file;
            cx.notify();
        }
    }

    pub(super) fn close_duplicates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dup_dialog.take().is_some() {
            window.focus(&self.list_focus, cx);
            cx.notify();
        }
    }

    /// Deletes every copy but the kept one in each group. Recycles when there is a Recycle Bin;
    /// folders without one ask first, as any delete does.
    pub(crate) fn delete_loose_duplicates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.dup_dialog.take() else {
            return;
        };
        window.focus(&self.list_focus, cx);
        let paths: Vec<std::path::PathBuf> = state
            .groups
            .iter()
            .zip(state.keep.iter())
            .flat_map(|(group, keep)| {
                group
                    .files
                    .iter()
                    .enumerate()
                    .filter(move |(ix, _)| ix != keep)
                    .map(|(_, path)| path.clone())
            })
            .collect();
        if paths.is_empty() {
            return;
        }
        self.delete_duplicates(paths, window, cx);
    }
}
