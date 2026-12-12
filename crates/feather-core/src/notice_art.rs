// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The picture of the notice shown over the game: a dark card with an icon, two lines
//! of text, an optional screenshot preview and a line that drains while it is showing.
//!
//! Everything is drawn here, in memory, so the result can be looked at and tested
//! without Windows. The window that shows it only copies pixels to the screen.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "pixel arithmetic on a picture a few hundred pixels wide"
)]

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use tiny_skia::{
    Color, FillRule, FilterQuality, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Rect,
    Stroke, Transform,
};

use crate::picture::Frame;

/// What a notice is about, which picks its icon and colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Clip,
    Screenshot,
    Bookmark,
    Recording,
    Failure,
}

impl Kind {
    /// Red, green, blue.
    const fn colour(self) -> (u8, u8, u8) {
        match self {
            Self::Clip => (0xE8, 0xB4, 0x3A),
            Self::Screenshot => (0x5C, 0xAA, 0xF0),
            Self::Bookmark => (0x6E, 0xC8, 0x82),
            Self::Recording | Self::Failure => (0xEB, 0x5A, 0x50),
        }
    }
}

/// One notice: what happened, a second line of detail, and for screenshots a preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    pub preview: Option<Frame>,
}

impl Card {
    #[must_use]
    pub fn new(kind: Kind, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            detail: detail.into(),
            preview: None,
        }
    }
}

/// The preview's size on the card, in pixels at 100% scaling. Screenshots are shrunk to
/// twice this so the preview stays sharp on scaled displays.
pub const PREVIEW: (u32, u32) = (54, 34);

/// The two weights of the font the text is set in.
pub struct Fonts {
    regular: FontVec,
    bold: FontVec,
}

impl std::fmt::Debug for Fonts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Fonts")
    }
}

impl Fonts {
    /// `None` if either file is not a font.
    #[must_use]
    pub fn from_files(regular: Vec<u8>, bold: Vec<u8>) -> Option<Self> {
        Some(Self {
            regular: FontVec::try_from_vec(regular).ok()?,
            bold: FontVec::try_from_vec(bold).ok()?,
        })
    }
}

// Sizes in pixels at 100% scaling.
/// Clear space around the card for its shadow.
const MARGIN: f32 = 16.0;
const HEIGHT: f32 = 56.0;
const RADIUS: f32 = 12.0;
const PAD_LEFT: f32 = 12.0;
const PAD_RIGHT: f32 = 16.0;
const TILE: f32 = 34.0;
const TILE_RADIUS: f32 = 9.0;
const GAP: f32 = 12.0;
const TITLE_SIZE: f32 = 14.0;
const DETAIL_SIZE: f32 = 12.0;
const TEXT_MIN: f32 = 120.0;
const TEXT_MAX: f32 = 230.0;
const LINE: f32 = 2.0;

const BACKGROUND: (u8, u8, u8) = (0x1D, 0x1C, 0x1A);
const TITLE: (u8, u8, u8) = (0xF2, 0xF1, 0xEE);
const DETAIL: (u8, u8, u8) = (0xA8, 0xA6, 0x9F);

/// A drawn notice. [`Art::pixels`] gives it with the draining line at any length.
#[derive(Debug)]
pub struct Art {
    still: Pixmap,
    /// The card's outline, for keeping the draining line inside its round corners.
    inside: Mask,
    card: Rect,
    scale: f32,
    colour: (u8, u8, u8),
}

impl Art {
    /// Draws `card` at `scale` (1.0 is 100% display scaling). `None` only if the picture
    /// could not be allocated.
    #[must_use]
    pub fn new(card: &Card, fonts: &Fonts, scale: f32) -> Option<Self> {
        let scale = scale.clamp(0.5, 4.0);
        let px = |units: f32| units * scale;

        let title_width = width_of(&fonts.bold, px(TITLE_SIZE), &card.title);
        let detail_width = width_of(&fonts.regular, px(DETAIL_SIZE), &card.detail);
        let text_width = title_width
            .max(detail_width)
            .clamp(px(TEXT_MIN), px(TEXT_MAX));
        let preview_width = if card.preview.is_some() {
            px(GAP) + px(PREVIEW.0 as f32)
        } else {
            0.0
        };
        let card_width =
            (px(PAD_LEFT + TILE + GAP) + text_width + preview_width + px(PAD_RIGHT)).ceil();
        let card_height = px(HEIGHT).round();
        let margin = px(MARGIN).round();

        let mut still = Pixmap::new(
            (card_width + margin * 2.0) as u32,
            (card_height + margin * 2.0) as u32,
        )?;
        let rect = Rect::from_xywh(margin, margin, card_width, card_height)?;
        let outline = rounded(rect, px(RADIUS))?;
        let colour = card.kind.colour();

        shadow(&mut still, rect, px(RADIUS), scale);
        still.fill_path(
            &outline,
            &solid(BACKGROUND, 0.97),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        let (edge, edge_alpha) = if card.kind == Kind::Failure {
            (colour, 0.55)
        } else {
            ((255, 255, 255), 0.10)
        };
        let hairline = rounded(rect.inset(px(0.5), px(0.5))?, px(RADIUS - 0.5))?;
        still.stroke_path(
            &hairline,
            &solid(edge, edge_alpha),
            &Stroke {
                width: scale.max(1.0),
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );

        let tile = Rect::from_xywh(
            rect.left() + px(PAD_LEFT),
            rect.top() + (card_height - px(TILE)) / 2.0,
            px(TILE),
            px(TILE),
        )?;
        still.fill_path(
            &rounded(tile, px(TILE_RADIUS))?,
            &solid(colour, 0.16),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        icon(&mut still, card.kind, tile, scale);

        let text_left = tile.right() + px(GAP);
        let middle = rect.top() + card_height / 2.0;
        text(
            &mut still,
            &fonts.bold,
            px(TITLE_SIZE),
            (text_left, middle - px(3.5)),
            text_width,
            TITLE,
            &card.title,
        );
        text(
            &mut still,
            &fonts.regular,
            px(DETAIL_SIZE),
            (text_left, middle + px(13.5)),
            text_width,
            DETAIL,
            &card.detail,
        );

        if let Some(frame) = &card.preview {
            let place = Rect::from_xywh(
                text_left + text_width + px(GAP),
                tile.top(),
                px(PREVIEW.0 as f32),
                px(PREVIEW.1 as f32),
            )?;
            preview(&mut still, frame, place, px(6.0), scale);
        }

        let mut inside = Mask::new(still.width(), still.height())?;
        inside.fill_path(&outline, FillRule::Winding, true, Transform::identity());
        Some(Self {
            still,
            inside,
            card: rect,
            scale,
            colour,
        })
    }

    /// Width and height of the picture, shadow margin included.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.still.width(), self.still.height())
    }

    /// How far the card sits inside the picture on every side.
    #[must_use]
    pub fn margin(&self) -> u32 {
        self.card.left() as u32
    }

    /// The picture with the draining line `left` of the way across (1.0 full, 0.0 gone),
    /// as rows of blue, green, red, alpha bytes with the colours already multiplied by
    /// alpha, which is what a layered window takes.
    #[must_use]
    pub fn pixels(&self, left: f32) -> Vec<u8> {
        let mut picture = self.still.clone();
        let left = left.clamp(0.0, 1.0);
        let thickness = (LINE * self.scale).round().max(1.0);
        if left > 0.0
            && let Some(line) = Rect::from_xywh(
                self.card.left(),
                self.card.bottom() - thickness,
                self.card.width() * left,
                thickness,
            )
        {
            picture.fill_rect(
                line,
                &solid(self.colour, 1.0),
                Transform::identity(),
                Some(&self.inside),
            );
        }
        let mut bytes = picture.take();
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        bytes
    }
}

fn solid((red, green, blue): (u8, u8, u8), alpha: f32) -> Paint<'static> {
    let mut paint = Paint::default();
    let alpha = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    paint.set_color(Color::from_rgba8(red, green, blue, alpha));
    paint.anti_alias = true;
    paint
}

/// A rectangle with quarter-circle corners.
fn rounded(rect: Rect, radius: f32) -> Option<Path> {
    // How far along a corner's sides the curve's handles sit to trace a circle.
    const HANDLE: f32 = 0.552_284_8;
    let radius = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let reach = radius * (1.0 - HANDLE);
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let mut path = PathBuilder::new();
    path.move_to(left + radius, top);
    path.line_to(right - radius, top);
    path.cubic_to(right - reach, top, right, top + reach, right, top + radius);
    path.line_to(right, bottom - radius);
    path.cubic_to(
        right,
        bottom - reach,
        right - reach,
        bottom,
        right - radius,
        bottom,
    );
    path.line_to(left + radius, bottom);
    path.cubic_to(
        left + reach,
        bottom,
        left,
        bottom - reach,
        left,
        bottom - radius,
    );
    path.line_to(left, top + radius);
    path.cubic_to(left, top + reach, left + reach, top, left + radius, top);
    path.close();
    path.finish()
}

/// A soft shadow under the card: faint copies of its outline, each a little larger and
/// lower than the last.
fn shadow(picture: &mut Pixmap, card: Rect, radius: f32, scale: f32) {
    const LAYERS: u8 = 10;
    for layer in 1..=LAYERS {
        let grow = f32::from(layer) * 1.2 * scale;
        let Some(rect) = Rect::from_ltrb(
            card.left() - grow,
            card.top() - grow + 3.0 * scale,
            card.right() + grow,
            card.bottom() + grow + 3.0 * scale,
        ) else {
            continue;
        };
        if let Some(path) = rounded(rect, radius + grow) {
            picture.fill_path(
                &path,
                &solid((0, 0, 0), 0.028),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
}

/// The feather from Feather's own icon, shrunk once at build size and again to fit.
fn feather() -> Option<Pixmap> {
    const SIDE: u32 = 64;
    let decoder = png::Decoder::new(std::io::Cursor::new(include_bytes!(
        "../../../assets/icon/feather-512.png"
    )));
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let (width, height) = (info.width as usize, info.height as usize);
    let block = width / SIDE as usize;
    if block == 0 || width != height {
        return None;
    }
    let mut pixmap = Pixmap::new(SIDE, SIDE)?;
    for (index, out) in pixmap.pixels_mut().iter_mut().enumerate() {
        let (left, top) = (index % SIDE as usize * block, index / SIDE as usize * block);
        // Average with each colour weighted by its alpha, so clear pixels add nothing.
        let mut sums = [0_usize; 4];
        for y in top..top + block {
            let row = &buffer[(y * width + left) * 4..];
            for pixel in row.as_chunks::<4>().0.iter().take(block) {
                let alpha = usize::from(pixel[3]);
                for (sum, &value) in sums.iter_mut().zip(&pixel[..3]) {
                    *sum += usize::from(value) * alpha / 255;
                }
                sums[3] += alpha;
            }
        }
        let [red, green, blue, alpha] = sums.map(|sum| (sum / (block * block)).min(255) as u8);
        if let Some(pixel) = tiny_skia::PremultipliedColorU8::from_rgba(
            red.min(alpha),
            green.min(alpha),
            blue.min(alpha),
            alpha,
        ) {
            *out = pixel;
        }
    }
    Some(pixmap)
}

fn icon(picture: &mut Pixmap, kind: Kind, tile: Rect, scale: f32) {
    let colour = kind.colour();
    let (cx, cy) = (
        tile.left() + tile.width() / 2.0,
        tile.top() + tile.height() / 2.0,
    );
    let px = |units: f32| units * scale;
    let stroke = Stroke {
        width: px(1.7),
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Stroke::default()
    };
    let line = |picture: &mut Pixmap, path: Option<Path>| {
        if let Some(path) = path {
            picture.stroke_path(
                &path,
                &solid(colour, 1.0),
                &stroke,
                Transform::identity(),
                None,
            );
        }
    };
    let fill = |picture: &mut Pixmap, path: Option<Path>| {
        if let Some(path) = path {
            picture.fill_path(
                &path,
                &solid(colour, 1.0),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    };
    match kind {
        Kind::Clip => {
            if let Some(feather) = feather() {
                let side = px(24.0);
                let shrink = side / feather.width() as f32;
                picture.draw_pixmap(
                    0,
                    0,
                    feather.as_ref(),
                    &PixmapPaint {
                        quality: FilterQuality::Bilinear,
                        ..PixmapPaint::default()
                    },
                    Transform::from_scale(shrink, shrink)
                        .post_translate(cx - side / 2.0, cy - side / 2.0),
                    None,
                );
            }
        }
        Kind::Screenshot => {
            let body = Rect::from_xywh(cx - px(9.0), cy - px(5.5), px(18.0), px(13.0));
            line(picture, body.and_then(|body| rounded(body, px(2.5))));
            line(picture, PathBuilder::from_circle(cx, cy + px(1.0), px(3.3)));
            let mut bump = PathBuilder::new();
            bump.move_to(cx - px(3.5), cy - px(5.5));
            bump.line_to(cx - px(2.0), cy - px(8.0));
            bump.line_to(cx + px(2.0), cy - px(8.0));
            bump.line_to(cx + px(3.5), cy - px(5.5));
            line(picture, bump.finish());
        }
        Kind::Bookmark => {
            let mut ribbon = PathBuilder::new();
            ribbon.move_to(cx - px(5.5), cy - px(8.5));
            ribbon.line_to(cx + px(5.5), cy - px(8.5));
            ribbon.line_to(cx + px(5.5), cy + px(8.5));
            ribbon.line_to(cx, cy + px(4.0));
            ribbon.line_to(cx - px(5.5), cy + px(8.5));
            ribbon.close();
            line(picture, ribbon.finish());
        }
        Kind::Recording => {
            line(picture, PathBuilder::from_circle(cx, cy, px(8.5)));
            fill(picture, PathBuilder::from_circle(cx, cy, px(4.2)));
        }
        Kind::Failure => {
            let mut triangle = PathBuilder::new();
            triangle.move_to(cx, cy - px(8.5));
            triangle.line_to(cx + px(9.5), cy + px(7.5));
            triangle.line_to(cx - px(9.5), cy + px(7.5));
            triangle.close();
            line(picture, triangle.finish());
            let mut mark = PathBuilder::new();
            mark.move_to(cx, cy - px(2.5));
            mark.line_to(cx, cy + px(2.0));
            line(picture, mark.finish());
            fill(picture, PathBuilder::from_circle(cx, cy + px(4.9), px(1.0)));
        }
    }
}

/// Draws the screenshot preview into `place` with round corners and a faint edge.
fn preview(picture: &mut Pixmap, frame: &Frame, place: Rect, radius: f32, scale: f32) {
    let Some(mut small) = Pixmap::new(frame.width, frame.height) else {
        return;
    };
    for (out, pixel) in small
        .pixels_mut()
        .iter_mut()
        .zip(frame.bgra.as_chunks::<4>().0)
    {
        if let Some(colour) =
            tiny_skia::PremultipliedColorU8::from_rgba(pixel[2], pixel[1], pixel[0], 255)
        {
            *out = colour;
        }
    }
    let (Some(outline), Some(mut window)) = (
        rounded(place, radius),
        Mask::new(picture.width(), picture.height()),
    ) else {
        return;
    };
    window.fill_path(&outline, FillRule::Winding, true, Transform::identity());
    picture.draw_pixmap(
        0,
        0,
        small.as_ref(),
        &PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..PixmapPaint::default()
        },
        Transform::from_scale(
            place.width() / frame.width as f32,
            place.height() / frame.height as f32,
        )
        .post_translate(place.left(), place.top()),
        Some(&window),
    );
    picture.stroke_path(
        &outline,
        &solid((255, 255, 255), 0.14),
        &Stroke {
            width: scale.max(1.0),
            ..Stroke::default()
        },
        Transform::identity(),
        None,
    );
}

/// `size` is the text's height in pixels the way a design tool counts it (the em).
fn scaled(font: &FontVec, size: f32) -> ab_glyph::PxScaleFont<&FontVec> {
    let em = font.units_per_em().unwrap_or(1000.0);
    font.as_scaled(PxScale::from(size * font.height_unscaled() / em))
}

fn width_of(font: &FontVec, size: f32, text: &str) -> f32 {
    let font = scaled(font, size);
    let mut width = 0.0;
    let mut before = None;
    for letter in text.chars() {
        let glyph = font.glyph_id(letter);
        if let Some(before) = before {
            width += font.kern(before, glyph);
        }
        width += font.h_advance(glyph);
        before = Some(glyph);
    }
    width
}

/// `text`, cut with "…" so it is no wider than `room`.
fn fitted(font: &FontVec, size: f32, room: f32, text: &str) -> String {
    if width_of(font, size, text) <= room {
        return text.to_owned();
    }
    let mut kept: Vec<char> = text.chars().collect();
    while kept.pop().is_some() {
        let candidate: String = kept.iter().collect::<String>().trim_end().to_owned() + "…";
        if width_of(font, size, &candidate) <= room {
            return candidate;
        }
    }
    String::new()
}

/// Draws one line of text starting at `left` with its baseline at `baseline`.
fn text(
    picture: &mut Pixmap,
    font: &FontVec,
    size: f32,
    (left, baseline): (f32, f32),
    room: f32,
    (red, green, blue): (u8, u8, u8),
    text: &str,
) {
    let line = fitted(font, size, room, text);
    let font = scaled(font, size);
    let (width, height) = (picture.width() as i32, picture.height() as i32);
    let pixels = picture.pixels_mut();
    let mut pen = left;
    let mut before = None;
    for letter in line.chars() {
        let id = font.glyph_id(letter);
        if let Some(before) = before {
            pen += font.kern(before, id);
        }
        let glyph = id.with_scale_and_position(font.scale(), point(pen, baseline));
        pen += font.h_advance(id);
        before = Some(id);
        let Some(shape) = font.outline_glyph(glyph) else {
            continue;
        };
        let bounds = shape.px_bounds();
        shape.draw(|x, y, cover| {
            let (x, y) = (
                bounds.min.x as i32 + x as i32,
                bounds.min.y as i32 + y as i32,
            );
            if x < 0 || y < 0 || x >= width || y >= height {
                return;
            }
            let cover = cover.clamp(0.0, 1.0);
            let under = &mut pixels[(y * width + x) as usize];
            // "Over" for premultiplied colours: the letter's share plus what shows past it.
            let mix = |ink: u8, below: u8| {
                (f32::from(ink) * cover + f32::from(below) * (1.0 - cover)).round() as u8
            };
            let alpha = mix(255, under.alpha());
            let cap = |value: u8| value.min(alpha);
            if let Some(blended) = tiny_skia::PremultipliedColorU8::from_rgba(
                cap(mix(red, under.red())),
                cap(mix(green, under.green())),
                cap(mix(blue, under.blue())),
                alpha,
            ) {
                *under = blended;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A font from the machine running the tests, if it has one of these.
    fn fonts() -> Option<Fonts> {
        let pairs = [
            (
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            ),
            (
                r"C:\Windows\Fonts\segoeui.ttf",
                r"C:\Windows\Fonts\seguisb.ttf",
            ),
        ];
        pairs.iter().find_map(|(regular, bold)| {
            Fonts::from_files(std::fs::read(regular).ok()?, std::fs::read(bold).ok()?)
        })
    }

    #[test]
    fn the_card_is_opaque_inside_and_clear_at_the_corners() {
        let Some(fonts) = fonts() else { return };
        let art = Art::new(
            &Card::new(Kind::Clip, "Clip saved", "Last 30 seconds"),
            &fonts,
            1.0,
        )
        .expect("drawn");
        let (width, height) = art.size();
        let pixels = art.pixels(1.0);
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        let alpha_at = |x: u32, y: u32| pixels[((y * width + x) * 4 + 3) as usize];
        assert_eq!(alpha_at(0, 0), 0);
        assert!(alpha_at(width / 2, height / 2) > 240);
        // Premultiplied: no colour is brighter than its alpha.
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3])
        );
    }

    #[test]
    fn the_line_drains_from_the_right() {
        let Some(fonts) = fonts() else { return };
        let art = Art::new(
            &Card::new(Kind::Bookmark, "Bookmarked", "2 bookmarks"),
            &fonts,
            1.0,
        )
        .expect("drawn");
        let (width, _) = art.size();
        let margin = art.margin();
        let row = margin + HEIGHT as u32 - 1;
        let green_at = |pixels: &[u8], x: u32| pixels[((row * width + x) * 4 + 1) as usize];
        let (full, half) = (art.pixels(1.0), art.pixels(0.5));
        let near_right = width - margin - 20;
        assert!(green_at(&full, near_right) > 150);
        assert!(green_at(&half, near_right) < 60);
        assert_eq!(art.pixels(0.0), art.pixels(-1.0));
    }

    #[test]
    fn long_text_is_cut_to_fit() {
        let Some(fonts) = fonts() else { return };
        let long = "The clip could not be written because the disk it goes to is full";
        let cut = fitted(&fonts.regular, 12.0, 230.0, long);
        assert!(cut.ends_with('…'));
        assert!(width_of(&fonts.regular, 12.0, &cut) <= 230.0);
        assert_eq!(fitted(&fonts.regular, 12.0, 230.0, "Short"), "Short");
    }
}
