# Features

What Arke does, in more detail than the [README](../README.md). What changed when is in the
[changelog](../CHANGELOG.md), every shortcut in the [keyboard guide](keyboard.md).

*Experimental* features are covered by automated tests and local test servers but not yet widely
used. Feedback in [issues](https://github.com/Koimsurai/Arke/issues) is welcome.

## Browse

- Details, icons (any size up to 256 px, Ctrl+mouse wheel), columns and Photos views. In Details,
  folders can expand in place, and you can sort by several columns, reorder columns and show link
  targets or picture dimensions. Items can be grouped, and a click on a group's header collapses it.
- The Photos view (Ctrl+Shift+9) lays pictures out in close columns at their own shapes, none
  cropped, with the month on top and the years along the scrollbar.
- Each folder remembers its view and sort.
- Tabs you can pin, name or save as workspaces, in the sidebar, on top or in the title bar.
  Middle-click or Ctrl+click a folder in the sidebar, on Home or in the address bar to open it in a
  new tab (Ctrl+double-click in the file list); Ctrl+middle-click opens it and switches to it.
- Split a tab into two panes with one shared preview, synchronized browsing and folder compare. Each
  pane has its own row with Up, its path and its view buttons, so each side keeps its own filter.
- Drag a tab out to give it a window of its own, or drop files on a tab to copy or move them into
  its folder.
- Favorites at the top of the sidebar and on Home, as tiles and a list: add a folder or a tab from
  its menu, or drag it there. Drag them to reorder or out to remove them, and rename them without
  renaming the folder. Folders pinned to Quick Access in File Explorer show up too.
- A Home page with your favorites, recent files, drives and network locations, each with its own
  right-click menu (drives get eject, Format, Disk Cleanup and Properties).
- Spring-loaded folders, and a shelf for collecting files from different folders.
- One window by default: folders from other apps, Win+E and starting Arke again add a tab to the
  window you used last. Turn off "Single window" in Settings for a window each.
- With "New windows open to: Last tabs", the windows open when you quit Arke (or Windows shuts
  down) come back with their tabs. A window you close while others stay open isn't kept.
- The › before the drive in the path bar jumps to Home, Documents, any drive or a network share you
  opened; the ⌄ at its end lists the folders you visited last.
- Swipe with two fingers on a touchpad to go back and forward, pinch to size the icons.

## Arrange the window

- The layout editor, the pen beside Refresh: drag the pane bar's buttons and the sidebar's sections
  where you want them and hide what you don't use. It works from the keyboard too, and Reset all puts
  everything back.
- The sidebar can be made wider by dragging its edge and collapses to a column of icons (Ctrl+B),
  which can open over the content when you rest the pointer on it (off by default). Its sections
  collapse with a click on their heading, and the folder tree follows the folder you're in.
- Light, dark and dark gray themes, accent colors, and a background tint or image.
- Interface scale from 80% to 150%, on top of Windows' own scale.
- A command palette (Ctrl+Shift+P) for every command, and shortcuts you can change.

## Preview

- A resizable preview pane and Quick Look (Space) for images (SVG too), camera raw files, PDF, Word,
  Excel and PowerPoint, text and code with syntax highlighting, Markdown, archives, `.gz` files and
  folders. Quick Look also plays videos and audio files.
- Camera raw files (CR2, CR3, NEF, ARW, DNG, RAF, ORF, RW2 and more) show the preview they carry,
  with the camera and exposure, without any raw codec installed.
- Text in a preview can be selected and copied.
- Videos show a frame, PDFs their first page and EPUB books their cover as their thumbnail.
- Quick Look zooms text, documents and PDF pages (Ctrl+wheel), and Space can go to another preview
  program, such as QuickLook, instead.

## Search

- As you type, in this folder, its subfolders or the whole computer, with fuzzy matching and filters
  for type, size and date ([search syntax](search.md)).
- Search inside files, including PDF and Office documents, in a folder and its subfolders.
- Files and folders you open often come first in whole-computer results.

## Files

- Copy and move through the Windows shell engine with progress, undo and redo. Jobs on the same drive
  queue up and can be paused, with optional verify after copy or hand-off to another copy program
  such as TeraCopy (experimental). Many small files between local SSDs are copied several at a time,
  much faster than one by one.
- Big folders go to the Recycle Bin at once on local drives, since Windows doesn't check every file
  first. Restore works as usual, and anything Arke can't vouch for (network drives, OneDrive, files
  in use, policies) is left to Windows. It can be turned off in Settings. Loose files take a few
  milliseconds each, still two to six times faster than Windows.
- Batch rename, "Move to new folder", and a move/copy/shortcut menu when you drag with the right mouse
  button or drop with Alt held.
- Pasting a picture or text makes a new file of it.
- A Properties window of its own (Alt+Enter): sizes, where a folder's space goes, attributes, the app
  a file opens with, SHA-256 and unblocking downloaded files. Windows' own is one click away. A whole
  drive is counted in seconds, from the search index or, with the search service, from the drive's
  file table the way WizTree does.
- Checksums from the context menu: copy SHA-256, SHA-1 or MD5 for the selection (just the hash for
  one file, `hash  name` lines for several), and check a list from a `.sha256`, `.sha1` or `.md5`
  file or the clipboard; mismatches are listed one by one.
- Find duplicate files in the folder shown (subfolders too): same name and size first, then
  SHA-256. The dialog groups them, lets you keep one per group, and deletes the rest to the
  Recycle Bin. Hardlinks are left out, since deleting one frees no space.
- Batch rename from the context menu: find and replace (plain or regular expression), a new-name
  format with `{name}`, `{ext}`, `{n}` and `{date}`, numbering, a live preview, and named presets.
  `{date}` is a photo's EXIF or an audio file's ID3 date when there is one, else the modified
  date.

## Places

- Network shares that fail fast when a server is offline and show the last known contents;
  `\\server` lists its shares. SFTP and WebDAV locations (experimental; plain http only after you
  allow it for that location). Mapped drives and network places can get names of their own, kept in
  Arke only.
- OneDrive and other cloud folders with sync status. Previews never download online-only files.
- Phones and other devices connected by USB show under This PC: browse them, open files and copy them
  to the PC (read-only for now, so nothing on the device changes).
- Archives: preview and extract zip and 7z (password-protected ones too), tar (.gz, .xz, .bz2, .zst)
  and RAR, compress to zip. RAR and the xz / bzip2 / zstd tars need Windows 11 (they use the
  libarchive built into it; 23H2 and later reads them all).

## Windows

- A context menu of its own, with the full Windows menu under "More options" or, if you like, in the
  main menu. Windows commands you pin (Git Bash, Windows Terminal, VS Code, 7-Zip, NanaZip...) show as
  soon as the menu opens, and Shift+right-click adds the extended ones, as in File Explorer.
- Optionally (experimental) open folders in Arke instead of File Explorer (folders opened from other
  apps included), also "Show in folder" from browsers and "Open file location" from other apps. File
  Explorer you start yourself (Win+E, the taskbar, Start) stays File Explorer unless you also turn on
  "Win+E and the File Explorer icon open Arke too". See
  [what it changes](system-changes.md#open-folders-in-arke).
- Launchers and scripts (Listary, ALTRun, AutoHotkey, PowerShell) can read Arke's windows, tabs and
  selection, search the whole computer and open folders through one JSON interface
  ([integration](integration.md)). Programs of your own can also be added to the context menu from
  `%APPDATA%\Arke\commands.json`, running without a shell.
- Updates download quietly in the background and install the next time Arke restarts, never while
  files are being copied and never over a metered connection.
- Quiet when idle: nothing on screen changing means nothing redrawn, minimized included. Folder sizes,
  indexing and the search service run at low priority in Windows' efficiency mode, and with only the
  tray icon left Arke frees its caches.
- Taskbar jump list, safe USB eject, system tray, settings backup. x64 and ARM64 builds, both tested
  on real hardware.

## Accessibility

Arke works with Windows screen readers through UI Automation, the interface Narrator and NVDA use;
JAWS should work too. It has been checked with NVDA and with UI Automation tools. Feedback from people
who use a screen reader every day is very welcome, other screen readers included.

What works, from the keyboard and with a screen reader: the file list, the sidebar, tabs, the path
bar, the toolbar, search, Settings, menus and the Properties window. F6 and Shift+F6 move between the
areas. Some dialogs haven't been checked yet. If something can't be reached or isn't announced, please
[open an issue](https://github.com/Koimsurai/Arke/issues) and mention your screen reader and its
version.
