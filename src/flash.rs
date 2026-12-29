//! Flashes an ECU over CAN: enter the bootloader, write the image, check its CRC, and activate it.

use crate::{
    can::{CANCEL_POLL_INTERVAL, SocketCan},
    protocol::{self, CommandName, NackReason, WriteReply},
    types::Firmware,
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
/// Time for the ECU to reset into the bootloader before checking that it responds.
const BOOT_DELAY: Duration = Duration::from_millis(750);
const MAX_ATTEMPTS: usize = 3;
const MAX_WRITE_ATTEMPTS: usize = 3;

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
            thread::sleep(remaining.min(CANCEL_POLL_INTERVAL));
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

    /// Reads the bootloader version: major in the high nibble, minor in the low.
    pub fn get_status(&self) -> Result<u8> {
        self.retry("get-status", || self.get_status_once())
    }

    /// Asks the bootloader to start the application.
    pub fn start_application(&self) -> Result<()> {
        self.send_command_wait_ack(&[protocol::START_APP], protocol::START_APP, COMMAND_TIMEOUT)
    }

    /// Flashes the image, drawing progress on the terminal.
    pub fn flash(&self, image: &Firmware, already_in_bootloader: bool) -> Result<()> {
        // Time and bytes written at the first programming update, for the flash rate.
        let mut programming = None;
        self.flash_with_progress(image, already_in_bootloader, |percent, stage, written| {
            let detail = written.map(|written| {
                let (start, first) = *programming.get_or_insert((Instant::now(), written));
                describe_programming(start, first, written, image.data.len())
            });
            print_progress(percent, stage, &detail.unwrap_or_default())
        })?;
        println!();
        Ok(())
    }

    /// Flashes the image, reporting each step's percent, stage, and bytes written to `progress`.
    ///
    /// The image is only activated once the bootloader's CRC matches. If the flash fails in the
    /// bootloader before then, the ECU's old application is started again.
    pub fn flash_with_progress(
        &self,
        image: &Firmware,
        already_in_bootloader: bool,
        mut progress: impl FnMut(f64, &str, Option<usize>) -> Result<()>,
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

        self.wait_for_ack(protocol::ACTIVATE, COMMAND_TIMEOUT)
            .context("activation not confirmed; the new firmware may be active")?;
        progress(100.0, "Complete", None)
    }

    /// Runs every bootloader step up to and including sending ACTIVATE; an error means it was
    /// not sent.
    fn flash_until_activation(
        &self,
        image: &Firmware,
        progress: &mut impl FnMut(f64, &str, Option<usize>) -> Result<()>,
    ) -> Result<()> {
        progress(3.0, "Detecting bootloader", None)?;
        self.get_status()?;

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
            progress(percent, "Programming", Some(completed))?;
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

    fn get_status_once(&self) -> Result<u8> {
        self.can.clear()?;
        self.can
            .send(self.ecu.request_can_id()?, &[protocol::GET_STATUS])?;
        self.wait_for_ack(protocol::GET_STATUS, COMMAND_TIMEOUT)?;
        let response = self.wait_for_response(protocol::GET_STATUS, 3, COMMAND_TIMEOUT)?;
        Ok(response[1])
    }

    /// Sends the image size and CRC before writing.
    fn start_update(&self, image: &Firmware) -> Result<()> {
        anyhow::ensure!(
            image.data.len() <= protocol::MAXIMUM_IMAGE_SIZE,
            "image size exceeds bootloader protocol limit"
        );
        let len = image.data.len() as u32;
        let mut request = [0u8; 8];
        request[0] = protocol::START_UPDATE;
        // The size is sent in 3 bytes.
        request[1..4].copy_from_slice(&len.to_be_bytes()[1..]);
        request[4..].copy_from_slice(&image.crc32.to_be_bytes());
        self.send_command_wait_ack(&request, protocol::START_UPDATE, ERASE_TIMEOUT)
    }

    /// Writes one block, resending the request after a timeout to resume where the bootloader left off.
    fn write_block(&self, offset: u32, data: &[u8]) -> Result<()> {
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

        let reply = self.wait_for_write_reply()?;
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
            let reply = self.wait_for_write_reply()?;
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
        self.wait_for_ack(protocol::COMPUTE_CRC, COMMAND_TIMEOUT)?;
        let response = self.wait_for_response(protocol::COMPUTE_CRC, 5, COMMAND_TIMEOUT)?;
        Ok(u32::from_be_bytes(response[1..5].try_into().unwrap()))
    }

    fn send_command_wait_ack(&self, request: &[u8], command: u8, timeout: Duration) -> Result<()> {
        self.can.clear()?;
        self.can.send(self.ecu.request_can_id()?, request)?;
        self.wait_for_ack(command, timeout)
    }

    /// Waits for a WRITE_MEMORY reply; a NACK aborts the flash.
    fn wait_for_write_reply(&self) -> Result<Option<WriteReply>> {
        match self.wait_for_reply(WRITE_REPLY_TIMEOUT, protocol::parse_write_reply)? {
            Some(WriteReply::Nacked(reason)) => Err(Nacked {
                command: protocol::WRITE_MEMORY,
                reason,
            }
            .into()),
            reply => Ok(reply),
        }
    }

    /// Waits for an ACK to `command`; a NACK is an error.
    fn wait_for_ack(&self, command: u8, timeout: Duration) -> Result<()> {
        match self.wait_for_reply(timeout, |data| protocol::parse_ack(data, command))? {
            Some(Ok(())) => Ok(()),
            Some(Err(reason)) => Err(Nacked { command, reason }.into()),
            None => anyhow::bail!("timed out waiting for ACK to {}", CommandName(command)),
        }
    }

    /// Waits for the reply to `command` with at least `minimum_length` bytes.
    fn wait_for_response(
        &self,
        command: u8,
        minimum_length: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.wait_for_reply(timeout, |data| {
            (data.len() >= minimum_length && data[0] == command).then(|| data.to_vec())
        })?
        .with_context(|| format!("timed out waiting for response to {}", CommandName(command)))
    }

    /// Waits for a frame from the ECU that `parse` accepts; `None` if none arrives.
    fn wait_for_reply<T>(
        &self,
        timeout: Duration,
        parse: impl Fn(&[u8]) -> Option<T>,
    ) -> Result<Option<T>> {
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
            if let Some(reply) = parse(&frame.data) {
                return Ok(Some(reply));
            }
        }

        Ok(None)
    }

    /// Runs `operation` up to `MAX_ATTEMPTS` times, returning the last error; a NACK stops at once.
    fn retry<T, F>(&self, name: &str, mut operation: F) -> Result<T>
    where
        F: FnMut() -> Result<T>,
    {
        let mut last = None;
        for attempt in 1..=MAX_ATTEMPTS {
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

/// Describes the bytes written, with the flash rate and time left once known.
fn describe_programming(start: Instant, first: usize, written: usize, total: usize) -> String {
    let detail = format!(
        "{:.1}/{:.1} KiB",
        written as f64 / 1024.0,
        total as f64 / 1024.0
    );
    if written == first {
        return detail;
    }
    let rate = (written - first) as f64 / start.elapsed().as_secs_f64();
    let eta = (total - written) as f64 / rate;
    format!("{detail}  {:.1} KiB/s  ETA {eta:.0} s", rate / 1024.0)
}

/// Draws a progress bar.
fn print_progress(percent: f64, stage: &str, detail: &str) -> Result<()> {
    const BAR_WIDTH: usize = 24;

    let filled = ((percent / 100.0) * BAR_WIDTH as f64).round() as usize;
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(BAR_WIDTH - filled));

    print!("\r\x1b[2K[{bar}] {percent:5.1}%  {stage}  {detail}");
    io::stdout()
        .flush()
        .context("failed to update progress display")?;
    Ok(())
}
