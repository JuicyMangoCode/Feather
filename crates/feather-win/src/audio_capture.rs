// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Audio capture through WASAPI: everything the PC plays, or the default microphone.
//!
//! "Everything the PC plays" is captured as process loopback in exclude mode: all audio
//! except Feather's own process tree, so its save sound never ends up in the next clip.
//! That needs Windows 10 build 20348 or later; elsewhere it falls back to plain loopback
//! of the default output device.
//!
//! Windows is asked to deliver 48 kHz 16-bit PCM in the track's channel count and to do any
//! conversion itself (`AUTOCONVERTPCM` with its default-quality resampler). If a device
//! refuses that, the device's own mix format is captured and converted in
//! `feather_core::audio` instead.

use std::sync::mpsc::sync_channel;
use std::time::Duration;

use feather_core::MediaTime;
use feather_core::audio::{ArrivalStamps, SampleFormat, TRACK_RATE};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, IAudioCaptureClient,
    IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemAlloc, CoTaskMemFree,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface};

use crate::clock::Clock;
use crate::error::{Context, Error, Result};

const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Shared-mode buffer the device fills between our polls: 200 ms, in 100 ns units.
const BUFFER_HNS: i64 = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioSource {
    Desktop,
    Microphone,
}

impl AudioSource {
    /// Channels of the encoded track: stereo for desktop audio, mono for a microphone.
    #[must_use]
    pub fn channels(self) -> usize {
        match self {
            Self::Desktop => 2,
            Self::Microphone => 1,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Microphone => "microphone",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputFormat {
    pub rate: u32,
    pub channels: usize,
    pub sample: SampleFormat,
    pub converted_by_windows: bool,
}

impl InputFormat {
    fn frame_bytes(&self) -> usize {
        self.channels * self.sample.bytes()
    }
}

#[derive(Debug)]
pub struct CapturedPacket<'a> {
    pub at: MediaTime,
    pub frames: u64,
    pub data: Option<&'a [u8]>,
}

#[derive(Debug)]
pub struct AudioCapture {
    source: AudioSource,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    input: InputFormat,
    /// Set for process loopback, which reports no capture time: packets are stamped on
    /// arrival instead.
    stamp_on_arrival: Option<(Clock, ArrivalStamps)>,
    /// The event a process-loopback client signals; we poll, so nothing waits on it.
    _event: Option<OwnedEvent>,
    /// The device this was opened on, when it was opened as "the default device".
    /// Process loopback follows no device and has none.
    device_id: Option<String>,
}

#[derive(Debug)]
struct OwnedEvent(HANDLE);

// SAFETY: an event handle is a process-wide kernel object reference, usable from any thread.
unsafe impl Send for OwnedEvent {}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: our own handle, closed exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl AudioCapture {
    /// Opens `source` and starts capturing: process loopback (excluding Feather) for
    /// desktop audio where Windows supports it, otherwise the current default device.
    pub fn open(source: AudioSource) -> Result<Self> {
        if source == AudioSource::Desktop
            && LOOPBACK_ALLOWED.load(std::sync::atomic::Ordering::Relaxed)
        {
            match process_loopback_guarded() {
                Some(Ok(capture)) => return Ok(capture),
                Some(Err(error)) => tracing::info!(
                    %error,
                    "process loopback unavailable; recording the output device instead \
                     (Feather's own sounds will be in clips)"
                ),
                None => {}
            }
        }
        Self::open_device(source)
    }

    fn open_process_loopback() -> Result<Self> {
        let source = AudioSource::Desktop;
        let client = activate_process_loopback()?;
        loopback_step("initialize");
        let wanted = track_format(source);
        // SAFETY: `wanted` is a complete WAVEFORMATEX that outlives the call. Process
        // loopback has no mix format of its own, so Windows converts to ours.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_HNS,
                0,
                &raw const wanted,
                None,
            )
        }
        .context("IAudioClient::Initialize (process loopback)")?;
        // Event-driven mode is what process loopback supports; we still poll, so the
        // event only needs to exist.
        loopback_step("event");
        // SAFETY: unnamed auto-reset event with default security.
        let event =
            OwnedEvent(unsafe { CreateEventW(None, false, false, None) }.context("CreateEventW")?);
        // SAFETY: initialised client; the event outlives it (both live in `Self`).
        unsafe { client.SetEventHandle(event.0) }.context("IAudioClient::SetEventHandle")?;
        loopback_step("service");
        // SAFETY: the client was initialised above.
        let capture: IAudioCaptureClient =
            unsafe { client.GetService() }.context("IAudioClient::GetService")?;
        loopback_step("start stream");
        // SAFETY: initialised client.
        unsafe { client.Start() }.context("IAudioClient::Start")?;
        tracing::info!("desktop audio: everything except Feather (process loopback)");
        Ok(Self {
            source,
            client,
            capture,
            input: InputFormat {
                rate: TRACK_RATE,
                channels: source.channels(),
                sample: SampleFormat::I16,
                converted_by_windows: true,
            },
            stamp_on_arrival: Some((Clock::new()?, ArrivalStamps::default())),
            _event: Some(event),
            device_id: None,
        })
    }

    /// Whether Windows' default device for this source is now a different one from the
    /// one open here. `false` when that can't be told (no devices at all, say): a device
    /// that really went away fails on its own and is reopened then.
    #[must_use]
    pub fn is_no_longer_default(&self) -> bool {
        let Some(mine) = &self.device_id else {
            return false;
        };
        default_device(self.source)
            .ok()
            .and_then(|device| device_id(&device))
            .is_some_and(|current| current != *mine)
    }

    fn open_device(source: AudioSource) -> Result<Self> {
        let device = default_device(source)?;
        let loopback = match source {
            AudioSource::Desktop => AUDCLNT_STREAMFLAGS_LOOPBACK,
            AudioSource::Microphone => 0,
        };

        let (client, input) = match open_converted(&device, source, loopback) {
            Ok(opened) => opened,
            Err(error) => {
                tracing::info!(
                    source = source.name(),
                    %error,
                    "device will not convert for us; capturing its own format"
                );
                open_native(&device, loopback)?
            }
        };
        // SAFETY: the client was initialised above.
        let capture: IAudioCaptureClient =
            unsafe { client.GetService() }.context("IAudioClient::GetService")?;
        // SAFETY: initialised client.
        unsafe { client.Start() }.context("IAudioClient::Start")?;
        Ok(Self {
            source,
            client,
            capture,
            input,
            stamp_on_arrival: None,
            _event: None,
            device_id: device_id(&device),
        })
    }

    #[must_use]
    pub fn input(&self) -> InputFormat {
        self.input
    }

    /// Hands every packet waiting in the device buffer to `each`, oldest first.
    ///
    /// An error (for example `AUDCLNT_E_DEVICE_INVALIDATED` when headphones are unplugged)
    /// means this capture is finished; open a new one.
    pub fn drain(&mut self, each: &mut dyn FnMut(CapturedPacket<'_>)) -> Result<()> {
        loop {
            // SAFETY: started capture client.
            let waiting =
                unsafe { self.capture.GetNextPacketSize() }.context("GetNextPacketSize")?;
            if waiting == 0 {
                return Ok(());
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0_u32;
            let mut flags = 0_u32;
            let mut qpc = 0_u64;
            // SAFETY: out pointers are valid locals; the buffer stays valid until the
            // matching ReleaseBuffer below.
            unsafe {
                self.capture.GetBuffer(
                    &raw mut data,
                    &raw mut frames,
                    &raw mut flags,
                    None,
                    Some(&raw mut qpc),
                )
            }
            .context("IAudioCaptureClient::GetBuffer")?;

            let silent =
                flags & AUDCLNT_BUFFERFLAGS_SILENT.0.cast_unsigned() != 0 || data.is_null();
            let bytes = frames as usize * self.input.frame_bytes();
            let samples = (!silent).then(|| {
                // SAFETY: GetBuffer returned `frames` frames of `frame_bytes` each at `data`,
                // valid until ReleaseBuffer.
                unsafe { std::slice::from_raw_parts(data, bytes) }
            });
            // The QPC position is reported in 100 ns units, the same timebase the video
            // clock uses. Process loopback reports none; see `ArrivalStamps`.
            let at = match &mut self.stamp_on_arrival {
                Some((clock, stamps)) if qpc == 0 => {
                    let nanos = u64::from(frames) * 1_000_000_000 / u64::from(self.input.rate);
                    stamps.stamp(clock.now(), Duration::from_nanos(nanos))
                }
                _ => MediaTime::from_hns(i64::try_from(qpc).unwrap_or(i64::MAX)),
            };
            each(CapturedPacket {
                at,
                frames: u64::from(frames),
                data: samples,
            });
            // SAFETY: releases exactly the frames obtained above.
            unsafe { self.capture.ReleaseBuffer(frames) }.context("ReleaseBuffer")?;
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        // SAFETY: started client; stopping twice or after invalidation is harmless.
        if let Err(error) = unsafe { self.client.Stop() } {
            tracing::debug!(source = self.source.name(), %error, "IAudioClient::Stop");
        }
    }
}

fn track_format(source: AudioSource) -> WAVEFORMATEX {
    let channels = u16::try_from(source.channels()).unwrap_or(2);
    let block = channels * 2;
    WAVEFORMATEX {
        wFormatTag: u16::try_from(WAVE_FORMAT_PCM).unwrap_or(1),
        nChannels: channels,
        nSamplesPerSec: TRACK_RATE,
        nAvgBytesPerSec: TRACK_RATE * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// The COM callback Windows uses to report an activated audio interface.
///
/// A single static object: Windows may hold and release it on its own threads for as long
/// as it likes, and nothing is ever freed. (With heap-allocated handlers, generated or
/// written by hand, activation corrupted the heap on a test laptop.) Counting its
/// `AddRef` and `Release` calls tells a probe whether Windows keeps them balanced.
mod activation {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::SyncSender;

    use parking_lot::Mutex;
    use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER, S_OK};
    use windows::Win32::Media::Audio::{
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Vtbl,
    };
    use windows::Win32::System::Com::IAgileObject;
    use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

    #[repr(C)]
    struct Handler {
        vtable: &'static IActivateAudioInterfaceCompletionHandler_Vtbl,
    }

    static VTABLE: IActivateAudioInterfaceCompletionHandler_Vtbl =
        IActivateAudioInterfaceCompletionHandler_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: query_interface,
                AddRef: add_ref,
                Release: release,
            },
            ActivateCompleted: activate_completed,
        };
    static HANDLER: Handler = Handler { vtable: &VTABLE };
    static WAITER: Mutex<Option<SyncSender<()>>> = Mutex::new(None);
    static ADDS: AtomicU32 = AtomicU32::new(0);
    static RELEASES: AtomicU32 = AtomicU32::new(0);

    /// The handler, set to signal `done`. One activation at a time (the caller serialises).
    pub(super) fn handler(done: SyncSender<()>) -> IActivateAudioInterfaceCompletionHandler {
        *WAITER.lock() = Some(done);
        ADDS.store(0, Ordering::Relaxed);
        RELEASES.store(0, Ordering::Relaxed);
        let raw: *const Handler = &raw const HANDLER;
        // SAFETY: a static object laid out as a COM object; its reference counting does
        // nothing, so the "reference" this value owns can be released any number of times.
        unsafe { IActivateAudioInterfaceCompletionHandler::from_raw(raw.cast_mut().cast()) }
    }

    /// `AddRef` and `Release` calls since [`handler`], including the one `Release` of our
    /// own interface value: balanced means one more release than adds.
    pub(super) fn counts() -> (u32, u32) {
        (
            ADDS.load(Ordering::Relaxed),
            RELEASES.load(Ordering::Relaxed),
        )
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
        let known = *iid == IUnknown::IID
            || *iid == IActivateAudioInterfaceCompletionHandler::IID
            || *iid == IAgileObject::IID;
        // SAFETY: `out` is valid for one pointer write; checked non-null.
        unsafe {
            if known {
                add_ref(this);
                *out = this;
            } else {
                *out = std::ptr::null_mut();
            }
        }
        if known { S_OK } else { E_NOINTERFACE }
    }

    unsafe extern "system" fn add_ref(_this: *mut c_void) -> u32 {
        ADDS.fetch_add(1, Ordering::Relaxed);
        2
    }

    unsafe extern "system" fn release(_this: *mut c_void) -> u32 {
        RELEASES.fetch_add(1, Ordering::Relaxed);
        1
    }

    unsafe extern "system" fn activate_completed(
        _this: *mut c_void,
        _operation: *mut c_void,
    ) -> HRESULT {
        if let Some(waiter) = WAITER.lock().as_ref() {
            let _ = waiter.try_send(());
        }
        S_OK
    }
}

fn default_device(source: AudioSource) -> Result<IMMDevice> {
    // SAFETY: standard COM activation of the system device enumerator.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .context("CoCreateInstance(MMDeviceEnumerator)")?;
    let flow = match source {
        AudioSource::Desktop => eRender,
        AudioSource::Microphone => eCapture,
    };
    // SAFETY: valid enumerator; plain enum arguments.
    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.context("GetDefaultAudioEndpoint")
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: valid device; the string returned is ours to free.
    let id = unsafe { device.GetId() }.ok()?;
    // SAFETY: a NUL-terminated string from GetId, freed once, right after it is copied.
    unsafe {
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0.cast_const().cast()));
        text
    }
}

static ACTIVATING: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Where a process-loopback start in progress is marked, so a crash inside it is noticed by
/// the next run. Unset means no marking.
static LOOPBACK_MARKER: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Marks process-loopback starts with a file in `dir`. If a previous run died while
/// starting it, desktop audio uses plain device loopback from then on (until the marker
/// is deleted), so a Windows or driver fault there cannot crash every recording.
pub fn guard_process_loopback(dir: &std::path::Path) {
    let _ = LOOPBACK_MARKER.set(dir.join("process-loopback-starting"));
}

/// Bumped whenever the process-loopback start changes, so a marker left by older code
/// does not keep newer code from trying.
const LOOPBACK_CODE: &str = "4";

/// Records how far a process-loopback start got, so a crash says where it happened: on
/// stdout in a probe child, in the marker file otherwise.
fn loopback_step(step: &str) {
    if PROBING.load(std::sync::atomic::Ordering::Relaxed) {
        use std::io::Write as _;
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{step}");
        let _ = out.flush();
        return;
    }
    if let Some(marker) = LOOPBACK_MARKER.get() {
        let _ = std::fs::write(marker, format!("{LOOPBACK_CODE} {step}"));
    }
}

/// Opens process loopback unless an earlier attempt by this code crashed the process
/// (`None`).
fn process_loopback_guarded() -> Option<Result<AudioCapture>> {
    let marker = LOOPBACK_MARKER.get();
    if let Some(marker) = marker
        && let Ok(left) = std::fs::read_to_string(marker)
    {
        let mut parts = left.splitn(2, ' ');
        let (code, step) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or("unknown"),
        );
        if code == LOOPBACK_CODE {
            tracing::warn!(
                marker = %marker.display(),
                step,
                "a previous run crashed while starting process loopback; recording the \
                 output device instead (delete the marker file to try again)"
            );
            return None;
        }
        tracing::warn!(
            step,
            "older code crashed while starting process loopback; trying the current code"
        );
    }
    loopback_step("start");
    let result = AudioCapture::open_process_loopback();
    if let Some(marker) = marker {
        let _ = std::fs::remove_file(marker);
    }
    Some(result)
}

fn activate_process_loopback() -> Result<IAudioClient> {
    let _one_at_a_time = ACTIVATING.lock();
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                // SAFETY: plain call.
                TargetProcessId: unsafe { GetCurrentProcessId() },
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // The parameters live on the COM heap, as a PROPVARIANT's blob normally does, and are
    // never freed here: if Windows treats the blob as its own and frees it, that is legal;
    // if not, a dozen bytes per start are left behind.
    let size = size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    // SAFETY: plain allocation; checked for null below.
    let data = unsafe { CoTaskMemAlloc(size) }.cast::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    if data.is_null() {
        return Err(Error::Windows {
            context: "CoTaskMemAlloc for the activation parameters",
            source: windows::core::Error::empty(),
        });
    }
    // SAFETY: `data` is a fresh allocation of the right size; COM memory is suitably
    // aligned for any type.
    unsafe { data.write(params) };
    let mut blob = PROPVARIANT::default();
    // SAFETY: writes the VT_BLOB variant of a zeroed PROPVARIANT pointing at `data`. The
    // PROPVARIANT itself is never passed to PropVariantClear.
    unsafe {
        let inner = &mut *blob.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: u32::try_from(size).unwrap_or(0),
            pBlobData: data.cast(),
        };
    }
    tracing::info!("desktop audio: activating process loopback");
    loopback_step("activate");
    let (done, finished) = sync_channel(1);
    let handler = activation::handler(done);
    // SAFETY: the device path is a static string, the IID matches the requested interface,
    // `blob` and the parameters it points to outlive the call, and `handler` is a live COM
    // object.
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const blob),
            &handler,
        )
    }
    .context("ActivateAudioInterfaceAsync (process loopback)")?;
    finished
        .recv_timeout(ACTIVATE_TIMEOUT)
        .map_err(|_| Error::Windows {
            context: "process loopback activation timed out",
            source: windows::core::Error::empty(),
        })?;
    let mut result = HRESULT(0);
    let mut activated: Option<IUnknown> = None;
    // SAFETY: the operation completed (the handler fired); both out pointers are valid.
    unsafe { operation.GetActivateResult(&raw mut result, &raw mut activated) }
        .context("GetActivateResult")?;
    result.ok().context("process loopback activation")?;
    tracing::info!("desktop audio: process loopback activated");
    loopback_step("activated");
    let activated = activated.ok_or(Error::Windows {
        context: "process loopback activation returned nothing",
        source: windows::core::Error::empty(),
    })?;
    let client: IAudioClient = activated
        .cast()
        .context("IAudioClient from process loopback")?;
    loopback_step("cast");
    // Released one at a time, in a known order, so a fault says which one.
    drop(activated);
    loopback_step("unknown released");
    drop(operation);
    loopback_step("operation released");
    drop(handler);
    let (adds, releases) = activation::counts();
    loopback_step(&format!(
        "handler released (Windows: {adds} AddRef, {releases} Release)"
    ));
    drop(finished);
    Ok(client)
}

/// Runs a process-loopback start and a short capture, printing each step to stdout. For
/// a child process: if Windows takes the process down here, the parent learns how far it
/// got without going down itself.
pub fn probe_process_loopback() -> Result<()> {
    PROBING.store(true, std::sync::atomic::Ordering::Relaxed);
    let _com = crate::com::ComApartment::init_mta()?;
    loopback_step("start");
    let mut capture = AudioCapture::open_process_loopback()?;
    std::thread::sleep(Duration::from_millis(300));
    let mut packets = 0u32;
    capture.drain(&mut |_| packets += 1)?;
    loopback_step(&format!("drained {packets} packets"));
    drop(capture);
    loopback_step("closed");
    Ok(())
}

/// Whether process loopback may be used: false once a probe or a run crashed in it.
static LOOPBACK_ALLOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_process_loopback_allowed(allowed: bool) {
    LOOPBACK_ALLOWED.store(allowed, std::sync::atomic::Ordering::Relaxed);
}

/// Whether this version of the process-loopback code already crashed here (a marker from
/// a run or a probe). Probing again would only crash again.
#[must_use]
pub fn process_loopback_known_bad() -> Option<String> {
    let marker = LOOPBACK_MARKER.get()?;
    let left = std::fs::read_to_string(marker).ok()?;
    let (code, step) = left.split_once(' ').unwrap_or((left.as_str(), "unknown"));
    (code == LOOPBACK_CODE).then(|| step.to_owned())
}

/// Forgets crashes of older code, once the current code has passed a probe.
pub fn clear_process_loopback_crash() {
    if let Some(marker) = LOOPBACK_MARKER.get() {
        let _ = std::fs::remove_file(marker);
    }
}

pub fn record_process_loopback_crash(step: &str) {
    if let Some(marker) = LOOPBACK_MARKER.get() {
        let _ = std::fs::write(marker, format!("{LOOPBACK_CODE} {step}"));
    }
}

/// Set in a probe child: steps go to stdout instead of the marker file.
static PROBING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn open_converted(
    device: &IMMDevice,
    source: AudioSource,
    loopback: u32,
) -> Result<(IAudioClient, InputFormat)> {
    let wanted = track_format(source);
    let client = activate(device)?;
    // SAFETY: `wanted` is a complete WAVEFORMATEX that outlives the call.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            loopback | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_HNS,
            0,
            &raw const wanted,
            None,
        )
    }
    .context("IAudioClient::Initialize (48 kHz 16-bit)")?;
    Ok((
        client,
        InputFormat {
            rate: TRACK_RATE,
            channels: source.channels(),
            sample: SampleFormat::I16,
            converted_by_windows: true,
        },
    ))
}

fn open_native(device: &IMMDevice, loopback: u32) -> Result<(IAudioClient, InputFormat)> {
    let client = activate(device)?;
    // SAFETY: valid client; the returned pointer is ours to free.
    let mix = unsafe { client.GetMixFormat() }.context("GetMixFormat")?;
    let parsed = parse_format(mix);
    // SAFETY: `mix` is the device's own format, valid until freed below.
    let initialised =
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, loopback, BUFFER_HNS, 0, mix, None) };
    // SAFETY: allocated by GetMixFormat with CoTaskMemAlloc; not used after this.
    unsafe { CoTaskMemFree(Some(mix.cast_const().cast())) };
    initialised.context("IAudioClient::Initialize (mix format)")?;
    Ok((client, parsed?))
}

fn activate(device: &IMMDevice) -> Result<IAudioClient> {
    // SAFETY: valid device; no activation parameters.
    unsafe { device.Activate(CLSCTX_ALL, None) }.context("IMMDevice::Activate(IAudioClient)")
}

fn parse_format(format: *const WAVEFORMATEX) -> Result<InputFormat> {
    // SAFETY: `format` comes from GetMixFormat and points at a WAVEFORMATEX; the struct is
    // packed, so it is read unaligned.
    let base = unsafe { format.read_unaligned() };
    let tag = u32::from(base.wFormatTag);
    let is_float = if tag == WAVE_FORMAT_EXTENSIBLE && base.cbSize >= 22 {
        // SAFETY: cbSize says the extensible tail is present.
        let extensible = unsafe { format.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
        let sub_format = extensible.SubFormat;
        sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    } else {
        tag == WAVE_FORMAT_IEEE_FLOAT
    };
    let sample = match (is_float, base.wBitsPerSample) {
        (true, 32) => SampleFormat::F32,
        (false, 16) => SampleFormat::I16,
        (false, 32) => SampleFormat::I32,
        _ => {
            return Err(Error::UnsupportedAudio {
                bits: base.wBitsPerSample,
                float: is_float,
            });
        }
    };
    Ok(InputFormat {
        rate: base.nSamplesPerSec,
        channels: usize::from(base.nChannels.max(1)),
        sample,
        converted_by_windows: false,
    })
}
