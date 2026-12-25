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

/// Largest image size START_UPDATE can send, in its 3 size bytes.
pub const MAXIMUM_IMAGE_SIZE: usize = 0xFF_FFFF;
/// Largest block written by one WRITE_MEMORY request.
pub const MAXIMUM_WRITE_SIZE: usize = 256;
/// Image bytes in each data packet, after its sequence byte.
pub const WRITE_FRAME_PAYLOAD_SIZE: usize = 7;

// Third byte of a WRITE_MEMORY ACK.
pub const WRITE_READY: u8 = 0x01;
pub const WRITE_DONE: u8 = 0x03;

/// Displays a command opcode by name, or in hex if unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandName(pub u8);

impl fmt::Display for CommandName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            GET_INFO => f.write_str("GET_INFO"),
            GET_STATUS => f.write_str("GET_STATUS"),
            START_UPDATE => f.write_str("START_UPDATE"),
            WRITE_MEMORY => f.write_str("WRITE_MEMORY"),
            COMPUTE_CRC => f.write_str("COMPUTE_CRC"),
            ACTIVATE => f.write_str("ACTIVATE"),
            START_APP => f.write_str("START_APP"),
            other => write!(f, "command 0x{other:02X}"),
        }
    }
}

/// A bootloader reply to WRITE_MEMORY or its data frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteReply {
    /// Send data from `next`: at the start of a block, after each window, or after a gap.
    /// `window` is the bootloader's window size in frames.
    Ready {
        next: u8,
        window: u8,
    },
    /// The block is in flash.
    Written,
    Nacked(NackReason),
}

/// Why the bootloader NACKed a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NackReason {
    NotStarted,
    BadOffset,
    OutOfRange,
    FrameTooLong,
    FlashFailed,
    InvalidRequest,
    EraseFailed,
    ImageIncomplete,
    CrcMismatch,
    ReadFailed,
    NotVerified,
    ActivateFailed,
    NoValidApp,
    UnknownCommand,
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
            0x07 => Self::EraseFailed,
            0x08 => Self::ImageIncomplete,
            0x09 => Self::CrcMismatch,
            0x0A => Self::ReadFailed,
            0x0B => Self::NotVerified,
            0x0C => Self::ActivateFailed,
            0x0D => Self::NoValidApp,
            0x0E => Self::UnknownCommand,
            other => Self::Unknown(other),
        }
    }
}

impl fmt::Display for NackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotStarted => f.write_str("update not started"),
            Self::BadOffset => f.write_str("offset is not the next expected block"),
            Self::OutOfRange => f.write_str("size, alignment, or range out of bounds"),
            Self::FrameTooLong => f.write_str("data frame longer than the block"),
            Self::FlashFailed => f.write_str("flash write failed"),
            Self::InvalidRequest => f.write_str("invalid request"),
            Self::EraseFailed => f.write_str("flash erase failed"),
            Self::ImageIncomplete => f.write_str("image not fully written"),
            Self::CrcMismatch => f.write_str("CRC mismatch or invalid image"),
            Self::ReadFailed => f.write_str("flash read failed"),
            Self::NotVerified => f.write_str("image not verified"),
            Self::ActivateFailed => f.write_str("marking the image for swap failed"),
            Self::NoValidApp => f.write_str("no valid application"),
            Self::UnknownCommand => f.write_str("unknown command"),
            Self::Unknown(byte) => write!(f, "unknown reason 0x{byte:02X}"),
        }
    }
}

/// Parses an ACK or NACK to `command`; a NACK carries its reason.
pub fn parse_ack(data: &[u8], command: u8) -> Option<Result<(), NackReason>> {
    match *data {
        [ACK, opcode] if opcode == command => Some(Ok(())),
        [NACK, opcode, reason] if opcode == command => Some(Err(reason.into())),
        _ => None,
    }
}

/// Parses a WRITE_MEMORY reply.
pub fn parse_write_reply(data: &[u8]) -> Option<WriteReply> {
    match *data {
        [NACK, WRITE_MEMORY, reason] => Some(WriteReply::Nacked(reason.into())),
        [ACK, WRITE_MEMORY, WRITE_READY, next, window] => Some(WriteReply::Ready { next, window }),
        [ACK, WRITE_MEMORY, WRITE_DONE] => Some(WriteReply::Written),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ready_with_window() {
        assert_eq!(
            parse_write_reply(&[ACK, WRITE_MEMORY, WRITE_READY, 16, 8]),
            Some(WriteReply::Ready {
                next: 16,
                window: 8
            })
        );
    }

    #[test]
    fn rejects_ready_without_window() {
        assert_eq!(
            parse_write_reply(&[ACK, WRITE_MEMORY, WRITE_READY, 16]),
            None
        );
    }

    #[test]
    fn parses_ack_and_nack_reason() {
        assert_eq!(parse_ack(&[ACK, COMPUTE_CRC], COMPUTE_CRC), Some(Ok(())));
        assert_eq!(
            parse_ack(&[NACK, COMPUTE_CRC, 0x09], COMPUTE_CRC),
            Some(Err(NackReason::CrcMismatch))
        );
        assert_eq!(parse_ack(&[NACK, ACTIVATE], ACTIVATE), None);
        assert_eq!(parse_ack(&[ACK, ACTIVATE], COMPUTE_CRC), None);
    }

    #[test]
    fn names_commands() {
        assert_eq!(CommandName(COMPUTE_CRC).to_string(), "COMPUTE_CRC");
        assert_eq!(CommandName(0xEE).to_string(), "command 0xEE");
    }

    #[test]
    fn parses_written_and_nack() {
        assert_eq!(
            parse_write_reply(&[ACK, WRITE_MEMORY, WRITE_DONE]),
            Some(WriteReply::Written)
        );
        assert_eq!(
            parse_write_reply(&[NACK, WRITE_MEMORY, 0x05]),
            Some(WriteReply::Nacked(NackReason::FlashFailed))
        );
    }
}
