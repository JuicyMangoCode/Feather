# Changelog

Notable changes to Feather. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0]

The first release.

### Added

- Instant replay: a rolling buffer of the game, saved as an MP4 on a hotkey. Buffer and
  clip length are adjustable, and long buffers can live on disk instead of in memory.
- Full recordings, started and stopped with a hotkey or made automatically for every game
  session. They are written so that a crash loses at most the last second.
- Bookmarks while playing, shown later in the trim editor.
- Screenshots: a full-size PNG on a hotkey, also copied to the clipboard.
- A notice over the game when a clip, bookmark or screenshot is taken, with a preview
  for screenshots. It is an ordinary window; nothing is placed inside the game.
- Quality presets from 480p to the game's own resolution, with H.264 or HEVC.
- Hardware encoding on NVIDIA, AMD and Intel graphics, with a fallback to the processor
  at up to 720p when there is no hardware encoder or it keeps failing.
- Game and microphone audio on separate tracks.
- Game detection for Steam, Epic, GOG, the Xbox app, EA, Ubisoft, Riot and Rockstar
  libraries, plus lists of programs to always or never record.
- A window with status, a clips browser (search, filters, grid and list views, favorites,
  bulk delete), lossless trimming and settings.
- `featherctl`, a command-line client for scripting a running recorder.
