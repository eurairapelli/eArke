//! The integration API: one JSON interface for launchers and scripts (ALTRun, Listary, AutoHotkey,
//! PowerShell) to read what Arke shows and ask it to open a folder or run a command. The format is
//! documented in `docs/integration.md`; Arke has no code for any single tool.
//!
//! Two channels carry the same JSON:
//! - A message sent to one of Arke's windows (Windows: `WM_COPYDATA` to an `ArkeWindow`, see
//!   `platform::sys::serve_window_requests`). It is answered inside the window procedure, where
//!   GPUI may be in the middle of anything.
//! - `arke.exe --api <json>`, through the single instance pipe (`instance.rs`), answered on the
//!   pipe thread.
//!
//! Neither may touch GPUI, so both answer from a snapshot each window keeps fresh as it renders
//! ([`publish`]), and `open` and `run` are checked as far as they can be there and then queued
//! for the UI thread ([`Action`]), with `{"v":1,"ok":true}` as the reply at once. `search` asks
//! the computer index the app published (`global_search::search_published`) on a helper thread,
//! and is answered with its hits when they arrive, or `unavailable` after [`SEARCH_TIMEOUT`].
//!
//! A client that needs to follow a window instead of asking can `subscribe`: its folder and
//! selection changes are sent to the client's window as `WM_COPYDATA` from a background thread
//! ([`start_notifications`]), so no window procedure waits on a client.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::explorer::Explorer;
use crate::explorer::scope::Scope;

/// `arke.exe --api <json>`.
pub(crate) const ARG: &str = "--api";

/// The request given as `arke.exe --api <json>`: the parsed argument `arg`, or, when that isn't
/// JSON, what follows `--api` on the raw command line `raw` (`GetCommandLineW`).
pub(crate) fn command_line_request(arg: &str, raw: &str) -> String {
    if serde_json::from_str::<serde_json::Value>(arg).is_ok() {
        return arg.to_owned();
    }
    // Windows PowerShell 5.1 passes the JSON without escaping its quotes, and wraps it in one more
    // pair when it holds a space: the parsed argument lost them, the raw command line still has
    // the request as written.
    let Some(at) = raw
        .match_indices(ARG)
        .find(|&(i, _)| i == 0 || raw[..i].ends_with([' ', '\t', '"']))
        .map(|(i, _)| i + ARG.len())
    else {
        return arg.to_owned();
    };
    let rest = raw[at..].trim();
    let unwrapped = rest
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .filter(|inner| inner.trim_start().starts_with('{'))
        .unwrap_or(rest);
    if serde_json::from_str::<serde_json::Value>(unwrapped).is_ok() {
        unwrapped.to_owned()
    } else {
        arg.to_owned()
    }
}

/// A request piped to `arke.exe --api -` as text: UTF-8 with or without a byte order mark, or
/// UTF-16 with one (PowerShell pipes what its `$OutputEncoding` says, which varies).
pub(crate) fn stdin_text(bytes: &[u8]) -> String {
    let utf16 = |bytes: &[u8], little: bool| {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if little {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// The format version requests name and replies carry.
pub(crate) const VERSION: u64 = 1;

/// How long checking that an `open` path exists may take (a share that stopped answering).
/// Past that the path is taken as it is, and opening it shows what went wrong.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

// ─── Requests

/// A parsed request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    State {
        /// List each pane's selected items (`"selection": false` leaves them out: a launcher that
        /// only wants the folders asks often, and thousands of selected items make a large reply)
        selection: bool,
    },
    Commands,
    Open {
        path: PathBuf,
        new_tab: bool,
        /// Names of items in that folder to select once it is listed
        select: Vec<String>,
    },
    Run {
        id: String,
    },
    /// A search of the whole computer's index, as the This PC search runs it
    Search {
        /// Arke's own search syntax (`report ext:pdf`)
        query: String,
        /// Most hits to return, 1 to [`MAX_SEARCH_LIMIT`]
        limit: usize,
    },
    /// A client window asked to hear about folder and selection changes.
    Subscribe {
        /// The client's own window, where events are sent (`WM_COPYDATA`).
        client: isize,
        /// Only this Arke window's events, or every window's when `None`.
        window: Option<isize>,
        events: EventMask,
    },
    /// Stops events for a subscription.
    Unsubscribe {
        subscription: u64,
    },
}

/// Which changes a subscription wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EventMask {
    pub(crate) folder: bool,
    pub(crate) selection: bool,
}

/// One client window waiting for events.
struct Subscription {
    id: u64,
    /// Where events are sent (`WM_COPYDATA`).
    client: isize,
    /// Only this Arke window's events, or every window's when `None`.
    window: Option<isize>,
    events: EventMask,
}

/// Most subscriptions kept; it is a few windows, not a broadcast service.
const MAX_SUBSCRIPTIONS: usize = 64;

static SUBSCRIPTIONS: Mutex<Vec<Subscription>> = Mutex::new(Vec::new());
static NEXT_SUBSCRIPTION: AtomicU64 = AtomicU64::new(1);
static NOTIFY: OnceLock<flume::Sender<(isize, Vec<u8>)>> = OnceLock::new();

/// How many hits a `search` returns when it doesn't say.
const DEFAULT_SEARCH_LIMIT: usize = 50;
/// The most hits one `search` returns; a larger `limit` is cut to this.
const MAX_SEARCH_LIMIT: usize = 1_000;
/// How long a `search` may take before it is answered as `unavailable`. Shorter than the
/// command line's wait for Arke's reply ([`crate::instance::CLIENT_TIMEOUT`]).
const SEARCH_TIMEOUT: Duration = Duration::from_millis(2_000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorCode {
    /// Not valid JSON, not an object, or a field missing or of the wrong type
    BadRequest,
    /// An unknown `cmd`, or a `run` id no command has
    UnknownCommand,
    /// `v` is not 1
    UnsupportedVersion,
    /// `run` of a command that changes files
    NotAllowed,
    /// `open` of a path that doesn't exist
    NotFound,
    /// `arke.exe --api`: Arke is running but didn't answer in time, or isn't running for a
    /// request that needs it (`search`); `search`: the computer index is off or not built yet
    Unavailable,
}

impl ErrorCode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::UnknownCommand => "unknown_command",
            Self::UnsupportedVersion => "unsupported_version",
            Self::NotAllowed => "not_allowed",
            Self::NotFound => "not_found",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
}

impl ApiError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::BadRequest, message)
}

/// Reads a request. Fields it doesn't know are ignored, so tools can send newer requests.
pub(crate) fn parse(bytes: &[u8]) -> Result<Request, ApiError> {
    // `WM_COPYDATA` senders often count the string's terminating NUL.
    let end = bytes
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |last| last + 1);
    let bytes = &bytes[..end];
    let value: Value =
        serde_json::from_slice(bytes).map_err(|err| bad(format!("not valid JSON: {err}")))?;
    let Some(object) = value.as_object() else {
        return Err(bad("the request is not a JSON object"));
    };
    match object.get("v") {
        None => return Err(bad("\"v\" is missing")),
        Some(v) if v.as_u64() == Some(VERSION) => {}
        Some(v) if v.is_number() => {
            return Err(ApiError::new(
                ErrorCode::UnsupportedVersion,
                format!("version {v} is not supported, only {VERSION}"),
            ));
        }
        Some(_) => return Err(bad("\"v\" is not a number")),
    }
    let cmd = match object.get("cmd") {
        None => return Err(bad("\"cmd\" is missing")),
        Some(Value::String(cmd)) => cmd.as_str(),
        Some(_) => return Err(bad("\"cmd\" is not a string")),
    };
    match cmd {
        "state" => match object.get("selection") {
            None => Ok(Request::State { selection: true }),
            Some(Value::Bool(selection)) => Ok(Request::State {
                selection: *selection,
            }),
            Some(_) => Err(bad("\"selection\" is not true or false")),
        },
        "commands" => Ok(Request::Commands),
        "open" => parse_open(object),
        "run" => match object.get("id") {
            Some(Value::String(id)) => Ok(Request::Run { id: id.clone() }),
            None => Err(bad("\"id\" is missing")),
            Some(_) => Err(bad("\"id\" is not a string")),
        },
        "search" => parse_search(object),
        "subscribe" => parse_subscribe(object),
        "unsubscribe" => match object.get("subscription") {
            Some(value) => value
                .as_u64()
                .map(|subscription| Request::Unsubscribe { subscription })
                .ok_or_else(|| bad("\"subscription\" is not a number")),
            None => Err(bad("\"subscription\" is missing")),
        },
        other => Err(ApiError::new(
            ErrorCode::UnknownCommand,
            format!("unknown cmd \"{other}\""),
        )),
    }
}

fn parse_search(object: &Map<String, Value>) -> Result<Request, ApiError> {
    let query = match object.get("query") {
        Some(Value::String(query)) if !query.trim().is_empty() => query.clone(),
        Some(Value::String(_)) => return Err(bad("\"query\" is empty")),
        None => return Err(bad("\"query\" is missing")),
        Some(_) => return Err(bad("\"query\" is not a string")),
    };
    let limit = match object.get("limit") {
        None | Some(Value::Null) => DEFAULT_SEARCH_LIMIT,
        // A larger one is cut, not refused.
        Some(Value::Number(n)) => match (n.as_u64(), n.as_i64()) {
            (Some(0), _) | (None, Some(_)) => return Err(bad("\"limit\" is less than 1")),
            (Some(limit), _) => {
                usize::try_from(limit).map_or(MAX_SEARCH_LIMIT, |l| l.min(MAX_SEARCH_LIMIT))
            }
            (None, None) => return Err(bad("\"limit\" is not a whole number")),
        },
        Some(_) => return Err(bad("\"limit\" is not a number")),
    };
    match object.get("scope") {
        None | Some(Value::Null) => {}
        Some(Value::String(scope)) if scope == "computer" => {}
        Some(Value::String(scope)) => {
            return Err(bad(format!(
                "\"scope\" \"{scope}\" is not supported, only \"computer\""
            )));
        }
        Some(_) => return Err(bad("\"scope\" is not a string")),
    }
    Ok(Request::Search { query, limit })
}

/// `"hwnd"` and `"window"`: a window handle as `"0x1A2B"` or a number.
fn parse_hwnd(object: &Map<String, Value>, field: &str) -> Result<Option<isize>, ApiError> {
    let Some(value) = object.get(field) else {
        return Ok(None);
    };
    let text = match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => return Err(bad(format!("\"{field}\" is not a window handle"))),
    };
    let parsed = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        usize::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<usize>().ok()
    };
    parsed
        .map(|value| Some(value.cast_signed()))
        .ok_or_else(|| bad(format!("\"{field}\" is not a window handle")))
}

fn parse_subscribe(object: &Map<String, Value>) -> Result<Request, ApiError> {
    let client = parse_hwnd(object, "hwnd")?
        .ok_or_else(|| bad("\"hwnd\" is missing: it is where events are sent"))?;
    let window = parse_hwnd(object, "window")?;
    let events = match object.get("events") {
        None => EventMask {
            folder: true,
            selection: true,
        },
        Some(Value::Array(items)) if !items.is_empty() => {
            let mut events = EventMask {
                folder: false,
                selection: false,
            };
            for item in items {
                match item.as_str() {
                    Some("folder") => events.folder = true,
                    Some("selection") => events.selection = true,
                    _ => {
                        return Err(bad(
                            "\"events\" holds something other than \"folder\" or \"selection\"",
                        ));
                    }
                }
            }
            events
        }
        Some(_) => return Err(bad("\"events\" is not a non-empty array")),
    };
    Ok(Request::Subscribe {
        client,
        window,
        events,
    })
}

fn parse_open(object: &Map<String, Value>) -> Result<Request, ApiError> {
    let path = match object.get("path") {
        Some(Value::String(path)) if !path.trim().is_empty() => PathBuf::from(path),
        Some(Value::String(_)) => return Err(bad("\"path\" is empty")),
        None => return Err(bad("\"path\" is missing")),
        Some(_) => return Err(bad("\"path\" is not a string")),
    };
    let new_tab = match object.get("new_tab") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(new_tab)) => *new_tab,
        Some(_) => return Err(bad("\"new_tab\" is not true or false")),
    };
    let select = match object.get("select") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let Value::String(item) = item else {
                    return Err(bad("\"select\" holds something other than names"));
                };
                // A full path stands for its name.
                if let Some(name) = Path::new(item).file_name() {
                    names.push(name.to_string_lossy().into_owned());
                }
            }
            names
        }
        Some(_) => return Err(bad("\"select\" is not an array of names")),
    };
    Ok(Request::Open {
        path,
        new_tab,
        select,
    })
}

/// A request as JSON again, to pass on to the resident Arke.
pub(crate) fn encode_request(request: &Request) -> String {
    let value = match request {
        Request::State { selection: true } => json!({ "v": VERSION, "cmd": "state" }),
        Request::State { selection: false } => {
            json!({ "v": VERSION, "cmd": "state", "selection": false })
        }
        Request::Commands => json!({ "v": VERSION, "cmd": "commands" }),
        Request::Open {
            path,
            new_tab,
            select,
        } => json!({
            "v": VERSION,
            "cmd": "open",
            "path": path.to_string_lossy(),
            "new_tab": new_tab,
            "select": select,
        }),
        Request::Run { id } => json!({ "v": VERSION, "cmd": "run", "id": id }),
        Request::Search { query, limit } => json!({
            "v": VERSION,
            "cmd": "search",
            "query": query,
            "limit": limit,
            "scope": "computer",
        }),
        Request::Subscribe {
            client,
            window,
            events,
        } => {
            let mut value = json!({
                "v": VERSION,
                "cmd": "subscribe",
                "hwnd": hwnd_text(*client),
                "events": events_json(*events),
            });
            if let Some(window) = window {
                value["window"] = json!(hwnd_text(*window));
            }
            value
        }
        Request::Unsubscribe { subscription } => json!({
            "v": VERSION,
            "cmd": "unsubscribe",
            "subscription": subscription,
        }),
    };
    value.to_string()
}

fn events_json(events: EventMask) -> Vec<&'static str> {
    let mut list = Vec::new();
    if events.folder {
        list.push("folder");
    }
    if events.selection {
        list.push("selection");
    }
    list
}

/// A request from the command line with its relative path made absolute: it means the folder the
/// command runs in, not the resident Arke's.
pub(crate) fn absolute(request: Request) -> Request {
    match request {
        Request::Open {
            path,
            new_tab,
            select,
        } if !path.is_absolute() && !arke_core::remote::is_remote(&path) => Request::Open {
            path: std::path::absolute(&path).unwrap_or(path),
            new_tab,
            select,
        },
        request => request,
    }
}

// ─── Replies

fn reply_bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

pub(crate) fn error_reply(error: &ApiError) -> Vec<u8> {
    reply_bytes(&json!({
        "v": VERSION,
        "error": { "code": error.code.as_str(), "message": error.message },
    }))
}

fn ok_json() -> Value {
    json!({ "v": VERSION, "ok": true })
}

/// Whether a reply is an error reply (`arke.exe --api` exits with 1 then).
pub(crate) fn is_error(reply: &[u8]) -> bool {
    serde_json::from_slice::<Value>(reply)
        .ok()
        .is_none_or(|value| value.get("error").is_some())
}

/// The commands `run` takes, with their names in the current language.
fn commands_json() -> Value {
    let commands: Vec<Value> = crate::commands::runnable()
        .map(|c| json!({ "id": c.id, "name": c.label() }))
        .collect();
    json!({ "v": VERSION, "commands": commands })
}

fn hwnd_text(hwnd: isize) -> String {
    format!("0x{:X}", hwnd as usize)
}

fn location_json(location: &Location) -> Value {
    match location {
        Location::Folder(path) => json!({ "kind": "folder", "path": path.to_string_lossy() }),
        Location::Remote(url) => json!({ "kind": "remote", "url": url }),
        Location::Search { path, query } => {
            let mut search = json!({ "kind": "search", "query": query });
            if let (Some(path), Some(object)) = (path, search.as_object_mut()) {
                object.insert("path".into(), Value::from(path.to_string_lossy()));
            }
            search
        }
        Location::Home => json!({ "kind": "home" }),
        Location::RecycleBin => json!({ "kind": "recycle_bin" }),
        Location::Other => json!({ "kind": "other" }),
    }
}

/// The `state` reply: windows front to back, the first being the one used last. Without
/// `selection` the panes have no `selection` field.
pub(crate) fn state_json(snapshot: &Snapshot, selection: bool) -> Value {
    let windows: Vec<Value> = snapshot
        .windows
        .iter()
        .enumerate()
        .map(|(w, window)| {
            let tabs: Vec<Value> = window
                .tabs
                .iter()
                .enumerate()
                .map(|(t, tab)| {
                    let panes: Vec<Value> = tab
                        .panes
                        .iter()
                        .enumerate()
                        .map(|(p, pane)| {
                            let mut value = json!({
                                "active": p == tab.active_pane,
                                "location": location_json(&pane.location),
                            });
                            if selection {
                                value["selection"] = json!(pane.selection);
                            }
                            value
                        })
                        .collect();
                    json!({ "active": t == window.active_tab, "panes": panes })
                })
                .collect();
            json!({ "hwnd": hwnd_text(window.hwnd), "active": w == 0, "tabs": tabs })
        })
        .collect();
    json!({ "v": VERSION, "windows": windows })
}

// ─── Answering

/// Which window an `open` or `run` is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// The window a `WM_COPYDATA` was sent to (its HWND); when that isn't a workspace window (a
    /// Properties window, a menu), the one used last
    Window(isize),
    /// The window used last (the command line)
    LastUsed,
}

/// Work for the UI thread, checked as far as it could be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Open {
        target: Target,
        /// A folder (an `open` of a file opens its folder with the file selected)
        path: PathBuf,
        new_tab: bool,
        select: Vec<String>,
    },
    Run {
        target: Target,
        id: &'static str,
    },
}

/// What a path is, as far as could be told in time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    Folder,
    File,
    Missing,
    /// Not told in time, not readable, or a remote location: opening it tells
    Unknown,
}

/// What answering needs from the outside, so tests can stand in for it.
pub(crate) trait Env {
    fn snapshot(&self) -> Snapshot;
    fn probe(&self, path: &Path) -> Probe;
    /// The best `limit` items of the whole computer's index that match `query`, in the order the
    /// This PC search shows them. Runs on the thread that answers (never the UI thread's own
    /// work), so it must not touch GPUI.
    fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>, ApiError>;
}

/// One item a `search` found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
    /// `None` for a folder, or when the index doesn't know
    pub(crate) size: Option<u64>,
}

/// The `search` reply.
fn search_json(hits: &[Hit]) -> Value {
    let hits: Vec<Value> = hits
        .iter()
        .map(|hit| {
            json!({
                "path": hit.path.to_string_lossy(),
                "is_dir": hit.is_dir,
                "size": hit.size,
            })
        })
        .collect();
    json!({ "v": VERSION, "hits": hits })
}

/// A reply and the work it promised.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) reply: Vec<u8>,
    pub(crate) action: Option<Action>,
}

/// Answers one request without touching GPUI.
pub(crate) fn answer(request: &[u8], target: Target, env: &impl Env) -> Answer {
    match parse(request).and_then(|request| respond(request, target, env)) {
        Ok((value, action)) => Answer {
            reply: reply_bytes(&value),
            action,
        },
        Err(error) => Answer {
            reply: error_reply(&error),
            action: None,
        },
    }
}

fn respond(
    request: Request,
    target: Target,
    env: &impl Env,
) -> Result<(Value, Option<Action>), ApiError> {
    match request {
        Request::State { selection } => Ok((state_json(&env.snapshot(), selection), None)),
        Request::Commands => Ok((commands_json(), None)),
        Request::Subscribe {
            client,
            window,
            events,
        } => {
            let window = window.or(match target {
                Target::Window(hwnd) => Some(hwnd),
                Target::LastUsed => None,
            });
            let id = subscribe(client, window, events);
            Ok((
                json!({ "v": VERSION, "ok": true, "subscription": id }),
                None,
            ))
        }
        Request::Unsubscribe { subscription } => Ok((
            json!({ "v": VERSION, "ok": true, "removed": unsubscribe(subscription) }),
            None,
        )),
        Request::Search { query, limit } => {
            // A `WM_COPYDATA` is answered in the window procedure, on the UI thread, which a
            // query must never hold: only the pipe (`arke.exe --api`) searches.
            if matches!(target, Target::Window(_)) {
                return Err(ApiError::new(
                    ErrorCode::Unavailable,
                    "search is not answered over WM_COPYDATA, use arke.exe --api or its pipe",
                ));
            }
            Ok((search_json(&env.search(&query, limit)?), None))
        }
        Request::Open {
            path,
            new_tab,
            mut select,
        } => {
            if !path.is_absolute() && !arke_core::remote::is_remote(&path) {
                return Err(bad("\"path\" is not a full path"));
            }
            let path = match env.probe(&path) {
                Probe::Missing => {
                    return Err(ApiError::new(
                        ErrorCode::NotFound,
                        format!("{} does not exist", path.display()),
                    ));
                }
                // A file: its folder, with it selected.
                Probe::File => {
                    let parts = path.parent().map(Path::to_path_buf).zip(
                        path.file_name()
                            .map(|name| name.to_string_lossy().into_owned()),
                    );
                    match parts {
                        Some((folder, name)) => {
                            select.insert(0, name);
                            folder
                        }
                        None => path,
                    }
                }
                Probe::Folder | Probe::Unknown => path,
            };
            Ok((
                ok_json(),
                Some(Action::Open {
                    target,
                    path,
                    new_tab,
                    select,
                }),
            ))
        }
        Request::Run { id } => {
            let Some(command) = crate::commands::find(&id) else {
                return Err(ApiError::new(
                    ErrorCode::UnknownCommand,
                    format!("no command has the id \"{id}\""),
                ));
            };
            if command.changes_files {
                return Err(ApiError::new(
                    ErrorCode::NotAllowed,
                    format!("\"{id}\" changes files, which the API doesn't do"),
                ));
            }
            Ok((
                ok_json(),
                Some(Action::Run {
                    target,
                    id: command.id,
                }),
            ))
        }
    }
}

/// The live state: the windows this process published, in Z-order.
struct Live;

impl Env for Live {
    fn snapshot(&self) -> Snapshot {
        snapshot(Some(
            crate::platform::sys::windows_front_to_back().as_slice(),
        ))
    }

    fn probe(&self, path: &Path) -> Probe {
        probe(path)
    }

    /// Asks the index on a helper thread of its own, so a slow query can't hold the caller (a
    /// window procedure, a pipe thread) past [`SEARCH_TIMEOUT`]; the query is told to stop then.
    fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>, ApiError> {
        let unavailable = |why: &str| ApiError::new(ErrorCode::Unavailable, why);
        let (tx, rx) = flume::bounded(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let (owned, flag) = (query.to_owned(), Arc::clone(&cancel));
        std::thread::Builder::new()
            .name("api-search".into())
            .spawn(move || {
                let _ = tx.send(crate::global_search::search_published(&owned, limit, &flag));
            })
            .map_err(|e| unavailable(&format!("could not start the search: {e}")))?;
        let Ok(found) = rx.recv_timeout(SEARCH_TIMEOUT) else {
            cancel.store(true, Ordering::Relaxed);
            return Err(unavailable("the search did not finish in time"));
        };
        match found {
            Ok(hits) => Ok(hits
                .into_iter()
                .map(|hit| Hit {
                    size: (!hit.is_dir).then_some(hit.size),
                    path: hit.path,
                    is_dir: hit.is_dir,
                })
                .collect()),
            Err(why) => Err(unavailable(why.message())),
        }
    }
}

/// No Arke is running (`arke.exe --api` answering by itself): no windows.
pub(crate) struct NotRunning;

impl Env for NotRunning {
    fn snapshot(&self) -> Snapshot {
        Snapshot::default()
    }

    fn probe(&self, path: &Path) -> Probe {
        probe(path)
    }

    fn search(&self, _: &str, _: usize) -> Result<Vec<Hit>, ApiError> {
        // The computer index lives in a running Arke (and `arke.exe --api` never reads it).
        Err(ApiError::new(ErrorCode::Unavailable, "Arke is not running"))
    }
}

/// Answers a request from either channel and queues its work for the UI thread.
pub(crate) fn serve(request: &[u8], target: Target, queue: &flume::Sender<Action>) -> Vec<u8> {
    let answer = answer(request, target, &Live);
    if let Some(action) = answer.action
        && queue.send(action).is_err()
    {
        return error_reply(&ApiError::new(ErrorCode::Unavailable, "Arke is quitting"));
    }
    answer.reply
}

/// What `path` is. Checked on a helper thread so a share that stopped answering can't hold the
/// caller (the window procedure) longer than [`PROBE_TIMEOUT`].
pub(crate) fn probe(path: &Path) -> Probe {
    if arke_core::remote::is_remote(path) {
        return Probe::Unknown;
    }
    let (tx, rx) = flume::bounded(1);
    let owned = path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("api-probe".into())
        .spawn(move || {
            let found = match std::fs::metadata(&owned) {
                Ok(meta) if meta.is_dir() => Probe::Folder,
                Ok(_) => Probe::File,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Probe::Missing,
                Err(_) => Probe::Unknown,
            };
            let _ = tx.send(found);
        });
    if spawned.is_err() {
        return Probe::Unknown;
    }
    rx.recv_timeout(PROBE_TIMEOUT).unwrap_or(Probe::Unknown)
}

// ─── Snapshot

/// What a pane shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Location {
    Folder(PathBuf),
    /// SFTP or WebDAV
    Remote(String),
    Search {
        /// What is searched; `None` for the whole PC
        path: Option<PathBuf>,
        query: String,
    },
    Home,
    RecycleBin,
    /// Settings, What's new and other pages
    Other,
}

/// A page over a pane (`workspace/pages.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    Home,
    RecycleBin,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaneState {
    pub(crate) location: Location,
    /// Full paths (URLs on a server)
    pub(crate) selection: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabState {
    pub(crate) panes: Vec<PaneState>,
    pub(crate) active_pane: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowState {
    pub(crate) hwnd: isize,
    pub(crate) tabs: Vec<TabState>,
    pub(crate) active_tab: usize,
}

/// The windows a reply describes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    pub(crate) windows: Vec<Arc<WindowState>>,
}

/// A pane as a window renders it, for [`publish`].
pub(crate) struct PaneInput<'a> {
    pub(crate) explorer: &'a Explorer,
    pub(crate) page: Option<Page>,
}

pub(crate) struct TabInput<'a> {
    pub(crate) panes: Vec<PaneInput<'a>>,
    pub(crate) active_pane: usize,
}

/// What a pane's state is made from. Every frame compares it with the pane in place
/// ([`Self::matches`]), which reads a few numbers and one path and builds nothing; only when
/// something moved is the state built again and the key taken anew.
#[derive(Debug)]
struct PaneKey {
    spot: Spot,
    /// The selection's revision, which every change to it moves (names, cursor, anchor): which
    /// names are selected, without walking them however many there are.
    selection: u64,
    /// The listing (its order is the selection's order): its generation and version, which every
    /// change bumps (the list itself can change in place, at the same address).
    entries: (u64, u64),
    /// Search results shown: see [`SearchKey`].
    search: Option<SearchKey>,
}

/// Search results shown: the hits (by address), the cursor, whether the user picked a
/// selection, and that selection's revision.
type SearchKey = (usize, Option<usize>, bool, u64);

/// Where a pane is, as [`location_of`] reads it: what the location is made from (the path, not
/// the URL a server's location is written as), so a frame compares it without building it.
#[derive(Debug)]
enum Spot {
    Page(Page),
    Search {
        path: Option<PathBuf>,
        query: String,
    },
    Path(Option<PathBuf>),
}

impl Spot {
    fn of(pane: &PaneInput<'_>) -> Self {
        if let Some(page) = pane.page {
            return Self::Page(page);
        }
        let explorer = pane.explorer;
        if searching(explorer) {
            return Self::Search {
                path: search_root(explorer).map(Path::to_path_buf),
                query: explorer.query.clone(),
            };
        }
        Self::Path(explorer.display_path().map(Path::to_path_buf))
    }

    /// Whether `pane` is still where this says, compared in place.
    fn is(&self, pane: &PaneInput<'_>) -> bool {
        let explorer = pane.explorer;
        match (self, pane.page) {
            (Self::Page(was), Some(now)) => *was == now,
            (Self::Page(_), None) | (Self::Search { .. } | Self::Path(_), Some(_)) => false,
            (Self::Search { path, query }, None) => {
                searching(explorer)
                    && *query == explorer.query
                    && path.as_deref() == search_root(explorer)
            }
            (Self::Path(path), None) => {
                !searching(explorer) && path.as_deref() == explorer.display_path()
            }
        }
    }
}

impl PaneKey {
    fn of(pane: &PaneInput<'_>) -> Self {
        let explorer = pane.explorer;
        Self {
            spot: Spot::of(pane),
            selection: explorer.selection.revision(),
            entries: entries_key(explorer),
            search: search_key(explorer),
        }
    }

    /// Whether the key taken now would be this one.
    fn matches(&self, pane: &PaneInput<'_>) -> bool {
        let explorer = pane.explorer;
        self.selection == explorer.selection.revision()
            && self.entries == entries_key(explorer)
            && self.search == search_key(explorer)
            && self.spot.is(pane)
    }
}

#[derive(Debug)]
struct WindowKey {
    hwnd: isize,
    active_tab: usize,
    tabs: Vec<(usize, Vec<PaneKey>)>,
}

impl WindowKey {
    fn of(hwnd: isize, active_tab: usize, tabs: &[TabInput<'_>]) -> Self {
        Self {
            hwnd,
            active_tab,
            tabs: tabs
                .iter()
                .map(|tab| (tab.active_pane, tab.panes.iter().map(PaneKey::of).collect()))
                .collect(),
        }
    }

    /// Whether the key taken now would be this one, compared in place.
    fn matches(&self, hwnd: isize, active_tab: usize, tabs: &[TabInput<'_>]) -> bool {
        self.hwnd == hwnd
            && self.active_tab == active_tab
            && self.tabs.len() == tabs.len()
            && self
                .tabs
                .iter()
                .zip(tabs)
                .all(|((active_pane, panes), tab)| {
                    *active_pane == tab.active_pane
                        && panes.len() == tab.panes.len()
                        && panes
                            .iter()
                            .zip(&tab.panes)
                            .all(|(key, pane)| key.matches(pane))
                })
    }
}

struct Published {
    key: WindowKey,
    state: Arc<WindowState>,
}

/// Each workspace window's state, by GPUI window id.
static WINDOWS: Mutex<BTreeMap<u64, Published>> = Mutex::new(BTreeMap::new());

/// The pane is showing search results.
fn searching(explorer: &Explorer) -> bool {
    explorer.search.mode && !explorer.query.trim().is_empty()
}

fn location_of(pane: &PaneInput<'_>) -> Location {
    match pane.page {
        Some(Page::Home) => return Location::Home,
        Some(Page::RecycleBin) => return Location::RecycleBin,
        Some(Page::Other) => return Location::Other,
        None => {}
    }
    let explorer = pane.explorer;
    if searching(explorer) {
        return Location::Search {
            path: search_root(explorer).map(Path::to_path_buf),
            query: explorer.query.clone(),
        };
    }
    match explorer.display_path() {
        Some(path) if arke_core::remote::is_remote(path) => Location::Remote(remote_text(path)),
        Some(path) => Location::Folder(path.to_path_buf()),
        None => Location::Other,
    }
}

/// What a search searches: `None` for the whole PC.
fn search_root(explorer: &Explorer) -> Option<&Path> {
    match explorer.active_scope() {
        Scope::Computer => None,
        Scope::Here | Scope::Subfolders => explorer
            .search
            .results
            .as_ref()
            .map(|r| r.root.as_path())
            .or_else(|| explorer.display_path()),
    }
}

/// A server location as its URL.
fn remote_text(path: &Path) -> String {
    arke_core::remote::RemoteUrl::from_path(path).map_or_else(
        || path.to_string_lossy().into_owned(),
        |url| url.to_string(),
    )
}

fn path_text(path: &Path) -> String {
    if arke_core::remote::is_remote(path) {
        remote_text(path)
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// The listing's generation and version (see [`PaneKey::entries`]).
fn entries_key(explorer: &Explorer) -> (u64, u64) {
    explorer
        .model
        .as_ref()
        .map_or((0, 0), |m| (m.generation, m.version))
}

/// See [`SearchKey`]; `None` while no search results are shown.
fn search_key(explorer: &Explorer) -> Option<SearchKey> {
    let pick = &explorer.search_pick;
    explorer
        .search
        .results
        .as_ref()
        .filter(|_| searching(explorer))
        .map(|r| {
            (
                Arc::as_ptr(&r.hits) as usize,
                explorer.search.cursor,
                pick.picked,
                pick.selection.revision(),
            )
        })
}

/// The selection as full paths: the items selected in list order, or in a search the results
/// selected (as the menus take them).
fn selection_of(pane: &PaneInput<'_>) -> Vec<String> {
    if pane.page.is_some() {
        return Vec::new();
    }
    let explorer = pane.explorer;
    if searching(explorer) {
        return explorer
            .selected_hits()
            .iter()
            .map(|(path, _)| path_text(path))
            .collect();
    }
    let selection = &explorer.selection;
    let Some(model) = explorer.model.as_ref().filter(|_| !selection.is_empty()) else {
        return Vec::new();
    };
    let mut names: Vec<&Arc<str>> = model
        .entries
        .iter()
        .filter(|e| selection.contains(&e.name))
        .map(|e| &e.name)
        .collect();
    if names.len() < selection.len() {
        // Some aren't in the listing (still loading, or in an expanded tree folder): those go
        // after, by name.
        let seen: HashSet<Arc<str>> = names.iter().map(|n| Arc::clone(*n)).collect();
        let mut rest: Vec<&Arc<str>> = selection.names().filter(|n| !seen.contains(*n)).collect();
        rest.sort_unstable();
        names.extend(rest);
    }
    names
        .into_iter()
        .map(|name| path_text(&model.path.join(&**name)))
        .collect()
}

/// Keeps the state of one window fresh; called as it renders. When nothing it is made from
/// changed (nearly every frame) nothing is built: the last key is compared with the panes in
/// place. Returns whether the state was built and published again.
pub(crate) fn publish(window: u64, hwnd: isize, active_tab: usize, tabs: &[TabInput<'_>]) -> bool {
    let same = WINDOWS
        .lock()
        .get(&window)
        .is_some_and(|p| p.key.matches(hwnd, active_tab, tabs));
    if same {
        return false;
    }
    let key = WindowKey::of(hwnd, active_tab, tabs);
    let state = Arc::new(window_state(hwnd, active_tab, tabs));
    let previous = WINDOWS.lock().insert(
        window,
        Published {
            key,
            state: Arc::clone(&state),
        },
    );
    if let Some(previous) = previous {
        emit_events(&previous.state, &state);
    }
    true
}

/// A window's state, selections listed.
pub(crate) fn window_state(hwnd: isize, active_tab: usize, tabs: &[TabInput<'_>]) -> WindowState {
    WindowState {
        hwnd,
        active_tab,
        tabs: tabs
            .iter()
            .map(|tab| TabState {
                active_pane: tab.active_pane,
                panes: tab
                    .panes
                    .iter()
                    .map(|pane| PaneState {
                        location: location_of(pane),
                        selection: selection_of(pane),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// A window closed.
pub(crate) fn forget(window: u64) {
    let hwnd = WINDOWS.lock().remove(&window).map(|p| p.state.hwnd);
    if let Some(hwnd) = hwnd {
        // Subscriptions for that window go with it; all-windows ones stay.
        SUBSCRIPTIONS
            .lock()
            .retain(|subscription| subscription.window != Some(hwnd));
    }
}

/// Starts the thread that sends events to client windows, once per process.
pub(crate) fn start_notifications() {
    // Bounded: a client that stops reading loses events rather than growing Arke's memory; it can
    // always ask `state` again. 1024 is far more than a person's clicking and typing makes.
    let (tx, rx) = flume::bounded(1024);
    if NOTIFY.set(tx).is_err() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("api-events".into())
        .spawn(move || {
            for (client, bytes) in rx {
                let _ = crate::platform::sys::send_window_message(client, &bytes);
            }
        });
}

fn subscribe(client: isize, window: Option<isize>, events: EventMask) -> u64 {
    let mut subscriptions = SUBSCRIPTIONS.lock();
    if let Some(subscription) = subscriptions
        .iter_mut()
        .find(|s| s.client == client && s.window == window)
    {
        subscription.events = events;
        return subscription.id;
    }
    let id = NEXT_SUBSCRIPTION.fetch_add(1, Ordering::Relaxed) + 1;
    if subscriptions.len() >= MAX_SUBSCRIPTIONS {
        subscriptions.remove(0);
    }
    subscriptions.push(Subscription {
        id,
        client,
        window,
        events,
    });
    id
}

fn unsubscribe(id: u64) -> bool {
    let mut subscriptions = SUBSCRIPTIONS.lock();
    let len = subscriptions.len();
    subscriptions.retain(|subscription| subscription.id != id);
    subscriptions.len() != len
}

/// Which event a change is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventKind {
    Folder,
    Selection,
}

/// The events between two states of one window (the active tab's active pane), with their JSON.
fn event_changes(before: &WindowState, after: &WindowState) -> Vec<(EventKind, Value)> {
    let Some(before_tab) = before.tabs.get(before.active_tab) else {
        return Vec::new();
    };
    let Some(after_tab) = after.tabs.get(after.active_tab) else {
        return Vec::new();
    };
    let Some(before_pane) = before_tab.panes.get(before_tab.active_pane) else {
        return Vec::new();
    };
    let Some(after_pane) = after_tab.panes.get(after_tab.active_pane) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    if before_pane.location != after_pane.location {
        events.push((
            EventKind::Folder,
            json!({
                "v": VERSION,
                "event": "folder",
                "window": hwnd_text(after.hwnd),
                "tab": after.active_tab,
                "pane": after_tab.active_pane,
                "location": location_json(&after_pane.location),
            }),
        ));
    }
    if before_pane.selection != after_pane.selection {
        events.push((
            EventKind::Selection,
            json!({
                "v": VERSION,
                "event": "selection",
                "window": hwnd_text(after.hwnd),
                "tab": after.active_tab,
                "pane": after_tab.active_pane,
                "location": location_json(&after_pane.location),
                "selection": after_pane.selection,
            }),
        ));
    }
    events
}

/// The events one window's new state has, for every subscription that wants them.
fn emit_events(before: &WindowState, after: &WindowState) {
    let events: Vec<(EventKind, Vec<u8>)> = event_changes(before, after)
        .into_iter()
        .map(|(kind, event)| (kind, event.to_string().into_bytes()))
        .collect();
    if events.is_empty() {
        return;
    }
    let Some(sender) = NOTIFY.get() else {
        return;
    };
    let subscriptions = SUBSCRIPTIONS.lock();
    for subscription in subscriptions
        .iter()
        .filter(|s| s.window.is_none_or(|hwnd| hwnd == after.hwnd))
    {
        for (kind, event) in &events {
            let wanted = match kind {
                EventKind::Folder => subscription.events.folder,
                EventKind::Selection => subscription.events.selection,
            };
            if wanted {
                let _ = sender.try_send((subscription.client, event.clone()));
            }
        }
    }
}

/// The GPUI window id of the workspace window `hwnd`.
pub(crate) fn window_of(hwnd: isize) -> Option<u64> {
    WINDOWS
        .lock()
        .iter()
        .find(|(_, p)| p.state.hwnd == hwnd)
        .map(|(id, _)| *id)
}

/// The published windows: in `order` (HWNDs front to back), leaving out those not in it, or in
/// the order they opened.
pub(crate) fn snapshot(order: Option<&[isize]>) -> Snapshot {
    let mut windows: Vec<Arc<WindowState>> = WINDOWS
        .lock()
        .values()
        .map(|p| Arc::clone(&p.state))
        .collect();
    if let Some(order) = order {
        windows.retain(|w| order.contains(&w.hwnd));
        windows.sort_by_key(|w| order.iter().position(|h| *h == w.hwnd));
    }
    Snapshot { windows }
}

// ─── Command line

/// Writes a reply to the launching terminal (or wherever stdout goes) and returns the exit code:
/// 1 for an error reply.
pub(crate) fn print_reply(reply: &[u8]) -> std::process::ExitCode {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(reply);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
    if is_error(reply) {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_request_mangled_by_windows_powershell_is_read_from_the_raw_command_line() {
        // PowerShell 7.3+ and cmd: the argument is the JSON.
        let json = r#"{"v":1,"cmd":"state"}"#;
        assert_eq!(command_line_request(json, "ignored"), json);
        // Windows PowerShell 5.1: the quotes are gone from the argument, not from the line.
        let raw = r#""C:\Program Files\Arke\arke.exe" --api {"v":1,"cmd":"state"}"#;
        assert_eq!(command_line_request("{v:1,cmd:state}", raw), json);
        // ... and with a space in it, the whole request is wrapped in one more pair.
        let open = r#"{"v":1,"cmd":"open","path":"S:\\Studio\\Client work","new_tab":true}"#;
        let raw = format!(r#"arke.exe --api "{open}""#);
        assert_eq!(command_line_request("{v:1,cmd:open,path:S:", &raw), open);
        // Not JSON either way: the argument as given, for the bad_request reply.
        assert_eq!(
            command_line_request("state", "arke.exe --api state"),
            "state"
        );
        assert_eq!(command_line_request("", "arke.exe --api"), "");
    }

    #[test]
    fn piped_requests_are_read_in_any_encoding_powershell_uses() {
        let json = r#"{"v":1,"cmd":"state"}"#;
        assert_eq!(stdin_text(json.as_bytes()), json);
        let bom: Vec<u8> = [0xEF, 0xBB, 0xBF].into_iter().chain(json.bytes()).collect();
        assert_eq!(stdin_text(&bom), json);
        let le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(json.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(stdin_text(&le), json);
        let be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain(json.encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        assert_eq!(stdin_text(&be), json);
    }

    use super::*;

    struct Fake {
        snapshot: Snapshot,
        probe: Probe,
    }

    impl Env for Fake {
        fn snapshot(&self) -> Snapshot {
            self.snapshot.clone()
        }

        fn probe(&self, _: &Path) -> Probe {
            self.probe
        }

        fn search(&self, _: &str, _: usize) -> Result<Vec<Hit>, ApiError> {
            Ok(Vec::new())
        }
    }

    /// A computer index of a few items, which notes what it was asked and on which thread.
    struct FakeIndex {
        asked: Mutex<Vec<(String, usize, std::thread::ThreadId)>>,
        /// `Err` for an index that is off or still being built
        index: Result<Vec<Hit>, &'static str>,
    }

    impl Env for FakeIndex {
        fn snapshot(&self) -> Snapshot {
            Snapshot::default()
        }

        fn probe(&self, _: &Path) -> Probe {
            Probe::Unknown
        }

        fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>, ApiError> {
            self.asked
                .lock()
                .push((query.to_owned(), limit, std::thread::current().id()));
            match &self.index {
                Ok(hits) => Ok(hits.iter().take(limit).cloned().collect()),
                Err(why) => Err(ApiError::new(ErrorCode::Unavailable, *why)),
            }
        }
    }

    fn hit(path: &str, is_dir: bool, size: Option<u64>) -> Hit {
        Hit {
            path: PathBuf::from(path),
            is_dir,
            size,
        }
    }

    fn env(probe: Probe) -> Fake {
        Fake {
            snapshot: Snapshot::default(),
            probe,
        }
    }

    fn reply(request: &str, probe: Probe) -> (Value, Option<Action>) {
        let answer = answer(request.as_bytes(), Target::LastUsed, &env(probe));
        (
            serde_json::from_slice(&answer.reply).unwrap(),
            answer.action,
        )
    }

    fn code(request: &str) -> String {
        let (value, action) = reply(request, Probe::Folder);
        assert!(action.is_none(), "an error queues nothing: {request}");
        assert_eq!(value["v"], 1);
        value["error"]["code"].as_str().unwrap().to_owned()
    }

    #[test]
    fn requests_parse() {
        assert_eq!(
            parse(br#"{"v":1,"cmd":"state","extra":[1,2]}"#),
            Ok(Request::State { selection: true })
        );
        assert_eq!(
            parse(br#"{"v":1,"cmd":"state","selection":false}"#),
            Ok(Request::State { selection: false })
        );
        assert_eq!(
            parse(br#"{"v":1,"cmd":"state","selection":"no"}"#).map_err(|e| e.code),
            Err(ErrorCode::BadRequest)
        );
        assert_eq!(parse(br#"{"cmd":"commands","v":1}"#), Ok(Request::Commands));
        // With the terminating NUL a `WM_COPYDATA` sender counted.
        assert_eq!(
            parse(b"{\"v\":1,\"cmd\":\"state\"}\0"),
            Ok(Request::State { selection: true })
        );
        assert_eq!(
            parse(br#"{"v":1,"cmd":"open","path":"C:\\work"}"#),
            Ok(Request::Open {
                path: PathBuf::from(r"C:\work"),
                new_tab: false,
                select: Vec::new(),
            })
        );
        assert_eq!(
            parse(
                r#"{"v":1,"cmd":"open","path":"C:\\測試","new_tab":true,"select":["a b.txt","C:\\測試\\c.txt"]}"#
                    .as_bytes()
            ),
            Ok(Request::Open {
                path: PathBuf::from(r"C:\測試"),
                new_tab: true,
                // A full path stands for its name.
                select: vec!["a b.txt".into(), "c.txt".into()],
            })
        );
        assert_eq!(
            parse(br#"{"v":1,"cmd":"run","id":"refresh"}"#),
            Ok(Request::Run {
                id: "refresh".into()
            })
        );
    }

    #[test]
    fn subscribe_requests_parse_and_encode() {
        assert_eq!(
            parse(br#"{"v":1,"cmd":"subscribe","hwnd":"0x1234"}"#),
            Ok(Request::Subscribe {
                client: 0x1234,
                window: None,
                events: EventMask {
                    folder: true,
                    selection: true
                },
            })
        );
        assert_eq!(
            parse(
                br#"{"v":1,"cmd":"subscribe","hwnd":"0x1234","window":"0x99","events":["selection"]}"#
            ),
            Ok(Request::Subscribe {
                client: 0x1234,
                window: Some(0x99),
                events: EventMask {
                    folder: false,
                    selection: true
                },
            })
        );
        assert_eq!(
            parse(br#"{"v":1,"cmd":"unsubscribe","subscription":7}"#),
            Ok(Request::Unsubscribe { subscription: 7 })
        );
        let request = Request::Subscribe {
            client: 0x1234,
            window: Some(0x99),
            events: EventMask {
                folder: false,
                selection: true,
            },
        };
        assert_eq!(parse(encode_request(&request).as_bytes()), Ok(request));
    }

    #[test]
    fn events_say_what_changed() {
        let state = |location, selection: &[&str]| WindowState {
            hwnd: 0x1234,
            active_tab: 0,
            tabs: vec![TabState {
                active_pane: 0,
                panes: vec![PaneState {
                    location,
                    selection: selection.iter().map(|s| (*s).to_owned()).collect(),
                }],
            }],
        };
        let a = state(Location::Folder(PathBuf::from(r"C:\a")), &[r"C:\a\one.txt"]);
        let b = state(Location::Folder(PathBuf::from(r"C:\b")), &[r"C:\b\two.txt"]);
        let changes = event_changes(&a, &b);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].0, EventKind::Folder);
        assert_eq!(changes[0].1["event"], "folder");
        assert_eq!(changes[0].1["window"], "0x1234");
        assert_eq!(changes[0].1["location"]["path"], r"C:\b");
        assert_eq!(changes[1].0, EventKind::Selection);
        assert_eq!(changes[1].1["event"], "selection");
        assert_eq!(changes[1].1["selection"], json!([r"C:\b\two.txt"]));
        assert!(event_changes(&b, &b).is_empty(), "nothing changed");
    }

    #[test]
    fn every_error_code() {
        for request in [
            "not json",
            "[1]",
            r#"{"cmd":"state"}"#,
            r#"{"v":"1","cmd":"state"}"#,
            r#"{"v":1}"#,
            r#"{"v":1,"cmd":5}"#,
            r#"{"v":1,"cmd":"open"}"#,
            r#"{"v":1,"cmd":"open","path":""}"#,
            r#"{"v":1,"cmd":"open","path":"C:\\x","new_tab":"yes"}"#,
            r#"{"v":1,"cmd":"open","path":"C:\\x","select":"a.txt"}"#,
            r#"{"v":1,"cmd":"open","path":"C:\\x","select":[1]}"#,
            r#"{"v":1,"cmd":"open","path":"relative\\x"}"#,
            r#"{"v":1,"cmd":"run"}"#,
            r#"{"v":1,"cmd":"search"}"#,
            r#"{"v":1,"cmd":"search","query":""}"#,
            r#"{"v":1,"cmd":"search","query":"  "}"#,
            r#"{"v":1,"cmd":"search","query":5}"#,
            r#"{"v":1,"cmd":"search","query":"a","limit":0}"#,
            r#"{"v":1,"cmd":"search","query":"a","limit":-3}"#,
            r#"{"v":1,"cmd":"search","query":"a","limit":2.5}"#,
            r#"{"v":1,"cmd":"search","query":"a","limit":"9"}"#,
            r#"{"v":1,"cmd":"search","query":"a","scope":"folder"}"#,
            r#"{"v":1,"cmd":"search","query":"a","scope":1}"#,
        ] {
            assert_eq!(code(request), "bad_request", "{request}");
        }
        assert_eq!(code(r#"{"v":2,"cmd":"state"}"#), "unsupported_version");
        assert_eq!(code(r#"{"v":0}"#), "unsupported_version");
        assert_eq!(code(r#"{"v":1,"cmd":"explode"}"#), "unknown_command");
        assert_eq!(
            code(r#"{"v":1,"cmd":"run","id":"no_such_thing"}"#),
            "unknown_command"
        );
        assert_eq!(code(r#"{"v":1,"cmd":"run","id":"delete"}"#), "not_allowed");
        let (value, action) = reply(r#"{"v":1,"cmd":"open","path":"C:\\gone"}"#, Probe::Missing);
        assert_eq!(value["error"]["code"], "not_found");
        assert!(value["error"]["message"].as_str().is_some());
        assert!(action.is_none());
    }

    #[test]
    fn open_queues_the_folder_and_what_to_select() {
        let (value, action) = reply(
            r#"{"v":1,"cmd":"open","path":"C:\\work","new_tab":true,"select":["a.txt"]}"#,
            Probe::Folder,
        );
        assert_eq!(value, json!({ "v": 1, "ok": true }));
        assert_eq!(
            action,
            Some(Action::Open {
                target: Target::LastUsed,
                path: PathBuf::from(r"C:\work"),
                new_tab: true,
                select: vec!["a.txt".into()],
            })
        );
        // A file: its folder, with it selected.
        let (_, action) = reply(
            r#"{"v":1,"cmd":"open","path":"C:\\work\\report.docx"}"#,
            Probe::File,
        );
        assert_eq!(
            action,
            Some(Action::Open {
                target: Target::LastUsed,
                path: PathBuf::from(r"C:\work"),
                new_tab: false,
                select: vec!["report.docx".into()],
            })
        );
        // A share that doesn't answer in time is opened as it is.
        let (value, action) = reply(
            r#"{"v":1,"cmd":"open","path":"\\\\nas\\x"}"#,
            Probe::Unknown,
        );
        assert_eq!(value["ok"], true);
        assert!(matches!(action, Some(Action::Open { .. })));
    }

    #[test]
    fn run_queues_allowed_commands_only() {
        let answer = answer(
            br#"{"v":1,"cmd":"run","id":"refresh"}"#,
            Target::Window(0x1234),
            &env(Probe::Folder),
        );
        assert_eq!(
            answer.action,
            Some(Action::Run {
                target: Target::Window(0x1234),
                id: "refresh",
            })
        );
        for blocked in [
            "paste",
            "delete",
            "delete_permanently",
            "new_folder",
            "undo",
            "redo",
            "copy_to_peer",
            "move_to_peer",
        ] {
            let request = format!(r#"{{"v":1,"cmd":"run","id":"{blocked}"}}"#);
            assert_eq!(code(&request), "not_allowed", "{blocked}");
        }
    }

    #[test]
    fn commands_list_leaves_out_the_ones_that_change_files() {
        let (value, _) = reply(r#"{"v":1,"cmd":"commands"}"#, Probe::Folder);
        let ids: Vec<&str> = value["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"refresh") && ids.contains(&"new_tab"));
        for blocked in ["paste", "delete", "undo", "copy_to_peer", "move_to_peer"] {
            assert!(!ids.contains(&blocked), "{blocked}");
        }
        for command in value["commands"].as_array().unwrap() {
            assert!(!command["name"].as_str().unwrap().is_empty());
        }
    }

    #[test]
    fn no_arke_running_has_no_windows() {
        let answer = answer(br#"{"v":1,"cmd":"state"}"#, Target::LastUsed, &NotRunning);
        assert_eq!(
            serde_json::from_slice::<Value>(&answer.reply).unwrap(),
            json!({ "v": 1, "windows": [] })
        );
        assert!(!is_error(&answer.reply));
        assert!(is_error(&error_reply(&bad("x"))));
        assert!(is_error(b"garbage"));
    }

    #[test]
    fn state_lists_windows_front_to_back() {
        let window = |hwnd: isize, location: Location| {
            Arc::new(WindowState {
                hwnd,
                tabs: vec![TabState {
                    panes: vec![PaneState {
                        location,
                        selection: Vec::new(),
                    }],
                    active_pane: 0,
                }],
                active_tab: 0,
            })
        };
        let snapshot = Snapshot {
            windows: vec![
                window(0x1A2B3C, Location::Home),
                window(
                    0x10,
                    Location::Search {
                        path: None,
                        query: "report".into(),
                    },
                ),
            ],
        };
        let value = state_json(&snapshot, true);
        assert_eq!(
            value["windows"][0]["tabs"][0]["panes"][0]["selection"],
            json!([])
        );
        // Asked without the selection: the field isn't there, the rest is the same.
        let lean = state_json(&snapshot, false);
        let pane = &lean["windows"][0]["tabs"][0]["panes"][0];
        assert!(pane.get("selection").is_none(), "{pane}");
        assert_eq!(pane["location"], json!({ "kind": "home" }));
        assert_eq!(value["windows"][0]["hwnd"], "0x1A2B3C");
        assert_eq!(value["windows"][0]["active"], true);
        assert_eq!(value["windows"][1]["active"], false);
        assert_eq!(
            value["windows"][0]["tabs"][0]["panes"][0]["location"],
            json!({ "kind": "home" })
        );
        // The whole PC: no path.
        assert_eq!(
            value["windows"][1]["tabs"][0]["panes"][0]["location"],
            json!({ "kind": "search", "query": "report" })
        );
        assert_eq!(
            location_json(&Location::Search {
                path: Some(PathBuf::from(r"D:\Work")),
                query: "x".into(),
            }),
            json!({ "kind": "search", "path": r"D:\Work", "query": "x" })
        );
        assert_eq!(
            location_json(&Location::Remote("sftp://host/home".into())),
            json!({ "kind": "remote", "url": "sftp://host/home" })
        );
        assert_eq!(
            location_json(&Location::RecycleBin),
            json!({ "kind": "recycle_bin" })
        );
        assert_eq!(location_json(&Location::Other), json!({ "kind": "other" }));
    }

    #[test]
    fn requests_encode_back_to_the_same_request() {
        for request in [
            Request::State { selection: true },
            Request::State { selection: false },
            Request::Commands,
            Request::Open {
                path: PathBuf::from(r"C:\測試\a b"),
                new_tab: true,
                select: vec!["x.txt".into()],
            },
            Request::Run {
                id: "refresh".into(),
            },
            Request::Search {
                query: "報告 ext:pdf".into(),
                limit: 7,
            },
            Request::Subscribe {
                client: 0x1234,
                window: Some(0x99),
                events: EventMask {
                    folder: true,
                    selection: false,
                },
            },
            Request::Subscribe {
                client: 0x1234,
                window: None,
                events: EventMask {
                    folder: true,
                    selection: true,
                },
            },
            Request::Unsubscribe { subscription: 7 },
        ] {
            assert_eq!(parse(encode_request(&request).as_bytes()), Ok(request));
        }
    }

    #[test]
    fn relative_paths_become_absolute_on_the_command_line() {
        let Request::Open { path, .. } = absolute(Request::Open {
            path: PathBuf::from("sub"),
            new_tab: false,
            select: Vec::new(),
        }) else {
            panic!("still an open request");
        };
        assert!(
            path.is_absolute() && path.ends_with("sub"),
            "{}",
            path.display()
        );
    }

    #[test]
    fn search_requests_parse_with_defaults_and_a_capped_limit() {
        let search = |json: &str| parse(json.as_bytes());
        let request = |query: &str, limit: usize| -> Result<Request, ApiError> {
            Ok(Request::Search {
                query: query.into(),
                limit,
            })
        };
        assert_eq!(
            search(r#"{"v":1,"cmd":"search","query":"report ext:pdf"}"#),
            request("report ext:pdf", 50)
        );
        assert_eq!(
            search(
                r#"{"v":1,"cmd":"search","query":"report ext:pdf","limit":50,"scope":"computer"}"#
            ),
            request("report ext:pdf", 50)
        );
        // `null` is as good as leaving it out.
        assert_eq!(
            search(r#"{"v":1,"cmd":"search","query":"a","limit":null,"scope":null}"#),
            request("a", 50)
        );
        assert_eq!(
            search(r#"{"v":1,"cmd":"search","query":"a","limit":1}"#),
            request("a", 1)
        );
        assert_eq!(
            search(r#"{"v":1,"cmd":"search","query":"a","limit":1000}"#),
            request("a", 1000)
        );
        // Larger is cut to 1000, not refused, however large.
        assert_eq!(
            search(r#"{"v":1,"cmd":"search","query":"a","limit":1001}"#),
            request("a", 1000)
        );
        assert_eq!(
            search(r#"{"v":1,"cmd":"search","query":"a","limit":18446744073709551615}"#),
            request("a", 1000)
        );
        // The query is kept as written.
        assert_eq!(
            search(r#"{"v":1,"cmd":"search","query":" size:>1mb dm:today "}"#),
            request(" size:>1mb dm:today ", 50)
        );
    }

    #[test]
    fn search_replies_have_hits_and_no_ok() {
        let index = FakeIndex {
            asked: Mutex::new(Vec::new()),
            index: Ok(vec![
                hit(r"C:\docs\report.pdf", false, Some(12345)),
                hit(r"C:\docs\reports", true, None),
            ]),
        };
        let answer = answer(
            br#"{"v":1,"cmd":"search","query":"report"}"#,
            Target::LastUsed,
            &index,
        );
        assert!(answer.action.is_none());
        assert!(!is_error(&answer.reply));
        assert_eq!(
            serde_json::from_slice::<Value>(&answer.reply).unwrap(),
            json!({
                "v": 1,
                "hits": [
                    { "path": r"C:\docs\report.pdf", "is_dir": false, "size": 12345 },
                    { "path": r"C:\docs\reports", "is_dir": true, "size": null },
                ],
            })
        );
        // Nothing found is an empty list, not an error.
        let empty = search_json(&[]);
        assert_eq!(empty, json!({ "v": 1, "hits": [] }));
        assert_eq!(index.asked.lock()[0].0, "report");
        assert_eq!(index.asked.lock()[0].1, 50);
    }

    #[test]
    fn a_search_is_answered_from_the_index_without_the_ui_thread() {
        let index = Arc::new(FakeIndex {
            asked: Mutex::new(Vec::new()),
            index: Ok((0..5)
                .map(|n| hit(&format!(r"C:\x\{n}.txt"), false, Some(n)))
                .collect()),
        });
        let caller = std::thread::current().id();
        // The window procedure and the pipe thread answer on threads of their own; the answer
        // needs nothing but the index (no GPUI context is made here).
        let on_pipe_thread = Arc::clone(&index);
        let reply = std::thread::spawn(move || {
            answer(
                br#"{"v":1,"cmd":"search","query":"x","limit":3}"#,
                Target::LastUsed,
                &*on_pipe_thread,
            )
            .reply
        })
        .join()
        .unwrap();
        let value: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(value["hits"].as_array().unwrap().len(), 3);
        assert_eq!(value["hits"][2]["path"], r"C:\x\2.txt");
        let asked = index.asked.lock();
        assert_eq!(asked.len(), 1);
        assert_eq!((asked[0].0.as_str(), asked[0].1), ("x", 3));
        assert_ne!(asked[0].2, caller, "asked from the thread that answered");
    }

    #[test]
    fn a_search_over_wm_copydata_is_not_run() {
        let index = FakeIndex {
            asked: Mutex::new(Vec::new()),
            index: Ok(vec![hit(r"C:\a.txt", false, Some(1))]),
        };
        let answer = answer(
            br#"{"v":1,"cmd":"search","query":"a"}"#,
            Target::Window(0x1234),
            &index,
        );
        let value: Value = serde_json::from_slice(&answer.reply).unwrap();
        assert_eq!(value["error"]["code"], "unavailable");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--api")
        );
        assert!(index.asked.lock().is_empty(), "the index was not asked");
    }

    #[test]
    fn a_search_without_an_index_is_unavailable() {
        for why in ["the computer index is off", "still being built"] {
            let index = FakeIndex {
                asked: Mutex::new(Vec::new()),
                index: Err(why),
            };
            let answer = answer(
                br#"{"v":1,"cmd":"search","query":"x"}"#,
                Target::LastUsed,
                &index,
            );
            assert!(is_error(&answer.reply));
            let value: Value = serde_json::from_slice(&answer.reply).unwrap();
            assert_eq!(value["error"]["code"], "unavailable");
            assert_eq!(value["error"]["message"], why);
        }
        // `arke.exe --api` with no Arke running: there is no index to ask.
        let answer = answer(
            br#"{"v":1,"cmd":"search","query":"x"}"#,
            Target::LastUsed,
            &NotRunning,
        );
        let value: Value = serde_json::from_slice(&answer.reply).unwrap();
        assert_eq!(value["error"]["code"], "unavailable");
        assert!(answer.action.is_none());
    }

    #[test]
    fn existing_and_missing_paths_probe() {
        let here = std::env::current_dir().unwrap();
        assert_eq!(probe(&here), Probe::Folder);
        assert_eq!(probe(&here.join("arke-api-no-such-thing")), Probe::Missing);
        assert_eq!(probe(Path::new("sftp://host/x")), Probe::Unknown);
    }
}
