// Clipboard access: reading bitmap or image-file content, writing a captured
// image, and snapshotting/restoring every clipboard format so a temporary
// paste can be undone.

use std::mem::size_of;
use std::path::PathBuf;
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_BITFIELDS, BI_RGB, BITMAPV5HEADER, CBM_INIT,
    CreateDIBitmap, DIB_RGB_COLORS, GetDC, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ, ReleaseDC,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardFormatNameW,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};

use crate::capture::Image;

// Win32 clipboard format IDs.
const CF_BITMAP: u32 = 2;
const CF_METAFILEPICT: u32 = 3;
const CF_DIB: u32 = 8;
const CF_DIBV5: u32 = 17;
const CF_PALETTE: u32 = 9;
const CF_HDROP: u32 = 15;
const CF_ENHMETAFILE: u32 = 14;
const CF_DSPTEXT: u32 = 0x81;
const CF_DSPENHMETAFILE: u32 = 0x8E;
const PNG_FORMAT: &str = "PNG";

/// Holds the clipboard open for the lifetime of a single operation.
pub struct ClipboardGuard(());

impl ClipboardGuard {
    // Other apps often hold the clipboard briefly, so retry before giving up.
    pub fn open() -> Result<Self, String> {
        for attempt in 0..30 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self(()));
            }
            std::thread::sleep(Duration::from_millis(10));
            let _ = attempt;
        }
        Err("The clipboard is in use by another application.".into())
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

// Copies the bytes of a global-memory clipboard object.
fn read_global(handle: HANDLE) -> Option<Vec<u8>> {
    unsafe {
        let size = GlobalSize(HGLOBAL(handle.0));
        if size == 0 {
            return None;
        }
        let ptr = GlobalLock(HGLOBAL(handle.0));
        if ptr.is_null() {
            return None;
        }
        let data = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(HGLOBAL(handle.0));
        Some(data)
    }
}

fn format_data(format: u32) -> Option<Vec<u8>> {
    unsafe {
        if IsClipboardFormatAvailable(format).is_err() {
            return None;
        }
        let handle = GetClipboardData(format).ok()?;
        read_global(handle)
    }
}

fn registered_format(name: &str) -> Option<u32> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let id = unsafe { RegisterClipboardFormatW(windows::core::PCWSTR(wide.as_ptr())) };
    (id != 0).then_some(id)
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes.get(offset..offset + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
}

fn read_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    read_u32(bytes, offset).map(|v| v as i32)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|b| u16::from_le_bytes(b.try_into().unwrap()))
}

fn mask_shift(mask: u32) -> (u32, u32) {
    if mask == 0 {
        return (0, 0);
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    (shift, max)
}

fn scale(value: u32, mask: u32) -> u8 {
    let (shift, max) = mask_shift(mask);
    if max == 0 {
        return 0;
    }
    ((((value & mask) >> shift) as u64 * 255) / max as u64).min(255) as u8
}

// Decodes a CF_DIB or CF_DIBV5 payload (header followed by uncompressed or
// bitfield-encoded pixels) into BGRA.
fn decode_dib(bytes: &[u8]) -> Option<Image> {
    let header_size = read_u32(bytes, 0)? as usize;
    if !matches!(header_size, 12 | 40 | 52 | 56 | 108 | 124) || bytes.len() < header_size {
        return None;
    }
    let width = read_i32(bytes, 4)?;
    let raw_height = read_i32(bytes, 8)?;
    let bpp = read_u16(bytes, 14)? as u32;
    let compression = read_u32(bytes, 16)?;
    let colors_used = read_u32(bytes, 32).filter(|c| *c != 0).unwrap_or(1 << bpp.min(24));
    if width <= 0 || raw_height == 0 {
        return None;
    }
    let top_down = raw_height < 0;
    let width = width as u32;
    let height = raw_height.unsigned_abs();
    let (red, green, blue, alpha) = if compression == BI_BITFIELDS.0 && header_size >= 52 {
        (read_u32(bytes, 40)?, read_u32(bytes, 44)?, read_u32(bytes, 48)?, read_u32(bytes, 52)?)
    } else if compression == BI_BITFIELDS.0 && header_size == 40 {
        (
            read_u32(bytes, 40).unwrap_or(0),
            read_u32(bytes, 44).unwrap_or(0),
            read_u32(bytes, 48).unwrap_or(0),
            0,
        )
    } else {
        (0, 0, 0, 0)
    };
    let palette_entry = if header_size == 12 { 3 } else { 4 };
    let mask_bytes = if compression == BI_BITFIELDS.0 && header_size == 40 { 12 } else { 0 };
    let pixel_offset = header_size + mask_bytes + colors_used as usize * palette_entry;
    let stride = ((width * bpp + 31) / 32) as usize * 4;
    let rows = bytes.get(pixel_offset..)?;
    if rows.len() < stride * height as usize {
        return None;
    }
    let palette = |index: usize| -> Option<[u8; 3]> {
        let at = header_size + mask_bytes + index * palette_entry;
        let b = bytes.get(at)?;
        let g = bytes.get(at + 1)?;
        let r = bytes.get(at + 2)?;
        Some([*r, *g, *b])
    };
    let mut image = Image::new(width, height);
    for y in 0..height as usize {
        let row = &rows[y * stride..];
        for x in 0..width as usize {
            let (r, g, b) = match bpp {
                24 => {
                    let i = x * 3;
                    (row[i + 2], row[i + 1], row[i])
                }
                32 if compression == BI_RGB.0 || red == 0 => {
                    let i = x * 4;
                    (row[i + 2], row[i + 1], row[i])
                }
                32 | 16 => {
                    let value = if bpp == 32 {
                        u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap())
                    } else {
                        u16::from_le_bytes(row[x * 2..x * 2 + 2].try_into().unwrap()) as u32
                    };
                    let (rm, gm, bm) = if red == 0 && green == 0 && blue == 0 {
                        (0x7C00, 0x03E0, 0x001F)
                    } else {
                        (red, green, blue)
                    };
                    (scale(value, rm), scale(value, gm), scale(value, bm))
                }
                8 => match palette(row[x] as usize) {
                    Some(rgb) => (rgb[0], rgb[1], rgb[2]),
                    None => (0, 0, 0),
                },
                4 => {
                    let nibble = if x % 2 == 0 { row[x / 2] >> 4 } else { row[x / 2] & 0xF };
                    match palette(nibble as usize) {
                        Some(rgb) => (rgb[0], rgb[1], rgb[2]),
                        None => (0, 0, 0),
                    }
                }
                1 => {
                    let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                    match palette(bit as usize) {
                        Some(rgb) => (rgb[0], rgb[1], rgb[2]),
                        None => (0, 0, 0),
                    }
                }
                _ => return None,
            };
            let target_y = if top_down { y } else { height as usize - 1 - y };
            let at = (target_y * width as usize + x) * 4;
            image.bgra[at..at + 4].copy_from_slice(&[b, g, r, 255]);
            let _ = alpha;
        }
    }
    Some(image)
}

// Reads a CF_BITMAP GDI handle as a top-down 32-bit DIB.
fn read_bitmap_handle(handle: HANDLE) -> Option<Image> {
    unsafe {
        let bitmap = HBITMAP(handle.0);
        let mut info = BITMAP::default();
        if GetObjectW(HGDIOBJ::from(bitmap), size_of::<BITMAP>() as i32, Some(&mut info as *mut _ as _)) == 0 {
            return None;
        }
        let (w, h) = (info.bmWidth, info.bmHeight);
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut image = Image::new(w as u32, h as u32);
        let dc = GetDC(None);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            h as u32,
            Some(image.bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        if lines != h {
            return None;
        }
        for px in image.bgra.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Some(image)
    }
}

fn image_from_encoded(bytes: &[u8]) -> Option<Image> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    let rgba = decoded.to_rgba8();
    let mut image = Image::new(w, h);
    for (px, src) in image.bgra.chunks_exact_mut(4).zip(rgba.pixels()) {
        px.copy_from_slice(&[src[2], src[1], src[0], 255]);
    }
    Some(image)
}

// Reads a CF_HDROP payload and loads the first image file it names.
fn image_from_file_drop(bytes: &[u8]) -> Option<Image> {
    // DROPFILES: pFiles (4), point (8), fNC (4), fWide (4), then paths.
    let offset = read_u32(bytes, 0)? as usize;
    let wide = read_u32(bytes, 16)? != 0;
    let rest = bytes.get(offset..)?;
    let path = if wide {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes(b.try_into().unwrap()))
            .take_while(|u| *u != 0)
            .collect();
        PathBuf::from(String::from_utf16(&units).ok()?)
    } else {
        let len = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        PathBuf::from(String::from_utf8_lossy(&rest[..len]).into_owned())
    };
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "tif" | "tiff") {
        return None;
    }
    image_from_encoded(&std::fs::read(path).ok()?)
}

// The clipboard image: a PNG, a DIB, a bitmap or a copied image file.
pub fn read_clipboard_image(_guard: &ClipboardGuard) -> Result<Option<Image>, String> {
    if let Some(id) = registered_format(PNG_FORMAT) {
        if let Some(image) = format_data(id).and_then(|bytes| image_from_encoded(&bytes)) {
            return Ok(Some(image));
        }
    }
    if let Some(image) = format_data(CF_DIBV5).and_then(|bytes| decode_dib(&bytes)) {
        return Ok(Some(image));
    }
    if let Some(image) = format_data(CF_DIB).and_then(|bytes| decode_dib(&bytes)) {
        return Ok(Some(image));
    }
    unsafe {
        if IsClipboardFormatAvailable(CF_BITMAP).is_ok() {
            if let Ok(handle) = GetClipboardData(CF_BITMAP) {
                if let Some(image) = read_bitmap_handle(handle) {
                    return Ok(Some(image));
                }
            }
        }
    }
    if let Some(image) = format_data(CF_HDROP).and_then(|bytes| image_from_file_drop(&bytes)) {
        return Ok(Some(image));
    }
    Ok(None)
}

// Builds a BITMAPINFOHEADER followed by bottom-up BGRA rows.
fn dib(image: &Image) -> (BITMAPINFOHEADER, Vec<u8>) {
    let stride = image.width as usize * 4;
    let header = image_header(image, size_of::<BITMAPINFOHEADER>() as u32);
    let mut bytes = Vec::with_capacity(size_of::<BITMAPINFOHEADER>() + stride * image.height as usize);
    bytes.extend_from_slice(unsafe {
        std::slice::from_raw_parts(&header as *const _ as *const u8, size_of::<BITMAPINFOHEADER>())
    });
    for y in (0..image.height as usize).rev() {
        for px in image.bgra[y * stride..y * stride + stride].chunks_exact(4) {
            bytes.extend_from_slice(&[px[0], px[1], px[2], 0]);
        }
    }
    (header, bytes)
}

fn image_header(image: &Image, size: u32) -> BITMAPINFOHEADER {
    BITMAPINFOHEADER {
        biSize: size,
        biWidth: image.width as i32,
        biHeight: image.height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: image.width * image.height * 4,
        ..Default::default()
    }
}

// Puts the image on the clipboard in the formats apps paste from: DIBV5,
// DIB, a GDI bitmap and PNG.
pub fn write_bitmap(image: &Image) -> Result<(), String> {
    let _guard = ClipboardGuard::open()?;
    let v5_header = BITMAPV5HEADER {
        bV5Size: size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: image.width as i32,
        bV5Height: image.height as i32,
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_RGB,
        bV5SizeImage: (image.width * image.height * 4),
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        bV5CSType: 0x5769_6E20, // 'Win '
        bV5Intent: 4, // LCS_GM_IMAGES
        ..Default::default()
    };
    let v5_bytes = {
        let mut bytes = Vec::with_capacity(size_of::<BITMAPV5HEADER>() + image.bgra.len());
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts(&v5_header as *const _ as *const u8, size_of::<BITMAPV5HEADER>())
        });
        let stride = image.width as usize * 4;
        for y in (0..image.height as usize).rev() {
            for px in image.bgra[y * stride..y * stride + stride].chunks_exact(4) {
                bytes.extend_from_slice(&[px[0], px[1], px[2], px[3]]);
            }
        }
        bytes
    };
    let (dib_header, dib) = dib(image);
    let png = image.encode_png()?;
    unsafe {
        EmptyClipboard().map_err(|e| format!("failed to clear the clipboard: {e}"))?;
        set_global(CF_DIBV5, &v5_bytes)?;
        set_global(CF_DIB, &dib)?;
        let dc = GetDC(None);
        let info = BITMAPINFO {
            bmiHeader: dib_header,
            ..Default::default()
        };
        let bitmap = CreateDIBitmap(
            dc,
            Some(&info.bmiHeader),
            CBM_INIT as u32,
            Some(dib[size_of::<BITMAPINFOHEADER>()..].as_ptr().cast()),
            Some(&info),
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        if bitmap.is_invalid() {
            return Err("failed to create clipboard bitmap".into());
        }
        SetClipboardData(CF_BITMAP, Some(HANDLE(bitmap.0)))
            .map_err(|e| format!("failed to copy image: {e}"))?;
        if let Some(id) = registered_format(PNG_FORMAT) {
            // Optional; apps fall back to the bitmap formats.
            let _ = set_global(id, &png);
        }
    }
    Ok(())
}

fn set_global(format: u32, bytes: &[u8]) -> Result<(), String> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))
            .map_err(|e| format!("failed to allocate clipboard memory: {e}"))?;
        let target = GlobalLock(memory);
        if target.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(memory));
            return Err("failed to lock clipboard memory".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(memory);
        if let Err(e) = SetClipboardData(format, Some(HANDLE(memory.0))) {
            let _ = windows::Win32::Foundation::GlobalFree(Some(memory));
            return Err(format!("failed to set clipboard data: {e}"));
        }
    }
    Ok(())
}

// A clipboard snapshot file holds every restorable format.
const SNAPSHOT_MAGIC: u32 = 0x514F_434C; // "LCOQ"
const SNAPSHOT_VERSION: u32 = 1;
const KIND_GLOBAL: u8 = 0;
const KIND_BITMAP: u8 = 1;

struct Writer(Vec<u8>);

impl Writer {
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.0.extend_from_slice(b);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let len = self.u32()? as usize;
        self.take(len).map(|b| b.to_vec())
    }
}

fn snapshot_path(id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("cloudocr-clipboard-{id}.bin"))
}

fn format_name(format: u32) -> String {
    let mut wide = [0u16; 256];
    let len = unsafe { GetClipboardFormatNameW(format, &mut wide) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&wide[..len as usize])
}

fn random_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mixed = nanos
        ^ (nanos << 21)
        ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ COUNTER.fetch_add(0x9E37_79B9, Ordering::Relaxed).rotate_left(32);
    let high = (mixed ^ (mixed >> 31)).to_be_bytes();
    let low = (mixed.wrapping_mul(0xBF58_476D_1CE4_E5B9)).to_be_bytes();
    let mut out = String::with_capacity(32);
    for b in high.iter().chain(low.iter()) {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

// Saves every format the clipboard holds. GDI bitmaps are converted to DIB
// bytes; handle-only formats such as metafiles are skipped.
pub fn snapshot(_guard: &ClipboardGuard) -> Result<String, String> {
    let mut writer = Writer(Vec::new());
    writer.u32(SNAPSHOT_MAGIC);
    writer.u32(SNAPSHOT_VERSION);
    let mut entries = Vec::new();
    unsafe {
        let mut format = 0;
        loop {
            format = EnumClipboardFormats(format);
            if format == 0 {
                break;
            }
            if format == CF_BITMAP {
                if let Ok(handle) = GetClipboardData(format) {
                    if let Some(image) = read_bitmap_handle(handle) {
                        let (_, dib) = dib(&image);
                        entries.push((KIND_BITMAP, format, String::new(), dib));
                    }
                }
                continue;
            }
            if matches!(format, CF_METAFILEPICT | CF_PALETTE | CF_ENHMETAFILE | CF_DSPTEXT | CF_DSPENHMETAFILE)
                || (0x80..0x8F).contains(&format)
            {
                continue;
            }
            if let Some(data) = format_data(format) {
                entries.push((KIND_GLOBAL, format, format_name(format), data));
            }
        }
    }
    writer.u32(entries.len() as u32);
    for (kind, format, name, data) in &entries {
        writer.u8(*kind);
        writer.u32(*format);
        writer.bytes(name.as_bytes());
        writer.bytes(data);
    }
    let id = random_id();
    std::fs::write(snapshot_path(&id), writer.0).map_err(|e| format!("failed to save the clipboard: {e}"))?;
    Ok(id)
}

// Restores a snapshot made by snapshot and always deletes its file.
pub fn restore(id: &str, expected_change_count: i64) -> String {
    let path = snapshot_path(id);
    let bytes = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    let bytes = match bytes {
        Ok(b) => b,
        Err(e) => return crate::error(format!("invalid clipboard snapshot: {e}")),
    };
    let mut reader = Reader(&bytes);
    if reader.u32() != Some(SNAPSHOT_MAGIC) || reader.u32() != Some(SNAPSHOT_VERSION) {
        return crate::error("invalid clipboard snapshot");
    }
    let mut entries = Vec::new();
    if let Some(count) = reader.u32() {
        for _ in 0..count {
            let (Some(kind), Some(format), Some(name), Some(data)) = (reader.u8(), reader.u32(), reader.bytes(), reader.bytes()) else {
                return crate::error("invalid clipboard snapshot");
            };
            entries.push((kind, format, String::from_utf8_lossy(&name).into_owned(), data));
        }
    }

    let guard = match ClipboardGuard::open() {
        Ok(g) => g,
        Err(e) => return crate::error(e),
    };
    // Another writer changed the clipboard after our paste: keep that copy.
    if expected_change_count >= 0 && unsafe { GetClipboardSequenceNumber() } as i64 != expected_change_count {
        return crate::ok("skipped");
    }
    unsafe {
        if let Err(e) = EmptyClipboard() {
            return crate::error(format!("failed to clear the clipboard: {e}"));
        }
    }
    let mut failed = false;
    for (kind, format, name, data) in entries {
        if kind == KIND_BITMAP {
            unsafe {
                let dc = GetDC(None);
                let mut info = BITMAPINFO::default();
                if data.len() >= size_of::<BITMAPINFOHEADER>() {
                    std::ptr::copy_nonoverlapping(data.as_ptr(), &mut info.bmiHeader as *mut _ as *mut u8, size_of::<BITMAPINFOHEADER>());
                }
                let bitmap = CreateDIBitmap(
                    dc,
                    Some(&info.bmiHeader),
                    CBM_INIT as u32,
                    data.get(size_of::<BITMAPINFOHEADER>()..).map(|b| b.as_ptr().cast()),
                    Some(&info),
                    DIB_RGB_COLORS,
                );
                ReleaseDC(None, dc);
                if bitmap.is_invalid() || SetClipboardData(CF_BITMAP, Some(HANDLE(bitmap.0))).is_err() {
                    failed = true;
                }
            }
            continue;
        }
        let format = if format >= 0xC000 {
            match registered_format(&name) {
                Some(id) => id,
                None => continue,
            }
        } else {
            format
        };
        if set_global(format, &data).is_err() {
            failed = true;
        }
    }
    drop(guard);
    if failed {
        crate::error("failed to restore clipboard")
    } else {
        crate::ok("restored")
    }
}
