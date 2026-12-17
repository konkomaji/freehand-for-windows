//! Native Windows Clipboard integration (UTF-16 Unicode text & CF_DIB bitmap -> PNG bytes).

use std::ffi::OsStr;
use std::io::Cursor;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

use image::{ImageFormat, RgbaImage};
use windows_sys::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};

use crate::inputs::is_image_file;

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

/// What the clipboard offers as an attachment.
pub enum ClipboardImage {
    /// A bitmap, encoded as PNG.
    Bitmap(Vec<u8>),
    /// Files copied in Explorer, as they are on disk: converting them here would lose a photo's EXIF rotation.
    Files(Vec<PathBuf>),
}

/// Reads an image (`CF_DIB`, including `BI_BITFIELDS`) or the image files copied in Explorer (`CF_HDROP`).
pub fn read_image() -> Option<ClipboardImage> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let dib = clipboard_bytes(CF_DIB);
        let drop = if dib.is_none() { clipboard_bytes(CF_HDROP) } else { None };
        CloseClipboard();
        if let Some(dib) = dib {
            return dib_to_png(&dib).map(ClipboardImage::Bitmap);
        }
        let files: Vec<PathBuf> = dropped_paths(&drop?).into_iter().filter(|p| is_image_file(p)).collect();
        (!files.is_empty()).then_some(ClipboardImage::Files(files))
    }
}

/// Copies one format's data. The clipboard must be open.
unsafe fn clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    let handle = GetClipboardData(format);
    if handle.is_null() {
        return None;
    }
    let size = GlobalSize(handle);
    let ptr = GlobalLock(handle) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let data = std::slice::from_raw_parts(ptr, size).to_vec();
    GlobalUnlock(handle);
    Some(data)
}

/// The paths in a `DROPFILES` block: a list of NUL-terminated strings that an empty one ends.
fn dropped_paths(dropfiles: &[u8]) -> Vec<PathBuf> {
    let u32_at = |i: usize| dropfiles.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let (Some(offset), Some(wide)) = (u32_at(0), u32_at(16)) else {
        return Vec::new();
    };
    let Some(tail) = dropfiles.get(offset as usize..) else {
        return Vec::new();
    };
    let names: Vec<String> = if wide != 0 {
        let units: Vec<u16> = tail.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        units.split(|u| *u == 0).map(String::from_utf16_lossy).collect()
    } else {
        tail.split(|b| *b == 0).map(|n| String::from_utf8_lossy(n).into_owned()).collect()
    };
    names.into_iter().take_while(|n| !n.is_empty()).map(PathBuf::from).collect()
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
    fn every_dropped_path_is_read() {
        let mut drop = vec![0u8; 20];
        drop[0] = 20;
        drop[16] = 1;
        for unit in "C:\\a b\\één.jpg\0D:\\two.png\0\0junk\0".encode_utf16() {
            drop.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(dropped_paths(&drop), [PathBuf::from("C:\\a b\\één.jpg"), PathBuf::from("D:\\two.png")]);
        assert!(dropped_paths(&drop[..10]).is_empty());
    }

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
