//! Pictures for Chat: read a file (or the clipboard's image), shrink it, and turn it into
//! what the OpenAI-style API takes: a JPEG in a `data:` URL. The picture is never saved
//! anywhere; it lives in the chat window's memory like the rest of the conversation.

use std::io::Cursor;

use base64::Engine;
use image::{DynamicImage, ImageFormat, RgbaImage, imageops::FilterType};

/// Longest side sent to the model. Bigger pictures cost prompt tokens for no extra detail.
const SEND_SIDE: u32 = 1280;
/// Longest side kept for showing in the window.
const SHOW_SIDE: u32 = 360;
/// A file bigger than this is refused before it is decoded.
pub const MAX_BYTES: u64 = 40 * 1024 * 1024;

#[derive(Debug)]
pub struct Prepared {
    pub data_url: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn flatten(img: &DynamicImage) -> RgbaImage {
    // Transparent pixels would turn black in a JPEG: put the picture on white first.
    let mut rgba = img.to_rgba8();
    for p in rgba.pixels_mut() {
        let a = p[3] as u32;
        for c in 0..3 {
            p[c] = ((p[c] as u32 * a + 255 * (255 - a)) / 255) as u8;
        }
        p[3] = 255;
    }
    rgba
}

pub fn prepare(img: DynamicImage) -> Result<Prepared, String> {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err("That picture is empty.".into());
    }
    let img = if w.max(h) > SEND_SIDE { img.resize(SEND_SIDE, SEND_SIDE, FilterType::Triangle) } else { img };
    let flat = DynamicImage::ImageRgba8(flatten(&img));
    let mut jpeg = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(flat.to_rgb8()).write_to(&mut jpeg, ImageFormat::Jpeg).map_err(|e| format!("Couldn't prepare the picture: {e}"))?;
    let data_url = format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg.into_inner()));
    let small = flat.resize(SHOW_SIDE, SHOW_SIDE, FilterType::Triangle).to_rgba8();
    Ok(Prepared { data_url, width: small.width(), height: small.height(), rgba: small.into_raw() })
}

pub fn from_bytes(bytes: &[u8]) -> Result<Prepared, String> {
    let img = image::load_from_memory(bytes).map_err(|_| "That isn't a picture the app can read (PNG, JPEG, WebP and GIF work).".to_string())?;
    prepare(img)
}

pub fn from_file(path: &std::path::Path) -> Result<Prepared, String> {
    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_BYTES {
        return Err("That file is too big to send (40 MB at most).".into());
    }
    from_bytes(&std::fs::read(path).map_err(|e| e.to_string())?)
}

pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Prepared, String> {
    let img = RgbaImage::from_raw(width, height, rgba).ok_or("The clipboard's picture was malformed.")?;
    prepare(DynamicImage::ImageRgba8(img))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, image::Rgba(px));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn big_picture_is_shrunk_and_becomes_a_jpeg_data_url() {
        let p = from_bytes(&png(3000, 1500, [200, 30, 30, 255])).unwrap();
        assert!(p.data_url.starts_with("data:image/jpeg;base64,"));
        let raw = base64::engine::general_purpose::STANDARD.decode(p.data_url.strip_prefix("data:image/jpeg;base64,").unwrap()).unwrap();
        let sent = image::load_from_memory(&raw).unwrap();
        assert_eq!((sent.width(), sent.height()), (1280, 640));
        assert_eq!((p.width, p.height), (360, 180));
        assert_eq!(p.rgba.len(), (360 * 180 * 4) as usize);
    }

    #[test]
    fn small_picture_keeps_its_size_and_transparency_goes_white() {
        let p = from_bytes(&png(40, 20, [0, 0, 0, 0])).unwrap();
        let raw = base64::engine::general_purpose::STANDARD.decode(p.data_url.strip_prefix("data:image/jpeg;base64,").unwrap()).unwrap();
        let sent = image::load_from_memory(&raw).unwrap().to_rgb8();
        assert_eq!((sent.width(), sent.height()), (40, 20));
        assert!(sent.get_pixel(5, 5).0.iter().all(|&c| c > 240));
    }

    #[test]
    fn not_a_picture_is_refused_politely() {
        assert!(from_bytes(b"hello").unwrap_err().contains("isn't a picture"));
        assert!(from_rgba(10, 10, vec![0; 5]).is_err());
    }
}
