//! Standalone `rushhush-plugin-easytier` sidecar plugin binary.
//!
//! Manages TWO independent `SidecarManager` slots (`voice` with `--no-tun`, and
//! `game_lan` with TUN) over the framed IPC protocol, pushes declarative UI specs,
//! and immediately stops all child sidecars if the host IPC stream closes.

use std::path::PathBuf;
use std::process::ExitCode;

use rushhush_desktop_core::easytier_config::{
    load_easytier_config, save_easytier_config, EasyTierUserConfig,
};
use rushhush_desktop_core::plugin_host::{
    build_easytier_ui_specs, EasyTierPluginStatus, EasyTierSessionStatus, CAP_GAME_LAN,
    CAP_MESH_EASYTIER, EASYTIER_PLUGIN_ID,
};
use rushhush_desktop_core::plugin_ipc::{
    connect_ipc_client, decode_json, encode_json, read_frame, write_frame, ControlReqPayload,
    ControlRespPayload, EventPayload, FrameKind, HelloPayload, PluginIpcStream, UiActionPayload,
    UiSpecPayload, ENV_PLUGIN_ID, ENV_PLUGIN_IPC, ENV_PLUGIN_TOKEN, PLUGIN_API_VERSION,
};
use rushhush_desktop_core::sidecar::{
    resolve_easytier_binary_with_override, MeshLaunchConfig, SidecarManager,
};
use tokio::io::WriteHalf;

struct EasyTierPluginState {
    extra_dirs: Vec<PathBuf>,
    binary_path: PathBuf,
    user_config: EasyTierUserConfig,
    voice: SidecarManager,
    voice_network: Option<String>,
    voice_ipv4: Option<String>,
    game_lan: SidecarManager,
    game_lan_network: Option<String>,
    game_lan_ipv4: Option<String>,
}

impl EasyTierPluginState {
    fn new() -> Self {
        let mut extra_dirs = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                extra_dirs.push(dir.to_path_buf());
                extra_dirs.push(dir.join("plugins").join(EASYTIER_PLUGIN_ID));
            }
        }
        let user_config = load_easytier_config();
        let binary_path = resolve_easytier_binary_with_override(
            Some(&user_config.custom_binary_path),
            &extra_dirs,
        );
        Self {
            voice: SidecarManager::new(&binary_path),
            game_lan: SidecarManager::new(&binary_path),
            extra_dirs,
            binary_path,
            user_config,
            voice_network: None,
            voice_ipv4: None,
            game_lan_network: None,
            game_lan_ipv4: None,
        }
    }

    fn refresh_binary(&mut self) {
        self.binary_path = resolve_easytier_binary_with_override(
            Some(&self.user_config.custom_binary_path),
            &self.extra_dirs,
        );
        self.voice.set_binary_path(&self.binary_path);
        self.game_lan.set_binary_path(&self.binary_path);
    }

    fn status(&mut self) -> EasyTierPluginStatus {
        let voice_running = self.voice.is_running();
        let lan_running = self.game_lan.is_running();
        if !voice_running {
            self.voice_network = None;
            self.voice_ipv4 = None;
        }
        if !lan_running {
            self.game_lan_network = None;
            self.game_lan_ipv4 = None;
        }
        EasyTierPluginStatus {
            backend: "external".to_string(),
            easytier_path: self.binary_path.display().to_string(),
            easytier_available: self.binary_path.exists(),
            voice: EasyTierSessionStatus {
                running: voice_running,
                pid: if voice_running { self.voice.pid() } else { None },
                active_network: self.voice_network.clone(),
                virtual_ipv4: self.voice_ipv4.clone(),
                enable_tun: false,
                recent_logs: self.voice.recent_logs(),
            },
            game_lan: EasyTierSessionStatus {
                running: lan_running,
                pid: if lan_running {
                    self.game_lan.pid()
                } else {
                    None
                },
                active_network: self.game_lan_network.clone(),
                virtual_ipv4: self.game_lan_ipv4.clone(),
                enable_tun: true,
                recent_logs: self.game_lan.recent_logs(),
            },
        }
    }

    fn start_voice(&mut self, mut cfg: MeshLaunchConfig) -> Result<EasyTierPluginStatus, String> {
        self.refresh_binary();
        cfg.enable_tun = false;
        self.voice
            .start(&cfg)
            .map_err(|e| format!("failed to start EasyTier voice sidecar: {e}"))?;
        self.voice_network = Some(cfg.network_name);
        self.voice_ipv4 = Some(cfg.virtual_ipv4);
        Ok(self.status())
    }

    fn stop_voice(&mut self) -> EasyTierPluginStatus {
        self.voice.stop();
        self.voice_network = None;
        self.voice_ipv4 = None;
        self.status()
    }

    fn start_game_lan(&mut self, cfg: MeshLaunchConfig) -> Result<EasyTierPluginStatus, String> {
        self.refresh_binary();
        self.game_lan
            .start(&cfg)
            .map_err(|e| format!("failed to start EasyTier Game LAN sidecar: {e}"))?;
        self.game_lan_network = Some(cfg.network_name);
        self.game_lan_ipv4 = Some(cfg.virtual_ipv4);
        Ok(self.status())
    }

    fn stop_game_lan(&mut self) -> EasyTierPluginStatus {
        self.game_lan.stop();
        self.game_lan_network = None;
        self.game_lan_ipv4 = None;
        self.status()
    }

    fn stop_all(&mut self) -> EasyTierPluginStatus {
        self.voice.stop();
        self.game_lan.stop();
        self.voice_network = None;
        self.voice_ipv4 = None;
        self.game_lan_network = None;
        self.game_lan_ipv4 = None;
        self.status()
    }
}

impl Drop for EasyTierPluginState {
    fn drop(&mut self) {
        self.voice.stop();
        self.game_lan.stop();
    }
}

async fn push_status_and_ui(
    writer: &mut WriteHalf<PluginIpcStream>,
    status: &EasyTierPluginStatus,
) -> std::io::Result<()> {
    let ev = EventPayload {
        event: "easytier.status".to_string(),
        payload: serde_json::to_value(status).unwrap_or(serde_json::Value::Null),
    };
    write_frame(writer, FrameKind::Event, 0, &encode_json(&ev)?).await?;

    for (slot, nodes) in build_easytier_ui_specs(status) {
        let spec = UiSpecPayload { slot, nodes };
        write_frame(writer, FrameKind::UiSpec, 0, &encode_json(&spec)?).await?;
    }
    Ok(())
}

async fn emit_host_action(
    writer: &mut WriteHalf<PluginIpcStream>,
    action: &str,
    value: serde_json::Value,
) -> std::io::Result<()> {
    let ev = EventPayload {
        event: "host.action".to_string(),
        payload: serde_json::json!({
            "action": action,
            "value": value,
        }),
    };
    write_frame(writer, FrameKind::Event, 0, &encode_json(&ev)?).await
}

#[tokio::main]
async fn main() -> ExitCode {
    let Ok(ipc_path) = std::env::var(ENV_PLUGIN_IPC) else {
        eprintln!("[rushhush-plugin-easytier] missing {ENV_PLUGIN_IPC}");
        return ExitCode::from(2);
    };
    let plugin_id =
        std::env::var(ENV_PLUGIN_ID).unwrap_or_else(|_| EASYTIER_PLUGIN_ID.to_string());
    let Ok(token) = std::env::var(ENV_PLUGIN_TOKEN) else {
        eprintln!("[rushhush-plugin-easytier] missing {ENV_PLUGIN_TOKEN}");
        return ExitCode::from(2);
    };

    let stream = match connect_ipc_client(&ipc_path).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[rushhush-plugin-easytier] failed to connect to host IPC: {e}");
            return ExitCode::from(3);
        }
    };

    let (mut reader, mut writer) = tokio::io::split(stream);
    let hello = HelloPayload {
        plugin_id: plugin_id.clone(),
        api_version: PLUGIN_API_VERSION,
        token,
        capabilities: vec![CAP_MESH_EASYTIER.to_string(), CAP_GAME_LAN.to_string()],
    };
    let hello_bytes = match encode_json(&hello) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[rushhush-plugin-easytier] failed to encode Hello: {e}");
            return ExitCode::from(4);
        }
    };
    if let Err(e) = write_frame(&mut writer, FrameKind::Hello, 0, &hello_bytes).await {
        eprintln!("[rushhush-plugin-easytier] failed to send Hello: {e}");
        return ExitCode::from(4);
    }

    let mut state = EasyTierPluginState::new();
    let initial_status = state.status();
    if push_status_and_ui(&mut writer, &initial_status)
        .await
        .is_err()
    {
        state.stop_all();
        return ExitCode::SUCCESS;
    }

    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(f) => f,
            Err(_) => {
                // Host closed IPC or crashed -> immediately terminate child sidecars.
                state.stop_all();
                break;
            }
        };

        match frame.kind {
            FrameKind::ControlReq => {
                let req: ControlReqPayload = match decode_json(&frame.payload) {
                    Ok(r) => r,
                    Err(e) => {
                        let resp = ControlRespPayload {
                            ok: false,
                            result: None,
                            error: Some(format!("invalid ControlReq JSON: {e}")),
                        };
                        if let Ok(bytes) = encode_json(&resp) {
                            let _ = write_frame(&mut writer, FrameKind::ControlResp, frame.req_id, &bytes).await;
                        }
                        continue;
                    }
                };

                let mut push_update: Option<EasyTierPluginStatus> = None;
                let resp = match req.method.as_str() {
                    "plugin.ping" => ControlRespPayload {
                        ok: true,
                        result: Some(serde_json::json!({
                            "pong": true,
                            "pluginId": plugin_id,
                        })),
                        error: None,
                    },
                    "mesh.status" => {
                        let status = state.status();
                        push_update = Some(status.clone());
                        ControlRespPayload {
                            ok: true,
                            result: Some(serde_json::to_value(status).unwrap_or(serde_json::Value::Null)),
                            error: None,
                        }
                    }
                    "mesh.voice.start" => match serde_json::from_value::<MeshLaunchConfig>(req.params) {
                        Ok(cfg) => match state.start_voice(cfg) {
                            Ok(status) => {
                                push_update = Some(status.clone());
                                ControlRespPayload {
                                    ok: true,
                                    result: Some(serde_json::to_value(status).unwrap_or(serde_json::Value::Null)),
                                    error: None,
                                }
                            }
                            Err(err) => ControlRespPayload {
                                ok: false,
                                result: None,
                                error: Some(err),
                            },
                        },
                        Err(e) => ControlRespPayload {
                            ok: false,
                            result: None,
                            error: Some(format!("invalid MeshLaunchConfig: {e}")),
                        },
                    },
                    "mesh.voice.stop" => {
                        let status = state.stop_voice();
                        push_update = Some(status.clone());
                        ControlRespPayload {
                            ok: true,
                            result: Some(serde_json::to_value(status).unwrap_or(serde_json::Value::Null)),
                            error: None,
                        }
                    }
                    "mesh.game_lan.start" => {
                        match serde_json::from_value::<MeshLaunchConfig>(req.params) {
                            Ok(cfg) => match state.start_game_lan(cfg) {
                                Ok(status) => {
                                    push_update = Some(status.clone());
                                    ControlRespPayload {
                                        ok: true,
                                        result: Some(
                                            serde_json::to_value(status)
                                                .unwrap_or(serde_json::Value::Null),
                                        ),
                                        error: None,
                                    }
                                }
                                Err(err) => ControlRespPayload {
                                    ok: false,
                                    result: None,
                                    error: Some(err),
                                },
                            },
                            Err(e) => ControlRespPayload {
                                ok: false,
                                result: None,
                                error: Some(format!("invalid MeshLaunchConfig: {e}")),
                            },
                        }
                    }
                    "mesh.game_lan.stop" => {
                        let status = state.stop_game_lan();
                        push_update = Some(status.clone());
                        ControlRespPayload {
                            ok: true,
                            result: Some(serde_json::to_value(status).unwrap_or(serde_json::Value::Null)),
                            error: None,
                        }
                    }
                    "mesh.stop_all" => {
                        let status = state.stop_all();
                        push_update = Some(status.clone());
                        ControlRespPayload {
                            ok: true,
                            result: Some(serde_json::to_value(status).unwrap_or(serde_json::Value::Null)),
                            error: None,
                        }
                    }
                    "mesh.export_toml" => match serde_json::from_value::<MeshLaunchConfig>(req.params) {
                        Ok(cfg) => ControlRespPayload {
                            ok: true,
                            result: Some(serde_json::json!({ "toml": cfg.to_toml() })),
                            error: None,
                        },
                        Err(e) => ControlRespPayload {
                            ok: false,
                            result: None,
                            error: Some(format!("invalid MeshLaunchConfig: {e}")),
                        },
                    },
                    "mesh.config.get" => ControlRespPayload {
                        ok: true,
                        result: Some(
                            serde_json::to_value(&state.user_config)
                                .unwrap_or(serde_json::Value::Null),
                        ),
                        error: None,
                    },
                    "mesh.config.set" => {
                        match serde_json::from_value::<EasyTierUserConfig>(req.params) {
                            Ok(mut cfg) => {
                                cfg.sanitize();
                                match cfg.validate() {
                                    Ok(warnings) => match save_easytier_config(&cfg) {
                                        Ok(()) => {
                                            state.user_config = cfg.clone();
                                            state.refresh_binary();
                                            push_update = Some(state.status());
                                            ControlRespPayload {
                                                ok: true,
                                                result: Some(serde_json::json!({
                                                    "config": cfg,
                                                    "warnings": warnings,
                                                })),
                                                error: None,
                                            }
                                        }
                                        Err(err) => ControlRespPayload {
                                            ok: false,
                                            result: None,
                                            error: Some(err),
                                        },
                                    },
                                    Err(err) => ControlRespPayload {
                                        ok: false,
                                        result: None,
                                        error: Some(err),
                                    },
                                }
                            }
                            Err(e) => ControlRespPayload {
                                ok: false,
                                result: None,
                                error: Some(format!("invalid EasyTierUserConfig: {e}")),
                            },
                        }
                    }
                    "mesh.config.reset" => {
                        let cfg = EasyTierUserConfig::default();
                        match save_easytier_config(&cfg) {
                            Ok(()) => {
                                state.user_config = cfg.clone();
                                state.refresh_binary();
                                push_update = Some(state.status());
                                ControlRespPayload {
                                    ok: true,
                                    result: Some(
                                        serde_json::to_value(&cfg)
                                            .unwrap_or(serde_json::Value::Null),
                                    ),
                                    error: None,
                                }
                            }
                            Err(err) => ControlRespPayload {
                                ok: false,
                                result: None,
                                error: Some(err),
                            },
                        }
                    }
                    other => ControlRespPayload {
                        ok: false,
                        result: None,
                        error: Some(format!("unknown RPC method: {other}")),
                    },
                };

                if let Ok(bytes) = encode_json(&resp) {
                    if write_frame(&mut writer, FrameKind::ControlResp, frame.req_id, &bytes)
                        .await
                        .is_err()
                    {
                        state.stop_all();
                        break;
                    }
                }
                if let Some(status) = push_update {
                    if push_status_and_ui(&mut writer, &status).await.is_err() {
                        state.stop_all();
                        break;
                    }
                }
            }
            FrameKind::UiAction => {
                if let Ok(action) = decode_json::<UiActionPayload>(&frame.payload) {
                    let res = match action.control_id.as_str() {
                        "btn_open_game_lan" => {
                            emit_host_action(&mut writer, "open_game_lan", action.value).await
                        }
                        "btn_open_config" => {
                            emit_host_action(&mut writer, "open_easytier_config", action.value)
                                .await
                        }
                        "btn_stop_voice" => {
                            let status = state.stop_voice();
                            if push_status_and_ui(&mut writer, &status).await.is_err() {
                                state.stop_all();
                                break;
                            }
                            emit_host_action(&mut writer, "stop_voice", action.value).await
                        }
                        "btn_stop_game_lan" => {
                            let status = state.stop_game_lan();
                            if push_status_and_ui(&mut writer, &status).await.is_err() {
                                state.stop_all();
                                break;
                            }
                            emit_host_action(&mut writer, "stop_game_lan", action.value).await
                        }
                        "btn_refresh" => {
                            let status = state.status();
                            if push_status_and_ui(&mut writer, &status).await.is_err() {
                                state.stop_all();
                                break;
                            }
                            emit_host_action(&mut writer, "refresh_status", action.value).await
                        }
                        _ => Ok(()),
                    };
                    if res.is_err() {
                        state.stop_all();
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    state.stop_all();
    ExitCode::SUCCESS
}
