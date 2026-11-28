//! SayIt 0.2.5 runtime embedded in VoiceHub. See ../LICENSE and ../../UPSTREAM.md.
mod commands;
mod context;
mod defaults;
mod error_protocol;
mod handler;
mod inject;
mod ipc_body;
mod keyboard;
mod locale;
mod models;
mod net_policy;
mod path_guard;
mod platform;
mod providers;
mod storage;
mod window;

use std::sync::atomic::Ordering;
use tauri::Manager;
pub use handler::handler;

pub fn configure(builder: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    // single-instance / autostart / opener 由宿主（src-tauri）注册，这里不重复；
    // 剪贴板与文件能力 0.2.5 起上游改用 Win32 原生 API + navigator.clipboard，
    // 不再需要 clipboard-manager / fs 插件。
    builder
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
}

/// VoiceHub 宿主专用：按当前语音工具启停引擎快捷键钩子。
/// 内嵌引擎模式保持钩子（用户可用 SayIt 快捷键）；自定义/无时停钩——
/// HF 默认右 Alt、PTT 默认右 Ctrl 会被钩子消费，既误唤醒内嵌录音，
/// 也吞掉宿主触发键录制器正在捕获的按键（豆包适配实测踩坑）。
/// 停钩后 HOOK_RUNNING=false，健康看门狗的重装分支被它门控，不会把钩子装回来。
pub fn set_hotkey_hooks_enabled(app: &tauri::AppHandle, enabled: bool) {
    let manager = app.state::<keyboard::KeyboardHookManager>();
    if !enabled {
        manager.stop();
        return;
    }
    let ptt = app.state::<storage::Storage>()
        .get("shortcutPTT", None).as_str().unwrap_or(defaults::SHORTCUT_PTT).to_owned();
    let hf = app.state::<storage::Storage>()
        .get("shortcutHandsFree", None).as_str().unwrap_or(defaults::SHORTCUT_HANDS_FREE).to_owned();
    let ai = app.state::<storage::Storage>()
        .get("shortcutToggleAi", None).as_str().unwrap_or(defaults::SHORTCUT_TOGGLE_AI).to_owned();
    manager.start(app, &ptt, &hf, &ai);
}

pub fn setup(app: &tauri::AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let data = dirs::data_local_dir().ok_or("Local application data directory unavailable")?
        .join("app.soundbridge.windows/sayit");
    // 0.2.5：库损坏时改名保留、换新库启动（上游 Storage::open_or_recover），
    // 不再是 0.2.2 的 Storage::new 直接失败。
    let (storage, storage_recovery) = storage::Storage::open_or_recover(data.join("sayit.db"));
    if let Some(recovery) = storage_recovery {
        notify_storage_recovery(recovery);
    }
    cleanup_retained_files(&storage, &data);
    models::custom::restore(storage.get("localAsr.customModelPath", None).as_str().filter(|s| !s.is_empty()).map(Into::into));
    if let Some(dir) = storage.get("localAsr.modelsDir", None).as_str().filter(|s| !s.is_empty()) {
        models::downloader::set_custom_models_dir(Some(dir.into()));
    }
    let ptt = storage.get("shortcutPTT", None).as_str().unwrap_or(defaults::SHORTCUT_PTT).to_owned();
    let hf = storage.get("shortcutHandsFree", None).as_str().unwrap_or(defaults::SHORTCUT_HANDS_FREE).to_owned();
    let ai = storage.get("shortcutToggleAi", None).as_str().unwrap_or(defaults::SHORTCUT_TOGGLE_AI).to_owned();
    let idle = storage.get("localAsr.unloadIdleMinutes", None).as_u64().unwrap_or(0);
    // 启动预热参数必须在 manage 之前读走（storage 随后 move 进 app）。
    let warmup = (storage.get("workMode", None).as_str() == Some("local")).then(|| {
        (
            storage.get("localAsr.modelId", None).as_str().unwrap_or("sensevoice-small-gguf").to_string(),
            storage.get("localAsr.accelerator", None).as_str().unwrap_or("auto").to_string(),
            // 显卡选择是缓存 key 的一部分，这里传空（自动）而用户设了具体某张卡
            // 的话，预热引擎会在第一次口述时因 key 不符被整个丢掉重载一遍。
            storage.get("localAsr.gpuDevice", None).as_str().unwrap_or("").to_string(),
        )
    });
    app.manage(storage);
    app.manage(window::WindowState::new());
    app.manage(keyboard::KeyboardHookManager::new());
    app.manage(context::ContextDetector::new());
    app.state::<context::ContextDetector>().start_winevent_hook(app);
    if let Some(window) = app.get_webview_window("main") {
        // 首次挂接失败不外传。从 setup 往外是宿主：`?` 会让整个应用在托盘和看门狗建立之前
        // 就退出，自愈逻辑永远没有机会运行。挂不上的窗口交给看门狗按「webview 不可用」处理
        // （上游 prepare_main_window 同样只记日志）。
        if let Err(error) = attach_main_webview_handlers(app, &window) {
            log::warn!("[main-webview] initial WebView2 handlers were not attached: {error}");
        }
    }
    app.state::<keyboard::KeyboardHookManager>().start(app, &ptt, &hf, &ai);
    commands::shortcuts::register_all_global_shortcuts(app, &app.state::<storage::Storage>());
    keyboard::spawn_health_watchdog();
    let overlay_app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        overlay_app.state::<window::WindowState>().prewarm_overlay(&overlay_app);
    });
    // ⚠️ 这里**故意不注册** ggml 计算后端：注册会 dlopen 所有 ggml 模块，
    // ggml-vulkan.dll 一载入就建真实 Vulkan 上下文——云模式用户白占
    // ~36MB 显存且启动阻塞 80~520ms。注册已下沉到 gguf_asr 的懒路径。
    //
    // 本地模式启动预热（0.2.2 起）：别等用户第一次按热键才加载几百 ms~几秒。
    if let Some((model_id, accelerator, gpu_device)) = warmup {
        std::thread::spawn(move || {
            match models::gguf_asr::preload(&model_id, &accelerator, &gpu_device) {
                Ok(()) => log::info!("Startup local model warm-up completed: {}", model_id),
                Err(e) => log::info!("Startup local model warm-up skipped ({}): {}", model_id, e),
            }
        });
    }
    std::thread::spawn(move || {
        models::gguf_asr::spawn_idle_unloader(idle);
    });
    Ok(())
}

/// 主窗的 WebView2 事件处理器（麦克风/摄像头权限、渲染进程崩溃、证书错误）。
/// 上游 0.2.5 的 prepare_main_window 移植（图标部分省略——窗口由宿主创建并自带图标）。
/// pub 以便宿主将来重建主窗后重新挂一遍（上游在重建路径上同样会重跑）。
/// 三个处理器必须挂在**同一次** with_webview 里：上游实测单独再调一次
/// with_webview 时主窗 webview 稳定建不起来（0x80070057，2026-10 复现 5 次）。
pub fn attach_main_webview_handlers(
    app: &tauri::AppHandle,
    main_window: &tauri::WebviewWindow,
) -> Result<(), Box<dyn std::error::Error>> {
    // 新窗口的处理器还没挂：先记「待挂接」，结果由回调或下面的错误分支写入。
    MAIN_WEBVIEW_HANDLERS.store(HANDLERS_PENDING, Ordering::SeqCst);
    // 非 Windows 没有 WebView2；麦克风授权由 wry 的 WKUIDelegate 默认放行，没有什么要挂的。
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, main_window);
        MAIN_WEBVIEW_HANDLERS.store(HANDLERS_ATTACHED, Ordering::SeqCst);
    }
    #[cfg(target_os = "windows")]
    {
        let cert_app = app.clone();
        // 渲染进程退出的回调里要收回页面留下的原生状态，需要 AppHandle；证书回调接管了 cert_app，
        // 所以单独克隆一份。
        let failed_app = app.clone();
        let dispatched = main_window.with_webview(move |webview| {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                COREWEBVIEW2_PERMISSION_KIND_CAMERA,
                COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
                COREWEBVIEW2_PERMISSION_STATE_ALLOW,
            };
            use webview2_com::PermissionRequestedEventHandler;
            unsafe {
                let controller = webview.controller();
                let core = match controller.CoreWebView2() {
                    Ok(core) => core,
                    Err(error) => {
                        // 拿不到核心接口就什么都挂不上。记失败：这种窗口能显示，但渲染进程退出时
                        // 没有人给它重载，看门狗要据此重建。
                        MAIN_WEBVIEW_HANDLERS.store(HANDLERS_FAILED, Ordering::SeqCst);
                        log::warn!("[main-webview] CoreWebView2 is unavailable, so no handlers were attached: {error}");
                        return;
                    }
                };
                // 麦克风/摄像头权限：--auto-accept-camera-and-microphone-capture 只放行采集，
                // 不会把权限置为持久 granted，导致新版 WebView2 隐藏 enumerateDevices 的
                // 设备名与 deviceId。挂 PermissionRequested 显式 Allow。
                {
                    let handler = PermissionRequestedEventHandler::create(Box::new(
                        |_sender, args| {
                            if let Some(args) = args {
                                let mut kind = Default::default();
                                args.PermissionKind(&mut kind)?;
                                if kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE
                                    || kind == COREWEBVIEW2_PERMISSION_KIND_CAMERA
                                {
                                    args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)?;
                                }
                            }
                            Ok(())
                        },
                    ));
                    let mut token = Default::default();
                    if let Err(error) = core.add_PermissionRequested(&handler, &mut token) {
                        log::warn!("WebView2 permission handler: {error}");
                    }
                }
                // 主窗网页进程崩溃后自动重载。录音、连接、插字调度都跑在这个进程里，
                // 它一退出就是「托盘还在、热键全没反应」。只处理「已退出」：
                // 「无响应」只记日志（长任务导出也会短暂无响应，重载会打断用户）。
                // 5 分钟内超过 3 次不再重载（window::main_renderer_reload_allowed）。
                {
                    use webview2_com::Microsoft::Web::WebView2::Win32::{
                        COREWEBVIEW2_PROCESS_FAILED_KIND,
                        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
                        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
                    };
                    use webview2_com::ProcessFailedEventHandler;
                    let handler = ProcessFailedEventHandler::create(Box::new(move |sender, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                        args.ProcessFailedKind(&mut kind)?;
                        if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                            // 页面已经没了：它替用户持有的原生状态（系统输出静音、快捷键录制模式…）
                            // 没有人会归还，重载出来的新页面也不知道它们的存在。先收回，再重载。
                            release_main_page_state(&failed_app);
                            let now = chrono::Utc::now().timestamp_millis();
                            let allowed = window::main_renderer_reload_allowed(now);
                            commands::system::write_log_line(&format!(
                                "[main-webview] renderer process exited; reload={}",
                                allowed
                            ));
                            if allowed {
                                if let Some(sender) = sender {
                                    sender.Reload()?;
                                }
                            }
                        } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE {
                            commands::system::write_log_line("[main-webview] renderer process is unresponsive");
                        } else {
                            commands::system::write_log_line(&format!("[main-webview] process failed kind={:?}", kind));
                        }
                        Ok(())
                    }));
                    let mut token = Default::default();
                    match core.add_ProcessFailed(&handler, &mut token) {
                        // 必需的处理器挂上了，这个窗口才算「有人照看」。权限和证书处理器挂不上只是降级
                        // （上游同样只记日志），不因此重建。
                        Ok(()) => MAIN_WEBVIEW_HANDLERS.store(HANDLERS_ATTACHED, Ordering::SeqCst),
                        Err(error) => {
                            MAIN_WEBVIEW_HANDLERS.store(HANDLERS_FAILED, Ordering::SeqCst);
                            log::warn!("[main-webview] ProcessFailed handler: {error}");
                        }
                    }
                }
                // 证书错误：只对用户自己填的、非官方的 https 服务器放行（自建 + 自签名）。
                // 对 wss:// 同样触发。每次从数据库读当前地址，改地址后不用重启即生效。
                // 挂不上（运行时太旧）就退回"一律严格校验"。
                {
                    use webview2_com::Microsoft::Web::WebView2::Win32::{
                        ICoreWebView2_14,
                        COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW,
                    };
                    use webview2_com::ServerCertificateErrorDetectedEventHandler;
                    use windows_core::{Interface, PWSTR};
                    let core14: ICoreWebView2_14 = match core.cast() {
                        Ok(value) => value,
                        Err(error) => {
                            log::warn!("[cert] ServerCertificateErrorDetected unavailable, self-signed servers will be rejected: {error:?}");
                            return;
                        }
                    };
                    let handler = ServerCertificateErrorDetectedEventHandler::create(Box::new(
                        move |_sender, args| {
                            let Some(args) = args else { return Ok(()) };
                            let mut uri = PWSTR::null();
                            args.RequestUri(&mut uri)?;
                            let request_uri = webview2_com::take_pwstr(uri);
                            let storage: tauri::State<storage::Storage> = cert_app.state();
                            let configured = storage
                                .get(net_policy::BACKEND_BASE_URL_KEY, None)
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            if net_policy::cert_error_allowed(&request_uri, &configured) {
                                args.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW)?;
                                log::info!("[cert] certificate error allowed for the configured server");
                            } else {
                                log::warn!("[cert] certificate error rejected");
                            }
                            Ok(())
                        },
                    ));
                    let mut token = Default::default();
                    if let Err(error) = core14.add_ServerCertificateErrorDetected(&handler, &mut token) {
                        log::warn!("[cert] handler attach failed: {error:?}");
                    }
                }
            }
        });
        if let Err(error) = dispatched {
            // 回调根本没被派发出去：窗口在，但没有人照看它。
            MAIN_WEBVIEW_HANDLERS.store(HANDLERS_FAILED, Ordering::SeqCst);
            return Err(error.into());
        }
    }
    Ok(())
}

// ── 主窗生命周期 ─────────────────────────────────────────────────────────────
// 主窗的创建、显示、隐藏归宿主（src-tauri），这里只提供上游 window 模块的统一入口，
// 以及"主窗 webview 建不起来就重建一次"的看门狗。宿主的配合要求见各函数注释。

/// 主窗 WebView2 处理器的挂接状态，按进程记（主窗只有一个）。
/// 窗口在、还能查询，不等于它有人照看：处理器没挂上的窗口，渲染进程退出时不会有人给它重载。
static MAIN_WEBVIEW_HANDLERS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(HANDLERS_PENDING);
/// 回调还没跑到（窗口刚建，或者 webview 建不出来、回调永远不会跑）。
const HANDLERS_PENDING: u8 = 0;
/// 必需的处理器（渲染进程退出 → 重载）已挂上。
const HANDLERS_ATTACHED: u8 = 1;
/// 派发失败，或者回调里拿不到 WebView2 核心接口、必需的处理器注册失败。
const HANDLERS_FAILED: u8 = 2;

/// 主窗页面的代次。页面每次不再可信（渲染进程退出、窗口即将被重建）时加一。
/// 原生流式会话的 open 要等网络；等完、往进程级状态里提交之前对一下这个代次，
/// 属于旧页面的连接就不提交（见各 providers 的 `*_open`）。
static MAIN_PAGE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn main_page_epoch() -> u64 {
    MAIN_PAGE_EPOCH.load(Ordering::SeqCst)
}

/// 看门狗一次检查看到的 主窗 状况。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainWindowHealth {
    /// 窗口在，必需的处理器也挂上了。
    Healthy,
    /// 窗口在、能查询，但处理器还没挂完。不算坏，但也不能永远等。
    NotReadyYet,
    /// 窗口没了、查询报错，或者处理器明确挂不上。
    Broken,
}

fn main_window_health(app: &tauri::AppHandle) -> MainWindowHealth {
    let present = match app.get_webview_window("main") {
        // 正常窗口这里一定拿得到；建失败的那种是 Err
        Some(window) => window.is_visible().is_ok(),
        None => false,
    };
    health_from(present, MAIN_WEBVIEW_HANDLERS.load(Ordering::SeqCst))
}

fn health_from(window_usable: bool, handlers: u8) -> MainWindowHealth {
    if !window_usable || handlers == HANDLERS_FAILED {
        MainWindowHealth::Broken
    } else if handlers == HANDLERS_ATTACHED {
        MainWindowHealth::Healthy
    } else {
        MainWindowHealth::NotReadyYet
    }
}

/// 主窗显示的统一入口（宿主的单实例 / 托盘打开路径调用）：
/// 恢复内存目标 → show → 解除最小化 → 抢焦点。
/// 只 `show()` 不解除最小化的话，最小化的窗口会一直停在屏幕外，看起来像"点了没反应"。
pub fn show_main_window(window: &tauri::WebviewWindow) {
    window::show_main_window(window);
}

/// 主窗藏到托盘的统一入口（宿主的"关闭转隐藏"调用）：
/// hide 之后告诉 WebView2「内存可以少用」——只是内存目标，不暂停 JS，
/// 跑在主窗里的录音和 WebSocket 照常工作。
pub fn hide_main_window(window: &tauri::Window) {
    window::hide_main_window(window);
}

/// 主窗页面不再可信时（渲染进程退出、窗口即将被重建），收回它替用户持有的原生状态。
///
/// 这些状态的「归还」本来就跑在页面自己的 JS 里：系统输出静音要等录音结束才恢复，
/// 快捷键录制模式要等录完才退出。页面没了，那段 JS 不会再跑——于是系统一直静音，
/// PTT / 免提单键一直被放行，直到用户下次恰好再走一遍同样的流程。
/// Esc 接管与卡片热键有 TTL 兜底，但立刻解除好过让用户等它过期。
///
/// 幂等：正常路径上这些调用本来就会发生，没有可归还的东西时它们什么也不做。
///
/// 调用方负责把它和「让旧页面消失」放在同一次主线程调度里（见看门狗）：收回之后旧页面若还活着，
/// 它仍能重新设置静音、接管热键、重开悬浮窗。
fn release_main_page_state(app: &tauri::AppHandle) {
    // 先让旧页面过期。它发出去、还在等网络的原生流式会话 open，等完会对一下这个代次，
    // 发现自己属于旧页面就不再提交。
    let expired_epoch = MAIN_PAGE_EPOCH.fetch_add(1, Ordering::SeqCst);
    // 原生流式 ASR 会话各持有一条 WebSocket 和一个后台读任务，本来由页面的 close 命令收掉；
    // 页面没了就没人收。尽力而为，不等它们完成，不拖慢恢复。（句柄直接丢弃。）
    drop(tauri::async_runtime::spawn(async move {
        tokio::join!(
            providers::asr_doubao_realtime::close_through_page(expired_epoch),
            providers::asr_openai_realtime::close_through_page(expired_epoch),
            providers::asr_qwen_audio_stream::close_through_page(expired_epoch),
            providers::asr_gemini_live::close_through_page(expired_epoch),
            providers::asr_qwen_realtime::close_through_page(expired_epoch),
        );
    }));
    let restored = commands::audio_mute::restore_system_output();
    log::info!("[main-webview] page state released: system output restore={restored:?}");
    if let Err(error) = keyboard::set_escape_action_mode("off", 0) {
        log::warn!("[main-webview] could not clear the Escape takeover: {error}");
    }
    if let Err(error) = keyboard::set_card_hotkeys(&[], 0) {
        log::warn!("[main-webview] could not clear the card hotkeys: {error}");
    }
    // 录制模式下全局组合键是注销掉的，所以「退出录制」同时要把它们注册回来。
    if keyboard::shortcut_capture_active() {
        commands::shortcuts::end_shortcut_capture(app.clone(), app.state::<storage::Storage>());
        log::info!("[main-webview] page state released: left shortcut capture");
    }
    // 悬浮窗是独立窗口，不随主窗页面一起消失。控制它的页面没了，旧的录音 / 处理中 / 失败卡
    // 会一直挂在屏幕上，而且它登记的卡片热键刚被收回，用户连 Esc 和 ✕ 都用不了。
    app.state::<window::WindowState>().hide_overlay(app);
}

/// 看门狗一次检查后要做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogAction {
    /// 主窗有人照看，看门狗退出。
    Stop,
    /// 还说不准，过一会儿再查。
    Wait,
    /// 收回旧页面的状态、销毁、重建。
    Recreate,
    /// 重建过一次还是不行，请用户重启。
    Notify,
}

/// 「说不准」最多等这么多次：每次检查间隔 5 秒，也就是回调最多等 15 秒。
const PENDING_CHECK_LIMIT: u32 = 2;

/// 看门狗的决定，纯粹从输入算出来（便于测试）：`health` 是 `None` 表示主线程 5 秒内没有答上来。
fn watchdog_action(health: Option<MainWindowHealth>, pending_checks: u32, recreated: bool) -> WatchdogAction {
    match health {
        Some(MainWindowHealth::Healthy) => WatchdogAction::Stop,
        // 回调还没跑到，或者主线程太忙没答上来：都不算坏，但也不能永远等。
        Some(MainWindowHealth::NotReadyYet) | None if pending_checks < PENDING_CHECK_LIMIT => WatchdogAction::Wait,
        _ if recreated => WatchdogAction::Notify,
        _ => WatchdogAction::Recreate,
    }
}

/// 在主线程上查一次主窗状况；主线程 5 秒内没答上来就是 `None`。
fn main_window_health_on_main_thread(app: &tauri::AppHandle) -> Option<MainWindowHealth> {
    let (tx, rx) = std::sync::mpsc::channel();
    let check_app = app.clone();
    // 主线程上直接调用时 Tauri 会立即执行这个闭包（不排队），所以看门狗的两次主线程调度都在主线程发起也不会卡住。
    let _ = app.run_on_main_thread(move || {
        let _ = tx.send(main_window_health(&check_app));
    });
    rx.recv_timeout(std::time::Duration::from_secs(5)).ok()
}

/// 主窗 webview 建不起来时（`failed to create webview ... 0x80070057`），窗口对象没了，
/// 托盘还在，但录音、连接全在主窗网页里 —— 用户看到的是「热键没反应」，没有任何提示。
///
/// 启动 5 秒后查一次，坏了就按宿主 tauri.conf.json 里的 main 窗口配置重建一次；
/// 重建后还坏就弹窗请用户重启。（上游 0.2.3 的 spawn_main_window_watchdog。）
///
/// 「坏了」有三种（见 `MainWindowHealth`）：窗口没了或查询报错；窗口在但 WebView2 处理器
/// 挂不上——那种窗口能显示，可渲染进程退出时没人给它重载；处理器迟迟挂不上（回调一直没跑到）。
/// 最后一种先等一等再下结论，详见 `watchdog_action`。
///
/// 宿主侧的配合：关闭转隐藏之类的窗口事件必须用 `Builder::on_window_event`
/// （全局回调，按 label 判断），不能绑在窗口实例上 —— 否则重建后旧监听随旧窗口一起没了。
pub fn spawn_main_window_watchdog(app: tauri::AppHandle) {
    std::thread::spawn(move || {
        // 只在开发版：设了这个环境变量就在启动后故意毁掉主窗，用来验证重建（真故障没法稳定复现）。
        if cfg!(debug_assertions) && std::env::var_os("SAYIT_DEBUG_BREAK_MAIN_WINDOW").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let break_app = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(window) = break_app.get_webview_window("main") {
                    commands::system::write_log_line(
                        "[main-webview] debug: destroying the main window to test recovery",
                    );
                    let _ = window.destroy();
                }
            });
        }
        let mut pending_checks = 0u32;
        let mut recreated = false;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            match watchdog_action(main_window_health_on_main_thread(&app), pending_checks, recreated) {
                WatchdogAction::Stop => return,
                WatchdogAction::Wait => pending_checks += 1,
                WatchdogAction::Notify => {
                    commands::system::write_log_line(
                        "[main-webview] main window is still unavailable after recreating; asking the user to restart",
                    );
                    notify_main_window_unavailable();
                    return;
                }
                WatchdogAction::Recreate => {
                    commands::system::write_log_line(
                        "[main-webview] main window is unavailable (missing, or its WebView2 handlers did not attach); recreating it",
                    );
                    // 收回旧页面留下的原生状态和销毁旧窗口放在**同一次**主线程调度里，中间不留空档：
                    // 分成两步的话，旧页面能在两者之间重新设置静音、接管热键、重开悬浮窗。
                    let destroy_app = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        release_main_page_state(&destroy_app);
                        if let Some(window) = destroy_app.get_webview_window("main") {
                            let _ = window.destroy();
                        }
                    });
                    // 等旧窗口的标签真正释放，否则同名重建会报「label already exists」
                    std::thread::sleep(std::time::Duration::from_millis(800));
                    let build_app = app.clone();
                    let _ = app.run_on_main_thread(move || recreate_main_window(&build_app));
                    recreated = true;
                    pending_checks = 0;
                }
            }
        }
    });
}

/// 按宿主配置重建主窗，再挂一遍 WebView2 事件处理器。宿主启动即显示主窗，所以重建后直接显示。
fn recreate_main_window(app: &tauri::AppHandle) {
    // 旧窗口已经没了，它那一轮的挂接结果作废。
    MAIN_WEBVIEW_HANDLERS.store(HANDLERS_PENDING, Ordering::SeqCst);
    let Some(config) = app.config().app.windows.iter().find(|w| w.label == "main").cloned() else {
        MAIN_WEBVIEW_HANDLERS.store(HANDLERS_FAILED, Ordering::SeqCst);
        commands::system::write_log_line("[main-webview] no main window in the app config; cannot recreate");
        return;
    };
    let built = tauri::WebviewWindowBuilder::from_config(app, &config).and_then(|builder| builder.build());
    let window = match built {
        Ok(window) => window,
        Err(error) => {
            // 记失败而不是留在「待挂接」：窗口没建出来，下一次检查就该直接按坏处理。
            MAIN_WEBVIEW_HANDLERS.store(HANDLERS_FAILED, Ordering::SeqCst);
            commands::system::write_log_line(&format!("[main-webview] failed to recreate the main window: {error}"));
            return;
        }
    };
    if let Err(error) = attach_main_webview_handlers(app, &window) {
        commands::system::write_log_line(&format!(
            "[main-webview] recreated window: WebView2 handlers were not attached: {error}"
        ));
    }
    window::show_main_window(&window);
    // 挂接结果以状态为准：回调可能还没跑到，也可能已经在里面记了失败。
    let attached = match MAIN_WEBVIEW_HANDLERS.load(Ordering::SeqCst) {
        HANDLERS_ATTACHED => "WebView2 handlers attached",
        HANDLERS_FAILED => "WebView2 handlers NOT attached",
        _ => "WebView2 handlers pending",
    };
    commands::system::write_log_line(&format!("[main-webview] main window recreated; {attached}"));
}

/// 重建之后主窗仍然不可用：弹系统对话框请用户重启。独立线程，不阻塞。
fn notify_main_window_unavailable() {
    let zh = matches!(locale::system_ui_lang(), locale::Lang::ZhCn);
    let text = if zh {
        "声枢的主界面没能启动，语音输入暂时不可用。\n\n请从托盘图标右键退出声枢，再重新打开。如果反复出现，请在设置里提交诊断。"
    } else {
        "VoiceHub's main window failed to start, so voice input is unavailable for now.\n\nPlease quit VoiceHub from the tray icon and open it again. If this keeps happening, send a diagnostics report from Settings."
    };
    #[cfg(target_os = "windows")]
    std::thread::spawn(move || {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND};
        unsafe {
            MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("VoiceHub"), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND);
        }
    });
    #[cfg(not(target_os = "windows"))]
    let _ = text;
}

/// 本地库打不开、已换一种方式启动时告诉用户。独立线程弹系统对话框，不挡启动。
///
/// 措辞跟着实际情况走：文件没动过、文件已保留、文件被拆在两处、没能在原路径建库，对用户来说是
/// 四件不同的事。这里只说「没有移动或改名任何文件」——弹窗之前初始化已经可能写过盘
/// （建文件、切 WAL、跑迁移），「一个字节都没动」说不出口。每一种成因各一支，不留兜底分支。
fn notify_storage_recovery(recovery: storage::StorageRecovery) {
    use storage::{InMemoryCause, StorageRecovery};
    let zh = matches!(locale::system_ui_lang(), locale::Lang::ZhCn);
    let (line, text) = match &recovery {
        StorageRecovery::MovedAside { backup, error } => {
            let line = format!("[storage] recovered: moved the damaged database to {} error={}", backup.display(), error);
            let text = if zh {
                format!("声枢内嵌引擎的本地数据文件损坏，无法读取。\n\n已用全新的数据启动，设置和历史记录暂时为空。\n原文件已保留在：\n{}\n\n如需找回，请把这个文件发给开发者。", backup.display())
            } else {
                format!("The embedded engine's local data file is damaged and could not be read.\n\nIt has started with fresh data, so settings and history are empty for now.\nThe original file was kept at:\n{}\n\nSend this file to the developer if you need it recovered.", backup.display())
            };
            (line, text)
        }
        StorageRecovery::InMemory { error, cause } => {
            let temporary = if zh {
                "本次使用临时数据运行，退出后不会保存任何修改。"
            } else {
                "This session runs on temporary data, and nothing you change will be saved after you quit."
            };
            let (line, text) = match cause {
                InMemoryCause::Unavailable { moved_wal } => {
                    let files = moved_wal.as_ref().map_or_else(|| {
                        if zh { "本次没有移动或改名任何文件。".into() }
                        else { "No file was moved or renamed in this run.".into() }
                    }, |wal| {
                        if zh {
                            format!("主数据文件不在，遗留的日志文件已独立保存在：\n{}", wal.display())
                        } else {
                            format!("The main data file was missing. Its remaining write-ahead log was kept separately at:\n{}", wal.display())
                        }
                    });
                    (
                        format!("[storage] the database cannot be opened right now; running on an in-memory database error={error}"),
                        if zh {
                            format!("声枢内嵌引擎的本地数据文件此刻无法打开（可能正被其他程序占用，或没有写入权限、磁盘已满）。\n\n{files}\n\n{temporary}\n\n关闭占用它的程序或释放磁盘空间后，重新打开声枢。")
                        } else {
                            format!("The embedded engine's local data file cannot be opened right now (another program may be using it, or the disk is full or not writable).\n\n{files}\n\n{temporary}\n\nClose the program using it or free disk space, then open VoiceHub again.")
                        },
                    )
                }
                InMemoryCause::DamagedNotMoved => (
                    format!("[storage] the damaged database could not be moved aside; no file is away from its place; running on an in-memory database error={error}"),
                    if zh {
                        format!("声枢内嵌引擎的本地数据文件损坏，而且无法移走（可能正被其他程序占用）。\n\n没有文件离开原来的位置。{temporary}\n\n关闭占用它的程序后重新打开声枢，会自动换用新的数据文件，原文件将被保留。")
                    } else {
                        format!("The embedded engine's local data file is damaged and could not be moved aside (another program may be using it).\n\nNo file has left its place. {temporary}\n\nClose the program using it, then open VoiceHub again: it will start a new data file and keep the original one.")
                    },
                ),
                InMemoryCause::FreshDatabaseFailed { backup } => (
                    format!("[storage] running on an in-memory database error={error} kept_at={}", backup.display()),
                    if zh {
                        format!("声枢内嵌引擎的本地数据文件损坏，原文件已保留在：\n{}\n\n但没能创建新的数据文件（磁盘已满或没有写入权限）。{temporary}", backup.display())
                    } else {
                        format!("The embedded engine's local data file is damaged. The original file was kept at:\n{}\n\nA fresh data file could not be created (the disk may be full or not writable). {temporary}", backup.display())
                    },
                ),
                InMemoryCause::Split { backup, wal } => (
                    format!("[storage] the damaged database and its write-ahead log are in two places: database={} write-ahead_log={}; running on an in-memory database error={error}", backup.display(), wal.display()),
                    if zh {
                        format!("声枢内嵌引擎的本地数据文件损坏。移动它时只成功了一半：\n\n主数据文件在：\n{}\n它的日志文件还在：\n{}\n\n两个文件合起来才是完整的数据，请都保留好。{temporary}下次打开声枢时，会把日志文件挪到主数据文件旁边。", backup.display(), wal.display())
                    } else {
                        format!("The embedded engine's local data file is damaged, and moving it only half worked:\n\nThe main data file is at:\n{}\nIts write-ahead log is still at:\n{}\n\nTogether they are the complete data; keep both. {temporary}The next time VoiceHub starts, the log file is moved next to the main data file.", backup.display(), wal.display())
                    },
                ),
                InMemoryCause::RecoveryNotFinalized { backup } => (
                    format!("[storage] could not finish database recovery at {}; running on an in-memory database error={error}", backup.display()),
                    if zh {
                        format!("声枢未能完成本地数据恢复。原数据文件保留在恢复目录中：\n{}\n\n{temporary}\n\n重新打开声枢后会重试。", backup.display())
                    } else {
                        format!("VoiceHub could not finish local data recovery. The original database remains in the recovery directory:\n{}\n\n{temporary}\n\nVoiceHub will retry the next time it starts.", backup.display())
                    },
                ),
                InMemoryCause::StrandedWal { wal } => (
                    format!("[storage] the database file is missing and its write-ahead log {} cannot be moved away; no database was created beside it; running on an in-memory database", wal.display()),
                    if zh {
                        format!("声枢内嵌引擎的主数据文件不在了，它的日志文件还在：\n{}\n\n日志文件此刻挪不开。为了不弄坏数据，这次没有创建新的数据文件。{temporary}\n\n关闭占用它的程序后重新打开声枢。", wal.display())
                    } else {
                        format!("The embedded engine's main data file is missing while its write-ahead log is still here:\n{}\n\nThe log file cannot be moved right now, so no new data file was created beside it. {temporary}\n\nClose the program using it, then open VoiceHub again.", wal.display())
                    },
                ),
            };
            (line, text)
        }
    };
    commands::system::write_log_line(&line);
    #[cfg(target_os = "windows")]
    std::thread::spawn(move || {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND};
        unsafe {
            MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("VoiceHub"), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND);
        }
    });
    #[cfg(not(target_os = "windows"))]
    let _ = text;
}

/// A bundled voice workspace must never install the standalone SayIt executable.
pub fn is_standalone_update_command(name: &str) -> bool {
    matches!(name, "download_update" | "install_downloaded_update" | "verify_update_package")
}

/// 托盘里切换 AI 整理（宿主 main-tray 菜单项调用）：
/// 0.2.5 起 commands::tray 的公开面是 set_tray_ai_enabled（只同步勾选），
/// 落库 + 通知主窗的逻辑在 toggle_ai_enabled，这里转发过去。
pub fn toggle_ai(app: &tauri::AppHandle) -> Result<bool, String> {
    commands::tray::toggle_ai_enabled(app, &app.state::<storage::Storage>())
}

fn cleanup_retained_files(storage: &storage::Storage, data: &std::path::Path) {
    if !storage.is_persistent() {
        return;
    }
    for (folder, key, default) in [("audio", "audioRetentionDays", -1), ("logs", "logRetentionDays", 30)] {
        let days = storage.get(key, None).as_i64().unwrap_or(default);
        if days < 0 || (folder == "logs" && days == 0) { continue; }
        let cutoff = std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs((days as u64).saturating_mul(86400)));
        let Some(cutoff) = cutoff else { continue };
        let Ok(entries) = std::fs::read_dir(data.join(folder)) else { continue };
        for entry in entries.flatten() {
            if entry.file_name() == "sayit.log" { continue; }
            if entry.file_type().is_ok_and(|kind| kind.is_file()) &&
                entry.metadata().and_then(|meta| meta.modified()).is_ok_and(|time| time < cutoff) {
                if let Err(error) = std::fs::remove_file(entry.path()) { log::warn!("Retention cleanup failed: {error}"); }
            }
        }
    }
}

#[cfg(test)]
mod main_window_tests {
    use super::*;

    /// 只有生产代码：测试模块自己的字符串字面量不算在源码里。
    fn production_source() -> &'static str {
        include_str!("lib.rs").split_once("mod main_window_tests").expect("the test module").0
    }

    /// 窗口在、能查询，不等于有人照看它：处理器没挂上的窗口，渲染进程退出时不会有人重载。
    #[test]
    fn a_window_without_its_handlers_is_not_reported_healthy() {
        assert_eq!(health_from(true, HANDLERS_ATTACHED), MainWindowHealth::Healthy);
        assert_eq!(health_from(true, HANDLERS_FAILED), MainWindowHealth::Broken);
        assert_eq!(health_from(true, HANDLERS_PENDING), MainWindowHealth::NotReadyYet);
        // 窗口本身没了或查询报错：处理器状态无关紧要。
        for handlers in [HANDLERS_PENDING, HANDLERS_ATTACHED, HANDLERS_FAILED] {
            assert_eq!(health_from(false, handlers), MainWindowHealth::Broken);
        }
    }

    /// 待挂接不是坏，但不能永远等；重建过一次还不行就只剩提示用户。
    #[test]
    fn the_watchdog_waits_for_pending_handlers_but_not_forever() {
        let pending = Some(MainWindowHealth::NotReadyYet);
        assert_eq!(watchdog_action(pending, 0, false), WatchdogAction::Wait);
        assert_eq!(watchdog_action(pending, PENDING_CHECK_LIMIT - 1, false), WatchdogAction::Wait);
        assert_eq!(watchdog_action(pending, PENDING_CHECK_LIMIT, false), WatchdogAction::Recreate);
        assert_eq!(watchdog_action(pending, PENDING_CHECK_LIMIT, true), WatchdogAction::Notify);
        // 重建之后重新计数：新窗口有自己的挂接过程要走完。
        assert_eq!(watchdog_action(pending, 0, true), WatchdogAction::Wait);
    }

    /// 明确坏了不等待；主线程没答上来按「说不准」处理，而不是当成健康。
    #[test]
    fn a_broken_window_is_recreated_at_once_and_a_silent_main_thread_is_not_healthy() {
        assert_eq!(watchdog_action(Some(MainWindowHealth::Broken), 0, false), WatchdogAction::Recreate);
        assert_eq!(watchdog_action(Some(MainWindowHealth::Broken), 0, true), WatchdogAction::Notify);
        assert_eq!(watchdog_action(None, 0, false), WatchdogAction::Wait);
        assert_eq!(watchdog_action(None, PENDING_CHECK_LIMIT, false), WatchdogAction::Recreate);
        assert_eq!(watchdog_action(None, PENDING_CHECK_LIMIT, true), WatchdogAction::Notify);
        assert_eq!(watchdog_action(Some(MainWindowHealth::Healthy), PENDING_CHECK_LIMIT, true), WatchdogAction::Stop);
    }

    /// 结构性检查：收回页面状态的第一件事是让旧页面过期，排在关会话、恢复静音、收悬浮窗之前。
    /// 没有窗口可用的单测里造不出这些原生状态，所以直接读自己的源码。
    #[test]
    fn releasing_the_page_invalidates_it_before_anything_else() {
        let source = production_source();
        let body = source
            .split_once("fn release_main_page_state(app: &tauri::AppHandle) {")
            .expect("release_main_page_state")
            .1;
        let bump = body.find("MAIN_PAGE_EPOCH.fetch_add(1, Ordering::SeqCst);").expect("the epoch bump");
        for later in [
            "asr_doubao_realtime::close_through_page(expired_epoch)",
            "asr_qwen_realtime::close_through_page(expired_epoch)",
            "restore_system_output()",
            "set_escape_action_mode(\"off\", 0)",
            "set_card_hotkeys(&[], 0)",
            "hide_overlay(app)",
        ] {
            let at = body.find(later).unwrap_or_else(|| panic!("{later} is gone"));
            assert!(bump < at, "{later} must come after the epoch bump");
        }
    }

    /// 结构性检查：看门狗把「收回旧页面的状态」和「销毁旧窗口」放在同一次主线程调度里，
    /// 而且不再在别处单独收回一次。
    #[test]
    fn the_watchdog_releases_the_page_in_the_same_main_thread_task_that_destroys_it() {
        let source = production_source();
        let destroy_app = source.split_once("let destroy_app = app.clone();").expect("the destroy task").1;
        let task = destroy_app.split_once("let build_app = app.clone();").expect("the recreate task").0;
        let release = task.find("release_main_page_state(&destroy_app);").expect("release inside the destroy task");
        let destroy = task.find("window.destroy();").expect("destroy");
        assert!(release < destroy, "the page is released before its window is destroyed");
        assert_eq!(
            source.matches("release_main_page_state(&").count(),
            2,
            "exactly two call sites: the renderer-exit callback and the watchdog's destroy task"
        );
    }

    /// 结构性检查：五个原生流式会话的 open 都是「记下页面代次 → 等网络 → 再对一次代次 → 提交」。
    /// 对代次挪到等网络之前就什么都保护不了；这些连接要真实的服务端才建得起来，所以读源码。
    #[test]
    fn every_streaming_open_rechecks_the_page_epoch_after_the_wait_and_before_the_commit() {
        const CAPTURE: &str = "let epoch = crate::main_page_epoch();";
        const CHECK: &str = "let Some(mut owner) = PAGE_SESSION.lock_current(epoch, &crate::MAIN_PAGE_EPOCH).await else {";
        for (name, source, open, first_commit) in [
            ("doubao", include_str!("providers/asr_doubao_realtime.rs"), "pub async fn doubao_stream_open(", "*STATE.lock().await = SessionState::default();"),
            ("openai", include_str!("providers/asr_openai_realtime.rs"), "pub async fn openai_live_open(", "*STATE.lock().await = Transcript::default();"),
            ("gemini", include_str!("providers/asr_gemini_live.rs"), "pub async fn gemini_live_open(", "*STATE.lock().await = Transcript::default();"),
            ("qwen_audio", include_str!("providers/asr_qwen_audio_stream.rs"), "pub async fn qwen_audio_stream_open(", "*STATE.lock().await = Transcript::default();"),
            ("qwen_realtime", include_str!("providers/asr_qwen_realtime.rs"), "pub async fn qwen_stream_open(", "let (sink, stream) = ws.split();"),
        ] {
            let start = source.find(open).unwrap_or_else(|| panic!("{name} lost {open}"));
            let end = source[start + 1..].find("pub async fn ").map_or(source.len(), |next| start + 1 + next);
            let body = &source[start..end];
            let capture = body.find(CAPTURE).unwrap_or_else(|| panic!("{name}: open does not record the page epoch"));
            assert!(!body[..capture].contains(".await"), "{name}: capture the epoch before any await");
            let check = body[capture..].find(CHECK).unwrap_or_else(|| panic!("{name}: open never re-checks the page epoch")) + capture;
            let commit = body.find(first_commit).unwrap_or_else(|| panic!("{name} lost {first_commit}"));
            assert!(capture < check && check < commit, "{name}: record the epoch, wait, re-check it, then commit");
            let after_cleanup = body.find("close_through_page(epoch).await;").unwrap() + "close_through_page(epoch).await;".len();
            assert!(after_cleanup < check && body[after_cleanup..check].contains(".await"), "{name}: the re-check must come after the network wait");
            assert!(body[commit..].contains("*owner = Some(epoch);"), "{name}: register the owner under the publication lock");
            assert!(
                body[check + CHECK.len()..].trim_start().starts_with("let _ = ws.close(None).await;"),
                "{name}: an open from a dead page must close its connection instead of committing it"
            );
        }
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;
    use std::{fs, time::{Duration, SystemTime}};

    #[test]
    fn unavailable_storage_preserves_files_until_the_real_retention_can_be_read() {
        let data = std::env::temp_dir().join(format!("voicehub-retention-{}", uuid::Uuid::new_v4()));
        let logs = data.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let old_log = logs.join("sayit.1.log");
        fs::File::create(&old_log).unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(45 * 86_400)).unwrap();
        let db_path = data.join("sayit.db");
        fs::create_dir(&db_path).unwrap();

        let (temporary, _) = storage::Storage::open_or_recover(db_path.clone());
        assert!(!temporary.is_persistent());
        cleanup_retained_files(&temporary, &data);
        assert!(old_log.is_file());

        fs::remove_dir(&db_path).unwrap();
        let (persistent, _) = storage::Storage::open_or_recover(db_path);
        persistent.set("logRetentionDays", &serde_json::json!(90)).unwrap();
        cleanup_retained_files(&persistent, &data);
        assert!(old_log.is_file());
        persistent.set("logRetentionDays", &serde_json::json!(30)).unwrap();
        cleanup_retained_files(&persistent, &data);
        assert!(!old_log.is_file());

        drop(persistent);
        fs::remove_dir_all(data).unwrap();
    }
}
