// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Video encoding through Media Foundation transforms.
//!
//! NVIDIA, AMD and Intel each ship an asynchronous hardware MFT (NVENC, VCE/VCN, Quick
//! Sync). Driving the MFT directly, instead of through a sink writer, gives us the encoded
//! packets in memory, which is what a replay buffer needs. PCs without one record through
//! Windows' own software encoder instead; see [`crate::processor_encoder`].
//!
//! Settings are chosen for a replay buffer, not for streaming quality tricks:
//!
//! * constant bitrate, so memory use per second is predictable and the configured bitrate
//!   is the bitrate you get;
//! * no B-frames and low-latency mode, so every input produces exactly one output in order.
//!   That is what lets [`HardwareEncoder`] hand input textures back to the pacer as soon as
//!   their packet comes out;
//! * a fixed keyframe interval, which is also the granularity of buffer eviction.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use feather_core::bitstream;
use feather_core::{Codec, EncodedPacket, MediaTime};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFSample,
    IMFTransform, METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_MORE_TYPES, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NONE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFVideoFormat_NV12, eAVEncCommonRateControlMode_CBR,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use crate::d3d::Gpu;
use crate::error::{Context, Error, Result, filled, step};
use crate::media::{
    blob, codec_name, copy_out, duration_to_hns, enumerate_transforms, hns_to_duration,
    output_sample, pack, subtype, video_type,
};
use crate::processor_encoder::ProcessorEncoder;

const NEED_INPUT: u32 = METransformNeedInput.0.cast_unsigned();
const HAVE_OUTPUT: u32 = METransformHaveOutput.0.cast_unsigned();
const DRAIN_COMPLETE: u32 = METransformDrainComplete.0.cast_unsigned();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderSettings {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub gop_frames: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFormat {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub sequence_header: Vec<u8>,
}

#[derive(Debug)]
pub struct InputFrame {
    pub slot: usize,
    pub texture: ID3D11Texture2D,
    pub pts: MediaTime,
    pub duration: Duration,
    /// When the pacer produced the frame, to measure how long the encoder held it.
    pub created: Instant,
}

pub trait PacketSink {
    fn format(&mut self, format: StreamFormat);
    fn packet(&mut self, packet: EncodedPacket);
    /// The encoder no longer needs the texture of this pool slot. `held` is the time from
    /// the pacer producing the frame to this release (queue wait plus encode).
    fn release(&mut self, slot: usize, held: Duration);
}

#[derive(Debug)]
pub struct HardwareEncoder {
    activate: IMFActivate,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    settings: EncoderSettings,
    name: String,
    output_buffer_size: Option<u32>,
    format: Option<StreamFormat>,
    in_flight: InFlight,
}

impl HardwareEncoder {
    /// Finds and configures a hardware encoder on `gpu`'s adapter.
    ///
    /// Encoders from the same vendor as the device are tried first; on a hybrid laptop that
    /// keeps the encode on the GPU that already holds the frames.
    pub fn new(gpu: &Gpu, settings: EncoderSettings) -> Result<Self> {
        let mut candidates = enumerate(settings.codec)?;
        let vendor = gpu.adapter().vendor_id;
        candidates.sort_by_key(|activate| vendor_id(activate) != Some(vendor));

        let mut last_error = None;
        for activate in candidates {
            let name = friendly_name(&activate);
            match Self::configure(activate.clone(), gpu, settings, name.clone()) {
                Ok(encoder) => return Ok(encoder),
                Err(error) => {
                    tracing::warn!(encoder = %name, %error, "hardware encoder rejected");
                    // SAFETY: releases the object this activate created, if any.
                    if let Err(error) = unsafe { activate.ShutdownObject() } {
                        tracing::debug!(%error, "ShutdownObject");
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| Error::NoHardwareEncoder {
            codec: codec_name(settings.codec),
            adapter: gpu.adapter().name.clone(),
        }))
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    fn configure(
        activate: IMFActivate,
        gpu: &Gpu,
        settings: EncoderSettings,
        name: String,
    ) -> Result<Self> {
        let unsupported = |reason| Error::UnsupportedEncoder {
            name: name.clone(),
            reason,
        };

        // SAFETY: creates the MFT; the activate keeps it alive until ShutdownObject.
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.context("IMFActivate::ActivateObject")?;
        // SAFETY: valid transform; attribute reads and writes on its own store.
        let attributes = unsafe { transform.GetAttributes() }.context("GetAttributes")?;
        // SAFETY: as above.
        let is_async = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
        if !is_async {
            return Err(unsupported("not an asynchronous MFT"));
        }
        // SAFETY: as above. Async MFTs refuse to work until explicitly unlocked.
        unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
            .context("MF_TRANSFORM_ASYNC_UNLOCK")?;

        let mut token = 0_u32;
        let mut manager = None;
        // SAFETY: out pointers are valid locals.
        unsafe { MFCreateDXGIDeviceManager(&raw mut token, &raw mut manager) }
            .context("MFCreateDXGIDeviceManager")?;
        let manager: IMFDXGIDeviceManager = filled(manager, "MFCreateDXGIDeviceManager")?;
        // SAFETY: valid device and the token the manager just issued.
        unsafe { manager.ResetDevice(gpu.device(), token) }.context("ResetDevice")?;
        // SAFETY: the message parameter is the manager's interface pointer, which the MFT
        // AddRefs. We also keep our own reference in the returned struct.
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw().addr()) }
            .context("MFT_MESSAGE_SET_D3D_MANAGER")?;

        // Rate control goes in before the media types; some drivers only read it then.
        let codec_api = transform.cast::<ICodecAPI>().ok();
        let wanted = codec_settings(settings);
        match &codec_api {
            Some(api) => apply_codec_settings(api, &wanted),
            None => {
                tracing::warn!(encoder = %name, "no ICodecAPI; using driver rate control defaults");
            }
        }

        let output_type = video_type(
            subtype(settings.codec),
            settings.width,
            settings.height,
            settings.fps,
            Some(settings.bitrate_bps),
        )?;
        // SAFETY: valid transform and media type; stream 0 is the only stream.
        unsafe { transform.SetOutputType(0, &output_type, 0) }.context("SetOutputType")?;
        let input_type = nv12_input_type(&transform, settings)?;
        // SAFETY: as above.
        unsafe { transform.SetInputType(0, &input_type, 0) }.context("SetInputType (NV12)")?;

        // SAFETY: valid transform, stream 0.
        let info = unsafe { transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
        let provides_samples =
            info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0.cast_unsigned() != 0;
        let output_buffer_size = (!provides_samples).then(|| info.cbSize.max(1 << 20));

        if let Some(api) = &codec_api {
            confirm_codec_settings(api, &name, &wanted);
        }

        let events: IMFMediaEventGenerator = transform
            .cast()
            .map_err(|_| unsupported("no IMFMediaEventGenerator"))?;
        // SAFETY: valid transform; these notifications take no parameter.
        step("start streaming", || unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
        })?;

        Ok(Self {
            activate,
            transform,
            events,
            _manager: manager,
            settings,
            name,
            output_buffer_size,
            format: None,
            in_flight: VecDeque::new(),
        })
    }

    /// Encodes frames until `frames` is closed, then drains the encoder so every frame
    /// already submitted still reaches `sink`.
    ///
    /// Every slot received is handed back through [`PacketSink::release`], including on
    /// error.
    pub fn run(mut self, frames: &Receiver<InputFrame>, sink: &mut dyn PacketSink) -> Result<()> {
        let result = self.event_loop(frames, sink);
        for (_, slot, created) in self.in_flight.drain(..) {
            sink.release(slot, created.elapsed());
        }
        result
    }

    fn event_loop(
        &mut self,
        frames: &Receiver<InputFrame>,
        sink: &mut dyn PacketSink,
    ) -> Result<()> {
        let mut draining = false;
        loop {
            // SAFETY: blocking wait on the MFT's own event queue.
            let event = unsafe { self.events.GetEvent(MF_EVENT_FLAG_NONE) }.context("GetEvent")?;
            // SAFETY: valid event object.
            unsafe { event.GetStatus() }
                .and_then(windows::core::HRESULT::ok)
                .context("encoder event status")?;
            // SAFETY: as above.
            match unsafe { event.GetType() }.context("IMFMediaEvent::GetType")? {
                NEED_INPUT if !draining => {
                    if let Ok(frame) = frames.recv() {
                        self.feed(&frame, sink)?;
                    } else {
                        // The pacer stopped. Flush what the encoder still holds.
                        // SAFETY: valid transform; DRAIN takes no parameter.
                        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
                            .context("MFT_MESSAGE_COMMAND_DRAIN")?;
                        draining = true;
                    }
                }
                HAVE_OUTPUT => self.pull(sink)?,
                DRAIN_COMPLETE => return Ok(()),
                _ => {}
            }
        }
    }

    fn feed(&mut self, frame: &InputFrame, sink: &mut dyn PacketSink) -> Result<()> {
        let submitted = self.submit(frame);
        if submitted.is_ok() {
            self.in_flight
                .push_back((frame.pts, frame.slot, frame.created));
        } else {
            sink.release(frame.slot, frame.created.elapsed());
        }
        submitted
    }

    fn submit(&self, frame: &InputFrame) -> Result<()> {
        // SAFETY: the texture is a live NV12 texture on the device the MFT was given;
        // subresource 0; top-down.
        let buffer =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &frame.texture, 0, false) }
                .context("MFCreateDXGISurfaceBuffer")?;
        if let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>() {
            // SAFETY: valid buffer interfaces.
            if let Ok(length) = unsafe { buffer_2d.GetContiguousLength() } {
                // SAFETY: as above.
                unsafe { buffer.SetCurrentLength(length) }.context("SetCurrentLength")?;
            }
        }
        // SAFETY: new sample owned by us; the setters take plain values.
        let sample: IMFSample = unsafe { MFCreateSample() }.context("MFCreateSample")?;
        // SAFETY: valid sample and buffer.
        step("prepare input sample", || unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(frame.pts.as_hns())?;
            sample.SetSampleDuration(duration_to_hns(frame.duration))
        })?;
        // SAFETY: valid transform and sample; called only after METransformNeedInput.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("ProcessInput")
    }

    fn pull(&mut self, sink: &mut dyn PacketSink) -> Result<()> {
        let provided = match self.output_buffer_size {
            Some(size) => Some(output_sample(size)?),
            None => None,
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(provided),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0_u32;
        // SAFETY: one output buffer for stream 0, called after METransformHaveOutput.
        let result = unsafe {
            self.transform
                .ProcessOutput(0, &mut buffers, &raw mut status)
        };
        // Take ownership back of whatever the MFT left in the struct, so nothing leaks.
        let [buffer] = buffers;
        let sample = ManuallyDrop::into_inner(buffer.pSample);
        drop(ManuallyDrop::into_inner(buffer.pEvents));

        match result {
            Ok(()) => {}
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                return self.renegotiate_output();
            }
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(source) => return Err(source).context("ProcessOutput"),
        }
        let Some(sample) = sample else {
            return Ok(());
        };
        let packet = packet_from(&sample, self.settings)?;
        if self.format.is_none()
            && let Some(format) = stream_format(&self.transform, self.settings, &packet)
        {
            sink.format(format.clone());
            self.format = Some(format);
        }
        release_through(&mut self.in_flight, packet.pts, sink);
        sink.packet(packet);
        Ok(())
    }

    fn renegotiate_output(&mut self) -> Result<()> {
        renegotiate_output(&self.transform, &self.name)?;
        self.format = None;
        Ok(())
    }
}

/// Frames handed to an encoder and not yet out of it: `(pts, pool slot, created)`.
pub(crate) type InFlight = VecDeque<(MediaTime, usize, Instant)>;

/// Hands back the pool slots of every frame at or before `pts`. Without B-frames and in
/// low-latency mode output order is input order, so a packet at `pts` means every input up
/// to it has been consumed.
pub(crate) fn release_through(in_flight: &mut InFlight, pts: MediaTime, sink: &mut dyn PacketSink) {
    while let Some(&(at, slot, created)) = in_flight.front() {
        if at > pts {
            break;
        }
        in_flight.pop_front();
        sink.release(slot, created.elapsed());
    }
}

/// Accepts the first output type the encoder offers after it signalled a format change.
pub(crate) fn renegotiate_output(transform: &IMFTransform, name: &str) -> Result<()> {
    // SAFETY: valid transform, stream 0, first available type.
    let available =
        unsafe { transform.GetOutputAvailableType(0, 0) }.context("GetOutputAvailableType")?;
    // SAFETY: as above.
    unsafe { transform.SetOutputType(0, &available, 0) }.context("SetOutputType")?;
    tracing::warn!(encoder = %name, "encoder changed its output format mid-stream");
    Ok(())
}

pub(crate) fn packet_from(sample: &IMFSample, settings: EncoderSettings) -> Result<EncodedPacket> {
    // SAFETY: valid sample produced by the MFT.
    let pts = unsafe { sample.GetSampleTime() }.context("GetSampleTime")?;
    // SAFETY: as above.
    let duration = unsafe { sample.GetSampleDuration() }.map_or_else(
        |_| Duration::from_secs(1) / settings.fps.max(1),
        hns_to_duration,
    );
    // SAFETY: as above.
    let buffer =
        unsafe { sample.ConvertToContiguousBuffer() }.context("ConvertToContiguousBuffer")?;
    let data = copy_out(&buffer)?;
    // The bitstream is the authority on keyframes; the clean-point flag is only used for
    // a stream we cannot parse.
    let keyframe = if bitstream::nal_units(&data).next().is_some() {
        bitstream::is_keyframe(settings.codec, &data)
    } else {
        // SAFETY: valid sample attribute store.
        unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.is_ok_and(|v| v != 0)
    };
    let pts = MediaTime::from_hns(pts);
    Ok(EncodedPacket {
        pts,
        dts: pts,
        duration,
        keyframe,
        data,
    })
}

/// The stream description, once the parameter sets are known: from the output type if the
/// encoder put them there, otherwise from the first packet.
pub(crate) fn stream_format(
    transform: &IMFTransform,
    settings: EncoderSettings,
    first: &EncodedPacket,
) -> Option<StreamFormat> {
    // SAFETY: valid transform, stream 0.
    let header = unsafe { transform.GetOutputCurrentType(0) }
        .ok()
        .and_then(|t| blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| bitstream::parameter_sets(settings.codec, &first.data));
    if header.is_empty() {
        return None;
    }
    Some(StreamFormat {
        codec: settings.codec,
        width: settings.width,
        height: settings.height,
        fps: settings.fps,
        bitrate_bps: settings.bitrate_bps,
        sequence_header: header,
    })
}

impl Drop for HardwareEncoder {
    fn drop(&mut self) {
        // SAFETY: valid transform; these notifications take no parameter. Failures only
        // mean the MFT is already torn down.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        // Async MFTs hold an event queue that is only released by shutting the object down.
        // SAFETY: valid activate that created this transform.
        if let Err(error) = unsafe { self.activate.ShutdownObject() } {
            tracing::debug!(%error, "encoder ShutdownObject");
        }
    }
}

/// Names of the hardware encoders on this PC that take NV12 and produce `codec`. Cheap
/// enough to ask before every session, so a driver installed meanwhile is noticed.
pub fn hardware_encoders(codec: Codec) -> Result<Vec<String>> {
    Ok(enumerate(codec)?.iter().map(friendly_name).collect())
}

#[derive(Debug)]
pub enum VideoEncoder {
    Hardware(HardwareEncoder),
    Processor(ProcessorEncoder),
}

impl VideoEncoder {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Hardware(encoder) => encoder.name(),
            Self::Processor(encoder) => encoder.name(),
        }
    }

    pub fn run(self, frames: &Receiver<InputFrame>, sink: &mut dyn PacketSink) -> Result<()> {
        match self {
            Self::Hardware(encoder) => encoder.run(frames, sink),
            Self::Processor(encoder) => encoder.run(frames, sink),
        }
    }
}

fn enumerate(codec: Codec) -> Result<Vec<IMFActivate>> {
    enumerate_transforms(
        MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        (MFMediaType_Video, MFVideoFormat_NV12),
        (MFMediaType_Video, subtype(codec)),
    )
}

/// Picks the encoder's NV12 input type from the ones it offers, so driver-specific
/// attributes are kept, then pins size and rate.
pub(crate) fn nv12_input_type(
    transform: &IMFTransform,
    settings: EncoderSettings,
) -> Result<windows::Win32::Media::MediaFoundation::IMFMediaType> {
    for index in 0..u32::MAX {
        // SAFETY: valid transform, stream 0, enumerating by index.
        match unsafe { transform.GetInputAvailableType(0, index) } {
            Ok(candidate) => {
                // SAFETY: valid media type.
                let is_nv12 = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }
                    .is_ok_and(|g| g == MFVideoFormat_NV12);
                if is_nv12 {
                    // SAFETY: setters on a media type we now own.
                    step("NV12 input type", || unsafe {
                        candidate
                            .SetUINT64(&MF_MT_FRAME_SIZE, pack(settings.width, settings.height))?;
                        candidate.SetUINT64(&MF_MT_FRAME_RATE, pack(settings.fps, 1))
                    })?;
                    return Ok(candidate);
                }
            }
            Err(error) if error.code() == MF_E_NO_MORE_TYPES => break,
            Err(error) if error.code() == E_NOTIMPL => break,
            Err(source) => return Err(source).context("GetInputAvailableType"),
        }
    }
    video_type(
        MFVideoFormat_NV12,
        settings.width,
        settings.height,
        settings.fps,
        None,
    )
}

/// One encoder setting: a name for logs, the codec API key and the value.
pub(crate) type CodecSetting = (&'static str, GUID, VARIANT);

pub(crate) fn codec_settings(settings: EncoderSettings) -> Vec<CodecSetting> {
    vec![
        (
            "rate control CBR",
            CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0.cast_unsigned().into(),
        ),
        (
            "mean bitrate",
            CODECAPI_AVEncCommonMeanBitRate,
            settings.bitrate_bps.into(),
        ),
        (
            "GOP size",
            CODECAPI_AVEncMPVGOPSize,
            settings.gop_frames.into(),
        ),
        (
            "no B-frames",
            CODECAPI_AVEncMPVDefaultBPictureCount,
            0_u32.into(),
        ),
        ("low latency", CODECAPI_AVLowLatencyMode, true.into()),
    ]
}

pub(crate) fn apply_codec_settings(api: &ICodecAPI, wanted: &[CodecSetting]) {
    for (name, key, value) in wanted {
        // SAFETY: valid interface; key and value are valid for the call.
        if let Err(error) = unsafe { api.SetValue(key, value) } {
            if *key == CODECAPI_AVEncMPVDefaultBPictureCount {
                // Encoders without B-frame support (NVIDIA's HEVC MFT) refuse the setting
                // because there is nothing to turn off.
                tracing::debug!(%error, "encoder has no B-frame setting");
            } else {
                tracing::warn!(setting = *name, %error, "encoder refused a setting");
            }
        }
    }
}

/// Reads the settings back after the media types are set. Some drivers reset rate control
/// when the types change, so anything that drifted is applied once more, and what is in
/// effect in the end is logged. Drivers that cannot report a value are trusted.
pub(crate) fn confirm_codec_settings(api: &ICodecAPI, encoder: &str, wanted: &[CodecSetting]) {
    let read = |key: &GUID| -> Option<VARIANT> {
        // SAFETY: valid interface; key is valid for the call.
        unsafe { api.GetValue(key) }.ok()
    };
    let drifted: Vec<_> = wanted
        .iter()
        .filter(|(_, key, value)| read(key).is_some_and(|actual| actual != *value))
        .collect();
    for (name, key, value) in drifted {
        tracing::info!(
            setting = *name,
            "encoder dropped a setting; applying it again"
        );
        // SAFETY: as above.
        if let Err(error) = unsafe { api.SetValue(key, value) } {
            tracing::warn!(setting = *name, %error, "encoder refused a setting");
        }
    }
    let show = |key: &GUID| read(key).map_or_else(|| String::from("unreported"), |v| v.to_string());
    tracing::info!(
        encoder,
        rate_control = %show(&CODECAPI_AVEncCommonRateControlMode),
        mean_bitrate = %show(&CODECAPI_AVEncCommonMeanBitRate),
        gop = %show(&CODECAPI_AVEncMPVGOPSize),
        b_frames = %show(&CODECAPI_AVEncMPVDefaultBPictureCount),
        "encoder settings in effect"
    );
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut text = PWSTR::null();
    let mut length = 0_u32;
    // SAFETY: valid activate; out pointers are valid locals.
    if unsafe {
        activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &raw mut text, &raw mut length)
    }
    .is_err()
        || text.is_null()
    {
        return String::from("unnamed encoder");
    }
    // SAFETY: GetAllocatedString returned a NUL-terminated string.
    let name = unsafe { text.to_string() }.unwrap_or_else(|_| String::from("unnamed encoder"));
    // SAFETY: allocated by GetAllocatedString with CoTaskMemAlloc.
    unsafe { CoTaskMemFree(Some(text.0.cast_const().cast())) };
    name
}

fn vendor_id(activate: &IMFActivate) -> Option<u32> {
    let mut text = PWSTR::null();
    let mut length = 0_u32;
    // SAFETY: valid activate; out pointers are valid locals.
    unsafe {
        activate.GetAllocatedString(
            &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute,
            &raw mut text,
            &raw mut length,
        )
    }
    .ok()?;
    if text.is_null() {
        return None;
    }
    // SAFETY: GetAllocatedString returned a NUL-terminated string.
    let value = unsafe { text.to_string() }.ok();
    // SAFETY: allocated by GetAllocatedString with CoTaskMemAlloc.
    unsafe { CoTaskMemFree(Some(text.0.cast_const().cast())) };
    parse_vendor(&value?)
}

fn parse_vendor(text: &str) -> Option<u32> {
    let hex = text.trim().strip_prefix("VEN_")?;
    u32::from_str_radix(hex.get(..4)?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::parse_vendor;

    #[test]
    fn parses_vendor_ids() {
        assert_eq!(parse_vendor("VEN_10DE"), Some(0x10de));
        assert_eq!(parse_vendor("VEN_1002"), Some(0x1002));
        assert_eq!(parse_vendor("garbage"), None);
    }
}
