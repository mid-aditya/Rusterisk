//! DTMF: RFC 4733 telephone-events and in-band tone detection.

/// RTP clock rate used by telephone-event payloads.
pub const TELEPHONE_EVENT_CLOCK: u32 = 8_000;
/// Conventional dynamic payload type for telephone-event.
pub const DEFAULT_TELEPHONE_EVENT_PT: u8 = 101;
/// SDP encoding name for RFC 4733 events.
pub const TELEPHONE_EVENT_ENCODING: &str = "telephone-event";
/// Events advertised in `a=fmtp` for DTMF.
pub const TELEPHONE_EVENT_FMTP: &str = "0-16";

const MAX_EVENT_DURATION: u16 = u16::MAX;
const DEFAULT_VOLUME: u8 = 10;

/// The sixteen DTMF digits (RFC 4733 event codes 0-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DtmfDigit {
    D0,
    D1,
    D2,
    D3,
    D4,
    D5,
    D6,
    D7,
    D8,
    D9,
    Star,
    Hash,
    A,
    B,
    C,
    D,
}

impl DtmfDigit {
    pub const ALL: [DtmfDigit; 16] = [
        DtmfDigit::D0,
        DtmfDigit::D1,
        DtmfDigit::D2,
        DtmfDigit::D3,
        DtmfDigit::D4,
        DtmfDigit::D5,
        DtmfDigit::D6,
        DtmfDigit::D7,
        DtmfDigit::D8,
        DtmfDigit::D9,
        DtmfDigit::Star,
        DtmfDigit::Hash,
        DtmfDigit::A,
        DtmfDigit::B,
        DtmfDigit::C,
        DtmfDigit::D,
    ];

    pub fn event_code(self) -> u8 {
        match self {
            DtmfDigit::D0 => 0,
            DtmfDigit::D1 => 1,
            DtmfDigit::D2 => 2,
            DtmfDigit::D3 => 3,
            DtmfDigit::D4 => 4,
            DtmfDigit::D5 => 5,
            DtmfDigit::D6 => 6,
            DtmfDigit::D7 => 7,
            DtmfDigit::D8 => 8,
            DtmfDigit::D9 => 9,
            DtmfDigit::Star => 10,
            DtmfDigit::Hash => 11,
            DtmfDigit::A => 12,
            DtmfDigit::B => 13,
            DtmfDigit::C => 14,
            DtmfDigit::D => 15,
        }
    }

    pub fn from_event_code(code: u8) -> Option<Self> {
        Self::ALL.get(code as usize).copied()
    }

    pub fn as_char(self) -> char {
        match self {
            DtmfDigit::D0 => '0',
            DtmfDigit::D1 => '1',
            DtmfDigit::D2 => '2',
            DtmfDigit::D3 => '3',
            DtmfDigit::D4 => '4',
            DtmfDigit::D5 => '5',
            DtmfDigit::D6 => '6',
            DtmfDigit::D7 => '7',
            DtmfDigit::D8 => '8',
            DtmfDigit::D9 => '9',
            DtmfDigit::Star => '*',
            DtmfDigit::Hash => '#',
            DtmfDigit::A => 'A',
            DtmfDigit::B => 'B',
            DtmfDigit::C => 'C',
            DtmfDigit::D => 'D',
        }
    }

    pub fn from_char(value: char) -> Option<Self> {
        match value.to_ascii_uppercase() {
            '0' => Some(DtmfDigit::D0),
            '1' => Some(DtmfDigit::D1),
            '2' => Some(DtmfDigit::D2),
            '3' => Some(DtmfDigit::D3),
            '4' => Some(DtmfDigit::D4),
            '5' => Some(DtmfDigit::D5),
            '6' => Some(DtmfDigit::D6),
            '7' => Some(DtmfDigit::D7),
            '8' => Some(DtmfDigit::D8),
            '9' => Some(DtmfDigit::D9),
            '*' => Some(DtmfDigit::Star),
            '#' => Some(DtmfDigit::Hash),
            'A' => Some(DtmfDigit::A),
            'B' => Some(DtmfDigit::B),
            'C' => Some(DtmfDigit::C),
            'D' => Some(DtmfDigit::D),
            _ => None,
        }
    }

    /// (row, column) frequencies in hertz.
    pub fn frequencies(self) -> (f64, f64) {
        let (row, column) = match self {
            DtmfDigit::D0 => (3, 1),
            DtmfDigit::D1 => (0, 0),
            DtmfDigit::D2 => (0, 1),
            DtmfDigit::D3 => (0, 2),
            DtmfDigit::D4 => (1, 0),
            DtmfDigit::D5 => (1, 1),
            DtmfDigit::D6 => (1, 2),
            DtmfDigit::D7 => (2, 0),
            DtmfDigit::D8 => (2, 1),
            DtmfDigit::D9 => (2, 2),
            DtmfDigit::Star => (3, 0),
            DtmfDigit::Hash => (3, 2),
            DtmfDigit::A => (0, 3),
            DtmfDigit::B => (1, 3),
            DtmfDigit::C => (2, 3),
            DtmfDigit::D => (3, 3),
        };
        (ROW_FREQUENCIES[row], COLUMN_FREQUENCIES[column])
    }

    pub fn from_frequencies(row: f64, column: f64) -> Option<Self> {
        Self::ALL.into_iter().find(|digit| {
            let (row_hz, column_hz) = digit.frequencies();
            row_hz == row && column_hz == column
        })
    }
}

impl std::fmt::Display for DtmfDigit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.as_char().to_string())
    }
}

pub const ROW_FREQUENCIES: [f64; 4] = [697.0, 770.0, 852.0, 941.0];
pub const COLUMN_FREQUENCIES: [f64; 4] = [1209.0, 1336.0, 1477.0, 1633.0];

/// RFC 4733 telephone-event payload (4 bytes on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelephoneEvent {
    pub event: u8,
    pub end: bool,
    pub volume: u8,
    pub duration: u16,
}

impl TelephoneEvent {
    /// Start of a digit, `duration` in RTP timestamp units (8 kHz samples).
    pub fn new(digit: DtmfDigit, duration: u16) -> Self {
        Self {
            event: digit.event_code(),
            end: false,
            volume: DEFAULT_VOLUME,
            duration,
        }
    }

    /// Final packet of a digit, carrying the total duration.
    pub fn end(digit: DtmfDigit, duration: u16) -> Self {
        Self {
            event: digit.event_code(),
            end: true,
            volume: DEFAULT_VOLUME,
            duration,
        }
    }

    pub fn digit(&self) -> Option<DtmfDigit> {
        DtmfDigit::from_event_code(self.event)
    }

    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 4 {
            return None;
        }
        Some(Self {
            event: payload[0],
            end: payload[1] & 0x80 != 0,
            volume: payload[1] & 0x3F,
            duration: u16::from_be_bytes([payload[2], payload[3]]),
        })
    }

    pub fn encode(&self) -> [u8; 4] {
        let mut payload = [0u8; 4];
        payload[0] = self.event;
        payload[1] = (if self.end { 0x80 } else { 0 }) | (self.volume & 0x3F);
        payload[2..4].copy_from_slice(&self.duration.to_be_bytes());
        payload
    }
}

/// In-band detection result for one digit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InbandEvent {
    Started(DtmfDigit),
    Ended(DtmfDigit, u32),
}

const MIN_MEAN_SQUARE: f64 = 2_500.0;
const MIN_TONE_RATIO: f64 = 0.05;
const MIN_DOMINANCE: f64 = 4.0;
const MIN_DIGIT_MS: u32 = 40;

/// In-band DTMF detector using a Goertzel filter bank on 20 ms blocks.
///
/// Emits `Started` once a digit is stable and `Ended` with the measured
/// duration when the digit stops or changes.
pub struct InbandDetector {
    sample_rate: f64,
    block_size: usize,
    block_ms: u32,
    buffer: Vec<i16>,
    current: Option<DtmfDigit>,
    frames: u32,
}

impl InbandDetector {
    pub fn new(sample_rate: u32) -> Self {
        let block_size = (sample_rate as usize * 20 / 1000).max(16);
        Self {
            sample_rate: sample_rate as f64,
            block_size,
            block_ms: 20,
            buffer: Vec::new(),
            current: None,
            frames: 0,
        }
    }

    pub fn process(&mut self, pcm: &[i16]) -> Vec<InbandEvent> {
        self.buffer.extend_from_slice(pcm);
        let mut events = Vec::new();
        while self.buffer.len() >= self.block_size {
            let block: Vec<i16> = self.buffer.drain(..self.block_size).collect();
            let digit = self.detect(&block);
            self.advance(digit, &mut events);
        }
        events
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.current = None;
        self.frames = 0;
    }

    fn advance(&mut self, digit: Option<DtmfDigit>, events: &mut Vec<InbandEvent>) {
        if let Some(current) = self.current {
            if digit == Some(current) {
                self.frames += 1;
                return;
            }
            if self.frames * self.block_ms >= MIN_DIGIT_MS {
                events.push(InbandEvent::Ended(current, self.frames * self.block_ms));
            }
            self.current = None;
            self.frames = 0;
        }
        if let Some(next) = digit {
            self.current = Some(next);
            self.frames = 1;
            events.push(InbandEvent::Started(next));
        }
    }

    fn detect(&self, block: &[i16]) -> Option<DtmfDigit> {
        let energy: f64 = block.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let mean_square = energy / block.len() as f64;
        if mean_square < MIN_MEAN_SQUARE {
            return None;
        }
        let rows: Vec<f64> = ROW_FREQUENCIES
            .iter()
            .map(|&frequency| goertzel(block, self.sample_rate, frequency))
            .collect();
        let columns: Vec<f64> = COLUMN_FREQUENCIES
            .iter()
            .map(|&frequency| goertzel(block, self.sample_rate, frequency))
            .collect();
        let (row, row_power) = strongest(&rows)?;
        let (column, column_power) = strongest(&columns)?;
        let normalizer = energy * block.len() as f64;
        if row_power / normalizer < MIN_TONE_RATIO || column_power / normalizer < MIN_TONE_RATIO {
            return None;
        }
        if !dominates(&rows, row, row_power) || !dominates(&columns, column, column_power) {
            return None;
        }
        DtmfDigit::from_frequencies(ROW_FREQUENCIES[row], COLUMN_FREQUENCIES[column])
    }
}

fn goertzel(block: &[i16], sample_rate: f64, frequency: f64) -> f64 {
    let length = block.len();
    let k = (frequency * length as f64 / sample_rate).round();
    let omega = 2.0 * std::f64::consts::PI * k / length as f64;
    let coefficient = 2.0 * omega.cos();
    let mut first = 0.0;
    let mut second = 0.0;
    for &sample in block {
        let value = coefficient * first - second + sample as f64;
        second = first;
        first = value;
    }
    first * first + second * second - coefficient * first * second
}

fn strongest(powers: &[f64]) -> Option<(usize, f64)> {
    powers
        .iter()
        .enumerate()
        .max_by(|left, right| left.1.total_cmp(right.1))
        .map(|(index, &power)| (index, power))
}

fn dominates(powers: &[f64], index: usize, power: f64) -> bool {
    let runner_up = powers
        .iter()
        .enumerate()
        .filter(|(other, _)| *other != index)
        .map(|(_, &value)| value)
        .fold(0.0, f64::max);
    runner_up * MIN_DOMINANCE <= power
}

/// Duration in RTP timestamp units for a number of milliseconds.
pub fn duration_units(duration_ms: u32) -> u16 {
    let samples = duration_ms as u64 * TELEPHONE_EVENT_CLOCK as u64 / 1000;
    samples.min(MAX_EVENT_DURATION as u64) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dtmf_tone(digit: DtmfDigit, milliseconds: u32, amplitude: f64) -> Vec<i16> {
        let (row, column) = digit.frequencies();
        let samples = 8_000 * milliseconds as usize / 1000;
        (0..samples)
            .map(|index| {
                let time = index as f64 / 8_000.0;
                let value = (2.0 * std::f64::consts::PI * row * time).sin()
                    + (2.0 * std::f64::consts::PI * column * time).sin();
                (value * amplitude / 2.0) as i16
            })
            .collect()
    }

    fn silence(milliseconds: u32) -> Vec<i16> {
        vec![0i16; 8_000 * milliseconds as usize / 1000]
    }

    #[test]
    fn telephone_event_encodes_rfc4733_payload() {
        let start = TelephoneEvent::new(DtmfDigit::D5, 1_600);
        assert_eq!(start.encode(), [5, 0x0A, 0x06, 0x40]);
        assert_eq!(TelephoneEvent::decode(&start.encode()), Some(start));
        let end = TelephoneEvent::end(DtmfDigit::D5, 1_600);
        assert_eq!(end.encode(), [5, 0x8A, 0x06, 0x40]);
        assert_eq!(TelephoneEvent::decode(&end.encode()), Some(end));
        assert_eq!(end.digit(), Some(DtmfDigit::D5));
        assert!(TelephoneEvent::decode(&[5, 0, 0]).is_none());
    }

    #[test]
    fn maps_digits_events_and_frequencies() {
        for digit in DtmfDigit::ALL {
            assert_eq!(DtmfDigit::from_event_code(digit.event_code()), Some(digit));
            assert_eq!(DtmfDigit::from_char(digit.as_char()), Some(digit));
            let (row, column) = digit.frequencies();
            assert_eq!(DtmfDigit::from_frequencies(row, column), Some(digit));
        }
        assert_eq!(DtmfDigit::Hash.event_code(), 11);
        assert_eq!(DtmfDigit::from_event_code(16), None);
        assert_eq!(DtmfDigit::from_char('x'), None);
        assert_eq!(duration_units(20), 160);
        assert_eq!(duration_units(1_000), 8_000);
    }

    #[test]
    fn detects_inband_digit_sequence() {
        let mut detector = InbandDetector::new(8_000);
        let mut events = Vec::new();
        events.extend(detector.process(&silence(60)));
        events.extend(detector.process(&dtmf_tone(DtmfDigit::D5, 100, 8_000.0)));
        events.extend(detector.process(&silence(80)));
        events.extend(detector.process(&dtmf_tone(DtmfDigit::Hash, 100, 8_000.0)));
        events.extend(detector.process(&silence(60)));
        assert_eq!(
            events,
            vec![
                InbandEvent::Started(DtmfDigit::D5),
                InbandEvent::Ended(DtmfDigit::D5, 100),
                InbandEvent::Started(DtmfDigit::Hash),
                InbandEvent::Ended(DtmfDigit::Hash, 100),
            ]
        );
    }

    #[test]
    fn ignores_single_tone_and_dual_row_ambiguity() {
        let mut detector = InbandDetector::new(8_000);
        let single: Vec<i16> = (0..800)
            .map(|index| {
                let time = index as f64 / 8_000.0;
                ((2.0 * std::f64::consts::PI * 440.0 * time).sin() * 8_000.0) as i16
            })
            .collect();
        assert!(detector.process(&single).is_empty());
        assert!(detector.process(&silence(100)).is_empty());

        let ambiguous: Vec<i16> = (0..800)
            .map(|index| {
                let time = index as f64 / 8_000.0;
                let value = (2.0 * std::f64::consts::PI * 697.0 * time).sin()
                    + (2.0 * std::f64::consts::PI * 770.0 * time).sin()
                    + (2.0 * std::f64::consts::PI * 1209.0 * time).sin();
                (value * 3_000.0) as i16
            })
            .collect();
        assert!(detector.process(&ambiguous).is_empty());
    }
}
