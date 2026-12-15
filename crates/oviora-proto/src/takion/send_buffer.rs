//! Sans-IO reliable retransmission buffer for Takion control DATA packets (`takionsendbuffer.c`).

use crate::types::{ProtoError, seq_num_32_lt};

/// Default send-buffer slot capacity (`CHIAKI_TAKION_SEND_BUFFER_SIZE`).
pub const TAKION_SEND_BUFFER_SIZE: usize = 1024;

/// Time in milliseconds before an unacknowledged packet is retransmitted (`TAKION_DATA_RESEND_TIMEOUT_MS`).
pub const TAKION_DATA_RESEND_TIMEOUT_MS: u64 = 200;

/// Poll interval in milliseconds (`TAKION_DATA_RESEND_WAKEUP_TIMEOUT_MS`).
pub const TAKION_DATA_RESEND_WAKEUP_TIMEOUT_MS: u64 = TAKION_DATA_RESEND_TIMEOUT_MS / 2;

/// Maximum retransmission attempts before giving up on a packet (`TAKION_DATA_RESEND_TRIES_MAX`).
pub const TAKION_DATA_RESEND_TRIES_MAX: u64 = 25;

/// Single queued packet awaiting acknowledgement in [`TakionSendBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakionSendBufferPacket {
    pub seq_num: u32,
    pub tries: u64,
    pub last_send_ms: u64,
    pub buf: Vec<u8>,
}

/// Sans-IO retransmission buffer matching `ChiakiTakionSendBuffer` (`takionsendbuffer.c`).
#[derive(Debug, Clone)]
pub struct TakionSendBuffer {
    packets: Vec<TakionSendBufferPacket>,
    capacity: usize,
}

impl Default for TakionSendBuffer {
    fn default() -> Self {
        Self::new(TAKION_SEND_BUFFER_SIZE)
    }
}

impl TakionSendBuffer {
    /// Creates a new empty send buffer with the given slot capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            packets: Vec::with_capacity(capacity.min(64)),
            capacity,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.packets.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn packets(&self) -> &[TakionSendBufferPacket] {
        &self.packets
    }

    /// Inserts an unacknowledged packet (`chiaki_takion_send_buffer_push`).
    ///
    /// Rejects overflows with [`ProtoError::BufferOverflow`] and duplicate sequence numbers
    /// with [`ProtoError::InvalidData`].
    pub fn push(&mut self, seq_num: u32, buf: Vec<u8>, now_ms: u64) -> Result<(), ProtoError> {
        if self.packets.len() >= self.capacity {
            return Err(ProtoError::BufferOverflow);
        }
        if self.packets.iter().any(|p| p.seq_num == seq_num) {
            return Err(ProtoError::InvalidData);
        }
        self.packets.push(TakionSendBufferPacket {
            seq_num,
            tries: 0,
            last_send_ms: now_ms,
            buf,
        });
        Ok(())
    }

    /// Acknowledges all packets with `pkt.seq_num == seq_num || seq_num_32_lt(pkt.seq_num, seq_num)`
    /// (`chiaki_takion_send_buffer_ack`), returning the acknowledged sequence numbers in buffer order.
    pub fn ack(&mut self, seq_num: u32) -> Vec<u32> {
        let mut acked = Vec::new();
        self.packets.retain(|pkt| {
            if pkt.seq_num == seq_num || seq_num_32_lt(pkt.seq_num, seq_num) {
                acked.push(pkt.seq_num);
                false
            } else {
                true
            }
        });
        acked
    }

    /// Checks for overdue packets at `now_ms` (`takion_send_buffer_resend`).
    ///
    /// Returns `(packets_to_resend, dropped_seq_nums)`. Any packet that has already reached
    /// [`TAKION_DATA_RESEND_TRIES_MAX`] is dropped together with all older sequence numbers
    /// (matching C's call to `chiaki_takion_send_buffer_ack` on max retries).
    pub fn poll_resends(&mut self, now_ms: u64) -> (Vec<Vec<u8>>, Vec<u32>) {
        let mut to_resend = Vec::new();
        let mut dropped = Vec::new();
        let mut i = 0usize;
        while i < self.packets.len() {
            let overdue =
                now_ms.saturating_sub(self.packets[i].last_send_ms) > TAKION_DATA_RESEND_TIMEOUT_MS;
            if overdue {
                if self.packets[i].tries >= TAKION_DATA_RESEND_TRIES_MAX {
                    let seq = self.packets[i].seq_num;
                    let removed = self.ack(seq);
                    dropped.extend(removed);
                    // C: `if(i > 0) i -= 1; continue;` and the loop's `i++` re-checks slot i, except
                    // at slot 0 where the packet moved into slot 0 is skipped this round.
                    if i == 0 {
                        i = 1;
                    }
                    continue;
                }
                self.packets[i].last_send_ms = now_ms;
                self.packets[i].tries += 1;
                to_resend.push(self.packets[i].buf.clone());
            }
            i += 1;
        }
        (to_resend, dropped)
    }

    /// Returns the earliest monotonic timestamp (ms) when a packet will become eligible for resend,
    /// or `None` if the buffer is empty.
    pub fn next_resend_deadline_ms(&self) -> Option<u64> {
        self.packets
            .iter()
            .map(|p| {
                p.last_send_ms
                    .saturating_add(TAKION_DATA_RESEND_TIMEOUT_MS + 1)
            })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_ack_and_wraparound() {
        let mut sb = TakionSendBuffer::new(4);
        sb.push(0xffff_fffe, vec![1], 100).unwrap();
        sb.push(0xffff_ffff, vec![2], 100).unwrap();
        sb.push(0x0000_0000, vec![3], 100).unwrap();
        sb.push(0x0000_0001, vec![4], 100).unwrap();
        assert_eq!(sb.push(2, vec![5], 100), Err(ProtoError::BufferOverflow));

        let acked = sb.ack(0);
        assert_eq!(acked, vec![0xffff_fffe, 0xffff_ffff, 0]);
        assert_eq!(sb.len(), 1);
        assert_eq!(sb.packets()[0].seq_num, 1);
    }

    #[test]
    fn resend_and_max_retries() {
        let mut sb = TakionSendBuffer::new(8);
        sb.push(10, vec![0xaa], 1000).unwrap();
        assert!(sb.poll_resends(1200).0.is_empty()); // exactly 200ms -> not > 200

        let mut now = 1201;
        for _ in 0..TAKION_DATA_RESEND_TRIES_MAX {
            let (resend, dropped) = sb.poll_resends(now);
            assert_eq!(resend, vec![vec![0xaa]]);
            assert!(dropped.is_empty());
            now += TAKION_DATA_RESEND_TIMEOUT_MS + 1;
        }
        let (resend, dropped) = sb.poll_resends(now);
        assert!(resend.is_empty());
        assert_eq!(dropped, vec![10]);
        assert!(sb.is_empty());
    }
}
