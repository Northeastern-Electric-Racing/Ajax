//! Flashes an ECU over CAN: enter the bootloader, write the image, check its CRC, and activate it.

use crate::{
    can::{CanFrame, SocketCan},
    protocol,
    types::{BootStatus, Firmware},
};
use ajax_config::types::EcuDefinition;
use anyhow::{Context, Result};
use std::{
    io::{self, Write},
    thread,
    time::{Duration, Instant},
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const PACKET_TIMEOUT: Duration = Duration::from_millis(500);
const RETRY_DELAY: Duration = Duration::from_millis(100);
const BOOT_DELAY: Duration = Duration::from_millis(750);
const MAX_ATTEMPTS: usize = 3;
const MAX_WRITE_ATTEMPTS: usize = 3;

enum AckStatus {
    Ack,
    Nack,
    Timeout,
}

/// Runs bootloader commands for one ECU over a CAN socket.
pub struct FirmwareFlashManager {
    can: SocketCan,
    ecu: EcuDefinition,
    boot_request_data: Vec<u8>,
}

impl FirmwareFlashManager {
    pub fn new(can: SocketCan, ecu: EcuDefinition, boot_request_data: Vec<u8>) -> Self {
        Self {
            can,
            ecu,
            boot_request_data,
        }
    }

    /// Sleeps for `duration`, stopping early if the flash is cancelled.
    fn wait(&self, duration: Duration) -> Result<()> {
        let deadline = Instant::now() + duration;
        loop {
            self.can.check_cancelled()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    /// Checks that the bootloader responds.
    pub fn ping(&self) -> Result<()> {
        self.retry("ping", || {
            self.send_command_wait_ack(&[protocol::GET_INFO], protocol::GET_INFO, COMMAND_TIMEOUT)
        })
    }

    /// Asks the running application to reset into the bootloader, then waits for its response.
    pub fn request_bootloader(&self) -> Result<()> {
        let id = self.ecu.boot_request_can_id()?;

        for attempt in 1..=MAX_ATTEMPTS {
            self.can.send(id, &self.boot_request_data)?;
            self.wait(BOOT_DELAY)?;

            if self
                .send_command_wait_ack(&[protocol::GET_INFO], protocol::GET_INFO, COMMAND_TIMEOUT)
                .is_ok()
            {
                return Ok(());
            }

            if attempt < MAX_ATTEMPTS {
                self.wait(RETRY_DELAY)?;
            }
        }

        anyhow::bail!("failed to enter bootloader after {MAX_ATTEMPTS} attempts")
    }

    /// Reads the bootloader version.
    pub fn get_status(&self) -> Result<BootStatus> {
        self.retry("get-status", || self.get_status_once())
    }

    /// Asks the bootloader to start the application.
    pub fn start_application(&self) -> Result<()> {
        self.send_command_wait_ack(&[protocol::START_APP], protocol::START_APP, COMMAND_TIMEOUT)
    }

    /// Flashes the image, drawing progress on the terminal.
    pub fn flash(&self, image: &Firmware, already_in_bootloader: bool) -> Result<()> {
        self.flash_with_progress(image, already_in_bootloader, print_progress)?;
        println!();
        Ok(())
    }

    /// Flashes the image, reporting each step's percent, stage, and detail to `progress`.
    ///
    /// The image is only activated once the bootloader's CRC matches.
    pub fn flash_with_progress(
        &self,
        image: &Firmware,
        already_in_bootloader: bool,
        mut progress: impl FnMut(f64, &str, Option<&str>) -> Result<()>,
    ) -> Result<()> {
        if !already_in_bootloader {
            progress(1.0, "Entering bootloader", None)?;
            self.request_bootloader()?;
        }

        progress(3.0, "Detecting bootloader", None)?;
        let _status = self.get_status()?;

        progress(5.0, "Starting update", None)?;
        self.retry("start-update", || self.start_update(image))?;

        let mut completed = 0usize;
        while completed < image.data.len() {
            let length = protocol::MAXIMUM_WRITE_SIZE.min(image.data.len() - completed);
            let block = &image.data[completed..completed + length];
            let offset = completed as u32;
            self.retry_write_block(offset, block)?;
            completed += length;

            let percent = 8.0 + 84.0 * completed as f64 / image.data.len() as f64;
            let detail = format!("{completed}/{} bytes", image.data.len());
            progress(percent, "Programming", Some(&detail))?;
        }

        progress(92.0, "Verifying CRC", None)?;
        let returned_crc = self.retry("compute-crc", || self.verify())?;
        anyhow::ensure!(
            returned_crc == image.crc32,
            "bootloader returned CRC 0x{returned_crc:08X}; expected 0x{:08X}",
            image.crc32
        );

        progress(97.0, "Activating image", None)?;
        self.activate()?;

        progress(100.0, "Complete", None)?;
        Ok(())
    }

    fn get_status_once(&self) -> Result<BootStatus> {
        self.can.clear()?;
        self.can
            .send(self.ecu.request_can_id()?, &[protocol::GET_STATUS])?;
        self.wait_ack(protocol::GET_STATUS, COMMAND_TIMEOUT)?;
        let response = self.wait_response(protocol::GET_STATUS, 3, COMMAND_TIMEOUT)?;
        Ok(BootStatus {
            version: response.data[1],
        })
    }

    /// Sends the image size and CRC before writing.
    fn start_update(&self, image: &Firmware) -> Result<()> {
        anyhow::ensure!(
            image.data.len() <= 0xFF_FFFF,
            "image size exceeds bootloader protocol limit"
        );
        let len = image.data.len() as u32;
        let request = [
            protocol::START_UPDATE,
            (len >> 16) as u8,
            (len >> 8) as u8,
            len as u8,
            (image.crc32 >> 24) as u8,
            (image.crc32 >> 16) as u8,
            (image.crc32 >> 8) as u8,
            image.crc32 as u8,
        ];
        self.send_command_wait_ack(&request, protocol::START_UPDATE, COMMAND_TIMEOUT)
    }

    fn retry_write_block(&self, offset: u32, data: &[u8]) -> Result<()> {
        for attempt in 1..=MAX_ATTEMPTS {
            match self.write_block(offset, data)? {
                AckStatus::Ack => return Ok(()),
                AckStatus::Nack => {
                    if attempt < MAX_ATTEMPTS {
                        self.wait(RETRY_DELAY)?;
                    }
                }
                AckStatus::Timeout => {
                    anyhow::bail!("write block timed out");
                }
            }
        }

        anyhow::bail!("write block rejected after {MAX_ATTEMPTS} attempts")
    }

    /// Writes one block: a WRITE_MEMORY request, then the data as sequenced packets.
    fn write_block(&self, offset: u32, data: &[u8]) -> Result<AckStatus> {
        anyhow::ensure!(
            data.len() <= protocol::MAXIMUM_WRITE_SIZE,
            "write block too large"
        );

        let length = u16::try_from(data.len())?;
        let mut request = [0u8; 7];
        request[0] = protocol::WRITE_MEMORY;
        request[1..5].copy_from_slice(&offset.to_be_bytes());
        request[5..7].copy_from_slice(&length.to_be_bytes());

        self.can.clear()?;

        match self.retry_write_request(&request)? {
            AckStatus::Ack => {}
            AckStatus::Nack => return Ok(AckStatus::Nack),
            AckStatus::Timeout => {
                anyhow::bail!("timed out waiting for initial WRITE_MEMORY ACK after retries")
            }
        }

        let mut offset = 0usize;
        let mut sequence = 0u8;

        while offset < data.len() {
            let payload_length = protocol::WRITE_FRAME_PAYLOAD_SIZE.min(data.len() - offset);

            let mut frame = Vec::with_capacity(payload_length + 1);
            frame.push(sequence);
            frame.extend_from_slice(&data[offset..offset + payload_length]);

            match self.retry_write_packet(sequence, &frame)? {
                AckStatus::Ack => {}
                AckStatus::Nack => return Ok(AckStatus::Nack),
                AckStatus::Timeout => {
                    anyhow::bail!(
                        "write packet sequence {sequence} timed out after {MAX_WRITE_ATTEMPTS} attempts"
                    )
                }
            }

            offset += payload_length;
            sequence = sequence.wrapping_add(1);
        }

        match self.retry_final_write_ack(&request)? {
            AckStatus::Ack => Ok(AckStatus::Ack),
            AckStatus::Nack => Ok(AckStatus::Nack),
            AckStatus::Timeout => {
                anyhow::bail!(
                    "timed out waiting for final WRITE_MEMORY ACK after {MAX_WRITE_ATTEMPTS} attempts"
                )
            }
        }
    }

    fn retry_write_request(&self, request: &[u8]) -> Result<AckStatus> {
        for attempt in 1..=MAX_WRITE_ATTEMPTS {
            self.can.send(self.ecu.request_can_id()?, request)?;

            match self.wait_ack_status(protocol::WRITE_MEMORY, COMMAND_TIMEOUT)? {
                AckStatus::Ack => return Ok(AckStatus::Ack),
                AckStatus::Nack => return Ok(AckStatus::Nack),
                AckStatus::Timeout => {
                    if attempt < MAX_WRITE_ATTEMPTS {
                        self.wait(RETRY_DELAY)?;
                    }
                }
            }
        }

        Ok(AckStatus::Timeout)
    }

    fn retry_write_packet(&self, sequence: u8, frame: &[u8]) -> Result<AckStatus> {
        for attempt in 1..=MAX_WRITE_ATTEMPTS {
            self.can.send(self.ecu.write_data_can_id()?, frame)?;

            match self.wait_write_packet_ack(sequence, PACKET_TIMEOUT)? {
                AckStatus::Ack => return Ok(AckStatus::Ack),
                AckStatus::Nack => return Ok(AckStatus::Nack),
                AckStatus::Timeout => {
                    if attempt < MAX_WRITE_ATTEMPTS {
                        self.wait(RETRY_DELAY)?;
                    }
                }
            }
        }

        Ok(AckStatus::Timeout)
    }

    fn retry_final_write_ack(&self, request: &[u8]) -> Result<AckStatus> {
        for attempt in 1..=MAX_WRITE_ATTEMPTS {
            match self.wait_ack_status(protocol::WRITE_MEMORY, COMMAND_TIMEOUT)? {
                AckStatus::Ack => return Ok(AckStatus::Ack),
                AckStatus::Nack => return Ok(AckStatus::Nack),
                AckStatus::Timeout => {
                    if attempt < MAX_WRITE_ATTEMPTS {
                        self.wait(RETRY_DELAY)?;
                        // Resending the request makes the bootloader re-ACK a block it already wrote.
                        self.can.send(self.ecu.request_can_id()?, request)?;
                    }
                }
            }
        }

        Ok(AckStatus::Timeout)
    }

    /// Asks the bootloader for the CRC of the written image.
    fn verify(&self) -> Result<u32> {
        self.can.clear()?;
        self.can
            .send(self.ecu.request_can_id()?, &[protocol::COMPUTE_CRC])?;
        self.wait_ack(protocol::COMPUTE_CRC, COMMAND_TIMEOUT)?;
        let response = self.wait_response(protocol::COMPUTE_CRC, 5, COMMAND_TIMEOUT)?;
        Ok(u32::from_be_bytes(response.data[1..5].try_into().unwrap()))
    }

    fn activate(&self) -> Result<()> {
        self.send_command_wait_ack(&[protocol::ACTIVATE], protocol::ACTIVATE, COMMAND_TIMEOUT)
    }

    fn send_command_wait_ack(&self, request: &[u8], command: u8, timeout: Duration) -> Result<()> {
        self.can.clear()?;
        self.can.send(self.ecu.request_can_id()?, request)?;
        self.wait_ack(command, timeout)
    }

    /// Waits for the ACK of one data packet, matched by its sequence number.
    fn wait_write_packet_ack(&self, sequence: u8, timeout: Duration) -> Result<AckStatus> {
        let response_id = self.ecu.response_can_id()?;
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());

            let Some(frame) = self.can.receive(remaining)? else {
                break;
            };

            if frame.id != response_id
                || frame.data.len() < 2
                || frame.data[1] != protocol::WRITE_MEMORY
            {
                continue;
            }

            if frame.data[0] == protocol::NACK {
                return Ok(AckStatus::Nack);
            }

            if frame.data.len() == 3 && frame.data[0] == protocol::ACK && frame.data[2] == sequence
            {
                return Ok(AckStatus::Ack);
            }
        }

        Ok(AckStatus::Timeout)
    }

    fn wait_ack(&self, command: u8, timeout: Duration) -> Result<()> {
        match self.wait_ack_status(command, timeout)? {
            AckStatus::Ack => Ok(()),
            AckStatus::Nack => {
                anyhow::bail!("bootloader rejected command 0x{command:02X}")
            }
            AckStatus::Timeout => {
                anyhow::bail!("timed out waiting for ACK to command 0x{command:02X}")
            }
        }
    }

    /// Waits for an ACK or NACK to `command`.
    fn wait_ack_status(&self, command: u8, timeout: Duration) -> Result<AckStatus> {
        let response_id = self.ecu.response_can_id()?;
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());

            let Some(frame) = self.can.receive(remaining)? else {
                break;
            };

            if frame.id != response_id || frame.data.len() != 2 || frame.data[1] != command {
                continue;
            }

            match frame.data[0] {
                protocol::ACK => return Ok(AckStatus::Ack),
                protocol::NACK => return Ok(AckStatus::Nack),
                _ => {}
            }
        }

        Ok(AckStatus::Timeout)
    }

    /// Waits for the reply to `command` with at least `minimum_length` bytes.
    fn wait_response(
        &self,
        command: u8,
        minimum_length: usize,
        timeout: Duration,
    ) -> Result<CanFrame> {
        let response_id = self.ecu.response_can_id()?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Some(frame) = self.can.receive(remaining)? else {
                break;
            };
            if frame.id == response_id
                && frame.data.len() >= minimum_length
                && frame.data[0] == command
            {
                return Ok(frame);
            }
        }
        anyhow::bail!("timed out waiting for response to command 0x{command:02X}")
    }

    /// Runs `operation` up to `MAX_ATTEMPTS` times, returning the last error.
    fn retry<T, F>(&self, name: &str, mut operation: F) -> Result<T>
    where
        F: FnMut() -> Result<T>,
    {
        let mut last = None;
        for attempt in 1..=MAX_ATTEMPTS {
            self.can.check_cancelled()?;
            match operation() {
                Ok(value) => return Ok(value),
                Err(error) => {
                    last = Some(error);
                    if attempt < MAX_ATTEMPTS {
                        self.wait(RETRY_DELAY)?;
                    }
                }
            }
        }
        Err(last.unwrap()).with_context(|| format!("{name} failed after {MAX_ATTEMPTS} attempts"))
    }
}

/// Draws a progress bar.
fn print_progress(percent: f64, stage: &str, detail: Option<&str>) -> Result<()> {
    const BAR_WIDTH: usize = 24;

    let percent = percent.clamp(0.0, 100.0);
    let filled = ((percent / 100.0) * BAR_WIDTH as f64).round() as usize;
    let empty = BAR_WIDTH.saturating_sub(filled);
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(empty));

    match detail {
        Some(detail) => print!("\r\x1b[2K[{bar}] {percent:5.1}%  {stage:<20} {detail}"),
        None => print!("\r\x1b[2K[{bar}] {percent:5.1}%  {stage}"),
    }
    io::stdout()
        .flush()
        .context("failed to update progress display")?;
    Ok(())
}
