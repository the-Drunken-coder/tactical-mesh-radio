use crate::{BROADCAST_NODE, NodeId};
use std::error::Error;
use std::fmt::{Display, Formatter};

const MAGIC: [u8; 3] = *b"TMR";
const WIRE_VERSION: u8 = 1;
pub const FRAME_HEADER_BYTES: usize = 16;
pub const MAX_RADIO_FRAME_BYTES: usize = 255;
pub const MAX_FRAME_PAYLOAD_BYTES: usize = MAX_RADIO_FRAME_BYTES - FRAME_HEADER_BYTES;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum FrameType {
    Data = 1,
    Ack = 2,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    pub frame_type: FrameType,
    pub source: NodeId,
    pub destination: NodeId,
    pub sequence: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameError {
    TooShort,
    BadMagic,
    UnsupportedVersion,
    UnknownType,
    InvalidLength,
    InvalidAddress,
    InvalidAck,
    PayloadTooLarge,
}

impl Display for FrameError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for FrameError {}

fn valid_unicast(node: NodeId) -> bool {
    node != 0 && node != BROADCAST_NODE
}

impl Frame {
    pub fn encode(&self) -> Result<Vec<u8>, FrameError> {
        if !valid_unicast(self.source) || !valid_unicast(self.destination) {
            return Err(FrameError::InvalidAddress);
        }
        if self.payload.len() > MAX_FRAME_PAYLOAD_BYTES {
            return Err(FrameError::PayloadTooLarge);
        }
        if self.frame_type == FrameType::Ack && !self.payload.is_empty() {
            return Err(FrameError::InvalidAck);
        }

        let mut bytes = vec![0; FRAME_HEADER_BYTES + self.payload.len()];
        bytes[0..3].copy_from_slice(&MAGIC);
        bytes[3] = WIRE_VERSION;
        bytes[4] = self.frame_type as u8;
        bytes[6..8].copy_from_slice(&self.source.to_be_bytes());
        bytes[8..10].copy_from_slice(&self.destination.to_be_bytes());
        bytes[10..14].copy_from_slice(&self.sequence.to_be_bytes());
        let payload_len =
            u16::try_from(self.payload.len()).map_err(|_| FrameError::PayloadTooLarge)?;
        bytes[14..16].copy_from_slice(&payload_len.to_be_bytes());
        bytes[FRAME_HEADER_BYTES..].copy_from_slice(&self.payload);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() < FRAME_HEADER_BYTES {
            return Err(FrameError::TooShort);
        }
        if bytes[0..3] != MAGIC {
            return Err(FrameError::BadMagic);
        }
        if bytes[3] != WIRE_VERSION {
            return Err(FrameError::UnsupportedVersion);
        }
        let frame_type = match bytes[4] {
            1 => FrameType::Data,
            2 => FrameType::Ack,
            _ => return Err(FrameError::UnknownType),
        };
        let source = NodeId::from_be_bytes([bytes[6], bytes[7]]);
        let destination = NodeId::from_be_bytes([bytes[8], bytes[9]]);
        if !valid_unicast(source) || !valid_unicast(destination) {
            return Err(FrameError::InvalidAddress);
        }
        let payload_len = usize::from(u16::from_be_bytes([bytes[14], bytes[15]]));
        if payload_len > MAX_FRAME_PAYLOAD_BYTES || bytes.len() != FRAME_HEADER_BYTES + payload_len
        {
            return Err(FrameError::InvalidLength);
        }
        if frame_type == FrameType::Ack && payload_len != 0 {
            return Err(FrameError::InvalidAck);
        }
        Ok(Self {
            frame_type,
            source,
            destination,
            sequence: u32::from_be_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]),
            payload: bytes[FRAME_HEADER_BYTES..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Frame, FrameError, FrameType};

    #[test]
    fn round_trips_stable_wire_bytes() {
        let frame = Frame {
            frame_type: FrameType::Data,
            source: 7,
            destination: 11,
            sequence: 0x0102_0304,
            payload: vec![0x10, 0x20, 0x30],
        };
        let encoded = frame.encode().unwrap();
        assert_eq!(&encoded[10..14], &[1, 2, 3, 4]);
        assert_eq!(Frame::decode(&encoded), Ok(frame));
    }

    #[test]
    fn rejects_version_and_length_changes() {
        let frame = Frame {
            frame_type: FrameType::Data,
            source: 1,
            destination: 2,
            sequence: 1,
            payload: vec![3],
        };
        let mut encoded = frame.encode().unwrap();
        encoded[3] = 2;
        assert_eq!(Frame::decode(&encoded), Err(FrameError::UnsupportedVersion));
        encoded[3] = 1;
        encoded[15] = 2;
        assert_eq!(Frame::decode(&encoded), Err(FrameError::InvalidLength));
    }
}
