// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Draws every kind of in-game notice over a plain backdrop and writes the result as a
//! PNG, for looking at the design without starting a game.
//!
//! ```text
//! cargo run -p feather-core --example notice -- regular.ttf bold.ttf out.png [scale]
//! ```

use feather_core::notice_art::{Art, Card, Fonts, Kind, PREVIEW};
use feather_core::picture::Frame;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(regular), Some(bold), Some(out)) = (args.next(), args.next(), args.next()) else {
        return Err("usage: notice <regular.ttf> <bold.ttf> <out.png> [scale]".into());
    };
    let scale: f32 = args.next().map_or(Ok(1.0), |s| s.parse())?;
    let fonts = Fonts::from_files(std::fs::read(regular)?, std::fs::read(bold)?)
        .ok_or("those files are not fonts")?;

    // A stand-in screenshot: a sky over a field.
    let (width, height) = (PREVIEW.0 * 2, PREVIEW.1 * 2);
    let mut bgra = Vec::new();
    for y in 0..height {
        for _ in 0..width {
            bgra.extend_from_slice(if y < height * 3 / 5 {
                &[0xE0, 0xA8, 0x6C, 0xFF]
            } else {
                &[0x4A, 0x8C, 0x5A, 0xFF]
            });
        }
    }
    let mut screenshot = Card::new(Kind::Screenshot, "Screenshot saved", "Copied to clipboard");
    screenshot.preview = Some(Frame {
        width,
        height,
        bgra,
    });
    let cards = [
        (Card::new(Kind::Clip, "Clip saved", "Last 30 seconds"), 0.62),
        (screenshot, 0.8),
        (Card::new(Kind::Bookmark, "Bookmarked", "3 bookmarks"), 0.4),
        (
            Card::new(Kind::Recording, "Recording", "Shift+F9 stops it"),
            0.9,
        ),
        (
            Card::new(
                Kind::Failure,
                "Clip not saved",
                "The disk the clips folder is on is full, so nothing was written",
            ),
            0.55,
        ),
    ];

    let drawn: Vec<(Art, f32)> = cards
        .iter()
        .filter_map(|(card, left)| Some((Art::new(card, &fonts, scale)?, *left)))
        .collect();
    let sheet_width = drawn.iter().map(|(art, _)| art.size().0).max().unwrap_or(0) + 40;
    let sheet_height: u32 = drawn.iter().map(|(art, _)| art.size().1).sum::<u32>() + 20;
    // Backdrop: a mid grey-blue, like a game scene, so the shadow and edges can be judged.
    let mut sheet = vec![0_u8; (sheet_width * sheet_height * 3) as usize];
    for (index, pixel) in sheet.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        *pixel = if index % (sheet_width as usize) < sheet_width as usize / 2 {
            [0x5A, 0x6B, 0x7C]
        } else {
            [0xC8, 0xD2, 0xDA]
        };
    }
    let mut top = 10;
    for (art, left) in &drawn {
        let (width, height) = art.size();
        let pixels = art.pixels(*left);
        for y in 0..height {
            for x in 0..width {
                let source = &pixels[((y * width + x) * 4) as usize..][..4];
                let place = (((top + y) * sheet_width + sheet_width - width - 10 + x) * 3) as usize;
                let under = 255 - u32::from(source[3]);
                for channel in 0..3 {
                    let below = u32::from(sheet[place + channel]);
                    let ink = u32::from(source[2 - channel]);
                    sheet[place + channel] = (ink + below * under / 255).min(255) as u8;
                }
            }
        }
        top += height;
    }
    let mut encoder = png::Encoder::new(
        std::io::BufWriter::new(std::fs::File::create(out)?),
        sheet_width,
        sheet_height,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&sheet)?;
    Ok(())
}
