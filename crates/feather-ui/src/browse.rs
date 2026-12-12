// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Finding clips in the Clips tab: search, filters, sorting and the headings between
//! groups. Pure, so it is tested without a window.

use feather_core::control::ClipEntry;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Kind {
    #[default]
    All,
    Clips,
    Recordings,
    Favorites,
    Bookmarked,
}

impl Kind {
    pub(crate) const LABELS: [(Self, &'static str); 5] = [
        (Self::All, "Everything"),
        (Self::Clips, "Clips"),
        (Self::Recordings, "Recordings"),
        (Self::Favorites, "Favorites"),
        (Self::Bookmarked, "Bookmarked"),
    ];

    pub(crate) fn from_label(label: &str) -> Self {
        Self::LABELS
            .iter()
            .find(|(_, text)| *text == label)
            .map_or(Self::All, |(kind, _)| *kind)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Sort {
    #[default]
    Newest,
    Oldest,
    Largest,
    Name,
}

impl Sort {
    pub(crate) const LABELS: [(Self, &'static str); 4] = [
        (Self::Newest, "Newest first"),
        (Self::Oldest, "Oldest first"),
        (Self::Largest, "Largest first"),
        (Self::Name, "By name"),
    ];

    pub(crate) fn from_label(label: &str) -> Self {
        Self::LABELS
            .iter()
            .find(|(_, text)| *text == label)
            .map_or(Self::Newest, |(sort, _)| *sort)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct View {
    pub(crate) search: String,
    pub(crate) kind: Kind,
    pub(crate) game: Option<String>,
    pub(crate) sort: Sort,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Item<'a> {
    pub(crate) clip: &'a ClipEntry,
    pub(crate) favorite: bool,
    pub(crate) marks: usize,
}

/// The game a clip is of, from the name Feather gave it (`Game 2026-12-09 22-44-31.mp4`).
/// `None` for a clip renamed to something else.
pub(crate) fn game_of(name: &str) -> Option<&str> {
    let bytes = name.as_bytes();
    (1..bytes.len()).find_map(|at| {
        let stamp = bytes.get(at..at + 20)?;
        let shaped = stamp.iter().enumerate().all(|(i, b)| match i {
            0 | 11 => *b == b' ',
            5 | 8 | 14 | 17 => *b == b'-',
            _ => b.is_ascii_digit(),
        });
        shaped.then(|| &name[..at])
    })
}

/// Whether a clip is a whole recording, not a clip cut from the buffer.
pub(crate) fn is_recording(name: &str) -> bool {
    let stem = name.strip_suffix(".mp4").unwrap_or(name);
    let stem = match stem.rsplit_once(" (") {
        Some((before, number)) if number.trim_end_matches(')').parse::<u32>().is_ok() => before,
        _ => stem,
    };
    stem.ends_with(" recording")
}

pub(crate) fn games(clips: &[ClipEntry]) -> Vec<String> {
    let mut games: Vec<String> = clips
        .iter()
        .filter_map(|clip| game_of(&clip.name))
        .map(str::to_owned)
        .collect();
    games.sort_by_key(|game| game.to_lowercase());
    games.dedup();
    games
}

pub(crate) fn arrange<'a>(items: &[Item<'a>], view: &View) -> Vec<Item<'a>> {
    let search = view.search.trim().to_lowercase();
    let mut shown: Vec<Item<'a>> = items
        .iter()
        .filter(|item| {
            let name = &item.clip.name;
            let kind = match view.kind {
                Kind::All => true,
                Kind::Clips => !is_recording(name),
                Kind::Recordings => is_recording(name),
                Kind::Favorites => item.favorite,
                Kind::Bookmarked => item.marks > 0,
            };
            let game = view
                .game
                .as_deref()
                .is_none_or(|game| game_of(name) == Some(game));
            kind && game && (search.is_empty() || name.to_lowercase().contains(&search))
        })
        .copied()
        .collect();
    match view.sort {
        Sort::Newest => shown.sort_by_key(|item| std::cmp::Reverse(item.clip.modified_ms)),
        Sort::Oldest => shown.sort_by_key(|item| item.clip.modified_ms),
        Sort::Largest => shown.sort_by_key(|item| std::cmp::Reverse(item.clip.bytes)),
        Sort::Name => shown.sort_by_key(|item| item.clip.name.to_lowercase()),
    }
    shown
}

/// The heading a clip saved at `modified_ms` goes under, by its age. Only the two date
/// orders have headings; a list by size or name has none.
pub(crate) fn heading(sort: Sort, modified_ms: u64, now_ms: u64) -> &'static str {
    if !matches!(sort, Sort::Newest | Sort::Oldest) {
        return "";
    }
    match now_ms.saturating_sub(modified_ms) / DAY_MS {
        0 => "Last 24 hours",
        1..7 => "This week",
        7..30 => "This month",
        _ => "Older",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn clip(name: &str, bytes: u64, modified_ms: u64) -> ClipEntry {
        ClipEntry {
            name: name.into(),
            path: PathBuf::from(name),
            bytes,
            modified_ms,
        }
    }

    #[test]
    fn games_and_recordings_are_read_from_names() {
        assert_eq!(
            game_of("FiveM_b3751_GTAProcess 2026-12-09 22-44-31 recording.mp4"),
            Some("FiveM_b3751_GTAProcess")
        );
        assert_eq!(game_of("gmod 2026-12-09 09-44-18 (2).mp4"), Some("gmod"));
        assert_eq!(game_of("best ace ever.mp4"), None);
        assert_eq!(game_of("2026-12-09 09-44-18.mp4"), None);
        assert!(is_recording("gmod 2026-12-09 09-41-14 recording.mp4"));
        assert!(is_recording("gmod 2026-12-09 09-41-14 recording (2).mp4"));
        assert!(!is_recording("gmod 2026-12-09 09-44-18.mp4"));
        assert!(!is_recording("my recording of a boss (final).mp4"));
    }

    #[test]
    fn search_filters_and_sorting_combine() {
        let clips = [
            clip("gmod 2026-12-09 09-44-18.mp4", 30, 300),
            clip("gmod 2026-12-09 09-41-14 recording.mp4", 900, 200),
            clip("SkyrimSE 2026-12-10 09-42-11.mp4", 50, 400),
            clip("funny moment.mp4", 10, 100),
        ];
        let items: Vec<Item<'_>> = clips
            .iter()
            .enumerate()
            .map(|(i, clip)| Item {
                clip,
                favorite: i == 3,
                marks: usize::from(i == 0),
            })
            .collect();
        let names = |view: &View| -> Vec<&str> {
            arrange(&items, view)
                .iter()
                .map(|item| item.clip.name.as_str())
                .collect()
        };
        assert_eq!(
            names(&View::default())[0],
            "SkyrimSE 2026-12-10 09-42-11.mp4"
        );
        assert_eq!(
            names(&View {
                sort: Sort::Largest,
                ..View::default()
            })[0],
            "gmod 2026-12-09 09-41-14 recording.mp4"
        );
        assert_eq!(
            names(&View {
                game: Some("gmod".into()),
                kind: Kind::Clips,
                ..View::default()
            }),
            ["gmod 2026-12-09 09-44-18.mp4"]
        );
        assert_eq!(
            names(&View {
                search: " FUNNY ".into(),
                ..View::default()
            }),
            ["funny moment.mp4"]
        );
        assert_eq!(
            names(&View {
                kind: Kind::Favorites,
                ..View::default()
            }),
            ["funny moment.mp4"]
        );
        assert_eq!(
            names(&View {
                kind: Kind::Bookmarked,
                ..View::default()
            }),
            ["gmod 2026-12-09 09-44-18.mp4"]
        );
        assert_eq!(games(&clips), ["gmod", "SkyrimSE"]);
    }

    #[test]
    fn headings_go_by_age_and_only_for_date_orders() {
        let now = 100 * DAY_MS;
        assert_eq!(heading(Sort::Newest, now - 1000, now), "Last 24 hours");
        assert_eq!(heading(Sort::Newest, now - 3 * DAY_MS, now), "This week");
        assert_eq!(heading(Sort::Oldest, now - 10 * DAY_MS, now), "This month");
        assert_eq!(heading(Sort::Newest, now - 60 * DAY_MS, now), "Older");
        assert_eq!(heading(Sort::Largest, now, now), "");
    }
}
