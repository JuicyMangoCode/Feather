// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! `cargo run --example trim_mp4 -- IN OUT START_MS END_MS`: trims a clip the way the
//! Clips tab does, for checking against real files.

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, output, start, end] = args.as_slice() else {
        eprintln!("usage: trim_mp4 IN OUT START_MS END_MS");
        return std::process::ExitCode::FAILURE;
    };
    let ms = |text: &str| text.parse().map(std::time::Duration::from_millis);
    let (Ok(start), Ok(end)) = (ms(start), ms(end)) else {
        eprintln!("times are whole milliseconds");
        return std::process::ExitCode::FAILURE;
    };
    let began = std::time::Instant::now();
    match feather_core::mp4_trim::trim_file(
        input.as_ref(),
        output.as_ref(),
        start,
        end,
        &mut |_, _| {},
    ) {
        Ok(trimmed) => {
            eprintln!("{trimmed:?} in {:?}", began.elapsed());
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
