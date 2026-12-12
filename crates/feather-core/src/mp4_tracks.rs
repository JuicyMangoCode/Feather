// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Which audio track a player should pick.
//!
//! Clips and recordings carry desktop audio first and the microphone second. With both
//! tracks marked enabled, players disagree about which to play, and some land on the
//! microphone, which is silent when there is none. This marks only the first audio track
//! as enabled (the player's default) and puts the audio tracks in one alternate group, the
//! way most muxers do. The microphone stays in the file for editors. Only the flags of
//! existing `tkhd` boxes change, in place.

use std::fs::OpenOptions;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

use crate::mp4_finish::{children, read_box, top_boxes};

const ENABLED: u32 = 0x1;
const IN_MOVIE: u32 = 0x2;
const MAX_MOOV: u64 = 64 * 1024 * 1024;

struct Patch {
    at: u64,
    bytes: Vec<u8>,
}

/// Makes the first audio track the only enabled one. `Ok(false)` when nothing needed
/// changing (or the file has no index to change).
pub fn prefer_first_audio(path: &Path) -> io::Result<bool> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let boxes = top_boxes(&mut file)?;
    let Some(moov) = boxes.iter().rev().find(|b| &b.kind == b"moov").copied() else {
        return Ok(false);
    };
    if moov.size > MAX_MOOV {
        return Ok(false);
    }
    let bytes = read_box(&mut file, moov)?;
    let patches =
        plan(&bytes, moov.at).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if patches.is_empty() {
        return Ok(false);
    }
    for patch in &patches {
        file.seek(SeekFrom::Start(patch.at))?;
        file.write_all(&patch.bytes)?;
    }
    file.sync_all()?;
    Ok(true)
}

fn offset_in(outer: &[u8], inner: &[u8]) -> usize {
    inner.as_ptr() as usize - outer.as_ptr() as usize
}

fn plan(moov: &[u8], moov_at: u64) -> Result<Vec<Patch>, &'static str> {
    let mut patches = Vec::new();
    let mut audio_seen = 0;
    for (kind, trak) in children(&moov[8..])? {
        if &kind != b"trak" {
            continue;
        }
        let mut tkhd = None;
        let mut handler = None;
        for (kind, body) in children(trak)? {
            match &kind {
                b"tkhd" => tkhd = Some(body),
                b"mdia" => {
                    for (kind, body) in children(body)? {
                        if &kind == b"hdlr" {
                            handler = body.get(8..12);
                        }
                    }
                }
                _ => {}
            }
        }
        let (Some(tkhd), Some(b"soun")) = (tkhd, handler) else {
            continue;
        };
        let wanted_flags = if audio_seen == 0 {
            ENABLED | IN_MOVIE
        } else {
            IN_MOVIE
        };
        audio_seen += 1;
        let at = moov_at + offset_in(moov, tkhd) as u64;
        let flags = u32::from_be_bytes([0, tkhd[1], tkhd[2], tkhd[3]]);
        let new_flags = (flags & !(ENABLED | IN_MOVIE)) | wanted_flags;
        if new_flags != flags {
            patches.push(Patch {
                at: at + 1,
                bytes: new_flags.to_be_bytes()[1..].to_vec(),
            });
        }
        // Alternate group, after the times: version 1 has 12 more bytes of them.
        let group_at = if tkhd.first() == Some(&1) {
            4 + 42
        } else {
            4 + 30
        };
        let group = tkhd.get(group_at..group_at + 2).ok_or("short tkhd")?;
        if group != [0, 1] {
            patches.push(Patch {
                at: at + group_at as u64,
                bytes: vec![0, 1],
            });
        }
    }
    if audio_seen < 2 {
        patches.clear();
    }
    Ok(patches)
}
