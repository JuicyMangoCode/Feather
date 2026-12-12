// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! One uncompressed frame of the game and writing it out as a PNG, for screenshots.

use std::io::Write;

/// A frame as the capture delivers it: rows of blue, green, red, alpha bytes, top first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum PictureError {
    #[error("the frame is {found} bytes, not the {expected} its size needs")]
    WrongLength { expected: usize, found: usize },
    #[error(transparent)]
    Png(#[from] png::EncodingError),
}

impl Frame {
    /// A small copy that fills `width` by `height` exactly, cropping the longer side
    /// around the middle. Each pixel is the average of the block it covers, so a full
    /// frame shrinks without shimmer. `None` if the frame is empty or mis-sized.
    #[must_use]
    pub fn thumbnail(&self, width: u32, height: u32) -> Option<Self> {
        let (source_w, source_h) = (self.width as usize, self.height as usize);
        let (out_w, out_h) = (width as usize, height as usize);
        if out_w == 0
            || out_h == 0
            || source_w < out_w
            || source_h < out_h
            || self.bgra.len() != source_w * source_h * 4
        {
            return None;
        }
        // The largest window of the output's shape that fits in the source.
        let (crop_w, crop_h) = if source_w * out_h > source_h * out_w {
            (source_h * out_w / out_h, source_h)
        } else {
            (source_w, source_w * out_h / out_w)
        };
        let (left, top) = ((source_w - crop_w) / 2, (source_h - crop_h) / 2);
        let mut bgra = Vec::with_capacity(out_w * out_h * 4);
        for y in 0..out_h {
            let rows = top + y * crop_h / out_h
                ..top + ((y + 1) * crop_h / out_h).max(y * crop_h / out_h + 1);
            for x in 0..out_w {
                let columns = left + x * crop_w / out_w
                    ..left + ((x + 1) * crop_w / out_w).max(x * crop_w / out_w + 1);
                let mut sums = [0_usize; 3];
                for row in rows.clone() {
                    let line = &self.bgra[(row * source_w + columns.start) * 4..];
                    for pixel in line.as_chunks::<4>().0.iter().take(columns.len()) {
                        for (sum, &value) in sums.iter_mut().zip(pixel) {
                            *sum += usize::from(value);
                        }
                    }
                }
                let count = rows.len() * columns.len();
                bgra.extend(
                    sums.iter()
                        .map(|&sum| u8::try_from(sum / count).unwrap_or(u8::MAX)),
                );
                bgra.push(u8::MAX);
            }
        }
        Some(Self {
            width,
            height,
            bgra,
        })
    }

    /// Writes the frame to `out` as an opaque RGB PNG. The capture's alpha channel says
    /// nothing useful about a game's picture, so it is dropped.
    pub fn write_png(&self, out: impl Write) -> Result<(), PictureError> {
        let pixels = self.width as usize * self.height as usize;
        if self.bgra.len() != pixels * 4 {
            return Err(PictureError::WrongLength {
                expected: pixels * 4,
                found: self.bgra.len(),
            });
        }
        let mut rgb = Vec::with_capacity(pixels * 3);
        for &[blue, green, red, _] in self.bgra.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[red, green, blue]);
        }
        let mut encoder = png::Encoder::new(out, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        // Fast: the key is pressed mid-game, and a few hundred KB more matter less than
        // the processor time.
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgb)?;
        writer.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn thumbnail_crops_the_middle_and_averages() {
        // 4x2: left half black, right half white. A 1x1 thumbnail keeps the middle 2x2.
        let mut bgra = Vec::new();
        for _ in 0..2 {
            for x in 0..4 {
                let value = if x < 2 { 0 } else { 255 };
                bgra.extend_from_slice(&[value, value, value, 255]);
            }
        }
        let frame = Frame {
            width: 4,
            height: 2,
            bgra,
        };
        let small = frame.thumbnail(1, 1).expect("fits");
        assert_eq!(small.bgra, [127, 127, 127, 255]);
        assert_eq!(frame.thumbnail(8, 8), None);
    }

    use super::*;

    #[test]
    fn writes_a_png_with_channels_in_the_right_order() {
        let frame = Frame {
            width: 2,
            height: 1,
            bgra: vec![255, 0, 0, 0, 0, 0, 255, 0],
        };
        let mut file = Vec::new();
        frame.write_png(&mut file).expect("encodes");
        let decoder = png::Decoder::new(std::io::Cursor::new(file));
        let mut reader = decoder.read_info().expect("a PNG");
        let mut pixels = vec![0; reader.output_buffer_size().expect("small")];
        let info = reader.next_frame(&mut pixels).expect("one frame");
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(&pixels[..6], &[0, 0, 255, 255, 0, 0]);
    }

    #[test]
    fn refuses_a_frame_of_the_wrong_length() {
        let frame = Frame {
            width: 2,
            height: 2,
            bgra: vec![0; 5],
        };
        assert!(matches!(
            frame.write_png(Vec::new()),
            Err(PictureError::WrongLength {
                expected: 16,
                found: 5
            })
        ));
    }
}
