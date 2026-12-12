// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Cuts a time range out of an MP4 without re-encoding.
//!
//! Compressed video can only be cut at keyframes, so the copy starts at the keyframe at or
//! before the chosen start, and an edit list on each track tells players to begin exactly
//! at the start and hide the frames before it. Audio starts one frame early too, since an
//! AAC frame needs the one before it to decode cleanly. Players that honour edit lists
//! (browsers, VLC, mpv) show exactly the chosen range; one that ignores them shows up to
//! one keyframe interval extra at the start.
//!
//! The output has its index (`moov`) before the media, so it starts playing at once when
//! shared or uploaded. Only the samples kept are read, so a short cut from a long
//! recording is quick.

#![expect(
    clippy::similar_names,
    reason = "variables are named after the boxes they hold (stts, stss, stsz, stsc)"
)]

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use crate::fmp4::{MATRIX, full_box, mp4_box};
use crate::mp4_finish::{
    Parsed, be32, be64, child, children, count, read_box, runs, slice, times, top_boxes,
};

const MOVIE_TIMESCALE: u32 = 1000;
/// Media is laid out in blocks of about this long, each track's samples together.
const INTERLEAVE: Duration = Duration::from_millis(500);
pub const MIN_LENGTH: Duration = Duration::from_millis(500);
const COPY_BLOCK: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trimmed {
    pub duration: Duration,
    pub bytes: u64,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

fn parsed<T>(result: Parsed<T>) -> io::Result<T> {
    result.map_err(invalid)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    offset: u64,
    size: u32,
    dts: u64,
    duration: u32,
    cto: i64,
    sync: bool,
}

struct Track {
    tkhd: Vec<u8>,
    mdhd: Vec<u8>,
    hdlr: Vec<u8>,
    media_header: Vec<u8>,
    stsd: Vec<u8>,
    timescale: u32,
    has_stss: bool,
    lead: u64,
    media_time: i64,
    samples: Vec<Sample>,
}

impl Track {
    fn shown(&self, sample: &Sample) -> i128 {
        i128::from(sample.dts) + i128::from(sample.cto) - i128::from(self.media_time)
            + i128::from(self.lead)
    }
}

struct Movie {
    ftyp: Option<Vec<u8>>,
    timescale: u32,
    duration: u64,
    tracks: Vec<Track>,
}

fn rescale(value: u64, from: u32, to: u32) -> u64 {
    u64::try_from(u128::from(value) * u128::from(to) / u128::from(from.max(1))).unwrap_or(u64::MAX)
}

fn units(time: Duration, timescale: u32) -> i128 {
    (time.as_nanos() * u128::from(timescale) / 1_000_000_000)
        .try_into()
        .unwrap_or(i128::MAX)
}

fn read_movie(file: &mut File) -> io::Result<Movie> {
    let boxes = top_boxes(file)?;
    if boxes.iter().any(|b| &b.kind == b"moof") {
        return Err(invalid(
            "the clip is still being written or was never finished",
        ));
    }
    let moov = boxes
        .iter()
        .find(|b| &b.kind == b"moov")
        .copied()
        .ok_or_else(|| invalid("not an MP4 clip (no index)"))?;
    let ftyp = match boxes.iter().find(|b| &b.kind == b"ftyp") {
        Some(&b) if b.size <= 4096 => Some(read_box(file, b)?),
        _ => None,
    };
    let whole = read_box(file, moov)?;
    let header = if whole.get(..4) == Some(&[0, 0, 0, 1]) {
        16
    } else {
        8
    };
    let body = &whole[header..];
    let mvhd = parsed(child(body, *b"mvhd"))?;
    let (timescale, duration) = if mvhd.first() == Some(&1) {
        (parsed(be32(mvhd, 20))?, parsed(be64(mvhd, 24))?)
    } else {
        (parsed(be32(mvhd, 12))?, u64::from(parsed(be32(mvhd, 16))?))
    };
    let timescale = timescale.max(1);
    let mut tracks = Vec::new();
    for (kind, trak) in parsed(children(body))? {
        if &kind == b"trak"
            && let Some(track) = parsed(read_track(trak, timescale))?
        {
            tracks.push(track);
        }
    }
    if !tracks.iter().any(|t| t.has_stss || is_video(t)) {
        return Err(invalid("the clip has no video"));
    }
    Ok(Movie {
        ftyp,
        timescale,
        duration,
        tracks,
    })
}

fn is_video(track: &Track) -> bool {
    track.hdlr.get(16..20) == Some(b"vide")
}

fn read_track(trak: &[u8], movie_timescale: u32) -> Parsed<Option<Track>> {
    let mdia = child(trak, *b"mdia")?;
    let hdlr = child(mdia, *b"hdlr")?;
    let handler = slice::<4>(hdlr, 8)?;
    let minf = child(mdia, *b"minf")?;
    let media_header = match &handler {
        b"vide" => mp4_box(*b"vmhd", child(minf, *b"vmhd")?),
        b"soun" => mp4_box(*b"smhd", child(minf, *b"smhd")?),
        _ => return Ok(None),
    };
    let mdhd = child(mdia, *b"mdhd")?;
    let timescale = be32(mdhd, if mdhd.first() == Some(&1) { 20 } else { 12 })?.max(1);
    let stbl = child(minf, *b"stbl")?;
    let (lead_movie, media_time) = match child(trak, *b"edts").and_then(|e| child(e, *b"elst")) {
        Ok(elst) => read_edits(elst)?,
        Err(_) => (0, 0),
    };
    let (samples, has_stss) = read_samples(stbl)?;
    Ok(Some(Track {
        tkhd: child(trak, *b"tkhd")?.to_vec(),
        mdhd: mdhd.to_vec(),
        hdlr: mp4_box(*b"hdlr", hdlr),
        media_header,
        stsd: mp4_box(*b"stsd", child(stbl, *b"stsd")?),
        timescale,
        has_stss,
        lead: rescale(lead_movie, movie_timescale, timescale),
        media_time,
        samples,
    }))
}

/// Empty time before the media (movie timescale) and the media time it starts at. Only
/// the common shapes matter here: optional empty edits, then one edit into the media.
fn read_edits(elst: &[u8]) -> Parsed<(u64, i64)> {
    let long = elst.first() == Some(&1);
    let entries = be32(elst, 4)? as usize;
    let mut at = 8;
    let mut lead = 0u64;
    for _ in 0..entries {
        let (span, media_time) = if long {
            (
                be64(elst, at)?,
                i64::from_be_bytes(slice::<8>(elst, at + 8)?),
            )
        } else {
            (
                u64::from(be32(elst, at)?),
                i64::from(i32::from_be_bytes(slice::<4>(elst, at + 4)?)),
            )
        };
        at += if long { 20 } else { 12 };
        if media_time < 0 {
            lead += span;
        } else {
            return Ok((lead, media_time));
        }
    }
    Ok((lead, 0))
}

fn read_samples(stbl: &[u8]) -> Parsed<(Vec<Sample>, bool)> {
    let stsz = child(stbl, *b"stsz")?;
    let uniform = be32(stsz, 4)?;
    let total = be32(stsz, 8)? as usize;
    let mut samples = Vec::with_capacity(total);
    for index in 0..total {
        let size = if uniform == 0 {
            be32(stsz, 12 + 4 * index)?
        } else {
            uniform
        };
        samples.push(Sample {
            offset: 0,
            size,
            dts: 0,
            duration: 0,
            cto: 0,
            sync: true,
        });
    }

    let stts = child(stbl, *b"stts")?;
    let mut index = 0;
    let mut dts = 0u64;
    for entry in 0..be32(stts, 4)? as usize {
        let n = be32(stts, 8 + 8 * entry)?;
        let delta = be32(stts, 12 + 8 * entry)?;
        for _ in 0..n {
            let Some(sample) = samples.get_mut(index) else {
                break;
            };
            sample.dts = dts;
            sample.duration = delta;
            dts += u64::from(delta);
            index += 1;
        }
    }
    if index != total {
        return Err("sample timing doesn't match the sample count");
    }

    if let Ok(ctts) = child(stbl, *b"ctts") {
        let signed = ctts.first() == Some(&1);
        let mut index = 0;
        for entry in 0..be32(ctts, 4)? as usize {
            let n = be32(ctts, 8 + 8 * entry)?;
            let raw = be32(ctts, 12 + 8 * entry)?;
            let offset = if signed {
                i64::from(raw.cast_signed())
            } else {
                i64::from(raw)
            };
            for _ in 0..n {
                let Some(sample) = samples.get_mut(index) else {
                    break;
                };
                sample.cto = offset;
                index += 1;
            }
        }
    }

    let has_stss = if let Ok(stss) = child(stbl, *b"stss") {
        for sample in &mut samples {
            sample.sync = false;
        }
        for entry in 0..be32(stss, 4)? as usize {
            let number = be32(stss, 8 + 4 * entry)? as usize;
            if let Some(sample) = number.checked_sub(1).and_then(|i| samples.get_mut(i)) {
                sample.sync = true;
            }
        }
        true
    } else {
        false
    };

    place_samples(stbl, &mut samples)?;
    Ok((samples, has_stss))
}

fn place_samples(stbl: &[u8], samples: &mut [Sample]) -> Parsed<()> {
    let total = samples.len();
    let offsets: Vec<u64> = if let Ok(co64) = child(stbl, *b"co64") {
        (0..be32(co64, 4)? as usize)
            .map(|i| be64(co64, 8 + 8 * i))
            .collect::<Parsed<_>>()?
    } else {
        let stco = child(stbl, *b"stco")?;
        (0..be32(stco, 4)? as usize)
            .map(|i| be32(stco, 8 + 4 * i).map(u64::from))
            .collect::<Parsed<_>>()?
    };
    let stsc = child(stbl, *b"stsc")?;
    let runs: Vec<(usize, u32)> = (0..be32(stsc, 4)? as usize)
        .map(|i| Ok((be32(stsc, 8 + 12 * i)? as usize, be32(stsc, 12 + 12 * i)?)))
        .collect::<Parsed<_>>()?;
    let mut index = 0;
    for (chunk, &chunk_offset) in offsets.iter().enumerate() {
        let number = chunk + 1;
        let per_chunk = runs
            .iter()
            .rev()
            .find(|&&(first, _)| first <= number)
            .map_or(0, |&(_, n)| n);
        let mut at = chunk_offset;
        for _ in 0..per_chunk {
            let Some(sample) = samples.get_mut(index) else {
                break;
            };
            sample.offset = at;
            at += u64::from(sample.size);
            index += 1;
        }
    }
    if index != total {
        return Err("chunk table doesn't match the sample count");
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct Kept {
    first: usize,
    last: usize,
    empty: u64,
    media_time: u64,
    span: u64,
}

/// Which samples of `track` to keep for `start..end`, and the edit that shows exactly
/// that range. `None` if the track has nothing in it.
fn keep(track: &Track, start: Duration, end: Duration, movie_timescale: u32) -> Option<Kept> {
    let samples = &track.samples;
    let ts = track.timescale;
    let (start, end) = (units(start, ts), units(end, ts));
    let last = samples.iter().rposition(|s| track.shown(s) < end)?;
    let first = if track.has_stss {
        samples[..=last]
            .iter()
            .rposition(|s| s.sync && track.shown(s) <= start)
            .or_else(|| samples[..=last].iter().position(|s| s.sync))?
    } else {
        // The frame playing at the start, and one before it to prime the decoder.
        let playing = samples[..=last]
            .iter()
            .position(|s| track.shown(s) + i128::from(s.duration) > start)?;
        playing.saturating_sub(1)
    };
    if first > last {
        return None;
    }
    let base = samples[first].dts;
    // The new media timeline starts at 0 at the first kept sample. Media time `t` there is
    // shown at `t - media_time + lead` on the source's movie timeline (in track units).
    let source_offset = i128::from(base) + i128::from(track.lead) - i128::from(track.media_time);
    let wanted = start - source_offset;
    let media_end = samples[first..=last]
        .iter()
        .map(|s| i128::from(s.dts - base) + i128::from(s.cto) + i128::from(s.duration))
        .max()
        .unwrap_or(0);
    let (empty, media_time) = if wanted >= 0 {
        (0, wanted)
    } else {
        (-wanted, 0)
    };
    let shown = (media_end - media_time).min(end - start - empty).max(0);
    let to_movie = |v: i128| rescale(u64::try_from(v).unwrap_or(0), ts, movie_timescale);
    Some(Kept {
        first,
        last,
        empty: to_movie(empty),
        media_time: u64::try_from(media_time).unwrap_or(0),
        span: to_movie(shown),
    })
}

struct Chunk {
    track: usize,
    first: usize,
    count: usize,
    bytes: u64,
}

/// Lays the kept samples out in blocks of [`INTERLEAVE`], each track's samples for the
/// block together, so a player reading the file front to back finds audio and video
/// close to each other.
fn layout(tracks: &[Track], kept: &[Option<Kept>]) -> Vec<Chunk> {
    let mut next: Vec<usize> = kept
        .iter()
        .map(|k| k.as_ref().map_or(0, |k| k.first))
        .collect();
    let mut chunks = Vec::new();
    let mut block_end = INTERLEAVE;
    loop {
        let mut any = false;
        for (index, (track, kept)) in tracks.iter().zip(kept).enumerate() {
            let Some(kept) = kept else { continue };
            let base = track.samples[kept.first].dts;
            let limit = units(block_end, track.timescale);
            let first = next[index];
            let mut at = first;
            let mut bytes = 0u64;
            while at <= kept.last && i128::from(track.samples[at].dts - base) < limit {
                bytes += u64::from(track.samples[at].size);
                at += 1;
            }
            if at > first {
                chunks.push(Chunk {
                    track: index,
                    first,
                    count: at - first,
                    bytes,
                });
                next[index] = at;
            }
            any |= at <= kept.last;
        }
        if !any {
            return chunks;
        }
        block_end += INTERLEAVE;
    }
}

/// `tkhd` or `mdhd` body with its duration replaced. Both put the duration right after
/// the same leading fields; `skip` is how many bytes of those come before it in version 0.
fn with_duration(body: &[u8], skip: usize, duration: u64) -> Vec<u8> {
    let mut out = body.to_vec();
    if body.first() == Some(&1) {
        // Version 1: 64-bit times, so everything before the duration is 8 bytes longer
        // per time field (two of them) and the duration is 64-bit.
        let at = skip + 8;
        if let Some(field) = out.get_mut(at..at + 8) {
            field.copy_from_slice(&duration.to_be_bytes());
        }
    } else if let Some(field) = out.get_mut(skip..skip + 4) {
        field.copy_from_slice(&u32::try_from(duration).unwrap_or(u32::MAX).to_be_bytes());
    }
    out
}

fn edts(kept: &Kept) -> Vec<u8> {
    let mut entries: Vec<(u64, i64)> = Vec::new();
    if kept.empty > 0 {
        entries.push((kept.empty, -1));
    }
    entries.push((
        kept.span,
        i64::try_from(kept.media_time).unwrap_or(i64::MAX),
    ));
    let long = entries
        .iter()
        .any(|&(span, time)| u32::try_from(span).is_err() || i32::try_from(time).is_err());
    let mut elst = count(entries.len()).to_vec();
    for (span, time) in entries {
        if long {
            elst.extend_from_slice(&span.to_be_bytes());
            elst.extend_from_slice(&time.to_be_bytes());
        } else {
            elst.extend_from_slice(&u32::try_from(span).unwrap_or(0).to_be_bytes());
            elst.extend_from_slice(&i32::try_from(time).unwrap_or(-1).to_be_bytes());
        }
        elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    }
    mp4_box(*b"edts", &full_box(*b"elst", u8::from(long), 0, &elst))
}

fn stbl(track: &Track, kept: &Kept, chunks: &[(u64, usize)]) -> Vec<u8> {
    let samples = &track.samples[kept.first..=kept.last];
    let mut parts = vec![track.stsd.clone()];

    let durations: Vec<u32> = samples.iter().map(|s| s.duration).collect();
    let mut stts = Vec::new();
    let stts_runs = runs(&durations);
    stts.extend_from_slice(&count(stts_runs.len()));
    for (n, delta) in stts_runs {
        stts.extend_from_slice(&n.to_be_bytes());
        stts.extend_from_slice(&delta.to_be_bytes());
    }
    parts.push(full_box(*b"stts", 0, 0, &stts));

    if samples.iter().any(|s| s.cto != 0) {
        let offsets: Vec<i64> = samples.iter().map(|s| s.cto).collect();
        let signed = offsets.iter().any(|&o| o < 0);
        let ctts_runs = runs(&offsets);
        let mut ctts = count(ctts_runs.len()).to_vec();
        for (n, offset) in ctts_runs {
            ctts.extend_from_slice(&n.to_be_bytes());
            let raw = if signed {
                i32::try_from(offset).unwrap_or(0).cast_unsigned()
            } else {
                u32::try_from(offset).unwrap_or(0)
            };
            ctts.extend_from_slice(&raw.to_be_bytes());
        }
        parts.push(full_box(*b"ctts", u8::from(signed), 0, &ctts));
    }

    if track.has_stss {
        let numbers: Vec<u32> = (1u32..)
            .zip(samples)
            .filter(|(_, s)| s.sync)
            .map(|(n, _)| n)
            .collect();
        let mut stss = count(numbers.len()).to_vec();
        for number in numbers {
            stss.extend_from_slice(&number.to_be_bytes());
        }
        parts.push(full_box(*b"stss", 0, 0, &stss));
    }

    let mut stsc_entries: Vec<(u32, u32)> = Vec::new();
    for (index, &(_, samples)) in chunks.iter().enumerate() {
        let samples = u32::try_from(samples).unwrap_or(u32::MAX);
        if stsc_entries.last().is_none_or(|&(_, last)| last != samples) {
            stsc_entries.push((u32::try_from(index + 1).unwrap_or(u32::MAX), samples));
        }
    }
    let mut stsc = count(stsc_entries.len()).to_vec();
    for (first, samples) in stsc_entries {
        stsc.extend_from_slice(&first.to_be_bytes());
        stsc.extend_from_slice(&samples.to_be_bytes());
        stsc.extend_from_slice(&1u32.to_be_bytes());
    }
    parts.push(full_box(*b"stsc", 0, 0, &stsc));

    let mut stsz = 0u32.to_be_bytes().to_vec();
    stsz.extend_from_slice(&count(samples.len()));
    for sample in samples {
        stsz.extend_from_slice(&sample.size.to_be_bytes());
    }
    parts.push(full_box(*b"stsz", 0, 0, &stsz));

    let mut co64 = count(chunks.len()).to_vec();
    for (offset, _) in chunks {
        co64.extend_from_slice(&offset.to_be_bytes());
    }
    parts.push(full_box(*b"co64", 0, 0, &co64));
    mp4_box(*b"stbl", &parts.concat())
}

/// The output's `moov`, with chunk offsets counted from `media_at` (where the first media
/// byte will be).
fn build_moov(
    tracks: &[Track],
    kept: &[Option<Kept>],
    chunks: &[Chunk],
    media_at: u64,
) -> (Vec<u8>, u64) {
    let mut placed: Vec<Vec<(u64, usize)>> = vec![Vec::new(); tracks.len()];
    let mut at = media_at;
    for chunk in chunks {
        placed[chunk.track].push((at, chunk.count));
        at += chunk.bytes;
    }
    let mut traks = Vec::new();
    let mut length = 0u64;
    let mut next_id = 1u32;
    for ((track, kept), placed) in tracks.iter().zip(kept).zip(&placed) {
        let Some(kept) = kept else { continue };
        let id = u32::try_from(traks.len() + 1).unwrap_or(u32::MAX);
        next_id = id + 1;
        let shown = kept.empty + kept.span;
        length = length.max(shown);
        let media: u64 = track.samples[kept.first..=kept.last]
            .iter()
            .map(|s| u64::from(s.duration))
            .sum();
        let mut tkhd = with_duration(&track.tkhd, 20, shown);
        // Track ids are renumbered from 1 (a dropped empty track leaves no gap).
        let id_at = if tkhd.first() == Some(&1) { 20 } else { 12 };
        if let Some(field) = tkhd.get_mut(id_at..id_at + 4) {
            field.copy_from_slice(&id.to_be_bytes());
        }
        let dref = full_box(
            *b"dref",
            0,
            0,
            &[1u32.to_be_bytes().to_vec(), full_box(*b"url ", 0, 1, &[])].concat(),
        );
        let minf = mp4_box(
            *b"minf",
            &[
                track.media_header.clone(),
                mp4_box(*b"dinf", &dref),
                stbl(track, kept, placed),
            ]
            .concat(),
        );
        let mdia = mp4_box(
            *b"mdia",
            &[
                mp4_box(*b"mdhd", &with_duration(&track.mdhd, 16, media)),
                track.hdlr.clone(),
                minf,
            ]
            .concat(),
        );
        traks.push(mp4_box(
            *b"trak",
            &[mp4_box(*b"tkhd", &tkhd), edts(kept), mdia].concat(),
        ));
    }
    let (version, mut mvhd) = times(MOVIE_TIMESCALE, length);
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd.extend_from_slice(&[0; 10]);
    for value in MATRIX {
        mvhd.extend_from_slice(&value.to_be_bytes());
    }
    mvhd.extend_from_slice(&[0; 24]);
    mvhd.extend_from_slice(&next_id.to_be_bytes());
    let moov = mp4_box(
        *b"moov",
        &[vec![full_box(*b"mvhd", version, 0, &mvhd)], traks]
            .concat()
            .concat(),
    );
    (moov, length)
}

fn default_ftyp() -> Vec<u8> {
    let mut body = b"isom".to_vec();
    body.extend_from_slice(&0x200u32.to_be_bytes());
    for brand in [b"isom", b"iso2", b"mp41"] {
        body.extend_from_slice(brand);
    }
    mp4_box(*b"ftyp", &body)
}

/// The length of the clip at `path`, from its index. Reads only the movie header, not
/// the sample tables, so it's quick even for hours-long recordings.
pub fn length(path: &Path) -> io::Result<Duration> {
    let mut file = File::open(path)?;
    let boxes = top_boxes(&mut file)?;
    if boxes.iter().any(|b| &b.kind == b"moof") {
        return Err(invalid(
            "the clip is still being written or was never finished",
        ));
    }
    let moov = boxes
        .iter()
        .find(|b| &b.kind == b"moov")
        .copied()
        .ok_or_else(|| invalid("not an MP4 clip (no index)"))?;
    let whole = read_box(&mut file, moov)?;
    let header = if whole.get(..4) == Some(&[0, 0, 0, 1]) {
        16
    } else {
        8
    };
    let mvhd = parsed(child(&whole[header..], *b"mvhd"))?;
    let (timescale, duration) = if mvhd.first() == Some(&1) {
        (parsed(be32(mvhd, 20))?, parsed(be64(mvhd, 24))?)
    } else {
        (parsed(be32(mvhd, 12))?, u64::from(parsed(be32(mvhd, 16))?))
    };
    Ok(Duration::from_millis(rescale(
        duration,
        timescale.max(1),
        1000,
    )))
}

/// Writes `start..end` of `source` to `dest`, a new file (an existing one is an error).
/// `progress` is told how many media bytes are copied out of how many, now and then.
/// On failure the partial `dest` is removed.
pub fn trim_file(
    source: &Path,
    dest: &Path,
    start: Duration,
    end: Duration,
    progress: &mut dyn FnMut(u64, u64),
) -> io::Result<Trimmed> {
    let mut input = File::open(source)?;
    // Created before any work, and only a file created here is ever removed: an existing
    // `dest` is an error that leaves it alone.
    let file = File::options().write(true).create_new(true).open(dest)?;
    let result = write_trim(&mut input, file, dest, start, end, progress);
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

fn write_trim(
    input: &mut File,
    file: File,
    dest: &Path,
    start: Duration,
    end: Duration,
    progress: &mut dyn FnMut(u64, u64),
) -> io::Result<Trimmed> {
    let movie = read_movie(input)?;
    let total = Duration::from_millis(rescale(movie.duration, movie.timescale, 1000));
    let end = end.min(total);
    if end.saturating_sub(start) < MIN_LENGTH {
        return Err(invalid("the trim is shorter than half a second"));
    }
    let kept: Vec<Option<Kept>> = movie
        .tracks
        .iter()
        .map(|t| keep(t, start, end, MOVIE_TIMESCALE))
        .collect();
    if !movie
        .tracks
        .iter()
        .zip(&kept)
        .any(|(t, k)| is_video(t) && k.is_some())
    {
        return Err(invalid("no video in that range"));
    }
    let chunks = layout(&movie.tracks, &kept);
    let ftyp = movie.ftyp.clone().unwrap_or_else(default_ftyp);
    let media_bytes: u64 = chunks.iter().map(|c| c.bytes).sum();
    // The index's size doesn't depend on the offsets in it (they're all 64-bit), so build
    // it once to measure, then again with the real offsets.
    let (sized, _) = build_moov(&movie.tracks, &kept, &chunks, 0);
    let media_at = (ftyp.len() + sized.len()) as u64 + 16;
    let (moov, length) = build_moov(&movie.tracks, &kept, &chunks, media_at);
    debug_assert_eq!(moov.len(), sized.len());

    let mut out = BufWriter::with_capacity(1024 * 1024, file);
    out.write_all(&ftyp)?;
    out.write_all(&moov)?;
    out.write_all(&1u32.to_be_bytes())?;
    out.write_all(b"mdat")?;
    out.write_all(&(media_bytes + 16).to_be_bytes())?;

    let mut copied = 0u64;
    let mut buffer = Vec::new();
    for chunk in &chunks {
        let track = &movie.tracks[chunk.track];
        let samples = &track.samples[chunk.first..chunk.first + chunk.count];
        let mut index = 0;
        while index < samples.len() {
            let from = samples[index].offset;
            let mut until = from + u64::from(samples[index].size);
            index += 1;
            while index < samples.len()
                && samples[index].offset == until
                && until - from < COPY_BLOCK
            {
                until += u64::from(samples[index].size);
                index += 1;
            }
            let len = usize::try_from(until - from).map_err(io::Error::other)?;
            buffer.resize(len, 0);
            input.seek(SeekFrom::Start(from))?;
            input.read_exact(&mut buffer)?;
            out.write_all(&buffer)?;
            copied += until - from;
        }
        progress(copied, media_bytes);
    }
    let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;
    drop(file);

    let check = read_movie(&mut File::open(dest)?)?;
    let expected: usize = kept.iter().flatten().map(|k| k.last - k.first + 1).sum();
    let found: usize = check.tracks.iter().map(|t| t.samples.len()).sum();
    let bytes = std::fs::metadata(dest)?.len();
    if found != expected || bytes != media_at + media_bytes {
        return Err(invalid("the trimmed file didn't check out"));
    }
    Ok(Trimmed {
        duration: Duration::from_millis(length),
        bytes,
    })
}

/// A file name for a trim of `name` that `taken` says is free: "clip (trim).mp4", then
/// "clip (trim 2).mp4" and so on. Trimming a trim doesn't stack the suffix.
#[must_use]
pub fn trim_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let stem = name
        .len()
        .checked_sub(4)
        .filter(|&i| name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".mp4"))
        .map_or(name, |i| &name[..i]);
    let stem = strip_trim_suffix(stem);
    (1u32..=9999)
        .map(|n| {
            if n == 1 {
                format!("{stem} (trim).mp4")
            } else {
                format!("{stem} (trim {n}).mp4")
            }
        })
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| format!("{stem} (trim).mp4"))
}

fn strip_trim_suffix(stem: &str) -> &str {
    let Some(open) = stem.rfind(" (trim") else {
        return stem;
    };
    let rest = &stem[open + 6..];
    let numbered = rest
        .strip_prefix(' ')
        .and_then(|r| r.strip_suffix(')'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if rest == ")" || numbered {
        &stem[..open]
    } else {
        stem
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(samples: Vec<Sample>, has_stss: bool, timescale: u32) -> Track {
        Track {
            tkhd: Vec::new(),
            mdhd: Vec::new(),
            hdlr: Vec::new(),
            media_header: Vec::new(),
            stsd: Vec::new(),
            timescale,
            has_stss,
            lead: 0,
            media_time: 0,
            samples,
        }
    }

    /// 60 fps video at timescale 60000 with a keyframe every second, `seconds` long.
    fn video(seconds: u64) -> Track {
        let samples = (0..seconds * 60)
            .map(|i| Sample {
                offset: i * 10,
                size: 10,
                dts: i * 1000,
                duration: 1000,
                cto: 0,
                sync: i % 60 == 0,
            })
            .collect();
        track(samples, true, 60_000)
    }

    fn audio(seconds: u64) -> Track {
        let frames = seconds * 48_000 / 1024 + 1;
        let samples = (0..frames)
            .map(|i| Sample {
                offset: 1_000_000 + i * 5,
                size: 5,
                dts: i * 1024,
                duration: 1024,
                cto: 0,
                sync: true,
            })
            .collect();
        track(samples, false, 48_000)
    }

    #[test]
    fn video_starts_at_the_keyframe_before_and_hides_the_lead_in() {
        let v = video(20);
        let kept = keep(
            &v,
            Duration::from_millis(10_500),
            Duration::from_millis(15_500),
            1000,
        )
        .expect("kept");
        assert_eq!(kept.first, 600, "the keyframe at 10 s");
        assert_eq!(kept.last, 929, "the frame shown at 15.483 s");
        assert_eq!(kept.media_time, 30_000, "half a second in");
        assert_eq!((kept.empty, kept.span), (0, 5000));
    }

    #[test]
    fn a_start_on_a_keyframe_needs_no_offset() {
        let kept = keep(
            &video(20),
            Duration::from_secs(10),
            Duration::from_secs(15),
            1000,
        )
        .expect("kept");
        assert_eq!((kept.first, kept.media_time, kept.span), (600, 0, 5000));
    }

    #[test]
    fn audio_starts_one_frame_early_to_prime_the_decoder() {
        let a = audio(20);
        let kept = keep(
            &a,
            Duration::from_millis(10_500),
            Duration::from_millis(15_500),
            1000,
        )
        .expect("kept");
        // 10.5 s is inside frame 492 (starting at 10.496 s); one before is 491.
        assert_eq!(kept.first, 491);
        assert_eq!(kept.media_time, 504_000 - 491 * 1024);
        assert_eq!(kept.span, 5000);
    }

    #[test]
    fn a_track_starting_late_gets_an_empty_edit() {
        let mut a = audio(20);
        a.lead = 480; // starts 10 ms into the movie
        let kept = keep(&a, Duration::ZERO, Duration::from_secs(2), 1000).expect("kept");
        assert_eq!((kept.first, kept.empty, kept.media_time), (0, 10, 0));
        assert_eq!(kept.span, 1990);
    }

    #[test]
    fn the_end_is_clamped_to_the_media() {
        let kept = keep(
            &video(10),
            Duration::from_secs(9),
            Duration::from_secs(30),
            1000,
        )
        .expect("kept");
        assert_eq!((kept.last, kept.span), (599, 1000));
    }

    #[test]
    fn a_range_past_the_end_keeps_nothing() {
        assert!(
            keep(
                &audio(2),
                Duration::from_secs(5),
                Duration::from_secs(6),
                1000
            )
            .is_none()
        );
    }

    #[test]
    fn layout_interleaves_half_second_blocks() {
        let tracks = [video(2), audio(2)];
        let kept: Vec<Option<Kept>> = tracks
            .iter()
            .map(|t| keep(t, Duration::ZERO, Duration::from_secs(2), 1000))
            .collect();
        let chunks = layout(&tracks, &kept);
        let order: Vec<(usize, usize)> = chunks.iter().map(|c| (c.track, c.count)).collect();
        assert_eq!(&order[..4], &[(0, 30), (1, 24), (0, 30), (1, 23)]);
        let kept_samples: usize = kept.iter().flatten().map(|k| k.last - k.first + 1).sum();
        assert_eq!(chunks.iter().map(|c| c.count).sum::<usize>(), kept_samples);
    }

    #[test]
    fn names_count_up_and_never_stack() {
        let none = |_: &str| false;
        assert_eq!(trim_name("gmod 1.mp4", none), "gmod 1 (trim).mp4");
        assert_eq!(trim_name("gmod 1 (trim).mp4", none), "gmod 1 (trim).mp4");
        assert_eq!(trim_name("gmod 1 (trim 3).MP4", none), "gmod 1 (trim).mp4");
        let taken = |n: &str| n == "a (trim).mp4" || n == "a (trim 2).mp4";
        assert_eq!(trim_name("a.mp4", taken), "a (trim 3).mp4");
        assert_eq!(
            trim_name("best (trimmed) bit.mp4", none),
            "best (trimmed) bit (trim).mp4"
        );
    }

    #[test]
    fn durations_are_patched_in_both_versions() {
        let mut v0 = vec![0u8; 24];
        v0 = with_duration(&v0, 16, 1234);
        assert_eq!(&v0[16..20], &1234u32.to_be_bytes());
        let mut v1 = vec![0u8; 36];
        v1[0] = 1;
        v1 = with_duration(&v1, 16, 1234);
        assert_eq!(&v1[24..32], &1234u64.to_be_bytes());
    }

    #[test]
    fn edit_lists_read_back_lead_and_start() {
        let mut elst = vec![0, 0, 0, 0, 0, 0, 0, 2];
        for (span, time) in [(10u32, -1i32), (5000, 1024)] {
            elst.extend_from_slice(&span.to_be_bytes());
            elst.extend_from_slice(&time.to_be_bytes());
            elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        }
        assert_eq!(read_edits(&elst), Ok((10, 1024)));
    }
}
