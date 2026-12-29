//! Flashes an ECU over CAN: enter the bootloader, write the image, check its CRC, and activate it.

use crate::{
    can::{CanFrame, SocketCan},
    protocol::{self, CommandName, NackReason, WriteReply},
    types::{BootStatus, Firmware},
};
use ajax_config::types::EcuDefinition;
use anyhow::{Context, Result};
use std::{
    fmt,
    io::{self, Write},
    thread,
    time::{Duration, Instant},
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// Wait for Ready or Written.
const WRITE_REPLY_TIMEOUT: Duration = Duration::from_millis(100);
/// Wait for START_UPDATE, which erases the image's sectors.
const ERASE_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_millis(100);
const BOOT_DELAY: Duration = Duration::from_millis(750);
const MAX_ATTEMPTS: usize = 3;
const MAX_WRITE_ATTEMPTS: usize = 3;

enum AckStatus {
    Ack,
    Nack(NackReason),
    Timeout,
}

/// A NACKed command; retrying gets the same answer.
#[derive(Debug)]
struct Nacked {
    command: u8,
    reason: NackReason,
}

impl fmt::Display for Nacked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed: {}", CommandName(self.command), self.reason)
    }
}

impl std::error::Error for Nacked {}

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
            self.can
                .send(id, &self.boot_request_data)
                .context("failed to enter bootloader")?;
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
    /// The image is only activated once the bootloader's CRC matches. If the flash fails in the
    /// bootloader before then, the ECU's old application is started again.
    pub fn flash_with_progress(
        &self,
        image: &Firmware,
        already_in_bootloader: bool,
        mut progress: impl FnMut(f64, &str, Option<&str>) -> Result<()>,
    ) -> Result<()> {
        if !already_in_bootloader {
            progress(1.0, "Entering bootloader", None)?;
            // Finish entering even if cancelled, to know whether the ECU left its application.
            self.can.ignore_cancellation(true);
            self.request_bootloader()?;
            self.can.ignore_cancellation(false);
        }

        let result = self.flash_until_activation(image, &mut progress);
        // The ECU must not be left in the bootloader or mid-activation, even if cancelled.
        self.can.ignore_cancellation(true);

        if let Err(error) = result {
            return Err(match self.start_application() {
                Ok(()) => anyhow::anyhow!("{error:#}; old application started"),
                Err(start_error) => {
                    eprintln!("could not start old application: {start_error:#}");
                    anyhow::anyhow!("{error:#}; old application could not be started")
                }
            });
        }

        self.wait_ack(protocol::ACTIVATE, COMMAND_TIMEOUT)
            .context("activation not confirmed; the new firmware may be active")?;
        progress(100.0, "Complete", None)
    }

    /// Runs every bootloader step up to and including sending ACTIVATE; an error means it was
    /// not sent.
    fn flash_until_activation(
        &self,
        image: &Firmware,
        progress: &mut impl FnMut(f64, &str, Option<&str>) -> Result<()>,
    ) -> Result<()> {
        progress(3.0, "Detecting bootloader", None)?;
        let _status = self.get_status()?;

        progress(5.0, "Starting update", None)?;
        self.retry("start-update", || self.start_update(image))?;

        let mut completed = 0usize;
        while completed < image.data.len() {
            let length = protocol::MAXIMUM_WRITE_SIZE.min(image.data.len() - completed);
            let block = &image.data[completed..completed + length];
            let offset = completed as u32;
            self.write_block(offset, block)?;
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
        self.can.clear()?;
        self.can
            .send(self.ecu.request_can_id()?, &[protocol::ACTIVATE])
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
        self.send_command_wait_ack(&request, protocol::START_UPDATE, ERASE_TIMEOUT)
    }

    /// Writes one block, resending the request after a timeout to resume where the bootloader left off.
    fn write_block(&self, offset: u32, data: &[u8]) -> Result<()> {
        anyhow::ensure!(
            !data.is_empty() && data.len() <= protocol::MAXIMUM_WRITE_SIZE,
            "write block must be 1 to {} bytes",
            protocol::MAXIMUM_WRITE_SIZE
        );

        let length = u16::try_from(data.len())?;
        let mut request = [0u8; 7];
        request[0] = protocol::WRITE_MEMORY;
        request[1..5].copy_from_slice(&offset.to_be_bytes());
        request[5..7].copy_from_slice(&length.to_be_bytes());

        let frames: Vec<&[u8]> = data.chunks(protocol::WRITE_FRAME_PAYLOAD_SIZE).collect();

        // Attempts in a row without progress.
        let mut stalled_attempts = 0;
        let mut furthest_frame = 0usize;

        loop {
            let written = self
                .write_block_attempt(
                    &request,
                    &frames,
                    &mut furthest_frame,
                    &mut stalled_attempts,
                )
                .with_context(|| format!("writing block at offset 0x{offset:08X}"))?;
            if written {
                return Ok(());
            }
            anyhow::ensure!(
                stalled_attempts < MAX_WRITE_ATTEMPTS,
                "block at offset 0x{offset:08X} made no progress after {MAX_WRITE_ATTEMPTS} attempts"
            );
            self.wait(RETRY_DELAY)?;
        }
    }

    /// Sends the request, then the remaining frames a window at a time; returns true once the block is written.
    fn write_block_attempt(
        &self,
        request: &[u8],
        frames: &[&[u8]],
        furthest_frame: &mut usize,
        stalled_attempts: &mut usize,
    ) -> Result<bool> {
        self.can.clear()?;
        self.can.send(self.ecu.request_can_id()?, request)?;
        *stalled_attempts += 1;

        let reply = self.wait_write_reply(WRITE_REPLY_TIMEOUT, |reply| {
            matches!(reply, WriteReply::Ready { .. } | WriteReply::Written)
        })?;
        let (first, window) = match reply {
            Some(WriteReply::Written) => return Ok(true),
            Some(WriteReply::Ready { next, window }) => (usize::from(next), window),
            _ => return Ok(false),
        };
        anyhow::ensure!(
            first < frames.len(),
            "bootloader asked to resume at frame {first}, but the block has {} frames",
            frames.len()
        );
        anyhow::ensure!(window > 0, "bootloader advertised a write window of 0");
        let window = usize::from(window);
        if first > *furthest_frame {
            *furthest_frame = first;
            *stalled_attempts = 1;
        }

        let data_id = self.ecu.write_data_can_id()?;
        let mut packet = Vec::with_capacity(protocol::WRITE_FRAME_PAYLOAD_SIZE + 1);
        let mut next = first;
        loop {
            // The bootloader replies at each window boundary, so stop there or at the block end.
            let window_end = ((next / window + 1) * window).min(frames.len());
            for (index, payload) in frames.iter().enumerate().take(window_end).skip(next) {
                let sequence = u8::try_from(index).context("block has more than 256 frames")?;
                packet.clear();
                packet.push(sequence);
                packet.extend_from_slice(payload);
                self.can.send(data_id, &packet)?;
            }

            // Ready names the next frame after a full window or a gap; Written ends the block.
            let reply = self.wait_write_reply(WRITE_REPLY_TIMEOUT, |reply| {
                matches!(reply, WriteReply::Ready { .. } | WriteReply::Written)
            })?;
            match reply {
                Some(WriteReply::Written) => return Ok(true),
                Some(WriteReply::Ready { next: resume, .. })
                    if usize::from(resume) >= next && usize::from(resume) < frames.len() =>
                {
                    let resume = usize::from(resume);
                    if resume > *furthest_frame {
                        *furthest_frame = resume;
                        *stalled_attempts = 1;
                    } else if resume == next {
                        // The first frame of this window was lost: resend from it, within the attempt limit.
                        if *stalled_attempts >= MAX_WRITE_ATTEMPTS {
                            return Ok(false);
                        }
                        *stalled_attempts += 1;
                    }
                    next = resume;
                }
                // A timeout or a reply behind this window: repeat the request to resynchronise.
                _ => return Ok(false),
            }
        }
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

    fn send_command_wait_ack(&self, request: &[u8], command: u8, timeout: Duration) -> Result<()> {
        self.can.clear()?;
        self.can.send(self.ecu.request_can_id()?, request)?;
        self.wait_ack(command, timeout)
    }

    /// Waits for a WRITE_MEMORY reply that `wanted` accepts; a NACK aborts the flash.
    fn wait_write_reply(
        &self,
        timeout: Duration,
        wanted: impl Fn(WriteReply) -> bool,
    ) -> Result<Option<WriteReply>> {
        let response_id = self.ecu.response_can_id()?;
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());

            let Some(frame) = self.can.receive(remaining)? else {
                break;
            };
            if frame.id != response_id {
                continue;
            }

            match protocol::parse_write_reply(&frame.data) {
                Some(WriteReply::Nacked(reason)) => {
                    return Err(Nacked {
                        command: protocol::WRITE_MEMORY,
                        reason,
                    }
                    .into());
                }
                Some(reply) if wanted(reply) => return Ok(Some(reply)),
                _ => {}
            }
        }

        Ok(None)
    }

    fn wait_ack(&self, command: u8, timeout: Duration) -> Result<()> {
        match self.wait_ack_status(command, timeout)? {
            AckStatus::Ack => Ok(()),
            AckStatus::Nack(reason) => Err(Nacked { command, reason }.into()),
            AckStatus::Timeout => {
                anyhow::bail!("timed out waiting for ACK to {}", CommandName(command))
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

            if frame.id != response_id {
                continue;
            }

            match protocol::parse_ack(&frame.data, command) {
                Some(Ok(())) => return Ok(AckStatus::Ack),
                Some(Err(reason)) => return Ok(AckStatus::Nack(reason)),
                None => {}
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
        anyhow::bail!("timed out waiting for response to {}", CommandName(command))
    }

    /// Runs `operation` up to `MAX_ATTEMPTS` times, returning the last error; a NACK stops at once.
    fn retry<T, F>(&self, name: &str, mut operation: F) -> Result<T>
    where
        F: FnMut() -> Result<T>,
    {
        let mut last = None;
        for attempt in 1..=MAX_ATTEMPTS {
            self.can.check_cancelled()?;
            match operation() {
                Ok(value) => return Ok(value),
                Err(error) if error.is::<Nacked>() => {
                    return Err(error.context(format!("{name} failed")));
                }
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
