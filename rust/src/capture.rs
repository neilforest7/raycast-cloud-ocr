// Screen capture: Windows Graphics Capture for one display or a frozen
// snapshot of every display for the region selection overlay, with a GDI
// fallback for machines where the capture API is unavailable.

use std::io::Cursor;
use std::mem::size_of;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{SystemTime, UNIX_EPOCH};

use image::{ImageBuffer, ImageEncoder, Rgba, codecs::jpeg::JpegEncoder};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW, HGDIOBJ, HMONITOR,
    MONITORINFO, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromWindow, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

use crate::clipboard::write_bitmap;

/// Top-down BGRA pixels, 4 bytes per pixel, alpha forced opaque.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub enum CaptureOutcome {
    Image(Image),
    Cancelled,
    Failed(String),
}

#[derive(Clone, Copy)]
pub struct Display {
    pub monitor: HMONITOR,
    /// Bounds in virtual-screen physical pixels.
    pub rect: RECT,
}

impl Image {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            bgra: vec![0; width as usize * height as usize * 4],
        }
    }

    pub fn encode_png(&self) -> Result<Vec<u8>, String> {
        let rgba = self
            .bgra
            .chunks_exact(4)
            .flat_map(|px| [px[2], px[1], px[0], px[3]])
            .collect::<Vec<_>>();
        let buffer = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(self.width, self.height, rgba)
            .ok_or("failed to encode image")?;
        let mut out = Vec::new();
        buffer
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }

    pub fn encode_jpeg(&self, quality: u8) -> Result<Vec<u8>, String> {
        let rgb = self
            .bgra
            .chunks_exact(4)
            .flat_map(|px| [px[2], px[1], px[0]])
            .collect::<Vec<_>>();
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut Cursor::new(&mut out), quality)
            .write_image(&rgb, self.width, self.height, image::ExtendedColorType::Rgb8)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

pub fn temp_path(prefix: &str, ext: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let unique = nanos ^ ((COUNTER.fetch_add(1, Ordering::Relaxed) as u128) << 96);
    std::env::temp_dir().join(format!("{prefix}-{unique:x}.{ext}"))
}

fn rect_size(rect: RECT) -> (i32, i32) {
    (rect.right - rect.left, rect.bottom - rect.top)
}

// Every connected display with its bounds in virtual-screen pixels.
pub fn displays() -> Result<Vec<Display>, String> {
    let monitors = Monitor::enumerate().map_err(|e| e.to_string())?;
    let mut result = Vec::with_capacity(monitors.len());
    for monitor in monitors {
        let raw = monitor.as_raw_hmonitor();
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            GetMonitorInfoW(HMONITOR(raw), &mut info).ok().map_err(|_| "failed to read display information".to_string())?;
        }
        let (w, h) = rect_size(info.rcMonitor);
        if w > 0 && h > 0 {
            result.push(Display {
                monitor: HMONITOR(raw),
                rect: info.rcMonitor,
            });
        }
    }
    if result.is_empty() {
        return Err("no displays found".into());
    }
    Ok(result)
}

// The display showing the foreground window, or the primary display.
fn current_display(displays: &[Display]) -> Display {
    let monitor = unsafe {
        let foreground = GetForegroundWindow();
        if foreground.is_invalid() {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        } else {
            MonitorFromWindow(foreground, MONITOR_DEFAULTTOPRIMARY)
        }
    };
    displays
        .iter()
        .find(|d| d.monitor == monitor)
        .or_else(|| displays.first())
        .copied()
        .expect("displays is not empty")
}

// Windows Graphics Capture delivers the first frame to the handler, which
// then stops the session.
struct Snapshot {
    sender: mpsc::Sender<Result<Image, String>>,
}

impl GraphicsCaptureApiHandler for Snapshot {
    type Flags = mpsc::Sender<Result<Image, String>>;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { sender: ctx.flags })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let captured = frame.buffer().map(|buffer| {
            let mut scratch = Vec::new();
            let bytes = buffer.as_nopadding_buffer(&mut scratch);
            let mut bgra = bytes.to_vec();
            // The capture surface carries no meaningful alpha.
            for px in bgra.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Image {
                width: buffer.width(),
                height: buffer.height(),
                bgra,
            }
        });
        let _ = self.sender.send(captured.map_err(|e| e.to_string()));
        control.stop();
        Ok(())
    }
}

const CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn capture_with_graphics_capture(display: &Display) -> Result<Image, String> {
    if !GraphicsCaptureApi::is_supported().unwrap_or(false) {
        return Err("Windows Graphics Capture is not supported".into());
    }
    let cursor = if GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false) {
        CursorCaptureSettings::WithoutCursor
    } else {
        CursorCaptureSettings::Default
    };
    let (sender, receiver) = mpsc::channel();
    let settings = Settings::new(
        Monitor::from_raw_hmonitor(display.monitor.0),
        cursor,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        sender,
    );
    // The session owns its thread's message loop; the process exits after
    // reporting, so a stalled session is simply abandoned on timeout.
    std::thread::spawn(move || {
        let _ = Snapshot::start(settings);
    });
    match receiver.recv_timeout(CAPTURE_TIMEOUT) {
        Ok(result) => result,
        Err(_) => Err("failed to capture image".into()),
    }
}

// GDI fallback: copies a virtual-screen rectangle into a top-down 32-bit DIB.
fn capture_with_gdi(rect: RECT) -> Result<Image, String> {
    let (w, h) = rect_size(rect);
    if w <= 0 || h <= 0 {
        return Err("invalid capture area".into());
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: (w * h * 4) as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("failed to create bitmap: {e}"))?;
        let memory = CreateCompatibleDC(None);
        if memory.is_invalid() {
            let _ = DeleteObject(HGDIOBJ::from(bitmap));
            return Err("failed to create device context".into());
        }
        let previous = SelectObject(memory, HGDIOBJ::from(bitmap));
        let screen = GetDC(None);
        let copied = BitBlt(
            memory,
            0,
            0,
            w,
            h,
            Some(screen),
            rect.left,
            rect.top,
            SRCCOPY | CAPTUREBLT,
        );
        ReleaseDC(None, screen);
        let mut image = Image::new(w as u32, h as u32);
        if copied.is_ok() && !bits.is_null() {
            std::ptr::copy_nonoverlapping(bits.cast::<u8>(), image.bgra.as_mut_ptr(), image.bgra.len());
            for px in image.bgra.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        SelectObject(memory, previous);
        let _ = DeleteDC(memory);
        let _ = DeleteObject(HGDIOBJ::from(bitmap));
        copied.map_err(|e| format!("failed to copy screen: {e}"))?;
        Ok(image)
    }
}

fn capture_display_snapshot(display: &Display) -> Result<Image, String> {
    capture_with_graphics_capture(display).or_else(|_| capture_with_gdi(display.rect))
}

// Captures the current display.
pub fn capture_display(keep_image: bool) -> CaptureOutcome {
    let displays = match displays() {
        Ok(d) => d,
        Err(e) => return CaptureOutcome::Failed(e),
    };
    let display = current_display(&displays);
    let image = match capture_display_snapshot(&display) {
        Ok(image) => image,
        Err(e) => return CaptureOutcome::Failed(e),
    };
    if keep_image {
        if let Err(e) = write_bitmap(&image) {
            return CaptureOutcome::Failed(e);
        }
    }
    CaptureOutcome::Image(image)
}

// Freezes every display, lets the user drag a region and crops it from the
// frozen snapshots, so the selection overlay never appears in the result.
pub fn capture_region(keep_image: bool) -> CaptureOutcome {
    let displays = match displays() {
        Ok(d) => d,
        Err(e) => return CaptureOutcome::Failed(e),
    };
    let mut snapshots = Vec::with_capacity(displays.len());
    for display in &displays {
        match capture_display_snapshot(display) {
            Ok(image) => snapshots.push(image),
            Err(e) => return CaptureOutcome::Failed(e),
        }
    }
    let rect = match crate::overlay::select_region(&displays, &snapshots) {
        Ok(Some(rect)) => rect,
        Ok(None) => return CaptureOutcome::Cancelled,
        Err(e) => return CaptureOutcome::Failed(e),
    };
    let image = crop(&displays, &snapshots, rect);
    if keep_image {
        if let Err(e) = write_bitmap(&image) {
            return CaptureOutcome::Failed(e);
        }
    }
    CaptureOutcome::Image(image)
}

// Copies the part of the frozen virtual desktop inside rect; rows may span
// several displays.
fn crop(displays: &[Display], snapshots: &[Image], rect: RECT) -> Image {
    let (w, h) = rect_size(rect);
    let mut out = Image::new(w.max(0) as u32, h.max(0) as u32);
    for (display, snapshot) in displays.iter().zip(snapshots) {
        let x0 = rect.left.max(display.rect.left);
        let x1 = rect.right.min(display.rect.right);
        let y0 = rect.top.max(display.rect.top);
        let y1 = rect.bottom.min(display.rect.bottom);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let len = (x1 - x0) as usize * 4;
        let src_x = (x0 - display.rect.left) as usize * 4;
        let dst_x = (x0 - rect.left) as usize * 4;
        let row = snapshot.width as usize * 4;
        for y in y0..y1 {
            let src = (y - display.rect.top) as usize * row + src_x;
            let dst = (y - rect.top) as usize * out.width as usize * 4 + dst_x;
            out.bgra[dst..dst + len].copy_from_slice(&snapshot.bgra[src..src + len]);
        }
    }
    out
}
