// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! AAC-LC encoding with the Media Foundation AAC encoder that ships with Windows.
//!
//! Audio is cheap to encode, so the synchronous software encoder runs on each capture
//! thread. Every AAC frame (1024 samples) is independently decodable, so every packet is a
//! "keyframe" as far as the ring buffer is concerned.

use std::mem::ManuallyDrop;

use feather_core::{EncodedPacket, MediaTime};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaType, IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFMediaType_Audio,
    MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
};

use crate::error::{Context, Error, Result, step};
use crate::media::{
    blob, copy_out, enumerate_transforms, hns_to_duration, output_sample, sample_with_bytes,
};

const AAC_LC_PROFILE_LEVEL: u32 = 0x29;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub rate: u32,
    pub channels: u32,
    pub bytes_per_second: u32,
    /// The encoder's `MF_MT_USER_DATA` (an `HEAACWAVEINFO` tail holding the
    /// `AudioSpecificConfig`), which the MP4 writer needs to describe the track.
    pub user_data: Vec<u8>,
}

#[derive(Debug)]
pub struct AacEncoder {
    activate: IMFActivate,
    transform: IMFTransform,
    format: AudioFormat,
    output_size: u32,
}

impl AacEncoder {
    pub fn new(rate: u32, channels: u32, bitrate_kbps: u32) -> Result<Self> {
        let activate = enumerate_transforms(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            (MFMediaType_Audio, MFAudioFormat_PCM),
            (MFMediaType_Audio, MFAudioFormat_AAC),
        )?
        .into_iter()
        .next()
        .ok_or(Error::NoAacEncoder)?;
        // SAFETY: creates the MFT; released by ShutdownObject in Drop.
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.context("AAC ActivateObject")?;

        let bytes_per_second = bitrate_kbps * 1000 / 8;
        let output = aac_type(rate, channels, bytes_per_second)?;
        let input = pcm_type(rate, channels)?;
        // The documented order is output first; some builds want input first. Try both.
        // SAFETY: valid transform and media types; stream 0.
        let set = unsafe {
            transform
                .SetOutputType(0, &output, 0)
                .and_then(|()| transform.SetInputType(0, &input, 0))
                .or_else(|_| {
                    transform.SetInputType(0, &input, 0)?;
                    transform.SetOutputType(0, &output, 0)
                })
        };
        set.context("AAC encoder media types")?;

        // SAFETY: valid transform, stream 0.
        let user_data = unsafe { transform.GetOutputCurrentType(0) }
            .ok()
            .and_then(|t| blob(&t, &MF_MT_USER_DATA))
            .unwrap_or_default();
        // SAFETY: as above.
        let info = unsafe { transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
        step("start AAC encoder", || {
            // SAFETY: valid transform; these notifications take no parameter.
            unsafe {
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            }
        })?;
        Ok(Self {
            activate,
            transform,
            format: AudioFormat {
                rate,
                channels,
                bytes_per_second,
                user_data,
            },
            output_size: info.cbSize.max(8 * 1024),
        })
    }

    #[must_use]
    pub fn format(&self) -> &AudioFormat {
        &self.format
    }

    /// Encodes interleaved samples whose first frame is presented at `pts`, appending any
    /// finished AAC frames to `out`.
    pub fn encode(
        &mut self,
        pcm: &[i16],
        pts: MediaTime,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let frames = pcm.len() as u64 / u64::from(self.format.channels.max(1));
        let duration_hns =
            i64::try_from(frames * 10_000_000 / u64::from(self.format.rate.max(1))).unwrap_or(0);
        let sample = sample_with_bytes(&bytes, pts.as_hns(), duration_hns)?;
        self.drain(out)?;
        // SAFETY: valid transform and sample; stream 0.
        match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(error) if error.code() == MF_E_NOTACCEPTING => {
                self.drain(out)?;
                // SAFETY: as above.
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .context("AAC ProcessInput")?;
            }
            Err(source) => return Err(source).context("AAC ProcessInput"),
        }
        self.drain(out)
    }

    fn drain(&mut self, out: &mut Vec<EncodedPacket>) -> Result<()> {
        loop {
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(output_sample(self.output_size)?)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0_u32;
            // SAFETY: one caller-provided output sample for stream 0.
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
                Err(source) => return Err(source).context("AAC ProcessOutput"),
            }
            let Some(sample) = sample else {
                continue;
            };
            // SAFETY: valid sample produced by the MFT.
            let pts = unsafe { sample.GetSampleTime() }.context("GetSampleTime")?;
            // SAFETY: as above.
            let duration = unsafe { sample.GetSampleDuration() }.unwrap_or(0);
            // SAFETY: as above.
            let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                .context("ConvertToContiguousBuffer")?;
            let data = copy_out(&buffer)?;
            if data.is_empty() {
                continue;
            }
            let pts = MediaTime::from_hns(pts);
            out.push(EncodedPacket {
                pts,
                dts: pts,
                duration: hns_to_duration(duration),
                keyframe: true,
                data,
            });
        }
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: valid transform; failures only mean it is already torn down.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        // SAFETY: valid activate that created this transform.
        if let Err(error) = unsafe { self.activate.ShutdownObject() } {
            tracing::debug!(%error, "AAC ShutdownObject");
        }
    }
}

/// The AAC media type for a track, as both the encoder output and the MP4 stream use it.
pub(crate) fn aac_type(rate: u32, channels: u32, bytes_per_second: u32) -> Result<IMFMediaType> {
    // SAFETY: creates a new media type owned by us.
    let media_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType")?;
    step("AAC media type", || {
        // SAFETY: setters on our own media type with constant GUIDs.
        unsafe {
            media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            media_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            media_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_second)?;
            media_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            media_type.SetUINT32(
                &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
                AAC_LC_PROFILE_LEVEL,
            )
        }
    })?;
    Ok(media_type)
}

fn pcm_type(rate: u32, channels: u32) -> Result<IMFMediaType> {
    // SAFETY: creates a new media type owned by us.
    let media_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType")?;
    let block = channels * 2;
    step("PCM media type", || {
        // SAFETY: setters on our own media type with constant GUIDs.
        unsafe {
            media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            media_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            media_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)?;
            media_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * block)
        }
    })?;
    Ok(media_type)
}
