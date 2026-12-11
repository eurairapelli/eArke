//! Custom commands: programs the user adds to the context menu, configured in
//! `%APPDATA%\Arke\commands.json`. They run as external programs without a shell, with the
//! selected item's path and folder in placeholders (`docs/integration.md`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{App, AppContext, Entity, Global};
use serde::Deserialize;

/// Most commands one file can add; it is a menu, not a launcher.
const MAX_COMMANDS: usize = 64;
/// How long startup waits for the file, so the first menu already has it.
const STARTUP_WAIT: Duration = Duration::from_millis(30);

/// What a command applies to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CommandScope {
    #[default]
    Files,
    Folders,
    Both,
}

/// One command from the file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct CustomCommand {
    pub(crate) name: String,
    pub(crate) program: String,
    #[serde(default)]
    pub(crate) arguments: Vec<String>,
    /// File extensions, with or without the dot; empty means every file.
    #[serde(default)]
    pub(crate) extensions: Vec<String>,
    #[serde(default)]
    pub(crate) scope: CommandScope,
}

#[derive(Deserialize)]
struct CommandFile {
    #[serde(default)]
    commands: Vec<CustomCommand>,
}

impl CustomCommand {
    /// Whether the command applies to this item.
    pub(crate) fn matches(&self, path: &Path, is_dir: bool) -> bool {
        match (self.scope, is_dir) {
            (CommandScope::Files, true) | (CommandScope::Folders, false) => return false,
            (CommandScope::Files | CommandScope::Folders | CommandScope::Both, _) => {}
        }
        if is_dir || self.extensions.is_empty() {
            return true;
        }
        let Some(extension) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        self.extensions
            .iter()
            .any(|known| known.eq_ignore_ascii_case(extension))
    }

    /// The arguments with the placeholders filled in for `path`.
    pub(crate) fn arguments_for(&self, path: &Path, is_dir: bool) -> Vec<String> {
        let dir = if is_dir {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let stem = path
            .file_stem()
            .map_or_else(|| name.clone(), |n| n.to_string_lossy().into_owned());
        let (path_text, dir_text) = (path.to_string_lossy(), dir.to_string_lossy());
        self.arguments
            .iter()
            .map(|arg| {
                arg.replace("{path}", &path_text)
                    .replace("{dir}", &dir_text)
                    .replace("{name}", &name)
                    .replace("{stem}", &stem)
            })
            .collect()
    }

    /// Where the program starts: the item's folder, or the folder itself.
    pub(crate) fn working_dir(path: &Path, is_dir: bool) -> PathBuf {
        if is_dir {
            path.to_path_buf()
        } else {
            path.parent()
                .map_or_else(|| path.to_path_buf(), Path::to_path_buf)
        }
    }
}

/// The app-wide list; read once at startup (or an empty list in tests).
pub(crate) struct CommandStore {
    commands: Vec<CustomCommand>,
}

pub(crate) struct GlobalCommands(Entity<CommandStore>);

impl Global for GlobalCommands {}

impl CommandStore {
    /// Reads `path` in the background. `path` is `None` to keep the list in memory only (tests,
    /// benchmarks).
    pub(crate) fn init(path: Option<PathBuf>, cx: &mut App) -> Entity<Self> {
        let store = cx.new(|_| Self {
            commands: Vec::new(),
        });
        cx.set_global(GlobalCommands(store.clone()));
        let Some(path) = path else {
            return store;
        };
        let (tx, rx) = flume::bounded::<Vec<CustomCommand>>(1);
        let spawned = std::thread::Builder::new()
            .name("commands-load".into())
            .spawn(move || {
                let commands = load(&path);
                let _ = tx.send(commands);
            });
        if spawned.is_err() {
            return store;
        }
        if let Ok(commands) = rx.recv_timeout(STARTUP_WAIT) {
            store.update(cx, |store, cx| {
                store.commands = commands;
                cx.notify();
            });
            return store;
        }
        let weak = store.downgrade();
        cx.spawn(async move |cx| {
            let commands = rx.recv_async().await.unwrap_or_default();
            let _ = weak.update(cx, |store, cx| {
                store.commands = commands;
                cx.notify();
            });
        })
        .detach();
        store
    }

    /// The app-wide list; an empty one is made if nothing set it up (tests).
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        match cx.try_global::<GlobalCommands>() {
            Some(g) => g.0.clone(),
            None => Self::init(None, cx),
        }
    }

    pub(crate) fn commands(&self) -> &[CustomCommand] {
        &self.commands
    }
}

/// `%APPDATA%\Arke\commands.json`, next to the settings.
pub(crate) fn default_path() -> Option<PathBuf> {
    crate::paths::roaming_file("commands.json")
}

/// Reads and cleans the file; a missing or broken file is simply no commands, logged.
fn load(path: &Path) -> Vec<CustomCommand> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            log::warn!("could not read {}: {err}", path.display());
            return Vec::new();
        }
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let file: CommandFile = match serde_json::from_slice(bytes) {
        Ok(file) => file,
        Err(err) => {
            log::warn!("{} is not a commands file: {err}", path.display());
            return Vec::new();
        }
    };
    file.commands
        .into_iter()
        .filter_map(clean)
        .take(MAX_COMMANDS)
        .collect()
}

/// Trims and validates one command; extensions are stored lowercase, without the dot.
fn clean(mut command: CustomCommand) -> Option<CustomCommand> {
    command.name = command.name.trim().to_owned();
    command.program = command.program.trim().to_owned();
    if command.name.is_empty() || command.program.is_empty() {
        return None;
    }
    let mut extensions: Vec<String> = Vec::new();
    for extension in command.extensions {
        let extension = extension
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if !extension.is_empty() && !extensions.contains(&extension) {
            extensions.push(extension);
        }
    }
    command.extensions = extensions;
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(scope: CommandScope, extensions: &[&str]) -> CustomCommand {
        CustomCommand {
            name: "Run".into(),
            program: "tool.exe".into(),
            arguments: vec!["{path}".into(), "--dir={dir}".into()],
            extensions: extensions.iter().map(|e| (*e).to_owned()).collect(),
            scope,
        }
    }

    #[test]
    fn reads_and_cleans_the_file() {
        let commands = serde_json::from_slice::<CommandFile>(
            br#"{"commands": [
                {"name": "  Edit  ", "program": "notepad.exe", "arguments": ["{path}"],
                 "extensions": [".TXT", "txt", ""], "scope": "files"},
                {"name": "", "program": "nothing.exe"},
                {"name": "Folder", "program": "explorer.exe", "scope": "folders"},
                {"name": "Bad", "program": ""}
            ]}"#,
        )
        .unwrap()
        .commands
        .into_iter()
        .filter_map(clean)
        .collect::<Vec<_>>();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].name, "Edit");
        assert_eq!(commands[0].extensions, ["txt"]);
        assert_eq!(commands[1].scope, CommandScope::Folders);
    }

    #[test]
    fn matching_uses_scope_and_extensions() {
        let text = command(CommandScope::Files, &["txt"]);
        assert!(text.matches(Path::new(r"C:\a\b.TXT"), false));
        assert!(!text.matches(Path::new(r"C:\a\b.png"), false));
        assert!(!text.matches(Path::new(r"C:\a"), true));
        let folder = command(CommandScope::Folders, &[]);
        assert!(folder.matches(Path::new(r"C:\a"), true));
        assert!(!folder.matches(Path::new(r"C:\a\b.txt"), false));
        let both = command(CommandScope::Both, &[]);
        assert!(both.matches(Path::new(r"C:\a"), true));
        assert!(both.matches(Path::new(r"C:\a\b.bin"), false));
    }

    #[test]
    fn placeholders_are_filled_in() {
        let tool = command(CommandScope::Files, &[]);
        assert_eq!(
            tool.arguments_for(Path::new(r"C:\Docs\report.txt"), false),
            [r"C:\Docs\report.txt", r"--dir=C:\Docs"]
        );
        let folder = command(CommandScope::Folders, &[]);
        assert_eq!(
            folder.arguments_for(Path::new(r"C:\Docs\Invoices"), true),
            [r"C:\Docs\Invoices", r"--dir=C:\Docs\Invoices"]
        );
        assert_eq!(
            CustomCommand::working_dir(Path::new(r"C:\Docs\report.txt"), false),
            PathBuf::from(r"C:\Docs")
        );
    }
}
