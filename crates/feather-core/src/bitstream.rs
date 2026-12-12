// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Minimal Annex-B bitstream inspection for H.264 and HEVC.
//!
//! Hardware encoders usually tag keyframes and publish their parameter sets through
//! metadata, but not all of them do it reliably. These helpers read the same facts straight
//! from the bitstream so the recorder never depends on a driver getting metadata right.

use crate::config::Codec;

/// Iterates over the NAL units of an Annex-B byte stream, without their start codes.
///
/// Both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes are accepted. Bytes
/// before the first start code are ignored.
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = skip_to_payload(data);
    std::iter::from_fn(move || {
        let current = rest?;
        if let Some((nal_end, next_payload)) = find_start_code(current) {
            rest = Some(&current[next_payload..]);
            Some(trim_trailing_zeros(&current[..nal_end]))
        } else {
            rest = None;
            Some(current)
        }
    })
    .filter(|nal| !nal.is_empty())
}

/// NAL unit type of a NAL (header byte(s) included), or `None` if the unit is empty.
#[must_use]
pub fn nal_type(codec: Codec, nal: &[u8]) -> Option<u8> {
    let header = *nal.first()?;
    Some(match codec {
        Codec::H264 => header & 0x1f,
        Codec::Hevc => (header >> 1) & 0x3f,
    })
}

/// Whether the access unit contains a random access point (H.264 IDR, HEVC IRAP).
#[must_use]
pub fn is_keyframe(codec: Codec, access_unit: &[u8]) -> bool {
    nal_units(access_unit).any(|nal| match (codec, nal_type(codec, nal)) {
        (Codec::H264, Some(t)) => t == 5,
        (Codec::Hevc, Some(t)) => (16..=21).contains(&t),
        _ => false,
    })
}

/// Collects the parameter sets (H.264 SPS/PPS, HEVC VPS/SPS/PPS) of an access unit as an
/// Annex-B byte string, in stream order. Empty if the access unit carries none.
#[must_use]
pub fn parameter_sets(codec: Codec, access_unit: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nal_units(access_unit) {
        let is_parameter_set = match (codec, nal_type(codec, nal)) {
            (Codec::H264, Some(t)) => t == 7 || t == 8,
            (Codec::Hevc, Some(t)) => (32..=34).contains(&t),
            _ => false,
        };
        if is_parameter_set {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    out
}

/// Returns the bytes after the first start code, or `None` if there is none.
fn skip_to_payload(data: &[u8]) -> Option<&[u8]> {
    if data.starts_with(&[0, 0, 1]) {
        return Some(&data[3..]);
    }
    find_start_code(data).map(|(_, payload)| &data[payload..])
}

/// Finds the next `00 00 01` and returns `(index where it starts, index after it)`.
fn find_start_code(data: &[u8]) -> Option<(usize, usize)> {
    data.windows(3)
        .position(|w| w == [0, 0, 1])
        .map(|i| (i, i + 3))
}

/// Drops the zero bytes that belong to a following 4-byte start code (or trailing padding).
fn trim_trailing_zeros(nal: &[u8]) -> &[u8] {
    let end = nal.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    &nal[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    const H264_IDR: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, //
        0, 0, 0, 1, 0x68, 0xee, 0x3c, //
        0, 0, 1, 0x65, 0x88, 0x84, 0x00,
    ];
    const H264_P: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a, 0x02];
    const HEVC_IDR: &[u8] = &[
        0, 0, 0, 1, 0x40, 0x01, 0x0c, //
        0, 0, 0, 1, 0x42, 0x01, 0x01, //
        0, 0, 0, 1, 0x44, 0x01, 0xc1, //
        0, 0, 0, 1, 0x26, 0x01, 0xaf,
    ];
    const HEVC_TRAIL: &[u8] = &[0, 0, 0, 1, 0x02, 0x01, 0xd0];

    #[test]
    fn splits_nal_units_and_keeps_trailing_zero_payload_bytes_intact() {
        let nals: Vec<_> = nal_units(H264_IDR).collect();
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x64, 0x00, 0x2a]);
        assert_eq!(nals[1], &[0x68, 0xee, 0x3c]);
        // The last NAL has no following start code, so its trailing 0x00 is payload.
        assert_eq!(nals[2], &[0x65, 0x88, 0x84, 0x00]);
    }

    #[test]
    fn detects_keyframes() {
        assert!(is_keyframe(Codec::H264, H264_IDR));
        assert!(!is_keyframe(Codec::H264, H264_P));
        assert!(is_keyframe(Codec::Hevc, HEVC_IDR));
        assert!(!is_keyframe(Codec::Hevc, HEVC_TRAIL));
    }

    #[test]
    fn extracts_parameter_sets_in_order() {
        assert_eq!(
            parameter_sets(Codec::H264, H264_IDR),
            [
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0, 0, 0, 1, 0x68, 0xee, 0x3c
            ]
        );
        let hevc = parameter_sets(Codec::Hevc, HEVC_IDR);
        let types: Vec<_> = nal_units(&hevc)
            .filter_map(|n| nal_type(Codec::Hevc, n))
            .collect();
        assert_eq!(types, [32, 33, 34]);
        assert_eq!(parameter_sets(Codec::H264, H264_P), Vec::<u8>::new());
    }

    #[test]
    fn tolerates_garbage_and_empty_input() {
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3]).count(), 0);
        assert!(!is_keyframe(Codec::H264, &[0, 0, 1]));
    }

    proptest::proptest! {
        #[test]
        fn never_panics_on_arbitrary_bytes(data: Vec<u8>) {
            let _ = is_keyframe(Codec::H264, &data);
            let _ = is_keyframe(Codec::Hevc, &data);
            let _ = parameter_sets(Codec::Hevc, &data);
        }
    }
}
