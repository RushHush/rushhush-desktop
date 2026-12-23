//! Standalone `rushhush-plugin-screenshare` OS-IPC sidecar plugin binary.
//!
//! Runs completely out-of-process from `rushhush-desktop` so capture or encoding crashes
//! never disturb the host's real-time voice call:
//! - Authenticates with the host via 256-bit random `RUSHHUSH_PLUGIN_TOKEN` (`Hello`).
//! - Advertises `media.screen` capability and publishes `TextureCanvas` declarative UI specs.
//! - Handles `screenshare.list_sources` / `screenshare.start` / `screenshare.stop` /
//!   `screenshare.status` / `plugin.ping` RPCs over `ControlReq`/`ControlResp`.
//! - Writes captured RGBA8 frames into a double-buffered, seqlock-guarded OS shared-memory ring
//!   (`plugin_shm::ShmRingWriter`), notifying the host with `FrameKind::ShmFrame (9)` and
//!   delivering encoded `FrameKind::MediaVideo (8)` (and optional `FrameKind::MediaAudio (7)`).
//! - Bidirectional EOF self-cleanup: immediately stops capture, unlinks/releases OS shared memory,
//!   and exits cleanly whenever the host IPC pipe/socket disconnects.

mod capture;

use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rushhush_core::plugin_host::{
    build_screenshare_ui_specs, ScreenshareStartParams, ScreenshareStatus, CAP_MEDIA_SCREEN,
    SCREENSHARE_PLUGIN_ID,
};
use rushhush_core::plugin_ipc::{
    connect_ipc_client, decode_json, encode_json, encode_media_audio, encode_media_video,
    encode_shm_frame, read_frame, sanitize_canvas_id, write_frame, ControlReqPayload,
    ControlRespPayload, EventPayload, FrameKind, HelloPayload, MediaAudioFrame, MediaVideoFrame,
    ShmFramePayload, ShmPixelFormat, UiActionPayload, UiSpecPayload, VideoCodecId, ENV_PLUGIN_ID,
    ENV_PLUGIN_IPC, ENV_PLUGIN_TOKEN, MEDIA_AUDIO_FLAG_SCREEN_AUDIO, MEDIA_AUDIO_FLAG_SILENCE,
    PLUGIN_API_VERSION,
};
use rushhush_core::plugin_shm::{generate_shm_name, ShmRingWriter, DEFAULT_SHM_SLOTS};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::capture::{
    build_encoded_video_packet, build_synthetic_opus_audio_packet, CompositeCaptureBackend,
    ScreenCaptureBackend, SYNTHETIC_SOURCE_ID,
};

const DEFAULT_WIDTH: u32 = 640;
const DEFAULT_HEIGHT: u32 = 360;
const DEFAULT_FPS: u32 = 15;
const MIN_DIM: u32 = 64;
const MAX_CAPTURE_WIDTH: u32 = 1920;
const MAX_CAPTURE_HEIGHT: u32 = 1080;
const DEFAULT_CANVAS_ID: &str = "screenshare_preview";
const MAX_RECENT_LOGS: usize = 60;

struct OutboundFrame {
    kind: FrameKind,
    req_id: u32,
    payload: Vec<u8>,
}

struct ActiveCapture {
    stop_tx: oneshot::Sender<()>,
    task: JoinHandle<()>,
    shm_name: String,
    source_id: String,
    backend: String,
    width: u32,
    height: u32,
    fps: u32,
    codec: VideoCodecId,
    include_audio: bool,
    canvas_id: String,
    frames_sent: Arc<AtomicU64>,
}

struct ScreensharePluginState {
    backend: CompositeCaptureBackend,
    active: Option<ActiveCapture>,
    last_width: u32,
    last_height: u32,
    last_fps: u32,
    last_codec: VideoCodecId,
    last_canvas_id: String,
    recent_logs: Vec<String>,
}

impl ScreensharePluginState {
    fn new() -> Self {
        Self {
            backend: CompositeCaptureBackend::new(),
            active: None,
            last_width: DEFAULT_WIDTH,
            last_height: DEFAULT_HEIGHT,
            last_fps: DEFAULT_FPS,
            last_codec: VideoCodecId::Vp8,
            last_canvas_id: DEFAULT_CANVAS_ID.to_string(),
            recent_logs: Vec::new(),
        }
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        if self.recent_logs.len() >= MAX_RECENT_LOGS {
            self.recent_logs.remove(0);
        }
        self.recent_logs.push(msg.into());
    }

    fn status(&self) -> ScreenshareStatus {
        if let Some(act) = &self.active {
            ScreenshareStatus {
                backend: act.backend.clone(),
                sharing: true,
                source_id: Some(act.source_id.clone()),
                width: act.width,
                height: act.height,
                fps: act.fps,
                codec: act.codec,
                include_audio: act.include_audio,
                canvas_id: act.canvas_id.clone(),
                shm_name: Some(act.shm_name.clone()),
                frames_sent: act.frames_sent.load(Ordering::Relaxed),
                recent_logs: self.recent_logs.clone(),
            }
        } else {
            ScreenshareStatus {
                backend: self.backend.backend_name().to_string(),
                sharing: false,
                source_id: None,
                width: self.last_width,
                height: self.last_height,
                fps: self.last_fps,
                codec: self.last_codec,
                include_audio: false,
                canvas_id: self.last_canvas_id.clone(),
                shm_name: None,
                frames_sent: 0,
                recent_logs: self.recent_logs.clone(),
            }
        }
    }

    async fn stop_capture(&mut self) -> ScreenshareStatus {
        if let Some(act) = self.active.take() {
            let _ = act.stop_tx.send(());
            let _ = tokio::time::timeout(Duration::from_millis(500), act.task).await;
            self.push_log(format!("stopped capture (shm={})", act.shm_name));
        }
        self.status()
    }

    async fn start_capture(
        &mut self,
        params: ScreenshareStartParams,
        media_tx: mpsc::Sender<OutboundFrame>,
    ) -> Result<ScreenshareStatus, String> {
        // Stop any existing session first so previous SHM mapping is dropped & unlinked cleanly.
        let _ = self.stop_capture().await;

        let source_id = params
            .source_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| SYNTHETIC_SOURCE_ID.to_string());
        let width = (params.width.unwrap_or(DEFAULT_WIDTH).clamp(MIN_DIM, MAX_CAPTURE_WIDTH)) & !1;
        let height =
            (params.height.unwrap_or(DEFAULT_HEIGHT).clamp(MIN_DIM, MAX_CAPTURE_HEIGHT)) & !1;
        let fps = params.fps.unwrap_or(DEFAULT_FPS).clamp(1, 60);
        let codec = params.codec.unwrap_or(VideoCodecId::Vp8);
        let include_audio = params.include_audio;
        let canvas_id = params
            .canvas_id
            .filter(|s| sanitize_canvas_id(s))
            .unwrap_or_else(|| DEFAULT_CANVAS_ID.to_string());

        let shm_name = generate_shm_name("screenshare");
        let mut shm_writer =
            ShmRingWriter::create(&shm_name, DEFAULT_SHM_SLOTS, width, height)
                .map_err(|e| format!("failed to allocate OS shared memory ring: {e}"))?;

        let backend_label = self.backend.backend_for_source(&source_id).to_string();
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let frames_sent = Arc::new(AtomicU64::new(0));
        let frames_counter = Arc::clone(&frames_sent);

        let task_shm_name = shm_name.clone();
        let task_source_id = source_id.clone();
        let task_canvas_id = canvas_id.clone();
        let video_stream_id = format!("screen_video-{source_id}");
        let audio_stream_id = format!("screen_audio-{source_id}");

        let task = tokio::spawn(async move {
            let mut backend = CompositeCaptureBackend::new();
            let stride = width * 4;
            let mut rgba_buf = vec![0u8; (stride as usize) * (height as usize)];
            let frame_interval = Duration::from_millis((1000 / fps as u64).max(1));
            let mut ticker = tokio::time::interval(frame_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let started_at = Instant::now();
            let mut frame_idx = 0u64;

            loop {
                tokio::select! {
                    _ = &mut stop_rx => {
                        break;
                    }
                    _ = ticker.tick() => {
                        frame_idx = frame_idx.saturating_add(1);
                        if backend
                            .capture_rgba_frame(&task_source_id, width, height, frame_idx, &mut rgba_buf)
                            .is_err()
                        {
                            continue;
                        }
                        let Ok((slot_id, seq)) = shm_writer.write_next_frame(
                            width,
                            height,
                            stride,
                            ShmPixelFormat::Rgba8,
                            &rgba_buf,
                        ) else {
                            continue;
                        };
                        frames_counter.store(seq, Ordering::Relaxed);

                        let shm_note = ShmFramePayload {
                            shm_name: task_shm_name.clone(),
                            slot_id,
                            canvas_id: task_canvas_id.clone(),
                            width,
                            height,
                            seq,
                            stride,
                            pixel_format: ShmPixelFormat::Rgba8,
                        };
                        if let Ok(bytes) = encode_shm_frame(&shm_note) {
                            let _ = media_tx.try_send(OutboundFrame {
                                kind: FrameKind::ShmFrame,
                                req_id: 0,
                                payload: bytes,
                            });
                        }

                        let pts_ms = started_at.elapsed().as_millis() as u64;
                        let keyframe = frame_idx == 1 || (frame_idx % (fps as u64 * 2).max(1)) == 0;
                        let encoded = build_encoded_video_packet(codec, width, height, frame_idx, keyframe);
                        let video_frame = MediaVideoFrame {
                            stream_id: video_stream_id.clone(),
                            pts_ms,
                            keyframe,
                            codec,
                            payload: encoded,
                        };
                        if let Ok(bytes) = encode_media_video(&video_frame) {
                            let _ = media_tx.try_send(OutboundFrame {
                                kind: FrameKind::MediaVideo,
                                req_id: 0,
                                payload: bytes,
                            });
                        }

                        if include_audio {
                            let audio_frame = MediaAudioFrame {
                                stream_id: audio_stream_id.clone(),
                                timestamp_ms: pts_ms,
                                flags: MEDIA_AUDIO_FLAG_SCREEN_AUDIO | MEDIA_AUDIO_FLAG_SILENCE,
                                payload: build_synthetic_opus_audio_packet(),
                            };
                            if let Ok(bytes) = encode_media_audio(&audio_frame) {
                                let _ = media_tx.try_send(OutboundFrame {
                                    kind: FrameKind::MediaAudio,
                                    req_id: 0,
                                    payload: bytes,
                                });
                            }
                        }
                    }
                }
            }
            // Dropping `shm_writer` here immediately unmaps and unlinks the OS shared memory.
            drop(shm_writer);
        });

        self.last_width = width;
        self.last_height = height;
        self.last_fps = fps;
        self.last_codec = codec;
        self.last_canvas_id = canvas_id.clone();
        self.push_log(format!(
            "started capture source={source_id} {width}x{height}@{fps}fps codec={} shm={shm_name}",
            codec.mime_type()
        ));

        self.active = Some(ActiveCapture {
            stop_tx,
            task,
            shm_name,
            source_id,
            backend: backend_label,
            width,
            height,
            fps,
            codec,
            include_audio,
            canvas_id,
            frames_sent,
        });

        Ok(self.status())
    }
}

fn enqueue_status_and_ui(
    ctrl_tx: &mpsc::UnboundedSender<OutboundFrame>,
    status: &ScreenshareStatus,
) -> bool {
    let ev = EventPayload {
        event: "screenshare.status".to_string(),
        payload: serde_json::to_value(status).unwrap_or(serde_json::Value::Null),
    };
    if let Ok(bytes) = encode_json(&ev) {
        if ctrl_tx
            .send(OutboundFrame {
                kind: FrameKind::Event,
                req_id: 0,
                payload: bytes,
            })
            .is_err()
        {
            return false;
        }
    }
    for (slot, nodes) in build_screenshare_ui_specs(status) {
        let spec = UiSpecPayload { slot, nodes };
        if let Ok(bytes) = encode_json(&spec) {
            if ctrl_tx
                .send(OutboundFrame {
                    kind: FrameKind::UiSpec,
                    req_id: 0,
                    payload: bytes,
                })
                .is_err()
            {
                return false;
            }
        }
    }
    true
}

fn enqueue_host_action(
    ctrl_tx: &mpsc::UnboundedSender<OutboundFrame>,
    action: &str,
    value: serde_json::Value,
) -> bool {
    let ev = EventPayload {
        event: "host.action".to_string(),
        payload: serde_json::json!({
            "action": action,
            "value": value,
        }),
    };
    match encode_json(&ev) {
        Ok(bytes) => ctrl_tx
            .send(OutboundFrame {
                kind: FrameKind::Event,
                req_id: 0,
                payload: bytes,
            })
            .is_ok(),
        Err(_) => false,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let Ok(ipc_path) = std::env::var(ENV_PLUGIN_IPC) else {
        eprintln!("[rushhush-plugin-screenshare] missing {ENV_PLUGIN_IPC}");
        return ExitCode::from(2);
    };
    let plugin_id =
        std::env::var(ENV_PLUGIN_ID).unwrap_or_else(|_| SCREENSHARE_PLUGIN_ID.to_string());
    let Ok(token) = std::env::var(ENV_PLUGIN_TOKEN) else {
        eprintln!("[rushhush-plugin-screenshare] missing {ENV_PLUGIN_TOKEN}");
        return ExitCode::from(2);
    };

    let stream = match connect_ipc_client(&ipc_path).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[rushhush-plugin-screenshare] failed to connect to host IPC: {e}");
            return ExitCode::from(3);
        }
    };

    let (mut reader, mut writer) = tokio::io::split(stream);
    let hello = HelloPayload {
        plugin_id: plugin_id.clone(),
        api_version: PLUGIN_API_VERSION,
        token,
        capabilities: vec![CAP_MEDIA_SCREEN.to_string()],
    };
    let hello_bytes = match encode_json(&hello) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[rushhush-plugin-screenshare] failed to encode Hello: {e}");
            return ExitCode::from(4);
        }
    };
    if let Err(e) = write_frame(&mut writer, FrameKind::Hello, 0, &hello_bytes).await {
        eprintln!("[rushhush-plugin-screenshare] failed to send Hello: {e}");
        return ExitCode::from(4);
    }

    // Prioritized writer task: control responses & UI specs never block behind media frames.
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<OutboundFrame>();
    let (media_tx, mut media_rx) = mpsc::channel::<OutboundFrame>(32);
    let (writer_dead_tx, mut writer_dead_rx) = oneshot::channel::<()>();

    let writer_task = tokio::spawn(async move {
        loop {
            let next = tokio::select! {
                biased;
                maybe_ctrl = ctrl_rx.recv() => maybe_ctrl,
                maybe_media = media_rx.recv() => maybe_media,
            };
            let Some(frame) = next else {
                break;
            };
            if write_frame(&mut writer, frame.kind, frame.req_id, &frame.payload)
                .await
                .is_err()
            {
                let _ = writer_dead_tx.send(());
                break;
            }
        }
    });

    let mut state = ScreensharePluginState::new();
    let initial_status = state.status();
    if !enqueue_status_and_ui(&ctrl_tx, &initial_status) {
        let _ = state.stop_capture().await;
        return ExitCode::SUCCESS;
    }

    loop {
        let frame = tokio::select! {
            _ = &mut writer_dead_rx => {
                // Host write pipe broke -> clean up immediately.
                let _ = state.stop_capture().await;
                break;
            }
            res = read_frame(&mut reader) => match res {
                Ok(f) => f,
                Err(_) => {
                    // Host closed IPC or crashed -> self-cleanup SHM and exit cleanly.
                    let _ = state.stop_capture().await;
                    break;
                }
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
                            let _ = ctrl_tx.send(OutboundFrame {
                                kind: FrameKind::ControlResp,
                                req_id: frame.req_id,
                                payload: bytes,
                            });
                        }
                        continue;
                    }
                };

                let mut push_update: Option<ScreenshareStatus> = None;
                let resp = match req.method.as_str() {
                    "plugin.ping" => ControlRespPayload {
                        ok: true,
                        result: Some(serde_json::json!({
                            "pong": true,
                            "pluginId": plugin_id,
                        })),
                        error: None,
                    },
                    "screenshare.list_sources" => ControlRespPayload {
                        ok: true,
                        result: Some(serde_json::json!({
                            "sources": state.backend.list_sources(),
                        })),
                        error: None,
                    },
                    "screenshare.status" => {
                        let st = state.status();
                        push_update = Some(st.clone());
                        ControlRespPayload {
                            ok: true,
                            result: Some(serde_json::to_value(st).unwrap_or(serde_json::Value::Null)),
                            error: None,
                        }
                    }
                    "screenshare.start" => {
                        let params: ScreenshareStartParams = if req.params.is_null() {
                            ScreenshareStartParams::default()
                        } else {
                            match serde_json::from_value(req.params) {
                                Ok(p) => p,
                                Err(e) => {
                                    let resp = ControlRespPayload {
                                        ok: false,
                                        result: None,
                                        error: Some(format!("invalid ScreenshareStartParams: {e}")),
                                    };
                                    if let Ok(bytes) = encode_json(&resp) {
                                        let _ = ctrl_tx.send(OutboundFrame {
                                            kind: FrameKind::ControlResp,
                                            req_id: frame.req_id,
                                            payload: bytes,
                                        });
                                    }
                                    continue;
                                }
                            }
                        };
                        match state.start_capture(params, media_tx.clone()).await {
                            Ok(st) => {
                                push_update = Some(st.clone());
                                ControlRespPayload {
                                    ok: true,
                                    result: Some(
                                        serde_json::to_value(st).unwrap_or(serde_json::Value::Null),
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
                    "screenshare.stop" => {
                        let st = state.stop_capture().await;
                        push_update = Some(st.clone());
                        ControlRespPayload {
                            ok: true,
                            result: Some(serde_json::to_value(st).unwrap_or(serde_json::Value::Null)),
                            error: None,
                        }
                    }
                    other => ControlRespPayload {
                        ok: false,
                        result: None,
                        error: Some(format!("unknown RPC method: {other}")),
                    },
                };

                if let Ok(bytes) = encode_json(&resp) {
                    if ctrl_tx
                        .send(OutboundFrame {
                            kind: FrameKind::ControlResp,
                            req_id: frame.req_id,
                            payload: bytes,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                if let Some(st) = push_update {
                    if !enqueue_status_and_ui(&ctrl_tx, &st) {
                        break;
                    }
                }
            }
            FrameKind::UiAction => {
                if let Ok(action) = decode_json::<UiActionPayload>(&frame.payload) {
                    match action.control_id.as_str() {
                        "btn_start_screenshare" => {
                            if let Ok(st) = state
                                .start_capture(ScreenshareStartParams::default(), media_tx.clone())
                                .await
                            {
                                let _ = enqueue_status_and_ui(&ctrl_tx, &st);
                                let _ = enqueue_host_action(
                                    &ctrl_tx,
                                    "screenshare_started",
                                    serde_json::to_value(&st).unwrap_or(serde_json::Value::Null),
                                );
                            }
                        }
                        "btn_stop_screenshare" => {
                            let st = state.stop_capture().await;
                            let _ = enqueue_status_and_ui(&ctrl_tx, &st);
                            let _ = enqueue_host_action(
                                &ctrl_tx,
                                "screenshare_stopped",
                                serde_json::to_value(&st).unwrap_or(serde_json::Value::Null),
                            );
                        }
                        "btn_toggle_screenshare" => {
                            if state.active.is_some() {
                                let st = state.stop_capture().await;
                                let _ = enqueue_status_and_ui(&ctrl_tx, &st);
                                let _ = enqueue_host_action(
                                    &ctrl_tx,
                                    "screenshare_stopped",
                                    serde_json::to_value(&st).unwrap_or(serde_json::Value::Null),
                                );
                            } else if let Ok(st) = state
                                .start_capture(ScreenshareStartParams::default(), media_tx.clone())
                                .await
                            {
                                let _ = enqueue_status_and_ui(&ctrl_tx, &st);
                                let _ = enqueue_host_action(
                                    &ctrl_tx,
                                    "screenshare_started",
                                    serde_json::to_value(&st).unwrap_or(serde_json::Value::Null),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let _ = state.stop_capture().await;
    drop(ctrl_tx);
    drop(media_tx);
    let _ = tokio::time::timeout(Duration::from_millis(200), writer_task).await;
    ExitCode::SUCCESS
}
