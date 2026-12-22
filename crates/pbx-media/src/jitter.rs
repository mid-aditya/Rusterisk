//! Sans-I/O adaptive jitter buffer with loss detection.
//!
//! Packets are pushed with their arrival time and released in sequence order.
//! The playout depth adapts to the measured interarrival jitter (RFC 3550
//! style estimate); a gap is declared lost once the buffer holds more packets
//! than the target depth or the gap has waited longer than the configured
//! latency.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterConfig {
    pub clock_rate: u32,
    pub packet_ms: u32,
    pub min_depth: usize,
    pub max_depth: usize,
    pub max_latency: Duration,
}

impl JitterConfig {
    pub fn new(clock_rate: u32, packet_ms: u32) -> Self {
        Self {
            clock_rate,
            packet_ms,
            min_depth: 2,
            max_depth: 12,
            max_latency: Duration::from_millis(200),
        }
    }
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self::new(8_000, 20)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitterPacket {
    pub sequence: u16,
    pub timestamp: u32,
    pub payload: Vec<u8>,
    pub received_at: Instant,
}

/// One playout decision: a packet to forward or a sequence to conceal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitterEvent {
    Packet(JitterPacket),
    Lost { sequence: u16 },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitterStats {
    pub received: u64,
    pub emitted: u64,
    pub lost: u64,
    pub late: u64,
    pub duplicates: u64,
    pub overflow: u64,
}

pub struct JitterBuffer {
    config: JitterConfig,
    packets: BTreeMap<u64, JitterPacket>,
    highest_extended: Option<u64>,
    next_extended: Option<u64>,
    jitter: f64,
    last_arrival: Option<(Instant, u32)>,
    stats: JitterStats,
}

impl JitterBuffer {
    pub fn new(config: JitterConfig) -> Self {
        Self {
            config,
            packets: BTreeMap::new(),
            highest_extended: None,
            next_extended: None,
            jitter: 0.0,
            last_arrival: None,
            stats: JitterStats::default(),
        }
    }

    pub fn config(&self) -> JitterConfig {
        self.config
    }

    pub fn stats(&self) -> JitterStats {
        self.stats
    }

    pub fn depth(&self) -> usize {
        self.packets.len()
    }

    /// Jitter estimate in milliseconds.
    pub fn jitter_ms(&self) -> f64 {
        if self.config.clock_rate == 0 {
            return 0.0;
        }
        self.jitter * 1_000.0 / self.config.clock_rate as f64
    }

    /// Playout depth in packets derived from the jitter estimate.
    pub fn target_depth(&self) -> usize {
        let packet_ms = self.config.packet_ms.max(1) as f64;
        let wanted = (self.jitter_ms() / packet_ms).ceil() as usize + 1;
        wanted.clamp(
            self.config.min_depth.max(1),
            self.config.max_depth.max(self.config.min_depth.max(1)),
        )
    }

    pub fn push(&mut self, sequence: u16, timestamp: u32, payload: Vec<u8>, received_at: Instant) {
        self.stats.received += 1;
        self.update_jitter(received_at, timestamp);
        let extended = self.extend(sequence);
        let packet = JitterPacket {
            sequence,
            timestamp,
            payload,
            received_at,
        };
        match self.next_extended {
            Some(next) if extended < next => {
                self.stats.late += 1;
                return;
            }
            _ => {}
        }
        if self.packets.contains_key(&extended) {
            self.stats.duplicates += 1;
            return;
        }
        self.packets.insert(extended, packet);
        while self.packets.len() > self.config.max_depth.max(1) {
            let oldest = self.packets.keys().next().copied();
            let Some(oldest) = oldest else {
                break;
            };
            self.packets.remove(&oldest);
            self.stats.overflow += 1;
        }
    }

    /// Release everything that is due at `now`, at most `limit` events.
    pub fn pop_due(&mut self, now: Instant, limit: usize) -> Vec<JitterEvent> {
        let mut events = Vec::new();
        let mut released = 0;
        while released < limit {
            let Some(next) = self.next_extended else {
                break;
            };
            if let Some(packet) = self.packets.remove(&next) {
                self.next_extended = Some(next.wrapping_add(1));
                self.stats.emitted += 1;
                events.push(JitterEvent::Packet(packet));
                released += 1;
                continue;
            }
            let Some((_, oldest)) = self.packets.iter().next() else {
                break;
            };
            let waited = now.saturating_duration_since(oldest.received_at);
            let behind = self.packets.len() > self.target_depth();
            if !behind && waited < self.config.max_latency {
                break;
            }
            self.next_extended = Some(next.wrapping_add(1));
            self.stats.lost += 1;
            events.push(JitterEvent::Lost {
                sequence: next as u16,
            });
            released += 1;
        }
        events
    }

    pub fn reset(&mut self) {
        self.packets.clear();
        self.highest_extended = None;
        self.next_extended = None;
        self.jitter = 0.0;
        self.last_arrival = None;
        self.stats = JitterStats::default();
    }

    fn update_jitter(&mut self, received_at: Instant, timestamp: u32) {
        let Some((last_received, last_timestamp)) = self.last_arrival else {
            self.last_arrival = Some((received_at, timestamp));
            self.next_extended.get_or_insert(0);
            return;
        };
        let arrival_units = received_at
            .saturating_duration_since(last_received)
            .as_secs_f64()
            * self.config.clock_rate as f64;
        let timestamp_units = timestamp.wrapping_sub(last_timestamp) as i32 as f64;
        let deviation = (arrival_units - timestamp_units).abs();
        self.jitter += (deviation - self.jitter) / 16.0;
        self.last_arrival = Some((received_at, timestamp));
    }

    fn extend(&mut self, sequence: u16) -> u64 {
        let extended = match self.highest_extended {
            None => {
                self.next_extended = Some(sequence as u64);
                sequence as u64
            }
            Some(highest) => {
                let base = highest & !0xFFFF;
                let mut candidate = base | sequence as u64;
                if candidate + 0x8000 < highest {
                    candidate += 0x1_0000;
                } else if candidate > highest + 0x8000 {
                    candidate = candidate.saturating_sub(0x1_0000);
                }
                candidate
            }
        };
        self.highest_extended = Some(match self.highest_extended {
            Some(highest) => highest.max(extended),
            None => extended,
        });
        extended
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer() -> (JitterBuffer, Instant) {
        (JitterBuffer::new(JitterConfig::default()), Instant::now())
    }

    fn push(buffer: &mut JitterBuffer, start: Instant, sequence: u16, offset_ms: u64) {
        let timestamp = 160u32.wrapping_mul(sequence as u32);
        buffer.push(
            sequence,
            timestamp,
            vec![sequence as u8],
            start + Duration::from_millis(offset_ms),
        );
    }

    #[test]
    fn releases_packets_in_sequence_order() {
        let (mut buffer, start) = buffer();
        push(&mut buffer, start, 10, 0);
        push(&mut buffer, start, 12, 20);
        push(&mut buffer, start, 11, 25);
        let events = buffer.pop_due(start + Duration::from_millis(40), 8);
        let sequences: Vec<u16> = events
            .iter()
            .filter_map(|event| match event {
                JitterEvent::Packet(packet) => Some(packet.sequence),
                JitterEvent::Lost { .. } => None,
            })
            .collect();
        assert_eq!(sequences, vec![10, 11, 12]);
        assert_eq!(buffer.stats().emitted, 3);
        assert_eq!(buffer.depth(), 0);
    }

    #[test]
    fn declares_loss_after_latency() {
        let (mut buffer, start) = buffer();
        push(&mut buffer, start, 20, 0);
        push(&mut buffer, start, 22, 20);
        let events = buffer.pop_due(start + Duration::from_millis(10), 8);
        assert_eq!(events.len(), 1, "only the first packet is ready");
        let events = buffer.pop_due(start + Duration::from_millis(260), 8);
        assert_eq!(
            events,
            vec![
                JitterEvent::Lost { sequence: 21 },
                JitterEvent::Packet(JitterPacket {
                    sequence: 22,
                    timestamp: 160 * 22,
                    payload: vec![22],
                    received_at: start + Duration::from_millis(20),
                }),
            ]
        );
        assert_eq!(buffer.stats().lost, 1);
    }

    #[test]
    fn drops_duplicates_and_late_packets() {
        let (mut buffer, start) = buffer();
        push(&mut buffer, start, 30, 0);
        push(&mut buffer, start, 30, 5);
        push(&mut buffer, start, 31, 10);
        let _ = buffer.pop_due(start + Duration::from_millis(20), 8);
        push(&mut buffer, start, 29, 30);
        let stats = buffer.stats();
        assert_eq!(stats.duplicates, 1);
        assert_eq!(stats.late, 1);
        assert_eq!(stats.emitted, 2);
    }

    #[test]
    fn adapts_target_depth_to_measured_jitter() {
        let (mut buffer, start) = buffer();
        assert_eq!(buffer.target_depth(), 2);
        let mut offset = 0u64;
        let mut slow = false;
        for sequence in 1..=20u16 {
            offset += if slow { 80 } else { 20 };
            slow = !slow;
            push(&mut buffer, start, sequence, offset);
        }
        assert!(
            buffer.jitter_ms() > 20.0,
            "jitter estimate should rise: {}",
            buffer.jitter_ms()
        );
        assert!(buffer.target_depth() > 2);
        assert!(buffer.target_depth() <= 12);
    }

    #[test]
    fn keeps_depth_bounded_by_max_depth() {
        let config = JitterConfig {
            max_depth: 3,
            ..JitterConfig::default()
        };
        let mut buffer = JitterBuffer::new(config);
        let start = Instant::now();
        for sequence in 0..6u16 {
            push(&mut buffer, start, sequence, sequence as u64 * 20);
        }
        assert_eq!(buffer.depth(), 3);
        assert_eq!(buffer.stats().overflow, 3);
    }

    #[test]
    fn handles_sequence_number_wraparound() {
        let (mut buffer, start) = buffer();
        push(&mut buffer, start, 65_534, 0);
        push(&mut buffer, start, 65_535, 20);
        push(&mut buffer, start, 0, 40);
        push(&mut buffer, start, 1, 60);
        let events = buffer.pop_due(start + Duration::from_millis(80), 8);
        let sequences: Vec<u16> = events
            .iter()
            .filter_map(|event| match event {
                JitterEvent::Packet(packet) => Some(packet.sequence),
                JitterEvent::Lost { .. } => None,
            })
            .collect();
        assert_eq!(sequences, vec![65_534, 65_535, 0, 1]);
    }
}
