//! Dual-mode Opus-over-UDP P2P audio bridge reusing `P2PEngine`, `AudioFrame`, and `JitterBuffer`.
//!
//! Works alongside `SfuClientHandle` so voice calls can safely start on SFU, probe peer targets
//! via EasyTier local port-forwards (ProbePing/ProbePong RTT), switch outbound frames over UDP
//! once a peer is reachable, periodically report `voice.transport_status`, and smoothly fall back
//! to SFU on `transport.switch` or probe timeout.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opus2::{Channels, Decoder};
use tokio::sync::mpsc;

use crate::audio_dsp::FRAME_SAMPLES;
use crate::audio_frame::{sender_hash, AudioFrame, AudioPacketHeader, PacketType, FLAG_SPEAKING};
use crate::audio_quality::AudioTier;
use crate::jitter_buffer::JitterBuffer;
use crate::native_audio::PeerMixer;
use crate::p2p_engine::probe_rtt_ms;
use crate::sfu_client::{apply_tier_to_encoder, build_tier_encoder};

const OPUS_MAX_FRAME_SAMPLES: usize = FRAME_SAMPLES * 4;
const PROBE_INTERVAL: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(7);
const STATUS_REPORT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct P2PBridgeConfig {
    pub channel_id: String,
    pub user_id: String,
    pub local_bind_addr: String,
    pub peer_targets: Vec<SocketAddr>,
    pub key_revision: u16,
    pub initial_tier: AudioTier,
    pub relay_only: bool,
}

#[derive(Debug, Clone, Default)]
pub struct P2PBridgeStatus {
    pub active: bool,
    pub audio_enabled: bool,
    pub peer_ready: bool,
    pub rtt_ms: Option<u32>,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub lost_packets: u64,
    pub local_addr: String,
}

struct BridgeMetrics {
    peer_ready: AtomicBool,
    audio_enabled: AtomicBool,
    rtt_ms: AtomicU32, // u32::MAX means unknown
    last_pong_unix_ms: AtomicU64,
    tx_packets: AtomicU64,
    rx_packets: AtomicU64,
    lost_packets: AtomicU64,
}

impl BridgeMetrics {
    fn new(audio_enabled: bool) -> Self {
        Self {
            peer_ready: AtomicBool::new(false),
            audio_enabled: AtomicBool::new(audio_enabled),
            rtt_ms: AtomicU32::new(u32::MAX),
            last_pong_unix_ms: AtomicU64::new(0),
            tx_packets: AtomicU64::new(0),
            rx_packets: AtomicU64::new(0),
            lost_packets: AtomicU64::new(0),
        }
    }
}

pub struct P2PBridgeHandle {
    pub channel_id: String,
    local_addr: String,
    stop_flag: Arc<AtomicBool>,
    target_tier: Arc<AtomicU8>,
    route_to_p2p: Arc<AtomicBool>,
    targets: Arc<StdMutex<Vec<SocketAddr>>>,
    metrics: Arc<BridgeMetrics>,
    worker: Option<JoinHandle<()>>,
}

impl P2PBridgeHandle {
    /// Starts a P2P UDP audio bridge bound to `cfg.local_bind_addr`.
    /// When `ws_tx` is provided, periodically reports `voice.transport_status` over WebSocket.
    pub fn start(
        cfg: P2PBridgeConfig,
        mut mic_rx: mpsc::UnboundedReceiver<[f32; FRAME_SAMPLES]>,
        mixer: Arc<StdMutex<PeerMixer>>,
        ws_tx: Option<mpsc::UnboundedSender<String>>,
        route_to_p2p: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let socket = UdpSocket::bind(&cfg.local_bind_addr)
            .map_err(|e| format!("绑定 P2P UDP 端口 {} 失败: {e}", cfg.local_bind_addr))?;
        socket
            .set_nonblocking(true)
            .map_err(|e| format!("设置 P2P UDP 非阻塞失败: {e}"))?;
        let local_addr = socket
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| cfg.local_bind_addr.clone());

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let target_tier = Arc::new(AtomicU8::new(cfg.initial_tier.to_u8()));
        let tier_clone = Arc::clone(&target_tier);
        let metrics = Arc::new(BridgeMetrics::new(route_to_p2p.load(Ordering::Relaxed)));
        let metrics_clone = Arc::clone(&metrics);
        let route_clone = Arc::clone(&route_to_p2p);
        let targets_shared = Arc::new(StdMutex::new(cfg.peer_targets));
        let targets_clone = Arc::clone(&targets_shared);
        let channel_id = cfg.channel_id.clone();

        let worker = thread::spawn(move || {
            let my_hash = sender_hash(&cfg.user_id);
            let mut next_seq: u16 = 1;
            let mut timestamp: u32 = 0;
            let key_rev = cfg.key_revision;

            let mut current_tier = AudioTier::from_u8(tier_clone.load(Ordering::Relaxed));
            let mut encoder = build_tier_encoder(current_tier).ok();

            let mut decoders: HashMap<u32, (JitterBuffer, Decoder, u64, usize)> = HashMap::new();
            let mut recv_buf = [0u8; 2048];
            let mut opus_buf = [0u8; 1500];
            let mut pcm_i16 = [0i16; OPUS_MAX_FRAME_SAMPLES];
            let mut pcm_out = [0.0f32; 2880];
            let mut filled_frames: usize = 0;
            let mut energy_sum = 0.0f32;
            let mut hangover_frames: u32 = 0;
            let mut was_sending = false;

            let mut last_probe = Instant::now() - PROBE_INTERVAL;
            let mut last_status = Instant::now();

            while !stop_clone.load(Ordering::Relaxed) {
                let now = Instant::now();

                // 1. Periodic ProbePing to all targets.
                let snapshot_targets = targets_clone
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if !snapshot_targets.is_empty() && now.duration_since(last_probe) >= PROBE_INTERVAL {
                    let now_ms = now_unix_ms();
                    let ping = AudioFrame {
                        header: AudioPacketHeader {
                            version: 1,
                            packet_type: PacketType::ProbePing,
                            flags: 0,
                            sequence: next_seq,
                            timestamp: now_ms as u32,
                            sender_hash: my_hash,
                            key_revision: key_rev,
                            length: 8,
                        },
                        payload: now_ms.to_be_bytes().to_vec(),
                    };
                    next_seq = next_seq.wrapping_add(1);
                    let encoded = ping.encode();
                    for target in &snapshot_targets {
                        let _ = socket.send_to(&encoded, target);
                    }
                    last_probe = now;
                }

                // 2. Drain inbound UDP frames (ProbePing/ProbePong/OpusAudio).
                for _ in 0..32 {
                    match socket.recv_from(&mut recv_buf) {
                        Ok((n, src)) => {
                            let Some(frame) = AudioFrame::decode(&recv_buf[..n]) else {
                                continue;
                            };
                            if !frame.matches_key_revision(key_rev) {
                                continue;
                            }
                            if frame.header.sender_hash == my_hash {
                                continue;
                            }
                            match frame.header.packet_type {
                                PacketType::ProbePing => {
                                    let pong = AudioFrame {
                                        header: AudioPacketHeader {
                                            version: 1,
                                            packet_type: PacketType::ProbePong,
                                            flags: 0,
                                            sequence: frame.header.sequence,
                                            timestamp: frame.header.timestamp,
                                            sender_hash: my_hash,
                                            key_revision: key_rev,
                                            length: frame.payload.len() as u16,
                                        },
                                        payload: frame.payload,
                                    };
                                    let _ = socket.send_to(&pong.encode(), src);
                                    if let Ok(mut guard) = targets_clone.lock() {
                                        if !guard.contains(&src) {
                                            guard.push(src);
                                        }
                                    }
                                }
                                PacketType::ProbePong => {
                                    if let Some(rtt) = probe_rtt_ms(&frame) {
                                        let rtt_clamped = rtt.min(60_000) as u32;
                                        metrics_clone.rtt_ms.store(rtt_clamped, Ordering::Relaxed);
                                        metrics_clone
                                            .last_pong_unix_ms
                                            .store(now_unix_ms(), Ordering::Relaxed);
                                        metrics_clone.peer_ready.store(true, Ordering::Relaxed);
                                    }
                                }
                                PacketType::OpusAudio => {
                                    metrics_clone.rx_packets.fetch_add(1, Ordering::Relaxed);
                                    let sh = frame.header.sender_hash;
                                    let entry = decoders.entry(sh).or_insert_with(|| {
                                        (
                                            JitterBuffer::new(key_rev, 2),
                                            Decoder::new(48000, Channels::Mono)
                                                .expect("opus decoder"),
                                            0u64,
                                            FRAME_SAMPLES * 2,
                                        )
                                    });
                                    entry.0.push(frame);
                                    while let Some(ordered) = entry.0.pop() {
                                        let peer_key = format!("p2p-{sh:08x}");
                                        let cur_lost = entry.0.stats.lost_packets;
                                        let lost_delta = cur_lost.saturating_sub(entry.2);
                                        entry.2 = cur_lost;
                                        if lost_delta > 0 && lost_delta <= 3 {
                                            let plc_len = entry.3.clamp(FRAME_SAMPLES, pcm_out.len());
                                            for _ in 0..lost_delta {
                                                if let Ok(samples) = entry.1.decode_float(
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
                                                        if let Ok(mut mx) = mixer.lock() {
                                                            mx.push_peer_pcm_48k(
                                                                &peer_key,
                                                                &pcm_out[..samples],
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if let Ok(samples) = entry.1.decode_float(
                                            &ordered.payload,
                                            &mut pcm_out,
                                            false,
                                        ) {
                                            if samples > 0 {
                                                entry.3 = samples.min(pcm_out.len());
                                                for s in pcm_out[..samples].iter_mut() {
                                                    if !s.is_finite() {
                                                        *s = 0.0;
                                                    }
                                                }
                                                if let Ok(mut mx) = mixer.lock() {
                                                    mx.push_peer_pcm_48k(
                                                        &peer_key,
                                                        &pcm_out[..samples],
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    let total_lost: u64 = decoders
                                        .values()
                                        .map(|(jb, _, _, _)| jb.stats.lost_packets)
                                        .sum();
                                    metrics_clone
                                        .lost_packets
                                        .store(total_lost, Ordering::Relaxed);
                                }
                                PacketType::DtxKeepalive => {}
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }

                // 3. Probe timeout check: clear `peer_ready` if no pong recently.
                let last_pong = metrics_clone.last_pong_unix_ms.load(Ordering::Relaxed);
                if last_pong > 0
                    && now_unix_ms().saturating_sub(last_pong) > PROBE_TIMEOUT.as_millis() as u64
                {
                    metrics_clone.peer_ready.store(false, Ordering::Relaxed);
                }

                // 4. Encode and send outbound mic frames when audio routing points to P2P.
                let enabled = route_clone.load(Ordering::Relaxed);
                metrics_clone.audio_enabled.store(enabled, Ordering::Relaxed);
                let send_targets = targets_clone
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                while let Ok(frame10) = mic_rx.try_recv() {
                    if !enabled || send_targets.is_empty() {
                        filled_frames = 0;
                        energy_sum = 0.0;
                        continue;
                    }
                    let desired = AudioTier::from_u8(tier_clone.load(Ordering::Relaxed));
                    if desired != current_tier {
                        if let Some(enc) = encoder.as_mut() {
                            apply_tier_to_encoder(enc, current_tier, desired);
                        }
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

                    if let Some(enc) = encoder.as_mut() {
                        if let Ok(len) = enc.encode(&pcm_i16[..target_samples], &mut opus_buf) {
                            if len > 0 {
                                let frame = AudioFrame {
                                    header: AudioPacketHeader {
                                        version: 1,
                                        packet_type: PacketType::OpusAudio,
                                        flags: FLAG_SPEAKING,
                                        sequence: next_seq,
                                        timestamp,
                                        sender_hash: my_hash,
                                        key_revision: key_rev,
                                        length: len as u16,
                                    },
                                    payload: opus_buf[..len].to_vec(),
                                };
                                next_seq = next_seq.wrapping_add(1);
                                timestamp = timestamp.wrapping_add(target_samples as u32);
                                let raw = frame.encode();
                                for target in &send_targets {
                                    let _ = socket.send_to(&raw, target);
                                }
                                metrics_clone.tx_packets.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }

                // 5. Periodic `voice.transport_status` report to server.
                if now.duration_since(last_status) >= STATUS_REPORT_INTERVAL {
                    if let Some(tx) = &ws_tx {
                        let ready = metrics_clone.peer_ready.load(Ordering::Relaxed);
                        let active_transport = if ready && route_clone.load(Ordering::Relaxed) {
                            if cfg.relay_only {
                                "p2p_relayed"
                            } else {
                                "p2p_direct"
                            }
                        } else {
                            "sfu"
                        };
                        let rtt_val = metrics_clone.rtt_ms.load(Ordering::Relaxed);
                        let rtt_ms = if rtt_val == u32::MAX { 0 } else { rtt_val };
                        let msg = serde_json::json!({
                            "id": "p2p_status",
                            "type": "voice.transport_status",
                            "ts": 0,
                            "payload": {
                                "channelId": cfg.channel_id,
                                "activeTransport": active_transport,
                                "rttMs": rtt_ms,
                            }
                        });
                        let _ = tx.send(msg.to_string());
                    }
                    last_status = now;
                }

                thread::sleep(Duration::from_millis(8));
            }
        });

        Ok(Self {
            channel_id,
            local_addr,
            stop_flag,
            target_tier,
            route_to_p2p,
            targets: targets_shared,
            metrics,
            worker: Some(worker),
        })
    }

    pub fn set_targets(&self, new_targets: Vec<SocketAddr>) {
        let is_empty = new_targets.is_empty();
        if let Ok(mut guard) = self.targets.lock() {
            *guard = new_targets;
        }
        if is_empty {
            self.metrics.peer_ready.store(false, Ordering::Relaxed);
            self.route_to_p2p.store(false, Ordering::Relaxed);
        }
    }

    pub fn set_audio_tier(&self, tier: AudioTier) {
        self.target_tier.store(tier.to_u8(), Ordering::Relaxed);
    }

    pub fn current_tier(&self) -> AudioTier {
        AudioTier::from_u8(self.target_tier.load(Ordering::Relaxed))
    }

    pub fn local_addr(&self) -> &str {
        &self.local_addr
    }

    pub fn is_peer_ready(&self) -> bool {
        self.metrics.peer_ready.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> P2PBridgeStatus {
        let rtt_raw = self.metrics.rtt_ms.load(Ordering::Relaxed);
        P2PBridgeStatus {
            active: !self.stop_flag.load(Ordering::Relaxed),
            audio_enabled: self.metrics.audio_enabled.load(Ordering::Relaxed),
            peer_ready: self.metrics.peer_ready.load(Ordering::Relaxed),
            rtt_ms: if rtt_raw == u32::MAX {
                None
            } else {
                Some(rtt_raw)
            },
            tx_packets: self.metrics.tx_packets.load(Ordering::Relaxed),
            rx_packets: self.metrics.rx_packets.load(Ordering::Relaxed),
            lost_packets: self.metrics.lost_packets.load(Ordering::Relaxed),
            local_addr: self.local_addr.clone(),
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for P2PBridgeHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_probe_and_opus_audio_bridge() {
        let probe_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr_b = probe_sock.local_addr().unwrap();
        drop(probe_sock);

        let (mic_tx_a, mic_rx_a) = mpsc::unbounded_channel();
        let (_mic_tx_b, mic_rx_b) = mpsc::unbounded_channel();
        let mixer_a = Arc::new(StdMutex::new(PeerMixer::new(48000)));
        let mixer_b = Arc::new(StdMutex::new(PeerMixer::new(48000)));
        let route_a = Arc::new(AtomicBool::new(true));
        let route_b = Arc::new(AtomicBool::new(false));

        let mut b = P2PBridgeHandle::start(
            P2PBridgeConfig {
                channel_id: "ch_test".to_string(),
                user_id: "u_bob".to_string(),
                local_bind_addr: addr_b.to_string(),
                peer_targets: vec![],
                key_revision: 1,
                initial_tier: AudioTier::Voice,
                relay_only: false,
            },
            mic_rx_b,
            Arc::clone(&mixer_b),
            None,
            route_b,
        )
        .expect("start bridge b");

        let mut a = P2PBridgeHandle::start(
            P2PBridgeConfig {
                channel_id: "ch_test".to_string(),
                user_id: "u_alice".to_string(),
                local_bind_addr: "127.0.0.1:0".to_string(),
                peer_targets: vec![addr_b],
                key_revision: 1,
                initial_tier: AudioTier::Voice,
                relay_only: false,
            },
            mic_rx_a,
            Arc::clone(&mixer_a),
            None,
            route_a,
        )
        .expect("start bridge a");

        // Feed two loud 10ms frames (20ms Opus packet).
        for f in 0..4 {
            let mut frame = [0.0f32; FRAME_SAMPLES];
            for (i, s) in frame.iter_mut().enumerate() {
                let t = (f * FRAME_SAMPLES + i) as f32 / 48000.0;
                *s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4;
            }
            let _ = mic_tx_a.send(frame);
        }

        // Wait briefly for probe ping/pong and audio delivery.
        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            if a.is_peer_ready() && b.status().rx_packets > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        let st_a = a.status();
        let st_b = b.status();
        assert!(st_a.peer_ready, "expected probe pong to mark peer_ready");
        assert!(st_a.rtt_ms.unwrap_or(9999) < 1000, "unexpected RTT");
        assert!(st_a.tx_packets > 0, "expected outbound opus packets");
        assert!(st_b.rx_packets > 0, "expected inbound opus packets");

        let mixed_sample = mixer_b.lock().unwrap().next_mixed_sample();
        assert!(mixed_sample.is_finite());

        a.stop();
        b.stop();
    }

    #[test]
    fn multi_bitrate_coexistence_and_live_downgrade_loopback() {
        let probe_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr_rx = probe_sock.local_addr().unwrap();
        drop(probe_sock);

        let (mic_tx_hifi, mic_rx_hifi) = mpsc::unbounded_channel();
        let (mic_tx_low, mic_rx_low) = mpsc::unbounded_channel();
        let (_mic_tx_b, mic_rx_b) = mpsc::unbounded_channel();
        let mixer_hifi = Arc::new(StdMutex::new(PeerMixer::new(48000)));
        let mixer_low = Arc::new(StdMutex::new(PeerMixer::new(48000)));
        let mixer_rx = Arc::new(StdMutex::new(PeerMixer::new(48000)));

        let mut receiver = P2PBridgeHandle::start(
            P2PBridgeConfig {
                channel_id: "ch_multi".to_string(),
                user_id: "u_rx".to_string(),
                local_bind_addr: addr_rx.to_string(),
                peer_targets: vec![],
                key_revision: 1,
                initial_tier: AudioTier::Voice,
                relay_only: false,
            },
            mic_rx_b,
            Arc::clone(&mixer_rx),
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("receiver");

        // Peer A starts at Music 128k (20ms).
        let mut peer_hifi = P2PBridgeHandle::start(
            P2PBridgeConfig {
                channel_id: "ch_multi".to_string(),
                user_id: "u_hifi".to_string(),
                local_bind_addr: "127.0.0.1:0".to_string(),
                peer_targets: vec![addr_rx],
                key_revision: 1,
                initial_tier: AudioTier::Music,
                relay_only: false,
            },
            mic_rx_hifi,
            mixer_hifi,
            None,
            Arc::new(AtomicBool::new(true)),
        )
        .expect("peer_hifi");

        // Peer C runs simultaneously at Low 32k (40ms).
        let mut peer_low = P2PBridgeHandle::start(
            P2PBridgeConfig {
                channel_id: "ch_multi".to_string(),
                user_id: "u_low".to_string(),
                local_bind_addr: "127.0.0.1:0".to_string(),
                peer_targets: vec![addr_rx],
                key_revision: 1,
                initial_tier: AudioTier::Low,
                relay_only: false,
            },
            mic_rx_low,
            mixer_low,
            None,
            Arc::new(AtomicBool::new(true)),
        )
        .expect("peer_low");

        // Send 80ms of audio from both peers simultaneously (4 x 20ms from HiFi, 2 x 40ms from Low).
        for f in 0..8 {
            let mut frame = [0.0f32; FRAME_SAMPLES];
            for (i, s) in frame.iter_mut().enumerate() {
                let t = (f * FRAME_SAMPLES + i) as f32 / 48000.0;
                *s = (2.0 * std::f32::consts::PI * 520.0 * t).sin() * 0.4;
            }
            let _ = mic_tx_hifi.send(frame);
            let _ = mic_tx_low.send(frame);
        }

        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            if receiver.status().rx_packets >= 5 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        // Now hot-switch Peer A mid-stream from Music 128k (20ms) down to Low 32k (40ms).
        let rx_before = receiver.status().rx_packets;
        peer_hifi.set_audio_tier(AudioTier::Low);
        assert_eq!(peer_hifi.current_tier(), AudioTier::Low);
        for f in 8..16 {
            let mut frame = [0.0f32; FRAME_SAMPLES];
            for (i, s) in frame.iter_mut().enumerate() {
                let t = (f * FRAME_SAMPLES + i) as f32 / 48000.0;
                *s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4;
            }
            let _ = mic_tx_hifi.send(frame);
        }

        let deadline2 = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline2 {
            if receiver.status().rx_packets > rx_before {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        assert!(peer_hifi.status().tx_packets >= 3, "hifi peer should send packets");
        assert!(peer_low.status().tx_packets >= 2, "low peer should send 40ms packets");
        assert!(
            receiver.status().rx_packets > rx_before,
            "receiver must continue decoding after live tier downgrade"
        );
        let sample = mixer_rx.lock().unwrap().next_mixed_sample();
        assert!(sample.is_finite());

        peer_hifi.stop();
        peer_low.stop();
        receiver.stop();
    }

    #[test]
    fn set_targets_empty_clears_peer_ready_and_route() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let mixer = Arc::new(StdMutex::new(PeerMixer::new(48000)));
        let route = Arc::new(AtomicBool::new(true));
        let mut handle = P2PBridgeHandle::start(
            P2PBridgeConfig {
                channel_id: "ch_test".to_string(),
                user_id: "u1".to_string(),
                local_bind_addr: "127.0.0.1:0".to_string(),
                peer_targets: vec!["127.0.0.1:19100".parse().unwrap()],
                key_revision: 1,
                initial_tier: AudioTier::Voice,
                relay_only: false,
            },
            rx,
            mixer,
            None,
            Arc::clone(&route),
        )
        .unwrap();
        handle.metrics.peer_ready.store(true, Ordering::Relaxed);
        handle.set_targets(Vec::new());
        assert!(!handle.is_peer_ready());
        assert!(!route.load(Ordering::Relaxed));
        handle.stop();
    }
}
