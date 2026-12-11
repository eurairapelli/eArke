# Contributing

Bug reports, ideas and feedback are very welcome as
[issues](https://github.com/Koimsurai/Arke/issues). The notes below are for building Arke yourself
or working on a fork.

## Pull requests

I'm not accepting pull requests right now; they are closed automatically. Arke is a one-person
project, and I want to be able to stand behind every line in it: understand it, test it on my own
machine, and keep the same standard everywhere. Reviewing outside code properly takes me longer
than writing it, and it's hard to tell whether a contributor understands the code they're sending.
I plan to open them around 1.0.

What helps most is an issue: a bug with the steps to reproduce it (Settings › About › Report a
problem copies the version and the recent log for you), or an idea with what you are trying to do.
If you have found the cause in the code, say where in the issue; that is often most of the fix.

## Development

```bash
cargo arke                     # run
cargo nextest run --workspace  # tests (GPUI UI tests run headless)
cargo lint                     # clippy with -D warnings
cargo fmt --all
```

Tests run with [cargo-nextest](https://nexte.st) (`cargo install cargo-nextest --locked`).
CI runs on pushes to `main` and on pull requests: fmt, [typos](https://github.com/crate-ci/typos)
(spelling), [cargo-shear](https://github.com/Boshen/cargo-shear) (unused dependencies), clippy,
tests and `cargo deny`. Run the same checks locally with `typos` and `cargo shear`
(`cargo install typos-cli cargo-shear --locked`).

## Syncing with the original repository

`tools/sync-upstream.ps1` fetches the original repository and rebases the current branch onto its
newest `integ/<major>.<minor>` branch (or `-Branch <name>`). It refuses a dirty working tree,
keeps the previous tip as a `sync-backup/<timestamp>` branch, and stops on conflicts with the
commands to continue or abort instead of guessing:

```powershell
pwsh tools/sync-upstream.ps1 -DryRun   # show what would be rebased
pwsh tools/sync-upstream.ps1           # rebase, keep a backup
pwsh tools/sync-upstream.ps1 -Push     # also push the result to the fork with --force-with-lease
```

Use `-Mode merge` instead of rebasing when the branch's history must stay as it is. Run it weekly
with Windows Task Scheduler:

```powershell
schtasks /Create /SC WEEKLY /D MON /TN "Arke upstream sync" /TR "pwsh -File C:\path\to\Arke\tools\sync-upstream.ps1"
```

Lints are set once in the workspace `Cargo.toml` (`clippy::pedantic` on, with a short list of
documented exceptions) and the rest of clippy's configuration in `clippy.toml` (std's locks are
disallowed in favor of `parking_lot`). `todo!`, `dbg!`, `println!`, `mod.rs` files and unsafe
blocks without a `// SAFETY:` comment or with more than one unsafe operation fail the build. A lint exception in code is `#[expect(..., reason = "...")]`,
not `#[allow]`, so one the code no longer needs is reported. Comments explain why, not what.

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org):
`feat(search): add size filter`, `fix(dnd): keep selection after drop`. Keep the subject under
72 characters; use the body, if needed, for why. To check them locally, run
`git config core.hooksPath .githooks` once.

Ground rules for the code:

- Nothing slow on the UI thread: file system, shell and network calls run on background
  threads and report back.
- The registry is only written by the opt-in "Open folders in Arke" setting, only under
  `HKEY_CURRENT_USER\Software\Classes`, through `arke_core::folder_handler` (previous values
  backed up and restored exactly when the setting is turned off). The one exception is Arke's
  COM class for programs running as administrator, under `HKEY_LOCAL_MACHINE\Software\Classes`
  (`arke_core::folder_handler::machine`), written and removed only by a short elevated run of the
  exe the user approved (`--register-elevated`, `--unregister-elevated`). Tests use the in-memory
  registry, never the real one. The optional index service is installed only when the user asks,
  with administrator approval (the Service Control Manager then records it under
  `HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Services`).
- Third-party shell extensions are never loaded into the Arke process; the Windows context
  menu is read in a separate `--shell-host` process.
- UI text lives in `crates/app/locales/*.yml` (split by topic: settings, menus, operations,
  browse, workspace, first_run, network), `crates/core/locales/core.yml` and
  `crates/remote/locales/remote.yml`, every key in every language Arke ships.
- Anything Arke leaves on the system outside its own folders (a shortcut, a Credential Manager
  entry, the jump list, the search service) must also be undone by "Remove Arke from this PC"
  (`crates/app/src/uninstall.rs`). Try `arke --uninstall` only on a copy of the exe with
  `APPDATA` and `LOCALAPPDATA` pointing into `%TEMP%` and `ARKE_UNINSTALL_SANDBOX=1`, which leaves
  out the service, saved passwords and the jump list; `--dry-run` only lists the steps.
- "Report a problem" passes the log through `arke_core::scrub`, which hides the profile folder,
  account, computer and server names. Still never log passwords or file contents.
- Tests must not touch real user files; use `FakeFs` or a temp directory made with the `tempfile` crate (`tempfile::tempdir()`, deleted on drop, also when a test panics), not a name of your own under `%TEMP%`.
- Files under `%APPDATA%\Arke` and `%LOCALAPPDATA%\Arke` are located only through `crates/platform/src/paths.rs`.
- Calls into the operating system go in `crates/platform` (arke-platform), one module per system
  (`windows` so far). It never depends on arke-app or GPUI: what it needs of the app (settings,
  translated words, the version) is passed in, and the text users see for its errors is the app's
  (`crates/app/src/shell.rs`). Only the glue that needs the app stays in
  `crates/app/src/platform/`.
- `render` only draws: no system calls, no file writes, and no copy of the state built only to
  compare it with the last frame's (compare a revision or the fields in place).
- Buttons, switches, checkboxes, links, cards, menu rows, dropdown lists and dialogs come from
  `arke_ui::components`, not a local copy in the module that needs one; a look they don't have
  yet is added there as a variant ([docs/architecture.md](docs/architecture.md#components)).
- Colors, sizes, type, motion, focus and copy follow the design rules in
  [docs/design.md](docs/design.md).
- How the crates depend on each other, the shared helpers to use instead of a new copy, and what
  the source checks enforce: [docs/architecture.md](docs/architecture.md).
- GPUI's code in `third_party/` changes only with a patch in `third_party/patches/`
  (`cargo xtask gpui-patches export`, then `check`; see
  [third_party/README.md](third_party/README.md)).
- Code, comments, log messages and tests are in English.

## Releases

Arke ships as a single executable. There are three channels:

| Channel | Version | When |
| --- | --- | --- |
| Nightly | `0.2.0-nightly.20261110` | by hand (Actions › nightly › Run workflow) |
| RC | `0.2.0-rc.1` | before a stable release |
| Stable | `0.2.0` | after the RC |

The nightly workflow's daily schedule is off for now, so the releases page isn't flooded with
prereleases; it still has a dry-run option that builds both exes without publishing.

Record user-visible changes as changesets:

```bash
cargo xtask change minor "Tabs can be reordered by dragging" --zh-TW "分頁可以拖曳排序" --zh-CN "标签页可以拖动排序"
cargo xtask status
```

`patch` is a fix, `minor` a feature, `major` a breaking change. The files in `.changeset/` use
the same format as changesets and knope, with the two translations added (see
`.changeset/README.md`): Arke shows each version's notes in the user's language, from the three
changelogs built into the exe.

Stable release:

```bash
cargo xtask version            # consume changesets, bump Cargo.toml, update CHANGELOG.md
cargo xtask licenses           # refresh THIRD_PARTY_LICENSES.md (git add it if it is new)
git commit -am "chore(release): 0.2.0"
git tag v0.2.0
git push --follow-tags         # the release workflow tests, builds and publishes
```

The release workflow fails if the tag isn't the version xtask would publish (the `Cargo.toml`
version for stable, the next version plus `-rc.N` for an RC). Tests and the build run with a
read-only token; only the final job, which uploads what was built, can write to the repo.

`cargo xtask build <nightly|rc|stable>` packages locally into `dist/` (`arke-<version>.exe` for
x64 and `arke-<version>-arm64.exe`, each with a `.sha256` used by the updater, release notes and
`THIRD_PARTY_LICENSES.md`). It first regenerates `THIRD_PARTY_LICENSES.md`, the full license texts
of everything in the exe, with [cargo-about](https://github.com/EmbarkStudios/cargo-about)
(`cargo install cargo-about --locked --features cli`; `about.toml` mirrors the `deny.toml`
allowlist); the exe embeds it for Settings › About › Licenses. `cargo xtask licenses` does only
that step; commit the file when dependencies change.
ARM64 needs the MSVC ARM64 build tools; `--arch x64` builds only x64. `cargo xtask publish <channel>` uploads to the repo in
`release.toml` and needs `GITHUB_TOKEN`; with `--prebuilt` it uploads what is already in `dist/`
instead of building. Each published file has a `.sha256` and a minisign `.minisig` (signed with
`MINISIGN_SECRET_KEY`; the public key is in `crates/app/src/update_sig.rs`), and a stable release's
copies under names without the version (`arke.exe`, `arke-arm64.exe`, `arke-setup.exe`,
`arke-arm64-setup.exe`, the README's download links) have their own `.sha256` and `.minisig`, so a
download through those links can be verified too (`minisign -Vm arke.exe -P <public key>`).
