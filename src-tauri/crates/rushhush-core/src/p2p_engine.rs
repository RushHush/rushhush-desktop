//! Userspace UDP transport engine for Opus-over-EasyTier P2P channels.
//! Communicates via local loopback port-forward endpoints managed by `SidecarManager`.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::audio_frame::{sender_hash, AudioFrame, AudioPacketHeader, PacketType};

pub struct P2PEngine {
    socket: UdpSocket,
    sender_id_hash: u32,
    key_revision: u16,
    next_seq: u16,
}

impl P2PEngine {
    pub fn bind(addr: &str, user_id: &str, key_revision: u16) -> io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(false)?;
        Ok(Self {
            socket,
            sender_id_hash: sender_hash(user_id),
            key_revision,
            next_seq: 1,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn set_key_revision(&mut self, rev: u16) {
        self.key_revision = rev;
    }

    pub fn send_opus(&mut self, peer: SocketAddr, opus_payload: &[u8], flags: u8, timestamp: u32) -> io::Result<usize> {
        let frame = AudioFrame {
            header: AudioPacketHeader {
                version: 1,
                packet_type: PacketType::OpusAudio,
                flags,
                sequence: self.next_seq,
                timestamp,
                sender_hash: self.sender_id_hash,
                key_revision: self.key_revision,
                length: opus_payload.len() as u16,
            },
            payload: opus_payload.to_vec(),
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        self.socket.send_to(&frame.encode(), peer)
    }

    pub fn send_probe_ping(&mut self, peer: SocketAddr) -> io::Result<u64> {
        let now_ms = now_unix_ms();
        let frame = AudioFrame {
            header: AudioPacketHeader {
                version: 1,
                packet_type: PacketType::ProbePing,
                flags: 0,
                sequence: self.next_seq,
                timestamp: now_ms as u32,
                sender_hash: self.sender_id_hash,
                key_revision: self.key_revision,
                length: 8,
            },
            payload: now_ms.to_be_bytes().to_vec(),
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        self.socket.send_to(&frame.encode(), peer)?;
        Ok(now_ms)
    }

    pub fn recv_frame(&self) -> io::Result<(AudioFrame, SocketAddr)> {
        let mut buf = [0u8; 2048];
        let (n, src) = self.socket.recv_from(&mut buf)?;
        let frame = AudioFrame::decode(&buf[..n])
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid audio frame"))?;
        Ok((frame, src))
    }

    pub fn reply_probe_pong(&self, ping: &AudioFrame, src: SocketAddr) -> io::Result<usize> {
        let pong = AudioFrame {
            header: AudioPacketHeader {
                version: 1,
                packet_type: PacketType::ProbePong,
                flags: 0,
                sequence: ping.header.sequence,
                timestamp: ping.header.timestamp,
                sender_hash: self.sender_id_hash,
                key_revision: self.key_revision,
                length: ping.payload.len() as u16,
            },
            payload: ping.payload.clone(),
        };
        self.socket.send_to(&pong.encode(), src)
    }
}

pub fn probe_rtt_ms(pong: &AudioFrame) -> Option<u64> {
    if pong.header.packet_type != PacketType::ProbePong || pong.payload.len() != 8 {
        return None;
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&pong.payload);
    let sent_ms = u64::from_be_bytes(bytes);
    Some(now_unix_ms().saturating_sub(sent_ms))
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
    fn loopback_opus_and_probe_rtt() {
        let mut a = P2PEngine::bind("127.0.0.1:0", "u_alice", 4).unwrap();
        let b = P2PEngine::bind("127.0.0.1:0", "u_bob", 4).unwrap();

        a.send_opus(b.local_addr().unwrap(), &[0xAA, 0xBB, 0xCC], 1, 960).unwrap();
        let (rx, from) = b.recv_frame().unwrap();
        assert_eq!(rx.header.packet_type, PacketType::OpusAudio);
        assert_eq!(rx.payload, vec![0xAA, 0xBB, 0xCC]);
        assert!(rx.matches_key_revision(4));

        a.send_probe_ping(b.local_addr().unwrap()).unwrap();
        let (ping, ping_src) = b.recv_frame().unwrap();
        b.reply_probe_pong(&ping, ping_src).unwrap();
        let (pong, _) = a.recv_frame().unwrap();
        let rtt = probe_rtt_ms(&pong).expect("rtt");
        assert!(rtt < 1000);
        assert_eq!(from, a.local_addr().unwrap());
    }
}
