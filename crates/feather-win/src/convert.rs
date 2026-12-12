// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! BGRA to NV12 conversion and scaling on the GPU's fixed-function video processor.
//!
//! The video processor is the same block video players use for colour conversion. It does
//! the RGB to BT.709 limited-range YUV conversion, the scale to the encoder's fixed size and
//! the letterboxing in one pass, without a shader and without the frame leaving VRAM.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use feather_core::geometry::letterbox;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0,
    D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Texture2D, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_RATIONAL,
};
use windows::core::Interface;

use crate::d3d::{Gpu, texture_size};
use crate::error::{Context, Result, filled};

/// Converts BGRA frames of one input size into NV12 frames of one output size.
///
/// Build a new converter when the input size changes; output size is fixed for the life of
/// an encoder session.
#[derive(Debug)]
pub struct Converter {
    gpu: Gpu,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    /// Output views keyed by texture address. The map also holds a reference to each
    /// texture, so an address cannot be reused by another texture while it is a key.
    outputs: HashMap<usize, (ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
}

impl Converter {
    pub fn new(gpu: &Gpu, input: (u32, u32), output: (u32, u32), fps: u32) -> Result<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let video = gpu.video_device();
        // SAFETY: `content` is valid for the call.
        let enumerator = unsafe { video.CreateVideoProcessorEnumerator(&raw const content) }
            .context("CreateVideoProcessorEnumerator")?;
        // SAFETY: valid enumerator; rate conversion index 0 always exists.
        let processor = unsafe { video.CreateVideoProcessor(&enumerator, 0) }
            .context("CreateVideoProcessor")?;

        let place = letterbox(input, output);
        let placement = RECT {
            left: to_i32(place.left),
            top: to_i32(place.top),
            right: to_i32(place.right),
            bottom: to_i32(place.bottom),
        };
        let black = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };
        let vc = gpu.video_context();
        // SAFETY: these are state setters on a processor we own, with pointers to locals
        // that outlive each call. Stream index 0 is the only stream we use.
        unsafe {
            vc.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Auto processing means driver "enhancements" (sharpening, denoise). Off: we want
            // the game's pixels.
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            vc.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            vc.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            vc.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&raw const placement));
            vc.VideoProcessorSetOutputBackgroundColor(&processor, false, &raw const black);
        }

        Ok(Self {
            gpu: gpu.clone(),
            enumerator,
            processor,
            input: None,
            outputs: HashMap::new(),
        })
    }

    pub fn convert(&mut self, source: &ID3D11Texture2D, target: &ID3D11Texture2D) -> Result<()> {
        let input_view = self.input_view(source)?;
        let output_view = self.output_view(target)?;
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };
        let streams = [stream];
        // SAFETY: the views belong to this processor's enumerator and to textures that are
        // alive (we hold references). Output frame 0, one enabled stream.
        let blt = unsafe {
            self.gpu
                .video_context()
                .VideoProcessorBlt(&self.processor, &output_view, 0, &streams)
        };
        // The stream struct holds its input view in a ManuallyDrop; release it ourselves.
        let [stream] = streams;
        drop(ManuallyDrop::into_inner(stream.pInputSurface));
        blt.context("VideoProcessorBlt")
    }

    fn input_view(&mut self, source: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        if let Some((texture, view)) = &self.input
            && texture == source
        {
            return Ok(view.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        // SAFETY: valid texture and enumerator; `desc` and the out slot outlive the call.
        unsafe {
            self.gpu.video_device().CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &raw const desc,
                Some(&raw mut view),
            )
        }
        .context("CreateVideoProcessorInputView")?;
        let view = filled(view, "CreateVideoProcessorInputView")?;
        self.input = Some((source.clone(), view.clone()));
        Ok(view)
    }

    fn output_view(&mut self, target: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorOutputView> {
        let key = target.as_raw().addr();
        if let Some((_, view)) = self.outputs.get(&key) {
            return Ok(view.clone());
        }
        debug_assert_eq!(texture_size(target).0 % 2, 0, "NV12 needs even sizes");
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: valid texture and enumerator; `desc` and the out slot outlive the call.
        unsafe {
            self.gpu.video_device().CreateVideoProcessorOutputView(
                target,
                &self.enumerator,
                &raw const desc,
                Some(&raw mut view),
            )
        }
        .context("CreateVideoProcessorOutputView")?;
        let view = filled(view, "CreateVideoProcessorOutputView")?;
        self.outputs.insert(key, (target.clone(), view.clone()));
        Ok(view)
    }
}

/// Frame coordinates come from `u32` sizes under 2^31, so this cannot saturate in practice.
fn to_i32(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}
