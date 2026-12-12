// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Window capture through Windows Graphics Capture.
//!
//! The frame pool is drained on demand instead of through the `FrameArrived` callback.
//! The recorder asks for the newest frame once per output tick, so a game rendering at
//! 240 fps costs one GPU copy per recorded frame, not 240, and there is no callback thread
//! racing the pacer for the device.

use feather_core::MediaTime;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{Interface, factory};

use crate::d3d::{Gpu, texture_size};
use crate::error::{Context, Result};
use crate::window::WindowHandle;

/// Buffers in the WGC frame pool. Two lets the compositor write one while we copy the other.
const POOL_BUFFERS: i32 = 2;
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    Nothing,
    /// No new frame since the last poll; the latest texture still holds the previous one.
    Unchanged,
    New {
        at: MediaTime,
        resized: bool,
    },
}

#[derive(Debug)]
pub struct WindowCapture {
    gpu: Gpu,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    latest: Option<ID3D11Texture2D>,
}

impl WindowCapture {
    pub fn start(gpu: &Gpu, window: WindowHandle, capture_cursor: bool) -> Result<Self> {
        let interop: IGraphicsCaptureItemInterop =
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("GraphicsCaptureItem interop factory")?;
        let hwnd: HWND = window.into();
        // SAFETY: `hwnd` came from window enumeration. A stale handle makes the call fail
        // with an error rather than misbehave.
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(hwnd) }.context("CreateForWindow")?;
        let pool_size = item.Size().context("GraphicsCaptureItem::Size")?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            gpu.winrt_device(),
            PIXEL_FORMAT,
            POOL_BUFFERS,
            pool_size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?;
        let session = pool
            .CreateCaptureSession(&item)
            .context("CreateCaptureSession")?;
        session
            .SetIsCursorCaptureEnabled(capture_cursor)
            .context("SetIsCursorCaptureEnabled")?;
        // Windows 11 lets apps drop the yellow capture border. Older builds refuse; that is
        // cosmetic, so it is logged and ignored.
        if let Err(error) = session.SetIsBorderRequired(false) {
            tracing::debug!(%error, "capture border cannot be disabled on this Windows build");
        }
        session.StartCapture().context("StartCapture")?;
        Ok(Self {
            gpu: gpu.clone(),
            _item: item,
            pool,
            session,
            pool_size,
            latest: None,
        })
    }

    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (
            self.pool_size.Width.unsigned_abs(),
            self.pool_size.Height.unsigned_abs(),
        )
    }

    /// The most recent frame, if any arrived yet. BGRA, sized to the window content.
    #[must_use]
    pub fn latest(&self) -> Option<&ID3D11Texture2D> {
        self.latest.as_ref()
    }

    pub fn poll(&mut self) -> Result<Poll> {
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(older) = newest.replace(frame) {
                        close(&older);
                    }
                }
                // An empty result (no frame waiting) comes back as an error with S_OK.
                Err(error) if error.code().is_ok() => break,
                Err(source) => return Err(source).context("TryGetNextFrame"),
            }
        }
        let Some(frame) = newest else {
            return Ok(if self.latest.is_some() {
                Poll::Unchanged
            } else {
                Poll::Nothing
            });
        };
        let result = self.take(&frame);
        close(&frame);
        result
    }

    fn take(&mut self, frame: &Direct3D11CaptureFrame) -> Result<Poll> {
        let at = MediaTime::from_hns(
            frame
                .SystemRelativeTime()
                .context("SystemRelativeTime")?
                .duration,
        );
        let content = frame.ContentSize().context("ContentSize")?;
        let pool_resized = content != self.pool_size;
        if pool_resized {
            // Later frames will arrive at the new size; this one is still the old surface
            // with the new content cropped into it, which the copy below handles.
            self.pool
                .Recreate(self.gpu.winrt_device(), PIXEL_FORMAT, POOL_BUFFERS, content)
                .context("Direct3D11CaptureFramePool::Recreate")?;
            self.pool_size = content;
        }

        let access: IDirect3DDxgiInterfaceAccess = frame
            .Surface()
            .and_then(|s| s.cast())
            .context("capture surface")?;
        // SAFETY: the frame (and so its surface) stays open until `poll` closes it after
        // this function returns; the texture reference we get is our own.
        let surface: ID3D11Texture2D =
            unsafe { access.GetInterface() }.context("IDirect3DDxgiInterfaceAccess")?;

        let (surface_w, surface_h) = texture_size(&surface);
        let width = content.Width.unsigned_abs().min(surface_w).max(2);
        let height = content.Height.unsigned_abs().min(surface_h).max(2);
        let (latest, latest_resized) = match &self.latest {
            Some(texture) if texture_size(texture) == (width, height) => (texture.clone(), false),
            _ => {
                let texture = self.gpu.create_texture(
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
                )?;
                self.latest = Some(texture.clone());
                (texture, true)
            }
        };
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        // SAFETY: both textures are BGRA on the same device and `region` lies inside both
        // (it is clamped to the source surface and the destination was sized to it).
        unsafe {
            self.gpu.context().CopySubresourceRegion(
                &latest,
                0,
                0,
                0,
                0,
                &surface,
                0,
                Some(&raw const region),
            );
        }
        Ok(Poll::New {
            at,
            resized: latest_resized,
        })
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        if let Err(error) = self.session.Close() {
            tracing::debug!(%error, "closing capture session");
        }
        if let Err(error) = self.pool.Close() {
            tracing::debug!(%error, "closing frame pool");
        }
    }
}

fn close(frame: &Direct3D11CaptureFrame) {
    if let Err(error) = frame.Close() {
        tracing::debug!(%error, "closing capture frame");
    }
}
