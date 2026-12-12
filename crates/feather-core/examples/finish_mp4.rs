// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Finishes fragmented recordings and sets the default audio track, for the files given
//! on the command line (a testing aid).
fn main() {
    for path in std::env::args().skip(1) {
        let path = std::path::Path::new(&path);
        let before = feather_core::mp4_finish::needs_finishing(path);
        let finished = feather_core::mp4_finish::finish_file(path);
        let audio = feather_core::mp4_tracks::prefer_first_audio(path);
        eprintln!(
            "{}: needed {before:?}, {finished:?}, audio changed {audio:?}",
            path.display()
        );
    }
}
