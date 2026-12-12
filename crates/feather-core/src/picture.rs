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
