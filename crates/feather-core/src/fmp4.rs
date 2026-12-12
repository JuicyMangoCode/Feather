// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Fragmented MP4 writing, for recordings of any length that survive a crash.
//!
//! The file starts with `ftyp` and a `moov` that describes the tracks but holds no samples.
//! Media then follows as fragments: a `moof` (sample sizes, durations and flags) and an
//! `mdat` (the samples), one fragment per GOP or so. Every complete fragment is playable
//! on its own terms, so a recording cut off by a crash or power loss is complete up to its
//! last whole fragment; [`complete_length`] finds that point so the tail can be cut off.
//!
//! Video arrives as Annex-B access units (start codes) and is rewritten with 4-byte length
//! prefixes, parameter sets moved into the sample description (`avcC` / `hvcC`). Audio is
//! raw AAC with its `AudioSpecificConfig` in `esds`.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::time::Duration;

use crate::bitstream::{nal_type, nal_units};
use crate::config::Codec;
use crate::packet::EncodedPacket;
use crate::time::MediaTime;

/// Timescale of the video track: 90 kHz, exact for every common frame rate.
const VIDEO_TIMESCALE: u32 = 90_000;
/// A fragment is closed at the first video keyframe after this much media.
const FRAGMENT: Duration = Duration::from_millis(900);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoTrack {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub parameter_sets: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioTrack {
    pub rate: u32,
    pub channels: u16,
    pub config: Vec<u8>,
}

/// The `AudioSpecificConfig` inside Media Foundation's AAC `MF_MT_USER_DATA`, which is the
/// tail of a `HEAACWAVEINFO` (12 bytes) followed by the config.
#[must_use]
pub fn audio_specific_config(mf_user_data: &[u8]) -> Option<&[u8]> {
    mf_user_data.get(12..).filter(|config| config.len() >= 2)
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Fmp4Error {
    #[error("the video stream has no {0}")]
    MissingParameterSet(&'static str),
}

struct Sample {
    pts: MediaTime,
    duration: Duration,
    data: Vec<u8>,
    keyframe: bool,
}

struct Track {
    timescale: u32,
    pending: Vec<Sample>,
}

pub struct Fmp4Writer<W: Write> {
    out: W,
    codec: Codec,
    tracks: Vec<Track>,
    sequence: u32,
    origin: Option<MediaTime>,
    last_video: Option<MediaTime>,
    written: u64,
}

impl<W: Write> std::fmt::Debug for Fmp4Writer<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fmp4Writer")
            .field("codec", &self.codec)
            .field("tracks", &self.tracks.len())
            .field("fragments", &self.sequence)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

impl<W: Write> Fmp4Writer<W> {
    /// Writes the header (`ftyp` and `moov`). Track 0 is the video; audio tracks follow in
    /// the given order.
    pub fn new(mut out: W, video: &VideoTrack, audio: &[AudioTrack]) -> io::Result<Self> {
        let header = header(video, audio).map_err(io::Error::other)?;
        out.write_all(&header)?;
        let mut tracks = vec![Track {
            timescale: VIDEO_TIMESCALE,
            pending: Vec::new(),
        }];
        tracks.extend(audio.iter().map(|a| Track {
            timescale: a.rate.max(1),
            pending: Vec::new(),
        }));
        Ok(Self {
            out,
            codec: video.codec,
            tracks,
            sequence: 0,
            origin: None,
            last_video: None,
            written: header.len() as u64,
        })
    }

    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        self.written
    }

    /// Media time covered so far (from the first keyframe to the latest video packet).
    #[must_use]
    pub fn duration(&self) -> Duration {
        let origin = self.origin.unwrap_or(MediaTime::ZERO);
        self.tracks[0]
            .pending
            .last()
            .map(|s| s.pts)
            .or(self.last_video)
            .map_or(Duration::ZERO, |end| end.saturating_since(origin))
    }

    /// Adds a packet to `track` (0 = video). Video before the first keyframe, and audio
    /// before that keyframe, is dropped so the file starts cleanly. Writes a fragment when
    /// a keyframe arrives after enough media.
    pub fn push(&mut self, track: usize, packet: &EncodedPacket) -> io::Result<()> {
        if track >= self.tracks.len() {
            return Ok(());
        }
        if track == 0 {
            if self.origin.is_none() {
                if !packet.keyframe {
                    return Ok(());
                }
                self.origin = Some(packet.pts);
            }
            let video = &self.tracks[0].pending;
            if packet.keyframe
                && let Some(first) = video.first()
                && packet.pts.saturating_since(first.pts) >= FRAGMENT
            {
                self.flush()?;
            }
            let data = length_prefixed(self.codec, &packet.data);
            self.last_video = Some(packet.pts);
            self.tracks[0].pending.push(Sample {
                pts: packet.pts,
                duration: packet.duration,
                data,
                keyframe: packet.keyframe,
            });
        } else {
            let Some(origin) = self.origin else {
                return Ok(());
            };
            if packet.pts < origin {
                return Ok(());
            }
            self.tracks[track].pending.push(Sample {
                pts: packet.pts,
                duration: packet.duration,
                data: packet.data.to_vec(),
                keyframe: true,
            });
        }
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        let Some(origin) = self.origin else {
            return Ok(());
        };
        if self.tracks.iter().all(|t| t.pending.is_empty()) {
            return Ok(());
        }
        self.sequence += 1;
        let fragment = fragment(self.sequence, origin, &self.tracks);
        self.out.write_all(&fragment)?;
        self.written += fragment.len() as u64;
        for track in &mut self.tracks {
            track.pending.clear();
        }
        self.out.flush()
    }

    #[must_use]
    pub fn get_ref(&self) -> &W {
        &self.out
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.flush()?;
        Ok(self.out)
    }
}

/// Rewrites an Annex-B access unit with 4-byte length prefixes, leaving out access unit
/// delimiters and parameter sets (they live in the sample description).
fn length_prefixed(codec: Codec, access_unit: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(access_unit.len() + 16);
    for nal in nal_units(access_unit) {
        let skip = matches!(
            (codec, nal_type(codec, nal)),
            (Codec::H264, Some(7..=9)) | (Codec::Hevc, Some(32..=35)) | (_, None)
        );
        if skip {
            continue;
        }
        out.extend_from_slice(&u32::try_from(nal.len()).unwrap_or(u32::MAX).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

pub(crate) fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(
        &u32::try_from(body.len() + 8)
            .unwrap_or(u32::MAX)
            .to_be_bytes(),
    );
    out.extend_from_slice(&kind);
    out.extend_from_slice(body);
    out
}

pub(crate) fn full_box(kind: [u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(body.len() + 4);
    inner.push(version);
    inner.extend_from_slice(&flags.to_be_bytes()[1..]);
    inner.extend_from_slice(body);
    mp4_box(kind, &inner)
}

fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

pub(crate) const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn header(video: &VideoTrack, audio: &[AudioTrack]) -> Result<Vec<u8>, Fmp4Error> {
    let ftyp = mp4_box(
        *b"ftyp",
        &concat(&[
            b"isom".to_vec(),
            0x200u32.to_be_bytes().to_vec(),
            b"isomiso6mp41".to_vec(),
            match video.codec {
                Codec::H264 => b"avc1".to_vec(),
                Codec::Hevc => b"hvc1".to_vec(),
            },
        ]),
    );
    let track_count = u32::try_from(audio.len() + 1).unwrap_or(1);
    let mut mvhd = Vec::new();
    mvhd.extend_from_slice(&[0; 8]); // creation, modification
    mvhd.extend_from_slice(&1000u32.to_be_bytes());
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // duration: unknown, fragmented
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd.extend_from_slice(&[0; 10]);
    for value in MATRIX {
        mvhd.extend_from_slice(&value.to_be_bytes());
    }
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&(track_count + 1).to_be_bytes());

    let mut traks = vec![video_trak(video)?];
    for (index, track) in audio.iter().enumerate() {
        traks.push(audio_trak(u32::try_from(index + 2).unwrap_or(2), track));
    }
    let trex: Vec<Vec<u8>> = (1..=track_count)
        .map(|id| {
            let mut body = id.to_be_bytes().to_vec();
            body.extend_from_slice(&1u32.to_be_bytes()); // sample description 1
            body.extend_from_slice(&[0; 12]);
            full_box(*b"trex", 0, 0, &body)
        })
        .collect();
    let moov = mp4_box(
        *b"moov",
        &concat(
            &[
                vec![full_box(*b"mvhd", 0, 0, &mvhd)],
                traks,
                vec![mp4_box(*b"mvex", &trex.concat())],
            ]
            .concat(),
        ),
    );
    Ok([ftyp, moov].concat())
}

fn tkhd(id: u32, audio: bool, width: u32, height: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[0; 8]); // creation, modification
    body.extend_from_slice(&id.to_be_bytes());
    body.extend_from_slice(&[0; 4]);
    body.extend_from_slice(&0u32.to_be_bytes()); // duration
    body.extend_from_slice(&[0; 8]);
    body.extend_from_slice(&0u16.to_be_bytes()); // layer
    body.extend_from_slice(&0u16.to_be_bytes()); // alternate group
    body.extend_from_slice(&(if audio { 0x0100u16 } else { 0 }).to_be_bytes());
    body.extend_from_slice(&[0; 2]);
    for value in MATRIX {
        body.extend_from_slice(&value.to_be_bytes());
    }
    body.extend_from_slice(&(width << 16).to_be_bytes());
    body.extend_from_slice(&(height << 16).to_be_bytes());
    full_box(*b"tkhd", 0, 3, &body)
}

fn mdia(timescale: u32, handler: [u8; 4], name: &str, minf: Vec<u8>) -> Vec<u8> {
    let mut mdhd = Vec::new();
    mdhd.extend_from_slice(&[0; 8]);
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&0u32.to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // "und"
    mdhd.extend_from_slice(&[0; 2]);
    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(&handler);
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.extend_from_slice(name.as_bytes());
    hdlr.push(0);
    mp4_box(
        *b"mdia",
        &concat(&[
            full_box(*b"mdhd", 0, 0, &mdhd),
            full_box(*b"hdlr", 0, 0, &hdlr),
            minf,
        ]),
    )
}

fn minf(media_header: Vec<u8>, sample_entry: Vec<u8>) -> Vec<u8> {
    let dref = full_box(
        *b"dref",
        0,
        0,
        &concat(&[1u32.to_be_bytes().to_vec(), full_box(*b"url ", 0, 1, &[])]),
    );
    let stsd = full_box(
        *b"stsd",
        0,
        0,
        &concat(&[1u32.to_be_bytes().to_vec(), sample_entry]),
    );
    let stbl = mp4_box(
        *b"stbl",
        &concat(&[
            stsd,
            full_box(*b"stts", 0, 0, &0u32.to_be_bytes()),
            full_box(*b"stsc", 0, 0, &0u32.to_be_bytes()),
            full_box(*b"stsz", 0, 0, &[0; 8]),
            full_box(*b"stco", 0, 0, &0u32.to_be_bytes()),
        ]),
    );
    mp4_box(
        *b"minf",
        &concat(&[media_header, mp4_box(*b"dinf", &dref), stbl]),
    )
}

fn video_trak(video: &VideoTrack) -> Result<Vec<u8>, Fmp4Error> {
    let (entry_kind, config) = match video.codec {
        Codec::H264 => (
            b"avc1",
            mp4_box(*b"avcC", &avc_config(&video.parameter_sets)?),
        ),
        Codec::Hevc => (
            b"hvc1",
            mp4_box(*b"hvcC", &hevc_config(&video.parameter_sets)?),
        ),
    };
    let width = u16::try_from(video.width).unwrap_or(u16::MAX);
    let height = u16::try_from(video.height).unwrap_or(u16::MAX);
    let mut entry = vec![0; 6];
    entry.extend_from_slice(&1u16.to_be_bytes()); // data reference index
    entry.extend_from_slice(&[0; 16]);
    entry.extend_from_slice(&width.to_be_bytes());
    entry.extend_from_slice(&height.to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&[0; 4]);
    entry.extend_from_slice(&1u16.to_be_bytes()); // frame count
    entry.extend_from_slice(&[0; 32]); // compressor name
    entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    entry.extend_from_slice(&0xFFFFu16.to_be_bytes());
    entry.extend_from_slice(&config);
    let vmhd = full_box(*b"vmhd", 0, 1, &[0; 8]);
    Ok(mp4_box(
        *b"trak",
        &concat(&[
            tkhd(1, false, video.width, video.height),
            mdia(
                VIDEO_TIMESCALE,
                *b"vide",
                "Video",
                minf(vmhd, mp4_box(*entry_kind, &entry)),
            ),
        ]),
    ))
}

fn audio_trak(id: u32, audio: &AudioTrack) -> Vec<u8> {
    let mut entry = vec![0; 6];
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0; 8]);
    entry.extend_from_slice(&audio.channels.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&[0; 4]);
    entry.extend_from_slice(
        &(u32::from(u16::try_from(audio.rate).unwrap_or(0)) << 16).to_be_bytes(),
    );
    entry.extend_from_slice(&esds(&audio.config));
    let smhd = full_box(*b"smhd", 0, 0, &[0; 4]);
    mp4_box(
        *b"trak",
        &concat(&[
            tkhd(id, true, 0, 0),
            mdia(
                audio.rate,
                *b"soun",
                "Audio",
                minf(smhd, mp4_box(*b"mp4a", &entry)),
            ),
        ]),
    )
}

fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    // Expandable size, always four bytes: valid for any length and simple to write.
    let len = u32::try_from(body.len()).unwrap_or(0);
    out.extend_from_slice(&[
        0x80 | ((len >> 21) & 0x7F) as u8,
        0x80 | ((len >> 14) & 0x7F) as u8,
        0x80 | ((len >> 7) & 0x7F) as u8,
        (len & 0x7F) as u8,
    ]);
    out.extend_from_slice(body);
    out
}

fn esds(config: &[u8]) -> Vec<u8> {
    let mut decoder = vec![0x40, 0x15, 0, 0, 0]; // AAC, audio stream, buffer size 0
    decoder.extend_from_slice(&0u32.to_be_bytes()); // max bitrate
    decoder.extend_from_slice(&0u32.to_be_bytes()); // average bitrate
    decoder.extend_from_slice(&descriptor(5, config));
    let mut es = vec![0, 0, 0]; // ES id, flags
    es.extend_from_slice(&descriptor(4, &decoder));
    es.extend_from_slice(&descriptor(6, &[2]));
    full_box(*b"esds", 0, 0, &descriptor(3, &es))
}

fn find_nals(codec: Codec, blob: &[u8], kind: u8) -> Vec<&[u8]> {
    nal_units(blob)
        .filter(|nal| nal_type(codec, nal) == Some(kind))
        .collect()
}

fn length16(nal: &[u8]) -> [u8; 2] {
    u16::try_from(nal.len()).unwrap_or(u16::MAX).to_be_bytes()
}

fn avc_config(parameter_sets: &[u8]) -> Result<Vec<u8>, Fmp4Error> {
    let sps = find_nals(Codec::H264, parameter_sets, 7);
    let pps = find_nals(Codec::H264, parameter_sets, 8);
    let first = sps
        .first()
        .filter(|s| s.len() >= 4)
        .ok_or(Fmp4Error::MissingParameterSet("SPS"))?;
    if pps.is_empty() {
        return Err(Fmp4Error::MissingParameterSet("PPS"));
    }
    let mut out = vec![1, first[1], first[2], first[3], 0xFF];
    out.push(0xE0 | u8::try_from(sps.len()).unwrap_or(1));
    for nal in &sps {
        out.extend_from_slice(&length16(nal));
        out.extend_from_slice(nal);
    }
    out.push(u8::try_from(pps.len()).unwrap_or(1));
    for nal in &pps {
        out.extend_from_slice(&length16(nal));
        out.extend_from_slice(nal);
    }
    Ok(out)
}

fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

fn hevc_config(parameter_sets: &[u8]) -> Result<Vec<u8>, Fmp4Error> {
    let vps = find_nals(Codec::Hevc, parameter_sets, 32);
    let sps = find_nals(Codec::Hevc, parameter_sets, 33);
    let pps = find_nals(Codec::Hevc, parameter_sets, 34);
    if vps.is_empty() {
        return Err(Fmp4Error::MissingParameterSet("VPS"));
    }
    if pps.is_empty() {
        return Err(Fmp4Error::MissingParameterSet("PPS"));
    }
    // The general profile, tier and level: 12 bytes right after the SPS's 2-byte NAL
    // header and its first byte (VPS id, sub-layer count, nesting flag).
    let first = sps.first().ok_or(Fmp4Error::MissingParameterSet("SPS"))?;
    let rbsp = unescape(first);
    let ptl = rbsp
        .get(3..15)
        .ok_or(Fmp4Error::MissingParameterSet("complete SPS"))?;
    let mut out = vec![1];
    out.extend_from_slice(ptl); // profile space/tier/idc, compatibility, constraints, level
    out.extend_from_slice(&[
        0xF0, 0x00, // min spatial segmentation: none
        0xFC, // parallelism: unknown
        0xFD, // chroma 4:2:0
        0xF8, // luma bit depth 8
        0xF8, // chroma bit depth 8
        0x00, 0x00, // average frame rate: unspecified
        0x0F, 3, // three arrays
    ]);
    for (kind, nals) in [(32u8, &vps), (33, &sps), (34, &pps)] {
        out.push(0x80 | kind); // array completeness
        out.extend_from_slice(&u16::try_from(nals.len()).unwrap_or(1).to_be_bytes());
        for nal in nals {
            out.extend_from_slice(&length16(nal));
            out.extend_from_slice(nal);
        }
    }
    Ok(out)
}

fn to_units(time: Duration, timescale: u32) -> u64 {
    let units = time.as_nanos() * u128::from(timescale) / 1_000_000_000;
    u64::try_from(units).unwrap_or(u64::MAX)
}

fn fragment(sequence: u32, origin: MediaTime, tracks: &[Track]) -> Vec<u8> {
    // Sample tables do not depend on the data offsets' values, so build once with zero
    // offsets to learn the moof size, then again with the real ones.
    let build = |offsets: &[u32]| {
        let mut trafs = Vec::new();
        for (index, track) in tracks.iter().enumerate() {
            if track.pending.is_empty() {
                continue;
            }
            trafs.push(traf(index, track, origin, offsets[index]));
        }
        mp4_box(
            *b"moof",
            &concat(
                &[
                    vec![full_box(*b"mfhd", 0, 0, &sequence.to_be_bytes())],
                    trafs,
                ]
                .concat(),
            ),
        )
    };
    let zeros = vec![0u32; tracks.len()];
    let moof_size = build(&zeros).len();
    let mut offsets = Vec::with_capacity(tracks.len());
    let mut at = moof_size + 8;
    let mut data = Vec::new();
    for track in tracks {
        offsets.push(u32::try_from(at).unwrap_or(u32::MAX));
        for sample in &track.pending {
            at += sample.data.len();
            data.extend_from_slice(&sample.data);
        }
    }
    let moof = build(&offsets);
    debug_assert_eq!(moof.len(), moof_size);
    [moof, mp4_box(*b"mdat", &data)].concat()
}

fn traf(index: usize, track: &Track, origin: MediaTime, data_offset: u32) -> Vec<u8> {
    let id = u32::try_from(index + 1).unwrap_or(1);
    let first = &track.pending[0];
    let base = to_units(first.pts.saturating_since(origin), track.timescale);
    // Default base is moof: data offsets count from the start of this moof.
    let tfhd = full_box(*b"tfhd", 0, 0x02_0000, &id.to_be_bytes());
    let tfdt = full_box(*b"tfdt", 1, 0, &base.to_be_bytes());
    let mut trun = Vec::new();
    trun.extend_from_slice(
        &u32::try_from(track.pending.len())
            .unwrap_or(0)
            .to_be_bytes(),
    );
    trun.extend_from_slice(&data_offset.to_be_bytes());
    // Durations from the timeline: each sample lasts until the next one starts, so the
    // track never drifts from its timestamps; the last one keeps its own duration.
    let mut start = base;
    for (i, sample) in track.pending.iter().enumerate() {
        let end = track.pending.get(i + 1).map_or_else(
            || start + to_units(sample.duration, track.timescale),
            |next| to_units(next.pts.saturating_since(origin), track.timescale),
        );
        let duration = u32::try_from(end.saturating_sub(start)).unwrap_or(u32::MAX);
        start = end;
        trun.extend_from_slice(&duration.to_be_bytes());
        trun.extend_from_slice(&u32::try_from(sample.data.len()).unwrap_or(0).to_be_bytes());
        // Keyframes depend on nothing; other frames depend on others and are not sync.
        let flags: u32 = if sample.keyframe {
            0x0200_0000
        } else {
            0x0101_0000
        };
        trun.extend_from_slice(&flags.to_be_bytes());
    }
    let trun = full_box(*b"trun", 0, 0x0701, &trun);
    mp4_box(*b"traf", &concat(&[tfhd, tfdt, trun]))
}

/// Length of the playable part of a fragmented MP4 that may have been cut off: the end of
/// its last complete fragment (or of the header, if no fragment is complete). `None` if
/// the file does not start with `ftyp` and a fragmented `moov`.
pub fn complete_length<R: Read + Seek>(file: &mut R) -> io::Result<Option<u64>> {
    let total = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
    let mut at = 0u64;
    let mut complete = 0u64;
    let mut seen_moov = false;
    let mut pending_moof = false;
    let mut first = true;
    while at + 8 <= total {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head[..8])?;
        let size32 = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let kind = [head[4], head[5], head[6], head[7]];
        let size = match size32 {
            1 => {
                if at + 16 > total {
                    break;
                }
                file.read_exact(&mut head[8..16])?;
                u64::from_be_bytes([
                    head[8], head[9], head[10], head[11], head[12], head[13], head[14], head[15],
                ])
            }
            0 => total - at,
            n => n,
        };
        if size < 8 || at + size > total {
            break;
        }
        if first && &kind != b"ftyp" {
            return Ok(None);
        }
        first = false;
        match &kind {
            b"moov" => {
                seen_moov = true;
                complete = at + size;
            }
            b"moof" => pending_moof = true,
            b"mdat" if pending_moof => {
                pending_moof = false;
                complete = at + size;
            }
            _ => {}
        }
        at += size;
    }
    Ok(seen_moov.then_some(complete))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repair {
    Complete,
    Trimmed {
        kept: u64,
    },
    /// The file holds no complete media (or is not one of ours). It is left untouched.
    Unusable,
}

/// Cuts a crashed recording back to its last complete fragment, in place. Never deletes:
/// a file this cannot read is left exactly as it was.
pub fn repair_file(path: &std::path::Path) -> io::Result<Repair> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let total = file.seek(SeekFrom::End(0))?;
    let Some(kept) = complete_length(&mut file)? else {
        return Ok(Repair::Unusable);
    };
    if !has_fragment(&mut file, kept)? {
        return Ok(Repair::Unusable);
    }
    if kept == total {
        return Ok(Repair::Complete);
    }
    file.set_len(kept)?;
    file.sync_all()?;
    Ok(Repair::Trimmed { kept })
}

fn has_fragment<R: Read + Seek>(file: &mut R, length: u64) -> io::Result<bool> {
    let mut at = 0u64;
    while at + 8 <= length {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head)?;
        if &head[4..] == b"moof" {
            return Ok(true);
        }
        let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        if size < 8 {
            return Ok(false);
        }
        at += size;
    }
    Ok(false)
}
