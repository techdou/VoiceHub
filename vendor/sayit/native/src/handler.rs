use crate::{commands, models, providers};
pub fn handler() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
 tauri::generate_handler![
            // Store
            commands::storage::store_get,
            commands::storage::store_set,
            commands::storage::store_delete,
            // History
            commands::storage::history_list,
            commands::storage::history_count,
            commands::storage::history_add,
            commands::storage::history_update,
            commands::storage::history_delete,
            commands::storage::history_set_favorite,
            // Window
            commands::window::present_overlay,
            commands::window::show_overlay,
            commands::window::hide_overlay,
            commands::window::update_overlay_state,
            commands::window::overlay_ready,
            commands::window::overlay_render_ack,
            commands::window::get_overlay_health,
            commands::window::overlay_pong,
            // Paste / Context
            commands::paste::paste_text,
            commands::paste::get_probe_result,
            commands::paste::get_recording_context,
            commands::paste::get_active_app_context,
            commands::paste::copy_text,
            // System
            commands::system::get_client_runtime_info,
            commands::system::get_system_ui_language,
            commands::system::get_auto_launch,
            commands::system::set_auto_launch,
            commands::system::install_downloaded_update,
            commands::system::download_update,
            commands::system::verify_update_package,
            commands::system::append_debug_log,
            commands::system::save_audio_to_downloads,
            commands::system::reveal_file_in_folder,
            commands::system::open_folder,
            // Tray
            commands::tray::set_tray_ai_enabled,
            commands::tray::refresh_native_menus,
            // Audio
            commands::audio::save_audio_file,
            commands::audio::save_pcm_as_wav,
            commands::audio::save_pcm_as_wav_raw,
            commands::audio::read_audio_file_bytes,
            commands::audio::save_recording_to_downloads,
            commands::audio::read_audio_file,
            commands::audio::audio_file_exists,
            commands::audio::delete_audio_file,
            // Audio output mute (录音期间静音系统输出，防回采)
            commands::audio_mute::mute_system_output,
            commands::audio_mute::restore_system_output,
            commands::audio_mute::get_mic_mute_state,
            commands::audio_mute::list_capture_endpoints,
            // Permissions（macOS 的辅助功能 / 麦克风授权状态与引导）
            commands::permissions::get_platform_permissions,
            commands::permissions::request_accessibility_permission,
            commands::permissions::open_privacy_settings,
            // Shortcuts
            commands::shortcuts::shortcuts_changed,
            commands::shortcuts::test_shortcut,
            commands::shortcuts::get_ptt_physical_key_states,
            commands::shortcuts::set_escape_action_mode,
            commands::shortcuts::set_card_hotkeys,
            commands::shortcuts::set_ptt_lab_config,
            commands::shortcuts::begin_shortcut_capture,
            commands::shortcuts::end_shortcut_capture,
            // Export
            commands::export::save_text_export,
            commands::export::save_export_bundle,
            commands::export::save_full_export,
            // Backup / Restore (配置与全部数据的导入导出)
            commands::backup::get_backup_directory,
            commands::backup::export_config,
            commands::backup::export_full,
            commands::backup::inspect_config_import,
            commands::backup::import_config,
            commands::backup::import_full,
            commands::backup::restart_app,
            // WebDAV 备份（配置必备，历史/音频可选）
            commands::webdav::webdav_test,
            commands::webdav::webdav_list,
            commands::webdav::webdav_backup_now,
            commands::webdav::webdav_restore,
            // Diagnostics
            commands::diagnostics::collect_settings,
            commands::diagnostics::get_diagnostics_preview,
            commands::diagnostics::create_diagnostics_zip,
            commands::diagnostics::create_diagnostics_zip_raw,
            commands::diagnostics::read_diagnostics_zip_bytes,
            commands::diagnostics::read_diagnostics_zip,
            commands::diagnostics::copy_diagnostics_zip,
            commands::diagnostics::read_log_file,
            commands::diagnostics::open_log_folder,
            // Providers (cloud ASR / AI)
            providers::registry::cloud_polish,
            providers::registry::cloud_transcribe,
            providers::registry::cloud_transcribe_raw,
            providers::registry::test_ai_connection,
            providers::registry::test_asr_connection,
            // 「这家 ASR 拿热词做什么」的唯一权威来源。前端不再自己维护一份清单 ——
            // 那正是 issue #67 的成因（声明和实现分处两侧、无人对账）。
            providers::capabilities::asr_hotword_capability,
            // 同上，全部服务一次给全，供「各服务对热词的支持」对照表使用。
            // 那张表因此是实现的投影，不是第二份手写清单。
            providers::capabilities::asr_hotword_capability_matrix,
            // Doubao realtime streaming ASR
            providers::asr_doubao_realtime::doubao_stream_open,
            providers::asr_doubao_realtime::doubao_stream_send,
            providers::asr_doubao_realtime::doubao_stream_finish,
            providers::asr_doubao_realtime::doubao_stream_close,
            // Qwen realtime streaming ASR
            providers::asr_qwen_realtime::qwen_stream_open,
            providers::asr_qwen_realtime::qwen_stream_send,
            providers::asr_qwen_realtime::qwen_stream_finish,
            providers::asr_qwen_realtime::qwen_stream_close,
            // Qwen-Audio-ASR-Flash streaming, 3.0 and 3.1 (DashScope duplex protocol)
            providers::asr_qwen_audio_stream::qwen_audio_stream_open,
            providers::asr_qwen_audio_stream::qwen_audio_stream_send,
            providers::asr_qwen_audio_stream::qwen_audio_stream_finish,
            providers::asr_qwen_audio_stream::qwen_audio_stream_close,
            // OpenAI realtime transcription (gpt-live-transcribe)
            providers::asr_openai_realtime::openai_live_open,
            providers::asr_openai_realtime::openai_live_send,
            providers::asr_openai_realtime::openai_live_finish,
            providers::asr_openai_realtime::openai_live_close,
            // Gemini Live API transcription (gemini-3.5-transcribe-live)
            providers::asr_gemini_live::gemini_live_open,
            providers::asr_gemini_live::gemini_live_send,
            providers::asr_gemini_live::gemini_live_finish,
            providers::asr_gemini_live::gemini_live_close,
            // Models (local model management)
            // Custom GGUF model (VoiceHub-owned: register/read custom model paths).
            models::custom::custom_model_path,
            models::custom::register_custom_model,
            models::registry::list_available_models,
            models::registry::list_downloaded_models,
            models::registry::download_model,
            models::registry::delete_model,
            models::registry::open_models_folder,
            models::registry::open_model_folder,
            models::registry::get_models_dir,
            models::registry::set_models_dir,
            models::local_asr::local_transcribe,
            models::local_asr::local_transcribe_raw,
            models::local_asr::preload_local_model,
            models::local_asr::unload_local_model,
            models::local_asr::set_local_model_idle_unload,
            models::local_asr::legacy_models_reclaimed_bytes,
            models::gguf_asr::gguf_asr_diagnostics,
            models::test_audio::run_asr_benchmark,
            models::test_audio::get_test_audio_b64,
        ]
}
