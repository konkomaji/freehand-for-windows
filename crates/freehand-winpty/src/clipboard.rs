//! Native Windows Clipboard integration (UTF-16 Unicode text & CF_DIB bitmap -> PNG bytes).

use std::ffi::OsStr;
use std::io::Cursor;
use std::os::windows::ffi::OsStrExt;
use std::ptr;

use image::{ImageFormat, RgbaImage};
use windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const BI_BITFIELDS: u32 = 3;

/// Copies `text` onto the Windows clipboard as UTF-16LE (`CF_UNICODETEXT`).
pub fn copy_text(text: &str) -> Result<(), String> {
    let wide: Vec<u16> = OsStr::new(text).encode_wide().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * 2;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("OpenClipboard failed".into());
        }
        EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc failed".into());
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            CloseClipboard();
            return Err("GlobalLock failed".into());
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        GlobalUnlock(hmem);
        SetClipboardData(CF_UNICODETEXT, hmem);
        CloseClipboard();
    }
    Ok(())
}

/// Reads an image from the Windows clipboard (`CF_DIB`, including `BI_BITFIELDS`, or Explorer `CF_HDROP` image files) and encodes as PNG bytes.
pub fn read_image_png() -> Option<Vec<u8>> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_DIB);
        if !handle.is_null() {
            let size = GlobalSize(handle);
            let ptr = GlobalLock(handle) as *const u8;
            if !ptr.is_null() && size >= std::mem::size_of::<BITMAPINFOHEADER>() {
                let dib = std::slice::from_raw_parts(ptr, size).to_vec();
                GlobalUnlock(handle);
                CloseClipboard();
                return dib_to_png(&dib);
            }
            if !ptr.is_null() {
                GlobalUnlock(handle);
            }
        }
        let hdrop = GetClipboardData(CF_HDROP);
        if !hdrop.is_null() {
            let size = GlobalSize(hdrop);
            let ptr = GlobalLock(hdrop) as *const u8;
            if !ptr.is_null() && size >= 20 {
                let raw = std::slice::from_raw_parts(ptr, size).to_vec();
                GlobalUnlock(hdrop);
                CloseClipboard();
                return first_dropped_image_png(&raw);
            }
            if !ptr.is_null() {
                GlobalUnlock(hdrop);
            }
        }
        CloseClipboard();
        None
    }
}

fn first_dropped_image_png(dropfiles: &[u8]) -> Option<Vec<u8>> {
    if dropfiles.len() < 20 {
        return None;
    }
    let offset = u32::from_le_bytes(dropfiles[0..4].try_into().ok()?) as usize;
    let f_wide = u32::from_le_bytes(dropfiles[16..20].try_into().ok()?) != 0;
    let tail = dropfiles.get(offset..)?;
    let path_str = if f_wide {
        let mut units = Vec::new();
        for ch in tail.chunks_exact(2) {
            let u = u16::from_le_bytes([ch[0], ch[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        String::from_utf16_lossy(&units)
    } else {
        let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        String::from_utf8_lossy(&tail[..end]).into_owned()
    };
    let p = std::path::Path::new(path_str.trim());
    let ext = p.extension().and_then(|e| e.to_str())?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp") || !p.is_file() {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    let dyn_img = image::load_from_memory(&bytes).ok()?;
    let mut png = Vec::new();
    dyn_img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).ok()?;
    Some(png)
}

fn extract_channel(pixel: u32, mask: u32, default_shift: u32) -> u8 {
    if mask == 0 {
        return ((pixel >> default_shift) & 0xff) as u8;
    }
    let shift = mask.trailing_zeros();
    let max_val = (mask >> shift).max(1);
    let raw = (pixel & mask) >> shift;
    ((raw * 255 + max_val / 2) / max_val).min(255) as u8
}

fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < std::mem::size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let hdr = unsafe { ptr::read_unaligned(dib.as_ptr() as *const BITMAPINFOHEADER) };
    let width = hdr.biWidth;
    let height_abs = hdr.biHeight.unsigned_abs();
    let top_down = hdr.biHeight < 0;
    if width <= 0 || height_abs == 0 || (hdr.biBitCount != 32 && hdr.biBitCount != 24) {
        return None;
    }
    let w = width as u32;
    let h = height_abs;
    let mut header_sz = hdr.biSize as usize;
    let mut masks = (0x00ff_0000u32, 0x0000_ff00u32, 0x0000_00ffu32, 0xff00_0000u32);
    if hdr.biCompression == BI_BITFIELDS {
        if let Some(mbytes) = dib.get(header_sz..header_sz + 12) {
            masks.0 = u32::from_le_bytes(mbytes[0..4].try_into().ok()?);
            masks.1 = u32::from_le_bytes(mbytes[4..8].try_into().ok()?);
            masks.2 = u32::from_le_bytes(mbytes[8..12].try_into().ok()?);
            masks.3 = !(masks.0 | masks.1 | masks.2);
        }
        if hdr.biSize == 40 {
            header_sz += 12;
        }
    }
    let px = dib.get(header_sz..)?;
    let bpp = (hdr.biBitCount / 8) as usize;
    let stride = ((w as usize * bpp) + 3) & !3;
    if px.len() < stride * (h as usize) {
        return None;
    }

    let mut img = RgbaImage::new(w, h);
    for row in 0..h {
        let src_row = if top_down { row } else { h - 1 - row };
        let line = &px[src_row as usize * stride..];
        for col in 0..w {
            let off = col as usize * bpp;
            if bpp == 4 && hdr.biCompression == BI_BITFIELDS {
                let pixel = u32::from_le_bytes(line[off..off + 4].try_into().ok()?);
                let r = extract_channel(pixel, masks.0, 16);
                let g = extract_channel(pixel, masks.1, 8);
                let b = extract_channel(pixel, masks.2, 0);
                let a = if masks.3 != 0 { extract_channel(pixel, masks.3, 24) } else { 255 };
                img.put_pixel(col, row, image::Rgba([r, g, b, if a == 0 { 255 } else { a }]));
            } else {
                let b = line[off];
                let g = line[off + 1];
                let r = line[off + 2];
                let a = if bpp == 4 { line[off + 3] } else { 255 };
                img.put_pixel(col, row, image::Rgba([r, g, b, if bpp == 4 && a == 0 { 255 } else { a }]));
            }
        }
    }

    let mut png_bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .ok()?;
    Some(png_bytes)
}

/// Reads plain Unicode text (`CF_UNICODETEXT`) from the Windows clipboard.
pub fn read_text() -> Option<String> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            CloseClipboard();
            return None;
        }
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            CloseClipboard();
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
            if len > 10_000_000 {
                break;
            }
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        GlobalUnlock(handle);
        CloseClipboard();
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_bitfields_32bpp_decodes_cleanly() {
        let mut hdr: BITMAPINFOHEADER = unsafe { std::mem::zeroed() };
        hdr.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        hdr.biWidth = 2;
        hdr.biHeight = -1; // top-down
        hdr.biPlanes = 1;
        hdr.biBitCount = 32;
        hdr.biCompression = BI_BITFIELDS;
        let hdr_bytes = unsafe {
            std::slice::from_raw_parts(&hdr as *const _ as *const u8, std::mem::size_of::<BITMAPINFOHEADER>())
        };
        let mut dib = Vec::from(hdr_bytes);
        // R, G, B channel masks (BGRA layout: R=0x00ff0000, G=0x0000ff00, B=0x000000ff)
        dib.extend_from_slice(&0x00ff_0000u32.to_le_bytes());
        dib.extend_from_slice(&0x0000_ff00u32.to_le_bytes());
        dib.extend_from_slice(&0x0000_00ffu32.to_le_bytes());
        // Pixel 0 = pure red, Pixel 1 = pure green
        dib.extend_from_slice(&0xffff_0000u32.to_le_bytes());
        dib.extend_from_slice(&0xff00_ff00u32.to_le_bytes());

        let png = dib_to_png(&dib).expect("BI_BITFIELDS DIB should decode to PNG");
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 255, 0, 255]);
    }
}
