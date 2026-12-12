<p align="center">
  <img src="assets/icon/feather-512.png" alt="Feather" width="112">
</p>

<h1 align="center">Feather</h1>

<p align="center">A lightweight game clip recorder for Windows, written in Rust.</p>

<p align="center">
  <a href="https://github.com/JuicyMangoCode/Feather/actions/workflows/ci.yml"><img src="https://github.com/JuicyMangoCode/Feather/actions/workflows/ci.yml/badge.svg" alt="Build status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0078D4" alt="Platform: Windows 10 and 11">
</p>

<p align="center">
  <img src="assets/screenshots/settings.png" alt="Feather's settings window" width="820">
</p>

Feather keeps the last few minutes of your game in a buffer and writes the last
30 seconds to an MP4 when you press a hotkey. It can also record whole sessions,
take screenshots and trim clips.

There is no account and nothing is uploaded. Feather never connects to the
internet, and clips are ordinary MP4 files in a folder on your disk.

Feather is written in Rust and distributed under the GNU General Public License,
version 3 or later. See [LICENSE](LICENSE).

> [!NOTE]
> The project is new and has not been run on much hardware yet. If it misbehaves
> on yours, please [open an issue](../../issues).

## Features

| Feature | Details |
| --- | --- |
| **Instant replay** | F8 saves the last 30 seconds. Buffer and clip length are configurable. |
| **Full recordings** | Started with a hotkey, or automatically for every game session |
| **Bookmarks** | Set while playing, shown later in the trim editor |
| **Screenshots** | Saved as PNG and copied to the clipboard |
| **Trimming** | Cuts clips without re-encoding |
| **Hardware encoding** | H.264 or HEVC through NVENC, AMF or Quick Sync |
| **Software fallback** | H.264 at up to 720p on machines with no usable hardware encoder |
| **Audio** | Game audio and microphone on separate tracks |
| **Game detection** | Steam, Epic, GOG, the Xbox app, EA, Ubisoft, Riot and Rockstar. Other programs can be added or excluded by hand. |
| **On-screen notice** | A small line when something is saved. It is a normal window on top of the game; Feather does not inject anything into the game process. |
| **featherctl** | A command-line client for scripts and Stream Deck buttons |

## Requirements

- Windows 10 version 1903 or later, or Windows 11, 64-bit
- A GPU with a hardware video encoder is recommended. Most NVIDIA, AMD and
  Intel graphics from the last several years have one. Without it Feather
  encodes on the CPU at up to 720p60, which costs some game performance.
- On Windows N editions, the Media Feature Pack from Microsoft. Feather uses
  the encoders that ship with Windows.

## Installation

Download the zip from the [releases page](../../releases), unpack it anywhere
and run `feather.exe`. There is no installer. Each release has a `.sha256` file
next to it for checking the download.

> [!IMPORTANT]
> The exe is not code-signed, so SmartScreen will warn the first time. Choose
> "More info", then "Run anyway".

To remove Feather, turn off "Start with Windows" in Settings if you enabled it,
quit from the tray and delete the exe. Settings and logs are in
`%APPDATA%\Feather` and `%LOCALAPPDATA%\Feather`.

## Usage

Feather opens its window on start and adds an icon to the tray. Closing the
window does not stop it; quit from the tray menu. The tray icon shows a red dot
while a game is being recorded.

| Key | Action |
| :---: | --- |
| <kbd>F8</kbd> | Save the last 30 seconds |
| <kbd>F9</kbd> | Start or stop a full recording |
| <kbd>F10</kbd> | Bookmark the current moment |
| <kbd>F12</kbd> | Take a screenshot |

Hotkeys are changed in Settings. Keyboard keys and mouse side buttons both
work, with or without Ctrl, Alt, Shift and Win. Feather does not swallow the
key, so the game receives it as well.

Clips are saved to `Videos\Feather` unless you pick another folder. Screenshots
go to a `Screenshots` folder inside it.

## Configuration

Everything can be set from the Settings page. The same settings are stored in
`%APPDATA%\Feather\config.toml` if you prefer a file. All fields are optional.

```toml
output_dir = 'D:\Clips'
fps = 60
bitrate_mbps = 15
resolution = "source"        # or "1440p", "1080p", "720p", "480p"
codec = "h264"               # or "hevc"
encoder = "automatic"        # or "gpu", "cpu"
buffer_seconds = 120
clip_seconds = 30
clip_hotkey = "F8"           # also "Ctrl+Shift+S", "Mouse 4", ...
record_hotkey = "F9"
bookmark_hotkey = "F10"      # "" disables it
screenshot_hotkey = "F12"    # "" disables it
screenshot_clipboard = true
game_notices = true
auto_record = false
desktop_audio = true
microphone = true
```

## featherctl

A running Feather can be controlled from the command line:

```
featherctl status
featherctl save
featherctl record start
featherctl clips
featherctl watch
```

`featherctl` without arguments prints the full list. It talks to Feather over
`127.0.0.1` using one JSON message per line, authenticated by a token stored in
your user profile. The messages are defined in
[`control.rs`](crates/feather-core/src/control.rs).

## Known issues

- Games in exclusive fullscreen may record as a black frame. Use borderless or
  windowed mode.
- The on-screen notice cannot be shown over exclusive fullscreen either. The
  sounds still play.
- Windowed games are recorded including their title bar.
- Desktop audio is everything the PC plays, so Discord and music are included.
- Store (UWP) apps are not detected by name. Game Pass titles generally work.
- Only one game is recorded at a time.
- A game running as administrator can only be recorded if Feather is run as
  administrator too.
- On Windows 10 the yellow capture border drawn by Windows cannot be disabled.

## Building

Rust 1.95 or later, on Windows:

```
cargo build --release
```

The workspace is split into five crates:

| Crate | Contents |
| --- | --- |
| `feather-core` | Buffer, MP4 writing and trimming, config, hotkey parsing. No `unsafe`, no Windows calls. |
| `feather-win` | Capture, Direct3D, encoders, audio, input, tray |
| `feather-ui` | The window, built with [Slint](https://slint.dev) |
| `feather` | The program itself |
| `featherctl` | The command-line client |

Frames are captured with Windows Graphics Capture, converted to NV12 on the GPU
and handed to the encoder without leaving video memory. Encoded video is kept in
a ring of keyframe-aligned chunks. Saving a clip takes references to those
chunks and writes the MP4 on another thread, so it does not stall the recording.
Full recordings are written as fragmented MP4 and lose at most the last second
if the process dies.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). When reporting a bug, please attach the
latest log from `%LOCALAPPDATA%\Feather\logs`. Logs contain file paths, which
include your Windows username.

Security issues should be reported privately as described in
[SECURITY.md](SECURITY.md).

## License

Copyright (C) 2026 JuicyMangoCode

Feather is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. It is distributed without any warranty. See [LICENSE](LICENSE).

Two additional terms apply under section 7 of that license, set out in
[NOTICE](NOTICE). In short: anything built from Feather's code has to show
"Based on Feather by JuicyMangoCode" where it displays its legal notices, such
as an About screen, and a modified version has to be marked as one.

The licenses of the libraries Feather is built with are included in each release
as `THIRD-PARTY-LICENSES.html`.
