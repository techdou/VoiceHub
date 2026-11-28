//! 桥接编排器：BLE / HID / 音频 / Provider / 统计 全链路调度。
//!
//! 事件拓扑：
//! - HID 线程 → InternalEvent::Hid → usage 差分 → 手势识别 → 动作分发
//! - BLE 工作线程 → InternalEvent::Ble → 语音管线（音频泵 + Provider 触发）
//! - 电源线程 → InternalEvent::Power → 唤醒重连
//! - 手势 tick 线程（15ms）→ 单击窗口/长按判定推进
//! 可变共享状态集中在 `BridgeInner`（单把互斥锁；事件频率下无争用压力），
//! UI 状态经 `EventSink`（生产环境是 Tauri 的 emit）推给前端。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::{AppHandle, Emitter};

use voicehub_core::actions::ButtonAction;
use voicehub_core::buttons::RemoteButton;
use voicehub_core::gesture::{Gesture, GestureRecognizer};
use voicehub_core::provider::ProviderTrigger;
use voicehub_core::settings::{AppSettings, VoiceKeyTriggerMode, VoiceSessionRecord};
use voicehub_core::statistics::{UsageEvent, UsageStatistics};

use crate::store::Store;
use voicehub_windows::audio::AudioRuntime;
use voicehub_windows::ble::{BleEvent, BleRuntime};
use voicehub_windows::key_gate;
use voicehub_windows::raw_input::{spawn_hid_monitor, HidEvent, HidInput, UsageTracker};

enum InternalEvent {
    Hid(HidInput),
    Ble(BleEvent),
    Power(voicehub_windows::power::PowerEvent),
    /// 手势 tick（驱动单击窗口/长按判定）。
    Tick,
}

#[derive(Debug, Clone, serde::Serialize)]
// 前端按 PascalCase 判别（types.ts / App.vue / 各页面 switch），
// camelCase 会把 tag 转成 "bleState" 导致事件永远匹配不上——勿改。
#[serde(rename_all = "PascalCase", tag = "type")]
pub enum UiEvent {
    BleState { snapshot: voicehub_windows::ble::BleSnapshot },
    VoiceState { recording: bool, level: f32 },
    Battery { percent: u8 },
    ActionReceipt { button: String, gesture: String, action: String, ok: bool },
    /// 物理按键按下 / 释放沿（画布实时高亮）。
    ButtonActivity { button: String, pressed: bool },
    AudioEndpointChanged { name: String },
}

struct BridgeInner {
    settings: AppSettings,
    /// 最近一次通过设备校验的遥控器 HID 路径——key_gate 吞掉的 tracked 键
    /// 边沿要用它重新进入 into_events_for 的设备校验（LL 吞键会阻断同一
    /// 事件的 Raw Input 投递，主链路此时收不到）。
    last_remote_kb_path: String,
    statistics: UsageStatistics,
    gesture: GestureRecognizer,
    usage_tracker: UsageTracker,
    /// push-to-talk 直通键的按住态：释放沿据此注入 release。
    hold_active: std::collections::HashSet<RemoteButton>,
}

/// Bridge 向外发事件的出口。抽成接口是为了让状态机能脱离 Tauri 和设备来测
/// （见 `remote_voice_tests`）：生产环境是 [`AppSink`]，测试里换成记录器。
trait EventSink: Send + Sync {
    fn emit(&self, event: &str, payload: serde_json::Value);
}

struct AppSink(AppHandle);

impl EventSink for AppSink {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        let _ = self.0.emit(event, payload);
    }
}

pub struct Bridge {
    inner: Mutex<BridgeInner>,
    pub store: Arc<Store>,
    /// Tauri 句柄，只给刷新托盘、开机自启、引擎快捷键钩子这三件事用；发事件一律走 `sink`。
    /// 测试里没有 Tauri，所以是 `None`——那三条路径测试不走。
    app: Option<AppHandle>,
    sink: Arc<dyn EventSink>,
    pub ble: BleRuntime,
    pub audio: AudioRuntime,
    voice_generation: AtomicU64,
    voice_started_at_ms: AtomicU64,
    voice_active: AtomicBool,
    voice_finishing: AtomicBool,
    voice_lifecycle: Mutex<()>,
    level_packet_count: AtomicU64,
    /// key-gate 自愈计数（每 64 tick ≈ 1s 自检一次钩子存活）。
    gate_check_tick: AtomicU64,
    pub remote_voice: Mutex<crate::remote_voice::RemoteVoice>,
    voice_provider: Mutex<Option<(u8, voicehub_core::provider::ProviderConfig)>>,
    /// dispatcher 通道的发送端副本：key_gate 边沿 sink（钩子线程）用它把
    /// 吞掉的 tracked 键边沿无阻塞转发进主分发线程。
    dispatcher_tx: Mutex<Option<std::sync::mpsc::Sender<InternalEvent>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Bridge {
    /// 只组装状态，不起监视线程、不碰设备：`start` 走这里，测试也走这里。
    fn assemble(
        app: Option<AppHandle>,
        sink: Arc<dyn EventSink>,
        store: Arc<Store>,
        settings: AppSettings,
        ble: BleRuntime,
        audio: AudioRuntime,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(BridgeInner {
                settings,
                last_remote_kb_path: String::new(),
                statistics: store.load_statistics(),
                gesture: GestureRecognizer::new(),
                usage_tracker: UsageTracker::default(),
                hold_active: Default::default(),
            }),
            store,
            app,
            sink,
            ble,
            audio,
            voice_generation: AtomicU64::new(0),
            voice_started_at_ms: AtomicU64::new(0),
            voice_active: AtomicBool::new(false),
            voice_finishing: AtomicBool::new(false),
            voice_lifecycle: Mutex::new(()),
            level_packet_count: AtomicU64::new(0),
            gate_check_tick: AtomicU64::new(0),
            remote_voice: Mutex::new(Default::default()),
            voice_provider: Mutex::new(None),
            dispatcher_tx: Mutex::new(None),
        })
    }

    pub fn start(app: AppHandle, store: Arc<Store>, settings: AppSettings) -> Arc<Self> {
        let (tx, rx) = channel::<InternalEvent>();

        // BLE 事件转发。
        let (ble_tx, ble_rx) = channel::<BleEvent>();
        {
            let forward = tx.clone();
            std::thread::Builder::new()
                .name("vh-ble-forward".into())
                .spawn(move || {
                    while let Ok(event) = ble_rx.recv() {
                        let _ = forward.send(InternalEvent::Ble(event));
                    }
                })
                .expect("spawn ble forward");
        }
        let ble_runtime = BleRuntime::new(ble_tx);
        let audio_runtime = AudioRuntime::new();

        let bridge = Self::assemble(
            Some(app.clone()),
            Arc::new(AppSink(app)),
            store,
            settings,
            ble_runtime,
            audio_runtime,
        );

        // HID 监视。
        {
            let (hid_tx, hid_rx) = channel::<HidInput>();
            let _ = spawn_hid_monitor(hid_tx);
            let forward = tx.clone();
            std::thread::Builder::new()
                .name("vh-hid-forward".into())
                .spawn(move || {
                    while let Ok(event) = hid_rx.recv() {
                        let _ = forward.send(InternalEvent::Hid(event));
                    }
                })
                .expect("spawn hid forward");
        }

        // 电源通知。
        {
            let (power_tx, power_rx) = channel::<voicehub_windows::power::PowerEvent>();
            let _ = voicehub_windows::power::spawn_power_monitor(power_tx);
            let forward = tx.clone();
            std::thread::Builder::new()
                .name("vh-power-forward".into())
                .spawn(move || {
                    while let Ok(event) = power_rx.recv() {
                        let _ = forward.send(InternalEvent::Power(event));
                    }
                })
                .expect("spawn power forward");
        }

        // 手势 tick（15ms）。
        {
            let tick_tx = tx.clone();
            std::thread::Builder::new()
                .name("vh-gesture-tick".into())
                .spawn(move || loop {
                    std::thread::sleep(Duration::from_millis(15));
                    if tick_tx.send(InternalEvent::Tick).is_err() {
                        break;
                    }
                })
                .expect("spawn gesture tick");
        }

        // 主分发。
        {
            let bridge = bridge.clone();
            std::thread::Builder::new()
                .name("vh-dispatcher".into())
                .spawn(move || {
                    while let Ok(event) = rx.recv() {
                        bridge.handle(event);
                    }
                })
                .expect("spawn dispatcher");
        }
        *lock(&bridge.dispatcher_tx) = Some(tx.clone());

        key_gate::install();

        // tracked 键边沿 sink：钩子线程只做无阻塞转发（channel send），
        // 映射执行在 dispatcher 线程——tap 注入带 sleep，绝不能卡键盘管线。
        {
            let sink_bridge = bridge.clone();
            key_gate::set_edge_sink(std::sync::Arc::new(move |vk, pressed| {
                sink_bridge.feed_remote_kb_edge(vk, pressed);
            }));
        }
        {
            let inner = lock(&bridge.inner);
            key_gate::set_tracked_keys(tracked_mask(&inner.settings));
        }

        // 恢复上次的端点与连接。
        let (endpoint, device_id, onboarding_done) = {
            let inner = lock(&bridge.inner);
            (
                inner.settings.audio_endpoint_name.clone(),
                inner.settings.paired_device_id.clone(),
                inner.settings.onboarding_complete,
            )
        };
        let direct = bridge.settings().provider.kind == voicehub_core::provider::ProviderKind::SayIt;
        if !direct && endpoint.is_empty() {
            // 未配置过端点：自动挑虚拟声卡候选并写回设置（省一次手动下拉）。
            if let Some(candidate) = bridge
                .audio
                .list_endpoints()
                .unwrap_or_default()
                .iter()
                .find(|e| e.is_virtual_cable_candidate)
            {
                let name = candidate.name.clone();
                let _ = bridge.audio.select_endpoint(candidate.id.clone());
                let mut inner = lock(&bridge.inner);
                inner.settings.audio_endpoint_name = name.clone();
                let settings = inner.settings.clone();
                drop(inner);
                let _ = bridge.store.save_settings(&settings);
                bridge.emit_ui(UiEvent::AudioEndpointChanged { name });
            }
        } else if !direct {
            bridge.restore_endpoint_by_name(&endpoint);
        }
        if let Some(device_id) = device_id {
            if !device_id.is_empty() && onboarding_done {
                bridge.ble.connect(device_id);
            }
        }
        // The speech workspace reads and changes the shared OS autostart state.
        // Do not overwrite it with the legacy hardware preference on every launch.
        // 启动时同步录音键触发模式（防重连后静默回退默认 Ptt）。
        let voice_key_mode = {
            let inner = lock(&bridge.inner);
            inner.settings.voice_key_trigger_mode
        };
        bridge.ble.set_voice_key_mode(voice_key_mode);
        // F5 拦截总开关（遥控器在线期间的常驻武装）。
        let f5_gate = {
            let inner = lock(&bridge.inner);
            inner.settings.f5_gate_enabled
        };
        key_gate::set_gate_enabled(f5_gate);
        bridge
    }

    pub fn settings(&self) -> AppSettings {
        lock(&self.inner).settings.clone()
    }

    pub fn poll_remote_voice(&self) -> Option<crate::remote_voice::Packet> {
        lock(&self.remote_voice).poll(now_ms())
    }

    pub fn statistics(&self) -> UsageStatistics {
        lock(&self.inner).statistics.clone()
    }

    fn emit_ui(&self, event: UiEvent) {
        let _ = self.sink.emit("bridge://event", serde_json::to_value(&event).unwrap_or(serde_json::Value::Null));
    }

    fn handle(self: &Arc<Self>, event: InternalEvent) {
        match event {
            InternalEvent::Tick => {
                // key-gate 自愈：钩子线程 panic / 消息泵停转后 HOOK 标志已被
                // 清掉（key_gate::install 的退出路径），每 ~1s 自检重装一次，
                // 避免 F5 保护静默失效到下次重启。
                if self.gate_check_tick.fetch_add(1, Ordering::Relaxed).is_multiple_of(64)
                    && !key_gate::is_installed()
                {
                    log::warn!("[key-gate] hook lost; reinstalling");
                    key_gate::install();
                }
                let events = lock(&self.inner).gesture.tick(now_ms());
                for gesture_event in events {
                    self.dispatch_gesture(gesture_event.button, gesture_event.gesture);
                }
            }
            InternalEvent::Hid(input) => self.handle_hid(input),
            InternalEvent::Ble(ble_event) => self.handle_ble(ble_event),
            InternalEvent::Power(power) => match power {
                voicehub_windows::power::PowerEvent::Suspend => {
                    let event = {
                        let _lifecycle = lock(&self.voice_lifecycle);
                        let event = self.reset_voice_locked("System suspended");
                        log::info!("system suspend");
                        event
                    };
                    self.emit_ui(event);
                }
                voicehub_windows::power::PowerEvent::Resume => {
                    log::info!("system resume → reconnect");
                    self.ble.reconnect_now();
                }
            },
        }
    }

    fn handle_hid(self: &Arc<Self>, input: HidInput) {
        let mut inner = lock(&self.inner);
        inner.last_remote_kb_path = input.device_path.clone();
        let events = input.into_events_for(inner.settings.paired_device_id.as_deref());
        let mut gestures = Vec::new();
        let mut counted = false;
        let mut ptt_events: Vec<&'static str> = Vec::new();
        for hid in events {
            match hid {
                HidEvent::UsageSet(usages) => {
                    let now = now_ms();
                    let edges = inner.usage_tracker.update(&usages);
                    for edge in &edges {
                        // 画布实时反馈：沿事件直接推 UI（低频，无需节流）。
                        self.emit_ui(UiEvent::ButtonActivity {
                            button: voicehub_core::mapping::ButtonMapping::key(edge.button),
                            pressed: edge.pressed,
                        });
                    }
                    for edge in edges {
                        // push-to-talk 直通：边沿直达引擎事件（ptt-down/ptt-up），不经
                        // SendInput 注入——注入的单键会被引擎键盘钩子过滤，事件直连
                        // 才能让遥控器键可靠驱动"按住说话"。绕过手势判定。
                        // hold_active 即快照：释放沿只看集合成员，不重解析配置——
                        // 按住期间换前台/改绑定不会错发或漏发。
                        // 释放沿必须先于一切配置解析消费快照：按住期间切前台/换方案会让
                        // is_ptt 解析翻转，若释放沿还套在 is_ptt 里，ptt-up 会丢失、
                        // 录音挂死到 5 分钟熔断（复审 CRITICAL）。
                        if !edge.pressed && inner.hold_active.remove(&edge.button) {
                            ptt_events.push("ptt-up");
                            continue;
                        }
                        let is_ptt = inner
                            .settings
                            .mapping
                            .bindings
                            .get(&voicehub_core::mapping::ButtonMapping::key(edge.button))
                            .is_some_and(|binding| binding.push_to_talk);
                        if is_ptt {
                            if edge.pressed {
                                // 总开关关闭：不再发起新的 PTT（已按住的在上方快照路径释放）。
                                if inner.settings.button_mapping_enabled {
                                    inner.hold_active.insert(edge.button);
                                    ptt_events.push("ptt-down");
                                }
                                counted = true;
                                inner.statistics.apply(
                                    UsageEvent::ButtonPress {
                                        button_id: voicehub_core::mapping::ButtonMapping::key(edge.button),
                                    },
                                    chrono::Local::now(),
                                );
                            }
                            // 释放沿已在快照路径处理；走到这里说明是孤立的按下后释放（无快照），忽略。
                            continue;
                        }
                        let events = if edge.pressed {
                            inner.gesture.press(edge.button, now)
                        } else {
                            inner.gesture.release(edge.button, now)
                        };
                        gestures.extend(events.into_iter().map(|e| (e.button, e.gesture)));
                        if edge.pressed {
                            counted = true;
                            inner.statistics.apply(
                                UsageEvent::ButtonPress {
                                    button_id: voicehub_core::mapping::ButtonMapping::key(edge.button),
                                },
                                chrono::Local::now(),
                            );
                        }
                    }
                }
                HidEvent::VoiceKey { pressed } => {
                    // 录音键（F5）触发模式分流：
                    // Ptt = 固件蓝牙音频直传（ATVV 开流，本层只跟踪按住状态——
                    //       它是 ble 层 60s 断流续接的判定输入）；
                    // HandsFree = 蓝牙流被 ble 层压掉，按下沿事件直连引擎 toggle
                    //             系统麦克风录音（按一下开始 / 再按结束）。
                    // 另：HID 的 F5 与 GATT 控制通知走独立蓝牙通道，控制通知缺失
                    // 或迟到时（免提模式拒批后固件可能不再发），这里的 raw input
                    // 按下沿（带设备来源、无竞态）补一次吞键武装，接住长按期间
                    // 自动重复的 F5。
                    if pressed {
                        voicehub_windows::key_gate::arm_grace();
                    }
                    let mode = inner.settings.voice_key_trigger_mode;
                    self.ble.set_voice_key_held(pressed);
                    if mode == VoiceKeyTriggerMode::HandsFree && pressed {
                        log::info!("voice key toggled hands-free recording (mode=handsfree)");
                        let _ = self.sink.emit(
                            "toggle-hands-free",
                            serde_json::json!({ "source": "voicehub-remote" }),
                        );
                    } else {
                        log::debug!("voice key F5 {}", if pressed { "down" } else { "up" });
                    }
                }
                HidEvent::WheelClick { button } => {
                    // 滚轮 tick 直接派发，避免连续滚动被双击窗口合并。
                    counted = true;
                    inner.statistics.apply(
                        UsageEvent::ButtonPress {
                            button_id: voicehub_core::mapping::ButtonMapping::key(button),
                        },
                        chrono::Local::now(),
                    );
                    self.emit_ui(UiEvent::ButtonActivity {
                        button: voicehub_core::mapping::ButtonMapping::key(button),
                        pressed: true,
                    });
                    self.emit_ui(UiEvent::ButtonActivity {
                        button: voicehub_core::mapping::ButtonMapping::key(button),
                        pressed: false,
                    });
                    gestures.push((button, Gesture::SingleClick));
                }
                HidEvent::Activity => {}
            }
        }
        drop(inner);
        for event_name in ptt_events {
            let _ = self.sink.emit(event_name, serde_json::json!({ "source": "voicehub-remote" }));
        }
        for (button, gesture) in gestures {
            self.dispatch_gesture(button, gesture);
        }
        if counted {
            self.persist_statistics();
        }
    }

    fn dispatch_gesture(self: &Arc<Self>, button: RemoteButton, gesture: Gesture) {
        let action = {
            let inner = lock(&self.inner);
            if !inner.settings.button_mapping_enabled {
                return;
            }
            inner.settings.mapping.resolve(button, gesture)
        };
        let Some(action) = action else { return };
        let ok = self.execute_action(&action);
        let gesture_label = match gesture {
            Gesture::SingleClick => "单击",
            Gesture::DoubleClick => "双击",
            Gesture::LongPress => "长按",
            Gesture::Repeat => "连发",
        };
        self.emit_ui(UiEvent::ActionReceipt {
            button: voicehub_core::mapping::ButtonMapping::key(button),
            gesture: gesture_label.to_string(),
            action: action_label(&action),
            ok,
        });
        self.persist_statistics();
    }

    fn execute_action(self: &Arc<Self>, action: &ButtonAction) -> bool {
        use voicehub_windows::send_input::{media, tap, volume, volume_mute, KeyChord};
        let result = match action {
            ButtonAction::Disabled => Ok(()),
            ButtonAction::Shortcut { vk, modifiers, .. } => tap(KeyChord::new(*vk, *modifiers)),
            ButtonAction::MediaKey { code } => media(*code),
            ButtonAction::VolumeUp => volume(false),
            ButtonAction::VolumeDown => volume(true),
            ButtonAction::VolumeMute => volume_mute(),
            ButtonAction::OpenApp { target, .. } => voicehub_windows::shell::open_target(target),
            ButtonAction::ShowDesktop => tap(KeyChord::new(0x44, voicehub_core::actions::MOD_WIN)), // Win+D
            // 删除整行：Home → Shift+End → Backspace。三连击间留 20ms（不同应用的
            // 键盘缓冲深度不一，零间隔在部分编辑器里会被合并丢键）；独立线程执行，
            // 避免序列 sleep 阻塞 15ms tick / HID 事件分发。
            ButtonAction::DeleteLine => {
                std::thread::spawn(|| {
                    use voicehub_core::actions::MOD_SHIFT;
                    let steps = [
                        (0x24u16, 0u8), // Home
                        (0x23, MOD_SHIFT), // Shift+End
                        (0x08, 0), // Backspace
                    ];
                    for (index, (vk, modifiers)) in steps.iter().enumerate() {
                        if index > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                        }
                        if let Err(error) =
                            tap(voicehub_windows::send_input::KeyChord::new(*vk, *modifiers))
                        {
                            log::warn!("delete-line step {index} failed: {error}");
                        }
                    }
                });
                Ok(())
            }
        };
        match result {
            Ok(()) => true,
            Err(error) => {
                log::warn!("action failed: {error}");
                false
            }
        }
    }

    fn handle_ble(self: &Arc<Self>, event: BleEvent) {
        match event {
            BleEvent::SnapshotChanged => {
                let snapshot = self.ble.snapshot();
                // 遥控器在线 = 常驻武装 F5 吞键（GATT 时序兜底的根治层）；
                // 断开即解除，真键盘 F5 恢复。
                key_gate::set_remote_connected(
                    snapshot.phase == voicehub_windows::ble::ConnectionPhase::Ready,
                );
                let mut events = Vec::new();
                if snapshot.phase != voicehub_windows::ble::ConnectionPhase::Ready {
                    let event = {
                        let _lifecycle = lock(&self.voice_lifecycle);
                        self.reset_voice_locked("Remote disconnected")
                    };
                    events.push(event);
                }
                events.push(UiEvent::BleState { snapshot });
                for event in events { self.emit_ui(event); }
            }
            BleEvent::VoiceStarted { session_id } => { self.on_voice_started(session_id); },
            BleEvent::VoiceStopped { session_id } => self.on_voice_stopped(session_id, None),
            BleEvent::Samples { samples } => self.on_voice_samples(samples, None),
            BleEvent::Battery { percent } => {
                self.emit_ui(UiEvent::Battery { percent });
            }
        }
    }

    fn on_voice_samples(self: &Arc<Self>, samples: Vec<i16>, expected_generation: Option<u64>) {
        // 锁内只做判定与状态变更，UI 事件收集后在锁外 emit——
        // IPC 阻塞不该放大到 lifecycle 锁（15ms tick / HID / BLE 都在等它）。
        let mut events: Vec<UiEvent> = Vec::new();
        {
            let _lifecycle = lock(&self.voice_lifecycle);
            let generation = self.voice_generation.load(Ordering::Relaxed);
            if expected_generation.is_some_and(|expected| expected != generation) { return; }
            if !self.voice_active.load(Ordering::Relaxed) || self.voice_finishing.load(Ordering::Relaxed) { return; }
            let level = voicehub_core::pcm::measure(&samples);
            let direct = lock(&self.voice_provider).as_ref().is_some_and(|(_, p)| p.kind == voicehub_core::provider::ProviderKind::SayIt);
            let mut vanished = false;
            if direct {
                if !lock(&self.remote_voice).push(generation, &samples) {
                    // 会话已销毁（renderer reload 换 client / 30s 未确认过期）：
                    // 不复位的话 UI 一直显示"录音中"、后续音频全部静默丢失。
                    // 内嵌引擎主动放弃会话走 abandon_remote_voice，不经过这里。
                    log::warn!("remote voice session vanished; abandoning generation={generation}");
                    events.push(self.reset_voice_locked("Remote recorder session was reset"));
                    vanished = true;
                }
            } else {
                let _ = self.audio.enqueue_samples(generation, samples);
            }
            // 复位已经报了「已停止」。再按节流补一条「录音中」，界面会一直停在录音状态，
            // 直到下一次会话——而且此时 provider 已经清掉，正常松键也不会再补发「已停止」。
            if !vanished && self.level_packet_count.fetch_add(1, Ordering::Relaxed).is_multiple_of(4) {
                events.push(UiEvent::VoiceState { recording: true, level: level.rms });
            }
        }
        for event in events { self.emit_ui(event); }
    }

    /// 内嵌引擎不再认领某一代直传会话：录音被取消、出错、启动被拒，或已正常排空。
    ///
    /// 只结束这一代的语音状态。与 `reset_voice_locked` 的区别是刻意的——那是给「遥控器断连 /
    /// 系统挂起」准备的重型复位：重置 HID 差分与手势状态，并给每个按住的 PTT 键补发 `ptt-up`。
    /// 这里遥控器还在线、按键往往还按着：补发的 `ptt-up` 会进入引擎随后开始的键盘录音并把它
    /// 停掉，被清空的差分基线还会吞掉其它映射键的释放沿。
    ///
    /// 不属于当前这一代的 id（迟到的拒绝、已结束的旧会话）只释放缓冲，不动任何状态。
    pub fn abandon_remote_voice(self: &Arc<Self>, id: u64) {
        let event = {
            let _lifecycle = lock(&self.voice_lifecycle);
            lock(&self.remote_voice).release(id);
            let direct = lock(&self.voice_provider)
                .as_ref()
                .is_some_and(|(_, p)| p.kind == voicehub_core::provider::ProviderKind::SayIt);
            if !direct
                || !self.voice_active.load(Ordering::Relaxed)
                || self.voice_generation.load(Ordering::Relaxed) != id
            {
                return;
            }
            *lock(&self.voice_provider) = None;
            self.voice_active.store(false, Ordering::Relaxed);
            log::info!("voice abandoned by the embedded recorder generation={id}");
            UiEvent::VoiceState { recording: false, level: 0.0 }
        };
        self.emit_ui(event);
    }

    /// 复位语音会话（必须在持有 voice_lifecycle 锁时调用）。
    /// 返回给 UI 的收尾事件，由调用方在锁外 emit。
    fn reset_voice_locked(self: &Arc<Self>, cancel_reason: &str) -> UiEvent {
        lock(&self.remote_voice).cancel(cancel_reason);
        // 遥控器断连/系统挂起：按住中的 push-to-talk 会话没有释放沿了，必须补发
        // ptt-up 收尾；同时重置 HID 差分与手势状态——否则重连后同键再按没有新的
        // 按下沿（usage_tracker 还记着"已按下"），首次按键会无响应。
        let held_ptt;
        {
            let mut inner = lock(&self.inner);
            held_ptt = inner.hold_active.drain().count();
            inner.gesture.reset();
            inner.usage_tracker = UsageTracker::default();
        }
        for _ in 0..held_ptt {
            let _ = self.sink.emit("ptt-up", serde_json::json!({ "source": "voicehub-remote" }));
        }
        self.voice_generation.fetch_add(1, Ordering::Relaxed);
        self.voice_active.store(false, Ordering::Relaxed);
        self.voice_finishing.store(false, Ordering::Relaxed);
        if let Some((_, provider)) = lock(&self.voice_provider).take() {
            self.trigger_provider(provider.trigger_on_stream_stop());
        }
        UiEvent::VoiceState { recording: false, level: 0.0 }
    }

    fn on_voice_started(self: &Arc<Self>, session_id: u8) -> Option<u64> {
        let voice_event;
        let generation;
        {
            let _lifecycle = lock(&self.voice_lifecycle);
            if self.voice_active.load(Ordering::Relaxed) && !self.voice_finishing.load(Ordering::Relaxed) {
                return None;
            }
            // drain 窗口内新会话：同步完成旧收尾再开新会话。sleep 中的 finisher
            // 醒来会发现 generation 已变而自动放弃。不这样做的话，BLE 丢 start 包
            // 走隐式补开流或用户极速重按（<drain_ms）时，第二段语音会整段丢失。
            if self.voice_finishing.load(Ordering::Relaxed) {
                let old_generation = self.voice_generation.load(Ordering::Relaxed);
                let old_started_at = self.voice_started_at_ms.load(Ordering::Relaxed);
                let old_duration_ms = now_ms().saturating_sub(old_started_at);
                let stop_trigger = lock(&self.voice_provider).take()
                    .map(|(_, p)| p.trigger_on_stream_stop());
                let _ = self.audio.finish_session(old_generation);
                self.voice_finishing.store(false, Ordering::Relaxed);
                if let Some(trigger) = stop_trigger {
                    self.trigger_provider(trigger);
                }
                self.record_voice_session_since(old_started_at, old_duration_ms, 0);
                log::info!("voice restarted during drain; finished generation={old_generation} inline");
            }
            generation = self.voice_generation.fetch_add(1, Ordering::Relaxed) + 1;
            self.voice_started_at_ms.store(now_ms(), Ordering::Relaxed);
            self.voice_active.store(true, Ordering::Relaxed);
            let provider = lock(&self.inner).settings.provider.clone();
            *lock(&self.voice_provider) = Some((session_id, provider.clone()));
            if provider.kind == voicehub_core::provider::ProviderKind::SayIt {
                if !lock(&self.remote_voice).begin(generation, now_ms()) {
                    log::warn!("Remote recorder busy; ignored generation={generation}");
                    self.voice_active.store(false, Ordering::Relaxed);
                    *lock(&self.voice_provider) = None;
                    drop(_lifecycle);
                    let _ = self.sink.emit("voicehub-voice-error", serde_json::json!("上一段录音正在处理，请稍后重试"));
                    return None;
                }
            } else {
                let _ = self.audio.begin_session(generation);
                self.trigger_provider(provider.trigger_on_stream_start());
            }
            log::info!("voice start session={session_id} generation={generation}");
            voice_event = UiEvent::VoiceState { recording: true, level: 0.0 };
        }
        self.emit_ui(voice_event);
        Some(generation)
    }

    fn on_voice_stopped(self: &Arc<Self>, session_id: u8, expected_generation: Option<u64>) {
        enum Stop {
            /// 直连路径：样本已全在 RemoteVoice 缓冲，end 后 renderer drain，立即收尾。
            DirectDone(UiEvent),
            /// 外部 Provider：保留会话至 drain 窗口结束（把尾巴样本灌满虚拟声卡）。
            Drain { generation: u64, started_at: u64, duration_ms: u64, provider: voicehub_core::provider::ProviderConfig },
        }
        let stop = {
            let _lifecycle = lock(&self.voice_lifecycle);
            if expected_generation.is_some_and(|expected| expected != self.voice_generation.load(Ordering::Relaxed)) { return; }
            if self.voice_finishing.load(Ordering::Relaxed) { return; }
            let provider = {
                let current = lock(&self.voice_provider);
                if current.as_ref().is_none_or(|(id, _)| *id != session_id) { return; }
                current.as_ref().unwrap().1.clone()
            };
            let generation = self.voice_generation.load(Ordering::Relaxed);
            let started_at = self.voice_started_at_ms.load(Ordering::Relaxed);
            let duration_ms = now_ms().saturating_sub(started_at);
            if provider.kind == voicehub_core::provider::ProviderKind::SayIt {
                let sample_count = lock(&self.remote_voice).received() as u64;
                lock(&self.remote_voice).end(generation);
                *lock(&self.voice_provider) = None;
                self.voice_active.store(false, Ordering::Relaxed);
                log::info!("voice stop session={session_id} duration_ms={duration_ms} samples={sample_count}");
                self.record_voice_session_since(started_at, duration_ms, sample_count);
                Stop::DirectDone(UiEvent::VoiceState { recording: false, level: 0.0 })
            } else {
                self.voice_finishing.store(true, Ordering::Relaxed);
                Stop::Drain { generation, started_at, duration_ms, provider }
            }
        };
        match stop {
            Stop::DirectDone(event) => self.emit_ui(event),
            Stop::Drain { generation, started_at, duration_ms, provider } => {
                let drain_ms = provider.drain_ms() as u64;
                let bridge = self.clone();
                let provider_for_thread = provider.clone();
                let spawned = std::thread::Builder::new()
                    .name("vh-voice-finish".into())
                    .spawn(move || {
                        std::thread::sleep(Duration::from_millis(drain_ms));
                        bridge.finish_drained_session(generation, session_id, &provider_for_thread, started_at, duration_ms);
                    });
                if spawned.is_err() {
                    // 线程资源耗尽的极端场景：放弃等待、同步立即收尾——
                    // 卡在 finishing 的话后续语音会被 busy 检查全部拒绝。
                    log::error!("spawn voice finisher failed; finishing generation={generation} inline without drain");
                    self.finish_drained_session(generation, session_id, &provider, started_at, duration_ms);
                }
            }
        }
    }

    /// drain 结束（或 spawn 失败降级）后的统一收尾：完成音频会话、触发停止键、记录历史。
    fn finish_drained_session(
        self: &Arc<Self>,
        generation: u64,
        session_id: u8,
        provider: &voicehub_core::provider::ProviderConfig,
        started_at: u64,
        duration_ms: u64,
    ) {
        let event = {
            let _lifecycle = lock(&self.voice_lifecycle);
            // drain 期间被新会话 inline 收尾（on_voice_started）或断连复位：generation
            // 已变，本会话状态早被接管/清理，这里不再动任何共享状态。
            if self.voice_generation.load(Ordering::Relaxed) != generation { return; }
            let _ = self.audio.finish_session(generation);
            let trigger = provider.trigger_on_stream_stop();
            self.trigger_provider(trigger);
            *lock(&self.voice_provider) = None;
            self.voice_active.store(false, Ordering::Relaxed);
            self.voice_finishing.store(false, Ordering::Relaxed);
            log::info!("voice stop session={session_id} duration_ms={duration_ms}");
            self.record_voice_session_since(started_at, duration_ms, 0);
            UiEvent::VoiceState { recording: false, level: 0.0 }
        };
        self.emit_ui(event);
    }

    /// 记录一次语音会话到统计与历史。
    /// sample_count：直连路径为 RemoteVoice 实收值；外部 Provider 路径音频直接进
    /// 声卡、不经我们计数，记 0。
    fn record_voice_session_since(self: &Arc<Self>, started_at: u64, duration_ms: u64, sample_count: u64) {
        let foreground = voicehub_windows::foreground::foreground_process_name();
        // 多方案机制已拔除：历史记录的方案名列固定值，字段保留兼容旧数据。
        let profile_name = "default".to_string();
        {
            let mut inner = lock(&self.inner);
            inner.statistics.apply(
                UsageEvent::VoiceSession { duration_ms },
                chrono::Local::now(),
            );
        }
        let record = VoiceSessionRecord {
            started_at_ms: started_at as i64,
            duration_ms,
            sample_count,
            foreground_process: foreground,
            profile_name,
        };
        let _ = self.store.append_history(&record);
        self.persist_statistics();
    }

    /// key_gate 边沿 sink 的入口（钩子线程调用，仅做 channel 转发）：
    /// 吞掉的 tracked 键（Home/菜单/左右/TV/电源）转成 usage 集合，套最近
    /// 的真实遥控器设备路径走与 Raw Input 完全相同的主链路（差分 → 手势 → 动作）。
    fn feed_remote_kb_edge(self: &Arc<Self>, vk: u32, pressed: bool) {
        let usage = match vk {
            0x24 => RemoteButton::Home.hid_usage(),
            0x5D => RemoteButton::Menu.hid_usage(),
            0x25 => RemoteButton::Left.hid_usage(),
            0x27 => RemoteButton::Right.hid_usage(),
            0xC0 => RemoteButton::Tv.hid_usage(),
            // 电源（钩子侧已按扫描码 0x5E 过滤，此处只会收到真电源事件）。
            0xFF => RemoteButton::Power.hid_usage(),
            _ => return,
        };
        let path = lock(&self.inner).last_remote_kb_path.clone();
        if path.is_empty() {
            log::debug!("[key-gate] tracked edge dropped: no remote path seen yet");
            return;
        }
        let events = vec![HidEvent::UsageSet(if pressed { vec![usage] } else { Vec::new() })];
        let input = HidInput { device_path: path, events };
        let tx = lock(&self.dispatcher_tx);
        if let Some(tx) = tx.as_ref() {
            let _ = tx.send(InternalEvent::Hid(input));
        }
    }

    fn trigger_provider(self: &Arc<Self>, trigger: ProviderTrigger) {
        use voicehub_windows::send_input::{press, release, tap, KeyChord};
        let result = match trigger {
            ProviderTrigger::Tap { vk, modifiers } => tap(KeyChord::new(vk, modifiers)),
            ProviderTrigger::Press { vk, modifiers } => press(KeyChord::new(vk, modifiers)),
            ProviderTrigger::Release { vk, modifiers } => release(KeyChord::new(vk, modifiers)),
            ProviderTrigger::None => Ok(()),
        };
        if let Err(error) = result {
            log::warn!("provider trigger failed: {error}");
        }
    }

    pub fn persist_statistics(&self) {
        let stats = lock(&self.inner).statistics.clone();
        if let Err(error) = self.store.save_statistics(&stats) {
            log::warn!("statistics save failed: {error}");
        }
    }

    pub fn apply_settings(self: &Arc<Self>, settings: AppSettings) -> Result<(), String> {
        self.apply_settings_with(settings, true)
    }

    /// `restore_audio=false`：调用方（select_audio_endpoint）已真实打开新端点，
    /// 不再走 restore——释放再重开会在同线 pin 互斥窗口里被外部进程抢线。
    pub fn apply_settings_with(self: &Arc<Self>, mut settings: AppSettings, restore_audio: bool) -> Result<(), String> {
        // 语音触发已收敛到录音键：前端（尤其旧版本界面）仍可能提交其他键的
        // 免提 / 按住说话绑定，落盘与运行前统一清除，保证行为只由
        // voice_key_trigger_mode 决定。
        settings.purge_legacy_voice_triggers();
        let previous;
        let audio_changed;
        let autostart_changed;
        let language_changed;
        let voice_mode_changed;
        let f5_gate_changed;
        let engine_hooks_changed;
        {
            let mut inner = lock(&self.inner);
            // 锁内只 diff + 更新内存；写盘（含 sync_all）挪到锁外——锁内写盘会把
            // 15ms tick / HID / BLE 事件分发一起阻塞在磁盘延迟上。
            previous = inner.settings.clone();
            audio_changed = restore_audio && settings.provider.kind != voicehub_core::provider::ProviderKind::SayIt &&
                (settings.audio_endpoint_name != previous.audio_endpoint_name || settings.provider.kind != previous.provider.kind);
            autostart_changed = settings.launch_at_login != previous.launch_at_login;
            language_changed = settings.language != previous.language;
            voice_mode_changed = settings.voice_key_trigger_mode != previous.voice_key_trigger_mode;
            f5_gate_changed = settings.f5_gate_enabled != previous.f5_gate_enabled;
            engine_hooks_changed = settings.provider.kind != previous.provider.kind;
            if settings.paired_device_id != previous.paired_device_id {
                inner.gesture.reset();
                inner.usage_tracker = UsageTracker::default();
            }
            inner.settings = settings.clone();
        }
        if let Err(error) = self.store.save_settings(&settings) {
            // 写盘失败：内存回滚并上抛。等值检查防止把期间另一路 apply 的新值误回滚。
            let mut inner = lock(&self.inner);
            if inner.settings == settings {
                inner.settings = previous;
            }
            return Err(error.to_string());
        }
        self.set_gain(settings.gain_db);
        if audio_changed {
            self.restore_endpoint_by_name(&settings.audio_endpoint_name);
        }
        if autostart_changed {
            self.sync_autostart(settings.launch_at_login);
        }
        if language_changed {
            if let Some(app) = &self.app {
                crate::refresh_tray_menu(app);
            }
        }
        if voice_mode_changed {
            // 录音键触发模式热切换：ble 层立即生效（免提压流 / 按住直传）。
            self.ble.set_voice_key_mode(settings.voice_key_trigger_mode);
        }
        if f5_gate_changed {
            key_gate::set_gate_enabled(settings.f5_gate_enabled);
        }
        if engine_hooks_changed {
            // 语音工具切进/切出内嵌引擎：引擎快捷键钩子随之启停。
            if let Some(app) = &self.app {
                voicehub_sayit::set_hotkey_hooks_enabled(
                    app,
                    settings.provider.kind == voicehub_core::provider::ProviderKind::SayIt,
                );
            }
        }
        // 映射变化即同步 tracked 键接管集（Home/菜单配置了动作或 PTT 即接管）。
        key_gate::set_tracked_keys(tracked_mask(&settings));
        Ok(())
    }

    /// 开机自启与插件状态同步（失败只记日志，不阻塞设置保存）。
    /// disable 前先查状态：快捷方式本就不存在时 disable 会报 os error 2，属幂等场景而非故障。
    fn sync_autostart(self: &Arc<Self>, enable: bool) {
        use tauri_plugin_autostart::ManagerExt;
        let Some(app) = &self.app else { return; };
        let autolaunch = app.autolaunch();
        if !enable && !autolaunch.is_enabled().unwrap_or(false) {
            return;
        }
        let result = if enable {
            autolaunch.enable()
        } else {
            autolaunch.disable()
        };
        if let Err(error) = result {
            log::warn!("autostart sync failed (enable={enable}): {error}");
        }
    }

    fn restore_endpoint_by_name(self: &Arc<Self>, name: &str) {
        if name.is_empty() {
            return;
        }
        let endpoints = self.audio.list_endpoints().unwrap_or_default();
        let is_stereo_cable = |e: &voicehub_windows::AudioEndpoint| {
            e.is_virtual_cable_candidate && e.name.to_lowercase().contains("cable input")
        };
        let exact = endpoints.iter().find(|e| e.name == name);
        let stereo = endpoints.iter().find(|e| is_stereo_cable(e));
        // 多通道变体（"CABLE In 16ch" 等）没有 capture 端，语音工具收不到声，
        // 且与标准 2ch pin 互斥、长期持有会把 2ch 锁成 DEVICE_IN_USE。
        // 存在标准 2ch 端点时自动迁移过去并写回设置（2026-09-06 实测结论）。
        let chosen = match (exact, stereo) {
            (Some(current), Some(stereo))
                if current.is_virtual_cable_candidate && !is_stereo_cable(current) =>
            {
                log::info!(
                    "端点「{name}」是多通道变体且无 capture 端，迁移到「{}」",
                    stereo.name
                );
                Some(stereo)
            }
            (Some(current), _) => Some(current),
            (None, _) => endpoints.iter().find(|e| e.is_virtual_cable_candidate),
        };
        if let Some(endpoint) = chosen {
            let _ = self.audio.select_endpoint(endpoint.id.clone());
            // 实际端点与设置里的名字不一致（迁移或 fallback）时写回，
            // 否则每次启动都重走一遍查找。
            if endpoint.name != name {
                let mut inner = lock(&self.inner);
                inner.settings.audio_endpoint_name = endpoint.name.clone();
                let settings = inner.settings.clone();
                drop(inner);
                if let Err(error) = self.store.save_settings(&settings) {
                    log::warn!("endpoint 迁移写回失败：{error}");
                }
            }
            self.emit_ui(UiEvent::AudioEndpointChanged { name: endpoint.name.clone() });
        } else {
            log::warn!("audio endpoint not found: {name}");
        }
    }


    /// 连接页"测试音频链路"：合成一段语音（或喂入 PCM），走真实音频管线。
    pub fn simulate_voice(self: &Arc<Self>, duration_ms: u64, pcm: Option<Vec<i16>>) -> Result<(), String> {
        let generation = self.on_voice_started(0xFE).ok_or("Recorder is busy or previous recording is still processing")?;
        let bridge = self.clone();
        std::thread::Builder::new()
            .name("vh-sim-voice".into())
            .spawn(move || {
                let sample_rate = 16_000u64;
                let total = pcm.as_ref().map_or((sample_rate * duration_ms / 1000).max(1), |samples| samples.len() as u64);
                let chunk = sample_rate / 10; // 100ms 一包
                let pace_ms: u64 = if total > sample_rate * 240 { 10 } else { 100 };
                let mut written = 0u64;
                while written < total {
                    if bridge.voice_generation.load(Ordering::Relaxed) != generation || !bridge.voice_active.load(Ordering::Relaxed) { return; }
                    let count = chunk.min(total - written);
                    let mut samples = Vec::with_capacity(count as usize);
                    for i in 0..count {
                        let index = written + i;
                        if let Some(pcm) = &pcm { samples.push(pcm[index as usize]); continue; }
                        let t = index as f64 / sample_rate as f64;
                        let freq = 440.0 + 440.0 * index as f64 / total as f64;
                        let envelope = 0.6 + 0.4 * (2.0 * std::f64::consts::PI * 2.0 * t).sin();
                        let value = (2.0 * std::f64::consts::PI * freq * t).sin() * 0.4 * envelope;
                        samples.push((value * 32767.0) as i16);
                    }
                    bridge.on_voice_samples(samples, Some(generation));
                    written += count;
                    std::thread::sleep(Duration::from_millis(pace_ms));
                }
                bridge.on_voice_stopped(0xFE, Some(generation));
            })
            .expect("spawn sim voice");
        Ok(())
    }

    pub fn set_gain(&self, gain_db: f64) {
        self.ble.set_gain(gain_db);
    }
}

/// 映射里配置了任意动作或 PTT 的 tracked 键（Home/菜单/左右/TV/电源）位掩码——
/// 「配置即接管」：一旦配置，遥控器在线期间该键物理事件由映射接管。
fn tracked_mask(settings: &AppSettings) -> u32 {
    let configured = |key: &str| {
        settings
            .mapping
            .bindings
            .get(key)
            .is_some_and(|binding| *binding != voicehub_core::mapping::ButtonBinding::default())
    };
    let mut mask = 0;
    for (key, bit) in [
        ("home", key_gate::TRACK_HOME),
        ("menu", key_gate::TRACK_APPS),
        ("left", key_gate::TRACK_LEFT),
        ("right", key_gate::TRACK_RIGHT),
        ("tv", key_gate::TRACK_TV),
        ("power", key_gate::TRACK_POWER),
    ] {
        if configured(key) {
            mask |= bit;
        }
    }
    mask
}

fn action_label(action: &ButtonAction) -> String {
    match action {
        ButtonAction::Disabled => "未绑定".into(),
        ButtonAction::Shortcut { label, .. } => label.clone(),
        ButtonAction::MediaKey { code } => format!("{code:?}"),
        ButtonAction::VolumeUp => "音量+".into(),
        ButtonAction::VolumeDown => "音量−".into(),
        ButtonAction::VolumeMute => "静音".into(),
        ButtonAction::OpenApp { label, .. } => format!("打开 {label}"),
        ButtonAction::ShowDesktop => "显示桌面".into(),
        ButtonAction::DeleteLine => "删除整行".into(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 前后端事件契约：tag 值必须与前端 types.ts 的判别字符串完全一致。
    /// 前端对应清单见 src/i18n 无关、src/types.ts UiEvent 与各页 switch。
    #[test]
    fn ui_event_tags_match_frontend_contract() {
        let cases: Vec<(UiEvent, &str)> = vec![
            (
                UiEvent::BleState {
                    snapshot: voicehub_windows::ble::BleSnapshot::default(),
                },
                "BleState",
            ),
            (
                UiEvent::VoiceState {
                    recording: true,
                    level: 0.5,
                },
                "VoiceState",
            ),
            (UiEvent::Battery { percent: 80 }, "Battery"),
            (
                UiEvent::ActionReceipt {
                    button: "ok".into(),
                    gesture: "single".into(),
                    action: "音量+".into(),
                    ok: true,
                },
                "ActionReceipt",
            ),
            (
                UiEvent::ButtonActivity {
                    button: "ok".into(),
                    pressed: true,
                },
                "ButtonActivity",
            ),
            (
                UiEvent::AudioEndpointChanged {
                    name: "CABLE Input".into(),
                },
                "AudioEndpointChanged",
            ),
        ];
        for (event, expected_tag) in cases {
            let value = serde_json::to_value(&event).unwrap();
            assert_eq!(value["type"], expected_tag, "UiEvent tag 契约被破坏");
        }

        // 字段名也是契约的一部分（前端直接读 payload.snapshot / .recording 等）。
        let ble = serde_json::to_value(UiEvent::BleState {
            snapshot: voicehub_windows::ble::BleSnapshot::default(),
        })
        .unwrap();
        assert!(ble.get("snapshot").is_some(), "BleState 缺 snapshot 字段");
        let voice = serde_json::to_value(UiEvent::VoiceState {
            recording: false,
            level: 0.0,
        })
        .unwrap();
        assert!(voice.get("recording").is_some() && voice.get("level").is_some());
        let receipt = serde_json::to_value(UiEvent::ActionReceipt {
            button: "ok".into(),
            gesture: "single".into(),
            action: "音量+".into(),
            ok: true,
        })
        .unwrap();
        for field in ["button", "gesture", "action", "ok"] {
            assert!(receipt.get(field).is_some(), "ActionReceipt 缺 {field} 字段");
        }
    }
}

/// 遥控直传的状态机，脱离 Tauri 和设备来测：只组装状态，按下 / 采样 / 放弃 / 松开都直接调。
/// 事件出口换成记录器，断言的是「宿主对外说了什么、动了什么」——前端测试里的假宿主看不到这一段。
#[cfg(test)]
mod remote_voice_tests {
    use super::*;
    use crate::remote_voice::Packet;
    use voicehub_core::provider::ProviderKind;

    /// 记录 Bridge 发出去的每一条事件。
    #[derive(Default)]
    struct Recorder(Mutex<Vec<(String, serde_json::Value)>>);

    impl EventSink for Recorder {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            lock(&self.0).push((event.to_string(), payload));
        }
    }

    struct Fixture {
        dir: std::path::PathBuf,
        bridge: Arc<Bridge>,
        events: Arc<Recorder>,
    }

    /// 内嵌直传 Provider。它的开始 / 停止触发都是「无动作」，所以测试无论走进哪条路径，
    /// 都不会往桌面上注入按键。
    fn direct_bridge(tag: &str) -> Fixture {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|passed| passed.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("vh-bridge-{tag}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = AppSettings::default();
        settings.provider.kind = ProviderKind::SayIt;
        let (ble_tx, _ble_rx) = channel::<BleEvent>();
        let events = Arc::new(Recorder::default());
        let bridge = Bridge::assemble(
            None,
            events.clone(),
            Arc::new(Store::new(&dir)),
            settings,
            BleRuntime::new(ble_tx),
            AudioRuntime::new(),
        );
        Fixture { dir, bridge, events }
    }

    impl Fixture {
        /// 发给 UI 的录音状态，按先后顺序折叠连续重复：true = 「录音中」。
        /// 按下时发一次、电平节流又发一次，原始序列里「录音中」会连续出现，这里只看状态变化。
        fn recording_states(&self) -> Vec<bool> {
            let mut states: Vec<bool> = Vec::new();
            for (_, payload) in &*lock(&self.events.0) {
                let Some(recording) = payload.get("recording").and_then(serde_json::Value::as_bool) else { continue };
                if states.last() != Some(&recording) {
                    states.push(recording);
                }
            }
            states
        }

        fn sent(&self, name: &str) -> usize {
            lock(&self.events.0).iter().filter(|(event, _)| event == name).count()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// 内嵌引擎放弃会话（Esc 取消、出错、启动被拒）之后，遥控器往往还按着、还在发音频。
    /// 迟到的音频必须直接丢掉：不能触发断连复位（它 会清掉 HID 差分、给按住的键补发 ptt-up），
    /// 也不能再报「录音中」——provider 已经清掉，正常松键不会再补「已停止」，界面会一直停在录音状态。
    #[test]
    fn audio_after_an_abandon_is_dropped_without_resetting_the_remote() {
        let f = direct_bridge("abandon");
        let bridge = &f.bridge;
        let generation = bridge.on_voice_started(1).expect("the press starts a session");
        // 另一个映射键此刻按住：断连复位会把它当成「没有释放沿的 PTT」，补发 ptt-up。
        lock(&bridge.inner).hold_active.insert(RemoteButton::Home);
        bridge.on_voice_samples(vec![1, 2, 3], None);
        // 对齐电平节流点（每 4 包发一次）：复位那一包恰逢节流点时，守卫删掉就会多出一条「录音中」。
        for _ in 0..3 {
            bridge.on_voice_samples(vec![9; 32], None);
        }
        assert_eq!(f.recording_states(), [true]);

        bridge.abandon_remote_voice(generation);
        bridge.on_voice_samples(vec![4, 5, 6], Some(generation));
        // 足够跨过若干个电平节流周期。
        for _ in 0..12 {
            bridge.on_voice_samples(vec![7; 160], None);
        }

        assert!(!bridge.voice_active.load(Ordering::Relaxed));
        assert_eq!(f.recording_states(), [true, false], "one stop, and no \"recording\" after it");
        assert_eq!(f.sent("ptt-up"), 0, "no release edge may be injected");
        assert!(
            lock(&bridge.inner).hold_active.contains(&RemoteButton::Home),
            "the HID state of the remote must not be reset"
        );
        assert!(bridge.poll_remote_voice().is_none(), "the abandoned buffer is gone");
    }

    /// 放弃之后松开遥控器：那次松开属于已经结束的一代，不该动任何状态；再按一下是新的一代。
    #[test]
    fn after_an_abandon_the_release_is_ignored_and_the_next_press_starts_a_new_generation() {
        let f = direct_bridge("repress");
        let first = f.bridge.on_voice_started(1).unwrap();
        f.bridge.abandon_remote_voice(first);
        f.bridge.on_voice_stopped(1, Some(first));

        let second = f.bridge.on_voice_started(1).expect("a new press must be accepted");
        assert!(second > first, "the abandoned generation is never reused");
        f.bridge.on_voice_samples(vec![1, 1], None);
        f.bridge.on_voice_stopped(1, Some(second));

        assert_eq!(f.recording_states(), [true, false, true, false]);
        assert!(f.sent("ptt-up") == 0);
        assert!(
            matches!(f.bridge.poll_remote_voice(), Some(Packet::Start { id }) if id == second),
            "the second session's audio is waiting for the recorder"
        );
    }

    /// 迟到的拒绝（上一代的 id）只释放它自己的缓冲，不能结束当前这一代。
    #[test]
    fn a_stale_abandon_only_releases_its_own_buffer() {
        let f = direct_bridge("stale");
        let first = f.bridge.on_voice_started(1).unwrap();
        f.bridge.on_voice_stopped(1, Some(first));
        // 正常收尾后由内嵌引擎在排空后释放缓冲。
        lock(&f.bridge.remote_voice).release(first);
        let second = f.bridge.on_voice_started(1).unwrap();

        f.bridge.abandon_remote_voice(first);

        assert!(f.bridge.voice_active.load(Ordering::Relaxed), "the current session is untouched");
        assert!(lock(&f.bridge.voice_provider).is_some());
        assert_eq!(f.recording_states(), [true, false, true]);
        assert!(matches!(f.bridge.poll_remote_voice(), Some(Packet::Start { id }) if id == second));
    }

    /// 会话因为别的原因消失（页面重载换了 client）：这条仍然走断连复位，但报完「已停止」之后
    /// 不能再按节流补一条「录音中」。
    #[test]
    fn a_vanished_session_is_reset_once_and_not_reported_as_recording_again() {
        let f = direct_bridge("vanished");
        let bridge = &f.bridge;
        let generation = bridge.on_voice_started(1).unwrap();
        // 先喂 4 包：让复位那一包恰好落在电平节流点（fetch_add 返回 4）——守卫删掉时，
        // 复位那一包会多出一条「录音中」，界面从「已停止」跳回「录音中」。
        for _ in 0..4 {
            bridge.on_voice_samples(vec![1], None);
        }
        {
            // 页面重载：client 变了，旧会话作废。
            let mut voice = lock(&bridge.remote_voice);
            voice.attach("page-a");
            voice.attach("page-b");
        }
        bridge.on_voice_samples(vec![2], None);
        for _ in 0..12 {
            bridge.on_voice_samples(vec![7; 160], None);
        }

        assert_eq!(f.recording_states(), [true, false]);
        assert!(!bridge.voice_active.load(Ordering::Relaxed));
        assert_eq!(bridge.voice_generation.load(Ordering::Relaxed), generation + 1);
    }
}
