//! Settings › Search: the whole-PC search and where the search box starts, the index, which drives,
//! folders and network locations it covers, and the ranking. Everything after the first group
//! only matters while the whole-PC search is on (`registry.rs` dims it otherwise).

use std::borrow::Cow;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use arke_core::index_service::{HOT_FOLDER_THRESHOLD, HOT_FOLDERS_MAX, IndexStatus, RootStatus};
use gpui::{AnyElement, App, ClickEvent, Context, Focusable as _, SharedString, div, prelude::*};
use rust_i18n::t;

use super::exclude_box::exclude;
use super::rows::{
    card, card_min_h, choice, command_field, needs, row, row_desc, row_icon, row_text, set,
    sub_row_with, switch, text_button,
};
use super::{Browse, Page, SettingsEvent, SettingsPanel, add_folder};
use crate::assets::Icon;
use crate::settings::Settings;
use crate::theme;

pub(super) fn global_search(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    card(
        Icon::Search,
        t!("settings.global_search"),
        Some(t!("settings.global_search_desc")),
        switch("global-search", p.s.global_search, |st| {
            st.global_search = !st.global_search;
        }),
    )
}

/// Where an empty search box starts: Ctrl+F, a click into it, its magnifier (#513, #896).
pub(super) fn search_default(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    use crate::explorer::scope::Scope;
    sub_row_with(
        t!("settings.search_default"),
        Some(t!("settings.search_default_desc")),
        choice(
            "search-default",
            &[
                (Scope::Here, Scope::Here.label()),
                (Scope::Subfolders, Scope::Subfolders.label()),
                (Scope::Computer, Scope::Computer.label()),
            ],
            p.s.search_default,
            |st, v| st.search_default = v,
            p.ui,
        ),
    )
}

pub(super) fn skip_build(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    card(
        Icon::Subfolders,
        t!("settings.skip_build_dirs"),
        Some(t!("settings.skip_build_dirs_desc")),
        switch("search-skip-build", p.s.search_skip_build_dirs, |st| {
            st.search_skip_build_dirs = !st.search_skip_build_dirs;
        }),
    )
}

/// How often the index status is read again while its page is open. Reading it takes two small
/// locks and no disk access.
pub(super) const INDEX_STATUS_REFRESH: Duration = Duration::from_secs(2);

/// What the index is doing and how big it is (#884), read-only: whether it is built, the items
/// and last change per drive, and the folders that changed the most in the last hour, each with
/// a way to leave it out of the search. It always shows, drawn from what the index service
/// already holds (`IndexService::root_status`, `hot_folders`): no disk access.
pub(super) fn index_status(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    let title = SharedString::from(t!("settings.index_status").into_owned());
    if !p.s.global_search {
        return card(
            Icon::Search,
            title,
            Some(t!("settings.index_status_off")),
            div().into_any_element(),
        );
    }
    let status =
        crate::global_search::GlobalSearch::global(cx).map_or_default(|g| g.read(cx).status);
    let service = crate::global_search::GlobalSearch::local_service(cx);
    let roots = service
        .as_ref()
        .map_or_default(|service| service.root_status());
    let hot = service
        .as_ref()
        .map_or_default(|service| service.hot_folders(HOT_FOLDER_THRESHOLD, HOT_FOLDERS_MAX));
    let now = SystemTime::now();
    let last = roots.iter().filter_map(|r| r.changed_at).max();
    let mut rows = vec![card(
        Icon::Search,
        title,
        Some(Cow::Owned(summary(status, last, now))),
        div().into_any_element(),
    )];
    for root in &roots {
        rows.push(row(
            Icon::Drive,
            SharedString::from(root.root.display().to_string()),
            Some(row_desc(Cow::Owned(root_line(root, now)))),
            div().into_any_element(),
        ));
    }
    let mut shown = p.panel.hot_shown.borrow_mut();
    keep_in_place(&mut shown, hot);
    let hot = hot_entries(shown.clone(), &p.s.search_excluded);
    drop(shown);
    if !hot.is_empty() {
        rows.push(hot_heading());
        for (ix, entry) in hot.into_iter().enumerate() {
            rows.push(hot_row(ix, entry));
        }
    }
    lines(rows)
}

/// Brings the busiest folders `shown` up to date with those `now`. While the page is open a row
/// keeps its place, whatever its count does, so the button under the pointer stays the same
/// folder's; folders that got busy since come after it, as far as there is room.
fn keep_in_place(shown: &mut Vec<(PathBuf, u32)>, now: Vec<(PathBuf, u32)>) {
    for (folder, changes) in now {
        if let Some(row) = shown.iter_mut().find(|(f, _)| *f == folder) {
            row.1 = changes;
        } else if shown.len() < HOT_FOLDERS_MAX {
            shown.push((folder, changes));
        }
    }
}

/// The first line: built or not, how many items, and when the index last changed.
fn summary(status: IndexStatus, last: Option<SystemTime>, now: SystemTime) -> String {
    let sep = t!("ops.separator");
    let mut parts: Vec<String> = Vec::new();
    match (status.count, status.scanning) {
        (None, None) => parts.push(t!("settings.index_status_starting").into_owned()),
        (None, Some(found)) => parts.push(
            t!(
                "search.index_building",
                count = arke_core::format::format_count(found)
            )
            .into_owned(),
        ),
        (Some(count), scanning) => {
            parts.push(tn!("settings.index_status_items", count).into_owned());
            if scanning.is_some() {
                parts.push(t!("settings.index_status_updating").into_owned());
            }
        }
    }
    parts.extend(last.and_then(|at| changed_text(at, now)));
    parts.join(sep.as_ref())
}

/// One drive: its items and when the index last changed under it.
fn root_line(root: &RootStatus, now: SystemTime) -> String {
    let sep = t!("ops.separator");
    let items = root.items.map_or_else(
        || t!("settings.index_status_counting").into_owned(),
        |n| tn!("settings.index_status_items", n).into_owned(),
    );
    std::iter::once(items)
        .chain(root.changed_at.and_then(|at| changed_text(at, now)))
        .collect::<Vec<_>>()
        .join(sep.as_ref())
}

/// "Last change: 2 minutes ago"; nothing for a week or more, or for a clock that went back.
fn changed_text(at: SystemTime, now: SystemTime) -> Option<String> {
    use crate::home::Ago;
    let when = match crate::home::ago(now, at) {
        Ago::JustNow => t!("home.just_now").into_owned(),
        Ago::Minutes(n) => tn!("home.minutes_ago", n).into_owned(),
        Ago::Hours(n) => tn!("home.hours_ago", n).into_owned(),
        Ago::Yesterday => t!("home.yesterday").into_owned(),
        Ago::Days(n) => tn!("home.days_ago", n).into_owned(),
        Ago::Date => return None,
    };
    Some(t!("settings.index_status_changed", when = when).into_owned())
}

/// A folder in the busiest list.
#[derive(Debug, PartialEq, Eq)]
struct HotEntry {
    folder: PathBuf,
    changes: u32,
    /// Already on the exclusion list: shown as such, with a way back, so the button under the
    /// pointer (or the keyboard) stays put when it is pressed.
    excluded: bool,
}

/// The busiest folders as rows: a folder inside an excluded one is left out (excluding that one
/// already covers it), one that is excluded itself stays with its way back.
fn hot_entries(hot: Vec<(PathBuf, u32)>, excluded: &[PathBuf]) -> Vec<HotEntry> {
    hot.into_iter()
        .filter_map(|(folder, changes)| {
            let itself = excluded.iter().any(|e| arke_core::path::same(e, &folder));
            let inside = excluded
                .iter()
                .any(|e| arke_core::path::is_within(&folder, e));
            (itself || !inside).then_some(HotEntry {
                folder,
                changes,
                excluded: itself,
            })
        })
        .collect()
}

/// Over the busiest folders: what the list is, and what leaving one out does.
fn hot_heading() -> AnyElement {
    div()
        .px(theme::s_16())
        .pt(theme::s_12())
        .pb(theme::s_4())
        .flex()
        .flex_col()
        .gap(theme::s_2())
        .child(
            div()
                .text_size(theme::fs_13())
                .font_weight(theme::FW_STRONG)
                .child(t!("settings.index_hot").into_owned()),
        )
        .child(row_desc(t!(
            "settings.index_hot_desc",
            count = HOT_FOLDER_THRESHOLD.to_string()
        )))
        .into_any_element()
}

/// A busy folder with its changes and the button that leaves it out of the search (or puts it
/// back).
fn hot_row(ix: usize, entry: HotEntry) -> AnyElement {
    let HotEntry {
        folder,
        changes,
        excluded,
    } = entry;
    let target = folder.clone();
    if excluded {
        return network_row(
            ("index-hot-readd", ix),
            Icon::Folder,
            &folder,
            Some(t!("settings.search_network_excluded").into_owned()),
            true,
            t!("settings.search_network_readd").into_owned(),
            move |st| {
                st.search_excluded
                    .retain(|p| !arke_core::path::same(p, &target));
            },
        );
    }
    let count = tn!(
        "settings.index_hot_changes",
        usize::try_from(changes).unwrap_or(usize::MAX)
    )
    .into_owned();
    network_row(
        ("index-hot-exclude", ix),
        Icon::Folder,
        &folder,
        Some(count),
        false,
        t!("settings.index_hot_exclude").into_owned(),
        move |st| exclude(st, &target),
    )
}

/// The background service, which a portable copy can't install (#345).
pub(super) fn service(_: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    needs(
        !crate::paths::is_portable(),
        card(
            Icon::Bolt,
            t!("settings.service"),
            Some(service_desc(cx)),
            service_control(cx),
        ),
    )
}

/// A switch per local disk, the box that finds a folder to leave out (`exclude_box.rs`) with what
/// it found, and the folders left out, which can be put back.
pub(super) fn drives(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    let mut rows = drive_rows(p.s, crate::platform::sys::fixed_drive_roots());
    let finder = &p.panel.exclude_box;
    rows.push(finder.row(p.window, cx));
    rows.extend(finder.found().iter().enumerate().map(|(ix, folder)| {
        let target = folder.clone();
        // Its name, as it was looked for, and where it is: a long path wraps otherwise.
        let name = folder.file_name().unwrap_or(folder.as_os_str());
        let place = folder.parent().map(|parent| parent.display().to_string());
        network_row(
            ("search-exclude-found", ix),
            Icon::Folder,
            std::path::Path::new(name),
            place,
            false,
            t!("settings.index_hot_exclude").into_owned(),
            move |st| exclude(st, &target),
        )
    }));
    rows.extend(excluded_rows(p.s));
    lines(rows)
}

pub(super) fn network_auto(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    card(
        Icon::NetDrive,
        t!("settings.search_network_auto"),
        None,
        switch("search-net-auto", p.s.search_network_auto, |st| {
            st.search_network_auto = !st.search_network_auto;
        }),
    )
}

/// Each network location searched or taken out, with its state. Locations are added from the
/// sidebar's network menu.
pub(super) fn network_places(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    lines(network_search_rows(p.s, cx))
}

pub(super) fn history(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    search_history_card(p.s, cx)
}

/// Rows of one group drawn as one, with the group's hairlines between them.
fn lines(rows: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .children(rows.into_iter().enumerate().map(|(ix, row)| {
            div()
                .when(ix > 0, |d| d.border_t_1().border_color(theme::line()))
                .child(row)
        }))
        .into_any_element()
}

/// "Rank by what you open": the switch, and a way to forget the history (only while there is
/// one, so pressing it visibly does something).
fn search_history_card(s: &Settings, cx: &mut App) -> AnyElement {
    let remembered = crate::search_history::SearchHistory::global(cx)
        .read(cx)
        .len();
    let clear = if remembered > 0 {
        text_button(
            "clear-search-history",
            t!("settings.search_history_clear"),
            |_: &ClickEvent, _, cx: &mut App| {
                let store = crate::search_history::SearchHistory::global(cx);
                store.update(cx, crate::search_history::SearchHistory::clear);
            },
        )
    } else {
        div()
            .text_size(theme::fs_12())
            .text_color(theme::text_subtle())
            .child(t!("settings.search_history_none").to_string())
            .into_any_element()
    };
    card(
        Icon::Sort,
        t!("settings.search_history"),
        Some(t!("settings.search_history_desc")),
        div()
            .flex()
            .items_center()
            .gap(theme::s_12())
            .child(clear)
            .child(switch("search-history", s.search_history, |st| {
                st.search_history = !st.search_history;
            }))
            .into_any_element(),
    )
}

/// "Live updates" button: installs or removes the background service (UAC prompt); shows text only while waiting.
/// Same action as the lightning button in the search scope bar, placed here so it is easier to find.
fn service_control(cx: &App) -> AnyElement {
    let (installed, outdated, busy) = crate::global_search::GlobalSearch::global(cx)
        .map_or_default(|g| {
            let g = g.read(cx);
            (
                g.service_installed == Some(true),
                g.service_outdated.is_some(),
                g.service_busy,
            )
        });
    if busy {
        return div()
            .text_size(theme::fs_12())
            .text_color(theme::text_muted())
            .child(t!("search.service_busy").to_string())
            .into_any_element();
    }
    let toggle = text_button(
        "search-service",
        if installed {
            t!("settings.service_remove")
        } else {
            t!("settings.service_install")
        },
        move |_: &ClickEvent, _, cx: &mut App| {
            if let Some(global) = crate::global_search::GlobalSearch::global(cx) {
                global.update(cx, |g, cx| g.set_service(!installed, cx));
            }
        },
    );
    if !(installed && outdated) {
        return toggle;
    }
    // Installing again copies this Arke's program over the service's and keeps its settings.
    let update = text_button(
        "search-service-update",
        t!("settings.service_update"),
        |_: &ClickEvent, _, cx: &mut App| {
            if let Some(global) = crate::global_search::GlobalSearch::global(cx) {
                global.update(cx, |g, cx| g.set_service(true, cx));
            }
        },
    );
    div()
        .flex()
        .gap(theme::s_8())
        .child(update)
        .child(toggle)
        .into_any_element()
}

/// The service row's description: what it does, or that it's from another version of Arke.
fn service_desc(cx: &App) -> Cow<'static, str> {
    let outdated = crate::global_search::GlobalSearch::global(cx).and_then(|g| {
        let g = g.read(cx);
        (g.service_installed == Some(true))
            .then(|| g.service_outdated.clone())
            .flatten()
    });
    if outdated.is_some() {
        t!("settings.service_outdated")
    } else {
        t!("settings.service_desc")
    }
}

/// Above this many indexed items, suggest adding only frequently used subfolders.
const LARGE_NETWORK_INDEX: usize = 1_000_000;

/// Each searched or excluded network location with its status, or a line saying there are none.
/// Locations are added from the sidebar network context menu.
fn network_search_rows(s: &crate::settings::Settings, cx: &App) -> Vec<AnyElement> {
    let global = crate::global_search::GlobalSearch::global(cx);
    let drives = crate::platform::sys::network_drive_roots();
    let searched = s.searched_network(&drives);
    let state_of = |root: &PathBuf| -> Option<String> {
        let g = global.as_ref()?.read(cx);
        let n = g.net.iter().find(|n| n.root == *root)?;
        let count = n
            .status
            .count
            .map(|c| tn!("search.index_network_items", c).into_owned());
        Some(match (n.awake, count) {
            (false, Some(count)) => {
                format!(
                    "{count}{}{}",
                    t!("ops.separator"),
                    t!("search.index_network_dormant")
                )
            }
            (false, None) => t!("search.index_network_waiting").into_owned(),
            (true, None) => t!("search.index_network_building").into_owned(),
            (true, Some(count)) if n.offline => {
                format!("{count}{}", t!("search.index_network_unreachable"))
            }
            (true, Some(count)) => count,
        })
        .map(|text| {
            // Very large share: suggest excluding it and adding only common subfolders.
            if n.status.count.is_some_and(|c| c >= LARGE_NETWORK_INDEX) {
                format!(
                    "{text}{}{}",
                    t!("ops.separator"),
                    t!("search.index_network_large")
                )
            } else {
                text
            }
        })
    };
    let mut rows: Vec<AnyElement> = Vec::new();
    for (ix, root) in searched.iter().enumerate() {
        let target = root.clone();
        rows.push(network_row(
            ("search-net-remove", ix),
            Icon::NetDrive,
            root,
            state_of(root),
            false,
            t!("settings.search_network_skip").into_owned(),
            move |st| {
                st.search_network.retain(|p| *p != target);
                // Auto-added locations go on the exclusion list, otherwise they come back next time.
                if st.search_network_auto && !st.search_network_excluded.contains(&target) {
                    st.search_network_excluded.push(target.clone());
                }
            },
        ));
    }
    for (ix, root) in s.search_network_excluded.iter().enumerate() {
        let target = root.clone();
        rows.push(network_row(
            ("search-net-readd", ix),
            Icon::NetDrive,
            root,
            Some(t!("settings.search_network_excluded").into_owned()),
            true,
            t!("settings.search_network_readd").into_owned(),
            move |st| {
                st.search_network_excluded.retain(|p| *p != target);
                if !st.search_network_auto && !st.search_network.contains(&target) {
                    st.search_network.push(target.clone());
                }
            },
        ));
    }
    if rows.is_empty() {
        rows.push(row(
            Icon::NetDrive,
            SharedString::from(t!("settings.search_network_empty").into_owned()),
            None,
            div().into_any_element(),
        ));
    }
    rows
}

/// Element ids (must be `'static`), one per drive letter.
macro_rules! drive_ids {
    ($prefix:literal) => {
        [
            concat!($prefix, "A"),
            concat!($prefix, "B"),
            concat!($prefix, "C"),
            concat!($prefix, "D"),
            concat!($prefix, "E"),
            concat!($prefix, "F"),
            concat!($prefix, "G"),
            concat!($prefix, "H"),
            concat!($prefix, "I"),
            concat!($prefix, "J"),
            concat!($prefix, "K"),
            concat!($prefix, "L"),
            concat!($prefix, "M"),
            concat!($prefix, "N"),
            concat!($prefix, "O"),
            concat!($prefix, "P"),
            concat!($prefix, "Q"),
            concat!($prefix, "R"),
            concat!($prefix, "S"),
            concat!($prefix, "T"),
            concat!($prefix, "U"),
            concat!($prefix, "V"),
            concat!($prefix, "W"),
            concat!($prefix, "X"),
            concat!($prefix, "Y"),
            concat!($prefix, "Z"),
        ]
    };
}

/// Search scope switches, one per drive letter.
const DRIVE_SWITCH_IDS: [&str; 26] = drive_ids!("search-drive-");

/// The `'static` id for `root`'s drive letter from `ids`.
fn drive_id(ids: &[&'static str; 26], root: &std::path::Path) -> Option<&'static str> {
    let letter = root.to_string_lossy().chars().next()?.to_ascii_uppercase();
    letter
        .is_ascii_uppercase()
        .then(|| ids[(letter as u8 - b'A') as usize])
}

/// Search scope: a switch per local disk.
fn drive_rows(s: &Settings, drives: Vec<PathBuf>) -> Vec<AnyElement> {
    let mut rows: Vec<AnyElement> = Vec::new();
    for root in drives {
        let Some(id) = drive_id(&DRIVE_SWITCH_IDS, &root) else {
            continue;
        };
        let on = !s
            .search_skipped_drives
            .iter()
            .any(|d| arke_core::path::same(d, &root));
        let target = root.clone();
        rows.push(row(
            Icon::Drive,
            SharedString::from(root.display().to_string()),
            None,
            switch(id, on, move |st| {
                let before = st.search_skipped_drives.len();
                st.search_skipped_drives
                    .retain(|d| !arke_core::path::same(d, &target));
                if st.search_skipped_drives.len() == before {
                    st.search_skipped_drives.push(target.clone());
                }
            }),
        ));
    }
    rows
}

/// The folders left out of the search, each with a way back.
fn excluded_rows(s: &Settings) -> impl Iterator<Item = AnyElement> {
    s.search_excluded.iter().enumerate().map(|(ix, folder)| {
        let target = folder.clone();
        network_row(
            ("search-excluded-readd", ix),
            Icon::Folder,
            folder,
            Some(t!("settings.search_network_excluded").into_owned()),
            true,
            t!("settings.search_network_readd").into_owned(),
            move |st| {
                st.search_excluded
                    .retain(|p| !arke_core::path::same(p, &target));
            },
        )
    })
}

/// Location row in the settings row format: icon, path and status, and an action button (stop
/// searching / restore).
fn network_row(
    id: (&'static str, usize),
    icon: Icon,
    root: &std::path::Path,
    state: Option<String>,
    dimmed: bool,
    action: String,
    apply: impl Fn(&mut Settings) + 'static,
) -> AnyElement {
    let apply = std::rc::Rc::new(apply);
    // Like every settings button: a Tab stop, named with its row for a screen reader.
    let button = crate::components::Button::new(id, action)
        .in_row()
        .key_stop()
        .into_div()
        .on_click(move |_: &ClickEvent, _, cx: &mut App| {
            let apply = Rc::clone(&apply);
            set(cx, move |st| apply(st));
        });
    let a11y = crate::a11y::active();
    let title = SharedString::from(root.display().to_string());
    let spoken = state.clone().map(SharedString::from);
    div()
        .min_h(card_min_h())
        .px(theme::s_16())
        .py(theme::s_12())
        .flex()
        .items_center()
        .gap(theme::s_16())
        .when(a11y, |d| {
            d.child(crate::a11y::described_scope(title.clone(), spoken))
        })
        .child(row_icon(
            icon,
            if dimmed {
                theme::text_disabled()
            } else {
                theme::text_muted()
            },
        ))
        .child(
            row_text(title, state.map(|text| row_desc(Cow::Owned(text))))
                .when(dimmed, |d| d.text_color(theme::text_muted())),
        )
        .child(div().flex_none().child(button))
        .when(a11y, |d| d.child(crate::a11y::end_label_scope()))
        .into_any_element()
}

pub(super) fn content_index_enabled(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    card(
        Icon::Search,
        t!("settings.content_index_enabled"),
        Some(t!("settings.content_index_enabled_desc")),
        switch("content-index-enabled", p.s.content_index_enabled, |st| {
            st.content_index_enabled = !st.content_index_enabled;
        }),
    )
}

pub(super) fn content_index_status(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    crate::global_search::GlobalSearch::poll_content_status(cx);
    let status = crate::global_search::GlobalSearch::content_status(cx);
    let desc = if p.s.content_index_enabled {
        let count = t!(
            "settings.content_index_count",
            files = status.files,
            trigrams = status.trigrams
        );
        if status.building {
            format!("{count} · {}", t!("settings.content_index_building"))
        } else {
            count.into_owned()
        }
    } else {
        t!("settings.index_status_off").into_owned()
    };
    card(
        Icon::Search,
        t!("settings.content_index_status"),
        Some(Cow::Owned(desc)),
        text_button(
            "content-index-rebuild",
            t!("settings.content_index_rebuild"),
            |_, _, cx| {
                if let Some(g) = crate::global_search::GlobalSearch::global(cx) {
                    g.read(cx).rebuild_content();
                }
            },
        ),
    )
}

pub(super) fn content_index_paths(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    let focused = p
        .panel
        .content_path_input
        .focus_handle(cx)
        .is_focused(p.window);
    let add_btn = text_button(
        "content-index-add-path",
        t!("settings.content_index_add"),
        cx.listener(|panel, _, _, cx| panel.add_content_path(cx)),
    );
    let header = card(
        Icon::Folder,
        t!("settings.content_index_paths"),
        None,
        div()
            .flex()
            .items_center()
            .gap(theme::s_8())
            .child(command_field((&p.panel.content_path_input, focused)))
            .child(add_btn)
            .child(browse_folder(
                "content-index-browse-path",
                Browse::ContentFolder,
                cx,
            ))
            .into_any_element(),
    );
    let mut rows = vec![header];
    for (ix, folder) in p.s.content_index_paths.iter().enumerate() {
        let target = folder.clone();
        rows.push(network_row(
            ("content-index-remove-path", ix),
            Icon::Folder,
            folder,
            None,
            false,
            t!("settings.content_index_remove").into_owned(),
            move |st| {
                st.content_index_paths
                    .retain(|p| !arke_core::path::same(p, &target));
            },
        ));
    }
    div().flex().flex_col().children(rows).into_any_element()
}

pub(super) fn content_index_excluded(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    let focused = p
        .panel
        .content_exclude_input
        .focus_handle(cx)
        .is_focused(p.window);
    let add_btn = text_button(
        "content-index-add-excluded",
        t!("settings.content_index_add"),
        cx.listener(|panel, _, _, cx| panel.add_content_excluded(cx)),
    );
    let header = card(
        Icon::Folder,
        t!("settings.content_index_excluded"),
        None,
        div()
            .flex()
            .items_center()
            .gap(theme::s_8())
            .child(command_field((&p.panel.content_exclude_input, focused)))
            .child(add_btn)
            .child(browse_folder(
                "content-index-browse-excluded",
                Browse::ContentExcluded,
                cx,
            ))
            .into_any_element(),
    );
    let mut rows = vec![header];
    for (ix, folder) in p.s.content_index_excluded.iter().enumerate() {
        let target = folder.clone();
        rows.push(network_row(
            ("content-index-remove-excluded", ix),
            Icon::Folder,
            folder,
            None,
            true,
            t!("settings.content_index_remove").into_owned(),
            move |st| {
                st.content_index_excluded
                    .retain(|p| !arke_core::path::same(p, &target));
            },
        ));
    }
    div().flex().flex_col().children(rows).into_any_element()
}

pub(super) fn content_index_extensions(
    p: &Page<'_>,
    cx: &mut Context<SettingsPanel>,
) -> AnyElement {
    let focused = p
        .panel
        .content_ext_input
        .focus_handle(cx)
        .is_focused(p.window);
    let apply_btn = text_button(
        "content-index-apply-ext",
        t!("settings.content_index_apply"),
        cx.listener(|panel, _, _, cx| panel.apply_content_extensions(cx)),
    );
    let defaults_btn = text_button(
        "content-index-default-ext",
        t!("settings.content_index_defaults"),
        cx.listener(|panel, _, _, cx| {
            let defaults: Vec<String> = arke_core::content_index::DEFAULT_CONTENT_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            let text = defaults.join(", ");
            panel.content_ext_input.update(cx, |input, cx| {
                input.set_text(text, cx);
            });
            set(cx, move |st| st.content_index_extensions = defaults);
        }),
    );
    let header = card(
        Icon::Search,
        t!("settings.content_index_extensions"),
        Some(t!("settings.content_index_extensions_desc")),
        div()
            .flex()
            .items_center()
            .gap(theme::s_8())
            .child(command_field((&p.panel.content_ext_input, focused)))
            .child(apply_btn)
            .child(defaults_btn)
            .into_any_element(),
    );
    if p.s.content_index_extensions.is_empty() {
        return header;
    }
    let chips: Vec<AnyElement> =
        p.s.content_index_extensions
            .iter()
            .enumerate()
            .map(|(ix, ext)| {
                let target = ext.clone();
                let label = format!(".{ext} ×");
                text_button(
                    match ix {
                        0 => "content-ext-chip-0",
                        1 => "content-ext-chip-1",
                        2 => "content-ext-chip-2",
                        3 => "content-ext-chip-3",
                        4 => "content-ext-chip-4",
                        5 => "content-ext-chip-5",
                        6 => "content-ext-chip-6",
                        7 => "content-ext-chip-7",
                        _ => "content-ext-chip-n",
                    },
                    label,
                    cx.listener(move |panel, _, _, cx| {
                        let value = target.clone();
                        set(cx, move |st| {
                            st.content_index_extensions.retain(|e| e != &value);
                        });
                        let joined = crate::settings::SettingsStore::global(cx)
                            .read(cx)
                            .settings
                            .content_index_extensions
                            .join(", ");
                        panel
                            .content_ext_input
                            .update(cx, |input, cx| input.set_text(joined, cx));
                    }),
                )
            })
            .collect();
    div()
        .flex()
        .flex_col()
        .child(header)
        .child(
            div()
                .px(theme::s_16())
                .pb(theme::s_12())
                .flex()
                .flex_wrap()
                .gap(theme::s_8())
                .children(chips),
        )
        .into_any_element()
}

fn browse_folder(
    id: &'static str,
    what: Browse,
    cx: &mut Context<SettingsPanel>,
) -> impl IntoElement {
    text_button(
        id,
        t!("settings.browse"),
        cx.listener(move |_, _, _, cx| cx.emit(SettingsEvent::Browse(what))),
    )
}

impl SettingsPanel {
    pub(super) fn add_content_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.content_path_input.read(cx).text().trim().to_string();
        if raw.is_empty() {
            return;
        }
        let path = PathBuf::from(raw);
        self.content_path_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        set(cx, move |st| add_folder(&mut st.content_index_paths, &path));
    }

    pub(super) fn add_content_excluded(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .content_exclude_input
            .read(cx)
            .text()
            .trim()
            .to_string();
        if raw.is_empty() {
            return;
        }
        let path = PathBuf::from(raw);
        self.content_exclude_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        set(cx, move |st| {
            add_folder(&mut st.content_index_excluded, &path);
        });
    }

    pub(super) fn apply_content_extensions(&mut self, cx: &mut Context<Self>) {
        let raw = self.content_ext_input.read(cx).text().to_string();
        let exts = arke_core::content_index::parse_extensions_input(&raw);
        let normalized_display = exts.join(", ");
        self.content_ext_input
            .update(cx, |input, cx| input.set_text(normalized_display, cx));
        set(cx, move |st| st.content_index_extensions = exts);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{HotEntry, hot_entries};

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// A folder inside an excluded one is left out, an excluded one stays with its way back, and
    /// the order (busiest first) is kept.
    #[test]
    fn hot_entries_follow_the_exclusions() {
        let hot = vec![
            (p(r"C:\a\cache"), 900),
            (p(r"C:\b\logs"), 500),
            (p(r"C:\b"), 300),
            (p(r"D:\work\tmp"), 250),
        ];
        let excluded = [p(r"C:\b"), p(r"C:\a\cache")];
        let entry = |folder: &str, changes, excluded| HotEntry {
            folder: p(folder),
            changes,
            excluded,
        };
        assert_eq!(
            hot_entries(hot, &excluded),
            [
                entry(r"C:\a\cache", 900, true),
                entry(r"C:\b", 300, true),
                entry(r"D:\work\tmp", 250, false),
            ]
        );
    }

    #[test]
    fn busy_folders_keep_their_place_while_shown() {
        let mut shown = Vec::new();
        super::keep_in_place(&mut shown, vec![(p(r"C:\a"), 900), (p(r"C:\b"), 500)]);
        // `b` overtook, `c` is new, and `a` (left out of the search) isn't counted anymore.
        super::keep_in_place(&mut shown, vec![(p(r"C:\c"), 990), (p(r"C:\b"), 950)]);
        assert_eq!(
            shown,
            [(p(r"C:\a"), 900), (p(r"C:\b"), 950), (p(r"C:\c"), 990)]
        );
    }

    #[test]
    fn no_hot_folders_no_entries() {
        assert!(hot_entries(Vec::new(), &[p(r"C:\x")]).is_empty());
    }
}
