//! HTTP server for firmware uploads, using the same validation and flashing as the CLI.

use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Multipart, State, multipart::MultipartError},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    serve::ListenerExt,
};
use socket2::SockRef;
use tokio::sync::{Semaphore, mpsc};

use crate::{can::SocketCan, config, firmware, flash::FirmwareFlashManager};
use ajax_config::types::ConfigFile;

/// Maximum BIN file size the server accepts.
const MAX_UPLOAD: usize = 2 * 1024 * 1024;
/// Longest gap in an upload. The total time is not limited, since the link speed varies.
const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long sent progress may go unacknowledged before the client counts as disconnected.
const CLIENT_ACK_TIMEOUT: Duration = Duration::from_secs(5);
type ApiError = (StatusCode, String);

struct Server {
    config: ConfigFile,
    interface: String,
    operation: Arc<Semaphore>,
}

/// Serves `/flash` and `/status` on `port` until stopped.
pub fn run(config: ConfigFile, interface: String, port: u16) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let state = Arc::new(Server {
            config,
            interface,
            operation: Arc::new(Semaphore::new(1)),
        });
        let app = Router::new()
            .route("/flash", post(flash))
            .route("/status", get(status))
            .layer(DefaultBodyLimit::max(MAX_UPLOAD))
            .with_state(state);
        let listener =
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await?;
        println!("Ajax listening on http://{}", listener.local_addr()?);
        // Close connections that drop silently, which cancels their flash.
        let listener = listener.tap_io(|stream| {
            if let Err(error) =
                SockRef::from(&*stream).set_tcp_user_timeout(Some(CLIENT_ACK_TIMEOUT))
            {
                eprintln!("cannot detect silent disconnects: {error}");
            }
        });
        axum::serve(listener, app)
            .await
            .context("HTTP server failed")
    })
}

/// Returns `busy` while a flash is running, otherwise `idle`.
async fn status(State(server): State<Arc<Server>>) -> &'static str {
    if server.operation.available_permits() == 0 {
        "busy"
    } else {
        "idle"
    }
}

struct Upload {
    ecu: String,
    address: u32,
    crc32: u32,
    file: Vec<u8>,
    filename: String,
    already_in_bootloader: bool,
}

fn bad_request(error: impl std::fmt::Display) -> ApiError {
    // Alternate format keeps the cause chain of anyhow errors.
    (StatusCode::BAD_REQUEST, format!("{error:#}"))
}

fn multipart_error(error: MultipartError) -> ApiError {
    let status = error.status();
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        let limit = MAX_UPLOAD / (1024 * 1024);
        return (
            status,
            format!("firmware file exceeds the {limit} MB upload limit"),
        );
    }
    (status, error.body_text())
}

/// Reads the next data from an upload, failing if it takes longer than `UPLOAD_IDLE_TIMEOUT`.
async fn read_upload_data<T>(
    part: impl Future<Output = Result<T, MultipartError>>,
) -> Result<T, ApiError> {
    tokio::time::timeout(UPLOAD_IDLE_TIMEOUT, part)
        .await
        .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "upload timed out".to_owned()))?
        .map_err(multipart_error)
}

/// Parses an upload field written like `0x08010000`.
fn parse_u32(name: &str, value: &str) -> Result<u32, ApiError> {
    value
        .strip_prefix("0x")
        .and_then(|digits| u32::from_str_radix(digits, 16).ok())
        .ok_or_else(|| bad_request(format!("{name} must be written like 0x08010000")))
}

/// Reads the ECU name, BIN file with its address and CRC, and `already_in_bootloader` flag from
/// the upload.
async fn read_upload(mut multipart: Multipart) -> Result<Upload, ApiError> {
    let mut ecu = None;
    let mut address = None;
    let mut crc32 = None;
    let mut file = None;
    let mut already_in_bootloader = None;

    while let Some(mut field) = read_upload_data(multipart.next_field()).await? {
        match field.name() {
            Some("ecu") if ecu.is_none() => {
                let value = read_upload_data(field.text()).await?;
                if value.trim().is_empty() {
                    return Err(bad_request("ecu must not be empty"));
                }
                ecu = Some(value);
            }
            Some("address") if address.is_none() => {
                let value = read_upload_data(field.text()).await?;
                address = Some(parse_u32("address", &value)?);
            }
            Some("crc32") if crc32.is_none() => {
                let value = read_upload_data(field.text()).await?;
                crc32 = Some(parse_u32("crc32", &value)?);
            }
            Some("already_in_bootloader") if already_in_bootloader.is_none() => {
                already_in_bootloader =
                    Some(match read_upload_data(field.text()).await?.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => {
                            return Err(bad_request("already_in_bootloader must be true or false"));
                        }
                    });
            }
            Some("file") if file.is_none() => {
                let filename = field.file_name().unwrap_or("firmware.bin").to_owned();
                let mut bytes = Vec::new();
                while let Some(chunk) = read_upload_data(field.chunk()).await? {
                    bytes.extend_from_slice(&chunk);
                }
                file = Some((filename, bytes));
            }
            _ => return Err(bad_request("unknown or duplicate multipart field")),
        }
    }

    let (filename, file) = file.ok_or_else(|| bad_request("missing file field"))?;
    Ok(Upload {
        ecu: ecu.ok_or_else(|| bad_request("missing ecu field"))?,
        address: address
            .ok_or_else(|| bad_request("missing address field; update can-flash-cli"))?,
        crc32: crc32.ok_or_else(|| bad_request("missing crc32 field; update can-flash-cli"))?,
        file,
        filename,
        already_in_bootloader: already_in_bootloader.unwrap_or(false),
    })
}

/// Handles `POST /flash`: validates the upload, then streams flash progress as NDJSON.
async fn flash(
    State(server): State<Arc<Server>>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    let permit = server
        .operation
        .clone()
        .try_acquire_owned()
        .map_err(|_| (StatusCode::CONFLICT, "CAN interface is busy".to_owned()))?;
    let upload = read_upload(multipart).await?;
    let (ecu, mcu) = config::select_ecu(&server.config, &upload.ecu).map_err(bad_request)?;

    // Validate before starting the response so input/CAN setup failures keep HTTP error codes.
    let interface = server.interface.clone();
    let response_id = ecu.response_can_id().map_err(bad_request)?;
    let (image, can, permit) = tokio::task::spawn_blocking(move || {
        let image = firmware::load_bin(upload.file, upload.address);
        if image.crc32 != upload.crc32 {
            return Err(bad_request(format!(
                "uploaded firmware has CRC 0x{:08X}; expected 0x{:08X}",
                image.crc32, upload.crc32
            )));
        }
        firmware::validate(&image, &mcu).map_err(bad_request)?;

        let can = SocketCan::open(&interface).map_err(|e| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Cannot open {interface}: {e:#}"),
            )
        })?;
        can.filter(response_id).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Cannot configure {interface}: {e:#}"),
            )
        })?;
        Ok::<_, ApiError>((image, can, permit))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;

    let (sender, receiver) = mpsc::unbounded_channel();
    let progress_sender = sender.clone();
    let name = upload.ecu.to_ascii_uppercase();
    println!(
        "{name} firmware update request received: file={:?}, format={}, address=0x{:08X}, size={} bytes, CRC32=0x{:08X}",
        upload.filename,
        image.format,
        image.address,
        image.data.len(),
        image.crc32
    );
    send_event(
        &sender,
        serde_json::json!({
            "type": "firmware", "file": upload.filename, "format": image.format,
            "address": image.address, "size": image.data.len(), "crc32": image.crc32
        }),
    );
    // Keep CAN ownership until the worker stops, including on client disconnect.
    let boot_request_data = server.config.application_boot_request_data.clone();
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let cancellation_sender = progress_sender.clone();
        let can = can.with_cancellation(move || cancellation_sender.is_closed())?;
        FirmwareFlashManager::new(can, ecu, boot_request_data).flash_with_progress(
            &image,
            upload.already_in_bootloader,
            |percent, stage, detail| {
                send_event(
                    &progress_sender,
                    serde_json::json!({
                        "type": "progress", "percent": percent, "stage": stage, "detail": detail
                    }),
                );
                Ok(())
            },
        )
    });
    tokio::spawn(async move {
        let result = match worker.await {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!("Flash worker failed: {error}")),
        };
        match result {
            Ok(()) => {
                let message = format!("{name} firmware verified and activation acknowledged");
                send_event(
                    &sender,
                    serde_json::json!({"type": "complete", "message": message}),
                );
            }
            Err(error) => {
                let message = format!("Flash failed: {error:#}");
                eprintln!("{name}: {message}");
                send_event(
                    &sender,
                    serde_json::json!({"type": "error", "message": message}),
                );
            }
        }
    });
    Ok((
        [
            ("content-type", "application/x-ndjson"),
            ("cache-control", "no-cache"),
            ("x-accel-buffering", "no"),
        ],
        Body::from_stream(ProgressStream(receiver)),
    )
        .into_response())
}

fn send_event(sender: &mpsc::UnboundedSender<Bytes>, event: serde_json::Value) {
    // The worker checks whether the receiver closed before further CAN operations.
    let _ = sender.send(Bytes::from(format!("{event}\n")));
}

/// Streams progress events into the HTTP response body.
struct ProgressStream(mpsc::UnboundedReceiver<Bytes>);

impl futures_core::Stream for ProgressStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(context).map(|item| item.map(Ok))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[test]
    fn rejects_invalid_uploads() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let server = Arc::new(Server {
                config: ConfigFile {
                    application_boot_request_data: vec![0xB0, 0x07, 0x10, 0xAD],
                    mcus: Default::default(),
                    ecus: Default::default(),
                },
                interface: "nonexistent-test-interface".into(),
                operation: Arc::new(Semaphore::new(1)),
            });
            let app = Router::new()
                .route("/flash", post(flash))
                .route("/status", get(status))
                .layer(DefaultBodyLimit::max(MAX_UPLOAD))
                .with_state(server.clone());
            let request = |body: &str| {
                Request::post("/flash")
                    .header("content-type", "multipart/form-data; boundary=test")
                    .body(Body::from(body.to_owned()))
                    .unwrap()
            };
            let permit = server.operation.clone().acquire_owned().await.unwrap();
            assert_eq!(status(State(server.clone())).await, "busy");
            let response = app.clone().oneshot(request("--test--\r\n")).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            drop(permit);
            let response = app.clone().oneshot(request("--test--\r\n")).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let response = app.oneshot(upload("0x08010000", "test")).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(status(State(server)).await, "idle");
        });
    }

    fn upload(address: &str, contents: &str) -> Request<Body> {
        let crc32 = firmware::load_bin(contents.into(), 0).crc32;
        let body = format!(
            "--test\r\nContent-Disposition: form-data; name=\"ecu\"\r\n\r\nmsb_front\r\n\
             --test\r\nContent-Disposition: form-data; name=\"address\"\r\n\r\n{address}\r\n\
             --test\r\nContent-Disposition: form-data; name=\"crc32\"\r\n\r\n0x{crc32:08X}\r\n\
             --test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"app.bin\"\r\n\r\n\
             {contents}\r\n--test--\r\n"
        );
        Request::post("/flash")
            .header("content-type", "multipart/form-data; boundary=test")
            .body(Body::from(body))
            .unwrap()
    }

    async fn send(app: Router, request: Request<Body>) -> (StatusCode, String) {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[test]
    fn reports_upload_errors() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let server = Arc::new(Server {
                config: config::built_in(),
                interface: "nonexistent-test-interface".into(),
                operation: Arc::new(Semaphore::new(1)),
            });
            let app = |limit| {
                Router::new()
                    .route("/flash", post(flash))
                    .layer(DefaultBodyLimit::max(limit))
                    .with_state(server.clone())
            };

            let (status, body) = send(app(MAX_UPLOAD), upload("0x08020000", "firmware")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body, "firmware starts at 0x08020000; expected 0x08010000");

            let (status, body) = send(app(MAX_UPLOAD), upload("0x08010000", "short")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body, "firmware does not contain a complete vector table");

            let (status, body) = send(app(256), upload("0x08010000", &"0".repeat(1000))).await;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(body, "firmware file exceeds the 2 MB upload limit");
        });
    }
}
