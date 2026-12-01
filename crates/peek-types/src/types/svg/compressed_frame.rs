//! Lossless native-frame storage. Cache metadata does not retain decoded pixels;
//! compressed entries release their raw allocation when the screen drops it.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{Result, ensure};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use crate::viewer::image_render::BitmapFrame;

pub(super) struct CompressedFrame {
    metadata: BitmapFrame,
    pixels: Pixels,
}

enum Pixels {
    Raw(Arc<[u8]>),
    Zlib(Vec<u8>),
}

impl CompressedFrame {
    pub fn new(mut frame: BitmapFrame) -> Result<Self> {
        let _timing = crate::viewer::profile::PdfTimer::start("svg_cache_compress");
        let expected = pixel_bytes(&frame)?;
        ensure!(frame.rgba.len() == expected, "invalid SVG frame pixels");
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&frame.rgba)?;
        let data = encoder.finish()?;
        let pixels = if data.capacity() < frame.rgba.len() {
            Pixels::Zlib(data)
        } else {
            Pixels::Raw(Arc::clone(&frame.rgba))
        };
        frame.rgba = Arc::from([]);
        Ok(Self {
            metadata: frame,
            pixels,
        })
    }

    pub fn bytes(&self) -> usize {
        match &self.pixels {
            Pixels::Raw(data) => data.len(),
            Pixels::Zlib(data) => data.capacity(),
        }
    }

    pub fn decode(&self) -> Result<BitmapFrame> {
        let rgba = match &self.pixels {
            Pixels::Raw(data) => Arc::clone(data),
            Pixels::Zlib(data) => {
                let _timing = crate::viewer::profile::PdfTimer::start("svg_cache_decompress");
                let expected = pixel_bytes(&self.metadata)?;
                let mut bytes = Vec::with_capacity(expected);
                ZlibDecoder::new(data.as_slice())
                    .take(expected as u64 + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() == expected,
                    "invalid compressed SVG frame length"
                );
                Arc::from(bytes)
            }
        };
        Ok(BitmapFrame {
            rgba,
            ..self.metadata.clone()
        })
    }
}

fn pixel_bytes(frame: &BitmapFrame) -> Result<usize> {
    ensure!(
        frame.width > 0 && frame.height > 0 && frame.width <= 4096 && frame.height <= 4096,
        "SVG frame exceeds decoded pixel limit"
    );
    Ok(frame.width as usize * frame.height as usize * 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewer::image_render::ImageMode;

    #[test]
    fn complete_recording_fits_when_raw_frames_exceed_budget() {
        let (width, height) = (1310, 780);
        let raw_bytes = width as usize * height as usize * 4;
        assert!(55 * raw_bytes > 128 * 1024 * 1024);
        let mut frames = Vec::new();
        for i in 0u8..55 {
            let data = [i, i.wrapping_mul(3), i.wrapping_mul(17), 255]
                .repeat(width as usize * height as usize);
            let rgba: Arc<[u8]> = Arc::from(data);
            let weak = Arc::downgrade(&rgba);
            frames.push(
                CompressedFrame::new(BitmapFrame {
                    rgba,
                    width,
                    height,
                    cols: 131,
                    rows: 39,
                    source_rows: 39,
                    row_offset: 0,
                    protocol: ImageMode::Kitty,
                })
                .unwrap(),
            );
            assert!(weak.upgrade().is_none());
        }
        assert!(
            frames.iter().map(CompressedFrame::bytes).sum::<usize>() + raw_bytes
                < 128 * 1024 * 1024
        );
        for i in [0, 27, 54] {
            let frame = frames[i].decode().unwrap();
            assert_eq!(frame.rgba.len(), raw_bytes);
            assert_eq!(
                &frame.rgba[..4],
                &[
                    i as u8,
                    (i as u8).wrapping_mul(3),
                    (i as u8).wrapping_mul(17),
                    255
                ]
            );
        }
    }

    #[test]
    fn incompressible_frames_keep_shared_raw_storage() {
        let mut state = 123456789u32;
        let data = (0..128 * 128 * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>();
        let pixels: Arc<[u8]> = Arc::from(data);
        let frame = BitmapFrame {
            rgba: Arc::clone(&pixels),
            width: 128,
            height: 128,
            cols: 16,
            rows: 8,
            source_rows: 8,
            row_offset: 0,
            protocol: ImageMode::Kitty,
        };
        let cached = CompressedFrame::new(frame).unwrap();
        assert_eq!(cached.bytes(), pixels.len());
        assert!(Arc::ptr_eq(&pixels, &cached.decode().unwrap().rgba));
    }

    #[test]
    fn compressed_frames_release_pixels_and_decode_losslessly() {
        let pixels: Arc<[u8]> = Arc::from(vec![197; 400 * 200 * 4]);
        let frame = BitmapFrame {
            rgba: Arc::clone(&pixels),
            width: 400,
            height: 200,
            cols: 40,
            rows: 10,
            source_rows: 10,
            row_offset: 0,
            protocol: ImageMode::Kitty,
        };
        let mut cached = CompressedFrame::new(frame).unwrap();
        // A Weak<[u8]> would keep the inline allocation alive too.
        assert_eq!(Arc::strong_count(&pixels), 1);
        assert_eq!(Arc::weak_count(&pixels), 0);
        drop(pixels);
        assert!(cached.bytes() < 4000);
        let restored = cached.decode().unwrap();
        assert!(restored.rgba.iter().all(|&v| v == 197));
        assert_eq!(restored.protocol, ImageMode::Kitty);
        assert_eq!(restored.rgba, cached.decode().unwrap().rgba);
        drop(restored);
        if let Pixels::Zlib(data) = &mut cached.pixels {
            data[0] ^= 0xff;
        } else {
            panic!("expected compression");
        }
        assert!(cached.decode().is_err());
    }
}
