// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Choosing which window (or screen) to record.
//!
//! Candidates are scored with fixed weights whose magnitudes encode priority: a user's
//! explicit choice outranks everything, then the preferred capture kind, then staying on
//! the current target (to avoid flapping), then focus, with visible size as a tie-breaker.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateKind {
    Window,
    Screen,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub id: u64,
    pub process_id: u32,
    pub kind: CandidateKind,
    pub title: String,
    pub focused: bool,
    pub minimized: bool,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScoreContext {
    /// Candidates the user asked for (for example via a "switch to this game" action).
    pub hinted: Vec<u64>,
    pub avoided: Vec<u64>,
    pub prefer_windows: bool,
    pub current: Option<(u64, u32)>,
}

pub mod weights {
    pub const HINTED: i64 = 100_000;
    pub const AVOIDED: i64 = -100_000;
    pub const PREFERRED_KIND: i64 = 50_000;
    pub const CURRENT: i64 = 20_000;
    pub const DISTINCT_PROCESS: i64 = 10_000;
    pub const FOCUSED: i64 = 5_000;
    pub const SIZE_CAP: i64 = 4_000;
}

#[must_use]
pub fn score(candidate: &Candidate, ctx: &ScoreContext) -> i64 {
    let mut total = 0;
    if ctx.hinted.contains(&candidate.id) {
        total += weights::HINTED;
    }
    if ctx.avoided.contains(&candidate.id) {
        total += weights::AVOIDED;
    }
    let preferred = match candidate.kind {
        CandidateKind::Window => ctx.prefer_windows,
        CandidateKind::Screen => !ctx.prefer_windows,
    };
    if preferred {
        total += weights::PREFERRED_KIND;
    }
    let is_current = ctx.current.is_some_and(|(id, _)| id == candidate.id);
    if is_current {
        total += weights::CURRENT;
    }
    let sibling_of_current = ctx
        .current
        .is_some_and(|(id, pid)| id != candidate.id && pid != 0 && pid == candidate.process_id);
    if !sibling_of_current {
        total += weights::DISTINCT_PROCESS;
    }
    if candidate.focused {
        total += weights::FOCUSED;
    }
    if !candidate.minimized {
        total += (i64::from(candidate.width) + i64::from(candidate.height)).min(weights::SIZE_CAP);
    }
    total
}

/// Whether recording should move from `current` to `other`: the window in front is at
/// least twice the size of the one being recorded, which isn't in front. That is a game's
/// real window opening after its console, splash screen or launcher was picked first.
/// Two games side by side never trade places this way, and neither do windows of similar
/// size.
#[must_use]
pub fn outgrows(other: &Candidate, current: &Candidate) -> bool {
    let area = |c: &Candidate| u64::from(c.width) * u64::from(c.height);
    other.id != current.id
        && other.focused
        && !other.minimized
        && !current.focused
        && area(other) >= 2 * area(current)
}

/// Returns the best candidate, or `None` if there are none. Ties keep the earlier candidate.
#[must_use]
pub fn best<'a>(candidates: &'a [Candidate], ctx: &ScoreContext) -> Option<&'a Candidate> {
    candidates
        .iter()
        .fold(None, |best: Option<(&Candidate, i64)>, c| {
            let s = score(c, ctx);
            match best {
                Some((_, top)) if top >= s => best,
                _ => Some((c, s)),
            }
        })
        .map(|(c, _)| c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, pid: u32) -> Candidate {
        Candidate {
            id,
            process_id: pid,
            kind: CandidateKind::Window,
            title: format!("w{id}"),
            focused: false,
            minimized: false,
            width: 1920,
            height: 1080,
        }
    }

    fn ctx() -> ScoreContext {
        ScoreContext {
            prefer_windows: true,
            ..ScoreContext::default()
        }
    }

    #[test]
    fn fullhd_unfocused_window_scores_like_observed() {
        assert_eq!(score(&window(1, 10), &ctx()), 50_000 + 10_000 + 3_000);
    }

    #[test]
    fn hint_beats_everything_and_avoid_loses() {
        let mut c = ctx();
        c.hinted = vec![2];
        c.avoided = vec![1];
        let mut a = window(1, 10);
        a.focused = true;
        let b = window(2, 20);
        assert_eq!(best(&[a, b], &c).map(|x| x.id), Some(2));
    }

    #[test]
    fn focus_breaks_ties() {
        let a = window(1, 10);
        let mut b = window(2, 20);
        b.focused = true;
        assert_eq!(best(&[a, b], &ctx()).map(|x| x.id), Some(2));
    }

    #[test]
    fn current_target_is_sticky_against_focus() {
        let mut c = ctx();
        c.current = Some((1, 10));
        let a = window(1, 10);
        let mut b = window(2, 20);
        b.focused = true;
        assert_eq!(best(&[a, b], &c).map(|x| x.id), Some(1));
    }

    #[test]
    fn minimized_gets_no_size_points() {
        let mut a = window(1, 10);
        a.minimized = true;
        assert_eq!(score(&a, &ctx()), 60_000);
    }

    #[test]
    fn empty_has_no_best() {
        assert!(best(&[], &ctx()).is_none());
    }

    #[test]
    fn the_real_window_takes_over_from_a_console() {
        let console = Candidate {
            width: 1886,
            height: 310,
            ..window(1, 7)
        };
        let game = Candidate {
            width: 1920,
            height: 1080,
            focused: true,
            ..window(2, 7)
        };
        assert!(outgrows(&game, &console));
        assert!(!outgrows(&console, &game));
        let focused_console = Candidate {
            focused: true,
            ..console.clone()
        };
        let unfocused_game = Candidate {
            focused: false,
            ..game.clone()
        };
        assert!(!outgrows(&unfocused_game, &focused_console));
        let other_game = Candidate {
            focused: true,
            ..game.clone()
        };
        assert!(!outgrows(
            &other_game,
            &Candidate {
                id: 3,
                ..unfocused_game
            }
        ));
        assert!(!outgrows(
            &Candidate {
                minimized: true,
                ..game
            },
            &console
        ));
    }
}
