// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Clip thumbnails: one decoded frame, scaled down and kept as a small JPEG.
//!
//! The frame comes from the middle of the clip through a Media Foundation source reader
//! (which handles any H.264 or HEVC file Windows can play, hardware decoded where it can),
//! and the scaling and JPEG work is done by WIC. Both ship with Windows, so this adds no
//! dependencies. The UI loads the JPEGs back through WIC too, since the UI toolkit is
//! built without image decoders.

use std::path::Path;
use std::time::Duration;

use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
    GUID_WICPixelFormat32bppBGR, GUID_WICPixelFormat32bppRGBA, IWICBitmapFrameEncode,
    IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapEncoderNoCache,
    WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSample, IMFSourceReader, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_PD_DURATION, MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_ENDOFSTREAM, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFVideoArea, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows::core::{GUID, HSTRING, Interface};

use crate::com::{ComApartment, MediaFoundation};
use crate::error::{Context, Error, Result};

#[derive(Debug)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Makes and loads thumbnails on the thread that created it.
///
/// Holds COM and Media Foundation for its lifetime, so create one per worker thread and
/// reuse it for a batch rather than one per clip.
#[derive(Debug)]
pub struct Thumbnailer {
    factory: IWICImagingFactory,
    _media: MediaFoundation,
    _com: ComApartment,
}

impl Thumbnailer {
    pub fn new() -> Result<Self> {
        let com = ComApartment::init_mta()?;
        let media = MediaFoundation::start()?;
        // SAFETY: COM is initialised on this thread; the CLSID and interface match.
        let factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .context("CoCreateInstance(WICImagingFactory)")?;
        Ok(Self {
            factory,
            _media: media,
            _com: com,
        })
    }

    /// Writes a `width`-wide JPEG of a frame from the middle of `clip` to `out`. The file
    /// is written beside `out` first and renamed into place, so a half-written thumbnail
    /// never shows up.
    pub fn make(&self, clip: &Path, out: &Path, width: u32) -> Result<()> {
        let frame = frame_at(clip, Moment::Middle)?;
        let partial = out.with_extension("part");
        let written = self.write_jpeg(&frame, width, &partial);
        if written.is_err() {
            // Best effort: a stray partial is ignored by `feather_core::thumbs::stale`
            // anyway, and replaced on the next try.
            let _ = std::fs::remove_file(&partial);
            return written;
        }
        std::fs::rename(&partial, out)?;
        Ok(())
    }

    /// Loads a thumbnail (or any image WIC can read) as RGBA, scaled to `width` pixels
    /// wide when it's wider, so a long list doesn't hold full-size pictures in memory.
    pub fn load(&self, path: &Path, width: u32) -> Result<Picture> {
        // SAFETY: the path is a valid wide string for the call; the decoder and frame are
        // owned COM objects.
        let frame = unsafe {
            self.factory
                .CreateDecoderFromFilename(
                    &HSTRING::from(path),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .context("CreateDecoderFromFilename")?
                .GetFrame(0)
                .context("IWICBitmapDecoder::GetFrame")?
        };
        let (mut full_width, mut full_height) = (0, 0);
        // SAFETY: both out-pointers are valid for writes.
        unsafe { frame.GetSize(&raw mut full_width, &raw mut full_height) }.context("GetSize")?;
        let source: IWICBitmapSource = frame.cast().context("IWICBitmapSource")?;
        let source = if full_width > width {
            // SAFETY: the scaler is created here and reads from a live source.
            unsafe {
                let scaler = self
                    .factory
                    .CreateBitmapScaler()
                    .context("CreateBitmapScaler")?;
                scaler
                    .Initialize(
                        &source,
                        width,
                        scaled_height(full_width, full_height, width),
                        WICBitmapInterpolationModeHighQualityCubic,
                    )
                    .context("IWICBitmapScaler::Initialize")?;
                scaler.cast().context("IWICBitmapSource")?
            }
        } else {
            source
        };
        // SAFETY: `source` is a live bitmap source.
        unsafe { self.pixels(&source) }
    }

    /// The frame shown at `at` in `clip`, `width` pixels wide, as RGBA. Decodes from the
    /// keyframe before it, so it's exact but costs up to one keyframe interval of decoding.
    pub fn still(&self, clip: &Path, at: Duration, width: u32) -> Result<Picture> {
        let frame = frame_at(clip, Moment::At(at))?;
        // SAFETY: `scaled` returns a live source.
        unsafe { self.pixels(&self.scaled(&frame, width)?) }
    }

    /// `count` frames spread evenly across `clip` (which is `length` long), `width` pixels
    /// wide, for a frame strip. The file is opened once, and each picture is the keyframe
    /// nearest before its spot: one decoded frame each, and the index read only once, which
    /// matters for long recordings.
    pub fn strip(
        &self,
        clip: &Path,
        length: Duration,
        count: u32,
        width: u32,
    ) -> Result<Vec<Picture>> {
        let reader = open_reader(clip)?;
        let mut pictures = Vec::new();
        for index in 0..count {
            let at = length.mul_f64((f64::from(index) + 0.5) / f64::from(count));
            reader.seek(hns(at));
            let frame = reader.frame(None)?;
            // SAFETY: `scaled` returns a live source.
            pictures.push(unsafe { self.pixels(&self.scaled(&frame, width)?) }?);
        }
        Ok(pictures)
    }

    /// # Safety
    /// `source` must be a live bitmap source.
    unsafe fn pixels(&self, source: &IWICBitmapSource) -> Result<Picture> {
        // SAFETY: as documented.
        let rgba = unsafe { self.convert(source, &GUID_WICPixelFormat32bppRGBA) }?;
        let (mut width, mut height) = (0, 0);
        // SAFETY: both out-pointers are valid for writes.
        unsafe { rgba.GetSize(&raw mut width, &raw mut height) }.context("GetSize")?;
        let stride = width
            .checked_mul(4)
            .ok_or(Error::Explained("picture too large"))?;
        let mut pixels = vec![0; stride as usize * height as usize];
        // SAFETY: null rectangle means the whole picture; the buffer holds exactly
        // `stride * height` bytes.
        unsafe { rgba.CopyPixels(std::ptr::null(), stride, &mut pixels) }.context("CopyPixels")?;
        Ok(Picture {
            width,
            height,
            rgba: pixels,
        })
    }

    fn scaled(&self, frame: &Frame, width: u32) -> Result<IWICBitmapSource> {
        let height = scaled_height(frame.width, frame.height, width);
        // SAFETY: the objects are created here; `frame.bgrx` holds `stride * height`
        // bytes, which `CreateBitmapFromMemory` copies.
        unsafe {
            let bitmap = self
                .factory
                .CreateBitmapFromMemory(
                    frame.width,
                    frame.height,
                    &GUID_WICPixelFormat32bppBGR,
                    frame.stride,
                    &frame.bgrx,
                )
                .context("CreateBitmapFromMemory")?;
            let scaler = self
                .factory
                .CreateBitmapScaler()
                .context("CreateBitmapScaler")?;
            scaler
                .Initialize(
                    &bitmap,
                    width,
                    height,
                    WICBitmapInterpolationModeHighQualityCubic,
                )
                .context("IWICBitmapScaler::Initialize")?;
            scaler.cast().context("IWICBitmapSource")
        }
    }

    fn write_jpeg(&self, frame: &Frame, width: u32, path: &Path) -> Result<()> {
        let height = scaled_height(frame.width, frame.height, width);
        let scaled = self.scaled(frame, width)?;
        // SAFETY: every call below is on objects created here or by `scaled`.
        unsafe {
            let small = self.convert(&scaled, &GUID_WICPixelFormat24bppBGR)?;

            let stream = self.factory.CreateStream().context("CreateStream")?;
            stream
                .InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)
                .context("IWICStream::InitializeFromFilename")?;
            let encoder = self
                .factory
                .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
                .context("CreateEncoder")?;
            encoder
                .Initialize(&stream, WICBitmapEncoderNoCache)
                .context("IWICBitmapEncoder::Initialize")?;
            let mut target: Option<IWICBitmapFrameEncode> = None;
            let mut options = None;
            encoder
                .CreateNewFrame(&raw mut target, &raw mut options)
                .context("CreateNewFrame")?;
            let target = target.ok_or(Error::Explained("the JPEG encoder gave no frame"))?;
            target
                .Initialize(options.as_ref())
                .context("IWICBitmapFrameEncode::Initialize")?;
            target.SetSize(width, height).context("SetSize")?;
            let mut format = GUID_WICPixelFormat24bppBGR;
            target
                .SetPixelFormat(&raw mut format)
                .context("SetPixelFormat")?;
            target
                .WriteSource(&small, std::ptr::null())
                .context("WriteSource")?;
            target.Commit().context("IWICBitmapFrameEncode::Commit")?;
            encoder.Commit().context("IWICBitmapEncoder::Commit")?;
        }
        Ok(())
    }

    /// # Safety
    /// `source` must be a live bitmap source.
    unsafe fn convert(&self, source: &IWICBitmapSource, format: &GUID) -> Result<IWICBitmapSource> {
        // SAFETY: the converter is created here and initialised from a live source.
        unsafe {
            let converter = self
                .factory
                .CreateFormatConverter()
                .context("CreateFormatConverter")?;
            converter
                .Initialize(
                    source,
                    format,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .context("IWICFormatConverter::Initialize")?;
            converter.cast().context("IWICBitmapSource")
        }
    }
}

/// Height for a `target_width`-wide copy of a `width` × `height` picture, kept even and at
/// least 2 so odd shapes never produce a zero-height image.
fn scaled_height(width: u32, height: u32, target_width: u32) -> u32 {
    if width == 0 {
        return 2;
    }
    let exact = u64::from(height) * u64::from(target_width) / u64::from(width);
    u32::try_from(exact).unwrap_or(u32::MAX).max(2) & !1
}

struct Frame {
    width: u32,
    height: u32,
    stride: u32,
    bgrx: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
enum Moment {
    Middle,
    At(Duration),
}

fn frame_at(clip: &Path, moment: Moment) -> Result<Frame> {
    let reader = open_reader(clip)?;
    let (seek, exact) = match moment {
        // SAFETY: a live reader on this thread.
        Moment::Middle => (
            unsafe { duration(&reader.reader) }.map_or(0, |d| d / 2),
            None,
        ),
        Moment::At(at) => {
            let hns = hns(at);
            (hns, Some(i64::try_from(hns).unwrap_or(i64::MAX)))
        }
    };
    reader.seek(seek);
    reader.frame(exact)
}

fn hns(at: Duration) -> u64 {
    u64::try_from(at.as_nanos() / 100).unwrap_or(u64::MAX)
}

/// A clip opened for decoding its video to RGB, to read several frames from.
struct Reader {
    reader: IMFSourceReader,
    video: u32,
}

fn open_reader(clip: &Path) -> Result<Reader> {
    // SAFETY: Media Foundation and COM are running on this thread (the Thumbnailer holds
    // them); every object used is created and owned here.
    unsafe {
        let mut attributes: Option<IMFAttributes> = None;
        MFCreateAttributes(&raw mut attributes, 1).context("MFCreateAttributes")?;
        let attributes = attributes.ok_or(Error::Explained("no attribute store"))?;
        attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .context("SetUINT32")?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(clip), &attributes)
            .context("MFCreateSourceReaderFromURL")?;

        let all = MF_SOURCE_READER_ALL_STREAMS.0.cast_unsigned();
        let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0.cast_unsigned();
        reader
            .SetStreamSelection(all, false)
            .context("SetStreamSelection")?;
        reader
            .SetStreamSelection(video, true)
            .context("SetStreamSelection")?;
        let wanted = MFCreateMediaType().context("MFCreateMediaType")?;
        wanted
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .context("SetGUID")?;
        wanted
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .context("SetGUID")?;
        reader
            .SetCurrentMediaType(video, None, &wanted)
            .context("SetCurrentMediaType")?;
        Ok(Reader { reader, video })
    }
}

impl Reader {
    /// Moves to the keyframe at or before `hns` (100 ns units). A failed seek just means
    /// reading on from where it is.
    fn seek(&self, hns: u64) {
        if hns == 0 {
            return;
        }
        let mut position = PROPVARIANT::default();
        // SAFETY: writes the VT_I8 variant of a zeroed PROPVARIANT, which holds no
        // pointers; then a plain call on a live reader.
        unsafe {
            let inner = &mut *position.Anonymous.Anonymous;
            inner.vt = VT_I8;
            inner.Anonymous.hVal = i64::try_from(hns).unwrap_or(0);
            if let Err(error) = self
                .reader
                .SetCurrentPosition(&GUID::zeroed(), &raw const position)
            {
                tracing::debug!(%error, "seek failed; reading on");
            }
        }
    }

    /// The next decoded frame, or with `exact` the one shown at that time.
    fn frame(&self, exact: Option<i64>) -> Result<Frame> {
        // SAFETY: a live reader on this thread; the sample and format come from it.
        unsafe {
            let sample = sample_at(&self.reader, self.video, exact)?;
            let format = self
                .reader
                .GetCurrentMediaType(self.video)
                .context("GetCurrentMediaType")?;
            frame_from(&sample, &format)
        }
    }
}

/// The clip's length in 100 ns units, if the file says.
///
/// # Safety
/// `reader` must be a live source reader on a thread with COM.
unsafe fn duration(reader: &IMFSourceReader) -> Option<u64> {
    // SAFETY: as documented; the variant is only read in the VT_UI8 case it was written in.
    unsafe {
        let value = reader
            .GetPresentationAttribute(
                MF_SOURCE_READER_MEDIASOURCE.0.cast_unsigned(),
                &MF_PD_DURATION,
            )
            .ok()?;
        let inner = &*value.Anonymous.Anonymous;
        (inner.vt == VT_UI8).then_some(inner.Anonymous.uhVal)
    }
}

/// Reads decoded samples until the one shown at `target` (100 ns units), or just the
/// first one when there's no target. Stream ticks and format changes come back without a
/// sample, so a few empty reads are normal. Reading stops after a few seconds' worth of
/// frames, keeping the last one, so a damaged file can't make this spin.
///
/// # Safety
/// `reader` must be a live source reader on a thread with COM.
unsafe fn sample_at(
    reader: &IMFSourceReader,
    video: u32,
    target: Option<i64>,
) -> Result<IMFSample> {
    let mut shown: Option<IMFSample> = None;
    for _ in 0..1000 {
        let mut flags = 0;
        let mut time = 0i64;
        let mut sample: Option<IMFSample> = None;
        // SAFETY: the out-pointers are valid for the call.
        unsafe {
            reader.ReadSample(
                video,
                0,
                None,
                Some(&raw mut flags),
                Some(&raw mut time),
                Some(&raw mut sample),
            )
        }
        .context("ReadSample")?;
        if let Some(sample) = sample {
            match target {
                None => return Ok(sample),
                // This one starts after the target, so the one before is on screen then.
                Some(target) if time > target => return Ok(shown.unwrap_or(sample)),
                Some(target) if time == target => return Ok(sample),
                Some(_) => shown = Some(sample),
            }
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0.cast_unsigned() != 0 {
            break;
        }
    }
    shown.ok_or(Error::Explained("the clip has no picture to show"))
}

/// Copies a sample's pixels out, cropped to the visible area and top-down.
///
/// # Safety
/// `sample` and `format` must be live objects from the same reader.
unsafe fn frame_from(sample: &IMFSample, format: &IMFMediaType) -> Result<Frame> {
    // SAFETY: as documented; the buffer is locked only while its bytes are copied.
    unsafe {
        let packed = format
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .context("MF_MT_FRAME_SIZE")?;
        let coded_width = u32::try_from(packed >> 32).unwrap_or(0);
        let coded_height = u32::try_from(packed & u64::from(u32::MAX)).unwrap_or(0);
        // Decoders pad 1080 to 1088; the aperture says how much of it is picture.
        let (width, height) = visible_area(format)
            .filter(|&(w, h)| w > 0 && h > 0 && w <= coded_width && h <= coded_height)
            .unwrap_or((coded_width, coded_height));
        let row = coded_width
            .checked_mul(4)
            .ok_or(Error::Explained("frame too large"))?;
        #[expect(
            clippy::cast_possible_wrap,
            reason = "MF stores the signed stride in a UINT32"
        )]
        let bottom_up = format
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .is_ok_and(|stride| (stride as i32) < 0);

        let buffer = sample
            .ConvertToContiguousBuffer()
            .context("ConvertToContiguousBuffer")?;
        let mut data = std::ptr::null_mut();
        let mut length = 0;
        buffer
            .Lock(&raw mut data, None, Some(&raw mut length))
            .context("IMFMediaBuffer::Lock")?;
        let needed = row as usize * coded_height as usize;
        let copied = if data.is_null() || (length as usize) < needed {
            None
        } else {
            let bytes = std::slice::from_raw_parts(data, needed);
            let out_row = width as usize * 4;
            let mut bgrx = Vec::with_capacity(out_row * height as usize);
            for y in 0..height as usize {
                let source = if bottom_up {
                    coded_height as usize - 1 - y
                } else {
                    y
                };
                let start = source * row as usize;
                bgrx.extend_from_slice(&bytes[start..start + out_row]);
            }
            Some(bgrx)
        };
        buffer.Unlock().context("IMFMediaBuffer::Unlock")?;
        let bgrx = copied.ok_or(Error::Explained(
            "the decoded frame was smaller than expected",
        ))?;
        Ok(Frame {
            width,
            height,
            stride: width * 4,
            bgrx,
        })
    }
}

/// The visible width and height, from the minimum display aperture, when set.
///
/// # Safety
/// `format` must be a live media type.
unsafe fn visible_area(format: &IMFMediaType) -> Option<(u32, u32)> {
    let mut area = MFVideoArea::default();
    // SAFETY: MFVideoArea is plain old data; the slice covers exactly that struct, and
    // GetBlob fails rather than overruns if the stored blob is bigger.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), size_of::<MFVideoArea>())
    };
    // SAFETY: valid buffer for the call.
    unsafe { format.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) }.ok()?;
    Some((
        u32::try_from(area.Area.cx).ok()?,
        u32::try_from(area.Area.cy).ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heights_keep_the_shape_and_stay_even() {
        assert_eq!(scaled_height(1920, 1080, 320), 180);
        assert_eq!(scaled_height(2560, 1080, 320), 134);
        assert_eq!(scaled_height(1080, 1920, 320), 568);
        assert_eq!(scaled_height(5000, 1, 320), 2);
        assert_eq!(scaled_height(0, 0, 320), 2);
    }
}
