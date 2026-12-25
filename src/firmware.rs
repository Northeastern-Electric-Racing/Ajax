//! Loads ELF, HEX, and BIN firmware and checks it fits the ECU's flash.

use crate::types::Firmware;
use ajax_config::types::McuDefinition;
use anyhow::{Context, Result};
use std::{collections::BTreeMap, fs, path::Path};

const CRC_POLYNOMIAL: u32 = 0x04C1_1DB7;

// Values from the ELF format.
const ELF_MAGIC: &[u8] = b"\x7FELF";
const ELFCLASS32: u8 = 1;
const ELFDATA2LSB: u8 = 1;
const EM_ARM: u16 = 40;
const PT_LOAD: u32 = 1;
const ELF_HEADER_SIZE: usize = 52;
const PROGRAM_HEADER_SIZE: usize = 32;

// Values from the Intel HEX format.
const HEX_DATA: u8 = 0x00;
const HEX_END_OF_FILE: u8 = 0x01;
const HEX_SEGMENT_ADDRESS: u8 = 0x02;
const HEX_SEGMENT_START: u8 = 0x03;
const HEX_LINEAR_ADDRESS: u8 = 0x04;
const HEX_LINEAR_START: u8 = 0x05;
/// Bytes in a record besides its data: length, address, type, and checksum.
const HEX_RECORD_OVERHEAD: usize = 5;

/// Loads an image by file extension, or by ELF header if there is none, and validates it.
pub fn load(path: &Path, mcu: &McuDefinition) -> Result<Firmware> {
    let file = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let firmware = match extension.as_str() {
        "bin" => load_bin(file, mcu),
        "hex" | "ihex" => create_mapped(mcu, "HEX", read_hex(file, mcu)?)?,
        "elf" | "axf" => return load_elf(&file, mcu),
        _ if file.starts_with(ELF_MAGIC) => return load_elf(&file, mcu),
        _ => anyhow::bail!(
            "unsupported firmware format; expected .bin, .hex, .ihex, .elf, .axf, or an extensionless ELF binary"
        ),
    };

    validate(&firmware, mcu)?;
    Ok(firmware)
}

/// Loads an image from the contents of an ELF file and validates it.
pub fn load_elf(elf: &[u8], mcu: &McuDefinition) -> Result<Firmware> {
    let firmware = create_mapped(mcu, "ELF", read_elf(elf, mcu)?)?;
    validate(&firmware, mcu)?;
    Ok(firmware)
}

/// Loads a raw binary, placed at the start of the flash region.
fn load_bin(data: Vec<u8>, mcu: &McuDefinition) -> Firmware {
    Firmware {
        crc32: crc32_stm32(&data),
        data,
        address: mcu.flash.address,
        format: "BIN",
    }
}

/// Parses Intel HEX records into bytes by address.
fn read_hex(file: Vec<u8>, mcu: &McuDefinition) -> Result<BTreeMap<u32, u8>> {
    let text = String::from_utf8(file)
        .ok()
        .context("HEX file is not text")?;
    let mut memory = BTreeMap::new();
    let mut address_base = 0u32;
    let mut has_end_record = false;

    for (line_index, source) in text.lines().enumerate() {
        let line = source.trim();
        if line.is_empty() {
            continue;
        }
        anyhow::ensure!(
            line.starts_with(':'),
            "invalid HEX record at line {}",
            line_index + 1
        );
        let raw = decode_hex(&line[1..])
            .with_context(|| format!("invalid HEX at line {}", line_index + 1))?;
        anyhow::ensure!(
            raw.len() >= HEX_RECORD_OVERHEAD,
            "HEX record too short at line {}",
            line_index + 1
        );
        let length = raw[0] as usize;
        anyhow::ensure!(
            raw.len() == length + HEX_RECORD_OVERHEAD,
            "HEX length mismatch at line {}",
            line_index + 1
        );
        let checksum = raw.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        anyhow::ensure!(
            checksum == 0,
            "HEX checksum failed at line {}",
            line_index + 1
        );

        let offset = u16::from_be_bytes([raw[1], raw[2]]) as u32;
        let record_type = raw[3];
        let payload = &raw[4..4 + length];

        match record_type {
            HEX_DATA => {
                let address = address_base + offset;
                // Check before storing the data, so a large file cannot use up memory.
                anyhow::ensure!(
                    address >= mcu.flash.address
                        && (address as u64 + length as u64) <= mcu.flash.end() as u64,
                    "HEX data at 0x{address:08X} is outside the flash region"
                );
                for (i, value) in payload.iter().enumerate() {
                    insert_byte(&mut memory, address + i as u32, *value)?;
                }
            }
            HEX_END_OF_FILE => {
                has_end_record = true;
                break;
            }
            HEX_SEGMENT_ADDRESS => {
                anyhow::ensure!(payload.len() == 2, "invalid extended segment record");
                address_base = (u16::from_be_bytes([payload[0], payload[1]]) as u32) << 4;
            }
            HEX_LINEAR_ADDRESS => {
                anyhow::ensure!(payload.len() == 2, "invalid extended linear record");
                address_base = (u16::from_be_bytes([payload[0], payload[1]]) as u32) << 16;
            }
            // Start addresses are not part of the image.
            HEX_SEGMENT_START | HEX_LINEAR_START => {}
            other => anyhow::bail!("unsupported HEX record type 0x{other:02X}"),
        }
    }
    anyhow::ensure!(has_end_record, "HEX file is incomplete: no end record");
    Ok(memory)
}

/// Collects the bytes of loadable 32-bit ARM ELF segments by address.
fn read_elf(elf: &[u8], mcu: &McuDefinition) -> Result<BTreeMap<u32, u8>> {
    anyhow::ensure!(elf.starts_with(ELF_MAGIC), "file must be an ELF image");
    anyhow::ensure!(elf.len() >= ELF_HEADER_SIZE, "ELF file is too short");
    anyhow::ensure!(elf[4] == ELFCLASS32, "only 32-bit ELF is supported");
    anyhow::ensure!(elf[5] == ELFDATA2LSB, "only little-endian ELF is supported");
    anyhow::ensure!(u16_le(elf, 18) == EM_ARM, "ELF is not ARM");

    let phoff = u32_le(elf, 28) as usize;
    let phentsize = u16_le(elf, 42) as usize;
    let phnum = u16_le(elf, 44) as usize;
    anyhow::ensure!(
        phentsize >= PROGRAM_HEADER_SIZE,
        "invalid ELF program header size"
    );

    let mut memory = BTreeMap::new();
    for index in 0..phnum {
        let off = phoff
            .checked_add(index * phentsize)
            .ok_or_else(|| anyhow::anyhow!("ELF header overflow"))?;
        anyhow::ensure!(
            off + phentsize <= elf.len(),
            "ELF program header outside file"
        );
        let h = &elf[off..off + phentsize];
        if u32_le(h, 0) != PT_LOAD {
            continue;
        }

        let file_offset = u32_le(h, 4) as usize;
        let virtual_address = u32_le(h, 8);
        let physical_address = u32_le(h, 12);
        let file_size = u32_le(h, 16) as usize;
        // Prefer the load address, where initialized data is stored in flash.
        let address = if physical_address != 0 {
            physical_address
        } else {
            virtual_address
        };

        // RAM-only segments are not flashed; everything else must fit the flash region.
        if file_size == 0 || (mcu.ram.address..mcu.ram.end()).contains(&address) {
            continue;
        }
        anyhow::ensure!(
            address >= mcu.flash.address
                && (address as u64 + file_size as u64) <= mcu.flash.end() as u64,
            "ELF segment at 0x{address:08X} is outside the flash region"
        );
        anyhow::ensure!(
            file_offset + file_size <= elf.len(),
            "ELF loadable segment outside file"
        );

        for (i, value) in elf[file_offset..file_offset + file_size].iter().enumerate() {
            insert_byte(&mut memory, address + i as u32, *value)?;
        }
    }
    Ok(memory)
}

/// Flattens bytes by address into one image from the flash start, filling gaps with 0xFF.
fn create_mapped(
    mcu: &McuDefinition,
    format: &'static str,
    memory: BTreeMap<u32, u8>,
) -> Result<Firmware> {
    let first = *memory
        .keys()
        .next()
        .ok_or_else(|| anyhow::anyhow!("firmware contains no flash data"))?;
    let last = *memory.keys().next_back().unwrap();
    anyhow::ensure!(
        first == mcu.flash.address,
        "firmware starts at 0x{first:08X}; expected 0x{:08X}",
        mcu.flash.address
    );

    let mut data = vec![0xFFu8; (last - first + 1) as usize];
    for (address, value) in memory {
        data[(address - first) as usize] = value;
    }
    Ok(Firmware {
        crc32: crc32_stm32(&data),
        data,
        address: first,
        format,
    })
}

/// Checks the image's size, and that its vector table points into RAM and flash.
fn validate(firmware: &Firmware, mcu: &McuDefinition) -> Result<()> {
    anyhow::ensure!(
        firmware.data.len() >= 8,
        "firmware does not contain a complete vector table"
    );
    anyhow::ensure!(
        firmware.data.len() <= mcu.flash.size as usize,
        "firmware is larger than the flash region"
    );

    let stack_pointer = u32_le(&firmware.data, 0);
    let reset_handler = u32_le(&firmware.data, 4);
    // The lowest bit marks Thumb code and is not part of the address.
    let reset_address = reset_handler & !1;
    let stack_valid = (mcu.ram.address..=mcu.ram.end()).contains(&stack_pointer)
        && stack_pointer.is_multiple_of(8);
    let reset_valid =
        (reset_handler & 1) != 0 && (mcu.flash.address..mcu.flash.end()).contains(&reset_address);
    anyhow::ensure!(
        stack_valid && reset_valid,
        "firmware vector table is not valid for the ECU's MCU"
    );
    Ok(())
}

/// CRC-32 as the bootloader computes it: polynomial 0x04C11DB7, initial 0xFFFFFFFF, no reflection.
pub fn crc32_stm32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &value in data {
        crc ^= (value as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ CRC_POLYNOMIAL
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Stores a byte, rejecting a different value already at that address.
fn insert_byte(memory: &mut BTreeMap<u32, u8>, address: u32, value: u8) -> Result<()> {
    if let Some(old) = memory.insert(address, value) {
        anyhow::ensure!(
            old == value,
            "conflicting firmware bytes at 0x{address:08X}"
        );
    }
    Ok(())
}

fn decode_hex(text: &str) -> Result<Vec<u8>> {
    anyhow::ensure!(text.is_ascii(), "non-ASCII hex characters");
    anyhow::ensure!(text.len().is_multiple_of(2), "odd hex length");
    let mut out = Vec::with_capacity(text.len() / 2);
    for i in (0..text.len()).step_by(2) {
        out.push(u8::from_str_radix(&text[i..i + 2], 16)?);
    }
    Ok(out)
}

fn u16_le(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ajax_config::types::Region;

    const MCU: McuDefinition = McuDefinition {
        flash: Region {
            address: 0x0801_0000,
            size: 0xF_0000,
        },
        ram: Region {
            address: 0x2000_0000,
            size: 0xA_0000,
        },
    };

    fn read_hex_error(bytes: &[u8]) -> String {
        format!("{:#}", read_hex(bytes.to_vec(), &MCU).unwrap_err())
    }

    #[test]
    fn rejects_non_ascii_hex() {
        let error = read_hex_error(":10000000é0\n".as_bytes());
        assert!(error.contains("non-ASCII hex characters"));
    }

    #[test]
    fn rejects_hex_that_is_not_text() {
        assert_eq!(read_hex_error(b"\x7fELF\xff\xfe"), "HEX file is not text");
    }

    #[test]
    fn rejects_hex_outside_flash() {
        for (hex, address) in [
            // Extended linear address 0xFFFF, then 4 bytes at 0xFFFE run past 0xFFFFFFFF.
            (
                ":02000004FFFFFC\n:04FFFE00AABBCCDDF1\n:00000001FF\n",
                "0xFFFFFFFE",
            ),
            // 4 bytes at 0x080FFFFE run past the end of flash.
            (
                ":02000004080FE3\n:04FFFE00AABBCCDDF1\n:00000001FF\n",
                "0x080FFFFE",
            ),
            // 4 bytes at 0x0800FFFE start before flash.
            (
                ":020000040800F2\n:04FFFE00AABBCCDDF1\n:00000001FF\n",
                "0x0800FFFE",
            ),
        ] {
            assert_eq!(
                read_hex_error(hex.as_bytes()),
                format!("HEX data at {address} is outside the flash region")
            );
        }
    }

    #[test]
    fn requires_hex_end_record() {
        // 4 bytes at 0x080FFFFC end exactly at the end of flash.
        let hex = ":02000004080FE3\n:04FFFC00AABBCCDDF3\n";
        assert_eq!(
            read_hex_error(hex.as_bytes()),
            "HEX file is incomplete: no end record"
        );
        let memory = read_hex(format!("{hex}:00000001FF\n").into_bytes(), &MCU).unwrap();
        assert_eq!(memory.len(), 4);
        assert_eq!(memory[&0x080F_FFFF], 0xDD);
    }
}
