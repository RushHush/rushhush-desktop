//! Pure-Rust WebRTC SFU voice & V2 screen-share client (`webrtc 0.17` + static `libopus` via `opus2 0.4`)
//! talking directly to RushHush's embedded pure-Go Pion WebRTC SFU over `/ws`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bytes::Bytes;
use opus2::{Application, Bitrate, Channels, Decoder, Encoder};
use tokio::sync::{mpsc, Mutex};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_VP8};
use webrtc::api::APIBuilder;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::signaling_state::RTCSignalingState;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

use crate::api_client::{IceServerConfig, MediaStreamKind};
use crate::audio_dsp::FRAME_SAMPLES;
use crate::audio_quality::AudioTier;
use crate::native_audio::PeerMixer;
use crate::plugin_ipc::VideoCodecId;

const OPUS_MAX_FRAME_SAMPLES: usize = FRAME_SAMPLES * 4; // up to 40ms @ 48kHz (1920 samples)

/// Remote screen-share video RTP packet received from the multi-track SFU.
#[derive(Debug, Clone)]
pub struct RemoteScreenVideoPacket {
    pub user_id: String,
    pub track_id: String,
    pub stream_id: String,
    pub mime_type: String,
    pub rtp_timestamp: u32,
    pub marker: bool,
    pub payload: Bytes,
}

/// Optional V2 multi-track SFU features gated by the `media.screen` capability.
#[derive(Default)]
pub struct SfuClientOptions {
    /// When `false` (default), video codecs are omitted so legacy audio-only SDP is unchanged.
    pub enable_media_screen: bool,
    /// Optional non-blocking sink receiving remote `screen_video` RTP packets when subscribed.
    pub screen_video_tx: Option<mpsc::Sender<RemoteScreenVideoPacket>>,
}

/// Classifies an incoming remote SFU track into `(MediaStreamKind, source_user_id)` matching
/// `rushhush-server/internal/sfu/sfu.go` (`audio-<uid>`, `screen_video-<uid>`, `screen_audio-<uid>`,
/// stream id `<uid>` or `screen-<uid>`).
pub fn classify_remote_track(
    codec_type: RTPCodecType,
    track_id: &str,
    stream_id: &str,
) -> (MediaStreamKind, String) {
    let has_screen = track_id.to_ascii_lowercase().contains("screen")
        || stream_id.to_ascii_lowercase().contains("screen");
    let kind = if codec_type == RTPCodecType::Video {
        MediaStreamKind::ScreenVideo
    } else if has_screen {
        MediaStreamKind::ScreenAudio
    } else {
        MediaStreamKind::Audio
    };

    let user_id = match kind {
        MediaStreamKind::Audio => {
            if !stream_id.is_empty() {
                stream_id.to_string()
            } else {
                track_id.trim_start_matches("audio-").to_string()
            }
        }
        MediaStreamKind::ScreenVideo => {
            if let Some(u) = stream_id.strip_prefix("screen-") {
                u.to_string()
            } else if let Some(u) = track_id.strip_prefix("screen_video-") {
                u.to_string()
            } else if !stream_id.is_empty() {
                stream_id.to_string()
            } else {
                track_id.to_string()
            }
        }
        MediaStreamKind::ScreenAudio => {
            if let Some(u) = stream_id.strip_prefix("screen-") {
                u.to_string()
            } else if let Some(u) = track_id.strip_prefix("screen_audio-") {
                u.to_string()
            } else if !stream_id.is_empty() {
                stream_id.to_string()
            } else {
                track_id.to_string()
            }
        }
    };
    (kind, user_id)
}

/// Builds the SFU `MediaEngine` with Opus PT 111 and (only when `enable_media_screen` is true)
/// VP8 PT 96 + H264 PT 102 matching `rushhush-server/internal/sfu/sfu.go`.
pub(crate) fn build_sfu_media_engine(enable_media_screen: bool) -> MediaEngine {
    let mut m = MediaEngine::default();
    let _ = m.register_codec(
        RTCRtpCodecParameters {
            capability: RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type: 111,
            ..Default::default()
        },
        RTPCodecType::Audio,
    );

    if enable_media_screen {
        let video_fb = vec![
            RTCPFeedback {
                typ: "goog-remb".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "ccm".to_owned(),
                parameter: "fir".to_owned(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "pli".to_owned(),
            },
        ];
        let _ = m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_VP8.to_owned(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: video_fb.clone(),
                },
                payload_type: 96,
                ..Default::default()
            },
            RTPCodecType::Video,
        );
        let _ = m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line:
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                            .to_owned(),
                    rtcp_feedback: video_fb,
                },
                payload_type: 102,
                ..Default::default()
            },
            RTPCodecType::Video,
        );
    }
    m
}

pub enum SfuCommand {
    Answer(String),
    ServerOffer(String),
    Candidate(RTCIceCandidateInit),
    PublishScreenVideo {
        codec: VideoCodecId,
        track_id: String,
        stream_id: String,
    },
    PushScreenVideoSample {
        data: Bytes,
        duration: Duration,
    },
    UnpublishScreenVideo,
    PublishScreenAudio {
        track_id: String,
        stream_id: String,
    },
    PushScreenAudioSample {
        data: Bytes,
        duration: Duration,
    },
    UnpublishScreenAudio,
    Close,
}

/// Lightweight cloneable sender for forwarding encoded screen video/audio samples from an
/// out-of-process sidecar (e.g. `rushhush.screenshare`) into an active [`SfuClientHandle`]
/// without transferring lifecycle ownership of the PeerConnection.
#[derive(Clone)]
pub struct SfuScreenMediaSender {
    cmd_tx: mpsc::UnboundedSender<SfuCommand>,
    media_screen_enabled: bool,
}

impl SfuScreenMediaSender {
    pub fn push_video(&self, data: impl Into<Bytes>, duration: Duration) {
        if !self.media_screen_enabled {
            return;
        }
        let _ = self.cmd_tx.send(SfuCommand::PushScreenVideoSample {
            data: data.into(),
            duration,
        });
    }

    pub fn push_audio(&self, data: impl Into<Bytes>, duration: Duration) {
        if !self.media_screen_enabled {
            return;
        }
        let _ = self.cmd_tx.send(SfuCommand::PushScreenAudioSample {
            data: data.into(),
            duration,
        });
    }
}

pub struct SfuClientHandle {
    pub channel_id: String,
    cmd_tx: mpsc::UnboundedSender<SfuCommand>,
    connected: Arc<AtomicBool>,
    media_screen_enabled: bool,
    target_tier: Arc<AtomicU8>,
    state_label: Arc<StdMutex<String>>,
}

impl SfuClientHandle {
    pub fn connect(
        channel_id: String,
        ice_servers: Vec<IceServerConfig>,
        ws_tx: mpsc::UnboundedSender<String>,
        mic_rx: mpsc::UnboundedReceiver<[f32; FRAME_SAMPLES]>,
        mixer: Arc<StdMutex<PeerMixer>>,
        initial_tier: AudioTier,
    ) -> Self {
        Self::connect_with_options(
            channel_id,
            ice_servers,
            ws_tx,
            mic_rx,
            mixer,
            initial_tier,
            SfuClientOptions::default(),
        )
    }

    pub fn connect_with_options(
        channel_id: String,
        ice_servers: Vec<IceServerConfig>,
        ws_tx: mpsc::UnboundedSender<String>,
        mut mic_rx: mpsc::UnboundedReceiver<[f32; FRAME_SAMPLES]>,
        mixer: Arc<StdMutex<PeerMixer>>,
        initial_tier: AudioTier,
        options: SfuClientOptions,
    ) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SfuCommand>();
        let connected = Arc::new(AtomicBool::new(false));
        let target_tier = Arc::new(AtomicU8::new(initial_tier.to_u8()));
        let state_label = Arc::new(StdMutex::new("连接中...".to_string()));
        let media_screen_enabled = options.enable_media_screen;
        let screen_video_tx = options.screen_video_tx;

        let conn_flag = Arc::clone(&connected);
        let tier_arc = Arc::clone(&target_tier);
        let state_arc = Arc::clone(&state_label);
        let ch_id = channel_id.clone();

        tokio::spawn(async move {
            let mut m = build_sfu_media_engine(media_screen_enabled);

            let mut registry = Registry::new();
            registry = match register_default_interceptors(registry, &mut m) {
                Ok(r) => r,
                Err(e) => {
                    set_label(&state_arc, format!("初始化失败: {e}"));
                    return;
                }
            };

            let api = APIBuilder::new()
                .with_media_engine(m)
                .with_interceptor_registry(registry)
                .build();

            let servers: Vec<RTCIceServer> = ice_servers
                .into_iter()
                .filter(|s| !s.urls.is_empty())
                .map(|s| RTCIceServer {
                    urls: s.urls,
                    ..Default::default()
                })
                .collect();

            let pc = match api
                .new_peer_connection(RTCConfiguration {
                    ice_servers: servers,
                    ..Default::default()
                })
                .await
            {
                Ok(p) => Arc::new(p),
                Err(e) => {
                    set_label(&state_arc, format!("建连失败: {e}"));
                    return;
                }
            };

            // Create outbound local Opus track.
            let local_track = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                    rtcp_feedback: vec![],
                },
                "audio-local".to_owned(),
                "rushhush-local".to_owned(),
            ));

            if let Err(e) = pc
                .add_track(Arc::clone(&local_track) as Arc<dyn TrackLocal + Send + Sync>)
                .await
            {
                set_label(&state_arc, format!("添加音轨失败: {e}"));
                return;
            }

            // Trickle local ICE candidates to server via WS.
            let ws_cand = ws_tx.clone();
            let ch_cand = ch_id.clone();
            pc.on_ice_candidate(Box::new(move |cand| {
                let ws_cand = ws_cand.clone();
                let ch_cand = ch_cand.clone();
                Box::pin(async move {
                    if let Some(c) = cand {
                        if let Ok(init) = c.to_json() {
                            send_ws_signal(
                                &ws_cand,
                                "sfu.candidate",
                                serde_json::json!({
                                    "channelId": ch_cand,
                                    "candidate": init,
                                }),
                            );
                        }
                    }
                })
            }));

            // Track connection state changes.
            let conn_st = Arc::clone(&conn_flag);
            let label_st = Arc::clone(&state_arc);
            pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
                let is_ok = s == RTCPeerConnectionState::Connected;
                conn_st.store(is_ok, Ordering::Relaxed);
                let txt = match s {
                    RTCPeerConnectionState::Connected => "已连接",
                    RTCPeerConnectionState::Connecting => "连接中...",
                    RTCPeerConnectionState::Disconnected => "已断开",
                    RTCPeerConnectionState::Failed => "连接失败",
                    RTCPeerConnectionState::Closed => "已关闭",
                    _ => "初始化...",
                };
                set_label(&label_st, txt.to_string());
                Box::pin(async {})
            }));

            // Receive remote peer tracks:
            // - Audio (legacy mic): decode via libopus (opus2 0.4) -> PeerMixer(user_id)
            // - ScreenAudio (when media.screen enabled): decode -> PeerMixer("screen-audio:<uid>")
            // - ScreenVideo (when media.screen enabled): forward RTP packets to screen_video_tx
            let mixer_rx = Arc::clone(&mixer);
            let screen_video_sink = screen_video_tx.clone();
            pc.on_track(Box::new(move |track, _, _| {
                let mixer_track = Arc::clone(&mixer_rx);
                let video_sink = screen_video_sink.clone();
                Box::pin(async move {
                    let track_id = track.id().to_string();
                    let stream_id = track.stream_id().to_string();
                    let (stream_kind, user_id) =
                        classify_remote_track(track.kind(), &track_id, &stream_id);
                    match stream_kind {
                        MediaStreamKind::Audio | MediaStreamKind::ScreenAudio => {
                            if stream_kind == MediaStreamKind::ScreenAudio && !media_screen_enabled {
                                return;
                            }
                            let mixer_key = if stream_kind == MediaStreamKind::ScreenAudio {
                                format!("screen-audio:{user_id}")
                            } else {
                                user_id
                            };
                            tokio::spawn(async move {
                                let Ok(mut decoder) = Decoder::new(48000, Channels::Mono) else {
                                    return;
                                };
                                let mut pcm_out = vec![0.0f32; 2880]; // up to 60ms mono
                                let mut reorder: HashMap<u16, Vec<u8>> = HashMap::new();
                                let mut next_seq: Option<u16> = None;
                                let mut last_frame_samples: usize = FRAME_SAMPLES * 2;
                                const REORDER_DEPTH: usize = 2;
                                const REORDER_CAP: usize = 64;

                                while let Ok((pkt, _)) = track.read_rtp().await {
                                    if pkt.payload.is_empty() {
                                        continue;
                                    }
                                    let seq = pkt.header.sequence_number;
                                    if let Some(expected) = next_seq {
                                        if seq_less(seq, expected) {
                                            continue;
                                        }
                                    }
                                    if reorder.len() >= REORDER_CAP && !reorder.contains_key(&seq) {
                                        if let Some(oldest) = next_available_seq(&reorder, next_seq.unwrap_or(seq)) {
                                            reorder.remove(&oldest);
                                        }
                                    }
                                    reorder.entry(seq).or_insert_with(|| pkt.payload.to_vec());

                                    for action in drain_reorder_buffer(&mut reorder, &mut next_seq, REORDER_DEPTH) {
                                        match action {
                                            ReorderAction::Packet(payload) => {
                                                if let Ok(samples) =
                                                    decoder.decode_float(&payload, &mut pcm_out, false)
                                                {
                                                    if samples > 0 {
                                                        last_frame_samples = samples.min(pcm_out.len());
                                                        for s in pcm_out[..samples].iter_mut() {
                                                            if !s.is_finite() {
                                                                *s = 0.0;
                                                            }
                                                        }
                                                        if let Ok(mut mx) = mixer_track.lock() {
                                                            mx.push_peer_pcm_48k(
                                                                &mixer_key,
                                                                &pcm_out[..samples],
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            ReorderAction::Conceal(gap) => {
                                                let plc_len = last_frame_samples
                                                    .clamp(FRAME_SAMPLES, pcm_out.len());
                                                for _ in 0..gap.min(3) {
                                                    if let Ok(samples) = decoder.decode_float(
                                                        &[],
                                                        &mut pcm_out[..plc_len],
                                                        false,
                                                    ) {
                                                        if samples > 0 {
                                                            for s in pcm_out[..samples].iter_mut() {
                                                                if !s.is_finite() {
                                                                    *s = 0.0;
                                                                }
                                                            }
                                                            if let Ok(mut mx) = mixer_track.lock() {
                                                                mx.push_peer_pcm_48k(
                                                                    &mixer_key,
                                                                    &pcm_out[..samples],
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Ok(mut mx) = mixer_track.lock() {
                                    mx.remove_peer(&mixer_key);
                                }
                            });
                        }
                        MediaStreamKind::ScreenVideo => {
                            if !media_screen_enabled {
                                return;
                            }
                            let mime_type = track.codec().capability.mime_type.clone();
                            tokio::spawn(async move {
                                while let Ok((pkt, _)) = track.read_rtp().await {
                                    if pkt.payload.is_empty() {
                                        continue;
                                    }
                                    if let Some(tx) = &video_sink {
                                        let _ = tx.try_send(RemoteScreenVideoPacket {
                                            user_id: user_id.clone(),
                                            track_id: track_id.clone(),
                                            stream_id: stream_id.clone(),
                                            mime_type: mime_type.clone(),
                                            rtp_timestamp: pkt.header.timestamp,
                                            marker: pkt.header.marker,
                                            payload: pkt.payload,
                                        });
                                    }
                                }
                            });
                        }
                    }
                })
            }));

            // Send initial SDP Offer to Go Pion SFU.
            let offer = match pc.create_offer(None).await {
                Ok(o) => o,
                Err(e) => {
                    set_label(&state_arc, format!("Offer失败: {e}"));
                    return;
                }
            };
            if let Err(e) = pc.set_local_description(offer.clone()).await {
                set_label(&state_arc, format!("本地SDP失败: {e}"));
                return;
            }
            send_ws_signal(
                &ws_tx,
                "sfu.offer",
                serde_json::json!({
                    "channelId": ch_id,
                    "sdp": offer.sdp,
                }),
            );

            // Spawn outbound Opus encoding loop supporting live 4-tier bitrate & 20ms/40ms hot switching.
            let encode_stop = Arc::new(AtomicBool::new(false));
            let enc_stop_clone = Arc::clone(&encode_stop);
            let enc_tier_arc = Arc::clone(&tier_arc);
            let out_track = Arc::clone(&local_track);
            tokio::spawn(async move {
                // Use RestrictedLowDelay (pure fullband CELT 48kHz) for voice tiers for lower
                // latency and fullband clarity via bundled libopus (opus2 0.4).
                let mut current_tier = AudioTier::from_u8(enc_tier_arc.load(Ordering::Relaxed));
                let Ok(mut encoder) = build_tier_encoder(current_tier) else {
                    return;
                };

                let mut pcm_i16 = [0i16; OPUS_MAX_FRAME_SAMPLES];
                let mut opus_buf = [0u8; 1500];
                let mut filled_frames: usize = 0;
                let mut energy_sum = 0.0f32;
                let mut hangover_frames: u32 = 0;
                let mut was_sending = false;

                while !enc_stop_clone.load(Ordering::Relaxed) {
                    let Some(frame10) = mic_rx.recv().await else {
                        break;
                    };

                    let desired = AudioTier::from_u8(enc_tier_arc.load(Ordering::Relaxed));
                    if desired != current_tier {
                        apply_tier_to_encoder(&mut encoder, current_tier, desired);
                        if desired.frame_10ms_count() != current_tier.frame_10ms_count() {
                            filled_frames = 0;
                            energy_sum = 0.0;
                        }
                        current_tier = desired;
                    }

                    let target_frames = current_tier.frame_10ms_count();
                    let target_samples = target_frames * FRAME_SAMPLES;
                    let offset = filled_frames * FRAME_SAMPLES;
                    for (i, s) in frame10.iter().enumerate() {
                        let limited = crate::native_audio::soft_limit(*s);
                        energy_sum += limited * limited;
                        pcm_i16[offset + i] =
                            (limited * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
                    }
                    filled_frames += 1;
                    if filled_frames < target_frames {
                        continue;
                    }
                    filled_frames = 0;

                    let rms = (energy_sum / target_samples as f32).sqrt();
                    energy_sum = 0.0;

                    // In speech tiers, apply gentle silence suppression with ~500ms hangover
                    // plus smooth 4ms fade-in / full-frame fade-out so speech edges never click.
                    if !current_tier.is_music() {
                        if rms >= 0.004 {
                            hangover_frames = if target_frames == 4 { 13 } else { 25 };
                            if !was_sending {
                                let fade_len = 192.min(target_samples);
                                for i in 0..fade_len {
                                    let w = (i + 1) as f32 / fade_len as f32;
                                    pcm_i16[i] = (pcm_i16[i] as f32 * w).round() as i16;
                                }
                                was_sending = true;
                            }
                        } else if hangover_frames > 0 {
                            hangover_frames -= 1;
                        } else if was_sending {
                            for i in 0..target_samples {
                                let w = 1.0 - (i + 1) as f32 / target_samples as f32;
                                pcm_i16[i] = (pcm_i16[i] as f32 * w).round() as i16;
                            }
                            was_sending = false;
                        } else {
                            continue;
                        }
                    } else {
                        was_sending = true;
                    }

                    if let Ok(len) = encoder.encode(&pcm_i16[..target_samples], &mut opus_buf) {
                        if len > 0 {
                            let sample = Sample {
                                data: Bytes::copy_from_slice(&opus_buf[..len]),
                                duration: Duration::from_millis(current_tier.frame_ms() as u64),
                                ..Default::default()
                            };
                            let _ = out_track.write_sample(&sample).await;
                        }
                    }
                }
            });

            // Signaling command loop (answers, renegotiation offers, trickle ICE, screen publish/unpublish).
            let remote_set = Arc::new(AtomicBool::new(false));
            let pending_cands: Arc<Mutex<Vec<RTCIceCandidateInit>>> =
                Arc::new(Mutex::new(Vec::new()));
            let mut screen_video_pub: Option<(Arc<TrackLocalStaticSample>, Arc<RTCRtpSender>)> =
                None;
            let mut screen_audio_pub: Option<(Arc<TrackLocalStaticSample>, Arc<RTCRtpSender>)> =
                None;
            let mut renegotiate_pending = false;

            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    SfuCommand::Answer(sdp) => match RTCSessionDescription::answer(sdp) {
                        Ok(desc) => match pc.set_remote_description(desc).await {
                            Ok(()) => {
                                remote_set.store(true, Ordering::Relaxed);
                                flush_candidates(&pc, &pending_cands).await;
                                if renegotiate_pending {
                                    send_renegotiate_offer(
                                        &pc,
                                        &ws_tx,
                                        &ch_id,
                                        &mut renegotiate_pending,
                                    )
                                    .await;
                                }
                            }
                            Err(e) => {
                                eprintln!("[sfu_client] set_remote_description(answer) failed: {e}");
                                set_label(&state_arc, format!("Answer失败: {e}"));
                            }
                        },
                        Err(e) => {
                            eprintln!("[sfu_client] invalid answer SDP: {e}");
                            set_label(&state_arc, format!("Answer SDP异常: {e}"));
                        }
                    },
                    SfuCommand::ServerOffer(sdp) => {
                        // Server is the polite peer on glare (rolls back its offer and answers
                        // ours, then re-offers). Ignore colliding server offers while waiting for
                        // an answer to our own in-place renegotiation offer.
                        if pc.signaling_state() == RTCSignalingState::HaveLocalOffer {
                            continue;
                        }
                        match RTCSessionDescription::offer(sdp) {
                            Ok(desc) => match pc.set_remote_description(desc).await {
                                Ok(()) => {
                                    remote_set.store(true, Ordering::Relaxed);
                                    flush_candidates(&pc, &pending_cands).await;
                                    match pc.create_answer(None).await {
                                        Ok(ans) => match pc.set_local_description(ans.clone()).await {
                                            Ok(()) => {
                                                send_ws_signal(
                                                    &ws_tx,
                                                    "sfu.answer",
                                                    serde_json::json!({
                                                        "channelId": ch_id,
                                                        "sdp": ans.sdp,
                                                    }),
                                                );
                                                if renegotiate_pending {
                                                    send_renegotiate_offer(
                                                        &pc,
                                                        &ws_tx,
                                                        &ch_id,
                                                        &mut renegotiate_pending,
                                                    )
                                                    .await;
                                                }
                                            }
                                            Err(e) => {
                                                eprintln!("[sfu_client] set_local_description(reneg answer) failed: {e}");
                                                set_label(&state_arc, format!("重协商本地SDP失败: {e}"));
                                            }
                                        },
                                        Err(e) => {
                                            eprintln!("[sfu_client] create_answer(reneg) failed: {e}");
                                            set_label(&state_arc, format!("重协商Answer失败: {e}"));
                                        }
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[sfu_client] set_remote_description(server offer) failed: {e}");
                                    set_label(&state_arc, format!("重协商Offer失败: {e}"));
                                }
                            },
                            Err(e) => {
                                eprintln!("[sfu_client] invalid server offer SDP: {e}");
                                set_label(&state_arc, format!("Offer SDP异常: {e}"));
                            }
                        }
                    }
                    SfuCommand::Candidate(cand) => {
                        if !remote_set.load(Ordering::Relaxed) {
                            pending_cands.lock().await.push(cand);
                        } else {
                            let _ = pc.add_ice_candidate(cand).await;
                        }
                    }
                    SfuCommand::PublishScreenVideo {
                        codec,
                        track_id,
                        stream_id,
                    } => {
                        if !media_screen_enabled {
                            continue;
                        }
                        if let Some((_, old_sender)) = screen_video_pub.take() {
                            let _ = pc.remove_track(&old_sender).await;
                        }
                        let cap = match codec {
                            VideoCodecId::H264 => RTCRtpCodecCapability {
                                mime_type: MIME_TYPE_H264.to_owned(),
                                clock_rate: 90000,
                                channels: 0,
                                sdp_fmtp_line:
                                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                                        .to_owned(),
                                rtcp_feedback: vec![],
                            },
                            VideoCodecId::Vp8 | VideoCodecId::RawRgba => RTCRtpCodecCapability {
                                mime_type: MIME_TYPE_VP8.to_owned(),
                                clock_rate: 90000,
                                channels: 0,
                                sdp_fmtp_line: String::new(),
                                rtcp_feedback: vec![],
                            },
                        };
                        let video_track = Arc::new(TrackLocalStaticSample::new(
                            cap,
                            track_id.clone(),
                            stream_id,
                        ));
                        match pc
                            .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
                            .await
                        {
                            Ok(sender) => {
                                screen_video_pub = Some((video_track, sender));
                                send_ws_signal(
                                    &ws_tx,
                                    "media.publish",
                                    serde_json::json!({
                                        "channelId": ch_id,
                                        "streamKind": MediaStreamKind::ScreenVideo.as_str(),
                                        "trackId": track_id,
                                    }),
                                );
                                send_renegotiate_offer(
                                    &pc,
                                    &ws_tx,
                                    &ch_id,
                                    &mut renegotiate_pending,
                                )
                                .await;
                            }
                            Err(e) => {
                                eprintln!("[sfu_client] publish screen_video add_track failed: {e}");
                            }
                        }
                    }
                    SfuCommand::PushScreenVideoSample { data, duration } => {
                        if let Some((track, _)) = &screen_video_pub {
                            let sample = Sample {
                                data,
                                duration,
                                ..Default::default()
                            };
                            let _ = track.write_sample(&sample).await;
                        }
                    }
                    SfuCommand::UnpublishScreenVideo => {
                        if let Some((_, sender)) = screen_video_pub.take() {
                            send_ws_signal(
                                &ws_tx,
                                "media.unpublish",
                                serde_json::json!({
                                    "channelId": ch_id,
                                    "streamKind": MediaStreamKind::ScreenVideo.as_str(),
                                }),
                            );
                            let _ = pc.remove_track(&sender).await;
                            send_renegotiate_offer(
                                &pc,
                                &ws_tx,
                                &ch_id,
                                &mut renegotiate_pending,
                            )
                            .await;
                        }
                    }
                    SfuCommand::PublishScreenAudio {
                        track_id,
                        stream_id,
                    } => {
                        if !media_screen_enabled {
                            continue;
                        }
                        if let Some((_, old_sender)) = screen_audio_pub.take() {
                            let _ = pc.remove_track(&old_sender).await;
                        }
                        let audio_track = Arc::new(TrackLocalStaticSample::new(
                            RTCRtpCodecCapability {
                                mime_type: MIME_TYPE_OPUS.to_owned(),
                                clock_rate: 48000,
                                channels: 2,
                                sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                                rtcp_feedback: vec![],
                            },
                            track_id.clone(),
                            stream_id,
                        ));
                        match pc
                            .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal + Send + Sync>)
                            .await
                        {
                            Ok(sender) => {
                                screen_audio_pub = Some((audio_track, sender));
                                send_ws_signal(
                                    &ws_tx,
                                    "media.publish",
                                    serde_json::json!({
                                        "channelId": ch_id,
                                        "streamKind": MediaStreamKind::ScreenAudio.as_str(),
                                        "trackId": track_id,
                                    }),
                                );
                                send_renegotiate_offer(
                                    &pc,
                                    &ws_tx,
                                    &ch_id,
                                    &mut renegotiate_pending,
                                )
                                .await;
                            }
                            Err(e) => {
                                eprintln!("[sfu_client] publish screen_audio add_track failed: {e}");
                            }
                        }
                    }
                    SfuCommand::PushScreenAudioSample { data, duration } => {
                        if let Some((track, _)) = &screen_audio_pub {
                            let sample = Sample {
                                data,
                                duration,
                                ..Default::default()
                            };
                            let _ = track.write_sample(&sample).await;
                        }
                    }
                    SfuCommand::UnpublishScreenAudio => {
                        if let Some((_, sender)) = screen_audio_pub.take() {
                            send_ws_signal(
                                &ws_tx,
                                "media.unpublish",
                                serde_json::json!({
                                    "channelId": ch_id,
                                    "streamKind": MediaStreamKind::ScreenAudio.as_str(),
                                }),
                            );
                            let _ = pc.remove_track(&sender).await;
                            send_renegotiate_offer(
                                &pc,
                                &ws_tx,
                                &ch_id,
                                &mut renegotiate_pending,
                            )
                            .await;
                        }
                    }
                    SfuCommand::Close => {
                        break;
                    }
                }
            }

            encode_stop.store(true, Ordering::Relaxed);
            send_ws_signal(
                &ws_tx,
                "sfu.leave",
                serde_json::json!({ "channelId": ch_id }),
            );
            let _ = pc.close().await;
            conn_flag.store(false, Ordering::Relaxed);
        });

        Self {
            channel_id,
            cmd_tx,
            connected,
            media_screen_enabled,
            target_tier,
            state_label,
        }
    }

    pub fn media_screen_enabled(&self) -> bool {
        self.media_screen_enabled
    }

    /// Returns a cloneable sender for pushing encoded screen video/audio frames into this SFU
    /// session from background IPC media sinks.
    pub fn screen_media_sender(&self) -> SfuScreenMediaSender {
        SfuScreenMediaSender {
            cmd_tx: self.cmd_tx.clone(),
            media_screen_enabled: self.media_screen_enabled,
        }
    }

    /// Announces and attaches a local `screen_video-<uid>` track in stream `screen-<uid>`
    /// (gated by `media.screen` capability). Does not disturb the voice microphone track.
    pub fn publish_screen_video(&self, codec: VideoCodecId, local_user_id: &str) {
        if !self.media_screen_enabled {
            return;
        }
        let uid = if local_user_id.trim().is_empty() {
            "local"
        } else {
            local_user_id.trim()
        };
        let _ = self.cmd_tx.send(SfuCommand::PublishScreenVideo {
            codec,
            track_id: format!("screen_video-{uid}"),
            stream_id: format!("screen-{uid}"),
        });
    }

    pub fn push_screen_video_sample(&self, data: impl Into<Bytes>, duration: Duration) {
        if !self.media_screen_enabled {
            return;
        }
        let _ = self.cmd_tx.send(SfuCommand::PushScreenVideoSample {
            data: data.into(),
            duration,
        });
    }

    /// Stops publishing `screen_video` and triggers in-place renegotiation while keeping voice live.
    pub fn unpublish_screen_video(&self) {
        let _ = self.cmd_tx.send(SfuCommand::UnpublishScreenVideo);
    }

    /// Announces and attaches a local `screen_audio-<uid>` track in stream `screen-<uid>`.
    pub fn publish_screen_audio(&self, local_user_id: &str) {
        if !self.media_screen_enabled {
            return;
        }
        let uid = if local_user_id.trim().is_empty() {
            "local"
        } else {
            local_user_id.trim()
        };
        let _ = self.cmd_tx.send(SfuCommand::PublishScreenAudio {
            track_id: format!("screen_audio-{uid}"),
            stream_id: format!("screen-{uid}"),
        });
    }

    pub fn push_screen_audio_sample(&self, data: impl Into<Bytes>, duration: Duration) {
        if !self.media_screen_enabled {
            return;
        }
        let _ = self.cmd_tx.send(SfuCommand::PushScreenAudioSample {
            data: data.into(),
            duration,
        });
    }

    /// Stops publishing `screen_audio` while keeping microphone voice unaffected.
    pub fn unpublish_screen_audio(&self) {
        let _ = self.cmd_tx.send(SfuCommand::UnpublishScreenAudio);
    }

    pub fn set_audio_tier(&self, tier: AudioTier) {
        self.target_tier.store(tier.to_u8(), Ordering::Relaxed);
    }

    pub fn current_tier(&self) -> AudioTier {
        AudioTier::from_u8(self.target_tier.load(Ordering::Relaxed))
    }

    pub fn handle_answer(&self, sdp: String) {
        let _ = self.cmd_tx.send(SfuCommand::Answer(sdp));
    }

    pub fn handle_server_offer(&self, sdp: String) {
        let _ = self.cmd_tx.send(SfuCommand::ServerOffer(sdp));
    }

    pub fn handle_candidate(&self, raw: serde_json::Value) {
        if let Ok(cand) = serde_json::from_value::<RTCIceCandidateInit>(raw) {
            if !cand.candidate.is_empty() {
                let _ = self.cmd_tx.send(SfuCommand::Candidate(cand));
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub fn status_label(&self) -> String {
        self.state_label
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn close(&self) {
        let _ = self.cmd_tx.send(SfuCommand::Close);
    }
}

impl Drop for SfuClientHandle {
    fn drop(&mut self) {
        self.close();
    }
}

async fn flush_candidates(
    pc: &Arc<RTCPeerConnection>,
    pending: &Arc<Mutex<Vec<RTCIceCandidateInit>>>,
) {
    let list = std::mem::take(&mut *pending.lock().await);
    for c in list {
        let _ = pc.add_ice_candidate(c).await;
    }
}

async fn send_renegotiate_offer(
    pc: &Arc<RTCPeerConnection>,
    ws_tx: &mpsc::UnboundedSender<String>,
    ch_id: &str,
    renegotiate_pending: &mut bool,
) {
    if pc.signaling_state() != RTCSignalingState::Stable {
        *renegotiate_pending = true;
        return;
    }
    *renegotiate_pending = false;
    if let Ok(offer) = pc.create_offer(None).await {
        if pc.set_local_description(offer.clone()).await.is_ok() {
            send_ws_signal(
                ws_tx,
                "sfu.offer",
                serde_json::json!({
                    "channelId": ch_id,
                    "sdp": offer.sdp,
                }),
            );
        }
    }
}

#[inline]
fn seq_less(a: u16, b: u16) -> bool {
    let diff = b.wrapping_sub(a);
    diff > 0 && diff < 32_768
}

#[derive(Debug, PartialEq, Eq)]
enum ReorderAction {
    Packet(Vec<u8>),
    Conceal(u16),
}

fn pick_initial_seq(reorder: &HashMap<u16, Vec<u8>>) -> Option<u16> {
    reorder
        .keys()
        .copied()
        .reduce(|best, s| if seq_less(s, best) { s } else { best })
}

fn next_available_seq(reorder: &HashMap<u16, Vec<u8>>, expected: u16) -> Option<u16> {
    reorder
        .keys()
        .copied()
        .min_by_key(|&s| s.wrapping_sub(expected))
}

fn drain_reorder_buffer(
    reorder: &mut HashMap<u16, Vec<u8>>,
    next_seq: &mut Option<u16>,
    depth: usize,
) -> Vec<ReorderAction> {
    let mut actions = Vec::new();
    loop {
        if next_seq.is_none() {
            if reorder.len() < depth {
                break;
            }
            *next_seq = pick_initial_seq(reorder);
        }
        let Some(expected) = *next_seq else {
            break;
        };
        if let Some(payload) = reorder.remove(&expected) {
            actions.push(ReorderAction::Packet(payload));
            *next_seq = Some(expected.wrapping_add(1));
        } else if reorder.len() >= depth {
            let Some(avail_seq) = next_available_seq(reorder, expected) else {
                break;
            };
            let gap = avail_seq.wrapping_sub(expected);
            if gap <= 3 {
                actions.push(ReorderAction::Conceal(gap));
            }
            *next_seq = Some(avail_seq);
        } else {
            break;
        }
    }
    actions
}

fn send_ws_signal(tx: &mpsc::UnboundedSender<String>, event_type: &str, payload: serde_json::Value) {
    let msg = serde_json::json!({
        "id": "sfu",
        "type": event_type,
        "ts": 0,
        "payload": payload,
    });
    let _ = tx.send(msg.to_string());
}

fn set_label(arc: &Arc<StdMutex<String>>, text: String) {
    if let Ok(mut g) = arc.lock() {
        *g = text;
    }
}

pub(crate) fn build_tier_encoder(tier: AudioTier) -> Result<Encoder, opus2::Error> {
    let app = if tier.is_music() {
        Application::Audio
    } else {
        Application::LowDelay
    };
    let mut enc = Encoder::new(48000, Channels::Mono, app)?;
    enc.set_bitrate(Bitrate::Bits(tier.bitrate_bps()))?;
    enc.set_inband_fec(tier.use_inband_fec())?;
    enc.set_packet_loss_perc(if tier.use_inband_fec() { 10 } else { 0 })?;
    enc.set_dtx(false)?;
    Ok(enc)
}

pub(crate) fn apply_tier_to_encoder(encoder: &mut Encoder, current: AudioTier, desired: AudioTier) {
    if current.is_music() == desired.is_music() {
        let _ = encoder.set_bitrate(Bitrate::Bits(desired.bitrate_bps()));
        let _ = encoder.set_inband_fec(desired.use_inband_fec());
        let _ = encoder.set_packet_loss_perc(if desired.use_inband_fec() { 10 } else { 0 });
    } else if let Ok(rebuilt) = build_tier_encoder(desired) {
        *encoder = rebuilt;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sinad_1khz(samples: &[f32]) -> f64 {
        let n = samples.len();
        let freq = 1000.0f64;
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, &x) in samples.iter().enumerate() {
            let ang = 2.0 * std::f64::consts::PI * freq * (i as f64) / 48000.0;
            re += (x as f64) * ang.cos();
            im += (x as f64) * ang.sin();
        }
        let a = 2.0 * re / n as f64;
        let b = 2.0 * im / n as f64;
        let sig_pow = 0.5 * (a * a + b * b);
        let mut err_pow = 0.0f64;
        for (i, &x) in samples.iter().enumerate() {
            let ang = 2.0 * std::f64::consts::PI * freq * (i as f64) / 48000.0;
            let fit = a * ang.cos() + b * ang.sin();
            let e = (x as f64) - fit;
            err_pow += e * e;
        }
        err_pow /= n as f64;
        10.0 * (sig_pow / err_pow.max(1e-18)).log10()
    }

    #[test]
    fn libopus_four_tiers_quality_and_live_hot_switch() {
        let mut dec = Decoder::new(48000, Channels::Mono).expect("decoder");
        let mut pkt = [0u8; 1500];
        let mut decoded = [0.0f32; 2880]; // 60ms max

        // 1. Test every tier independently with a continuous-phase 1kHz sine wave and assert SINAD.
        let cases = [
            (AudioTier::Low, 32.0),
            (AudioTier::Voice, 38.0),
            (AudioTier::High, 40.0),
            (AudioTier::Music, 42.0),
        ];
        for (tier, min_sinad_db) in cases {
            let mut enc = build_tier_encoder(tier).expect("encoder");
            let mut tier_dec = Decoder::new(48000, Channels::Mono).expect("decoder");
            let frame_samples = tier.frame_10ms_count() * FRAME_SAMPLES;
            let mut pcm = vec![0i16; frame_samples];
            let mut steady = Vec::new();
            for frame_idx in 0..30 {
                for (i, s) in pcm.iter_mut().enumerate() {
                    let t = (frame_idx * frame_samples + i) as f64 / 48000.0;
                    *s = ((2.0 * std::f64::consts::PI * 1000.0 * t).sin() * 16_384.0).round() as i16;
                }
                let n = enc.encode(&pcm, &mut pkt).expect("encode");
                assert!(n > 3, "tier {tier:?} frame {frame_idx} too small: {n}");
                let samples = tier_dec
                    .decode_float(&pkt[..n], &mut decoded, false)
                    .expect("decode");
                assert_eq!(samples, frame_samples);
                assert!(decoded[..samples].iter().all(|s| s.is_finite()));
                let max_abs = decoded[..samples]
                    .iter()
                    .fold(0.0f32, |acc, s| acc.max(s.abs()));
                let rms = (decoded[..samples].iter().map(|s| s * s).sum::<f32>() / samples as f32)
                    .sqrt();
                assert!(
                    max_abs < 0.65,
                    "tier {tier:?} frame {frame_idx} overshot: max_abs={max_abs} rms={rms}"
                );
                if frame_idx >= 1 {
                    assert!(
                        rms > 0.15,
                        "tier {tier:?} frame {frame_idx} too quiet/attenuated: rms={rms} max_abs={max_abs}"
                    );
                }
                if frame_idx >= 5 {
                    steady.extend_from_slice(&decoded[..samples]);
                }
            }
            let sinad = sinad_1khz(&steady);
            assert!(
                sinad > min_sinad_db,
                "tier {tier:?} SINAD too low: {sinad:.2} dB (expected > {min_sinad_db:.1} dB)"
            );
            // Verify libopus PLC decode_float(&[]) produces bounded finite samples.
            let plc_samples = tier_dec
                .decode_float(&[], &mut decoded[..960], false)
                .expect("plc decode_float");
            assert_eq!(plc_samples, 960);
            assert!(decoded[..plc_samples]
                .iter()
                .all(|s| s.is_finite() && s.abs() <= 1.0));
        }

        // 2. Test live hot-switching Low(40ms) -> Voice(20ms) -> High(20ms) -> Music(20ms) -> Low(40ms)
        // into the SAME decoder instance with zero disconnect or panic.
        let sequence = [
            AudioTier::Low,
            AudioTier::Voice,
            AudioTier::High,
            AudioTier::Music,
            AudioTier::Low,
        ];
        let mut cur = sequence[0];
        let mut enc = build_tier_encoder(cur).expect("enc");
        for next in sequence {
            if next != cur {
                apply_tier_to_encoder(&mut enc, cur, next);
                cur = next;
            }
            let frame_samples = cur.frame_10ms_count() * FRAME_SAMPLES;
            let mut pcm = vec![0i16; frame_samples];
            for (i, s) in pcm.iter_mut().enumerate() {
                let t = i as f32 / 48000.0;
                *s = ((2.0 * std::f32::consts::PI * 660.0 * t).sin() * 10_000.0) as i16;
            }
            let n = enc.encode(&pcm, &mut pkt).expect("hot-switch encode");
            let samples = dec
                .decode_float(&pkt[..n], &mut decoded, false)
                .expect("hot-switch decode");
            assert_eq!(samples, frame_samples);
            assert!(decoded[..samples].iter().all(|s| s.is_finite()));
        }
    }

    #[test]
    fn rtp_reorder_handles_u16_wraparound() {
        for input in [vec![65534u16, 65535, 0, 1], vec![65535u16, 65534, 1, 0]] {
            let mut reorder: HashMap<u16, Vec<u8>> = HashMap::new();
            let mut next_seq: Option<u16> = None;
            let mut emitted: Vec<u16> = Vec::new();
            for seq in input {
                if let Some(expected) = next_seq {
                    if seq_less(seq, expected) {
                        continue;
                    }
                }
                reorder.entry(seq).or_insert_with(|| seq.to_be_bytes().to_vec());
                for action in drain_reorder_buffer(&mut reorder, &mut next_seq, 2) {
                    if let ReorderAction::Packet(p) = action {
                        emitted.push(u16::from_be_bytes([p[0], p[1]]));
                    }
                }
            }
            // Flush final buffered packet for assertion completeness.
            for action in drain_reorder_buffer(&mut reorder, &mut next_seq, 1) {
                if let ReorderAction::Packet(p) = action {
                    emitted.push(u16::from_be_bytes([p[0], p[1]]));
                }
            }
            assert_eq!(emitted, vec![65534, 65535, 0, 1]);
        }
    }

    #[test]
    fn classify_remote_tracks_matches_server_sfu_contract() {
        assert_eq!(
            classify_remote_track(RTPCodecType::Audio, "audio-u_alice", "u_alice"),
            (MediaStreamKind::Audio, "u_alice".to_string())
        );
        assert_eq!(
            classify_remote_track(RTPCodecType::Audio, "audio-u_bob", ""),
            (MediaStreamKind::Audio, "u_bob".to_string())
        );
        assert_eq!(
            classify_remote_track(RTPCodecType::Video, "screen_video-u_alice", "screen-u_alice"),
            (MediaStreamKind::ScreenVideo, "u_alice".to_string())
        );
        assert_eq!(
            classify_remote_track(RTPCodecType::Audio, "screen_audio-u_alice", "screen-u_alice"),
            (MediaStreamKind::ScreenAudio, "u_alice".to_string())
        );
        assert_eq!(
            classify_remote_track(RTPCodecType::Video, "screen_video-u_carol", ""),
            (MediaStreamKind::ScreenVideo, "u_carol".to_string())
        );
    }

    #[tokio::test]
    async fn sfu_media_engine_gates_vp8_h264_by_media_screen_capability() {
        // Legacy audio-only client must NOT advertise VP8/H264 video codecs in SDP.
        let m_audio = build_sfu_media_engine(false);
        let api_audio = APIBuilder::new().with_media_engine(m_audio).build();
        let pc_audio = api_audio
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap();
        let mic = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48000,
                channels: 2,
                ..Default::default()
            },
            "audio-local".to_owned(),
            "rushhush-local".to_owned(),
        ));
        pc_audio
            .add_track(mic as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .unwrap();
        let offer_audio = pc_audio.create_offer(None).await.unwrap();
        assert!(offer_audio.sdp.contains("opus/48000"));
        assert!(!offer_audio.sdp.contains("VP8/90000"));
        assert!(!offer_audio.sdp.contains("H264/90000"));
        let _ = pc_audio.close().await;

        // media.screen-enabled client negotiates Opus (111) + VP8 (96) + H264 (102).
        let m_screen = build_sfu_media_engine(true);
        let api_screen = APIBuilder::new().with_media_engine(m_screen).build();
        let pc_screen = api_screen
            .new_peer_connection(RTCConfiguration::default())
            .await
            .unwrap();
        let vid = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_VP8.to_owned(),
                clock_rate: 90000,
                ..Default::default()
            },
            "screen_video-u_me".to_owned(),
            "screen-u_me".to_owned(),
        ));
        pc_screen
            .add_track(vid as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .unwrap();
        let offer_screen = pc_screen.create_offer(None).await.unwrap();
        assert!(offer_screen.sdp.contains("VP8/90000"));
        assert!(offer_screen.sdp.contains("a=rtpmap:96 VP8/90000"));
        assert!(offer_screen.sdp.contains("a=rtpmap:102 H264/90000"));
        let _ = pc_screen.close().await;
    }
}
