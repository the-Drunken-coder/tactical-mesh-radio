//! Versioned binary protocol between a Rust host and a simple radio modem.

use std::error::Error;
use std::fmt::{Display, Formatter};

pub const PROTOCOL_VERSION: u8 = 1;
pub const FRAME_END: u8 = 0xc0;
pub const FRAME_ESCAPE: u8 = 0xdb;
pub const TRANSPOSED_END: u8 = 0xdc;
pub const TRANSPOSED_ESCAPE: u8 = 0xdd;
pub const MAX_BODY_BYTES: usize = 512;
pub const MAX_RF_BYTES: usize = 255;
const HEADER_BYTES: usize = 4;
const CRC_BYTES: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Kind {
    Ping = 0x01,
    GetInfo = 0x02,
    GetClock = 0x03,
    Configure = 0x04,
    SetReceive = 0x05,
    TransmitNow = 0x06,
    TransmitAt = 0x07,
    CancelTransmit = 0x08,
    Cad = 0x09,
    Pong = 0x81,
    Info = 0x82,
    ClockReport = 0x83,
    ConfigureResult = 0x84,
    ReceiveState = 0x85,
    TransmitResult = 0x86,
    ReceivedFrame = 0x87,
    CadResult = 0x88,
    TransmitQueued = 0x89,
    CancelResult = 0x8a,
    Error = 0xff,
}

impl TryFrom<u8> for Kind {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, ProtocolError> {
        match value {
            0x01 => Ok(Self::Ping),
            0x02 => Ok(Self::GetInfo),
            0x03 => Ok(Self::GetClock),
            0x04 => Ok(Self::Configure),
            0x05 => Ok(Self::SetReceive),
            0x06 => Ok(Self::TransmitNow),
            0x07 => Ok(Self::TransmitAt),
            0x08 => Ok(Self::CancelTransmit),
            0x09 => Ok(Self::Cad),
            0x81 => Ok(Self::Pong),
            0x82 => Ok(Self::Info),
            0x83 => Ok(Self::ClockReport),
            0x84 => Ok(Self::ConfigureResult),
            0x85 => Ok(Self::ReceiveState),
            0x86 => Ok(Self::TransmitResult),
            0x87 => Ok(Self::ReceivedFrame),
            0x88 => Ok(Self::CadResult),
            0x89 => Ok(Self::TransmitQueued),
            0x8a => Ok(Self::CancelResult),
            0xff => Ok(Self::Error),
            _ => Err(ProtocolError::UnknownKind),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Packet {
    pub kind: Kind,
    pub request_id: u16,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    BodyTooLarge,
    FrameTooShort,
    UnsupportedVersion,
    UnknownKind,
    BadEscape,
    BadCrc,
}

impl Display for ProtocolError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for ProtocolError {}

impl Packet {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        if self.body.len() > MAX_BODY_BYTES {
            return Err(ProtocolError::BodyTooLarge);
        }
        let mut raw = Vec::with_capacity(HEADER_BYTES + self.body.len() + CRC_BYTES);
        raw.push(PROTOCOL_VERSION);
        raw.push(self.kind as u8);
        raw.extend_from_slice(&self.request_id.to_be_bytes());
        raw.extend_from_slice(&self.body);
        raw.extend_from_slice(&crc16_ccitt(&raw).to_be_bytes());

        let mut framed = Vec::with_capacity(raw.len() + 2);
        framed.push(FRAME_END);
        for byte in raw {
            match byte {
                FRAME_END => framed.extend_from_slice(&[FRAME_ESCAPE, TRANSPOSED_END]),
                FRAME_ESCAPE => {
                    framed.extend_from_slice(&[FRAME_ESCAPE, TRANSPOSED_ESCAPE]);
                }
                _ => framed.push(byte),
            }
        }
        framed.push(FRAME_END);
        Ok(framed)
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ProtocolError> {
        if raw.len() < HEADER_BYTES + CRC_BYTES {
            return Err(ProtocolError::FrameTooShort);
        }
        if raw[0] != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion);
        }
        let body_end = raw.len() - CRC_BYTES;
        if body_end - HEADER_BYTES > MAX_BODY_BYTES {
            return Err(ProtocolError::BodyTooLarge);
        }
        let expected_crc = u16::from_be_bytes([raw[body_end], raw[body_end + 1]]);
        if crc16_ccitt(&raw[..body_end]) != expected_crc {
            return Err(ProtocolError::BadCrc);
        }
        Ok(Self {
            kind: Kind::try_from(raw[1])?,
            request_id: u16::from_be_bytes([raw[2], raw[3]]),
            body: raw[HEADER_BYTES..body_end].to_vec(),
        })
    }
}

#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
    escaped: bool,
    in_frame: bool,
}

impl Decoder {
    pub fn push(&mut self, byte: u8) -> Option<Result<Packet, ProtocolError>> {
        if byte == FRAME_END {
            self.escaped = false;
            if !self.in_frame {
                self.in_frame = true;
                self.buffer.clear();
                return None;
            }
            if self.buffer.is_empty() {
                return None;
            }
            let raw = std::mem::take(&mut self.buffer);
            return Some(Packet::decode(&raw));
        }
        if !self.in_frame {
            return None;
        }
        if self.buffer.len() > HEADER_BYTES + MAX_BODY_BYTES + CRC_BYTES {
            self.buffer.clear();
            self.escaped = false;
            return Some(Err(ProtocolError::BodyTooLarge));
        }
        if self.escaped {
            self.escaped = false;
            match byte {
                TRANSPOSED_END => self.buffer.push(FRAME_END),
                TRANSPOSED_ESCAPE => self.buffer.push(FRAME_ESCAPE),
                _ => {
                    self.buffer.clear();
                    return Some(Err(ProtocolError::BadEscape));
                }
            }
        } else if byte == FRAME_ESCAPE {
            self.escaped = true;
        } else {
            self.buffer.push(byte);
        }
        None
    }
}

pub const fn crc16_ccitt(bytes: &[u8]) -> u16 {
    let mut crc = 0xffff_u16;
    let mut index = 0;
    while index < bytes.len() {
        crc ^= (bytes[index] as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
            bit += 1;
        }
        index += 1;
    }
    crc
}

pub fn put_u16(body: &mut Vec<u8>, value: u16) {
    body.extend_from_slice(&value.to_be_bytes());
}

pub fn put_u32(body: &mut Vec<u8>, value: u32) {
    body.extend_from_slice(&value.to_be_bytes());
}

pub fn put_u64(body: &mut Vec<u8>, value: u64) {
    body.extend_from_slice(&value.to_be_bytes());
}

pub fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

pub fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

pub fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::{Decoder, FRAME_END, FRAME_ESCAPE, Kind, MAX_BODY_BYTES, Packet};

    #[test]
    fn round_trips_escaped_binary_incrementally() {
        let packet = Packet {
            kind: Kind::TransmitAt,
            request_id: 0x1234,
            body: vec![1, FRAME_END, 2, FRAME_ESCAPE, 3],
        };
        let encoded = packet.encode().unwrap();
        let mut decoder = Decoder::default();
        let packet_out = encoded
            .into_iter()
            .find_map(|byte| decoder.push(byte))
            .expect("one packet")
            .unwrap();
        assert_eq!(packet_out, packet);
    }

    #[test]
    fn crc_rejects_corruption() {
        let packet = Packet {
            kind: Kind::Ping,
            request_id: 1,
            body: Vec::new(),
        };
        let mut encoded = packet.encode().unwrap();
        encoded[2] ^= 1;
        let mut decoder = Decoder::default();
        let result = encoded
            .into_iter()
            .find_map(|byte| decoder.push(byte))
            .expect("one packet");
        assert!(result.is_err());
    }

    #[test]
    fn ignores_boot_text_before_first_boundary() {
        let packet = Packet {
            kind: Kind::Ping,
            request_id: 9,
            body: Vec::new(),
        };
        let mut stream = b"ESP-ROM:esp32s3 boot noise\r\n".to_vec();
        stream.extend_from_slice(&packet.encode().unwrap());
        let mut decoder = Decoder::default();
        let packet_out = stream
            .into_iter()
            .find_map(|byte| decoder.push(byte))
            .expect("one packet")
            .unwrap();
        assert_eq!(packet_out, packet);
    }

    #[test]
    fn ignores_unbounded_boot_noise_before_first_boundary() {
        let packet = Packet {
            kind: Kind::Ping,
            request_id: 10,
            body: Vec::new(),
        };
        let mut stream = vec![b'x'; 4 * MAX_BODY_BYTES];
        stream.extend_from_slice(&packet.encode().unwrap());
        let mut decoder = Decoder::default();
        let results: Vec<_> = stream
            .into_iter()
            .filter_map(|byte| decoder.push(byte))
            .collect();
        assert_eq!(results, vec![Ok(packet)]);
    }

    #[test]
    fn every_kind_discriminant_round_trips() {
        let kinds = [
            Kind::Ping,
            Kind::GetInfo,
            Kind::GetClock,
            Kind::Configure,
            Kind::SetReceive,
            Kind::TransmitNow,
            Kind::TransmitAt,
            Kind::CancelTransmit,
            Kind::Cad,
            Kind::Pong,
            Kind::Info,
            Kind::ClockReport,
            Kind::ConfigureResult,
            Kind::ReceiveState,
            Kind::TransmitResult,
            Kind::ReceivedFrame,
            Kind::CadResult,
            Kind::TransmitQueued,
            Kind::CancelResult,
            Kind::Error,
        ];
        for kind in kinds {
            assert_eq!(Kind::try_from(kind as u8), Ok(kind));
        }
    }
}
