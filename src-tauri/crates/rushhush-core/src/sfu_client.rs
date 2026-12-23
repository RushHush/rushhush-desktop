//! Pure-Rust WebRTC SFU voice client (`webrtc 0.17` + `mousiki 0.2` Opus)
//! talking directly to RushHush's embedded pure-Go Pion WebRTC SFU over `/ws`.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bytes::Bytes;
use mousiki::{Application, Bitrate, Channels, Decoder, Encoder};
use tokio::sync::{mpsc, Mutex};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_OPUS};
use webrtc::api::APIBuilder;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

use crate::api_client::IceServerConfig;
use crate::audio_dsp::FRAME_SAMPLES;
use crate::audio_quality::AudioTier;
use crate::native_audio::PeerMixer;

const OPUS_MAX_FRAME_SAMPLES: usize = FRAME_SAMPLES * 4; // up to 40ms @ 48kHz (1920 samples)

pub enum SfuCommand {
    Answer(String),
    ServerOffer(String),
    Candidate(RTCIceCandidateInit),
    Close,
}

pub struct SfuClientHandle {
    pub channel_id: String,
    cmd_tx: mpsc::UnboundedSender<SfuCommand>,
    connected: Arc<AtomicBool>,
    target_tier: Arc<AtomicU8>,
    state_label: Arc<StdMutex<String>>,
}

impl SfuClientHandle {
    pub fn connect(
        channel_id: String,
        ice_servers: Vec<IceServerConfig>,
        ws_tx: mpsc::UnboundedSender<String>,
        mut mic_rx: mpsc::UnboundedReceiver<[f32; FRAME_SAMPLES]>,
        mixer: Arc<StdMutex<PeerMixer>>,
        initial_tier: AudioTier,
    ) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SfuCommand>();
        let connected = Arc::new(AtomicBool::new(false));
        let target_tier = Arc::new(AtomicU8::new(initial_tier.to_u8()));
        let state_label = Arc::new(StdMutex::new("连接中...".to_string()));

        let conn_flag = Arc::clone(&connected);
        let tier_arc = Arc::clone(&target_tier);
        let state_arc = Arc::clone(&state_label);
        let ch_id = channel_id.clone();

        tokio::spawn(async move {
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

            // Receive remote peer Opus tracks -> decode via pure-Rust mousiki -> PeerMixer.
            let mixer_rx = Arc::clone(&mixer);
            pc.on_track(Box::new(move |track, _, _| {
                let mixer_track = Arc::clone(&mixer_rx);
                Box::pin(async move {
                    if track.kind() != RTPCodecType::Audio {
                        return;
                    }
                    let mut user_id = track.stream_id().to_string();
                    if user_id.is_empty() {
                        user_id = track.id().trim_start_matches("audio-").to_string();
                    }
                    tokio::spawn(async move {
                        let Ok(mut decoder) = Decoder::new(48000, Channels::Mono) else {
                            return;
                        };
                        let mut pcm_out = vec![0.0f32; 2880]; // up to 60ms mono
                        while let Ok((pkt, _)) = track.read_rtp().await {
                            if pkt.payload.is_empty() {
                                continue;
                            }
                            if let Ok(samples) = decoder.decode_float(&pkt.payload, &mut pcm_out, false) {
                                if samples > 0 {
                                    if let Ok(mut mx) = mixer_track.lock() {
                                        mx.push_peer_pcm_48k(&user_id, &pcm_out[..samples]);
                                    }
                                }
                            }
                        }
                        if let Ok(mut mx) = mixer_track.lock() {
                            mx.remove_peer(&user_id);
                        }
                    });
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
                // Use RestrictedLowDelay (pure fullband CELT 48kHz) for voice tiers so we get lower
                // latency, fullband clarity, and avoid mousiki 0.2.1's hybrid-mode debug assert
                // in celt/bands.rs (`lowband input/output windows unexpectedly overlap`).
                let mut current_tier = AudioTier::from_u8(enc_tier_arc.load(Ordering::Relaxed));
                let Ok(mut encoder) = build_tier_encoder(current_tier) else {
                    return;
                };

                let mut pcm_i16 = [0i16; OPUS_MAX_FRAME_SAMPLES];
                let mut opus_buf = [0u8; 1500];
                let mut filled_frames: usize = 0;
                let mut energy_sum = 0.0f32;
                let mut hangover_frames: u32 = 0;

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
                        energy_sum += s * s;
                        pcm_i16[offset + i] = (s * 32_767.0).clamp(-32_768.0, 32_767.0) as i16;
                    }
                    filled_frames += 1;
                    if filled_frames < target_frames {
                        continue;
                    }
                    filled_frames = 0;

                    let rms = (energy_sum / target_samples as f32).sqrt();
                    energy_sum = 0.0;

                    // In speech tiers, apply client-side silence suppression (with ~300ms hangover)
                    // so quiet background doesn't trigger false "speaking" indicators or waste bandwidth.
                    if !current_tier.is_music() {
                        if rms >= 0.014 {
                            hangover_frames = if target_frames == 4 { 8 } else { 15 };
                        } else if hangover_frames > 0 {
                            hangover_frames -= 1;
                        } else {
                            continue;
                        }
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

            // Signaling command loop (answers, renegotiation offers, trickle ICE).
            let remote_set = Arc::new(AtomicBool::new(false));
            let pending_cands: Arc<Mutex<Vec<RTCIceCandidateInit>>> =
                Arc::new(Mutex::new(Vec::new()));

            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    SfuCommand::Answer(sdp) => match RTCSessionDescription::answer(sdp) {
                        Ok(desc) => match pc.set_remote_description(desc).await {
                            Ok(()) => {
                                remote_set.store(true, Ordering::Relaxed);
                                flush_candidates(&pc, &pending_cands).await;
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
                    SfuCommand::ServerOffer(sdp) => match RTCSessionDescription::offer(sdp) {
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
                    },
                    SfuCommand::Candidate(cand) => {
                        if !remote_set.load(Ordering::Relaxed) {
                            pending_cands.lock().await.push(cand);
                        } else {
                            let _ = pc.add_ice_candidate(cand).await;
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
            target_tier,
            state_label,
        }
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

pub(crate) fn build_tier_encoder(tier: AudioTier) -> Result<Encoder, mousiki::EncoderBuilderError> {
    let app = if tier.is_music() {
        Application::Audio
    } else {
        Application::LowDelay
    };
    Encoder::builder(48000, Channels::Mono, app)
        .bitrate(Bitrate::Bits(tier.bitrate_bps()))
        .inband_fec(tier.use_inband_fec())
        .dtx(false)
        .build()
}

pub(crate) fn apply_tier_to_encoder(encoder: &mut Encoder, current: AudioTier, desired: AudioTier) {
    if current.is_music() == desired.is_music() {
        let _ = encoder.set_bitrate(Bitrate::Bits(desired.bitrate_bps()));
        let _ = encoder.set_inband_fec(desired.use_inband_fec());
    } else if let Ok(rebuilt) = build_tier_encoder(desired) {
        *encoder = rebuilt;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_rust_opus_four_tiers_and_live_hot_switch() {
        let mut dec = Decoder::new(48000, Channels::Mono).expect("decoder");
        let mut pkt = [0u8; 1500];
        let mut decoded = [0.0f32; 2880]; // 60ms max

        // 1. Test every tier independently (including 40ms low tier = 1920 samples).
        for tier in AudioTier::ALL {
            let mut enc = build_tier_encoder(tier).expect("encoder");
            let frame_samples = tier.frame_10ms_count() * FRAME_SAMPLES;
            let mut pcm = vec![0i16; frame_samples];
            for frame_idx in 0..8 {
                let freq = 440.0 + (frame_idx as f32) * 70.0;
                for (i, s) in pcm.iter_mut().enumerate() {
                    let t = (frame_idx * frame_samples + i) as f32 / 48000.0;
                    *s = ((2.0 * std::f32::consts::PI * freq * t).sin() * 12_000.0) as i16;
                }
                let n = enc.encode(&pcm, &mut pkt).expect("encode");
                assert!(n > 3, "tier {tier:?} frame {frame_idx} too small: {n}");
                let samples = dec
                    .decode_float(&pkt[..n], &mut decoded, false)
                    .expect("decode");
                assert_eq!(samples, frame_samples);
                assert!(decoded[..samples].iter().all(|s| s.is_finite()));
            }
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
}
