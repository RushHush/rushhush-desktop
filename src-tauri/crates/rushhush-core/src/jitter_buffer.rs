//! Lightweight sequence-reordering jitter buffer for Opus-over-EasyTier P2P audio.

use std::collections::BTreeMap;

use crate::audio_frame::AudioFrame;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BufferStats {
    pub received: u64,
    pub popped: u64,
    pub dropped_stale_key: u64,
    pub dropped_duplicate: u64,
    pub lost_packets: u64,
}

pub struct JitterBuffer {
    min_key_revision: u16,
    target_depth: usize,
    next_seq: Option<u16>,
    queue: BTreeMap<u16, AudioFrame>,
    pub stats: BufferStats,
}

impl JitterBuffer {
    pub fn new(min_key_revision: u16, target_depth: usize) -> Self {
        Self {
            min_key_revision,
            target_depth: target_depth.max(1),
            next_seq: None,
            queue: BTreeMap::new(),
            stats: BufferStats::default(),
        }
    }

    pub fn set_min_key_revision(&mut self, rev: u16) {
        self.min_key_revision = rev;
        self.queue.retain(|_, f| f.matches_key_revision(rev));
    }

    pub fn push(&mut self, frame: AudioFrame) -> bool {
        if !frame.matches_key_revision(self.min_key_revision) {
            self.stats.dropped_stale_key += 1;
            return false;
        }
        let seq = frame.header.sequence;
        if let Some(expected) = self.next_seq {
            if seq_less(seq, expected) || self.queue.contains_key(&seq) {
                self.stats.dropped_duplicate += 1;
                return false;
            }
        }
        self.stats.received += 1;
        self.queue.insert(seq, frame);
        true
    }

    /// Pops the next frame in sequence order once target depth is met.
    pub fn pop(&mut self) -> Option<AudioFrame> {
        if self.next_seq.is_none() {
            if self.queue.len() < self.target_depth {
                return None;
            }
            let first = *self.queue.keys().next()?;
            self.next_seq = Some(first);
        }

        let expected = self.next_seq?;
        if let Some(frame) = self.queue.remove(&expected) {
            self.next_seq = Some(expected.wrapping_add(1));
            self.stats.popped += 1;
            return Some(frame);
        }

        // If buffer exceeds target depth, skip missing packet and account loss.
        if self.queue.len() >= self.target_depth {
            let next_available = *self.queue.keys().next()?;
            let gap = next_available.wrapping_sub(expected) as u64;
            self.stats.lost_packets += gap;
            let frame = self.queue.remove(&next_available)?;
            self.next_seq = Some(next_available.wrapping_add(1));
            self.stats.popped += 1;
            return Some(frame);
        }
        None
    }
}

fn seq_less(a: u16, b: u16) -> bool {
    let diff = b.wrapping_sub(a);
    diff > 0 && diff < 32768
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_frame::{AudioPacketHeader, PacketType};

    fn mk(seq: u16, rev: u16) -> AudioFrame {
        AudioFrame {
            header: AudioPacketHeader {
                version: 1,
                packet_type: PacketType::OpusAudio,
                flags: 0,
                sequence: seq,
                timestamp: seq as u32 * 960,
                sender_hash: 1,
                key_revision: rev,
                length: 0,
            },
            payload: vec![seq as u8],
        }
    }

    #[test]
    fn reorders_out_of_order_and_rejects_stale_key() {
        let mut jb = JitterBuffer::new(2, 2);
        assert!(!jb.push(mk(1, 1)));
        assert_eq!(jb.stats.dropped_stale_key, 1);

        assert!(jb.push(mk(11, 2)));
        assert!(jb.push(mk(10, 2)));
        assert_eq!(jb.pop().unwrap().header.sequence, 10);
        assert_eq!(jb.pop().unwrap().header.sequence, 11);
        assert_eq!(jb.stats.popped, 2);
    }

    #[test]
    fn counts_lost_packet_on_gap() {
        let mut jb = JitterBuffer::new(1, 2);
        jb.push(mk(1, 1));
        jb.push(mk(3, 1));
        jb.push(mk(4, 1));
        assert_eq!(jb.pop().unwrap().header.sequence, 1);
        assert_eq!(jb.pop().unwrap().header.sequence, 3);
        assert_eq!(jb.stats.lost_packets, 1);
    }
}
