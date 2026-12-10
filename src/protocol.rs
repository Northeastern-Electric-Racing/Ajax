//! Bootloader CAN protocol bytes; these must match the bootloader in firmware-rs.

use std::fmt;

pub const ACK: u8 = 0x5A;
pub const NACK: u8 = 0xB5;

pub const GET_INFO: u8 = 0xA1;
pub const GET_STATUS: u8 = 0xA2;
pub const START_UPDATE: u8 = 0xA3;
pub const WRITE_MEMORY: u8 = 0xA4;
pub const COMPUTE_CRC: u8 = 0xA5;
pub const ACTIVATE: u8 = 0xA6;
pub const START_APP: u8 = 0xA7;

/// Largest block written by one WRITE_MEMORY request.
pub const MAXIMUM_WRITE_SIZE: usize = 256;
/// Image bytes in each data packet, after its sequence byte.
pub const WRITE_FRAME_PAYLOAD_SIZE: usize = 7;

// Third byte of a WRITE_MEMORY ACK.
pub const WRITE_READY: u8 = 0x01;
pub const WRITE_FRAME_STORED: u8 = 0x02;
pub const WRITE_DONE: u8 = 0x03;

/// A bootloader reply to WRITE_MEMORY or its data frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteReply {
    /// Ready for data from this frame.
    Ready(u8),
    /// This frame was stored.
    FrameStored(u8),
    /// The block is in flash.
    Written,
    Rejected(NackReason),
}

/// Why the bootloader NACKed WRITE_MEMORY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NackReason {
    /// No reason byte.
    Unspecified,
    NotStarted,
    BadOffset,
    OutOfRange,
    FrameTooLong,
    FlashFailed,
    InvalidRequest,
    Unknown(u8),
}

impl From<u8> for NackReason {
    fn from(byte: u8) -> Self {
        match byte {
            0x01 => Self::NotStarted,
            0x02 => Self::BadOffset,
            0x03 => Self::OutOfRange,
            0x04 => Self::FrameTooLong,
            0x05 => Self::FlashFailed,
            0x06 => Self::InvalidRequest,
            other => Self::Unknown(other),
        }
    }
}

impl fmt::Display for NackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unspecified => f.write_str("no reason given"),
            Self::NotStarted => f.write_str("update not started"),
            Self::BadOffset => f.write_str("offset is not the next expected block"),
            Self::OutOfRange => f.write_str("block misaligned or past the end of the image"),
            Self::FrameTooLong => f.write_str("data frame longer than the block"),
            Self::FlashFailed => f.write_str("flash write failed"),
            Self::InvalidRequest => f.write_str("invalid request"),
            Self::Unknown(byte) => write!(f, "unknown reason 0x{byte:02X}"),
        }
    }
}

/// Parses a WRITE_MEMORY reply.
pub fn parse_write_reply(data: &[u8]) -> Option<WriteReply> {
    match *data {
        [NACK, WRITE_MEMORY] => Some(WriteReply::Rejected(NackReason::Unspecified)),
        [NACK, WRITE_MEMORY, reason] => Some(WriteReply::Rejected(reason.into())),
        [ACK, WRITE_MEMORY, WRITE_READY, next] => Some(WriteReply::Ready(next)),
        [ACK, WRITE_MEMORY, WRITE_FRAME_STORED, sequence] => {
            Some(WriteReply::FrameStored(sequence))
        }
        [ACK, WRITE_MEMORY, WRITE_DONE] => Some(WriteReply::Written),
        _ => None,
    }
}
