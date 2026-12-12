// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The Direct3D 11 device shared by capture, conversion and encoding, and reading
//! textures back into memory.

use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::core::Interface;

use crate::error::{Context, Error, Result, filled};

/// A hardware D3D11 device with BGRA and video support, safe to use from several threads.
///
/// Cloning is cheap (reference counts). Every clone refers to the same device.
#[derive(Clone, Debug)]
pub struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    winrt_device: IDirect3DDevice,
    adapter: AdapterInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterInfo {
    pub name: String,
    pub vendor_id: u32,
}

// SAFETY: every field is a free-threaded D3D11 or WinRT interface. The immediate context is
// the one piece D3D11 does not synchronise by itself, and `Gpu::new` turns on the device's
// multithread protection so concurrent use of it is serialised by the runtime.
unsafe impl Send for Gpu {}
// SAFETY: as above; all methods take `&self` and only call thread-safe interfaces.
unsafe impl Sync for Gpu {}

impl Gpu {
    pub fn new() -> Result<Self> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        // SAFETY: the out pointers are valid Option slots that live across the call; the
        // feature level slice outlives the call; no software module is passed.
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )
        }
        .context("D3D11CreateDevice")?;
        let device: ID3D11Device = filled(device, "D3D11CreateDevice (device)")?;
        let context: ID3D11DeviceContext = filled(context, "D3D11CreateDevice (context)")?;

        // Capture, conversion and the encoder's own device manager all touch the immediate
        // context from different threads. Media Foundation documents this as required.
        let multithread: ID3D11Multithread =
            context.cast().context("QueryInterface ID3D11Multithread")?;
        // SAFETY: plain setter on a valid interface. The return value is the old state.
        let _previous = unsafe { multithread.SetMultithreadProtected(true) };

        let video_device: ID3D11VideoDevice =
            device.cast().context("QueryInterface ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext1 = context
            .cast::<ID3D11VideoContext>()
            .and_then(|vc| vc.cast())
            .context("QueryInterface ID3D11VideoContext1")?;

        let dxgi: IDXGIDevice = device.cast().context("QueryInterface IDXGIDevice")?;
        // SAFETY: valid interfaces; the descriptor is returned by value.
        let desc = unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }
            .context("IDXGIAdapter::GetDesc")?;
        let adapter = AdapterInfo {
            name: utf16_until_nul(&desc.Description),
            vendor_id: desc.VendorId,
        };

        // SAFETY: `dxgi` is a valid DXGI device; the WinRT wrapper holds its own reference.
        let winrt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|inspectable| inspectable.cast())
            .context("CreateDirect3D11DeviceFromDXGIDevice")?;

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            winrt_device,
            adapter,
        })
    }

    /// A texture the processor can read back, for copying a frame out of video memory.
    pub fn create_staging(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0.cast_unsigned(),
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` and the out slot are valid for the call; no initial data.
        unsafe {
            self.device
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
        }
        .context("CreateTexture2D (staging)")?;
        filled(texture, "CreateTexture2D (staging)")
    }

    pub fn read_bgra(&self, texture: &ID3D11Texture2D) -> Result<feather_core::picture::Frame> {
        let (width, height) = texture_size(texture);
        let staging = self.create_staging(width, height, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        // SAFETY: both textures are BGRA of the same size on this device; the context is
        // multithread protected.
        unsafe { self.context.CopyResource(&staging, texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: CPU-readable staging texture, subresource 0. Waits for the copy.
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
        }
        .context("map the frame for reading")?;
        let row = width as usize * 4;
        let pitch = mapped.RowPitch as usize;
        let mut bgra = Vec::with_capacity(row * height as usize);
        if !mapped.pData.is_null() && pitch >= row {
            for y in 0..height as usize {
                // SAFETY: Map gave `height` rows of `pitch` >= `row` readable bytes each,
                // valid until Unmap below.
                let line = unsafe {
                    std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(y * pitch), row)
                };
                bgra.extend_from_slice(line);
            }
        }
        // SAFETY: balanced with the successful Map above.
        unsafe { self.context.Unmap(&staging, 0) };
        if bgra.len() != row * height as usize {
            return Err(Error::Explained("the frame could not be read back"));
        }
        Ok(feather_core::picture::Frame {
            width,
            height,
            bgra,
        })
    }

    /// Whether Windows has taken this device away: the graphics driver was updated or
    /// crashed, or the graphics card was switched off. Nothing made with it works any
    /// more; a new [`Gpu`] is needed.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        // SAFETY: plain query on a valid device.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    #[must_use]
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    #[must_use]
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    #[must_use]
    pub fn video_device(&self) -> &ID3D11VideoDevice {
        &self.video_device
    }

    #[must_use]
    pub fn video_context(&self) -> &ID3D11VideoContext1 {
        &self.video_context
    }

    #[must_use]
    pub fn winrt_device(&self) -> &IDirect3DDevice {
        &self.winrt_device
    }

    #[must_use]
    pub fn adapter(&self) -> &AdapterInfo {
        &self.adapter
    }

    pub fn create_texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        bind: D3D11_BIND_FLAG,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0.cast_unsigned(),
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` and the out slot are valid for the call; no initial data.
        unsafe {
            self.device
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
        }
        .context("CreateTexture2D")?;
        filled(texture, "CreateTexture2D")
    }
}

#[must_use]
pub fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` is a valid, writable descriptor for the duration of the call.
    unsafe { texture.GetDesc(&raw mut desc) };
    (desc.Width, desc.Height)
}

fn utf16_until_nul(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}
