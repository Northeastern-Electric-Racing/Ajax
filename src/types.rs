//! Firmware image and bootloader status types.

/// A flat firmware image to write, starting at `address`.
#[derive(Debug, Clone)]
pub struct Firmware {
    pub data: Vec<u8>,
    pub address: u32,
    pub crc32: u32,
    pub format: &'static str,
}

/// Bootloader status; `version` holds the major and minor numbers in its high and low nibbles.
#[derive(Debug, Clone, Copy)]
pub struct BootStatus {
    pub version: u8,
}
