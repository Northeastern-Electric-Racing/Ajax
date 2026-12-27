//! Loads ELF, HEX, and BIN firmware and checks it fits the ECU's flash.

use crate::types::Firmware;
use ajax_config::types::McuDefinition;
use anyhow::{Context, Result};
use crc::{CRC_32_MPEG_2, Crc};
use ihex::Record;
use object::{
    LittleEndian,
    elf::{ELFMAG, EM_ARM, FileHeader32, PT_LOAD},
    read::elf::{FileHeader, ProgramHeader},
};
use std::{collections::BTreeMap, fs, path::Path};

/// Loads an image by file extension, or by ELF header if there is none, and validates it.
pub fn load(path: &Path, mcu: &McuDefinition) -> Result<Firmware> {
    let file = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let firmware = match extension.as_str() {
        "bin" => return load_bin(file, mcu.flash.address, mcu),
        "hex" | "ihex" => create_mapped("HEX", read_hex(file, mcu)?)?,
        "elf" | "axf" => create_mapped("ELF", read_elf(&file, mcu)?)?,
        _ if file.starts_with(&ELFMAG) => create_mapped("ELF", read_elf(&file, mcu)?)?,
        _ => anyhow::bail!(
            "unsupported firmware format; expected .bin, .hex, .ihex, .elf, .axf, or an extensionless ELF binary"
        ),
    };

    validate(&firmware, mcu)?;
    Ok(firmware)
}

/// Loads an image from the contents of a BIN file built for `address`, and validates it.
pub fn load_bin(data: Vec<u8>, address: u32, mcu: &McuDefinition) -> Result<Firmware> {
    let firmware = Firmware {
        crc32: crc32_stm32(&data),
        data,
        address,
        format: "BIN",
    };
    validate(&firmware, mcu)?;
    Ok(firmware)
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
        let record = Record::from_record_string(line)
            .with_context(|| format!("invalid HEX at line {}", line_index + 1))?;
        match record {
            Record::Data { offset, value } => {
                let address = address_base + u32::from(offset);
                insert(&mut memory, address, &value, mcu)?;
            }
            Record::EndOfFile => {
                has_end_record = true;
                break;
            }
            Record::ExtendedSegmentAddress(segment) => address_base = u32::from(segment) << 4,
            Record::ExtendedLinearAddress(upper) => address_base = u32::from(upper) << 16,
            // Start addresses are not part of the image.
            Record::StartSegmentAddress { .. } | Record::StartLinearAddress(_) => {}
        }
    }
    anyhow::ensure!(has_end_record, "HEX file is incomplete: no end record");
    Ok(memory)
}

/// Collects the bytes of loadable 32-bit ARM ELF segments by address.
fn read_elf(elf: &[u8], mcu: &McuDefinition) -> Result<BTreeMap<u32, u8>> {
    let header = FileHeader32::<LittleEndian>::parse(elf).context("invalid ELF file")?;
    anyhow::ensure!(header.e_machine(LittleEndian) == EM_ARM, "ELF is not ARM");

    let mut memory = BTreeMap::new();
    for segment in header
        .program_headers(LittleEndian, elf)
        .context("invalid ELF file")?
    {
        // Use the load address, where initialized data is stored in flash.
        let address = segment.p_paddr(LittleEndian);
        let data = segment
            .data(LittleEndian, elf)
            .ok()
            .context("ELF segment is outside the file")?;
        // RAM-only segments are not flashed; everything else must fit the flash region.
        if segment.p_type(LittleEndian) == PT_LOAD
            && !data.is_empty()
            && !(mcu.ram.address..mcu.ram.end()).contains(&address)
        {
            insert(&mut memory, address, data, mcu)?;
        }
    }
    Ok(memory)
}

/// Flattens bytes by address into one image, filling gaps with 0xFF.
fn create_mapped(format: &'static str, memory: BTreeMap<u32, u8>) -> Result<Firmware> {
    let first = *memory
        .keys()
        .next()
        .ok_or_else(|| anyhow::anyhow!("firmware contains no flash data"))?;
    let last = *memory.keys().next_back().unwrap();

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

/// Checks the image's address and size, and that its vector table points into RAM and flash.
fn validate(firmware: &Firmware, mcu: &McuDefinition) -> Result<()> {
    anyhow::ensure!(
        firmware.address == mcu.flash.address,
        "firmware starts at 0x{:08X}; expected 0x{:08X}",
        firmware.address,
        mcu.flash.address
    );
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

/// CRC-32 as the bootloader computes it.
fn crc32_stm32(data: &[u8]) -> u32 {
    Crc::<u32>::new(&CRC_32_MPEG_2).checksum(data)
}

/// Stores data by address, rejecting data outside flash or that conflicts with earlier data.
fn insert(
    memory: &mut BTreeMap<u32, u8>,
    address: u32,
    data: &[u8],
    mcu: &McuDefinition,
) -> Result<()> {
    // Check before storing the data, so a large file cannot use up memory.
    anyhow::ensure!(
        address >= mcu.flash.address
            && (address as u64 + data.len() as u64) <= mcu.flash.end() as u64,
        "firmware data at 0x{address:08X} is outside the flash region"
    );
    for (address, &value) in (address..).zip(data) {
        if let Some(old) = memory.insert(address, value) {
            anyhow::ensure!(
                old == value,
                "conflicting firmware bytes at 0x{address:08X}"
            );
        }
    }
    Ok(())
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
        assert!(error.contains("invalid characters"));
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
                format!("firmware data at {address} is outside the flash region")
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
