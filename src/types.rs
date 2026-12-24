//! Firmware image type.

/// A flat firmware image to write, starting at `address`.
#[derive(Debug, Clone)]
pub struct Firmware {
    pub data: Vec<u8>,
    pub address: u32,
    pub crc32: u32,
    pub format: &'static str,
}
