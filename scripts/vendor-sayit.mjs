// Reproducible runtime-only import from the pinned local upstream checkout.
//
// Modes:
//   node scripts/vendor-sayit.mjs                        # import + apply mechanical patches (one-shot)
//   node scripts/vendor-sayit.mjs --verify               # audit the current vendor tree against PATCHES
//   node scripts/vendor-sayit.mjs --dest vendor/sayit-x  # import into a staging directory first
//
// The import validates that refs/SayIt is clean and checked out at
// EXPECTED_REVISION, so a stale or dirty upstream checkout cannot leak in.
//
// The vendor tree carries local modifications beyond the mechanical patches below
// (they were applied by hand and cannot be replayed mechanically). Each one is
// registered in MANUAL_PATCHES with a verify() probe so `--verify` can tell you
// whether the tree still matches the recorded customization state.
//
// `--verify` is a local audit: it is not run by CI, and the command-table probe
// reads the pinned upstream main.rs out of the local refs/SayIt repository.
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';

const root = path.resolve(import.meta.dirname, '..');
const source = path.join(root, 'refs/SayIt');
// Pinned upstream revision this import is validated against (v0.2.5).
const EXPECTED_REVISION = '4fdeae971e6daea7c693607e04460988680579e4';
const destArgIndex = process.argv.indexOf('--dest');
const dest = destArgIndex >= 0
  ? path.resolve(root, process.argv[destArgIndex + 1] ?? '')
  : path.join(root, 'vendor/sayit');
const vendorFile = (...parts) => path.join(dest, ...parts);
const hostFile = (...parts) => path.join(root, ...parts);
const exists = (...parts) => fs.existsSync(vendorFile(...parts));
// Working-tree line endings depend on which tool last wrote a file (core.autocrlf=true):
// probes must read content, never bytes, so fold CRLF everywhere.
const foldEol = (text) => text.replace(/\r\n/g, '\n');
const readVendor = (...parts) => foldEol(fs.readFileSync(vendorFile(...parts), 'utf8'));
const readHost = (...parts) => foldEol(fs.readFileSync(hostFile(...parts), 'utf8'));

const IMPORT_MAP = [
  ['LICENSE', 'LICENSE'],
  ['client/src', 'frontend/src'],
  ['client/src-tauri/src', 'native/src'],
  ['client/src-tauri/resources', 'native/resources'],
  ['client/src-tauri/icons', 'native/icons'],
  ['client/src-tauri/Cargo.toml', 'native/Cargo.toml'],
  ['client/src-tauri/build.rs', 'native/build.rs'],
  ['client/src-tauri/tauri.conf.json', 'native/tauri.conf.json'],
  ['client/tsconfig.json', 'frontend/tsconfig.json'],
  ['client/tailwind.config.cjs', 'frontend/tailwind.config.cjs'],
  ['client/overlay.html', 'frontend/overlay.html'],
  // client/tray-menu.html was removed upstream in 0.2.4 (native tray menu).
];

// ---------------------------------------------------------------------------
// Read-only helpers shared by the probes.
// ---------------------------------------------------------------------------
const toPosix = (absolute) => path.relative(root, absolute).split(path.sep).join('/');

/** Text files below `dir` (absolute path), skipping tests, node_modules and generated output. */
function* textFiles(dir, extensions) {
  if (!fs.existsSync(dir)) return;
  const pending = [dir];
  while (pending.length) {
    const current = pending.pop();
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) {
        if (['node_modules', '__tests__', 'gen', 'target'].includes(entry.name)) continue;
        pending.push(full);
      } else if (extensions.some((ext) => entry.name.endsWith(ext))
        && !/\.test\.|\.d\.ts$/.test(entry.name)) {
        yield [toPosix(full), foldEol(fs.readFileSync(full, 'utf8'))];
      }
    }
  }
}

/** First needle the text does NOT contain, as a problem string; null when all are present. */
function missingAny(text, label, needles) {
  const needle = needles.find((candidate) => !text.includes(candidate));
  return needle === undefined ? null : `${label} lost ${JSON.stringify(needle)}`;
}

/** First needle the text still contains as code, as a problem string; null when none are. */
function foundAny(text, label, needles) {
  // Upstream comments legitimately explain calls we deliberately do not make.
  const code = text.replace(/^\s*\/\/.*$/gm, '');
  const needle = needles.find((candidate) => code.includes(candidate));
  return needle === undefined ? null : `${label} still contains ${JSON.stringify(needle)}`;
}

/** Assert `earlier` occurs before `later` in the text. */
function orderedBefore(text, label, earlier, later) {
  const first = text.indexOf(earlier);
  const second = text.indexOf(later);
  if (first < 0 || second < 0 || first > second) {
    return `${label}: ${JSON.stringify(earlier)} must come before ${JSON.stringify(later)}`;
  }
  return null;
}

/**
 * Lines of a Rust generate_handler![...] body: command paths with inline comments stripped,
 * plus upstream's section comments above them (kept in the generated table for navigation).
 */
function parseHandlerTable(body) {
  return body
    .split('\n')
    .map((line) => {
      const section = line.match(/^\s*(\/\/.*)$/);
      return section ? section[1].trim() : line.split('//')[0].trim().replace(/,$/, '');
    })
    .filter(Boolean);
}

const commandsOnly = (table) => table.filter((line) => !line.startsWith('//'));

function sliceGenerateHandler(text) {
  const start = text.indexOf('tauri::generate_handler![');
  if (start < 0) throw new Error('generate_handler! not found');
  const from = start + 'tauri::generate_handler!['.length;
  const end = text.indexOf(']', from);
  if (end < 0) throw new Error('generate_handler! table is not closed');
  return text.slice(from, end);
}

// ---------------------------------------------------------------------------
// Mechanical patches: applied automatically right after import, replayable.
// Each entry has apply() (writes) and verify() (read-only probe).
// ---------------------------------------------------------------------------
/** The command table VoiceHub ships: upstream's table minus the update chain, plus owned commands. */
function composeTable(upstreamCommands) {
  const kept = upstreamCommands.filter((line) => !line.includes('commands::update_notification::'));
  // VoiceHub 自有命令必须在生成的表之外补注册（上游 main.rs 永远不会列它们）。
  const owned = [
    '// Custom GGUF model (VoiceHub-owned: register/read custom model paths).',
    'models::custom::custom_model_path',
    'models::custom::register_custom_model',
  ];
  const anchor = kept.indexOf('models::registry::list_available_models');
  return anchor < 0 ? [...kept, '', ...owned] : [...kept.slice(0, anchor), ...owned, ...kept.slice(anchor)];
}

function pinnedUpstreamMain() {
  // Read the pinned revision straight from the object store: the checkout's HEAD may move on
  // while this ledger still describes EXPECTED_REVISION.
  return execFileSync('git', ['-C', source, 'show', `${EXPECTED_REVISION}:client/src-tauri/src/main.rs`], { encoding: 'utf8' });
}

const MECHANICAL_PATCHES = [
  {
    id: 'namespace-migration',
    describe: 'All .rs files: "com.sayit.app" → "app.soundbridge.windows/sayit" (isolated data dir).',
    apply() {
      for (const entry of fs.readdirSync(vendorFile('native/src'), { recursive: true })) {
        if (!entry.endsWith('.rs')) continue;
        const file = path.join(vendorFile('native/src'), entry);
        fs.writeFileSync(file, fs.readFileSync(file, 'utf8')
          .replaceAll('"com.sayit.app"', '"app.soundbridge.windows/sayit"'));
      }
    },
    verify() {
      for (const entry of fs.readdirSync(vendorFile('native/src'), { recursive: true })) {
        if (!entry.endsWith('.rs')) continue;
        if (readVendor('native/src', entry).includes('"com.sayit.app"')) {
          return `native/src/${entry} still references the standalone namespace`;
        }
      }
      return null;
    },
  },
  {
    id: 'handler-extraction',
    describe: 'Extract the full command table from upstream main.rs into handler.rs; delete main.rs (de-entrypoint).',
    apply() {
      // refs/SayIt is checked out with core.autocrlf=true, so slice on normalised text.
      const commands = parseHandlerTable(sliceGenerateHandler(pinnedUpstreamMain().replace(/\r\n/g, '\n')));
      const table = composeTable(commands)
        .map((line) => (line.startsWith('//') ? `            ${line}` : `            ${line},`))
        .join('\n');
      fs.writeFileSync(vendorFile('native/src/handler.rs'),
        `use crate::{commands, models, providers};\npub fn handler() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {\n tauri::generate_handler![\n${table}\n        ]\n}\n`);
      fs.rmSync(vendorFile('native/src/main.rs'), { force: true });
    },
    verify() {
      if (exists('native/src/main.rs')) return 'native/src/main.rs should have been removed';
      if (!exists('native/src/handler.rs')) return 'native/src/handler.rs is missing';
      const handler = readVendor('native/src/handler.rs');
      if (!handler.startsWith('use crate::{commands, models, providers};')) {
        return 'handler.rs does not look like the generated command table';
      }
      // Reconcile against upstream, not just against a prefix: a dropped or duplicated command
      // is invisible to the old shape check and only shows up as a runtime "command not found".
      const actual = commandsOnly(parseHandlerTable(sliceGenerateHandler(handler)));
      const expected = commandsOnly(composeTable(parseHandlerTable(sliceGenerateHandler(pinnedUpstreamMain().replace(/\r\n/g, '\n')))));
      const missing = expected.filter((command) => !actual.includes(command));
      const extra = actual.filter((command) => !expected.includes(command));
      const duplicated = actual.filter((command, index) => actual.indexOf(command) !== index);
      if (missing.length) return `handler.rs is missing commands: ${missing.join(', ')}`;
      if (extra.length) return `handler.rs registers commands outside the ledger: ${extra.join(', ')}`;
      if (duplicated.length) return `handler.rs registers commands twice: ${duplicated.join(', ')}`;
      if (actual.length !== expected.length) return `handler.rs has ${actual.length} commands, expected ${expected.length}`;
      return null;
    },
  },
  {
    id: 'update-chain-removed',
    describe: 'Updates are managed by VoiceHub: delete the update-notification module and the features/update UI; strip the command registrations (native system.rs update commands stay registered and are rejected at the host dispatch boundary, matching the 0.2.0 sync).',
    apply() {
      fs.rmSync(vendorFile('native/src/commands/update_notification.rs'), { force: true });
      fs.rmSync(vendorFile('frontend/src/features/update'), { recursive: true, force: true });
      fs.rmSync(vendorFile('frontend/src/update-notification'), { recursive: true, force: true });
      const stripLines = (file, markers) => {
        const target = vendorFile(file);
        if (!fs.existsSync(target)) return;
        const kept = fs.readFileSync(target, 'utf8')
          .split('\n')
          .filter((line) => !markers.some((marker) => line.includes(marker)));
        fs.writeFileSync(target, kept.join('\n'));
      };
      stripLines('native/src/commands/mod.rs', ['pub mod update_notification;']);
      stripLines('native/src/handler.rs', ['commands::update_notification::']);
    },
    verify() {
      if (exists('frontend/src/features/update')) return 'features/update directory should not exist';
      if (exists('frontend/src/update-notification')) return 'update-notification window entry should not exist';
      if (exists('native/src/commands/update_notification.rs')) return 'update_notification command module should be removed';
      if (readVendor('native/src/handler.rs').includes('update_notification')) {
        return 'handler.rs still registers update_notification commands';
      }
      if (readVendor('native/src/commands/mod.rs').includes('pub mod update_notification')) {
        return 'commands/mod.rs still declares the update_notification module';
      }
      // Any surviving import of the deleted UI breaks the type-check; find them all, not three
      // known ones. Upstream comments may still mention the old path, so match imports only.
      for (const [file, text] of textFiles(vendorFile('frontend/src'), ['.ts', '.tsx'])) {
        if (/from\s+['"][^'"]*features\/update|import\(\s*['"][^'"]*features\/update|update-notification/.test(text)) {
          return `${file} still references the removed update UI`;
        }
      }
      for (const [file, text] of textFiles(vendorFile('frontend/src'), ['.ts', '.tsx', '.json'])) {
        if (/update\.aboutTooltip|update\.readyTitle|update\.installNow/.test(text)) {
          return `${file} still uses update-chain copy`;
        }
      }
      return null;
    },
  },
];

// ---------------------------------------------------------------------------
// Manual patches: applied by hand after import; only verifiable, not replayable.
// When you modify the vendor tree by hand, add an entry here with a probe.
// ---------------------------------------------------------------------------
const MANUAL_PATCHES = [
  {
    id: 'embedded-entry',
    files: ['native/src/lib.rs', 'native/Cargo.toml', 'native/build.rs', 'native/src/defaults.rs', 'native/src/keyboard/mod.rs'],
    describe: 'Runtime entry for the embedded 0.2.5 engine. lib.rs replaces upstream main.rs: declares the modules main.rs used to declare (defaults, net_policy, path_guard, ipc_body, platform), opens storage through Storage::open_or_recover and tells the user when a damaged database was moved aside, attaches the three WebView2 handlers of upstream prepare_main_window in ONE with_webview call (microphone/camera permission, renderer-process-exited reload, certificate errors allowed only for the configured self-signed server), and exposes the main-window lifecycle to the host (show/hide with the low-memory target, plus the watchdog that recreates the main window once when its webview failed to be created). Deliberately NOT carried over from main.rs: SayIt\'s own tray, macOS Dock handling, the Electron data migration, exit-time update installation, shutdown detection, and the legacy-weight reclaim. Cargo.toml keeps the voicehub-sayit crate identity and the CPU-default / opt-in Vulkan contract (upstream turns Vulkan on for Windows), and drops upstream\'s [patch.crates-io] tray-icon override — the workspace already locks tauri 2.11 / tray-icon 0.24, past the version upstream says removes the need — as well as clipboard-manager and fs plugins, which nothing registers or calls any more. build.rs does not call tauri_build::build() (the host already builds the Tauri resources; doing it twice is a duplicate VERSION link error). defaults.rs reads the frontend defaults table from the vendor layout. When the main page dies (renderer process exited) or is about to be recreated, release_main_page_state() hands back what the page was holding on the user\'s behalf — the system-output mute, the Escape and card-hotkey takeovers, shortcut-capture mode — because the JS that would have released it no longer runs. A failed initial handler attach is logged, never propagated: an error returned from setup would exit the app before the tray and the watchdog exist — but it is recorded (MAIN_WEBVIEW_HANDLERS: pending / attached / failed, written by the with_webview callback itself: a failed dispatch, CoreWebView2() being unavailable and a failed add_ProcessFailed all count as failed; the permission and certificate handlers only degrade) and the watchdog acts on it. A window that exists and answers queries is not healthy unless the crash-reload handler is attached; a still-pending attach is waited for (three 5-second checks) before it counts as broken, and a main thread that does not answer is never read as healthy. release_main_page_state() also ends the native streaming ASR sessions, hides the standalone overlay window and bumps the page epoch (see stream-session-page-epoch), and on the watchdog path it runs inside the same main-thread task that destroys the old window, so the old page cannot retake any of that state in between.',
    verify() {
      const lib = readVendor('native/src/lib.rs');
      const problem = missingAny(lib, 'lib.rs', [
        'mod defaults;', 'mod net_policy;', 'mod path_guard;', 'mod ipc_body;', 'mod platform;',
        'storage::Storage::open_or_recover(', 'notify_storage_recovery(',
        'pub fn attach_main_webview_handlers(', 'PermissionRequestedEventHandler', 'ProcessFailedEventHandler',
        'ServerCertificateErrorDetectedEventHandler', 'net_policy::cert_error_allowed(',
        'window::main_renderer_reload_allowed(',
        'pub fn show_main_window(', 'pub fn hide_main_window(', 'pub fn spawn_main_window_watchdog(',
        'tauri::WebviewWindowBuilder::from_config(',
        'keyboard::spawn_health_watchdog();',
        'pub fn is_standalone_update_command(', 'pub fn toggle_ai(', 'pub fn set_hotkey_hooks_enabled(',
        'fn release_main_page_state(', 'release_main_page_state(&failed_app);', 'release_main_page_state(&destroy_app);',
        'commands::audio_mute::restore_system_output()', 'keyboard::shortcut_capture_active()',
        'app.state::<window::WindowState>().hide_overlay(app);',
        'providers::asr_doubao_realtime::close_through_page(expired_epoch)', 'providers::asr_openai_realtime::close_through_page(expired_epoch)',
        'providers::asr_qwen_audio_stream::close_through_page(expired_epoch)', 'providers::asr_gemini_live::close_through_page(expired_epoch)',
        'providers::asr_qwen_realtime::close_through_page(expired_epoch)',
        'static MAIN_WEBVIEW_HANDLERS:', 'MAIN_WEBVIEW_HANDLERS.store(HANDLERS_FAILED, Ordering::SeqCst);',
        'Ok(()) => MAIN_WEBVIEW_HANDLERS.store(HANDLERS_ATTACHED, Ordering::SeqCst),',
        'fn health_from(window_usable: bool, handlers: u8)', 'fn watchdog_action(health: Option<MainWindowHealth>, pending_checks: u32, recreated: bool)',
        'const PENDING_CHECK_LIMIT: u32 = 2;',
      ]) || foundAny(lib, 'lib.rs', [
        'migrate_from_electron(', 'install_pending_update_on_exit(', 'system_is_shutting_down(',
        'spawn_legacy_reclaim(', 'commands::tray::build_tray(', 'set_dock_icon_visible(',
        'tauri_plugin_clipboard_manager', 'tauri_plugin_fs', 'init_backends(',
        '"com.sayit.app"', 'attach_main_webview_handlers(app, &window)?',
        // The old health check: a window that answered is_visible() counted as healthy even with no handler attached.
        'fn main_window_is_broken(', 'window.is_visible().is_err()',
        // The old silent bail-outs when the handlers could not be attached.
        'let Ok(core) = controller.CoreWebView2() else { return };',
      ]);
      if (problem) return problem;
      // The page's native state must be handed back BEFORE the reload starts the next page.
      const releaseOrder = orderedBefore(lib, 'main-webview crash handler', 'release_main_page_state(&failed_app);', 'sender.Reload()?;');
      if (releaseOrder) return releaseOrder;
      // ... and on the watchdog path, in the same main-thread task as the destroy: release first.
      const destroyTask = lib.slice(lib.indexOf('let destroy_app = app.clone();'), lib.indexOf('let build_app = app.clone();'));
      const destroyOrder = orderedBefore(destroyTask, 'main-webview watchdog destroy task', 'release_main_page_state(&destroy_app);', 'window.destroy();');
      if (destroyOrder) return destroyOrder;
      // Exactly those two call sites in production code (the test module quotes this call as a string):
      // a third one means the old "release here, destroy later" split is back.
      const production = lib.slice(0, lib.indexOf('#[cfg(test)]\nmod main_window_tests'));
      if (production.length === 0 || (production.match(/release_main_page_state\(&/g) || []).length !== 2) {
        return 'lib.rs must call release_main_page_state exactly twice: the renderer-exit callback and the watchdog destroy task';
      }
      // The watchdog is built on two pure decision tables; the tests pin them.
      for (const test of [
        'fn a_window_without_its_handlers_is_not_reported_healthy()',
        'fn the_watchdog_waits_for_pending_handlers_but_not_forever()',
        'fn a_broken_window_is_recreated_at_once_and_a_silent_main_thread_is_not_healthy()',
        'fn releasing_the_page_invalidates_it_before_anything_else()',
        'fn the_watchdog_releases_the_page_in_the_same_main_thread_task_that_destroys_it()',
      ]) {
        if (!lib.includes(test)) return `lib.rs lost the regression test ${test}`;
      }
      const captureProbe = missingAny(readVendor('native/src/keyboard/mod.rs'), 'keyboard/mod.rs',
        ['pub fn shortcut_capture_active() -> bool']);
      if (captureProbe) return captureProbe;
      const cargo = readVendor('native/Cargo.toml');
      const cargoProblem = missingAny(cargo, 'native/Cargo.toml', [
        'name = "voicehub-sayit"', 'name = "voicehub_sayit"', 'vulkan = ["transcribe-cpp/vulkan"]',
        'windows-core = "0.61"',
      ]) || foundAny(cargo, 'native/Cargo.toml', [
        'tauri-plugin-clipboard-manager', 'tauri-plugin-fs', 'tauri-plugin-updater',
        'tauri-plugin-process', 'tar = "0.4"', 'bzip2 = "0.4"',
      ]);
      if (cargoProblem) return cargoProblem;
      // A real table header, not the comment that explains why the section is not carried over.
      if (/^\s*\[patch\./m.test(cargo)) {
        return 'native/Cargo.toml carries a [patch] section; the workspace already locks tauri past the tray-icon fix';
      }
      const build = readVendor('native/build.rs');
      const buildProblem = missingAny(build, 'build.rs', ['pub fn stage_transcribe_runtime_libs'])
        || foundAny(build, 'build.rs', ['tauri_build::build()']);
      if (buildProblem) return buildProblem;
      const defaultsProblem = missingAny(readVendor('native/src/defaults.rs'), 'defaults.rs',
        ['include_str!("../../frontend/src/services/defaults.ts")']);
      if (defaultsProblem) return defaultsProblem;
      // A state that nobody manages compiles fine and panics when it is fetched.
      // Every `.manage()` anywhere in the crate contributes (upstream manages TrayMenu inside
      // commands/tray.rs). Resolving a bare identifier through its let-binding happens within
      // the file that manages it.
      const managedTypes = (text) => {
        const types = new Set();
        for (const call of text.matchAll(/\.manage\(([^)]*)/g)) {
          const expression = call[1].trim();
          let sources = expression;
          if (/^[a-z_][a-z0-9_]*$/.test(expression)) {
            const binding = new RegExp(`let\\s+(\\s*mut\\s+)?([^;]*?\\b${expression}\\b[^;]*?)=\\s*([^;]+);`).exec(text);
            sources = binding ? `${binding[1] ?? ''} ${binding[2] || ''} ${binding[3]}` : expression;
          }
          // Only the constructed type counts, not every capitalised word in the expression:
          // a `.manage(PhantomData<Storage>::default())` must not vouch for State<Storage>.
          // The constructed type is the first capitalised identifier of the expression
          // (`Storage::open_or_recover(..)`, `TrayMenu { .. }`, `Some(Config::default())`).
          const primary = sources.match(/[A-Z][A-Za-z0-9_]*/);
          if (primary) types.add(primary[0]);
        }
        return types;
      };
      // Required: a command parameter — State<'_, T>, State<'a, T> and the lifetime-less State<T>
      // all occur in this crate — or a direct fetch (app.state::<T>(), or a module-qualified path).
      // `try_state::<T>()` is optional by construction (None is handled), so it is not required.
      // A lazy pattern here does not fail loudly: it silently stops seeing requests, and an
      // unmanaged fetch panics at runtime.
      const lastSegment = (typePath) => typePath.split('::').pop();
      const requiredPatterns = [
        /\bState<\s*(?:'[A-Za-z_]+\s*,\s*)?([A-Za-z_][A-Za-z0-9_:]*)\s*,?\s*>/g,
        /\b(?<!try_)state::<\s*([A-Za-z_][A-Za-z0-9_:]*)\s*>\(\)/g,
      ];
      const probe = 'fn f(a: &tauri::AppHandle, s: State<Storage>, t: State<\'_, window::WindowState>) { let _ = a.state::<ContextDetector>(); let _ = a.try_state::<crate::window::WindowState>(); }';
      const probeSeen = requiredPatterns.flatMap((pattern) => [...probe.matchAll(pattern)].map((match) => lastSegment(match[1])));
      if (probeSeen.join() !== 'Storage,WindowState,ContextDetector') {
        return `the managed-state probe does not recognise the State/state spellings in use (saw ${probeSeen.join(', ')}); try_state must stay optional`;
      }
      const managed = new Set();
      const sources = [...textFiles(vendorFile('native/src'), ['.rs'])];
      for (const [, text] of sources) for (const type of managedTypes(text)) managed.add(type);
      for (const [file, text] of sources) {
        for (const pattern of requiredPatterns) {
          for (const match of text.matchAll(pattern)) {
            const type = lastSegment(match[1]);
            if (!managed.has(type)) {
              return `${file} requires state ${type}, which nothing manages (managed anywhere in the crate: ${[...managed].join(', ') || 'nothing'})`;
            }
          }
        }
      }
      return null;
    },
  },
  {
    id: 'markdown-result-card',
    files: [
      'frontend/src/overlay/markdown.tsx', 'frontend/src/overlay/__tests__/markdown.test.tsx',
      'frontend/src/overlay/Overlay.tsx', 'frontend/src/services/recorder/OverlayService.ts',
      'frontend/src/services/recorder/RecorderOrchestrator.ts', 'native/src/window/mod.rs',
      'frontend/src/services/recorder/__tests__/explainCard.test.ts',
    ],
    describe: 'Selection explain-card: when a selection-edit AI result lands on a non-editable target (browser/PDF reading), it renders in an overlay result card as basic Markdown (zero-dependency renderer, escaped React nodes) instead of being pasted; the markdown-output instruction is appended to the selection prompt only on that path. Editable targets keep the paste-replace behavior. Both decisions (prompt at recording start, routing at final result) read the same insertion-target snapshot taken when recording began. The card travels with its run token (cardToken): the native Ctrl+C / Esc takeover is registered under that token, so a payload without it leaves the user\'s Ctrl+C swallowed and the dismiss report rejected. A late result the user abandoned is saved to history but never shown as a card. On 0.2.5 the overlay keeps a single cardRef whose text must follow the visible card, and the Ctrl+C hotkey filter must admit the result card. explainCard.test.ts drives the real orchestrator for all of this.',
    verify() {
      if (!exists('frontend/src/overlay/markdown.tsx')) return 'markdown renderer missing';
      if (!exists('frontend/src/overlay/__tests__/markdown.test.tsx')) return 'markdown renderer tests missing';
      const overlay = readVendor('frontend/src/overlay/Overlay.tsx');
      const overlayProblem = missingAny(overlay, 'Overlay.tsx', [
        "state === 'result'", 'resultMarkdown', '<MarkdownResult source={resultMarkdown} />',
        "text: state === 'result' ? resultMarkdown : fallbackText",
        "(card.state !== 'fallback' && card.state !== 'result')",
        'handleCopyResult',
      ]);
      if (overlayProblem) return overlayProblem;
      const service = readVendor('frontend/src/services/recorder/OverlayService.ts');
      const serviceProblem = missingAny(service, 'OverlayService', ['showMarkdownResult', "state: 'result'"])
        // The token must reach the overlay page: the native Ctrl+C / Esc takeover is registered under it,
        // and the page drops key events and dismissals whose token does not match. Compare inside
        // showMarkdownResult itself — showFallback sends the same fields further up the file.
        || (() => {
          const at = service.indexOf('showMarkdownResult(');
          const body = service.slice(at, service.indexOf('\n  }\n', at));
          return missingAny(body, 'OverlayService result card payload', ['resultMarkdown: markdown,', 'cardToken: token,']);
        })()
        || missingAny(service, 'OverlayService result card lifecycle', ["beginCardLifecycle(token, 'dismiss_fallback', ['copy'], { autoHide: false })"]);
      if (serviceProblem) return serviceProblem;
      const orchestrator = readVendor('frontend/src/services/recorder/RecorderOrchestrator.ts');
      const orchestratorProblem = missingAny(orchestrator, 'orchestrator', [
        'explainCardEligible', 'explain-card', 'showMarkdownResult(textToPaste, runId)',
        'this.run.cachedProbeResult && !this.run.cachedProbeResult.editable',
        '!context.probeResult.editable',
      ]);
      if (orchestratorProblem) return orchestratorProblem;
      // The card must be routed before insertion starts, or the text is pasted as well as shown.
      const routing = orderedBefore(orchestrator, 'explain-card routing', 'if (explainCardEligible) {', 'this.textInsertionInFlight = true');
      if (routing) return routing;
      // A result the user abandoned must not come back as a card, as a failure card or as an
      // empty-result notice: the unified check sits right after the history is written, before
      // EVERY UI branch (empty result / explain card / fallback), and the insertion path has
      // its own copy right before the text is actually pasted.
      const abandonCheck = 'runId === this.lateResultRunId && this.lateResultAbandoned';
      // Search only AFTER the history write: the insertion path has its own copy of the same
      // condition much earlier in the file, and indexOf would hit that one first.
      const afterHistory = orchestrator.indexOf('historyArtifact = written.artifact');
      const unified = orchestrator.indexOf(`if (${abandonCheck}) {`, afterHistory);
      const hasText = orchestrator.indexOf('if (!hasText) {', afterHistory);
      if (unified < 0 || hasText < 0 || unified > hasText) {
        return 'the abandonment check must sit before the empty-result / explain-card / fallback branches';
      }
      // The check inside the explain branch itself was folded into the unified one.
      const explainBranch = orchestrator.slice(orchestrator.indexOf('if (explainCardEligible) {'));
      if (explainBranch.includes(abandonCheck)) {
        return 'the explain branch re-checks lateResultAbandoned; the unified check already covers it';
      }
      if (explainBranch.indexOf('this.overlayService.showMarkdownResult(textToPaste, runId)') < 0) {
        return 'explain-card routing lost showMarkdownResult';
      }
      const window = readVendor('native/src/window/mod.rs');
      return missingAny(window, 'native overlay', [
        'OverlayLayout::Result', 'state == Some("result")', 'OverlayLayout::Failure | OverlayLayout::Result => true',
        'OVERLAY_RESULT_WIDTH', 'OVERLAY_RESULT_HEIGHT',
      ]);
    },
  },
  {
    id: 'voicehub-owned-extensions',
    files: [
      'native/src/models/custom.rs', 'native/src/models/mod.rs', 'native/src/models/gguf_asr.rs',
      'native/src/models/registry.rs', 'native/src/storage/mod.rs', 'native/src/handler.rs',
      'frontend/src/features/settings/CustomLocalModel.tsx', 'frontend/src/features/settings/VoiceEnginePage.tsx',
      'frontend/src/features/settings/asrProfileStore.ts', 'frontend/src/features/settings/asrProviderCatalog.ts',
      'frontend/src/features/settings/__tests__/customAsr.test.ts',
      'frontend/src/services/transcription/CloudAPIProvider.ts', 'frontend/src/pages/History.tsx',
      'frontend/src/themes/voicehub.ts', 'frontend/src/themes/index.ts', 'frontend/tailwind.config.cjs',
    ],
    describe: 'VoiceHub-owned extensions inside the vendor tree. Custom GGUF model end to end: a user-chosen model file that lives outside the models directory (native loader branch + listing in both model lists + delete protection + settings card + engine page entry + atomic select_custom_model commit). openai_compat profile: since 0.2.2 the endpoint/model wiring is upstream-native (cloudAsr.baseUrl); the owned part is the one-off migration of the 0.2.0 private key cloudAsr.apiUrl, consumed after it is persisted, plus keeping user-typed model names on custom-endpoint cards. Storage seeds (workMode=local, aiEnabled=false). voicehub theme registration and the tailwind content glob that covers vendor pages. Every file listed here must exist and carry its probe marker.',
    verify() {
      const read = (file) => readVendor(...file.split('/'));
      const registry = read('native/src/models/registry.rs');
      const registryProblem = missingAny(registry, 'registry.rs', [
        'super::custom::model_info()', 'super::custom::local_info()', 'model_id == super::custom::ID',
      ]) || foundAny(registry, 'registry.rs', ['break; // 只检查第一个 source']);
      if (registryProblem) return registryProblem;
      // The custom-model guard has to run before the id is resolved to a directory.
      const guard = orderedBefore(registry, 'registry.rs delete_model', 'if model_id == super::custom::ID', 'downloader::checked_model_dir(&model_id)?');
      if (guard) return guard;
      const gguf = read('native/src/models/gguf_asr.rs');
      const ggufProblem = missingAny(gguf, 'gguf_asr.rs', ['model_id == super::custom::ID', 'super::custom::path()'])
        || foundAny(gguf, 'gguf_asr.rs tests', ['include_str!("../main.rs")'])
        || missingAny(gguf, 'gguf_asr.rs startup guard test', ['include_str!("../lib.rs")'])
        // `#[ignore]` alone does not register a test; the framework never discovers it.
        || missingAny(gguf, 'gguf_asr.rs custom-model test', ['#[test]\n    #[ignore]\n    fn custom_local_model_transcribes_real_audio()']);
      if (ggufProblem) return ggufProblem;
      const storage = read('native/src/storage/mod.rs');
      const storageProblem = missingAny(storage, 'storage', [
        'pub fn select_custom_model', '("workMode", r#""local""#)', '("aiEnabled", "false")',
      ]);
      if (storageProblem) return storageProblem;
      const handlerProblem = missingAny(read('native/src/handler.rs'), 'handler.rs',
        ['models::custom::custom_model_path', 'models::custom::register_custom_model'])
        || missingAny(read('native/src/models/mod.rs'), 'models/mod.rs', ['pub mod custom;']);
      if (handlerProblem) return handlerProblem;
      const profileStore = read('frontend/src/features/settings/asrProfileStore.ts');
      const profileProblem = missingAny(profileStore, 'asrProfileStore', ["getSetting('cloudAsr.apiUrl'", "setSetting('cloudAsr.apiUrl', '')"])
        // The legacy key is consumed only after the migration has been persisted.
        || orderedBefore(profileStore, 'asrProfileStore migration', 'if (needsWrite) await saveAsrProfiles({ profiles, activeId })', "setSetting('cloudAsr.apiUrl', '')");
      if (profileProblem) return profileProblem;
      const catalog = read('frontend/src/features/settings/asrProviderCatalog.ts');
      const catalogProblem = missingAny(catalog, 'asr catalog', ["id: 'openai_compat'", "if (direct?.customEndpoint && trimmed !== '') return { provider, model: trimmed }"]);
      if (catalogProblem) return catalogProblem;
      const cloud = read('frontend/src/services/transcription/CloudAPIProvider.ts');
      const cloudProblem = missingAny(cloud, 'CloudAPIProvider', ["getSetting('cloudAsr.baseUrl'"])
        || missingAny(read('frontend/src/pages/History.tsx'), 'History re-run', ["getSetting('cloudAsr.baseUrl'"])
        || missingAny(read('frontend/src/features/settings/VoiceEnginePage.tsx'), 'engine page', ['<CustomLocalModel />'])
        || missingAny(read('frontend/src/themes/index.ts'), 'themes index', ['voicehub'])
        || missingAny(read('frontend/tailwind.config.cjs'), 'tailwind content glob', ['vendor/sayit/frontend/src/**/*.{ts,tsx}']);
      return cloudProblem;
    },
  },
  {
    id: 'storage-recovery',
    files: ['native/src/storage/mod.rs', 'native/src/commands/backup.rs', 'native/src/commands/webdav.rs', 'native/src/lib.rs'],
    describe: 'What happens when the engine\'s database cannot be opened. Upstream\'s open_or_recover treats every open failure as damage and renames the file — including a database that is merely locked by another program or sits on a full disk — and it renames the write-ahead log even when the database itself could not be renamed (which splits committed transactions from their database), or ignores a WAL that could not be moved and creates a fresh database next to the stale one. Here a failure counts as damage only when SQLite says so (NotADatabase / DatabaseCorrupt); anything else leaves every file in place and runs on an in-memory database for the session. A confirmed-damaged database is moved aside together with its WAL; the move reports where the files ended up (nothing moved / put back / split in two places), and unless everything moved, no new database is created at the path. Whether a WAL exists is decided by trying to rename it: only a real NotFound counts as "no WAL", so a WAL that cannot even be probed is never mistaken for an absent one. A move interrupted between its two renames (or whose rollback failed) leaves the database missing and its WAL in place; the next start moves that WAL next to the backup it belongs to before any database is created, because SQLite would replay a stale WAL into a freshly created file, and if the WAL cannot be moved the session runs on memory instead. Each migration\'s statement and its version row commit in one transaction, and a database left half-migrated by the old code (column added, version not recorded) is repaired instead of being reported as "duplicate column" on every start. The recovery notice has one arm per cause and only ever promises that no file was moved or renamed — initialisation may already have written to the file. A session on an in-memory database refuses config imports, backup restores and WebDAV backup/restore before touching any file or the network: they would report success and be gone after the restart, and a backup taken from it could push real backups out of the retention window. The tests cover this in two layers — integration for what can be reproduced deterministically, unit tests of move_aside for the group move and rollback, and the two filesystem states that have no injectable moment in real life (WAL cannot be probed, rollback fails too) through test-only fault-injection flags.',
    verify() {
      const storage = readVendor('native/src/storage/mod.rs');
      const storageProblem = missingAny(storage, 'storage/mod.rs', [
        'fn classify_open_failure(', 'OpenFailure::Corrupt', 'OpenFailure::Unavailable',
        'rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase',
        'enum MoveOutcome {', 'enum InMemoryCause {',
        'InMemory { error: String, cause: InMemoryCause }',
        'return in_memory(error, InMemoryCause::Unavailable { moved_wal });',
        'return in_memory(format!("{error}; {reason}"), InMemoryCause::DamagedNotMoved);',
        'return in_memory(format!("{error}; {reason}"), InMemoryCause::Split { backup, wal });',
        'InMemoryCause::FreshDatabaseFailed { backup },',
        'InMemoryCause::StrandedWal { wal },',
        'fn move_aside(', 'fn rename_back(', 'fs::rename(from, to)',
        'Self::set_aside_orphan_wal(&db_path)',
        'fn pending_database(', 'Self::finish_interrupted_move(&db_path)',
        'pub fn is_persistent(&self) -> bool', 'pub fn require_persistent(&self) -> Result<(), String>',
      ]) || foundAny(storage, 'storage/mod.rs', [
        '.is_ok() || !db_path.exists()', 'wal.exists()', 'shm.exists()', 'untouched:', 'untouched &&', 'fn newest_backup_awaiting_wal(',
      ]);
      if (storageProblem) return storageProblem;
      // The database is renamed first; the WAL is then moved by attempting it, and only a real NotFound means "no WAL".
      const moveFn = storage.slice(storage.indexOf('fn move_aside('), storage.indexOf('impl Storage {'));
      const moveProblem = missingAny(moveFn, 'move_aside', [
        'rename_back(&pending, db_path)',
        'MoveOutcome::Split {',
      ]) || orderedBefore(moveFn, 'move_aside', 'fs::rename(db_path, &pending)', 'move_wal_and_index(db_path, &pending)')
        || orderedBefore(moveFn, 'move_aside', 'move_wal_and_index(db_path, &pending)', 'fs::rename(pending_dir, backup.parent().unwrap())');
      if (moveProblem) return moveProblem;
      const walFn = storage.slice(storage.indexOf('fn move_wal_and_index('), storage.indexOf('fn move_aside('));
      const walProblem = orderedBefore(walFn, 'move_wal_and_index', 'fs::rename(&wal, side_path(target, "-wal"))', 'if e.kind() != std::io::ErrorKind::NotFound {');
      if (walProblem) return walProblem;
      const open = storage.slice(storage.indexOf('pub fn open_or_recover('), storage.indexOf('fn set_aside_orphan_wal('));
      // The stranded WAL of an interrupted move is set aside before anything opens or creates the database.
      const order = orderedBefore(open, 'open_or_recover', 'Self::set_aside_orphan_wal(&db_path)', 'match Self::new(db_path.clone()) {')
        // The unavailable case must return before anything is renamed.
        || orderedBefore(open, 'open_or_recover', 'Self::finish_interrupted_move(&db_path)', 'Self::set_aside_orphan_wal(&db_path)')
        || orderedBefore(open, 'open_or_recover', 'return in_memory(error, InMemoryCause::Unavailable { moved_wal });', 'match move_aside(&db_path, &backup)')
        // A move that did not end in Moved must stop here: past the guard, the fresh database is created only on the Moved path.
        || orderedBefore(open, 'open_or_recover after the move guard', 'InMemoryCause::DamagedNotMoved);', 'started with a fresh database')
        || orderedBefore(open, 'open_or_recover after the move guard', 'InMemoryCause::Split { backup, wal });', 'started with a fresh database');
      if (order) return order;
      // Each migration: statement and version row in one transaction; a column that already exists is only re-registered.
      const migrate = storage.slice(storage.indexOf('fn apply_migrations('), storage.indexOf('fn migration_exists('));
      const migrateProblem = orderedBefore(migrate, 'apply_migrations', 'let tx = db.transaction()?;', 'ALTER TABLE history_records ADD COLUMN audio_file_path TEXT;')
        || orderedBefore(migrate, 'apply_migrations', 'Self::column_exists(&tx, "history_records", "audio_file_path")?', 'ALTER TABLE history_records ADD COLUMN audio_file_path TEXT;')
        || missingAny(migrate, 'apply_migrations', [
          'Self::record_migration(&tx, 1, "init-sqlite-storage")?;',
          'Self::record_migration(&tx, 2, "add-audio-file-path")?;',
          'tx.commit()',
        ]) || foundAny(migrate, 'apply_migrations', ['migration_exists(&db,']);
      if (migrateProblem) return migrateProblem;
      for (const test of [
        'fn only_confirmed_corruption_counts_as_corrupt()',
        'fn move_aside_touches_nothing_when_the_database_cannot_be_renamed()',
        'fn move_aside_puts_the_database_back_when_the_wal_cannot_move()',
        'fn move_aside_reports_two_places_when_the_database_cannot_be_put_back()',
        'fn a_wal_that_cannot_be_renamed_is_not_mistaken_for_no_wal()',
        'fn corrupt_database_that_cannot_be_renamed_is_left_in_place()',
        'fn a_split_move_runs_on_memory_and_names_both_halves()',
        'fn an_interrupted_move_is_completed_on_the_next_start()',
        'fn an_interrupted_archive_preserves_the_wal_already_in_the_recovery_directory()',
        'fn an_orphan_wal_is_independent_of_a_single_unmarked_backup()',
        'fn an_orphan_wal_that_cannot_be_moved_blocks_a_new_database()',
        'fn an_orphan_wal_never_overwrites_the_wal_of_a_complete_backup()',
        'fn unopenable_but_renameable_path_is_not_mistaken_for_a_damaged_database()',
        'fn locked_database_is_left_untouched_and_opens_normally_once_released()',
        'fn a_half_registered_migration_is_repaired_instead_of_locking_the_user_out()',
      ]) {
        if (!storage.includes(test)) return `storage/mod.rs lost the regression test ${test}`;
      }
      // One notice per cause. The old single promise ("the original file was not modified") must not come back:
      // initialisation may already have written to the file before the failure was classified.
      const entry = readVendor('native/src/lib.rs');
      const entryProblem = missingAny(entry, 'lib.rs', [
        'InMemoryCause::Unavailable { moved_wal } =>', 'InMemoryCause::DamagedNotMoved =>',
        'InMemoryCause::FreshDatabaseFailed { backup } =>', 'InMemoryCause::Split { backup, wal } =>',
        'InMemoryCause::StrandedWal { wal } =>', 'InMemoryCause::RecoveryNotFinalized { backup } =>',
        'fn unavailable_storage_preserves_files_until_the_real_retention_can_be_read()',
        '本次没有移动或改名任何文件。', 'No file was moved or renamed in this run.',
      ]) || foundAny(entry, 'lib.rs', ['原数据文件没有被改动', 'The original file was not modified', 'untouched:']);
      if (entryProblem) return entryProblem;
      const retention = entry.slice(entry.indexOf('fn cleanup_retained_files('));
      const retentionProblem = orderedBefore(retention, 'cleanup_retained_files', 'if !storage.is_persistent() {', 'std::fs::remove_file(entry.path())');
      if (retentionProblem) return retentionProblem;
      // Every write entry point refuses an in-memory storage as its first statement: config import; full backup
      // import (which a WebDAV restore applies); WebDAV backup and restore, before any file is opened, any
      // network request is made or any remote backup is pruned.
      for (const [file, label, header] of [
        ['native/src/commands/backup.rs', 'backup.rs', 'pub async fn import_config('],
        ['native/src/commands/backup.rs', 'backup.rs', 'pub fn apply_full_backup('],
        ['native/src/commands/webdav.rs', 'webdav.rs', 'pub async fn webdav_backup_now('],
        ['native/src/commands/webdav.rs', 'webdav.rs', 'pub async fn webdav_restore('],
      ]) {
        const code = readVendor(file);
        const at = code.indexOf(header);
        if (at < 0) return `${label} lost ${header}`;
        const body = code.slice(code.indexOf('{', at) + 1, code.indexOf('\n}\n', at));
        const first = body.split('\n').map((line) => line.trim()).find((line) => line && !line.startsWith('//'));
        if (first !== 'storage.require_persistent()?;') {
          return `${label} ${header}: the first statement must be the in-memory guard, found ${JSON.stringify(first)}`;
        }
      }
      return null;
    },
  },
  {
    id: 'stream-session-page-epoch',
    files: [
      'native/src/providers/asr_doubao_realtime.rs', 'native/src/providers/asr_openai_realtime.rs',
      'native/src/providers/asr_gemini_live.rs', 'native/src/providers/asr_qwen_audio_stream.rs',
      'native/src/providers/asr_qwen_realtime.rs', 'native/src/providers/stream_page.rs',
      'native/src/providers/mod.rs', 'native/src/lib.rs',
    ],
    describe: 'Each native streaming open records its page epoch before any await, then checks the epoch under the provider session lock before publishing a socket. The renderer recovery task advances the epoch immediately and takes the same lock when closing sessions. It only closes sessions belonging to the expired epoch or earlier. The providers also stop emitting partial transcripts after their page expires.',
    verify() {
      const entry = readVendor('native/src/lib.rs');
      const entryProblem = missingAny(entry, 'lib.rs', ['static MAIN_PAGE_EPOCH:', 'pub(crate) fn main_page_epoch() -> u64 {']);
      if (entryProblem) return entryProblem;
      const capture = 'let epoch = crate::main_page_epoch();';
      const check = 'let Some(mut owner) = PAGE_SESSION.lock_current(epoch, &crate::MAIN_PAGE_EPOCH).await else {';
      for (const [file, open, firstCommit] of [
        ['native/src/providers/asr_doubao_realtime.rs', 'pub async fn doubao_stream_open(', '*STATE.lock().await = SessionState::default();'],
        ['native/src/providers/asr_openai_realtime.rs', 'pub async fn openai_live_open(', '*STATE.lock().await = Transcript::default();'],
        ['native/src/providers/asr_gemini_live.rs', 'pub async fn gemini_live_open(', '*STATE.lock().await = Transcript::default();'],
        ['native/src/providers/asr_qwen_audio_stream.rs', 'pub async fn qwen_audio_stream_open(', '*STATE.lock().await = Transcript::default();'],
        ['native/src/providers/asr_qwen_realtime.rs', 'pub async fn qwen_stream_open(', 'let (sink, stream) = ws.split();'],
      ]) {
        const code = readVendor(file);
        const start = code.indexOf(open);
        if (start < 0) return `${file} lost ${open}`;
        const next = code.indexOf('pub async fn ', start + 1);
        const body = code.slice(start, next < 0 ? undefined : next);
        const afterCheck = body.slice(body.indexOf(check) + check.length);
        const problem = orderedBefore(body, file, capture, check)
          || orderedBefore(body, file, check, firstCommit)
          || orderedBefore(body, file, firstCommit, '*owner = Some(epoch);')
          || (body.slice(0, body.indexOf(capture)).includes('.await') ? `${file}: capture came after an await` : null)
          // Re-checked before the network wait, the guard would protect nothing.
          || (!body.slice(body.indexOf(capture), body.indexOf(check)).includes('.await')
            ? `${file}: the page epoch is re-checked before any network await`
            : null)
          // A stale open must close the connection it was about to commit.
          || (!afterCheck.trimStart().startsWith('let _ = ws.close(None).await;')
            ? `${file}: a stale open no longer closes its connection before returning`
            : null);
        if (problem) return problem;
      }
      return null;
    },
  },
  {
    id: 'registry-first-source-loop',
    files: ['native/src/models/registry.rs'],
    describe: 'Local-model completeness scan: upstream loops over every download source but breaks unconditionally after the first, so only the first source was ever checked. Writing first() out right keeps the behavior identical and removes a deny-level never_loop clippy lint.',
    verify() {
      const code = readVendor('native/src/models/registry.rs');
      if (!code.includes('if let Some(source) = model.sources.first()')) return 'registry.rs lost the first() unroll';
      return foundAny(code, 'registry.rs', ['break; // 只检查第一个 source']);
    },
  },
  {
    id: 'remote-transport-embed',
    files: [
      'frontend/src/services/recorder/RemoteTransport.ts', 'frontend/src/services/recorder/__tests__/RemoteTransport.test.ts',
      'frontend/src/services/recorder/__tests__/remoteSession.test.ts',
      'frontend/src/services/remoteCapture.ts', 'frontend/src/services/audio.ts',
      'frontend/src/services/recorder/RecorderOrchestrator.ts', 'frontend/src/RemoteWorkspace.tsx', 'frontend/src/App.tsx',
    ],
    describe: 'Direct remote PCM capture (remote-control voice key → host poll/ack/reject → vendor recorder) and its routing rule. The audio source belongs to the run: remoteSession is set when the run is created (startRecording(\'remote\')) and cleared only by resetToIdle(), which every way a recording can end goes through. It used to be toggled by the start/stop wrappers, which left two holes: after Esc or a provider error the keyboard stayed blocked until the host\'s final packet, and a stop that arrived while the run was still starting flipped the flag while that start carried on and opened the local microphone. A stop during start is now deferred through the same pendingStopWhileStarting signal upstream uses for a PTT released mid-start, and when a remote run ends early the host session is released (RemoteTransport.releaseSession) so the host stops showing "recording". The recorder opens the capture with the sentinel REMOTE_MIC_ID before any microphone planning, so resolveMicPlan (new in 0.2.5: skips virtual devices when following the system default) is never consulted for remote audio, and the OS mute probes are skipped because there is no local microphone to probe. While a remote run is active the keyboard PTT down / up / hands-free / hold-timeout handlers are ignored so the two trigger sources cannot interleave; a remote request that arrives while another recording is busy is refused without touching that recording\'s overlay. Keyboard PTT after a remote run still takes the normal local path; an explicitly selected virtual cable (VB-CABLE) stays selected. /remote/:page falls back to the host\'s Vue workspace. remoteSession.test.ts drives the real orchestrator and transport against a fake host.',
    verify() {
      const transport = readVendor('frontend/src/services/recorder/RemoteTransport.ts');
      const transportProblem = missingAny(transport, 'RemoteTransport.ts', ['remote_voice_poll', '!this.stopped', 'releaseSession() {'])
        || missingAny(readVendor('frontend/src/services/remoteCapture.ts'), 'remoteCapture.ts', ['REMOTE_MIC_ID']);
      if (transportProblem) return transportProblem;
      const audio = readVendor('frontend/src/services/audio.ts');
      // The interception has to open startCapture. Match the signature and skip comment lines
      // instead of quoting a comment verbatim: a reworded comment is not a lost patch. The
      // parameter list contains arrow functions, so scan lazily up to the body brace.
      const audioProblem = missingAny(audio, 'audio.ts', ['REMOTE_MIC_ID', 'closeRemoteCapture()'])
        || (!/export async function startCapture\([\s\S]*?\)\s*\{\s*(?:\/\/[^\n]*\n\s*)*if \(deviceId === REMOTE_MIC_ID\) return openRemoteCapture\(onData, onFrame\)\n/.test(audio)
          ? 'audio.ts: the REMOTE_MIC_ID interception is no longer the first statement of startCapture' : null);
      if (audioProblem) return audioProblem;
      const orchestrator = readVendor('frontend/src/services/recorder/RecorderOrchestrator.ts');
      const orchestratorProblem = missingAny(orchestrator, 'orchestrator', [
        'this.remoteTransport.start()', 'this.remoteTransport.stop()', 'this.remoteTransport.releaseSession()',
        "await this.startRecording('remote')", "private async startRecording(source: 'keyboard' | 'remote' = 'keyboard')",
        // Ownership: born with the run…
        "this.remoteSession = source === 'remote'",
      ]) || foundAny(orchestrator, 'orchestrator', ['this.remoteSession = true']);
      if (orchestratorProblem) return orchestratorProblem;
      // …and released where every run ends, together with the host session.
      const resetAt = orchestrator.indexOf('private resetToIdle(');
      const ownership = missingAny(orchestrator.slice(resetAt, orchestrator.indexOf('\n  }\n', resetAt)),
        'resetToIdle (where every run ends)', ['this.remoteSession = false', 'this.remoteTransport.releaseSession()']);
      if (ownership) return ownership;
      const startAt = orchestrator.indexOf('async startRemoteRecording(');
      const refusal = foundAny(orchestrator.slice(startAt, orchestrator.indexOf('\n  }\n', startAt)),
        'startRemoteRecording (busy refusal)', ['this.overlayService.showError(']);
      if (refusal) return `${refusal} — it would take over the overlay of the recording that is busy`;
      const mutedProbes = missingAny(orchestrator, 'orchestrator', [
        'if (!this.remoteSession) void this.micLevel.checkMicMuted(',
        'if (!this.remoteSession) void this.micLevel.checkConfiguredMicMuted(',
        // The guard itself, not just the log line inside it: a log call left in a dead branch
        // would otherwise vouch for a listener that writes to the overlay unconditionally again.
        "if (this.state !== 'idle' || this.startRecordingLock || this.activeRunId !== 0) {",
      ]);
      if (mutedProbes) return mutedProbes;
      // Remote audio must bypass microphone planning entirely, not be re-routed after it.
      const bypass = orderedBefore(orchestrator, 'remote capture bypass', 'await openCapture(REMOTE_MIC_ID)', 'await resolveMicPlan(this.settings.micId)');
      if (bypass) return bypass;
      const guards = orchestrator.split('if (this.remoteSession) return').length - 1;
      if (guards < 4) return `orchestrator: only ${guards} handlers are guarded during a remote session (expected PTT down, PTT up, hands-free toggle, PTT hold-timeout warning)`;
      const app = readVendor('frontend/src/App.tsx');
      return missingAny(app, 'App.tsx', ['<Route path="/remote/:page" element={<RemoteWorkspace />} />', "import RemoteWorkspace from './RemoteWorkspace'"]);
    },
  },
  {
    id: 'dead-listeners-removed',
    files: [
      'frontend/src/App.tsx', 'frontend/src/overlay/main.tsx', 'frontend/src/services/bridge.ts',
      'frontend/src/types/appApi.d.ts', 'frontend/src/services/recorder/RecorderOrchestrator.ts',
    ],
    describe: 'Listeners for events no backend emits in this embedding were removed: open-about and open-settings (emitted only by upstream main.rs and by the macOS app menu, neither of which exists here; the host owns the tray), overlay-ping (upstream stopped pinging when overlay-render-ack replaced it, and left the listener behind), ptt-toggle (no emitter in any SayIt version; 0.2.5 added an orchestrator subscription to it). The general form of this check is event-emitters-resolve below; this entry pins the four known names.',
    verify() {
      const pins = [
        ['frontend/src/App.tsx', ["listen('open-about'", "listen('open-settings'"]],
        ['frontend/src/overlay/main.tsx', ["'overlay-ping'"]],
        ['frontend/src/services/bridge.ts', ["'ptt-toggle'"]],
        ['frontend/src/types/appApi.d.ts', ['onPTTToggle']],
        ['frontend/src/services/recorder/RecorderOrchestrator.ts', ['bridge.onPTTToggle(']],
      ];
      for (const [file, needles] of pins) {
        const problem = foundAny(readVendor(...file.split('/')), file, needles);
        if (problem) return problem;
      }
      return null;
    },
  },
  {
    id: 'event-emitters-resolve',
    describe: 'Cross-side event contract: every event name passed to listen() in the vendor frontend or the host frontend must have an emitter on the Rust side (vendor native, src-tauri, crates) or in frontend JS. A listener without an emitter is dead code that looks alive — it is how ptt-toggle and overlay-ping survived several upstream releases. Rust emitters that use a variable name are resolved through `const X: &str = "event"` definitions; a variable that cannot be resolved widens the emitters of that file to every event-looking string literal in it, so the check stays conservative and never flags a listener as dead on a technicality.',
    verify() {
      // Regex literals below use single escapes (`\-`); `\\-` in a literal is a backslash atom
      // followed by a range operator and silently drops the hyphen from the class.
      const NAME = '[a-zA-Z0-9\\-_:]+';
      const rustEmit = new RegExp(`\\.emit(?:_to|_all|_filter)?\\s*(?:<[^>]*>)?\\s*\\(\\s*(?:["'][^"']*["']\\s*,\\s*)?["'](${NAME})["']`, 'g');
      const rustConst = /const\s+([A-Z][A-Z0-9_]*):\s*&str\s*=\s*"([a-z0-9\-]+)"/g;
      const rustEmitIdent = /\.emit(?:_to|_all|_filter)?\s*(?:<[^>]*>)?\s*\(\s*([A-Za-z_][A-Za-z0-9_]*)\s*[,)]/g;
      const jsEmit = /(?:\bbridge\.|(?<![\w.]))emit(?:_to|_all)?\s*(?:<[^()]*>)?\s*\(\s*(?:["'][^"']*["']\s*,\s*)?["']([a-zA-Z0-9\-_:]+)["']/g;
      const jsListen = /\blisten\s*(?:<[^()]*>)?\s*\(\s*["']([a-zA-Z0-9\-_:]+)["']/g;
      if (!'listen<unknown>(\'ptt-down\', () => {})'.match(jsListen)) {
        throw new Error('jsListen no longer matches a hyphenated event name; the probe would be vacuous');
      }
      const isEvent = (name) => name.includes('-');
      const collect = (pattern, texts) => {
        const names = new Set();
        for (const text of texts) for (const match of text.matchAll(pattern)) if (isEvent(match[1])) names.add(match[1]);
        return names;
      };
      const rustTexts = [
        ...textFiles(vendorFile('native/src'), ['.rs']),
        ...textFiles(hostFile('src-tauri/src'), ['.rs']),
        ...textFiles(hostFile('crates'), ['.rs']),
      ];
      const frontendTexts = [
        ...textFiles(vendorFile('frontend/src'), ['.ts', '.tsx']),
        ...textFiles(hostFile('src'), ['.ts', '.tsx', '.vue']),
      ];
      const emitted = new Set(collect(rustEmit, rustTexts.map(([, text]) => text)));
      for (const name of collect(jsEmit, frontendTexts.map(([, text]) => text))) emitted.add(name);
      for (const [file, text] of rustTexts) {
        const constants = new Map([...text.matchAll(rustConst)].map((match) => [match[1], match[2]]));
        let unresolved = false;
        for (const match of text.matchAll(rustEmitIdent)) {
          const ident = match[1];
          if (constants.has(ident)) {
            emitted.add(constants.get(ident));
            continue;
          }
          // Resolve the identifier through what was assigned to it, narrowest first: its own
          // `let ident = …;` binding, then the literals pushed onto it, then — for a loop
          // variable — the literals pushed onto the collection it iterates. Widening to every
          // string in the file would let an unrelated literal vouch for a dead listener.
          const binding = new RegExp(`let\\s+(?:mut\\s+)?${ident}\\b[^;]*;`).exec(text);
          const looped = new RegExp(`for\\s+${ident}\\s+in\\s+([A-Za-z_][A-Za-z0-9_]*)\\b`).exec(text);
          const sourcesOf = (name) => [
            ...(binding && name === ident ? [binding[0]] : []),
            ...text.matchAll(new RegExp(`\\b${name}\\.(?:push|extend)\\([^)]*\\)`, 'g')).map((entry) => entry[0]),
            ...(looped && name === ident ? sourcesOf(looped[1]) : []),
          ];
          const literals = [...sourcesOf(ident).join('\n').matchAll(/"([a-z]+(?:-[a-z0-9]+)+)"/g)].map((entry) => entry[1]);
          if (literals.length) {
            for (const name of literals) emitted.add(name);
          } else {
            unresolved = true;
          }
        }
        if (unresolved) {
          // Only a file listed here may emit through a name the probe cannot resolve, and the
          // listed names must be exactly the ones it really sends (the dead-listener check
          // below then keeps both sides honest). Everything else fails the probe instead of
          // trusting every event-looking string in the file.
          const exempt = file.replaceAll('\\', '/').endsWith('src-tauri/src/bridge.rs')
            ? ['bridge://event', 'ptt-up', 'toggle-hands-free', 'voicehub-voice-error']
            : null;
          if (!exempt) {
            const line = text.slice(0, text.search(rustEmitIdent)).split('\n').length;
            return `${file}:${line} emits through a name this probe cannot resolve; list the event names explicitly in event-emitters-resolve`;
          }
          for (const name of exempt) emitted.add(name);
        }
      }
      const listeners = new Map();
      for (const [file, text] of frontendTexts) {
        for (const match of text.matchAll(jsListen)) {
          if (!listeners.has(match[1])) listeners.set(match[1], []);
          listeners.get(match[1]).push(file);
        }
      }
      const dead = [...listeners.keys()].filter((name) => !emitted.has(name)).sort();
      if (dead.length) {
        return `listened but never emitted: ${dead.map((name) => `${name} (${listeners.get(name)[0]})`).join(', ')}`;
      }
      return null;
    },
  },
  {
    id: 'locale-keys-resolve',
    describe: 'Locale contract for both language tables: identical key sets, and every key the vendor frontend hands to t() resolves — both the direct t(\'key\') calls and literals stored in a `…Key:` property and translated through a variable (titleKey / roleKey / labelKey), which the TypeScript key check cannot see once cast. This is the check that was missing when the 0.2.2 sync replaced the locale files and dropped about.credit.* while pages/About.tsx kept translating them: t() returns the key itself for a missing entry, so the About page showed raw key names instead of role descriptions.',
    verify() {
      const load = (lang) => JSON.parse(readVendor('frontend/src/i18n/locales', `${lang}.json`).replace(/^\uFEFF/, ''));
      const tables = { 'zh-CN': load('zh-CN'), en: load('en') };
      const onlyOne = Object.keys(tables['zh-CN']).filter((key) => !(key in tables.en))
        .concat(Object.keys(tables.en).filter((key) => !(key in tables['zh-CN'])));
      if (onlyOne.length) return `locale tables differ: ${onlyOne.slice(0, 6).join(', ')} exist in one language only`;
      const sections = new Set(Object.keys(tables['zh-CN']).map((key) => key.split('.')[0]));
      const used = new Map();
      for (const [file, text] of textFiles(vendorFile('frontend/src'), ['.ts', '.tsx'])) {
        for (const match of text.matchAll(/\bt\s*(?:<[^()]*>)?\(\s*(['"])([A-Za-z0-9_.\-]+)\1/g)) used.set(match[2], file);
        for (const match of text.matchAll(/\w*[kK]ey\s*:\s*(['"])([A-Za-z0-9_]+(?:\.[A-Za-z0-9_\-]+)+)\1/g)) {
          // A `…Key: 'a.b'` whose first segment is not a locale section is a storage key (cloudAsr.doubao.consoleKey).
          if (sections.has(match[2].split('.')[0])) used.set(match[2], file);
        }
      }
      for (const [lang, table] of Object.entries(tables)) {
        const missing = [...used.keys()].filter((key) => key.includes('.') && !(key in table)).sort();
        if (missing.length) {
          return `[${lang}] ${missing.length} translated key(s) missing, e.g. ${missing.slice(0, 4).map((key) => `${key} (${used.get(key)})`).join(', ')}`;
        }
      }
      return null;
    },
  },
  {
    id: 'command-routing',
    describe: 'Cross-side command contract. The host dispatches each invoke to its own handler when the name is in HARDWARE_COMMANDS, otherwise to the vendor handler. Therefore: the host\'s generate_handler table must equal that whitelist; a name registered on both sides is silently served by the host and shadows the vendor implementation, so no overlap is allowed; every command either frontend invokes must be registered on the side the router will pick; and the three standalone-update commands stay registered upstream-side but are rejected at the host boundary.',
    verify() {
      const host = readHost('src-tauri/src/lib.rs');
      // The host file's first generate_handler! block is the hardware table (run() comes after
      // HARDWARE_COMMANDS in the file, so search the whole text).
      const hostCommands = parseHandlerTable(sliceGenerateHandler(host)).map((command) => command.split('::').pop());
      const whitelistBlock = host.match(/const HARDWARE_COMMANDS:\s*&\[&str\]\s*=\s*&\[([^\]]*)\]/);
      if (!whitelistBlock) return 'HARDWARE_COMMANDS not found in src-tauri/src/lib.rs';
      const whitelist = [...whitelistBlock[1].matchAll(/"([A-Za-z_][A-Za-z0-9_]*)"/g)].map((match) => match[1]);
      const setDiff = (a, b) => a.filter((name) => !b.includes(name));
      if (setDiff(hostCommands, whitelist).length || setDiff(whitelist, hostCommands).length) {
        return `host generate_handler and HARDWARE_COMMANDS disagree: ${[...setDiff(hostCommands, whitelist), ...setDiff(whitelist, hostCommands)].join(', ')}`;
      }
      const vendor = parseHandlerTable(sliceGenerateHandler(readVendor('native/src/handler.rs'))).map((command) => command.split('::').pop());
      const overlap = hostCommands.filter((name) => vendor.includes(name));
      if (overlap.length) return `commands registered on both sides (the host shadows the vendor): ${overlap.join(', ')}`;
      // The dispatch closure is the actual boundary, and its order is the contract: reject the
      // standalone update commands and return first, then route by whitelist to the hardware
      // handler and everything else to the vendor handler. The pieces merely being present is
      // not enough — a rejection without the early return would still route the call.
      const dispatchAt = host.indexOf('move |invoke: tauri::ipc::Invoke<tauri::Wry>| {');
      const dispatch = dispatchAt < 0 ? '' : host.slice(dispatchAt, host.indexOf('\n          }', dispatchAt));
      const dispatchProblem = missingAny(dispatch, 'host dispatch closure', [
        'let command = invoke.message.command();',
        'if voicehub_sayit::is_standalone_update_command(command) {',
        'invoke.resolver.reject("Updates are managed by VoiceHub");',
        'return true;',
        'if HARDWARE_COMMANDS.contains(&command) {',
        'hardware(invoke)',
        '{ speech(invoke) }',
      ]);
      if (dispatchProblem) return dispatchProblem;
      const ordered = [
        orderedBefore(dispatch, 'host dispatch closure', 'invoke.resolver.reject("Updates are managed by VoiceHub");', 'if HARDWARE_COMMANDS.contains(&command) {'),
        orderedBefore(dispatch, 'host dispatch closure', 'return true;', 'if HARDWARE_COMMANDS.contains(&command) {'),
      ].find(Boolean);
      if (ordered) return ordered;
      for (const command of ['download_update', 'install_downloaded_update', 'verify_update_package']) {
        if (!vendor.includes(command)) return `vendor table lost ${command}; is_standalone_update_command is stale`;
      }
      // The predicate itself must still match all three names: deleting one name from its
      // matches! leaves both tables and the dispatch closure intact — the probe used to stay
      // green on that. The host side has a behaviour test for the same contract.
      const predicate = readVendor('native/src/lib.rs').match(/fn is_standalone_update_command\(name: &str\) -> bool \{\s*matches!\(([^)]*)\)/);
      if (!predicate) return 'is_standalone_update_command not found in the vendor entry';
      for (const command of ['download_update', 'install_downloaded_update', 'verify_update_package']) {
        if (!predicate[1].includes(`"${command}"`)) return `the update predicate no longer matches ${command}`;
      }
      const registered = new Set([...hostCommands, ...vendor]);
      for (const [file, text] of [
        ...textFiles(vendorFile('frontend/src'), ['.ts', '.tsx']),
        ...textFiles(hostFile('src'), ['.ts', '.tsx', '.vue']),
      ]) {
        for (const match of text.matchAll(/\binvoke(?:<[^()]*>)?\(\s*(['"])([A-Za-z_][A-Za-z0-9_]*)\1/g)) {
          if (!registered.has(match[2])) return `${file} invokes ${match[2]}, which neither handler registers`;
        }
      }
      return null;
    },
  },
  {
    id: 'host-integration',
    files: ['@host/src-tauri/src/lib.rs', '@host/src-tauri/capabilities/default.json', '@host/vite.config.ts', '@host/package.json', '@host/src-tauri/tauri.conf.json'],
    describe: 'Host-side wiring the vendor tree depends on, kept honest from this ledger because a vendor re-import cannot see it. The main window is created explicitly inside setup (create: false in tauri.conf.json): when Tauri creates it from config before setup runs, a first-creation failure exits the app before the tray and the engine\'s watchdog exist, and the recovery built for exactly that case never gets to run. A failed creation is logged and setup continues. Window lifecycle: close-to-tray is a Builder-level on_window_event filtered on the main label (an instance-level listener dies with the window the engine\'s watchdog recreates), and the single-instance / tray paths show the window through the engine\'s unified entry (restores the memory target, un-minimizes, focuses). The dispatch closure rejects standalone update commands and returns before routing by whitelist to the hardware handler, everything else to the vendor handler. Capability lists exactly the two windows that exist and grants nothing to the clipboard-manager and fs plugins, which are no longer registered. The tray-menu webview entry is gone with the native tray menu. package.json carries react-colorful (CustomWaveEditor) and no longer the two unused plugin packages.',
    verify() {
      const lib = readHost('src-tauri/src/lib.rs');
      const libProblem = missingAny(lib, 'src-tauri/src/lib.rs', [
        '.on_window_event(|window, event|', 'if window.label() != "main"', 'voicehub_sayit::hide_main_window(window)',
        'voicehub_sayit::spawn_main_window_watchdog(', 'voicehub_sayit::set_hotkey_hooks_enabled(', 'voicehub_sayit::toggle_ai(',
        'fn create_main_window(', 'if let Err(error) = create_main_window(app.handle()) {',
        'fn handle_run_event(', 'prevent_implicit_exit(code, || api.prevent_exit());',
      ]) || foundAny(lib, 'src-tauri/src/lib.rs', ['.expect("main window")', 'main_window.on_window_event(']);
      if (libProblem) return libProblem;
      const hostRun = lib.slice(lib.indexOf('\npub fn run() {'));
      const exitProblem = orderedBefore(hostRun, 'src-tauri/src/lib.rs', '.build(tauri::generate_context!())', '.run(handle_run_event)');
      if (exitProblem) return exitProblem;
      // The window has to exist before the engine's setup attaches its WebView2 handlers to it.
      const createdFirst = orderedBefore(lib, 'src-tauri/src/lib.rs setup', 'create_main_window(app.handle())', 'voicehub_sayit::setup(app.handle())?');
      if (createdFirst) return createdFirst;
      // With create: true Tauri would build the window before setup and abort on failure.
      const mainWindow = JSON.parse(readHost('src-tauri/tauri.conf.json')).app.windows.find((window) => window.label === 'main');
      if (!mainWindow) return 'src-tauri/tauri.conf.json has no window labelled "main"';
      if (mainWindow.create !== false) {
        return 'src-tauri/tauri.conf.json: the main window must have "create": false, or Tauri creates it before setup and a failed first creation exits the app';
      }
      const shows = lib.split('voicehub_sayit::show_main_window(&window)').length - 1;
      if (shows < 3) return `src-tauri/src/lib.rs: only ${shows} of 3 show paths (single instance, tray menu, tray click) go through the unified entry`;
      if (fs.existsSync(hostFile('tray-menu.html'))) return 'root tray-menu.html is back; its window entry was removed with the native tray menu';
      const vite = readHost('vite.config.ts');
      const viteProblem = foundAny(vite, 'vite.config.ts', ['tray-menu.html']);
      if (viteProblem) return viteProblem;
      const capability = JSON.parse(readHost('src-tauri/capabilities/default.json'));
      if (capability.windows.join(',') !== 'main,overlay') return `capability windows are ${JSON.stringify(capability.windows)}, expected ["main","overlay"]`;
      const stray = capability.permissions.filter((permission) => /^(clipboard-manager|fs):/.test(permission));
      if (stray.length) return `capability still grants permissions to unregistered plugins: ${stray.join(', ')}`;
      const pkg = JSON.parse(readHost('package.json'));
      const dependencies = { ...pkg.dependencies, ...pkg.devDependencies };
      const pkgProblem = missingAny(Object.keys(dependencies).join('\n'), 'package.json', ['react-colorful'])
        || foundAny(Object.keys(dependencies).join('\n'), 'package.json', ['@tauri-apps/plugin-clipboard-manager', '@tauri-apps/plugin-fs']);
      if (pkgProblem) return pkgProblem;
      const cargo = readHost('src-tauri/Cargo.toml');
      return foundAny(cargo, 'src-tauri/Cargo.toml', ['tauri-plugin-clipboard-manager', 'tauri-plugin-fs']);
    },
  },
  {
    id: 'hotkey-hooks-toggle',
    files: ['native/src/lib.rs', 'native/src/keyboard/mod.rs'],
    describe: 'Host-facing set_hotkey_hooks_enabled(): when the dictation tool is not the embedded engine the SayIt keyboard hook is stopped, so the default HF (right Alt) / PTT (right Ctrl) keys no longer wake embedded recording or swallow the host trigger-key recorder. The engine\'s own health watchdog (new in 0.2.5, re-installs a hook the system silently removed) is gated on the hook-running flag, so it cannot bring a hook back that the host switched off.',
    verify() {
      const code = readVendor('native/src/lib.rs');
      const libProblem = missingAny(code, 'lib.rs', ['pub fn set_hotkey_hooks_enabled', 'manager.stop()']);
      if (libProblem) return libProblem;
      return missingAny(readVendor('native/src/keyboard/mod.rs'), 'keyboard watchdog gate',
        ['if HOOK_RUNNING.load(Ordering::SeqCst) && now_ms() - last_refresh_ms >= 60_000']);
    },
  },
  {
    id: 'simulator-nav-removed',
    files: ['frontend/src/components/Sidebar.tsx'],
    describe: 'The vendor sidebar links the host\'s remote workspace pages (connection, button mapping, statistics, sessions, diagnostics). The simulator entry is left out: that page was cut from the hardware app, so the link 404s. The block sits before the sliding highlight indicator, which upstream documents as having to stay the last child of its group.',
    verify() {
      const code = readVendor('frontend/src/components/Sidebar.tsx');
      const problem = missingAny(code, 'Sidebar.tsx', [
        'to="/remote/connection"', 'to="/remote/buttons"', 'to="/remote/stats"', 'to="/remote/history"', 'to="/remote/diagnostics"',
      ]) || foundAny(code, 'Sidebar.tsx', ['/remote/simulator']);
      if (problem) return problem;
      return orderedBefore(code, 'Sidebar.tsx remote nav', 'to="/remote/diagnostics"', 'ref={navIndicatorRef}');
    },
  },
  {
    id: 'assets-vendored',
    files: ['frontend/src/assets/voicehub.svg'],
    describe: 'VoiceHub icon vendored locally; components import ../assets/voicehub.svg instead of a five-level relative path out of the vendor tree.',
    verify() {
      if (!exists('frontend/src/assets/voicehub.svg')) return 'vendored icon missing';
      for (const file of ['frontend/src/components/TitleBar.tsx', 'frontend/src/components/WelcomeGuide.tsx', 'frontend/src/pages/About.tsx']) {
        if (readVendor(...file.split('/')).includes('../../../../../src/assets')) {
          return `${file} still reaches outside the vendor tree for the icon`;
        }
      }
      return null;
    },
  },
  {
    id: 'settings-brand-voicehub',
    files: ['frontend/src/i18n/locales/zh-CN.json', 'frontend/src/i18n/locales/en.json'],
    describe: 'Client-self references renamed SayIt → 声枢 (zh) / VoiceHub (en) across settings/about/feedback/diagnostics copy, re-applied by key on top of each new upstream table. Server-mode references (ai.inactiveServerManaged names the SayIt server) and the upstream release log keep the SayIt name honestly. The update-chain copy keys are dropped together with the update UI.',
    verify() {
      const zh = readVendor('frontend/src/i18n/locales/zh-CN.json');
      if (zh.includes('欢迎使用 SayIt') || zh.includes('打开 SayIt')) return 'zh locale still greets as SayIt';
      const en = readVendor('frontend/src/i18n/locales/en.json');
      if (en.includes('Welcome to SayIt')) return 'en locale still greets as SayIt';
      for (const [lang, text] of [['zh-CN', zh], ['en', en]]) {
        const table = JSON.parse(text);
        const updateKeys = Object.keys(table).filter((key) => key.startsWith('update.'));
        if (updateKeys.length) return `[${lang}] ${updateKeys.length} update-chain key(s) are back (e.g. ${updateKeys[0]})`;
        const server = Object.entries(table).filter(([key]) => key === 'ai.inactiveServerManaged');
        if (!server.length || !server[0][1].includes('SayIt')) return `[lang] ai.inactiveServerManaged must keep naming the SayIt server`;
      }
      return null;
    },
  },
  {
    id: 'about-credits-list',
    files: ['frontend/src/pages/About.tsx'],
    describe: 'The About page is VoiceHub\'s own: brand header plus an open-source credits list (SayIt upstream, whisper.cpp/GGML, Silero VAD, vibe-flow, remote-mic-app and its Windows implementation, VB-CABLE) grouped as engine / protocol references / system components, with names, roles, licenses and links (verified via gh api, 2026-09-07). The upstream update section is gone with the update chain. Role descriptions are translated through about.credit.* keys that exist only here.',
    verify() {
      const about = readVendor('frontend/src/pages/About.tsx');
      const problem = missingAny(about, 'About.tsx', ['CREDIT_GROUPS', 'whisper.cpp', 'silero-vad', '../assets/voicehub.svg'])
        || foundAny(about, 'About.tsx', ['features/update']);
      if (problem) return problem;
      const keys = [...about.matchAll(/(?:roleKey|titleKey):\s*'([^']+)'/g)].map((match) => match[1]);
      if (keys.length < 10) return `About.tsx lists ${keys.length} credit keys; the credits list looks truncated`;
      for (const lang of ['zh-CN', 'en']) {
        const table = JSON.parse(readVendor('frontend/src/i18n/locales', `${lang}.json`));
        const missing = keys.filter((key) => !(key in table));
        if (missing.length) return `[${lang}] About credits use untranslated keys: ${missing.join(', ')}`;
      }
      return null;
    },
  },
  {
    id: 'ui-polish-2026-09',
    files: [
      'frontend/src/pages/Home.tsx', 'frontend/src/components/TitleBar.tsx', 'frontend/src/index.css',
      'frontend/src/features/settings/WorkModeSection.tsx', 'frontend/src/features/settings/CloudAPISection.tsx',
      'frontend/src/features/settings/AsrTestSection.tsx', 'frontend/src/App.tsx',
    ],
    describe: 'UI polish round: the home page is VoiceHub\'s workspace overview (status cards, running totals, recent transcripts; it polls, so upstream\'s new history-updated refresh is not needed), with the AI-cleanup status card; titlebar shows the VoiceHub brand with a draggable 40px gap between the AI switch and the window controls; the main area uses the voicehub-main typography rules and a font stack that matches themes/voicehub.ts; engine page billing warning, stronger selected-mode card, test placeholder. index.css carries only rules whose selectors exist: the data-surface and .voicehub-nav rules from the first embed matched nothing since at least the 0.2.2 sync and were dropped.',
    verify() {
      const home = readVendor('frontend/src/pages/Home.tsx');
      const homeProblem = missingAny(home, 'Home.tsx', ['Wand2', "'AI cleanup'", "'AI 整理'"]);
      if (homeProblem) return homeProblem;
      const titlebar = readVendor('frontend/src/components/TitleBar.tsx');
      const titlebarProblem = missingAny(titlebar, 'TitleBar.tsx', ['w-10 shrink-0', "WebkitAppRegion: 'drag'", 'voicehub-titlebar', '../assets/voicehub.svg']);
      if (titlebarProblem) return titlebarProblem;
      const css = readVendor('frontend/src/index.css');
      const cssProblem = missingAny(css, 'index.css', ['.voicehub-main', '.voicehub-titlebar', '"Segoe UI Variable Text"'])
        || foundAny(css, 'index.css', ['data-surface', '.voicehub-nav']);
      if (cssProblem) return cssProblem;
      return missingAny(readVendor('frontend/src/App.tsx'), 'App.tsx', ['voicehub-main custom-scrollbar min-w-0 flex-1'])
        || missingAny(readVendor('frontend/src/features/settings/WorkModeSection.tsx'), 'WorkModeSection', ['bg-primary/15 shadow-sm'])
        || missingAny(readVendor('frontend/src/features/settings/CloudAPISection.tsx'), 'CloudAPISection', ["t('asr.billingNote')"])
        || missingAny(readVendor('frontend/src/features/settings/AsrTestSection.tsx'), 'AsrTestSection', ["t('asrTest.placeholder')"]);
    },
  },
  {
    id: 'home-input-source-card',
    files: ['frontend/src/pages/Home.tsx'],
    describe: 'Workspace home shows a microphone-input card: the remote takes priority when connected; otherwise the PTT key dictates with the configured system mic (the remote is optional).',
    verify() {
      const home = readVendor('frontend/src/pages/Home.tsx');
      return missingAny(home, 'Home.tsx', ['selectedMic', 'Mic className']);
    },
  },
];

function importUpstream() {
  if (exists('native/src/lib.rs')) {
    throw new Error('The adapted runtime already exists. Re-import into a separate directory and review the diff.');
  }
  const head = execFileSync('git', ['-C', source, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
  if (head !== EXPECTED_REVISION) {
    throw new Error(`refs/SayIt is at ${head}, expected ${EXPECTED_REVISION} (v0.2.5). Check out the pinned revision first.`);
  }
  const dirty = execFileSync('git', ['-C', source, 'status', '--porcelain'], { encoding: 'utf8' });
  if (dirty.trim()) throw new Error(`refs/SayIt has local changes:\n${dirty}`);
  const missing = IMPORT_MAP.map(([from]) => from).filter((from) => !fs.existsSync(path.join(source, from)));
  if (missing.length) throw new Error(`Import sources missing from upstream: ${missing.join(', ')}`);
  console.log(`importing ${EXPECTED_REVISION.slice(0, 7)} into ${path.relative(root, dest)}`);
  for (const [from, to] of IMPORT_MAP) {
    const target = vendorFile(...to.split('/'));
    // A half-present destination would make cpSync merge two revisions; refuse instead of skipping.
    if (fs.existsSync(target)) throw new Error(`Import destination already exists: ${path.relative(root, target)}`);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.cpSync(path.join(source, from), target, { recursive: true });
  }
  for (const patch of MECHANICAL_PATCHES) {
    patch.apply();
    console.log(`applied mechanical patch: ${patch.id}`);
  }
  console.log('Import complete. Apply MANUAL_PATCHES by hand, then run --verify to audit.');
}

function verify() {
  let failures = 0;
  for (const patch of [...MECHANICAL_PATCHES, ...MANUAL_PATCHES]) {
    try {
      let problem = null;
      // Every file a patch claims must still be there: a re-import that wipes an owned file
      // is the failure mode this ledger exists to catch.
      for (const file of patch.files ?? []) {
        // '@host/' marks a file outside the vendor tree; everything else is vendor-relative.
        const present = file.startsWith('@host/')
          ? fs.existsSync(hostFile(...file.slice('@host/'.length).split('/')))
          : exists(...file.split('/'));
        if (!present) {
          problem = `${file} is missing (a re-import wiped it)`;
          break;
        }
      }
      problem ??= patch.verify();
      if (problem) {
        failures += 1;
        console.log(`FAIL [${patch.id}] ${problem}`);
      } else {
        console.log(`ok   [${patch.id}]`);
      }
    } catch (error) {
      failures += 1;
      console.log(`FAIL [${patch.id}] probe crashed: ${error.message}`);
    }
  }
  if (failures > 0) {
    console.log(`\n${failures} patch(es) no longer match the vendor tree.`);
    process.exitCode = 1;
  } else {
    console.log('\nAll recorded patches match the current vendor tree.');
  }
}

if (process.argv.includes('--verify')) {
  verify();
} else {
  importUpstream();
}
