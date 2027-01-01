//! CI-V framing for the Xiegu GPA100's Bluetooth link.
//!
//! From WR9R's gpa100_server (https://github.com/ldocull/gpa100_server), GPL-3.0-or-later.
//!
//! The GPA100 exposes a BLE "serial bridge" (service 0xFFE0, characteristic
//! 0xFFE1) and expects to talk to an Icom IC-705. We therefore impersonate the
//! IC-705: we answer the amplifier's CI-V queries and push unsolicited
//! frequency frames whenever the radio's frequency changes.
//!
//! Frame layout: `FE FE <to> <from> <cmd> [data...] FD`.
//! The amp also sends an Icom BLE pairing handshake with frames that start
//! `FE F1 00 <cmd>`.

/// CI-V preamble byte.
pub const PREAMBLE: u8 = 0xFE;
/// CI-V end-of-message byte.
pub const EOM: u8 = 0xFD;
/// The address we answer to: the IC-705's default CI-V address.
pub const RADIO_ADDR: u8 = 0xA4;
/// The controller address the amp uses for itself.
pub const CONTROLLER_ADDR: u8 = 0xE0;

const CMD_FREQ: u8 = 0x03;
const CMD_TX_STATE: u8 = 0x1C;
const CMD_TRANSCEIVER_ID: u8 = 0x19;
const HANDSHAKE_MARK: u8 = 0xF1;

/// Encode a frequency in Hz as 5 CI-V BCD bytes (10 digits, least significant pair first).
pub fn encode_freq_bcd(hz: u64) -> [u8; 5] {
    let mut out = [0u8; 5];
    let mut v = hz.min(9_999_999_999);
    for byte in &mut out {
        let lo = (v % 10) as u8;
        v /= 10;
        let hi = (v % 10) as u8;
        v /= 10;
        *byte = (hi << 4) | lo;
    }
    out
}

/// Decode 5 CI-V BCD bytes into Hz. Returns `None` on non-BCD nibbles.
#[cfg_attr(not(test), allow(dead_code))] // for decoding amp frames while reverse-engineering
pub fn decode_freq_bcd(bytes: &[u8]) -> Option<u64> {
    if bytes.len() != 5 {
        return None;
    }
    let mut hz = 0u64;
    for &b in bytes.iter().rev() {
        let (hi, lo) = (b >> 4, b & 0x0F);
        if hi > 9 || lo > 9 {
            return None;
        }
        hz = hz * 100 + u64::from(hi) * 10 + u64::from(lo);
    }
    Some(hz)
}

/// `FE FE <dest> A4 03 <5 BCD bytes> FD`: a frequency report from the "radio".
pub fn frequency_frame(dest: u8, hz: u64) -> Vec<u8> {
    let mut f = vec![PREAMBLE, PREAMBLE, dest, RADIO_ADDR, CMD_FREQ];
    f.extend_from_slice(&encode_freq_bcd(hz));
    f.push(EOM);
    f
}

/// `FE FE <dest> A4 1C 00 <00|01> FD`: transmit state.
pub fn tx_state_frame(dest: u8, transmitting: bool) -> Vec<u8> {
    vec![
        PREAMBLE,
        PREAMBLE,
        dest,
        RADIO_ADDR,
        CMD_TX_STATE,
        0x00,
        u8::from(transmitting),
        EOM,
    ]
}

/// Splits a BLE notification byte stream into complete frames (`FE ... FD`).
#[derive(Default)]
pub struct FrameParser {
    buf: Vec<u8>,
}

impl FrameParser {
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        loop {
            match self.buf.iter().position(|&b| b == PREAMBLE) {
                None => {
                    self.buf.clear();
                    break;
                }
                Some(start) => {
                    self.buf.drain(..start);
                }
            }
            match self.buf.iter().position(|&b| b == EOM) {
                None => break,
                Some(end) => frames.push(self.buf.drain(..=end).collect()),
            }
        }
        // Never let garbage without a terminator grow without bound.
        if self.buf.len() > 256 {
            self.buf.clear();
        }
        frames
    }
}

/// A message received from the amplifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmpRequest {
    /// `FE FE A4 <from> 03 FD`
    ReadFrequency { from: u8 },
    /// `FE FE A4 <from> 1C 00 FD`
    ReadTxState { from: u8 },
    /// `FE FE A4 <from> 19 00 FD`
    ReadTransceiverId { from: u8 },
    /// `FE F1 00 <cmd> ... FD`: Icom BLE pairing handshake step.
    Handshake { cmd: u8 },
    /// Anything we do not understand (kept for logging).
    Unknown(Vec<u8>),
}

impl AmpRequest {
    /// The amp speaking to the radio: anything understood, or any other frame with the radio's
    /// address on it. (Not an echo of what was sent to the amp, nor noise.)
    pub fn is_from_amp(&self) -> bool {
        match self {
            AmpRequest::Unknown(f) => f.starts_with(&[PREAMBLE, PREAMBLE, RADIO_ADDR]),
            _ => true,
        }
    }
}

pub fn parse_request(frame: &[u8]) -> AmpRequest {
    match frame {
        [PREAMBLE, HANDSHAKE_MARK, 0x00, cmd, ..] => AmpRequest::Handshake { cmd: *cmd },
        [PREAMBLE, PREAMBLE, to, from, rest @ ..] if *to == RADIO_ADDR || *to == 0x00 => {
            let from = *from;
            match rest {
                [CMD_FREQ, EOM] => AmpRequest::ReadFrequency { from },
                [CMD_TX_STATE, 0x00, EOM] => AmpRequest::ReadTxState { from },
                [CMD_TRANSCEIVER_ID, 0x00, EOM] => AmpRequest::ReadTransceiverId { from },
                _ => AmpRequest::Unknown(frame.to_vec()),
            }
        }
        _ => AmpRequest::Unknown(frame.to_vec()),
    }
}

/// The frames to send back for a request, given the radio's current state.
pub fn replies(req: &AmpRequest, freq_hz: Option<u64>, transmitting: bool) -> Vec<Vec<u8>> {
    match *req {
        AmpRequest::ReadFrequency { from } => freq_hz
            .map(|hz| vec![frequency_frame(from, hz)])
            .unwrap_or_default(),
        AmpRequest::ReadTxState { from } => vec![tx_state_frame(from, transmitting)],
        AmpRequest::ReadTransceiverId { from } => vec![vec![
            PREAMBLE,
            PREAMBLE,
            from,
            RADIO_ADDR,
            CMD_TRANSCEIVER_ID,
            0x00,
            RADIO_ADDR,
            EOM,
        ]],
        AmpRequest::Handshake { cmd: 0x63 } => vec![
            vec![PREAMBLE, HANDSHAKE_MARK, 0x00, 0x63, 0x01, EOM],
            vec![PREAMBLE, HANDSHAKE_MARK, 0x00, 0x64, EOM],
        ],
        AmpRequest::Handshake { cmd: cmd @ (0x61 | 0x62) } => {
            vec![vec![PREAMBLE, HANDSHAKE_MARK, 0x00, cmd, EOM]]
        }
        AmpRequest::Handshake { .. } | AmpRequest::Unknown(_) => Vec::new(),
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcd_round_trip() {
        assert_eq!(encode_freq_bcd(14_074_000), [0x00, 0x40, 0x07, 0x14, 0x00]);
        assert_eq!(decode_freq_bcd(&[0x00, 0x40, 0x07, 0x14, 0x00]), Some(14_074_000));
        for hz in [1_840_000, 7_074_123, 28_500_000, 50_313_000] {
            assert_eq!(decode_freq_bcd(&encode_freq_bcd(hz)), Some(hz));
        }
    }

    #[test]
    fn frequency_frame_layout() {
        assert_eq!(
            frequency_frame(CONTROLLER_ADDR, 14_074_000),
            [0xFE, 0xFE, 0xE0, 0xA4, 0x03, 0x00, 0x40, 0x07, 0x14, 0x00, 0xFD]
        );
    }

    #[test]
    fn parser_splits_and_resyncs() {
        let mut p = FrameParser::default();
        assert!(p.push(&[0x00, 0xFE, 0xFE, 0xA4]).is_empty());
        let frames = p.push(&[0xE0, 0x03, 0xFD, 0xFE, 0xFE, 0xA4, 0xE0, 0x1C, 0x00, 0xFD]);
        assert_eq!(frames.len(), 2);
        assert_eq!(parse_request(&frames[0]), AmpRequest::ReadFrequency { from: 0xE0 });
        assert_eq!(parse_request(&frames[1]), AmpRequest::ReadTxState { from: 0xE0 });
    }

    #[test]
    fn what_shows_that_the_amp_is_there() {
        let from_amp = |f: &[u8]| parse_request(f).is_from_amp();
        assert!(from_amp(&[0xFE, 0xFE, 0xA4, 0xE0, 0x03, 0xFD])); // asks the frequency
        assert!(from_amp(&[0xFE, 0xF1, 0x00, 0x61, 0xFD])); // a handshake step
        assert!(from_amp(&[0xFE, 0xFE, 0xA4, 0xE0, 0xFB, 0xFD])); // "OK"
        // Our own frames coming back say nothing about the amp
        assert!(!from_amp(&frequency_frame(CONTROLLER_ADDR, 7_074_000)));
        assert!(!from_amp(&tx_state_frame(CONTROLLER_ADDR, true)));
    }

    #[test]
    fn handshake_replies() {
        let r = replies(&AmpRequest::Handshake { cmd: 0x63 }, None, false);
        assert_eq!(r, vec![vec![0xFE, 0xF1, 0x00, 0x63, 0x01, 0xFD], vec![0xFE, 0xF1, 0x00, 0x64, 0xFD]]);
        let frame = [0xFE, 0xF1, 0x00, 0x61, 0x12, 0x34, 0xFD];
        assert_eq!(parse_request(&frame), AmpRequest::Handshake { cmd: 0x61 });
    }

    #[test]
    fn read_frequency_reply() {
        let r = replies(&AmpRequest::ReadFrequency { from: 0xE0 }, Some(7_074_000), false);
        assert_eq!(r[0], frequency_frame(0xE0, 7_074_000));
        assert!(replies(&AmpRequest::ReadFrequency { from: 0xE0 }, None, false).is_empty());
    }
}
