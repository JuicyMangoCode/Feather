// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Media Foundation helpers shared by the encoders: media types, samples and finding
//! encoder transforms.

use std::time::Duration;

use bytes::Bytes;
use feather_core::Codec;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_16_235, MFT_ENUM_FLAG,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::GUID;

use crate::error::{Context, Result, step};

pub(crate) fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
    }
}

pub(crate) fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
    }
}

pub(crate) fn pack(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

/// A progressive video media type with the given subtype, size and frame rate.
pub(crate) fn video_type(
    subtype: GUID,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: Option<u32>,
) -> Result<IMFMediaType> {
    // SAFETY: creates a new empty attribute store owned by us.
    let media_type = unsafe { MFCreateMediaType() }.context("MFCreateMediaType")?;
    // SAFETY: setters on a valid attribute store; GUID references point at constants.
    step("IMFMediaType setters", || unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, &raw const subtype)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        media_type.SetUINT32(
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0.cast_unsigned(),
        )?;
        // The converter produces BT.709 limited range. Saying so lets the encoder write it
        // into the bitstream, so players do not have to guess.
        media_type.SetUINT32(
            &MF_MT_VIDEO_PRIMARIES,
            MFVideoPrimaries_BT709.0.cast_unsigned(),
        )?;
        media_type.SetUINT32(
            &MF_MT_TRANSFER_FUNCTION,
            MFVideoTransFunc_709.0.cast_unsigned(),
        )?;
        media_type.SetUINT32(
            &MF_MT_YUV_MATRIX,
            MFVideoTransferMatrix_BT709.0.cast_unsigned(),
        )?;
        media_type.SetUINT32(
            &MF_MT_VIDEO_NOMINAL_RANGE,
            MFNominalRange_16_235.0.cast_unsigned(),
        )?;
        if let Some(bitrate) = bitrate_bps {
            media_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        }
        Ok(())
    })?;
    Ok(media_type)
}

pub(crate) fn blob(attributes: &IMFAttributes, key: &GUID) -> Option<Vec<u8>> {
    // SAFETY: `key` is a valid GUID reference for the call.
    let size = unsafe { attributes.GetBlobSize(key) }.ok()?;
    let mut data = vec![0; usize::try_from(size).ok()?];
    // SAFETY: `data` is exactly `size` bytes, as GetBlob requires.
    unsafe { attributes.GetBlob(key, &mut data, None) }.ok()?;
    Some(data)
}

pub(crate) fn copy_out(buffer: &IMFMediaBuffer) -> Result<Bytes> {
    let mut data = std::ptr::null_mut();
    let mut length = 0_u32;
    // SAFETY: out pointers are valid locals.
    unsafe { buffer.Lock(&raw mut data, None, Some(&raw mut length)) }
        .context("IMFMediaBuffer::Lock")?;
    let bytes = if data.is_null() || length == 0 {
        Bytes::new()
    } else {
        // SAFETY: Lock succeeded, so `data` points at `length` readable bytes that stay
        // valid until Unlock below.
        Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(data, length as usize) })
    };
    // SAFETY: balanced with the successful Lock above.
    unsafe { buffer.Unlock() }.context("IMFMediaBuffer::Unlock")?;
    Ok(bytes)
}

/// Media Foundation time (100 ns units) to a duration. Negative values become zero.
pub(crate) fn hns_to_duration(hns: i64) -> Duration {
    Duration::from_nanos(u64::try_from(hns).unwrap_or(0).saturating_mul(100))
}

pub(crate) fn duration_to_hns(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX)
}

/// Lists Media Foundation transforms in `category` converting `input` to `output`, each a
/// `(major type, subtype)` pair. The caller owns the returned activation objects.
pub(crate) fn enumerate_transforms(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: (GUID, GUID),
    output: (GUID, GUID),
) -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: input.0,
        guidSubtype: input.1,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: output.0,
        guidSubtype: output.1,
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0_u32;
    // SAFETY: the type infos outlive the call; out pointers are valid locals.
    unsafe {
        MFTEnumEx(
            category,
            flags,
            Some(&raw const input),
            Some(&raw const output),
            &raw mut array,
            &raw mut count,
        )
    }
    .context("MFTEnumEx")?;
    if array.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: MFTEnumEx returned `count` initialised entries at `array`. Taking each Option
    // moves its reference into the Vec, leaving None behind, so freeing the array with
    // CoTaskMemFree afterwards (as the API requires) drops nothing twice.
    let activates = unsafe { std::slice::from_raw_parts_mut(array, count as usize) }
        .iter_mut()
        .filter_map(Option::take)
        .collect();
    // SAFETY: the array was allocated by MFTEnumEx with CoTaskMemAlloc.
    unsafe { CoTaskMemFree(Some(array.cast_const().cast())) };
    Ok(activates)
}

/// A sample with one empty memory buffer of `size` bytes, for transforms that expect the
/// caller to provide output samples.
pub(crate) fn output_sample(size: u32) -> Result<IMFSample> {
    step("allocate output sample", || {
        // SAFETY: new objects owned by us.
        unsafe {
            let sample = MFCreateSample()?;
            let buffer = MFCreateMemoryBuffer(size)?;
            sample.AddBuffer(&buffer)?;
            Ok(sample)
        }
    })
}

pub(crate) fn sample_with_bytes(data: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    let length = u32::try_from(data.len()).unwrap_or(u32::MAX);
    // SAFETY: new buffer owned by us.
    let buffer = unsafe { MFCreateMemoryBuffer(length.max(1)) }.context("MFCreateMemoryBuffer")?;
    let mut target = std::ptr::null_mut();
    let mut capacity = 0_u32;
    // SAFETY: valid buffer; out pointers are valid locals.
    unsafe { buffer.Lock(&raw mut target, Some(&raw mut capacity), None) }
        .context("IMFMediaBuffer::Lock")?;
    let copy = data.len().min(capacity as usize);
    // SAFETY: Lock gave `capacity` writable bytes at `target`; we copy at most that many from
    // a separate allocation, so the ranges cannot overlap.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), target, copy) };
    step("fill sample", || {
        // SAFETY: balanced with the Lock above; `copy` fits in u32 because capacity does.
        unsafe {
            buffer.Unlock()?;
            buffer.SetCurrentLength(u32::try_from(copy).unwrap_or(capacity))?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            Ok(sample)
        }
    })
}
