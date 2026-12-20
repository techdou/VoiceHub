# Embedded SayIt

Source: https://github.com/crosswk/SayIt
Revision: 4fdeae9 (upstream 0.2.5, full re-import; supersedes the 6e7c5e5 0.2.2 base)
Selected fixes through 905125d (base remains 0.2.5):
- da54a0a: provider switching and saved keys, with stricter endpoint checks.
- 3f8befc: integrated Qwen audio prompt and cleanup routing.
- 377dd56 and f260b08: realtime audio resampling, compatible API parameter
  handling and preservation of custom transcription model IDs.

Copyright: Liu Qianglong and SayIt contributors, 2026.
License: GNU Affero General Public License version 3; see LICENSE.

VoiceHub includes and modifies this runtime. It uses the existing VoiceHub hardware layer
(formerly SoundBridge) and adds direct remote PCM capture, integrated navigation and
custom ASR configuration. Standalone SayIt update installation is disabled.
The embedded runtime uses its own data directory and does not modify the
standalone SayIt installation. Upstream server connection remains configurable;
the server application is not bundled in the desktop executable.

The combined application is subject to AGPL-3.0. Original SoundBridge modules
retain their GPL-3.0 notices. Dependencies retain their respective licenses.

## Entry point

Upstream's `main.rs` is not vendored. `native/src/lib.rs` is the runtime's entry
point and carries what the embedding needs from it: storage recovery, the main
window's WebView2 handlers (microphone permission, renderer-crash reload, certificate
policy for a self-signed server) and a watchdog that recreates the main window once
when its webview failed to be created. The host creates and owns the windows and the
tray; `lib.rs` exposes the unified show/hide entries for it. Not carried over:
SayIt's own tray, macOS Dock handling, the Electron data migration, exit-time update
installation and the legacy-weight reclaim.

The host makes three changes to support main-window recovery.

- The host creates the main window inside its own setup (`"create": false` in
  `tauri.conf.json`). Left to Tauri, the window is built before setup runs, and a
  failed first creation exits the app before the tray and the watchdog exist.
- A failed initial attach of the WebView2 handlers is logged, never propagated; the
  watchdog treats that window as unavailable.
- The tray host prevents the implicit Tauri exit when the last window is destroyed.
  The watchdog can recreate the main window when the overlay is unavailable. The
  tray's explicit quit still exits the process.

When the main page dies (renderer process exited) or is about to be recreated,
`release_main_page_state()` hands back what the page was holding on the user's
behalf — the system-output mute, the Escape and card-hotkey takeovers, shortcut-capture
mode, the standalone overlay window and the native streaming ASR sessions — because
the page's own JS, which normally releases them, no longer runs. Its first action is
bumping the page epoch. Each streaming `*_open` captures the epoch before its first
await and checks it under the provider's lock before publishing the connection.
Recovery cleanup takes the same lock and only closes sessions owned by the expired
epoch or earlier. On the watchdog path the release runs inside the same main-thread
task that destroys the old window.

The attach result of the WebView2 handlers is recorded (`MAIN_WEBVIEW_HANDLERS`:
pending / attached / failed, written by the `with_webview` callback itself). The
watchdog reads it: a window that exists and answers queries is not healthy unless the
crash-reload handler attached; a pending attach is waited for before it counts as
broken; a main thread that does not answer is never read as healthy.

## Where behaviour deliberately differs from upstream

- **Opening a damaged database** (`storage/mod.rs`). Upstream's `open_or_recover`
  treats every open failure as damage and renames the file — including a database that
  is merely locked by another program or sits on a full disk — and it renames the
  write-ahead log only after the database has been renamed away. Here a failure
  counts as damage only when SQLite says so (`NotADatabase` / `DatabaseCorrupt`);
  anything else leaves every file in place and runs on an in-memory database for the
  session. A confirmed-damaged database is moved aside together with its WAL; whether
  the WAL exists is decided by trying to rename it (only a real NotFound counts as
  absent). The main file goes into `sayit.db.recovering` first. The directory is
  renamed to `sayit.db.corrupt-*` once the group is ready. On restart that recovery
  directory identifies an interrupted move. A WAL with an unknown owner is kept
  separately, including when a historical backup has no WAL. SQLite can replay a
  stale WAL into a newly created file, so recovery sets the WAL aside before opening
  a new database. Each migration and its
  version row commit in one transaction; a database left half-migrated by the old
  code is repaired instead of being reported as "duplicate column" on every start.
  The recovery notice has one arm per cause and only promises that no file was moved
  or renamed — initialisation may already have written to the file.
- **Running on an in-memory database** (`lib.rs`, `commands/backup.rs`, `commands/webdav.rs`).
  Startup skips retention cleanup until it can read the persisted settings.
  Config imports, backup restores and WebDAV backup/restore are refused before
  touching any file or the network: they would report success and be gone after the
  restart, and a backup taken from an in-memory session could push real backups out
  of the retention window.
- **The audio source belongs to the run** (`RecorderOrchestrator.ts`,
  `RemoteTransport.ts`, host `bridge.rs`). The remote session is released through a
  host command that ends only that generation's voice state (no HID reset, no
  injected release edge), a later plain stop cannot erase a pending error, an error
  packet only takes over the overlay when it actually wins the cancellation, a late
  ACK cannot re-claim a released session id, and a result the user abandoned no
  longer comes back as any card.

These are worth offering upstream once they have seen some real use here.

The runtime keeps the CPU-default / opt-in Vulkan contract of the 0.2.2 sync
(`voicehub-app/vulkan`); upstream itself turns Vulkan on for Windows. Upstream's
`[patch.crates-io]` tray-icon override is left out: the workspace already locks a
tauri version past the one that contains the fix.

## Local modification ledger

All local modifications are registered in `scripts/vendor-sayit.mjs`:

- Mechanical patches (namespace migration, command-table extraction, update-chain
  removal) replay automatically on import. The importer refuses to run unless
  `refs/SayIt` is clean and at the pinned revision, and `--dest <dir>` imports into a
  staging directory so the adapted tree is never overwritten in place.
- Manual patches are hand-applied after an import and only verified. Each entry
  names the files it owns and carries a `verify()` probe:
  `node scripts/vendor-sayit.mjs --verify`.

Four probes check contracts that cross the vendor boundary rather than single files:
every command the frontends invoke is registered on the side the host router selects,
no vendor command is shadowed by a host one, and the host's dispatch closure rejects
standalone update commands before routing; every listened event has an emitter; every
translated key resolves in both locale tables; every state a command or the entry
point fetches is managed somewhere in the crate. `--verify` is a local audit (it reads
the pinned upstream `main.rs` out of `refs/SayIt`); CI does not run it.

Behaviour that is easy to get subtly wrong is pinned by tests that drive the real
code, not by probes on its text: `remoteSession.test.ts` (remote session ownership
through the real orchestrator and transport) and `explainCard.test.ts` (explain card
token and abandonment) on the frontend, and the recovery tests in `storage/mod.rs` and
`commands/backup.rs` on the native side.

When you modify this tree by hand, add a patch entry with a probe, and make sure the
probe fails on the defect it describes — a probe that cannot fail proves nothing.
