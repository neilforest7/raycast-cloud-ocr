// Region selection overlay: a frozen, dimmed snapshot on every display; the
// user drags a rectangle, which is shown undimmed with a border and its size.
// Escape or right-click cancels.

use std::mem::size_of;
use std::ptr::null_mut;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DeleteDC, DeleteObject, DIB_RGB_COLORS, FF_DONTCARE, FW_NORMAL, FillRect,
    GetDC, GetStockObject, GetTextExtentPoint32W, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN,
    LineTo, MoveToEx, NULL_BRUSH, OUT_DEFAULT_PRECIS, PS_SOLID, Rectangle, ReleaseDC, SRCCOPY, SelectObject,
    SetBkMode, SetTextColor, TextOutW, TRANSPARENT, ValidateRect,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, CS_DBLCLKS, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HWND_TOPMOST,
    IDC_CROSS, LoadCursorW, MSG, RegisterClassExW, SW_SHOWNA, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos, ShowWindow,
    TranslateMessage, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE, WM_CAPTURECHANGED, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP,
};

use crate::capture::{Display, Image};

const CLASS_NAME: windows::core::PCWSTR = w!("CloudOCR.SelectionOverlay");
// Smaller drags are treated as a click and cancel, like screencapture.
const MIN_SELECTION: i32 = 4;

struct Surface {
    hwnd: HWND,
    rect: RECT,
    dim: HDC,
    bright: HDC,
    bitmap_dim: HBITMAP,
    bitmap_bright: HBITMAP,
    font: HFONT,
    brush: HBRUSH,
    pen_white: HPEN,
    pen_black: HPEN,
}

struct Overlay {
    surfaces: Vec<Surface>,
    start: Option<POINT>,
    cursor: POINT,
    dragging: bool,
    result: Option<RECT>,
    finished: bool,
}

impl Overlay {
    fn surface_at(&self, point: POINT) -> Option<HWND> {
        self.surfaces
            .iter()
            .find(|s| point.x >= s.rect.left && point.x < s.rect.right && point.y >= s.rect.top && point.y < s.rect.bottom)
            .map(|s| s.hwnd)
    }
}

static mut OVERLAY: *mut Overlay = null_mut();

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

fn width(rect: RECT) -> i32 {
    rect.right - rect.left
}

fn height(rect: RECT) -> i32 {
    rect.bottom - rect.top
}

fn normalize(a: POINT, b: POINT) -> RECT {
    RECT {
        left: a.x.min(b.x),
        top: a.y.min(b.y),
        right: a.x.max(b.x),
        bottom: a.y.max(b.y),
    }
}

fn intersect(a: RECT, b: RECT) -> Option<RECT> {
    let r = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (width(r) > 0 && height(r) > 0).then_some(r)
}

// A memory DC holding the image, darkened for the dim variant.
fn create_surface(image: &Image, rect: RECT, dim: bool) -> Option<(HDC, HBITMAP)> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width(rect),
            biHeight: -height(rect),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    if image.width as i32 != width(rect) || image.height as i32 != height(rect) {
        return None;
    }
    unsafe {
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            let _ = DeleteObject(HGDIOBJ::from(bitmap));
            return None;
        }
        SelectObject(dc, HGDIOBJ::from(bitmap));
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), image.bgra.len());
        pixels.copy_from_slice(&image.bgra);
        if dim {
            for px in pixels.chunks_exact_mut(4) {
                for channel in &mut px[..3] {
                    *channel = ((*channel as u16) * 55 / 100) as u8;
                }
            }
        }
        Some((dc, bitmap))
    }
}

fn create_font(hwnd: HWND) -> HFONT {
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    unsafe {
        CreateFontW(
            -(((14 * dpi) / 96) as i32),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
            w!("Segoe UI"),
        )
    }
}

fn cursor_position() -> POINT {
    let mut point = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    point
}

fn selection_rect(overlay: &Overlay) -> Option<RECT> {
    overlay.start.map(|start| normalize(start, overlay.cursor))
}

fn draw_selection(dc: HDC, surface: &Surface, overlay: &Overlay) {
    let Some(selection) = selection_rect(overlay) else {
        return;
    };
    let Some(local) = intersect(selection, surface.rect) else {
        return;
    };
    let x = local.left - surface.rect.left;
    let y = local.top - surface.rect.top;
    unsafe {
        let _ = BitBlt(dc, x, y, width(local), height(local), Some(surface.bright), x, y, SRCCOPY);
        let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
        let old_pen = SelectObject(dc, surface.pen_white.into());
        let _ = Rectangle(dc, x, y, x + width(local), y + height(local));
        SelectObject(dc, surface.pen_black.into());
        let _ = Rectangle(dc, x - 1, y - 1, x + width(local) + 1, y + height(local) + 1);
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        let text: Vec<u16> = format!("{} × {}", width(selection), height(selection)).encode_utf16().collect();
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &text, &mut size);
        let label_x = (x + 8).min(width(surface.rect) - size.cx - 8).max(0);
        let label_y = (y + 8).min(height(surface.rect) - size.cy - 8).max(0);
        let background = RECT {
            left: label_x - 4,
            top: label_y - 2,
            right: label_x + size.cx + 4,
            bottom: label_y + size.cy + 2,
        };
        FillRect(dc, &background, surface.brush);
        SetBkMode(dc, TRANSPARENT);
        let old_color = SetTextColor(dc, rgb(255, 255, 255));
        let _ = TextOutW(dc, label_x, label_y, &text);
        SetTextColor(dc, old_color);
    }
}

fn draw_crosshair(dc: HDC, surface: &Surface, overlay: &Overlay) {
    let x = overlay.cursor.x - surface.rect.left;
    let y = overlay.cursor.y - surface.rect.top;
    unsafe {
        let old_pen = SelectObject(dc, surface.pen_black.into());
        let _ = MoveToEx(dc, 0, y + 1, None);
        let _ = LineTo(dc, width(surface.rect), y + 1);
        let _ = MoveToEx(dc, x + 1, 0, None);
        let _ = LineTo(dc, x + 1, height(surface.rect));
        SelectObject(dc, surface.pen_white.into());
        let _ = MoveToEx(dc, 0, y, None);
        let _ = LineTo(dc, width(surface.rect), y);
        let _ = MoveToEx(dc, x, 0, None);
        let _ = LineTo(dc, x, height(surface.rect));
        SelectObject(dc, old_pen);
    }
}

fn debug_log(line: &str) {
    if std::env::var_os("CLOUDOCR_DEBUG").is_some() {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("cloudocr-overlay.log")) {
            let _ = writeln!(file, "{line}");
        }
    }
}

fn paint(surface: &Surface, overlay: &Overlay) {
    unsafe {
        let dc = GetDC(Some(surface.hwnd));
        if dc.is_invalid() {
            debug_log("paint: dc invalid");
            return;
        }
        let copied = BitBlt(dc, 0, 0, width(surface.rect), height(surface.rect), Some(surface.dim), 0, 0, SRCCOPY);
        debug_log(&format!("paint: hwnd={:?} blit={copied:?} dim_invalid={}", surface.hwnd.0, surface.dim.is_invalid()));
        let old_font = SelectObject(dc, surface.font.into());
        if overlay.dragging {
            draw_selection(dc, surface, overlay);
        } else {
            draw_crosshair(dc, surface, overlay);
        }
        SelectObject(dc, old_font);
        ReleaseDC(Some(surface.hwnd), dc);
    }
}

fn repaint(overlay: &Overlay) {
    for surface in &overlay.surfaces {
        paint(surface, overlay);
    }
}

fn finish(overlay: &mut Overlay, result: Option<RECT>) {
    overlay.result = result;
    overlay.dragging = false;
    overlay.finished = true;
    unsafe {
        let _ = ReleaseCapture();
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, _wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(overlay) = (unsafe { OVERLAY.as_mut() }) else {
        return unsafe { DefWindowProcW(hwnd, message, _wparam, lparam) };
    };
    match message {
        WM_MOUSEMOVE => {
            overlay.cursor = cursor_position();
            repaint(overlay);
        }
        WM_LBUTTONDOWN => {
            let _ = unsafe { SetCapture(hwnd) };
            overlay.dragging = true;
            overlay.cursor = cursor_position();
            overlay.start = Some(overlay.cursor);
            repaint(overlay);
        }
        WM_LBUTTONUP | WM_RBUTTONUP if overlay.dragging => {
            let selection = selection_rect(overlay);
            let valid = selection.is_some_and(|r| width(r) >= MIN_SELECTION && height(r) >= MIN_SELECTION);
            finish(overlay, if message == WM_LBUTTONUP && valid { selection } else { None });
        }
        WM_RBUTTONUP => finish(overlay, None),
        WM_KEYDOWN if _wparam.0 == VK_ESCAPE.0 as usize => finish(overlay, None),
        WM_CAPTURECHANGED if overlay.dragging => finish(overlay, None),
        WM_PAINT => {
            let overlay: &Overlay = overlay;
            if let Some(index) = overlay.surfaces.iter().position(|s| s.hwnd == hwnd) {
                paint(&overlay.surfaces[index], overlay);
            }
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
        }
        WM_DESTROY => {}
        _ => return unsafe { DefWindowProcW(hwnd, message, _wparam, lparam) },
    }
    LRESULT(0)
}

// Creates one overlay window per display, all showing the frozen snapshot.
fn create_surfaces(displays: &[Display], snapshots: &[Image]) -> Result<Vec<Surface>, String> {
    let module = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(window_proc),
        hInstance: module.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_CROSS) }.map_err(|e| e.to_string())?,
        lpszClassName: CLASS_NAME,
        ..Default::default()
    };
    let atom = unsafe { RegisterClassExW(&class) };
    if atom == 0 {
        return Err(format!("failed to register the overlay window: {}", windows::core::Error::from_thread()));
    }

    let mut surfaces = Vec::with_capacity(displays.len());
    for (display, snapshot) in displays.iter().zip(snapshots) {
        let rect = display.rect;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                CLASS_NAME,
                w!(""),
                WS_POPUP | WS_VISIBLE,
                rect.left,
                rect.top,
                width(rect),
                height(rect),
                None,
                None,
                Some(module.into()),
                None,
            )
        }
        .map_err(|e| format!("failed to create the overlay window: {e}"))?;
        let Some((dim, bitmap_dim)) = create_surface(snapshot, rect, true) else {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err("failed to prepare the overlay".into());
        };
        let Some((bright, bitmap_bright)) = create_surface(snapshot, rect, false) else {
            unsafe {
                let _ = DeleteDC(dim);
                let _ = DeleteObject(HGDIOBJ::from(bitmap_dim));
                let _ = DestroyWindow(hwnd);
            }
            return Err("failed to prepare the overlay".into());
        };
        let font = create_font(hwnd);
        unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOACTIVATE,
            )
            .map_err(|e| format!("failed to show the overlay: {e}"))?;
        }
        surfaces.push(Surface {
            hwnd,
            rect,
            dim,
            bright,
            bitmap_dim,
            bitmap_bright,
            font,
            brush: unsafe { CreateSolidBrush(rgb(20, 20, 20)) },
            pen_white: unsafe { CreatePen(PS_SOLID, 1, rgb(255, 255, 255)) },
            pen_black: unsafe { CreatePen(PS_SOLID, 1, rgb(0, 0, 0)) },
        });
    }
    Ok(surfaces)
}

// Keyboard focus is needed for Escape; Windows may refuse foreground
// activation to a background process, so attach to the foreground thread.
fn activate(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNA);
        let current = GetCurrentThreadId();
        let foreground = GetForegroundWindow();
        let foreground_thread = if foreground.is_invalid() { 0 } else { GetWindowThreadProcessId(foreground, None) };
        let attached = foreground_thread != 0 && foreground_thread != current && AttachThreadInput(current, foreground_thread, true).as_bool();
        let _ = SetForegroundWindow(hwnd);
        let _ = BringWindowToTop(hwnd);
        let _ = SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(current, foreground_thread, false);
        }
    }
}

fn destroy(surfaces: Vec<Surface>) {
    unsafe {
        for surface in surfaces {
            let _ = DestroyWindow(surface.hwnd);
            let _ = DeleteDC(surface.dim);
            let _ = DeleteDC(surface.bright);
            for object in [surface.bitmap_dim, surface.bitmap_bright] {
                let _ = DeleteObject(HGDIOBJ::from(object));
            }
            for object in [surface.font.into(), surface.brush.into(), surface.pen_white.into(), surface.pen_black.into()] {
                let _ = DeleteObject(object);
            }
        }
    }
}

// Runs the selection; returns the chosen rectangle in virtual-screen pixels.
pub fn select_region(displays: &[Display], snapshots: &[Image]) -> Result<Option<RECT>, String> {
    let mut surfaces = create_surfaces(displays, snapshots)?;
    let cursor = cursor_position();
    let mut overlay = Overlay {
        surfaces: Vec::new(),
        start: None,
        cursor,
        dragging: false,
        result: None,
        finished: false,
    };
    std::mem::swap(&mut overlay.surfaces, &mut surfaces);
    drop(surfaces);
    let active = overlay.surface_at(cursor).or_else(|| overlay.surfaces.first().map(|s| s.hwnd));
    unsafe {
        let pointer: *mut Overlay = &mut overlay;
        OVERLAY = pointer;
        for surface in &overlay.surfaces {
            paint(surface, &overlay);
        }
        if let Some(hwnd) = active {
            activate(hwnd);
        }
        let mut message = MSG::default();
        while !overlay.finished {
            if GetMessageW(&mut message, None, 0, 0).0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        let _ = ReleaseCapture();
        OVERLAY = null_mut();
    }
    let result = overlay.result;
    let surfaces = std::mem::take(&mut overlay.surfaces);
    drop(overlay);
    destroy(surfaces);
    unsafe {
        let module: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let _ = windows::Win32::UI::WindowsAndMessaging::UnregisterClassW(CLASS_NAME, Some(module));
    }
    Ok(result)
}
