// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! A `DirectComposition` layer that puts the player's video straight on the window.
//!
//! The Media Engine, in windowless swap-chain mode, presents video frames to a swap chain
//! of its own; this layer shows that swap chain in a composition visual placed over the
//! player box. Windows composes it above the window's own drawing, so frames go from the
//! GPU decoder to the screen without ever being copied to the CPU, at the box's exact
//! pixel size, timed by the engine. The visual takes no input: clicks on it reach the
//! window underneath as usual.
//!
//! This is the arrangement Microsoft's Media Engine and `DirectComposition` sample uses.

use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR, DCompositionCreateDevice2,
    IDCompositionDesktopDevice, IDCompositionRectangleClip, IDCompositionTarget,
    IDCompositionVisual, IDCompositionVisual2,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

use crate::error::{Context, Result};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub radius: f32,
}

pub(crate) struct VideoLayer {
    device: IDCompositionDesktopDevice,
    target: IDCompositionTarget,
    visual: IDCompositionVisual2,
    clip: IDCompositionRectangleClip,
    placed: Option<Placement>,
}

impl VideoLayer {
    pub(crate) fn new(rendering: &IDXGIDevice, window: HWND) -> Result<Self> {
        // SAFETY: `rendering` is a live DXGI device and `window` a live window of this
        // process; every object is created here and owned by the layer.
        unsafe {
            let device: IDCompositionDesktopDevice =
                DCompositionCreateDevice2(rendering).context("DCompositionCreateDevice2")?;
            let target = device
                .CreateTargetForHwnd(window, true)
                .context("CreateTargetForHwnd")?;
            let visual = device.CreateVisual().context("CreateVisual")?;
            let clip = device
                .CreateRectangleClip()
                .context("CreateRectangleClip")?;
            visual.SetClip(&clip).context("SetClip")?;
            // Smooth, should the video ever need stretching for a moment (the swap chain is
            // normally made at the box's exact size, so it isn't).
            visual
                .SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)
                .context("SetBitmapInterpolationMode")?;
            Ok(Self {
                device,
                target,
                visual,
                clip,
                placed: None,
            })
        }
    }

    /// Shows the swap chain behind `handle` (from the Media Engine) in the layer.
    pub(crate) fn attach(&self, handle: HANDLE) -> Result<()> {
        // SAFETY: the handle is a composition surface handle the engine owns and keeps
        // alive while in windowless swap-chain mode; the surface object made from it is
        // held by the visual.
        unsafe {
            let surface = self
                .device
                .CreateSurfaceFromHandle(handle)
                .context("CreateSurfaceFromHandle")?;
            self.visual.SetContent(&surface).context("SetContent")?;
            self.device.Commit().context("Commit")
        }
    }

    /// Moves the layer to `place`, or hides it (`None`). Nothing happens when unchanged.
    #[expect(
        clippy::cast_precision_loss,
        reason = "window pixel coordinates are far below where f32 loses whole numbers"
    )]
    pub(crate) fn place(&mut self, place: Option<Placement>) -> Result<()> {
        if place == self.placed {
            return Ok(());
        }
        // SAFETY: plain setters on live composition objects, then one commit.
        unsafe {
            match place {
                Some(p) => {
                    self.visual.SetOffsetX2(p.x as f32).context("SetOffsetX")?;
                    self.visual.SetOffsetY2(p.y as f32).context("SetOffsetY")?;
                    let clip = &self.clip;
                    clip.SetLeft2(0.0).context("clip")?;
                    clip.SetTop2(0.0).context("clip")?;
                    clip.SetRight2(p.width as f32).context("clip")?;
                    clip.SetBottom2(p.height as f32).context("clip")?;
                    for set in [
                        IDCompositionRectangleClip::SetTopLeftRadiusX2,
                        IDCompositionRectangleClip::SetTopLeftRadiusY2,
                        IDCompositionRectangleClip::SetTopRightRadiusX2,
                        IDCompositionRectangleClip::SetTopRightRadiusY2,
                        IDCompositionRectangleClip::SetBottomLeftRadiusX2,
                        IDCompositionRectangleClip::SetBottomLeftRadiusY2,
                        IDCompositionRectangleClip::SetBottomRightRadiusX2,
                        IDCompositionRectangleClip::SetBottomRightRadiusY2,
                    ] {
                        set(clip, p.radius).context("clip radius")?;
                    }
                    if self.placed.is_none() {
                        self.target.SetRoot(&self.visual).context("SetRoot")?;
                    }
                }
                None => {
                    self.target
                        .SetRoot(None::<&IDCompositionVisual>)
                        .context("SetRoot")?;
                }
            }
            self.device.Commit().context("Commit")?;
        }
        self.placed = place;
        Ok(())
    }
}

impl Drop for VideoLayer {
    fn drop(&mut self) {
        if let Err(error) = self.place(None) {
            tracing::warn!(%error, "couldn't remove the video layer");
        }
    }
}
