//! 16-byte wire header & frame codec for native Opus-over-EasyTier audio.
//! Mirrors rushhush-docs/specs/mesh-ticket.md section 4.

pub const HEADER_LEN: usize = 16;
pub const FLAG_SPEAKING: u8 = 0b0000_0001;
pub const FLAG_STEREO: u8 = 0b0000_0010;
pub const FLAG_FEC_PRESENT: u8 = 0b0000_0100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    OpusAudio = 0,
    DtxKeepalive = 1,
    ProbePing = 2,
    ProbePong = 3,
}

impl PacketType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::OpusAudio),
            1 => Some(Self::DtxKeepalive),
            2 => Some(Self::ProbePing),
            3 => Some(Self::ProbePong),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub version: u8, // 4 bits
    pub packet_type: PacketType, // 4 bits
    pub flags: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub sender_hash: u32,
    pub key_revision: u16,
    pub length: u16,
}

impl AudioPacketHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut buf = [0u8; HEADER_LEN];
        buf[0] = ((self.version & 0x0F) << 4) | (self.packet_type as u8 & 0x0F);
        buf[1] = self.flags;
        buf[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        buf[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        buf[8..12].copy_from_slice(&self.sender_hash.to_be_bytes());
        buf[12..14].copy_from_slice(&self.key_revision.to_be_bytes());
        buf[14..16].copy_from_slice(&self.length.to_be_bytes());
        buf
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER_LEN {
            return None;
        }
        let version = buf[0] >> 4;
        let packet_type = PacketType::from_u8(buf[0] & 0x0F)?;
        Some(Self {
            version,
            packet_type,
            flags: buf[1],
            sequence: u16::from_be_bytes([buf[2], buf[3]]),
            timestamp: u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
            sender_hash: u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
            key_revision: u16::from_be_bytes([buf[12], buf[13]]),
            length: u16::from_be_bytes([buf[14], buf[15]]),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    pub header: AudioPacketHeader,
    pub payload: Vec<u8>,
}

impl AudioFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut h = self.header;
        h.length = self.payload.len() as u16;
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&h.encode());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        let header = AudioPacketHeader::decode(buf)?;
        if header.version != 1 {
            return None;
        }
        let end = HEADER_LEN + header.length as usize;
        if buf.len() < end {
            return None;
        }
        Some(Self {
            header,
            payload: buf[HEADER_LEN..end].to_vec(),
        })
    }

    /// Rejects stale packets from revoked/kicked peers after MeshTicket key rotation.
    pub fn matches_key_revision(&self, min_revision: u16) -> bool {
        self.header.key_revision >= min_revision
    }
}

/// FNV-1a 32-bit hash for compact sender identity tag.
pub fn sender_hash(user_id: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in user_id.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_header() {
        let hdr = AudioPacketHeader {
            version: 1,
            packet_type: PacketType::OpusAudio,
            flags: FLAG_SPEAKING | FLAG_FEC_PRESENT,
            sequence: 42,
            timestamp: 9600,
            sender_hash: sender_hash("u_linche"),
            key_revision: 3,
            length: 120,
        };
        let decoded = AudioPacketHeader::decode(&hdr.encode()).expect("decode header");
        assert_eq!(decoded, hdr);
    }

    #[test]
    fn frame_roundtrip_and_key_revision_check() {
        let frame = AudioFrame {
            header: AudioPacketHeader {
                version: 1,
                packet_type: PacketType::OpusAudio,
                flags: FLAG_SPEAKING,
                sequence: 7,
                timestamp: 6720,
                sender_hash: sender_hash("u_alice"),
                key_revision: 2,
                length: 0,
            },
            payload: vec![1, 2, 3, 4, 5],
        };
        let decoded = AudioFrame::decode(&frame.encode()).expect("decode frame");
        assert_eq!(decoded.payload, vec![1, 2, 3, 4, 5]);
        assert!(decoded.matches_key_revision(2));
        assert!(!decoded.matches_key_revision(3));
    }
}
