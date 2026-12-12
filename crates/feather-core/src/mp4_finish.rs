// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Turns a finished fragmented MP4 into an ordinary one, in place.
//!
//! A fragmented recording has no index up front, so many players (Windows' own among
//! them) show no length and cannot seek. Finishing reads every fragment header, appends a
//! complete `moov` (sample tables for the whole file) and then retires the fragment
//! headers by renaming them to `free`. The media is never copied or moved: chunk offsets
//! point into the `mdat`s where the samples already are.
//!
//! The steps are ordered so that a crash at any point leaves a file this module can finish
//! on the next try:
//!
//! 1. Append the new `moov` and sync. Until step 2 lands, it is ignored: a rerun cuts it
//!    off and starts over from the fragments.
//! 2. Rename the original `moov` (the one describing fragments) to `free` and sync. From
//!    here the appended `moov` is the file's index.
//! 3. Rename each `moof` to `free` and sync. A rerun finishes any left.

#![expect(
    clippy::similar_names,
    reason = "variables are named after the boxes they hold (stts, stss, stsz, moov, moof)"
)]

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use crate::fmp4::{MATRIX, full_box, mp4_box};

const MOVIE_TIMESCALE: u32 = 1000;
const MAX_MOOF: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finished {
    Done { duration: Duration },
    AlreadyDone,
    NoMedia,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TopBox {
    pub(crate) at: u64,
    pub(crate) size: u64,
    pub(crate) kind: [u8; 4],
}

/// The complete top-level boxes, in order. A cut-off box at the end is left out.
pub(crate) fn top_boxes(file: &mut File) -> io::Result<Vec<TopBox>> {
    let total = file.seek(SeekFrom::End(0))?;
    let mut boxes = Vec::new();
    let mut at = 0u64;
    while at + 8 <= total {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head[..8])?;
        let size = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
            1 => {
                if at + 16 > total {
                    break;
                }
                file.read_exact(&mut head[8..])?;
                u64::from_be_bytes([
                    head[8], head[9], head[10], head[11], head[12], head[13], head[14], head[15],
                ])
            }
            0 => total - at,
            n => u64::from(n),
        };
        if size < 8 || at + size > total {
            break;
        }
        boxes.push(TopBox {
            at,
            size,
            kind: [head[4], head[5], head[6], head[7]],
        });
        at += size;
    }
    Ok(boxes)
}

pub(crate) fn read_box(file: &mut File, b: TopBox) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; usize::try_from(b.size).map_err(io::Error::other)?];
    file.seek(SeekFrom::Start(b.at))?;
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn rename(file: &mut File, b: TopBox, kind: [u8; 4]) -> io::Result<()> {
    file.seek(SeekFrom::Start(b.at + 4))?;
    file.write_all(&kind)
}

/// Makes the fragmented MP4 at `path` an ordinary one. Also the way to recover a
/// recording a crash cut off: a partial fragment or index at the end is removed, and a
/// finish interrupted at any step is completed. A file with no complete fragment is left
/// untouched.
pub fn finish_file(path: &Path) -> io::Result<Finished> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let boxes = top_boxes(&mut file)?;
    let first_moov = boxes.iter().position(|b| &b.kind == b"moov");
    let first_moof = boxes.iter().position(|b| &b.kind == b"moof");
    let last_moov = boxes.iter().rposition(|b| &b.kind == b"moov");

    // Step 2 done: the only moov comes after the media. Finish step 3.
    if let Some(index) = last_moov
        && first_moov == Some(index)
        && boxes[..index].iter().any(|b| &b.kind == b"mdat")
    {
        let left: Vec<TopBox> = boxes
            .iter()
            .filter(|b| &b.kind == b"moof")
            .copied()
            .collect();
        if left.is_empty() {
            return Ok(Finished::AlreadyDone);
        }
        for b in left {
            rename(&mut file, b, *b"free")?;
        }
        file.sync_all()?;
        return Ok(Finished::AlreadyDone);
    }

    let (Some(header), Some(_)) = (first_moov, first_moof) else {
        return Ok(Finished::NoMedia);
    };
    // A moov after the fragments is a step 1 that never got to step 2: drop it.
    let mut end = boxes.len();
    if let Some(index) = last_moov
        && index != header
    {
        end = index;
    }
    let boxes = &boxes[..end];
    let whole_fragment = boxes
        .windows(2)
        .any(|pair| &pair[0].kind == b"moof" && &pair[1].kind == b"mdat");
    if !whole_fragment {
        return Ok(Finished::NoMedia);
    }
    // Anything after the last complete box (a fragment or index cut off by a crash) goes.
    let keep = boxes.last().map_or(0, |b| b.at + b.size);
    if file.seek(SeekFrom::End(0))? != keep {
        file.set_len(keep)?;
    }

    let moov = read_box(&mut file, boxes[header])?;
    let mut tracks = parse_tracks(&moov[8..]).map_err(invalid)?;
    let mut any = false;
    for (i, b) in boxes.iter().enumerate() {
        if &b.kind != b"moof" {
            continue;
        }
        if boxes.get(i + 1).is_none_or(|next| &next.kind != b"mdat") {
            continue;
        }
        if b.size > MAX_MOOF {
            return Err(invalid("fragment header too large"));
        }
        let moof = read_box(&mut file, *b)?;
        read_fragment(&moof, b.at, &mut tracks).map_err(invalid)?;
        any = true;
    }
    if !any || tracks.iter().all(|t| t.sizes.is_empty()) {
        return Ok(Finished::NoMedia);
    }

    let (index, duration) = build_moov(&tracks);
    file.seek(SeekFrom::End(0))?;
    file.write_all(&index)?;
    file.sync_all()?;
    rename(&mut file, boxes[header], *b"free")?;
    file.sync_all()?;
    for b in boxes.iter().filter(|b| &b.kind == b"moof") {
        rename(&mut file, *b, *b"free")?;
    }
    file.sync_all()?;
    Ok(Finished::Done { duration })
}

/// Whether `path` is a fragmented MP4 still waiting for [`finish_file`]: its header is a
/// `moov` that announces fragments. Reads only the first two boxes.
pub fn needs_finishing(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 8];
    file.read_exact(&mut head)?;
    if &head[4..] != b"ftyp" {
        return Ok(false);
    }
    let ftyp = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
    file.seek(SeekFrom::Start(ftyp))?;
    file.read_exact(&mut head)?;
    let size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
    if &head[4..] != b"moov" || !(8..=MAX_MOOF).contains(&size) {
        return Ok(false);
    }
    let mut moov = vec![0; usize::try_from(size - 8).map_err(io::Error::other)?];
    file.read_exact(&mut moov)?;
    Ok(children(&moov).is_ok_and(|boxes| boxes.iter().any(|(kind, _)| kind == b"mvex")))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

/// One track: what the original header says, and the samples found in the fragments.
#[derive(Default)]
struct Track {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    width: [u8; 4],
    height: [u8; 4],
    volume: [u8; 2],
    media_header: Vec<u8>,
    sample_description: Vec<u8>,
    defaults: Defaults,
    start: Option<u64>,
    end: u64,
    durations: Vec<u32>,
    sizes: Vec<u32>,
    offsets: Vec<i32>,
    sync: Vec<u32>,
    all_sync: bool,
    chunks: Vec<(u64, u32)>,
}

#[derive(Clone, Copy, Default)]
struct Defaults {
    duration: u32,
    size: u32,
    flags: u32,
}

pub(crate) type Parsed<T> = Result<T, &'static str>;

pub(crate) fn children(mut body: &[u8]) -> Parsed<Vec<([u8; 4], &[u8])>> {
    let mut out = Vec::new();
    while body.len() >= 8 {
        let size = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
        let kind = [body[4], body[5], body[6], body[7]];
        let (start, size) = match size {
            1 => {
                if body.len() < 16 {
                    return Err("truncated box");
                }
                let big = u64::from_be_bytes(body[8..16].try_into().map_err(|_| "size")?);
                (16, usize::try_from(big).map_err(|_| "box too large")?)
            }
            0 => (8, body.len()),
            n => (8, n),
        };
        if size < start || size > body.len() {
            return Err("box overruns its parent");
        }
        out.push((kind, &body[start..size]));
        body = &body[size..];
    }
    Ok(out)
}

pub(crate) fn child(body: &[u8], kind: [u8; 4]) -> Parsed<&[u8]> {
    children(body)?
        .into_iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, b)| b)
        .ok_or("missing box")
}

/// The whole box (header included) of the first `kind` child, for copying verbatim.
fn child_whole(body: &[u8], kind: [u8; 4]) -> Parsed<Vec<u8>> {
    let inner = child(body, kind)?;
    Ok(mp4_box(kind, inner))
}

pub(crate) fn be32(bytes: &[u8], at: usize) -> Parsed<u32> {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or("short box")
}

pub(crate) fn be64(bytes: &[u8], at: usize) -> Parsed<u64> {
    bytes
        .get(at..at + 8)
        .and_then(|b| b.try_into().ok())
        .map(u64::from_be_bytes)
        .ok_or("short box")
}

pub(crate) fn slice<const N: usize>(bytes: &[u8], at: usize) -> Parsed<[u8; N]> {
    bytes
        .get(at..at + N)
        .and_then(|b| b.try_into().ok())
        .ok_or("short box")
}

fn parse_tracks(moov: &[u8]) -> Parsed<Vec<Track>> {
    let mut tracks = Vec::new();
    let mut trex = Vec::new();
    for (kind, body) in children(moov)? {
        match &kind {
            b"trak" => tracks.push(parse_trak(body)?),
            b"mvex" => {
                for (kind, body) in children(body)? {
                    if &kind == b"trex" {
                        trex.push((
                            be32(body, 4)?,
                            Defaults {
                                duration: be32(body, 12)?,
                                size: be32(body, 16)?,
                                flags: be32(body, 20)?,
                            },
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    for (id, defaults) in trex {
        if let Some(track) = tracks.iter_mut().find(|t| t.id == id) {
            track.defaults = defaults;
        }
    }
    if tracks.is_empty() {
        return Err("no tracks");
    }
    Ok(tracks)
}

fn parse_trak(trak: &[u8]) -> Parsed<Track> {
    let tkhd = child(trak, *b"tkhd")?;
    let long = tkhd.first() == Some(&1);
    let id = be32(tkhd, if long { 20 } else { 12 })?;
    let tail = if long { 12 } else { 0 };
    let mdia = child(trak, *b"mdia")?;
    let mdhd = child(mdia, *b"mdhd")?;
    let timescale = be32(mdhd, if mdhd.first() == Some(&1) { 20 } else { 12 })?;
    let hdlr = child(mdia, *b"hdlr")?;
    let minf = child(mdia, *b"minf")?;
    let handler = slice::<4>(hdlr, 8)?;
    let media_header = match &handler {
        b"vide" => child_whole(minf, *b"vmhd")?,
        b"soun" => child_whole(minf, *b"smhd")?,
        _ => return Err("unsupported track type"),
    };
    let stbl = child(minf, *b"stbl")?;
    Ok(Track {
        id,
        handler,
        timescale: timescale.max(1),
        volume: slice::<2>(tkhd, 4 + 32 + tail)?,
        width: slice::<4>(tkhd, 4 + 72 + tail)?,
        height: slice::<4>(tkhd, 4 + 76 + tail)?,
        media_header,
        sample_description: child_whole(stbl, *b"stsd")?,
        all_sync: true,
        ..Track::default()
    })
}

fn read_fragment(moof: &[u8], moof_at: u64, tracks: &mut [Track]) -> Parsed<()> {
    for (kind, traf) in children(&moof[8..])? {
        if &kind != b"traf" {
            continue;
        }
        let tfhd = child(traf, *b"tfhd")?;
        let flags = be32(tfhd, 0)? & 0x00FF_FFFF;
        let id = be32(tfhd, 4)?;
        let track = tracks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or("fragment for an unknown track")?;
        let mut at = 8;
        let mut base = moof_at;
        if flags & 0x1 != 0 {
            base = be64(tfhd, at)?;
            at += 8;
        }
        if flags & 0x2 != 0 {
            at += 4;
        }
        let mut defaults = track.defaults;
        if flags & 0x8 != 0 {
            defaults.duration = be32(tfhd, at)?;
            at += 4;
        }
        if flags & 0x10 != 0 {
            defaults.size = be32(tfhd, at)?;
            at += 4;
        }
        if flags & 0x20 != 0 {
            defaults.flags = be32(tfhd, at)?;
        }
        let decode_time = children(traf)?
            .into_iter()
            .find(|(k, _)| k == b"tfdt")
            .map(|(_, tfdt)| {
                if tfdt.first() == Some(&1) {
                    be64(tfdt, 4)
                } else {
                    be32(tfdt, 4).map(u64::from)
                }
            })
            .transpose()?;
        if let Some(time) = decode_time {
            align(track, time);
        }
        let mut next_data = base;
        for (kind, trun) in children(traf)? {
            if &kind == b"trun" {
                next_data = read_run(trun, base, next_data, defaults, track)?;
            }
        }
    }
    Ok(())
}

/// Lines the track's timeline up with a fragment's stated decode time: the previous
/// sample is stretched or shortened to meet it, so audio and video stay where they were.
fn align(track: &mut Track, time: u64) {
    if track.start.is_none() {
        track.start = Some(time);
        track.end = time;
        return;
    }
    if time == track.end {
        return;
    }
    match track.durations.last_mut() {
        Some(last) => {
            let old = u64::from(*last);
            let new = i128::from(*last) + i128::from(time) - i128::from(track.end);
            *last = u32::try_from(new.clamp(1, i128::from(u32::MAX))).unwrap_or(1);
            track.end = track.end - old + u64::from(*last);
        }
        None => track.end = time,
    }
}

fn read_run(
    trun: &[u8],
    base: u64,
    next_data: u64,
    defaults: Defaults,
    track: &mut Track,
) -> Parsed<u64> {
    let version = trun.first().copied().unwrap_or(0);
    let flags = be32(trun, 0)? & 0x00FF_FFFF;
    let count = be32(trun, 4)?;
    let mut at = 8;
    let mut data = next_data;
    if flags & 0x1 != 0 {
        let offset = i64::from(be32(trun, at)?.cast_signed());
        data = base.checked_add_signed(offset).ok_or("bad data offset")?;
        at += 4;
    }
    let mut first_flags = None;
    if flags & 0x4 != 0 {
        first_flags = Some(be32(trun, at)?);
        at += 4;
    }
    let start = data;
    for i in 0..count {
        let duration = if flags & 0x100 != 0 {
            at += 4;
            be32(trun, at - 4)?
        } else {
            defaults.duration
        };
        let size = if flags & 0x200 != 0 {
            at += 4;
            be32(trun, at - 4)?
        } else {
            defaults.size
        };
        let mut sample_flags = if flags & 0x400 != 0 {
            at += 4;
            be32(trun, at - 4)?
        } else {
            defaults.flags
        };
        if i == 0
            && let Some(f) = first_flags
        {
            sample_flags = f;
        }
        let offset = if flags & 0x800 != 0 {
            at += 4;
            let raw = be32(trun, at - 4)?;
            if version == 0 {
                i32::try_from(raw).unwrap_or(i32::MAX)
            } else {
                raw.cast_signed()
            }
        } else {
            0
        };
        track.durations.push(duration);
        track.sizes.push(size);
        track.offsets.push(offset);
        track.end += u64::from(duration);
        let number = u32::try_from(track.sizes.len()).map_err(|_| "too many samples")?;
        if sample_flags & 0x0001_0000 == 0 {
            track.sync.push(number);
        } else {
            track.all_sync = false;
        }
        data += u64::from(size);
    }
    if count > 0 {
        track.chunks.push((start, count));
    }
    Ok(data)
}

fn to_movie(units: u64, timescale: u32) -> u64 {
    u64::try_from(u128::from(units) * u128::from(MOVIE_TIMESCALE) / u128::from(timescale))
        .unwrap_or(u64::MAX)
}

fn build_moov(tracks: &[Track]) -> (Vec<u8>, Duration) {
    let mut traks = Vec::new();
    let mut movie_length = 0u64;
    let mut next_id = 1;
    for track in tracks.iter().filter(|t| !t.sizes.is_empty()) {
        let media: u64 = track.durations.iter().map(|&d| u64::from(d)).sum();
        let lead = to_movie(track.start.unwrap_or(0), track.timescale);
        let length = lead + to_movie(media, track.timescale);
        movie_length = movie_length.max(length);
        next_id = next_id.max(track.id + 1);
        traks.push(trak(track, media, lead, length));
    }
    let (version, mut mvhd) = times(MOVIE_TIMESCALE, movie_length);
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
    (moov, Duration::from_millis(movie_length))
}

/// Creation and modification times (zero), timescale and duration, as `mvhd` and `mdhd`
/// begin: version 0 (32-bit) when the duration fits, else version 1.
pub(crate) fn times(timescale: u32, duration: u64) -> (u8, Vec<u8>) {
    let mut out = Vec::new();
    if let Ok(short) = u32::try_from(duration) {
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&timescale.to_be_bytes());
        out.extend_from_slice(&short.to_be_bytes());
        (0, out)
    } else {
        out.extend_from_slice(&[0; 16]);
        out.extend_from_slice(&timescale.to_be_bytes());
        out.extend_from_slice(&duration.to_be_bytes());
        (1, out)
    }
}

fn trak(track: &Track, media: u64, lead: u64, length: u64) -> Vec<u8> {
    // Version 0 (32-bit times) whenever the values fit: the form every reader knows.
    let short = u32::try_from(length).is_ok();
    let mut tkhd = Vec::new();
    if short {
        tkhd.extend_from_slice(&[0; 8]); // creation, modification
        tkhd.extend_from_slice(&track.id.to_be_bytes());
        tkhd.extend_from_slice(&[0; 4]);
        tkhd.extend_from_slice(&u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes());
    } else {
        tkhd.extend_from_slice(&[0; 16]);
        tkhd.extend_from_slice(&track.id.to_be_bytes());
        tkhd.extend_from_slice(&[0; 4]);
        tkhd.extend_from_slice(&length.to_be_bytes());
    }
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&[0; 4]); // layer, alternate group
    tkhd.extend_from_slice(&track.volume);
    tkhd.extend_from_slice(&[0; 2]);
    for value in MATRIX {
        tkhd.extend_from_slice(&value.to_be_bytes());
    }
    tkhd.extend_from_slice(&track.width);
    tkhd.extend_from_slice(&track.height);
    let mut parts = vec![full_box(*b"tkhd", u8::from(!short), 3, &tkhd)];
    if lead > 0 {
        // Starts after the movie does: an empty edit, then the media from its start.
        let mut elst = 2u32.to_be_bytes().to_vec();
        for (span, media_time) in [(lead, -1i64), (length - lead, 0)] {
            if short {
                elst.extend_from_slice(&u32::try_from(span).unwrap_or(u32::MAX).to_be_bytes());
                elst.extend_from_slice(&i32::try_from(media_time).unwrap_or(-1).to_be_bytes());
            } else {
                elst.extend_from_slice(&span.to_be_bytes());
                elst.extend_from_slice(&media_time.to_be_bytes());
            }
            elst.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        }
        parts.push(mp4_box(
            *b"edts",
            &full_box(*b"elst", u8::from(!short), 0, &elst),
        ));
    }
    let (mdhd_version, mut mdhd) = times(track.timescale, media);
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // "und"
    mdhd.extend_from_slice(&[0; 2]);
    let mut hdlr = vec![0; 4];
    hdlr.extend_from_slice(&track.handler);
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.extend_from_slice(if &track.handler == b"vide" {
        b"Video\0"
    } else {
        b"Audio\0"
    });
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
            stbl(track),
        ]
        .concat(),
    );
    parts.push(mp4_box(
        *b"mdia",
        &[
            full_box(*b"mdhd", mdhd_version, 0, &mdhd),
            full_box(*b"hdlr", 0, 0, &hdlr),
            minf,
        ]
        .concat(),
    ));
    mp4_box(*b"trak", &parts.concat())
}

pub(crate) fn count(n: usize) -> [u8; 4] {
    u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes()
}

pub(crate) fn runs<T: Copy + PartialEq>(values: &[T]) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for &value in values {
        match out.last_mut() {
            Some((n, last)) if *last == value => *n += 1,
            _ => out.push((1, value)),
        }
    }
    out
}

fn stbl(track: &Track) -> Vec<u8> {
    let mut parts = vec![track.sample_description.clone()];

    let stts_runs = runs(&track.durations);
    let mut stts = count(stts_runs.len()).to_vec();
    for (n, duration) in stts_runs {
        stts.extend_from_slice(&n.to_be_bytes());
        stts.extend_from_slice(&duration.to_be_bytes());
    }
    parts.push(full_box(*b"stts", 0, 0, &stts));

    if track.offsets.iter().any(|&o| o != 0) {
        let ctts_runs = runs(&track.offsets);
        let mut ctts = count(ctts_runs.len()).to_vec();
        for (n, offset) in ctts_runs {
            ctts.extend_from_slice(&n.to_be_bytes());
            ctts.extend_from_slice(&offset.to_be_bytes());
        }
        parts.push(full_box(*b"ctts", 1, 0, &ctts));
    }

    if !track.all_sync {
        let mut stss = count(track.sync.len()).to_vec();
        for number in &track.sync {
            stss.extend_from_slice(&number.to_be_bytes());
        }
        parts.push(full_box(*b"stss", 0, 0, &stss));
    }

    // Chunks with the same sample count share an entry, numbered from the first.
    let mut stsc_entries: Vec<(u32, u32)> = Vec::new();
    for (index, &(_, samples)) in track.chunks.iter().enumerate() {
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

    let mut stsz = Vec::new();
    let first = track.sizes.first().copied().unwrap_or(0);
    if track.sizes.iter().all(|&s| s == first) {
        stsz.extend_from_slice(&first.to_be_bytes());
        stsz.extend_from_slice(&count(track.sizes.len()));
    } else {
        stsz.extend_from_slice(&0u32.to_be_bytes());
        stsz.extend_from_slice(&count(track.sizes.len()));
        for size in &track.sizes {
            stsz.extend_from_slice(&size.to_be_bytes());
        }
    }
    parts.push(full_box(*b"stsz", 0, 0, &stsz));

    let mut co64 = count(track.chunks.len()).to_vec();
    for (offset, _) in &track.chunks {
        co64.extend_from_slice(&offset.to_be_bytes());
    }
    parts.push(full_box(*b"co64", 0, 0, &co64));

    mp4_box(*b"stbl", &parts.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_group_equal_neighbours() {
        assert_eq!(runs(&[3, 3, 3, 4, 3]), vec![(3, 3), (1, 4), (1, 3)]);
        assert_eq!(runs::<u32>(&[]), Vec::new());
    }

    #[test]
    fn align_stretches_the_previous_sample_to_the_next_fragment() {
        let mut track = Track {
            all_sync: true,
            ..Track::default()
        };
        align(&mut track, 100);
        track.durations = vec![10, 10];
        track.end = 120;
        align(&mut track, 125);
        assert_eq!(track.durations, vec![10, 15]);
        assert_eq!(track.end, 125);
        align(&mut track, 122);
        assert_eq!(track.durations, vec![10, 12]);
        assert_eq!(track.end, 122);
    }
}
