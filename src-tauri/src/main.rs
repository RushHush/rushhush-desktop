#![cfg_attr(not(test), windows_subsystem = "windows")]

use rushhush_desktop_core::commands::{
    resolve_sidecar_binary, AppRuntime, AudioDspStatus, GameLanSettingsInput, MeshTicketInput,
    SidecarStatus,
};
use rushhush_desktop_core::native_audio::{
    NativeAudioConfig, NativeAudioDevices, NativeAudioMetrics,
};
use tauri::{Manager, State};

#[tauri::command]
fn mesh_start(
    state: State<'_, AppRuntime>,
    ticket: MeshTicketInput,
    enable_tun: Option<bool>,
) -> Result<SidecarStatus, String> {
    state.mesh_start(ticket, enable_tun.unwrap_or(false))
}

#[tauri::command]
fn mesh_stop(state: State<'_, AppRuntime>) -> SidecarStatus {
    state.mesh_stop()
}

#[tauri::command]
fn mesh_status(state: State<'_, AppRuntime>) -> SidecarStatus {
    state.status()
}

#[tauri::command]
fn game_lan_export_toml(
    state: State<'_, AppRuntime>,
    settings: GameLanSettingsInput,
    ticket: MeshTicketInput,
) -> String {
    let merged = AppRuntime::merge_game_lan_ticket(&settings, &ticket);
    state.export_game_lan_toml(&merged, true)
}

#[tauri::command]
fn game_lan_start(
    state: State<'_, AppRuntime>,
    settings: GameLanSettingsInput,
    ticket: MeshTicketInput,
) -> Result<SidecarStatus, String> {
    if !settings.enabled {
        return Err("Game LAN is disabled in settings.".to_string());
    }
    let merged = AppRuntime::merge_game_lan_ticket(&settings, &ticket);
    state.mesh_start(merged, true)
}

#[tauri::command]
fn set_ptt_key(state: State<'_, AppRuntime>, key: String) -> Result<SidecarStatus, String> {
    state.set_ptt_key(key)
}

#[tauri::command]
fn set_overlay_enabled(state: State<'_, AppRuntime>, enabled: bool) -> SidecarStatus {
    state.set_overlay_enabled(enabled)
}

#[tauri::command]
fn audio_dsp_status() -> AudioDspStatus {
    AppRuntime::audio_dsp_status()
}

#[tauri::command]
fn native_audio_devices(state: State<'_, AppRuntime>) -> NativeAudioDevices {
    state.native_audio_devices()
}

#[tauri::command]
fn native_audio_start(
    state: State<'_, AppRuntime>,
    config: NativeAudioConfig,
) -> Result<NativeAudioMetrics, String> {
    state.native_audio_start(config)
}

#[tauri::command]
fn native_audio_update(
    state: State<'_, AppRuntime>,
    config: NativeAudioConfig,
) -> Result<NativeAudioMetrics, String> {
    state.native_audio_update(config)
}

#[tauri::command]
fn native_audio_stop(state: State<'_, AppRuntime>) -> NativeAudioMetrics {
    state.native_audio_stop()
}

#[tauri::command]
fn native_audio_metrics(state: State<'_, AppRuntime>) -> NativeAudioMetrics {
    state.native_audio_metrics()
}

#[cfg(windows)]
fn configure_native_webview_permissions(window: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ,
        COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, COREWEBVIEW2_PERMISSION_STATE_ALLOW,
    };
    use webview2_com::{take_pwstr, PermissionRequestedEventHandler};
    use windows_core::PWSTR;

    let _ = window.with_webview(|webview| unsafe {
        if let Ok(core) = webview.controller().CoreWebView2() {
            let mut token = 0i64;
            let handler = PermissionRequestedEventHandler::create(Box::new(|_sender, args| {
                if let Some(args) = args {
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                    let mut uri_raw = PWSTR::null();
                    if args.PermissionKind(&mut kind).is_ok() && args.Uri(&mut uri_raw).is_ok() {
                        let uri = take_pwstr(uri_raw);
                        let is_trusted_origin = uri.starts_with("http://tauri.localhost")
                            || uri.starts_with("https://tauri.localhost")
                            || uri.starts_with("http://127.0.0.1")
                            || uri.starts_with("http://localhost");
                        let is_voice_perm = kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE
                            || kind == COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ;
                        if is_trusted_origin && is_voice_perm {
                            let _ = args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW);
                        }
                    }
                }
                Ok(())
            }));
            let _ = core.add_PermissionRequested(&handler, &mut token);
        }
    });
}

fn main() {
    let sidecar_path = resolve_sidecar_binary();
    let runtime = AppRuntime::new(sidecar_path);

    tauri::Builder::default()
        .manage(runtime)
        .setup(|app| {
            #[cfg(windows)]
            if let Some(win) = app.get_webview_window("main") {
                configure_native_webview_permissions(&win);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            mesh_start,
            mesh_stop,
            mesh_status,
            game_lan_export_toml,
            game_lan_start,
            set_ptt_key,
            set_overlay_enabled,
            audio_dsp_status,
            native_audio_devices,
            native_audio_start,
            native_audio_update,
            native_audio_stop,
            native_audio_metrics,
        ])
        .run(tauri::generate_context!())
        .expect("error while running RushHush Desktop");
}
