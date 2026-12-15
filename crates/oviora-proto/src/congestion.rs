//! Packet loss statistics (`packetstats.c`) and sans-IO congestion control (`congestioncontrol.c`).

use crate::types::seq_num_16_gt;

/// Congestion report emission interval in milliseconds (`CONGESTION_CONTROL_INTERVAL_MS`).
pub const CONGESTION_CONTROL_INTERVAL_MS: u64 = 200;

/// Wire payload fields of a Takion congestion packet (`ChiakiTakionCongestionPacket`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TakionCongestionPacket {
    pub word_0: u16,
    pub received: u16,
    pub lost: u16,
}

/// Rolling generation + sequence packet reception statistics (`ChiakiPacketStats`, `packetstats.c`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacketStats {
    gen_received: u64,
    gen_lost: u64,
    seq_min: u16,
    seq_max: u16,
    seq_received: u64,
}

impl PacketStats {
    pub const fn new() -> Self {
        Self {
            gen_received: 0,
            gen_lost: 0,
            seq_min: 0,
            seq_max: 0,
            seq_received: 0,
        }
    }

    /// Starts the audio sequence window at `seq`, as if `seq` ended the previous window.
    pub fn set_seq_window(&mut self, seq: u16) {
        self.seq_min = seq;
        self.seq_max = seq;
    }

    /// Resets counters for the next congestion window (`chiaki_packet_stats_reset`).
    pub fn reset(&mut self) {
        self.gen_received = 0;
        self.gen_lost = 0;
        self.seq_min = self.seq_max;
        self.seq_received = 0;
    }

    /// Records a video frame generation's received and lost unit counts
    /// (`chiaki_packet_stats_push_generation`).
    pub fn push_generation(&mut self, received: u64, lost: u64) {
        self.gen_received = self.gen_received.wrapping_add(received);
        self.gen_lost = self.gen_lost.wrapping_add(lost);
    }

    /// Records a received audio packet sequence number (`chiaki_packet_stats_push_seq`).
    pub fn push_seq(&mut self, seq_num: u16) {
        self.seq_received = self.seq_received.wrapping_add(1);
        if seq_num_16_gt(seq_num, self.seq_max) {
            self.seq_max = seq_num;
        }
    }

    /// Computes `(received, lost)` for the current window, optionally resetting counters
    /// (`chiaki_packet_stats_get`).
    pub fn get(&mut self, reset: bool) -> (u64, u64) {
        let mut received = self.gen_received;
        let mut lost = self.gen_lost;

        // 16-bit unsigned wrap-safe difference (matching Oviora's fix in packetstats.c:73).
        let seq_diff = u64::from(self.seq_max.wrapping_sub(self.seq_min));
        let seq_lost = if self.seq_received > seq_diff {
            seq_diff
        } else {
            seq_diff - self.seq_received
        };
        received = received.wrapping_add(self.seq_received);
        lost = lost.wrapping_add(seq_lost);

        if reset {
            self.reset();
        }
        (received, lost)
    }
}

/// Optional synthetic packet-loss test window matching `OVIORA_TEST_REPORT_LOSS`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TestLossWindow {
    /// Loss fraction in `(0.0, 0.9]`.
    pub share: f64,
    pub from_ticks: u32,
    pub to_ticks: u32,
}

/// Most windows read from the test variable (`TEST_LOSS_WINDOWS`).
pub const TEST_LOSS_WINDOWS_MAX: usize = 8;

/// Parses the longest floating point prefix like C `%lf` (decimal forms only).
fn parse_c_double_prefix(s: &str) -> Option<(f64, usize)> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && (b[i] == b' ' || (9u8..=13u8).contains(&b[i])) {
        i += 1;
    }
    let start = i;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let digits_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i - digits_start;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        digits += i - frac_start;
    }
    if digits == 0 {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            i = j;
        }
    }
    s[start..i].parse::<f64>().ok().map(|v| (v, i))
}

/// Parses `OVIORA_TEST_REPORT_LOSS` (`"<percent>,<from s>,<to s>[;...]"`) like `test_loss_read`.
pub fn parse_test_loss_windows(value: &str) -> Vec<TestLossWindow> {
    let mut out = Vec::new();
    let mut rest = value;
    while !rest.is_empty() && out.len() < TEST_LOSS_WINDOWS_MAX {
        let parsed = (|| {
            let (pct, n1) = parse_c_double_prefix(rest)?;
            let r = rest[n1..].strip_prefix(',')?;
            let (from, n2) = parse_c_double_prefix(r)?;
            let r = r[n2..].strip_prefix(',')?;
            let (to, _) = parse_c_double_prefix(r)?;
            Some((pct, from, to))
        })();
        if let Some((pct, from, to)) = parsed
            && pct > 0.0
            && pct <= 90.0
            && to > from
            && from >= 0.0
        {
            out.push(TestLossWindow {
                share: pct / 100.0,
                from_ticks: (from * 1000.0 / CONGESTION_CONTROL_INTERVAL_MS as f64) as u32,
                to_ticks: (to * 1000.0 / CONGESTION_CONTROL_INTERVAL_MS as f64) as u32,
            });
        }
        match rest.find(';') {
            Some(p) => rest = &rest[p + 1..],
            None => break,
        }
    }
    out
}

/// Sans-IO congestion controller (`ChiakiCongestionControl`, `congestioncontrol.c`).
#[derive(Debug, Clone)]
pub struct CongestionControl {
    packet_loss: f64,
    packet_loss_max: f64,
    downstream_loss_permille: i32,
    tick: u32,
    last_sent_ms: Option<u64>,
    test_windows: Vec<TestLossWindow>,
}

impl CongestionControl {
    /// Creates a new congestion controller with the given maximum reported packet-loss share
    /// (typically `1.0` or `0.2`).
    pub fn new(packet_loss_max: f64) -> Self {
        Self {
            packet_loss: 0.0,
            packet_loss_max,
            downstream_loss_permille: 0,
            tick: 0,
            last_sent_ms: None,
            test_windows: Vec::new(),
        }
    }

    #[inline]
    pub const fn packet_loss(&self) -> f64 {
        self.packet_loss
    }

    #[inline]
    pub const fn packet_loss_max(&self) -> f64 {
        self.packet_loss_max
    }

    #[inline]
    pub fn set_downstream_loss_permille(&mut self, permille: i32) {
        self.downstream_loss_permille = permille;
    }

    #[inline]
    pub const fn downstream_loss_permille(&self) -> i32 {
        self.downstream_loss_permille
    }

    pub fn set_test_windows(&mut self, windows: Vec<TestLossWindow>) {
        self.test_windows = windows;
    }

    fn test_loss_at(&self, tick: u32) -> f64 {
        for w in &self.test_windows {
            if tick >= w.from_ticks && tick < w.to_ticks {
                return w.share;
            }
        }
        0.0
    }

    /// Consumes `stats` and computes one congestion control packet matching
    /// `congestion_control_thread_func` (`congestioncontrol.c:71-106`).
    pub fn step(&mut self, stats: &mut PacketStats) -> TakionCongestionPacket {
        let (mut received, mut lost) = stats.get(true);
        let total = received.saturating_add(lost);
        self.packet_loss = if total > 0 {
            (lost as f64) / (total as f64)
        } else {
            0.0
        };

        if self.packet_loss > self.packet_loss_max {
            lost = ((total as f64) * self.packet_loss_max) as u64;
            received = total.saturating_sub(lost);
        }

        let downstream = f64::from(self.downstream_loss_permille) / 1000.0;
        if downstream > 0.0 && total > 0 {
            let share = if downstream < self.packet_loss_max {
                downstream
            } else {
                self.packet_loss_max
            };
            if (lost as f64) < (total as f64) * share {
                lost = ((total as f64) * share) as u64;
                received = total.saturating_sub(lost);
            }
        }

        self.tick = self.tick.wrapping_add(1);
        let test_share = self.test_loss_at(self.tick);
        if test_share > 0.0 && total > 0 {
            lost = ((total as f64) * test_share) as u64;
            received = total.saturating_sub(lost);
        }

        TakionCongestionPacket {
            word_0: 0,
            received: received as u16,
            lost: lost as u16,
        }
    }

    /// Emits a congestion packet when [`CONGESTION_CONTROL_INTERVAL_MS`] has elapsed since
    /// startup / the last emission.
    pub fn poll_tick(
        &mut self,
        now_ms: u64,
        stats: &mut PacketStats,
    ) -> Option<TakionCongestionPacket> {
        let last = match self.last_sent_ms {
            Some(t) => t,
            None => {
                self.last_sent_ms = Some(now_ms);
                return None;
            }
        };
        if now_ms.saturating_sub(last) >= CONGESTION_CONTROL_INTERVAL_MS {
            self.last_sent_ms = Some(now_ms);
            return Some(self.step(stats));
        }
        None
    }

    /// Next monotonic deadline (ms) for [`Self::poll_tick`].
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.last_sent_ms
            .map(|t| t.saturating_add(CONGESTION_CONTROL_INTERVAL_MS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_stats_wraparound_and_clamp() {
        let mut stats = PacketStats::new();
        stats.push_seq(0xfffe);
        stats.reset();
        stats.push_seq(0xffff);
        stats.push_seq(0x0001); // 0x0000 lost -> diff=3, recv=2, lost=1
        stats.push_generation(8, 2);

        let mut cc = CongestionControl::new(0.20);
        let pkt = cc.step(&mut stats);
        // total = (8+2) + (2+1) = 13, measured lost = 3 -> 23.1% > 20% -> clamped lost = floor(13*0.2) = 2
        assert_eq!(pkt.lost, 2);
        assert_eq!(pkt.received, 11);
    }

    #[test]
    fn downstream_loss_overrides_when_higher() {
        let mut stats = PacketStats::new();
        stats.push_generation(100, 0);
        let mut cc = CongestionControl::new(0.5);
        cc.set_downstream_loss_permille(150); // 15%
        let pkt = cc.step(&mut stats);
        assert_eq!(pkt.lost, 15);
        assert_eq!(pkt.received, 85);
    }
}
