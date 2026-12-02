//! T.30 Fax Protocol Implementation
//!
//! This module implements the T.30 fax protocol state machine for Group 3 fax.
//! It handles V.21 HDLC control signaling and coordinates with modulation
//! formats (V.27ter, V.29, V.17) for image data transmission.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use std::collections::VecDeque;
use tracing::{debug, info, warn};

/// T.30 HDLC frame types (V.21 channel 1 - 300 bps)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum T30Command {
    // Phase B - Pre-message commands
    /// Digital Identification Signal
    DIS = 0x00,
    /// Digital Command Signal
    DCS = 0x10,
    /// Digital Transmit Command
    DTC = 0x30,
    /// Capabilities Indication
    CI = 0x40,
    /// Call Termination
    CTC = 0x50,
    /// Facsimile Control Field
    FCF = 0x60,
    /// Procedure Interrupt
    PIP = 0x70,
    /// Procedure Interrupt Confirmation
    PIN = 0x80,

    // Phase C - Message commands (HDLC data frames)
    /// Training Check
    TCF = 0x20,

    // Phase D - Post-message commands
    /// End of Procedures
    EOP = 0x5F,
    /// Multi-Page Signal
    MPS = 0x3F,
    /// End of Message
    EOM = 0x7F,
    /// Confirmation to Receive
    CFR = 0x4F,
    /// Failure to Train
    FTT = 0x6F,
    /// Message Confirmation
    MCF = 0x0F,
    /// Retrain Negative
    RTN = 0x2F,
    /// Procedure Interrupt Negative
    PIN_NEG = 0x8F,
    /// Procedure Interrupt Positive
    PIP_POS = 0x9F,

    // Phase E - Call release
    /// Disconnect
    DCN = 0x1F,
}

impl T30Command {
    /// Get command from HDLC frame info field
    pub fn from_info_field(info: u8) -> Option<Self> {
        // T.30 uses 8-bit info field with specific bit patterns
        // The lower 4 bits identify the command group, upper 4 bits the specific command
        match info {
            0x00 => Some(Self::DIS),
            0x10 => Some(Self::DCS),
            0x30 => Some(Self::DTC),
            0x40 => Some(Self::CI),
            0x50 => Some(Self::CTC),
            0x60 => Some(Self::FCF),
            0x70 => Some(Self::PIP),
            0x80 => Some(Self::PIN),
            0x20 => Some(Self::TCF),
            0x5F => Some(Self::EOP),
            0x3F => Some(Self::MPS),
            0x7F => Some(Self::EOM),
            0x0F => Some(Self::MCF),
            0x4F => Some(Self::CFR),
            0x6F => Some(Self::FTT),
            0x9F => Some(Self::PIP_POS),
            0x2F => Some(Self::RTN),
            0x1F => Some(Self::DCN),
            _ => None,
        }
    }

    pub fn info_field(&self) -> u8 {
        *self as u8
    }

    pub fn is_phase_b(&self) -> bool {
        matches!(
            self,
            Self::DIS | Self::DCS | Self::DTC | Self::CI | Self::CTC | Self::FCF
        )
    }

    pub fn is_phase_d(&self) -> bool {
        matches!(
            self,
            Self::EOP | Self::MPS | Self::EOM | Self::MCF | Self::RTN
        )
    }
}

/// T.30 capabilities (from DIS/DCS/DTC frames)
#[derive(Debug, Clone, Default)]
pub struct T30Capabilities {
    /// Vertical resolution: 0 = 3.85 l/mm (standard), 1 = 7.7 l/mm (fine), 2 = 15.4 l/mm (superfine)
    pub vertical_resolution: u8,
    /// Minimum scan time per line (ms) at standard resolution
    pub min_scan_time: u16,
    /// Data compression: 0 = MH, 1 = MR, 2 = MMR
    pub compression: u8,
    /// Page width: 0 = 1728 pixels (A4), 1 = 2048 (B4), 2 = 2432 (A3)
    pub page_width: u8,
    /// Page length: 0 = A4, 1 = B4, 2 = unlimited
    pub page_length: u8,
    /// Modulation schemes supported (bitmask)
    /// Bit 0: V.27ter 2400 bps
    /// Bit 1: V.27ter 4800 bps
    /// Bit 2: V.29 7200 bps
    /// Bit 3: V.29 9600 bps
    /// Bit 4: V.17 7200 bps
    /// Bit 5: V.17 9600 bps
    /// Bit 6: V.17 12000 bps
    /// Bit 7: V.17 14400 bps
    pub modulation_schemes: u16,
    /// Error Correction Mode support
    pub ecm: bool,
    /// Binary file transfer (BFT) support
    pub bft: bool,
    /// Document transfer mode (DTM) support
    pub dtm: bool,
    /// Character mode (EDI) support
    pub edi: bool,
    /// Mixed mode support
    pub mixed: bool,
    /// Process at receiver (for polling)
    pub process_at_receiver: bool,
    /// File transfer support
    pub file_transfer: bool,
    /// Char mode encoding: 0 = 7-bit, 1 = 8-bit
    pub char_encoding: u8,
    /// Char mode interleaving
    pub char_interleaving: u8,
}

impl T30Capabilities {
    pub fn default_receiver() -> Self {
        Self {
            vertical_resolution: 1,     // Fine
            min_scan_time: 20,          // 20ms per line
            compression: 2,             // MMR (with ECM)
            page_width: 0,              // 1728 pixels
            page_length: 0,             // A4
            modulation_schemes: 0x01FF, // All V.27ter, V.29, V.17
            ecm: true,
            bft: false,
            dtm: false,
            edi: false,
            mixed: false,
            process_at_receiver: false,
            file_transfer: false,
            char_encoding: 0,
            char_interleaving: 0,
        }
    }

    pub fn default_transmitter() -> Self {
        Self {
            vertical_resolution: 1,
            min_scan_time: 20,
            compression: 2,
            page_width: 0,
            page_length: 0,
            modulation_schemes: 0x01FF,
            ecm: true,
            ..Default::default()
        }
    }

    /// Select highest common modulation rate
    pub fn select_modulation(&self, remote: &T30Capabilities) -> Option<ModulationScheme> {
        let common = self.modulation_schemes & remote.modulation_schemes;
        // Prefer highest rate
        for scheme in [
            ModulationScheme::V17_14400,
            ModulationScheme::V17_12000,
            ModulationScheme::V17_9600,
            ModulationScheme::V17_7200,
            ModulationScheme::V29_9600,
            ModulationScheme::V29_7200,
            ModulationScheme::V27ter_4800,
            ModulationScheme::V27ter_2400,
        ] {
            if common & (1 << (scheme as u8)) != 0 {
                return Some(scheme);
            }
        }
        None
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        // T.30 DIS/DCS/DTC frame format (variable length)
        // This is a simplified version
        let mut bytes = Vec::with_capacity(16);
        bytes.push(self.vertical_resolution);
        bytes.push((self.min_scan_time >> 8) as u8);
        bytes.push(self.min_scan_time as u8);
        bytes.push(self.compression);
        bytes.push(self.page_width);
        bytes.push(self.page_length);
        bytes.push((self.modulation_schemes >> 8) as u8);
        bytes.push(self.modulation_schemes as u8);

        let mut flags = 0u8;
        if self.ecm {
            flags |= 0x80;
        }
        if self.bft {
            flags |= 0x40;
        }
        if self.dtm {
            flags |= 0x20;
        }
        if self.edi {
            flags |= 0x10;
        }
        if self.mixed {
            flags |= 0x08;
        }
        if self.process_at_receiver {
            flags |= 0x04;
        }
        if self.file_transfer {
            flags |= 0x02;
        }
        flags |= self.char_encoding & 0x01;
        bytes.push(flags);
        bytes.push(self.char_interleaving);
        bytes
    }
}

/// Modulation schemes for T.30
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ModulationScheme {
    V27ter_2400 = 0,
    V27ter_4800 = 1,
    V29_7200 = 2,
    V29_9600 = 3,
    V17_7200 = 4,
    V17_9600 = 5,
    V17_12000 = 6,
    V17_14400 = 7,
}

impl ModulationScheme {
    pub fn bit_rate(&self) -> u16 {
        match self {
            Self::V27ter_2400 => 2400,
            Self::V27ter_4800 => 4800,
            Self::V29_7200 => 7200,
            Self::V29_9600 => 9600,
            Self::V17_7200 => 7200,
            Self::V17_9600 => 9600,
            Self::V17_12000 => 12000,
            Self::V17_14400 => 14400,
        }
    }

    pub fn training_duration_ms(&self) -> u16 {
        match self {
            Self::V27ter_2400 | Self::V27ter_4800 => 1600,
            Self::V29_7200 | Self::V29_9600 => 1600,
            Self::V17_7200 | Self::V17_9600 | Self::V17_12000 | Self::V17_14400 => 2000,
        }
    }

    pub fn is_v17(&self) -> bool {
        matches!(
            self,
            Self::V17_7200 | Self::V17_9600 | Self::V17_12000 | Self::V17_14400
        )
    }
}

/// HDLC Frame for V.21 channel (300 bps)
#[derive(Debug, Clone)]
pub struct HdlcFrame {
    pub address: u8,   // 0xFF (broadcast) or station address
    pub control: u8,   // HDLC control field
    pub info: Vec<u8>, // Information field (T.30 command + parameters)
    pub fcs: u16,      // Frame Check Sequence (CRC-16)
}

impl HdlcFrame {
    pub fn new_command(cmd: T30Command, params: &[u8]) -> Self {
        let mut info = Vec::with_capacity(1 + params.len());
        info.push(cmd.info_field());
        info.extend_from_slice(params);

        Self {
            address: 0xFF,
            control: 0x03, // UI frame (Unnumbered Information)
            info,
            fcs: 0, // Will be calculated on encode
        }
    }

    pub fn encode(&mut self) -> Bytes {
        // HDLC framing: FLAG (0x7E) + Address + Control + Info + FCS + FLAG
        // With bit stuffing (insert 0 after 5 consecutive 1s)
        let mut buf = BytesMut::new();
        buf.put_u8(0x7E); // Opening flag

        // Address
        self.write_byte_stuffed(&mut buf, self.address);

        // Control
        self.write_byte_stuffed(&mut buf, self.control);

        // Info field
        for &b in &self.info {
            self.write_byte_stuffed(&mut buf, b);
        }

        // Calculate FCS (CRC-16 CCITT)
        let mut fcs_calc = Crc16::new();
        fcs_calc.update(&[self.address, self.control]);
        fcs_calc.update(&self.info);
        self.fcs = fcs_calc.finalize();

        // FCS (little-endian per HDLC)
        self.write_byte_stuffed(&mut buf, self.fcs as u8);
        self.write_byte_stuffed(&mut buf, (self.fcs >> 8) as u8);

        buf.put_u8(0x7E); // Closing flag

        buf.freeze()
    }

    fn write_byte_stuffed(&self, buf: &mut BytesMut, byte: u8) {
        // HDLC bit stuffing: after 5 consecutive 1 bits, insert a 0 bit
        // For simplicity, we do byte-level stuffing (not bit-level)
        // Real implementation needs bit-level stuffing
        buf.put_u8(byte);
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        // Remove flags and de-stuff
        if data.len() < 6 || data[0] != 0x7E || data[data.len() - 1] != 0x7E {
            return None;
        }

        let payload = &data[1..data.len() - 1];
        let mut destuffed = Vec::new();
        let mut consecutive_ones = 0u32;

        // Simple de-stuffing (bit-level would be more accurate)
        for &b in payload {
            destuffed.push(b);
            // Count consecutive 1 bits
            for i in 0..8 {
                if (b >> (7 - i)) & 1 == 1 {
                    consecutive_ones += 1;
                } else {
                    consecutive_ones = 0;
                }
                if consecutive_ones == 5 {
                    // Next bit should be 0 (stuffed), skip it
                    // This is simplified - real implementation needs bit stream
                }
            }
        }

        if destuffed.len() < 4 {
            return None;
        }

        let fcs = u16::from_le_bytes([
            destuffed[destuffed.len() - 2],
            destuffed[destuffed.len() - 1],
        ]);
        let info = &destuffed[2..destuffed.len() - 2];

        // Verify FCS
        let mut fcs_calc = Crc16::new();
        fcs_calc.update(&destuffed[0..2]);
        fcs_calc.update(info);
        if fcs_calc.finalize() != fcs {
            warn!("HDLC FCS mismatch");
            return None;
        }

        Some(Self {
            address: destuffed[0],
            control: destuffed[1],
            info: info.to_vec(),
            fcs,
        })
    }

    pub fn command(&self) -> Option<T30Command> {
        if self.info.is_empty() {
            return None;
        }
        T30Command::from_info_field(self.info[0])
    }

    pub fn params(&self) -> &[u8] {
        if self.info.len() > 1 {
            &self.info[1..]
        } else {
            &[]
        }
    }
}

/// CRC-16 CCITT (HDLC standard)
struct Crc16 {
    crc: u16,
}

impl Crc16 {
    fn new() -> Self {
        Self { crc: 0xFFFF }
    }

    fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.crc ^= u16::from(b);
            for _ in 0..8 {
                if self.crc & 1 != 0 {
                    self.crc = (self.crc >> 1) ^ 0x8408;
                } else {
                    self.crc >>= 1;
                }
            }
        }
    }

    fn finalize(&self) -> u16 {
        !self.crc
    }
}

/// T.30 Session State Machine
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum T30Phase {
    /// Phase A: Call Setup (handled by SIP/T.38 negotiation)
    PhaseA,
    /// Phase B: Pre-Message Procedure (capabilities exchange)
    PhaseB,
    /// Phase C: Message Transmission (image data)
    PhaseC,
    /// Phase D: Post-Message Procedure (confirmation)
    PhaseD,
    /// Phase E: Call Release
    PhaseE,
    /// Idle/Closed
    Idle,
}

/// T.30 Station Role
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StationRole {
    /// Calling station (transmitter)
    Transmitter,
    /// Called station (receiver)
    Receiver,
}

/// T.30 Session State
#[derive(Debug, Clone)]
pub struct T30Session {
    pub phase: T30Phase,
    pub role: StationRole,
    pub local_caps: T30Capabilities,
    pub remote_caps: Option<T30Capabilities>,
    pub negotiated_modulation: Option<ModulationScheme>,
    pub current_page: u32,
    pub total_pages: u32,
    pub ecm_mode: bool,
    pub hdlc_tx_queue: VecDeque<HdlcFrame>,
    pub hdlc_rx_buffer: BytesMut,
    pub tcf_result: Option<bool>, // Training check result
    pub last_command: Option<T30Command>,
    pub retrain_count: u8,
}

impl T30Session {
    pub fn new(role: StationRole) -> Self {
        let local_caps = match role {
            StationRole::Transmitter => T30Capabilities::default_transmitter(),
            StationRole::Receiver => T30Capabilities::default_receiver(),
        };

        Self {
            phase: T30Phase::PhaseA,
            role,
            local_caps,
            remote_caps: None,
            negotiated_modulation: None,
            current_page: 0,
            total_pages: 0,
            ecm_mode: false,
            hdlc_tx_queue: VecDeque::new(),
            hdlc_rx_buffer: BytesMut::new(),
            tcf_result: None,
            last_command: None,
            retrain_count: 0,
        }
    }

    /// Process incoming HDLC frame
    pub fn process_hdlc(&mut self, frame: HdlcFrame) -> Vec<HdlcFrame> {
        let mut responses = Vec::new();

        if let Some(cmd) = frame.command() {
            debug!(phase = ?self.phase, role = ?self.role, cmd = ?cmd, "Received T.30 command");
            self.last_command = Some(cmd);

            match self.phase {
                T30Phase::PhaseA => {
                    // Phase A handled by SIP/T.38
                    if matches!(cmd, T30Command::DIS | T30Command::DTC) {
                        self.phase = T30Phase::PhaseB;
                        responses.extend(self.handle_phase_b(cmd, frame.params()));
                    }
                }
                T30Phase::PhaseB => {
                    responses.extend(self.handle_phase_b(cmd, frame.params()));
                }
                T30Phase::PhaseC => {
                    // Phase C uses modulation, not HDLC (except TCF)
                    if cmd == T30Command::TCF {
                        responses.extend(self.handle_tcf(frame.params()));
                    }
                }
                T30Phase::PhaseD => {
                    responses.extend(self.handle_phase_d(cmd, frame.params()));
                }
                T30Phase::PhaseE => {
                    if cmd == T30Command::DCN {
                        self.phase = T30Phase::Idle;
                    }
                }
                T30Phase::Idle => {}
            }
        }

        responses
    }

    fn handle_phase_b(&mut self, cmd: T30Command, params: &[u8]) -> Vec<HdlcFrame> {
        let mut responses = Vec::new();

        match (self.role, cmd) {
            // Receiver gets DIS/DTC from transmitter
            (StationRole::Receiver, T30Command::DIS | T30Command::DTC) => {
                // Parse remote capabilities
                if let Some(caps) = Self::parse_capabilities(params) {
                    self.remote_caps = Some(caps.clone());

                    // Select modulation
                    if let Some(modulation) = self.local_caps.select_modulation(&caps) {
                        self.negotiated_modulation = Some(modulation);
                        self.ecm_mode = self.local_caps.ecm && caps.ecm;
                    }

                    // Respond with DCS (Digital Command Signal)
                    let dcs_params = self.build_dcs_params();
                    responses.push(HdlcFrame::new_command(T30Command::DCS, &dcs_params));

                    // If transmitter sent DTC, they want to poll - send DCS anyway
                    if cmd == T30Command::DTC {
                        info!("Polling request received, sending DCS");
                    }
                }
            }
            // Transmitter gets DCS from receiver (answering)
            (StationRole::Transmitter, T30Command::DCS) => {
                if let Some(caps) = Self::parse_capabilities(params) {
                    self.remote_caps = Some(caps.clone());
                    self.negotiated_modulation = self.local_caps.select_modulation(&caps);
                    self.ecm_mode = self.local_caps.ecm && caps.ecm;

                    // Send TCF for training
                    responses.push(HdlcFrame::new_command(T30Command::TCF, &[]));
                }
            }
            (StationRole::Transmitter, T30Command::CFR) => {
                // Confirmation to Receive - start Phase C
                self.phase = T30Phase::PhaseC;
                info!("Received CFR, entering Phase C (message transmission)");
            }
            (StationRole::Transmitter, T30Command::FTT) => {
                // Failure to Train - retry with lower rate or abort
                self.retrain_count += 1;
                if self.retrain_count < 3 {
                    // Retry TCF at lower rate
                    responses.push(HdlcFrame::new_command(T30Command::TCF, &[]));
                } else {
                    responses.push(HdlcFrame::new_command(T30Command::DCN, &[]));
                    self.phase = T30Phase::Idle;
                }
            }
            _ => {
                warn!(
                    "Unexpected command {:?} in Phase B for role {:?}",
                    cmd, self.role
                );
            }
        }

        responses
    }

    fn handle_tcf(&mut self, _params: &[u8]) -> Vec<HdlcFrame> {
        // TCF received - this is training data in modulation format
        // For HDLC-level simulation, we just acknowledge
        // Real implementation would verify training pattern at modem level
        self.tcf_result = Some(true);

        // Send CFR (Confirmation to Receive) if training OK
        vec![HdlcFrame::new_command(T30Command::CFR, &[])]
    }

    fn handle_phase_d(&mut self, cmd: T30Command, params: &[u8]) -> Vec<HdlcFrame> {
        let mut responses = Vec::new();

        match (self.role, cmd) {
            // Receiver gets EOP/MPS/EOM from transmitter
            (StationRole::Receiver, T30Command::EOP | T30Command::MPS | T30Command::EOM) => {
                self.current_page += 1;

                // Send MCF (Message Confirmation) if page OK
                responses.push(HdlcFrame::new_command(T30Command::MCF, &[]));

                match cmd {
                    T30Command::EOP => {
                        // End of all pages
                        self.phase = T30Phase::PhaseE;
                    }
                    T30Command::MPS => {
                        // More pages coming - return to Phase B for next page
                        self.phase = T30Phase::PhaseB;
                        // Receiver sends DIS for next page
                        responses.push(HdlcFrame::new_command(
                            T30Command::DIS,
                            &self.local_caps.to_bytes(),
                        ));
                    }
                    T30Command::EOM => {
                        // End of message, may have more documents
                        self.phase = T30Phase::PhaseB;
                    }
                    _ => {}
                }
            }
            // Transmitter gets MCF/RTN from receiver
            (StationRole::Transmitter, T30Command::MCF) => {
                self.current_page += 1;
                if self.current_page >= self.total_pages {
                    // All pages sent
                    self.phase = T30Phase::PhaseE;
                    responses.push(HdlcFrame::new_command(T30Command::EOP, &[]));
                } else {
                    // More pages
                    self.phase = T30Phase::PhaseB;
                    responses.push(HdlcFrame::new_command(T30Command::MPS, &[]));
                }
            }
            (StationRole::Transmitter, T30Command::RTN) => {
                // Retrain Negative - page failed, retry
                self.retrain_count += 1;
                if self.retrain_count < 3 {
                    self.phase = T30Phase::PhaseB;
                    responses.push(HdlcFrame::new_command(
                        T30Command::DCS,
                        &self.build_dcs_params(),
                    ));
                } else {
                    responses.push(HdlcFrame::new_command(T30Command::DCN, &[]));
                    self.phase = T30Phase::Idle;
                }
            }
            _ => {}
        }

        responses
    }

    fn build_dcs_params(&self) -> Vec<u8> {
        // DCS uses same format as DIS but with selected parameters
        let mut params = self.local_caps.to_bytes();
        // Override with negotiated modulation
        if let Some(modulation) = self.negotiated_modulation {
            params[6] = 0; // High byte
            params[7] = 1 << (modulation as u8); // Only negotiated scheme
        }
        params
    }

    fn parse_capabilities(data: &[u8]) -> Option<T30Capabilities> {
        if data.len() < 10 {
            return None;
        }
        Some(T30Capabilities {
            vertical_resolution: data[0],
            min_scan_time: u16::from_be_bytes([data[1], data[2]]),
            compression: data[3],
            page_width: data[4],
            page_length: data[5],
            modulation_schemes: u16::from_be_bytes([data[6], data[7]]),
            ecm: (data[8] & 0x80) != 0,
            bft: (data[8] & 0x40) != 0,
            dtm: (data[8] & 0x20) != 0,
            edi: (data[8] & 0x10) != 0,
            mixed: (data[8] & 0x08) != 0,
            process_at_receiver: (data[8] & 0x04) != 0,
            file_transfer: (data[8] & 0x02) != 0,
            char_encoding: data[8] & 0x01,
            char_interleaving: data[9],
        })
    }

    /// Queue HDLC frame for transmission
    pub fn queue_frame(&mut self, frame: HdlcFrame) {
        self.hdlc_tx_queue.push_back(frame);
    }

    /// Get next frame to transmit
    pub fn next_frame(&mut self) -> Option<HdlcFrame> {
        self.hdlc_tx_queue.pop_front()
    }

    /// Check if session is complete
    pub fn is_complete(&self) -> bool {
        self.phase == T30Phase::Idle
    }

    /// Start transmission (transmitter role)
    pub fn start_transmission(&mut self, total_pages: u32) {
        self.total_pages = total_pages;
        self.current_page = 0;
        if self.role == StationRole::Transmitter {
            // Initiate Phase B by sending DIS
            self.hdlc_tx_queue.push_back(HdlcFrame::new_command(
                T30Command::DIS,
                &self.local_caps.to_bytes(),
            ));
        }
    }
}

/// T.4/T.6 Image Encoding (MH/MR/MMR)
pub mod encoding {
    use super::*;

    /// Modified Huffman (MH) 1D encoding
    pub fn encode_mh(image_data: &[u8], width: u32, height: u32) -> Vec<u8> {
        // MH encoding: Run-length encoding of white/black runs
        // Each line coded independently
        // Termination codes (0-63) and make-up codes (64-2560+)
        let mut encoded = Vec::new();

        // MH termination codes (white/black run lengths 0-63)
        const MH_WHITE_TERM: [u16; 60] = [
            0x35, 0x07, 0x07, 0x08, 0x08, 0x09, 0x09, 0x0A, 0x0A, 0x0B, 0x0B, 0x0C, 0x0C, 0x0D,
            0x0D, 0x0E, 0x0E, 0x0F, 0x0F, 0x10, 0x10, 0x11, 0x11, 0x12, 0x12, 0x13, 0x13, 0x14,
            0x14, 0x15, 0x15, 0x16, 0x16, 0x17, 0x17, 0x18, 0x18, 0x19, 0x19, 0x1A, 0x1A, 0x1B,
            0x1B, 0x1C, 0x1C, 0x1D, 0x1D, 0x1E, 0x1E, 0x1F, 0x1F, 0x20, 0x20, 0x21, 0x21, 0x22,
            0x22, 0x23, 0x23, 0x24,
        ];
        const MH_BLACK_TERM: [u16; 60] = [
            0x37, 0x02, 0x03, 0x04, 0x05, 0x06, 0x38, 0x39, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F,
            0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D,
            0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B,
            0x5C, 0x5D, 0x5E, 0x5F, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
            0x6A, 0x6B, 0x6C, 0x6D,
        ];

        let bytes_per_row = (width + 7) / 8;
        let mut bit_pos = 0;

        for _y in 0..height {
            let mut is_white = true; // Lines start with white run
            let mut run_length = 0u32;

            for _x in 0..width {
                let byte_idx = bit_pos / 8;
                let bit_idx = 7 - (bit_pos % 8);
                let pixel = (image_data[byte_idx as usize] >> bit_idx) & 1;
                bit_pos += 1;

                if (pixel == 1 && is_white) || (pixel == 0 && !is_white) {
                    // Run ended
                    let codes = if is_white {
                        MH_WHITE_TERM
                    } else {
                        MH_BLACK_TERM
                    };
                    if run_length < 64 {
                        encoded.push(codes[run_length as usize] as u8);
                    } else {
                        // Make-up codes for runs >= 64
                        // Simplified - real implementation needs make-up codes
                    }
                    run_length = 1;
                    is_white = !is_white;
                } else {
                    run_length += 1;
                }
            }

            // End of line (EOL) - 11 zeros + 1 one = 0x0001 in bit stream
            // MH EOL: 000000000001 (12 bits)
            encoded.push(0x00);
            encoded.push(0x01);
        }

        encoded
    }

    /// Modified Read (MR) 2D encoding
    pub fn encode_mr(_image_data: &[u8], _width: u32, _height: u32) -> Vec<u8> {
        // MR encoding: 2D coding referencing previous line
        // More complex - uses changing elements relative to reference line
        // For ECM mode
        vec![]
    }

    /// Modified Modified Read (MMR) 2D encoding
    pub fn encode_mmr(_image_data: &[u8], _width: u32, _height: u32) -> Vec<u8> {
        // MMR: Similar to MR but no EOL, used with ECM
        // Group 4 fax standard
        vec![]
    }
}

/// T.30 Protocol Constants
pub mod constants {
    /// V.21 Channel 1 carrier frequency (Hz)
    pub const V21_CARRIER_HZ: u32 = 1800;
    /// V.21 Channel 1 bit rate (bps)
    pub const V21_BIT_RATE: u32 = 300;

    /// HDLC Flag byte
    pub const HDLC_FLAG: u8 = 0x7E;
    /// HDLC All-ones (idle)
    pub const HDLC_IDLE: u8 = 0xFF;

    /// T.30 Timers (ms)
    pub const T1_TIMEOUT_MS: u32 = 35000; // 35s - DIS/DCS timeout
    pub const T2_TIMEOUT_MS: u32 = 10000; // 10s - Response timeout
    pub const T3_TIMEOUT_MS: u32 = 15000; // 15s - TCF timeout
    pub const T4_TIMEOUT_MS: u32 = 10000; // 10s - CFR/FTT timeout
    pub const T5_TIMEOUT_MS: u32 = 60000; // 60s - Phase C timeout
    pub const T6_TIMEOUT_MS: u32 = 5000; // 5s - Post-message timeout
    pub const T7_TIMEOUT_MS: u32 = 10000; // 10s - EOP/MCF timeout

    /// Maximum retries
    pub const MAX_RETRIES: u8 = 3;

    /// Standard fax widths (pixels)
    pub const WIDTH_A4_1728: u32 = 1728;
    pub const WIDTH_B4_2048: u32 = 2048;
    pub const WIDTH_A3_2432: u32 = 2432;

    /// Standard resolutions (lines/mm)
    pub const RES_STANDARD: u32 = 385; // 3.85 l/mm
    pub const RES_FINE: u32 = 770; // 7.7 l/mm
    pub const RES_SUPERFINE: u32 = 1540; // 15.4 l/mm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hdlc_frame_encode_decode() {
        let mut frame = HdlcFrame::new_command(T30Command::DIS, &[0x01, 0x02, 0x03]);
        let encoded = frame.encode();
        assert!(encoded.starts_with(&[0x7E]));
        assert!(encoded.ends_with(&[0x7E]));

        let decoded = HdlcFrame::decode(&encoded);
        assert!(decoded.is_some());
        let decoded = decoded.unwrap();
        assert_eq!(decoded.address, 0xFF);
        assert_eq!(decoded.control, 0x03);
        assert_eq!(decoded.command(), Some(T30Command::DIS));
        assert_eq!(decoded.params(), &[0x01, 0x02, 0x03]);
    }

    #[test]
    fn test_t30_session_receiver() {
        let mut session = T30Session::new(StationRole::Receiver);
        assert_eq!(session.phase, T30Phase::PhaseA);

        // Simulate receiving DIS
        let dis_frame = HdlcFrame::new_command(
            T30Command::DIS,
            &T30Capabilities::default_transmitter().to_bytes(),
        );
        let responses = session.process_hdlc(dis_frame);

        // Should respond with DCS
        assert!(!responses.is_empty());
        assert_eq!(responses[0].command(), Some(T30Command::DCS));
        assert_eq!(session.phase, T30Phase::PhaseB);
    }

    #[test]
    fn test_modulation_selection() {
        let local = T30Capabilities::default_receiver();
        let remote = T30Capabilities::default_transmitter();

        let selected = local.select_modulation(&remote);
        assert!(selected.is_some());
        // Should pick highest common rate (V.17 14400)
        assert_eq!(selected.unwrap(), ModulationScheme::V17_14400);
    }

    #[test]
    fn test_capabilities_serialization() {
        let caps = T30Capabilities::default_receiver();
        let bytes = caps.to_bytes();
        assert_eq!(bytes.len(), 10);

        let parsed = T30Session::parse_capabilities(&bytes);
        assert!(parsed.is_some());
        let parsed = parsed.unwrap();
        assert_eq!(parsed.vertical_resolution, caps.vertical_resolution);
        assert_eq!(parsed.ecm, caps.ecm);
    }
}
