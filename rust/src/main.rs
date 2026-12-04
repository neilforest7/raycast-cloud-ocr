// Windows helper for the Cloud OCR extension. Mirrors the Swift helper's
// entry points and returns the same JSON envelope, so the TypeScript bridge
// stays platform-neutral. Keep these shapes in sync with
// swift/Sources/CloudOCR/CloudOCR.swift and src/ocr/swift-result.ts.

#![cfg(windows)]

mod capture;
mod clipboard;
mod overlay;

use raycast_rust_macros::raycast;
use serde::Serialize;
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

use capture::{CaptureOutcome, Image, capture_display, capture_region};
use clipboard::{ClipboardGuard, read_clipboard_image, restore, snapshot};

/// Every entry point returns this envelope so recognized content can never be
/// mistaken for a status.
#[derive(Serialize)]
struct BridgeResult {
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

impl BridgeResult {
    fn new(status: &str) -> Self {
        Self {
            status: status.to_string(),
            message: None,
            id: None,
            count: None,
            path: None,
        }
    }

    fn message(self, message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            ..self
        }
    }

    fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"message":"Failed to encode the Rust result","status":"error"}"#.to_string()
        })
    }
}

pub(crate) fn ok(status: &str) -> String {
    BridgeResult::new(status).to_json()
}

pub(crate) fn error(message: impl Into<String>) -> String {
    BridgeResult::new("error").message(message).to_json()
}

const MAX_PNG_BYTES: usize = 7_000_000;

// PNG keeps text edges sharp; very large captures fall back to JPEG so the
// base64 upload stays under the API's request size limit.
fn write_image(image: &Image) -> Result<String, String> {
    let png = image.encode_png()?;
    let (data, ext) = if png.len() > MAX_PNG_BYTES {
        (image.encode_jpeg(90)?, "jpg")
    } else {
        (png, "png")
    };
    let path = capture::temp_path("cloudocr", ext);
    std::fs::write(&path, data).map_err(|e| e.to_string())?;
    Ok(BridgeResult {
        path: Some(path.to_string_lossy().into_owned()),
        ..BridgeResult::new("image")
    }
    .to_json())
}

// Enables per-monitor DPI awareness so window and bitmap sizes match the
// physical pixels Windows Graphics Capture delivers.
fn ensure_dpi_awareness() {
    unsafe {
        // Fails harmlessly when awareness was already set.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

// Captures a screen area or the current display and writes it to a temporary
// image file, so the extension can upload it to the OCR API.
// Windows has no camera shutter sound, so playSound is ignored.
#[raycast]
fn capture_image(fullscreen: bool, keep_image: bool, _play_sound: bool) -> String {
    ensure_dpi_awareness();
    let outcome = if fullscreen {
        capture_display(keep_image)
    } else {
        capture_region(keep_image)
    };
    match outcome {
        CaptureOutcome::Image(image) => match write_image(&image) {
            Ok(json) => json,
            Err(e) => error(format!("failed to write image: {e}")),
        },
        CaptureOutcome::Cancelled => ok("cancelled"),
        CaptureOutcome::Failed(message) => error(message),
    }
}

// Writes the clipboard image (bitmap data or a copied image file) to a
// temporary image file.
#[raycast]
fn clipboard_image() -> String {
    let image = match ClipboardGuard::open() {
        Ok(guard) => read_clipboard_image(&guard),
        Err(e) => Err(e),
    };
    match image {
        Ok(Some(image)) => match write_image(&image) {
            Ok(json) => json,
            Err(e) => error(format!("failed to write image: {e}")),
        },
        Ok(None) => error("The clipboard does not contain an image."),
        Err(e) => error(e),
    }
}

// Snapshots every format and byte of the clipboard to a temporary file so it
// can be restored after a temporary paste.
#[raycast]
fn snapshot_clipboard() -> String {
    let result = ClipboardGuard::open().and_then(|guard| snapshot(&guard));
    match result {
        Ok(id) => BridgeResult {
            id: Some(id),
            ..BridgeResult::new("snapshot")
        }
        .to_json(),
        Err(e) => error(e),
    }
}

// Restores a snapshot made by snapshotClipboard and always deletes its file.
// expectedChangeCount is the clipboard version the paste produced; pass a
// negative value to restore unconditionally.
#[raycast]
fn restore_clipboard(id: String, expected_change_count: i64) -> String {
    if !valid_snapshot_id(&id) {
        return error("invalid clipboard snapshot id");
    }
    restore(&id, expected_change_count)
}

// The clipboard sequence number lets a caller tell whether the clipboard
// still holds what its last write put there.
#[raycast]
fn clipboard_change_count() -> String {
    BridgeResult {
        count: Some(unsafe { GetClipboardSequenceNumber() }),
        ..BridgeResult::new("count")
    }
    .to_json()
}

fn valid_snapshot_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
