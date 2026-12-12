// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Rectangles and sizes: cropping a captured window and fitting video into a size limit.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Rect {
    #[must_use]
    pub fn width(&self) -> u32 {
        self.right - self.left
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.bottom - self.top
    }
}

/// Rounds a size down to even dimensions (NV12 and the hardware encoders need them),
/// never below 2x2.
#[must_use]
pub fn even_size(width: u32, height: u32) -> (u32, u32) {
    ((width & !1).max(2), (height & !1).max(2))
}

/// The size of a `width` by `height` picture shrunk to fit a box of `limit` (long side,
/// short side), keeping its shape. The box turns with the picture, so a tall window fits
/// it upright. Pictures that already fit are only rounded to even sizes, never enlarged.
#[must_use]
pub fn fit_within(width: u32, height: u32, limit: (u32, u32)) -> (u32, u32) {
    let (width, height) = (width.max(1), height.max(1));
    let (max_w, max_h) = if width >= height {
        limit
    } else {
        (limit.1, limit.0)
    };
    if width <= max_w && height <= max_h {
        return even_size(width, height);
    }
    // Scale by whichever side is tighter, in integers so the result is exact.
    let (w, h) = (u64::from(width), u64::from(height));
    let (mw, mh) = (u64::from(max_w), u64::from(max_h));
    let (fit_w, fit_h) = if w * mh >= h * mw {
        (mw, h * mw / w)
    } else {
        (w * mh / h, mh)
    };
    even_size(to_u32(fit_w), to_u32(fit_h))
}

/// Where a `source`-sized image lands inside a `target`-sized frame when scaled to fit
/// without distortion, centred, with bars on the two sides that are left over.
#[must_use]
pub fn letterbox(source: (u32, u32), target: (u32, u32)) -> Rect {
    let (sw, sh) = (u64::from(source.0.max(1)), u64::from(source.1.max(1)));
    let (tw, th) = (u64::from(target.0), u64::from(target.1));
    let (w, h) = if sw * th >= sh * tw {
        (tw, (sh * tw / sw).min(th))
    } else {
        ((sw * th / sh).min(tw), th)
    };
    let left = (tw - w) / 2;
    let top = (th - h) / 2;
    Rect {
        left: to_u32(left),
        top: to_u32(top),
        right: to_u32(left + w),
        bottom: to_u32(top + h),
    }
}

/// Values here are bounded by the `u32` target size, so this never saturates in practice.
fn to_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_size_rounds_down_with_a_floor() {
        assert_eq!(even_size(1921, 1081), (1920, 1080));
        assert_eq!(even_size(1920, 1080), (1920, 1080));
        assert_eq!(even_size(1, 0), (2, 2));
    }

    #[test]
    fn same_aspect_fills_the_frame() {
        let r = letterbox((1280, 720), (1920, 1080));
        assert_eq!(
            r,
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080
            }
        );
    }

    #[test]
    fn wider_source_gets_bars_top_and_bottom() {
        let r = letterbox((2560, 1080), (1920, 1080));
        assert_eq!((r.width(), r.left), (1920, 0));
        assert_eq!(r.height(), 810);
        assert_eq!(r.top, 135);
    }

    #[test]
    fn taller_source_gets_bars_left_and_right() {
        let r = letterbox((1080, 1920), (1920, 1080));
        assert_eq!((r.height(), r.top), (1080, 0));
        assert_eq!(r.width(), 607);
        assert_eq!(r.left, 656);
    }

    proptest::proptest! {
        #[test]
        fn always_inside_target(sw in 1u32..10_000, sh in 1u32..10_000, tw in 2u32..8_000, th in 2u32..8_000) {
            let r = letterbox((sw, sh), (tw, th));
            proptest::prop_assert!(r.right <= tw && r.bottom <= th);
            proptest::prop_assert!(r.left <= r.right && r.top <= r.bottom);
            proptest::prop_assert!(r.width() == tw || r.height() == th);
        }
    }
}
