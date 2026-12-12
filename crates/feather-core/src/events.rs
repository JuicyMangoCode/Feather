// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Turning bursts of game events into clips.
//!
//! Events closer together than `merge_window` form one group. Each group becomes one clip
//! spanning from `pre_roll` before its first event to `post_roll` after its last, capped at
//! `max_length` (keeping the end, where the latest action is).

use std::time::Duration;

use crate::time::MediaTime;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameEvent {
    pub at: MediaTime,
    pub kind: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupingRules {
    pub merge_window: Duration,
    pub pre_roll: Duration,
    pub post_roll: Duration,
    pub max_length: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventGroup {
    pub events: Vec<GameEvent>,
    pub start: MediaTime,
    pub end: MediaTime,
}

/// Groups events. Input order does not matter; output groups are in time order.
#[must_use]
pub fn group_events(mut events: Vec<GameEvent>, rules: GroupingRules) -> Vec<EventGroup> {
    events.sort_by_key(|e| e.at);
    let mut groups: Vec<Vec<GameEvent>> = Vec::new();
    for event in events {
        match groups.last_mut() {
            Some(group)
                if group.last().is_some_and(|last| {
                    event.at.saturating_since(last.at) <= rules.merge_window
                }) =>
            {
                group.push(event);
            }
            _ => groups.push(vec![event]),
        }
    }
    groups
        .into_iter()
        .filter_map(|events| {
            let first = events.first()?.at;
            let last = events.last()?.at;
            let end = last + rules.post_roll;
            let start = (first - rules.pre_roll).max(end - rules.max_length);
            Some(EventGroup { events, start, end })
        })
        .collect()
}

/// Whether a group is complete: no further event can join it after `now`.
#[must_use]
pub fn is_settled(group: &EventGroup, now: MediaTime, rules: GroupingRules) -> bool {
    group
        .events
        .last()
        .is_some_and(|last| now.saturating_since(last.at) > rules.merge_window.max(rules.post_roll))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(secs: u64) -> GameEvent {
        GameEvent {
            at: MediaTime::ZERO + Duration::from_secs(secs),
            kind: "kill".into(),
        }
    }

    fn rules() -> GroupingRules {
        GroupingRules {
            merge_window: Duration::from_secs(8),
            pre_roll: Duration::from_secs(10),
            post_roll: Duration::from_secs(3),
            max_length: Duration::from_mins(1),
        }
    }

    #[test]
    fn burst_becomes_one_clip() {
        let g = group_events(vec![ev(100), ev(104), ev(110)], rules());
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].start, MediaTime::ZERO + Duration::from_secs(90));
        assert_eq!(g[0].end, MediaTime::ZERO + Duration::from_secs(113));
    }

    #[test]
    fn far_apart_events_split() {
        let g = group_events(vec![ev(100), ev(200)], rules());
        assert_eq!(g.len(), 2);
    }

    #[test]
    fn unsorted_input() {
        let g = group_events(vec![ev(110), ev(100), ev(104)], rules());
        assert_eq!(g.len(), 1);
        assert_eq!(
            g[0].events.first().map(|e| e.at),
            Some(MediaTime::ZERO + Duration::from_secs(100))
        );
    }

    #[test]
    fn long_chain_capped_keeps_the_end() {
        let events: Vec<_> = (0..20).map(|i| ev(100 + i * 7)).collect();
        let g = group_events(events, rules());
        assert_eq!(g.len(), 1);
        assert_eq!(
            g[0].end.saturating_since(g[0].start),
            Duration::from_mins(1)
        );
        assert_eq!(
            g[0].end,
            MediaTime::ZERO + Duration::from_secs(100 + 19 * 7 + 3)
        );
    }

    #[test]
    fn settles_after_window() {
        let g = &group_events(vec![ev(100)], rules())[0];
        assert!(!is_settled(
            g,
            MediaTime::ZERO + Duration::from_secs(105),
            rules()
        ));
        assert!(is_settled(
            g,
            MediaTime::ZERO + Duration::from_secs(109),
            rules()
        ));
    }

    #[test]
    fn empty_input() {
        assert_eq!(group_events(Vec::new(), rules()), Vec::new());
    }
}
