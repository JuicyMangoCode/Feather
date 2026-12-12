// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! H.264 encoding on the processor, for PCs whose graphics can't encode.
//!
//! This is Microsoft's H.264 encoder, which comes with Windows (with the Media Feature Pack
//! on N editions), so Feather needs no codec of its own. It is created by class id rather
//! than found by enumeration, so a codec pack that registered something else can't be
//! picked by accident.
//!
//! Frames still get their colour conversion and scaling on the graphics card, as on the
//! hardware path; that block is present even where encoding isn't. Each converted NV12
//! frame is then copied to a staging texture, read into system memory and handed to the
//! encoder. The encoder is synchronous: every call does its work before returning, so the
//! loop is feed one frame, collect what came out, repeat.
//!
//! Tuned for a weak machine that also runs a game: fastest quality-versus-speed setting,
//! half the processor's threads, and the same replay-buffer rules as the hardware encoder
//! (constant bitrate, no B-frames, low latency, fixed keyframe interval).

use std::mem::ManuallyDrop;

use crossbeam_channel::Receiver;
use feather_core::Codec;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncNumWorkerThreads,
    ICodecAPI, IMFSample, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_MPEG2_PROFILE, MFCreateMemoryBuffer, MFCreateSample,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, eAVEncH264VProfile_High,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use crate::d3d::Gpu;
use crate::encoder::{
    CodecSetting, EncoderSettings, InFlight, InputFrame, PacketSink, StreamFormat,
    apply_codec_settings, codec_settings, confirm_codec_settings, nv12_input_type, packet_from,
    release_through, renegotiate_output, stream_format,
};
use crate::error::{Context, Error, Result, filled, step};
use crate::media::{duration_to_hns, output_sample, subtype, video_type};

const NAME: &str = "Microsoft H.264 encoder (processor)";

#[derive(Debug)]
pub struct ProcessorEncoder {
    transform: IMFTransform,
    gpu: Gpu,
    staging: ID3D11Texture2D,
    settings: EncoderSettings,
    output_buffer_size: u32,
    format: Option<StreamFormat>,
    in_flight: InFlight,
}

impl ProcessorEncoder {
    /// Creates Windows' H.264 encoder for `settings`. Other codecs are refused: Windows
    /// ships no software HEVC encoder, so the recorder asks for H.264 here.
    pub fn new(gpu: &Gpu, settings: EncoderSettings) -> Result<Self> {
        if settings.codec != Codec::H264 {
            return Err(Error::UnsupportedEncoder {
                name: NAME.into(),
                reason: "only H.264 can be encoded on the processor",
            });
        }
        // SAFETY: plain in-process COM creation on a thread with COM initialised.
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                .context("create the Windows H.264 encoder")?;

        // As on the hardware path, rate control goes in before the media types.
        let codec_api = transform.cast::<ICodecAPI>().ok();
        let wanted = processor_settings(settings);
        if let Some(api) = &codec_api {
            apply_codec_settings(api, &wanted);
        } else {
            tracing::warn!("Windows H.264 encoder has no ICodecAPI; using its defaults");
        }

        let output_type = video_type(
            subtype(settings.codec),
            settings.width,
            settings.height,
            settings.fps,
            Some(settings.bitrate_bps),
        )?;
        // High profile: the encoder defaults to Baseline, which wastes bits for no reason
        // on anything that plays MP4.
        // SAFETY: setter on a media type we own.
        unsafe {
            output_type.SetUINT32(
                &MF_MT_MPEG2_PROFILE,
                eAVEncH264VProfile_High.0.cast_unsigned(),
            )
        }
        .context("H.264 profile")?;
        // SAFETY: valid transform and media type; stream 0 is the only stream.
        unsafe { transform.SetOutputType(0, &output_type, 0) }.context("SetOutputType")?;
        let input_type = nv12_input_type(&transform, settings)?;
        // SAFETY: as above.
        unsafe { transform.SetInputType(0, &input_type, 0) }.context("SetInputType (NV12)")?;

        // SAFETY: valid transform, stream 0.
        let info = unsafe { transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
        let output_buffer_size = info
            .cbSize
            .max(settings.width.saturating_mul(settings.height))
            .max(1 << 20);

        if let Some(api) = &codec_api {
            confirm_codec_settings(api, NAME, &wanted);
        }
        // SAFETY: valid transform; these notifications take no parameter.
        step("start streaming", || unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
        })?;

        let staging = gpu.create_staging(settings.width, settings.height, DXGI_FORMAT_NV12)?;
        tracing::info!(
            width = settings.width,
            height = settings.height,
            fps = settings.fps,
            bitrate = settings.bitrate_bps,
            "encoding on the processor"
        );
        Ok(Self {
            transform,
            gpu: gpu.clone(),
            staging,
            settings,
            output_buffer_size,
            format: None,
            in_flight: InFlight::new(),
        })
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        NAME
    }

    /// Encodes frames until `frames` is closed, then drains the encoder so every frame
    /// already submitted still reaches `sink`.
    ///
    /// Every slot received is handed back through [`PacketSink::release`], including on
    /// error.
    pub fn run(mut self, frames: &Receiver<InputFrame>, sink: &mut dyn PacketSink) -> Result<()> {
        let result = self.encode_all(frames, sink);
        for (_, slot, created) in self.in_flight.drain(..) {
            sink.release(slot, created.elapsed());
        }
        result
    }

    fn encode_all(
        &mut self,
        frames: &Receiver<InputFrame>,
        sink: &mut dyn PacketSink,
    ) -> Result<()> {
        for frame in frames {
            let sample = match self.read_back(&frame) {
                Ok(sample) => sample,
                Err(error) => {
                    sink.release(frame.slot, frame.created.elapsed());
                    return Err(error);
                }
            };
            self.in_flight
                .push_back((frame.pts, frame.slot, frame.created));
            self.submit(&sample, sink)?;
            self.collect(sink)?;
        }
        // The pacer stopped. Flush what the encoder still holds.
        // SAFETY: valid transform; DRAIN takes no parameter.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }
            .context("MFT_MESSAGE_COMMAND_DRAIN")?;
        self.collect(sink)
    }

    /// Copies a converted frame out of video memory into a sample the encoder can read.
    fn read_back(&self, frame: &InputFrame) -> Result<IMFSample> {
        let (width, height) = (self.settings.width as usize, self.settings.height as usize);
        let context = self.gpu.context();
        // SAFETY: both textures are NV12 of the same size on this device; the context is
        // multithread protected.
        unsafe { context.CopyResource(&self.staging, &frame.texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: CPU-readable staging texture, subresource 0. Waits for the copy.
        unsafe { context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped)) }
            .context("map the frame for reading")?;
        let copied = fill_sample(&mapped, width, height, frame);
        // SAFETY: balanced with the successful Map above.
        unsafe { context.Unmap(&self.staging, 0) };
        copied
    }

    fn submit(&mut self, sample: &IMFSample, sink: &mut dyn PacketSink) -> Result<()> {
        // SAFETY: valid transform and sample.
        match unsafe { self.transform.ProcessInput(0, sample, 0) } {
            Ok(()) => Ok(()),
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                self.collect(sink)?;
                // SAFETY: as above.
                unsafe { self.transform.ProcessInput(0, sample, 0) }.context("ProcessInput")
            }
            Err(source) => Err(source).context("ProcessInput"),
        }
    }

    fn collect(&mut self, sink: &mut dyn PacketSink) -> Result<()> {
        loop {
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(output_sample(self.output_buffer_size)?)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0_u32;
            // SAFETY: one output buffer for stream 0 with a sample we allocated.
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, &mut buffers, &raw mut status)
            };
            let [buffer] = buffers;
            let sample = ManuallyDrop::into_inner(buffer.pSample);
            drop(ManuallyDrop::into_inner(buffer.pEvents));
            match result {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    renegotiate_output(&self.transform, NAME)?;
                    self.format = None;
                    continue;
                }
                Err(source) => return Err(source).context("ProcessOutput"),
            }
            let sample = filled(sample, "ProcessOutput (sample)")?;
            let packet = packet_from(&sample, self.settings)?;
            if packet.data.is_empty() {
                continue;
            }
            if self.format.is_none()
                && let Some(format) = stream_format(&self.transform, self.settings, &packet)
            {
                sink.format(format.clone());
                self.format = Some(format);
            }
            release_through(&mut self.in_flight, packet.pts, sink);
            sink.packet(packet);
        }
    }
}

impl Drop for ProcessorEncoder {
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
    }
}

/// Copies a mapped NV12 frame into a new input sample, rows packed without padding.
fn fill_sample(
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    width: usize,
    height: usize,
    frame: &InputFrame,
) -> Result<IMFSample> {
    let pitch = mapped.RowPitch as usize;
    let size = width * height * 3 / 2;
    let length = u32::try_from(size).map_err(|_| Error::Explained("frame too large"))?;
    // SAFETY: new buffer owned by us.
    let buffer = unsafe { MFCreateMemoryBuffer(length) }.context("MFCreateMemoryBuffer")?;
    let mut data = std::ptr::null_mut();
    let mut capacity = 0_u32;
    // SAFETY: out pointers are valid locals.
    unsafe { buffer.Lock(&raw mut data, Some(&raw mut capacity), None) }
        .context("IMFMediaBuffer::Lock")?;
    if data.is_null() || (capacity as usize) < size || mapped.pData.is_null() {
        // SAFETY: balanced with the successful Lock above.
        let _ = unsafe { buffer.Unlock() };
        return Err(Error::Explained("frame buffer smaller than a frame"));
    }
    // SAFETY: Lock gave `capacity` >= `size` writable bytes. Map gave a luma plane of
    // `height` rows of `pitch` bytes followed by an interleaved chroma plane of
    // `height / 2` rows, and `width` <= `pitch`. The two regions don't overlap.
    unsafe {
        let source = mapped.pData.cast::<u8>().cast_const();
        let rows = height + height / 2;
        for row in 0..rows {
            std::ptr::copy_nonoverlapping(source.add(row * pitch), data.add(row * width), width);
        }
    }
    // SAFETY: balanced with the successful Lock above; the length is what was written.
    step("finish frame buffer", || unsafe {
        buffer.SetCurrentLength(length)?;
        buffer.Unlock()
    })?;
    // SAFETY: new sample owned by us; the setters take plain values.
    let sample: IMFSample = unsafe { MFCreateSample() }.context("MFCreateSample")?;
    // SAFETY: valid sample and buffer.
    step("prepare input sample", || unsafe {
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(frame.pts.as_hns())?;
        sample.SetSampleDuration(duration_to_hns(frame.duration))
    })?;
    Ok(sample)
}

fn processor_settings(settings: EncoderSettings) -> Vec<CodecSetting> {
    let mut wanted = codec_settings(settings);
    wanted.push((
        "fastest quality-versus-speed",
        CODECAPI_AVEncCommonQualityVsSpeed,
        0_u32.into(),
    ));
    wanted.push((
        "worker threads",
        CODECAPI_AVEncNumWorkerThreads,
        worker_threads().into(),
    ));
    wanted
}

/// Half the processor's threads, at least two: the game needs the rest more.
fn worker_threads() -> u32 {
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    u32::try_from(threads / 2).unwrap_or(u32::MAX).max(2)
}

#[cfg(test)]
mod tests {
    use super::worker_threads;

    #[test]
    fn leaves_threads_for_the_game() {
        assert!(worker_threads() >= 2);
    }
}
