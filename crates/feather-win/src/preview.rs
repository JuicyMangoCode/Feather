// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! A clip player for the trim panel.
//!
//! Windows' Media Engine (the playback core of its own video apps) plays the clip: it
//! decodes on the GPU, plays the sound and keeps the two in sync.
//!
//! Given the window, the video goes straight onto it: the engine presents to a swap chain
//! of its own (windowless swap-chain mode) and a `DirectComposition` layer shows that over
//! the player box ([`crate::video_layer`]). Frames never leave the GPU, they are scaled
//! once to the box's exact size, and the engine times their presentation. This is how
//! browsers and Windows' own players show video.
//!
//! If that can't be set up (an old driver, a remote session), the engine falls back to
//! frame-server mode: each new frame is drawn, scaled down, into a small texture of ours
//! and copied out as pixels for the UI to show.
//!
//! Seeks are kept to one at a time, always to the newest position asked for, so dragging
//! across the timeline stays responsive and still lands on the exact frame.

use std::cell::Cell;
use std::path::Path;
use std::time::Duration;

use windows::Win32::Foundation::{HWND, RECT, S_OK};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFAttributes, IMFDXGIDeviceManager, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineEx, MF_MEDIA_ENGINE_CALLBACK,
    MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC,
    MF_MEDIA_ENGINE_READY_HAVE_METADATA, MF_MEDIA_ENGINE_SEEK_MODE_NORMAL,
    MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MFARGB, MFCreateAttributes, MFCreateDXGIDeviceManager,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{BSTR, Interface};

use crate::com::{ComApartment, MediaFoundation};
use crate::d3d::Gpu;
use crate::error::{Context, Error, Result, filled};
use crate::thumbs::Picture;
use crate::video_layer::{Placement, VideoLayer};

static BLACK: MFARGB = MFARGB {
    rgbBlue: 0,
    rgbGreen: 0,
    rgbRed: 0,
    rgbAlpha: 255,
};

/// Plays one clip. Lives on the thread that made it (the UI thread).
pub struct Preview {
    engine: IMFMediaEngine,
    gpu: Gpu,
    layer: Option<VideoLayer>,
    on_screen: bool,
    /// The engine's readiness when the swap chain was last sized, and ticks until it is
    /// sized once more after going on screen. The engine makes its swap chain only when the
    /// first frame is ready, and a size given before then doesn't stick, so the size is
    /// given again as loading moves on.
    sized_at: u16,
    resize_in: u32,
    /// Where the layer should be, from the UI; the swap chain is sized to match.
    wanted: Option<Placement>,
    pending: Cell<Option<Duration>>,
    /// Why the video is copied out instead of drawn straight on the window.
    fallback: Option<String>,
    /// The frame drawn by the engine, and a CPU-readable copy. Made once the clip's size
    /// is known.
    surfaces: Option<(ID3D11Texture2D, ID3D11Texture2D, u32, u32)>,
    max_width: u32,
    _manager: IMFDXGIDeviceManager,
    _media: MediaFoundation,
    _com: Option<ComApartment>,
}

impl std::fmt::Debug for Preview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Preview").finish_non_exhaustive()
    }
}

impl Preview {
    /// Starts loading `clip`, paused at the start. With `window` (its handle), the video
    /// will be shown straight on it once [`Preview::place`] says where; otherwise, or if
    /// that can't be set up, frames come out of [`Preview::frame`], at most `max_width`
    /// pixels wide.
    pub fn open(clip: &Path, max_width: u32, window: Option<isize>) -> Result<Self> {
        // The UI thread is normally in a single-threaded apartment already (the window
        // toolkit sets one up); if it is in another, COM is usable as it is.
        let com = ComApartment::init_sta().ok();
        let media = MediaFoundation::start()?;
        let gpu = Gpu::new()?;
        let mut token = 0;
        let mut manager = None;
        // SAFETY: both out-pointers are valid for the call.
        unsafe { MFCreateDXGIDeviceManager(&raw mut token, &raw mut manager) }
            .context("MFCreateDXGIDeviceManager")?;
        let manager: IMFDXGIDeviceManager = filled(manager, "MFCreateDXGIDeviceManager")?;
        // SAFETY: the device is live and the token is the one just issued.
        unsafe { manager.ResetDevice(gpu.device(), token) }.context("ResetDevice")?;

        let mut attributes: Option<IMFAttributes> = None;
        // SAFETY: valid out-pointer.
        unsafe { MFCreateAttributes(&raw mut attributes, 3) }.context("MFCreateAttributes")?;
        let attributes = attributes.ok_or(Error::Explained("no attribute store"))?;
        // SAFETY: the attribute store and the values put in it are live COM objects.
        let engine = unsafe {
            attributes
                .SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify::object())
                .context("SetUnknown(callback)")?;
            attributes
                .SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)
                .context("SetUnknown(DXGI manager)")?;
            // Frame-server mode (which windowless swap chains start from, and which the
            // fallback uses) needs an output format. BGRA is what the swap chain and the
            // fallback's copy both take; the colour conversion runs on the GPU.
            attributes
                .SetUINT32(
                    &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM.0.cast_unsigned(),
                )
                .context("SetUINT32(output format)")?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                    .context("CoCreateInstance(MFMediaEngineClassFactory)")?;
            factory
                .CreateInstance(0, &attributes)
                .context("IMFMediaEngineClassFactory::CreateInstance")?
        };
        // SAFETY: a live engine; the BSTR outlives the call.
        unsafe {
            engine.SetAutoPlay(false).context("SetAutoPlay")?;
            engine
                .SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC)
                .context("SetPreload")?;
            engine
                .SetSource(&BSTR::from(clip.as_os_str().to_string_lossy().as_ref()))
                .context("SetSource")?;
        }
        let mut fallback = None;
        let layer = window.and_then(|hwnd| {
            gpu.device()
                .cast::<IDXGIDevice>()
                .context("IDXGIDevice")
                .and_then(|dxgi| VideoLayer::new(&dxgi, HWND(hwnd as *mut _)))
                .inspect_err(|error| {
                    tracing::warn!(%error, "no direct video layer; copying frames instead");
                    fallback = Some(error.to_string());
                })
                .ok()
        });
        Ok(Self {
            engine,
            gpu,
            layer,
            on_screen: false,
            sized_at: 0,
            resize_in: 0,
            wanted: None,
            pending: Cell::new(None),
            fallback,
            surfaces: None,
            max_width: max_width.max(2),
            _manager: manager,
            _media: media,
            _com: com,
        })
    }

    #[must_use]
    pub fn ready(&self) -> bool {
        // SAFETY: plain getter on a live engine.
        let state = unsafe { self.engine.GetReadyState() };
        u32::from(state) >= MF_MEDIA_ENGINE_READY_HAVE_METADATA.0.cast_unsigned()
    }

    /// Why the clip can't be played, once the engine has given up on it.
    #[must_use]
    pub fn failure(&self) -> Option<String> {
        // SAFETY: plain getters on live objects. No error comes back as an empty result.
        unsafe {
            let error = self.engine.GetError().ok()?;
            let code = error.GetErrorCode();
            if code == 0 {
                return None;
            }
            Some(match error.GetExtendedErrorCode() {
                Err(detail) => format!("{detail}"),
                Ok(()) => format!("media error {code}"),
            })
        }
    }

    pub fn play(&self) -> Result<()> {
        // SAFETY: plain call on a live engine.
        unsafe { self.engine.Play() }.context("IMFMediaEngine::Play")
    }

    pub fn pause(&self) -> Result<()> {
        // SAFETY: plain call on a live engine.
        unsafe { self.engine.Pause() }.context("IMFMediaEngine::Pause")
    }

    #[must_use]
    pub fn paused(&self) -> bool {
        // SAFETY: plain getter on a live engine.
        unsafe { self.engine.IsPaused() }.as_bool()
    }

    #[must_use]
    pub fn ended(&self) -> bool {
        // SAFETY: plain getter on a live engine.
        unsafe { self.engine.IsEnded() }.as_bool()
    }

    /// Jumps to exactly `at`; the frame there shows even while paused. While an earlier
    /// seek is still running this one waits, and a newer one replaces it, so a drag
    /// never piles up seeks.
    pub fn seek(&self, at: Duration) -> Result<()> {
        // SAFETY: plain getter on a live engine.
        if unsafe { self.engine.IsSeeking() }.as_bool() {
            self.pending.set(Some(at));
            return Ok(());
        }
        self.pending.set(None);
        let ex: IMFMediaEngineEx = self.engine.cast().context("IMFMediaEngineEx")?;
        // SAFETY: plain call on a live engine. Normal mode lands on the exact frame.
        unsafe { ex.SetCurrentTimeEx(at.as_secs_f64(), MF_MEDIA_ENGINE_SEEK_MODE_NORMAL) }
            .context("SetCurrentTimeEx")
    }

    #[must_use]
    pub fn position(&self) -> Duration {
        if let Some(at) = self.pending.get() {
            return at;
        }
        // SAFETY: plain getter on a live engine.
        let seconds = unsafe { self.engine.GetCurrentTime() };
        Duration::try_from_secs_f64(seconds).unwrap_or(Duration::ZERO)
    }

    /// Why the video is shown the slower, softer way (copied out), if it is.
    #[must_use]
    pub fn fallback(&self) -> Option<&str> {
        self.fallback.as_deref()
    }

    /// Whether Windows draws the video straight on the window (so the UI shows none).
    #[must_use]
    pub fn on_screen(&self) -> bool {
        self.on_screen
    }

    /// Says where the player box is on the window (physical pixels), or that it isn't
    /// showing (`None`: another tab, a minimised window). Cheap when nothing changed.
    pub fn place(&mut self, place: Option<Placement>) {
        let resized = place.is_some()
            && place.map(|p| (p.width, p.height)) != self.wanted.map(|p| (p.width, p.height));
        if place.is_some() {
            self.wanted = place;
        }
        if self.on_screen && resized {
            self.size_swap_chain();
        }
        if self.on_screen
            && let Some(layer) = &mut self.layer
            && let Err(error) = layer.place(place)
        {
            tracing::warn!(%error, "couldn't move the video layer");
        }
    }

    /// Housekeeping, once per UI tick: runs a waiting seek, and hands the video to the
    /// window layer once the clip has loaded.
    pub fn pump(&mut self) {
        if self.on_screen {
            // SAFETY: plain getter on a live engine.
            let state = unsafe { self.engine.GetReadyState() };
            self.resize_in = self.resize_in.saturating_sub(1);
            if state != self.sized_at || self.resize_in == 1 {
                self.sized_at = state;
                self.size_swap_chain();
            }
        }
        // SAFETY: plain getter on a live engine.
        let seeking = unsafe { self.engine.IsSeeking() }.as_bool();
        if let Some(at) = self.pending.get()
            && !seeking
            && let Err(error) = self.seek(at)
        {
            tracing::debug!(%error, "seek failed");
        }
        if !self.on_screen
            && self.layer.is_some()
            && self.wanted.is_some()
            && self.ready()
            && let Err(error) = self.go_on_screen()
        {
            tracing::warn!(%error, "no direct video; copying frames instead");
            self.fallback = Some(error.to_string());
            self.layer = None;
            self.on_screen = false;
            if let Ok(ex) = self.engine.cast::<IMFMediaEngineEx>() {
                // SAFETY: plain call on a live engine.
                let _ = unsafe { ex.EnableWindowlessSwapchainMode(false) };
            }
        }
    }

    /// Switches the engine to presenting on its own swap chain and shows that in the
    /// layer. Done after the clip's metadata loads, as Microsoft's sample does.
    fn go_on_screen(&mut self) -> Result<()> {
        let ex: IMFMediaEngineEx = self.engine.cast().context("IMFMediaEngineEx")?;
        // SAFETY: plain calls on a live engine.
        let handle = unsafe {
            ex.EnableWindowlessSwapchainMode(true)
                .context("EnableWindowlessSwapchainMode")?;
            self.on_screen = true;
            self.size_swap_chain();
            self.sized_at = self.engine.GetReadyState();
            self.resize_in = 16;
            ex.GetVideoSwapchainHandle()
                .context("GetVideoSwapchainHandle")?
        };
        let layer = self.layer.as_mut().ok_or(Error::Explained("no layer"))?;
        layer.attach(handle)?;
        layer.place(self.wanted)?;
        Ok(())
    }

    fn size_swap_chain(&self) {
        let Some(place) = self.wanted else { return };
        let area = RECT {
            left: 0,
            top: 0,
            right: place.width.max(1).cast_signed(),
            bottom: place.height.max(1).cast_signed(),
        };
        let result = self.engine.cast::<IMFMediaEngineEx>().and_then(|ex| {
            // SAFETY: plain call on a live engine; the pointers outlive it.
            unsafe { ex.UpdateVideoStream(None, Some(&raw const area), Some(&raw const BLACK)) }
        });
        if let Err(error) = result {
            tracing::warn!(%error, "UpdateVideoStream failed");
        }
    }

    pub fn set_volume(&self, volume: f64) -> Result<()> {
        // SAFETY: plain call on a live engine.
        unsafe { self.engine.SetVolume(volume.clamp(0.0, 1.0)) }.context("SetVolume")
    }

    /// The newest frame, if one has come since the last call. Call this about once per
    /// screen refresh: it is also what drives the engine's video clock.
    pub fn frame(&mut self) -> Result<Option<Picture>> {
        if self.on_screen || !self.ready() {
            return Ok(None);
        }
        let mut pts = 0i64;
        // SAFETY: a live engine and a valid out-pointer. Called through the vtable
        // because S_OK (a new frame) and S_FALSE (none yet) must be told apart.
        let fresh = unsafe {
            (Interface::vtable(&self.engine).OnVideoStreamTick)(
                Interface::as_raw(&self.engine),
                &raw mut pts,
            )
        };
        if fresh != S_OK {
            return Ok(None);
        }
        let (target, staging, width, height) = self.surfaces()?;
        let area = RECT {
            left: 0,
            top: 0,
            right: width.cast_signed(),
            bottom: height.cast_signed(),
        };
        let context = self.gpu.context();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures are ours and live. The mapped staging texture holds
        // `height` rows `RowPitch` apart, each at least `width * 4` bytes (checked), so the
        // slice covers only mapped memory; it is dropped before unmapping.
        unsafe {
            self.engine
                .TransferVideoFrame(&target, None, &raw const area, Some(&raw const BLACK))
                .context("TransferVideoFrame")?;
            context.CopyResource(&staging, &target);
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                .context("Map")?;
            let row = width as usize * 4;
            let pitch = mapped.RowPitch as usize;
            if pitch < row || mapped.pData.is_null() {
                context.Unmap(&staging, 0);
                return Err(Error::Explained(
                    "the video frame came back in an unexpected layout",
                ));
            }
            // Every row but the last is `pitch` long; the last is only `row` long, so the
            // mapping needn't extend past it.
            let rows = height as usize;
            let len = pitch * (rows - 1) + row;
            let bytes = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len);
            let mut rgba = Vec::with_capacity(row * rows);
            for y in 0..rows {
                let line = &bytes[y * pitch..y * pitch + row];
                for &[blue, green, red, _] in line.as_chunks::<4>().0 {
                    rgba.extend_from_slice(&[red, green, blue, 255]);
                }
            }
            context.Unmap(&staging, 0);
            Ok(Some(Picture {
                width,
                height,
                rgba,
            }))
        }
    }

    fn surfaces(&mut self) -> Result<(ID3D11Texture2D, ID3D11Texture2D, u32, u32)> {
        if let Some(surfaces) = &self.surfaces {
            return Ok(surfaces.clone());
        }
        let (mut native_width, mut native_height) = (0u32, 0u32);
        // SAFETY: valid out-pointers on a live engine.
        unsafe {
            self.engine
                .GetNativeVideoSize(Some(&raw mut native_width), Some(&raw mut native_height))
        }
        .context("GetNativeVideoSize")?;
        if native_width == 0 || native_height == 0 {
            return Err(Error::Explained("the clip has no picture size"));
        }
        let width = native_width.min(self.max_width) & !1;
        let height = (u64::from(native_height) * u64::from(width) / u64::from(native_width))
            .try_into()
            .unwrap_or(2u32)
            .max(2)
            & !1;
        let target = self.gpu.create_texture(
            width,
            height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET,
        )?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0.cast_unsigned(),
            MiscFlags: 0,
        };
        let mut staging = None;
        // SAFETY: valid descriptor and out slot; no initial data.
        unsafe {
            self.gpu
                .device()
                .CreateTexture2D(&raw const desc, None, Some(&raw mut staging))
        }
        .context("CreateTexture2D(staging)")?;
        let staging = filled(staging, "CreateTexture2D(staging)")?;
        let surfaces = (target, staging, width, height);
        self.surfaces = Some(surfaces.clone());
        Ok(surfaces)
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.layer = None;
        // The engine holds threads and the audio device until shut down.
        // SAFETY: plain call on a live engine, once, before it is released.
        if let Err(error) = unsafe { self.engine.Shutdown() } {
            tracing::warn!(%error, "media engine shutdown failed");
        }
    }
}

/// The callback the Media Engine requires. Feather asks the engine for its state instead
/// of listening for events, so this ignores them. A single static object, as with the
/// audio activation handler: nothing to free whenever Windows lets go of it.
mod notify {
    use std::ffi::c_void;

    use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER, S_OK};
    use windows::Win32::Media::MediaFoundation::{IMFMediaEngineNotify, IMFMediaEngineNotify_Vtbl};
    use windows::Win32::System::Com::IAgileObject;
    use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

    #[repr(C)]
    struct Notify {
        vtable: &'static IMFMediaEngineNotify_Vtbl,
    }

    static VTABLE: IMFMediaEngineNotify_Vtbl = IMFMediaEngineNotify_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: query_interface,
            AddRef: add_ref,
            Release: release,
        },
        EventNotify: event_notify,
    };
    static NOTIFY: Notify = Notify { vtable: &VTABLE };

    pub(super) fn object() -> IMFMediaEngineNotify {
        let raw: *const Notify = &raw const NOTIFY;
        // SAFETY: a static object laid out as a COM object whose reference counting does
        // nothing, so this value may be released any number of times.
        unsafe { IMFMediaEngineNotify::from_raw(raw.cast_mut().cast()) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if iid.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM passes a valid IID pointer; checked non-null.
        let iid = unsafe { &*iid };
        let known =
            *iid == IUnknown::IID || *iid == IMFMediaEngineNotify::IID || *iid == IAgileObject::IID;
        // SAFETY: `out` is valid for one pointer write; checked non-null.
        unsafe { *out = if known { this } else { std::ptr::null_mut() } };
        if known { S_OK } else { E_NOINTERFACE }
    }

    unsafe extern "system" fn add_ref(_this: *mut c_void) -> u32 {
        2
    }

    unsafe extern "system" fn release(_this: *mut c_void) -> u32 {
        1
    }

    unsafe extern "system" fn event_notify(
        _this: *mut c_void,
        _event: u32,
        _param1: usize,
        _param2: u32,
    ) -> HRESULT {
        S_OK
    }
}
