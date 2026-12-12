// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! A rolling buffer of encoded packets, stored as whole chunks.
//!
//! Video is chunked at keyframes, so every chunk is one GOP that a decoder can start from.
//! Eviction always drops a complete chunk, which guarantees the oldest data in the ring
//! still begins on a keyframe. A [`Snapshot`] holds `Arc`s to the chunks it covers, so a
//! clip can be written on another thread while recording keeps pushing and evicting.
//!
//! Sealed chunks can be moved out of memory: [`GopRing::next_to_spill`] hands out the
//! oldest chunk still in memory, something else copies its payload elsewhere (a
//! memory-mapped file) and [`GopRing::replace_spilled`] swaps the copy in. Packet payloads
//! are reference-counted `Bytes` either way, so readers never know the difference, and a
//! snapshot taken before the swap keeps the old copy alive until it is done.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use crate::packet::EncodedPacket;
use crate::time::MediaTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkPolicy {
    Keyframe,
    /// Start a new chunk at the first keyframe after the current chunk reaches this length.
    /// Use for audio, where every packet is a keyframe.
    Span(Duration),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingLimits {
    /// The ring keeps at least this much media once it has it, evicting older chunks.
    pub max_duration: Duration,
    /// Ceiling on payload held in memory. Older in-memory chunks are evicted to stay
    /// under it.
    pub max_bytes: usize,
    /// Ceiling on payload moved out of memory. Older moved chunks are evicted to stay
    /// under it.
    pub max_spilled_bytes: usize,
}

impl RingLimits {
    /// Memory only: nothing is moved out, so there is no ceiling for moved chunks.
    #[must_use]
    pub const fn memory(max_duration: Duration, max_bytes: usize) -> Self {
        Self {
            max_duration,
            max_bytes,
            max_spilled_bytes: usize::MAX,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gop {
    packets: Vec<EncodedPacket>,
    bytes: usize,
    spilled: bool,
}

impl Gop {
    fn new(first: EncodedPacket) -> Self {
        debug_assert!(first.keyframe, "a chunk must start with a keyframe");
        let bytes = first.data.len();
        Self {
            packets: vec![first],
            bytes,
            spilled: false,
        }
    }

    #[must_use]
    pub fn is_spilled(&self) -> bool {
        self.spilled
    }

    /// The same chunk with its payloads taken from `payload`, which must hold every
    /// packet's data back to back, in order. `None` if the length does not match.
    #[must_use]
    pub fn spilled_into(&self, payload: &bytes::Bytes) -> Option<Self> {
        if payload.len() != self.bytes {
            return None;
        }
        let mut at = 0;
        let packets = self
            .packets
            .iter()
            .map(|packet| {
                let len = packet.data.len();
                let moved = EncodedPacket {
                    data: payload.slice(at..at + len),
                    ..packet.clone()
                };
                at += len;
                moved
            })
            .collect();
        Some(Self {
            packets,
            bytes: self.bytes,
            spilled: true,
        })
    }

    fn push(&mut self, packet: EncodedPacket) {
        self.bytes += packet.data.len();
        self.packets.push(packet);
    }

    #[must_use]
    pub fn start(&self) -> MediaTime {
        self.packets.first().map_or(MediaTime::ZERO, |p| p.pts)
    }

    #[must_use]
    pub fn end(&self) -> MediaTime {
        self.packets
            .last()
            .map_or(MediaTime::ZERO, EncodedPacket::end)
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bytes
    }

    #[must_use]
    pub fn packets(&self) -> &[EncodedPacket] {
        &self.packets
    }

    fn last_dts(&self) -> Option<MediaTime> {
        self.packets.last().map(|p| p.dts)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum PushOutcome {
    Stored,
    /// The ring is waiting for a keyframe to begin a chunk; the packet was dropped.
    AwaitingKeyframe,
    /// The packet's decode time went backwards; it was dropped to keep the ring ordered.
    OutOfOrder,
    /// One chunk grew past the memory ceiling on its own (keyframes stopped arriving).
    /// The ring was cleared and now waits for the next keyframe.
    ChunkOverflow,
}

#[derive(Debug)]
pub struct GopRing {
    policy: ChunkPolicy,
    limits: RingLimits,
    sealed: VecDeque<Arc<Gop>>,
    open: Option<Gop>,
    memory_bytes: usize,
    spilled_bytes: usize,
}

impl GopRing {
    #[must_use]
    pub fn new(policy: ChunkPolicy, limits: RingLimits) -> Self {
        Self {
            policy,
            limits,
            sealed: VecDeque::new(),
            open: None,
            memory_bytes: 0,
            spilled_bytes: 0,
        }
    }

    #[must_use]
    pub fn limits(&self) -> RingLimits {
        self.limits
    }

    /// Changes the limits; a shorter buffer or a lower ceiling evicts at once. Nothing
    /// already held is lost otherwise, so a running session can be resized in place.
    pub fn set_limits(&mut self, limits: RingLimits) {
        self.limits = limits;
        self.evict();
    }

    #[must_use]
    pub fn next_to_spill(&self) -> Option<Arc<Gop>> {
        self.sealed.iter().find(|g| !g.spilled).cloned()
    }

    /// Swaps in `moved`, a copy of `original` whose payload lives outside memory. `false`
    /// if `original` is no longer in the ring (evicted meanwhile), in which case nothing
    /// changes and `moved` is dropped.
    pub fn replace_spilled(&mut self, original: &Arc<Gop>, moved: Gop) -> bool {
        let Some(slot) = self.sealed.iter_mut().find(|g| Arc::ptr_eq(g, original)) else {
            return false;
        };
        if slot.spilled || !moved.spilled || moved.bytes != slot.bytes {
            return false;
        }
        self.memory_bytes -= moved.bytes;
        self.spilled_bytes += moved.bytes;
        *slot = Arc::new(moved);
        self.evict();
        true
    }

    pub fn push(&mut self, packet: EncodedPacket) -> PushOutcome {
        if let Some(last) = self.open.as_ref().and_then(Gop::last_dts)
            && packet.dts < last
        {
            return PushOutcome::OutOfOrder;
        }

        let packet_bytes = packet.data.len();
        match self.open.take() {
            None if !packet.keyframe => return PushOutcome::AwaitingKeyframe,
            None => self.open = Some(Gop::new(packet)),
            Some(open) if self.should_seal(&open, &packet) => {
                self.sealed.push_back(Arc::new(open));
                self.open = Some(Gop::new(packet));
            }
            Some(mut open) => {
                open.push(packet);
                self.open = Some(open);
            }
        }
        self.memory_bytes += packet_bytes;

        if self
            .open
            .as_ref()
            .is_some_and(|g| g.byte_len() > self.limits.max_bytes)
        {
            self.clear();
            return PushOutcome::ChunkOverflow;
        }
        self.evict();
        PushOutcome::Stored
    }

    fn should_seal(&self, open: &Gop, next: &EncodedPacket) -> bool {
        next.keyframe
            && match self.policy {
                ChunkPolicy::Keyframe => true,
                ChunkPolicy::Span(span) => next.pts.saturating_since(open.start()) >= span,
            }
    }

    /// Drops the oldest chunks while the rest still cover `max_duration`, or while the
    /// oldest chunk's kind of storage (memory or moved out) is over its ceiling. The open
    /// chunk is never evicted.
    ///
    /// Memory over its ceiling while the oldest chunk has been moved out (the mover is
    /// behind) does not evict: that would only cut moved chunks and free no memory.
    fn evict(&mut self) {
        let Some(end) = self.end() else { return };
        while let Some(front) = self.sealed.front() {
            let next_start = self
                .sealed
                .get(1)
                .map(|g| g.start())
                .or_else(|| self.open.as_ref().map(Gop::start));
            let Some(next_start) = next_start else { break };

            let covered_without_front =
                end.saturating_since(next_start) >= self.limits.max_duration;
            let over_budget = if front.spilled {
                self.spilled_bytes > self.limits.max_spilled_bytes
            } else {
                self.memory_bytes > self.limits.max_bytes
            };
            if !(covered_without_front || over_budget) {
                break;
            }
            if front.spilled {
                self.spilled_bytes -= front.byte_len();
            } else {
                self.memory_bytes -= front.byte_len();
            }
            self.sealed.pop_front();
        }
    }

    #[must_use]
    pub fn start(&self) -> Option<MediaTime> {
        self.sealed
            .front()
            .map(|g| g.start())
            .or_else(|| self.open.as_ref().map(Gop::start))
    }

    #[must_use]
    pub fn end(&self) -> Option<MediaTime> {
        self.open
            .as_ref()
            .map(Gop::end)
            .or_else(|| self.sealed.back().map(|g| g.end()))
    }

    #[must_use]
    pub fn span(&self) -> Duration {
        match (self.start(), self.end()) {
            (Some(start), Some(end)) => end.saturating_since(start),
            _ => Duration::ZERO,
        }
    }

    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.memory_bytes + self.spilled_bytes
    }

    #[must_use]
    pub fn memory_bytes(&self) -> usize {
        self.memory_bytes
    }

    #[must_use]
    pub fn spilled_bytes(&self) -> usize {
        self.spilled_bytes
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.open.is_none() && self.sealed.is_empty()
    }

    pub fn clear(&mut self) {
        self.sealed.clear();
        self.open = None;
        self.memory_bytes = 0;
        self.spilled_bytes = 0;
    }

    #[must_use]
    pub fn newest_chunk_start(&self) -> Option<MediaTime> {
        self.open
            .as_ref()
            .map(Gop::start)
            .or_else(|| self.sealed.back().map(|g| g.start()))
    }

    /// Copies of every packet presented after `after` (all of them for `None`), oldest
    /// first. Walks back from the newest chunk, so following a live stream costs only what
    /// is new. Payloads are reference-counted, not copied.
    #[must_use]
    pub fn packets_after(&self, after: Option<MediaTime>) -> Vec<EncodedPacket> {
        let is_new = |p: &&EncodedPacket| after.is_none_or(|t| p.pts > t);
        let mut newest_first: Vec<&Gop> = Vec::new();
        for gop in self
            .open
            .iter()
            .chain(self.sealed.iter().rev().map(AsRef::as_ref))
        {
            newest_first.push(gop);
            if after.is_some_and(|t| gop.start() <= t) {
                break;
            }
        }
        newest_first
            .into_iter()
            .rev()
            .flat_map(|gop| gop.packets().iter().filter(is_new).cloned())
            .collect()
    }

    /// Captures the chunks needed to present `[start, end)`.
    ///
    /// The snapshot begins at the start of the chunk containing `start`, so it always opens
    /// on a keyframe at or before the requested time. Sealed chunks are shared, not copied;
    /// the open chunk's packet list is cloned (its payloads are reference-counted).
    #[must_use]
    pub fn snapshot(&self, start: MediaTime, end: MediaTime) -> Snapshot {
        let open = self.open.as_ref().map(|g| Arc::new(g.clone()));
        let all = self.sealed.iter().cloned().chain(open);

        // Keep the last chunk that starts at or before `start`, and everything after it.
        let mut chunks: Vec<Arc<Gop>> = Vec::new();
        for gop in all {
            if gop.start() <= start {
                chunks.clear();
            }
            if gop.start() < end {
                chunks.push(gop);
            }
        }
        chunks.retain(|g| g.end() > start);
        Snapshot { chunks, end }
    }
}

/// An immutable view of part of a [`GopRing`], safe to send to a writer thread.
#[derive(Clone, Debug)]
pub struct Snapshot {
    chunks: Vec<Arc<Gop>>,
    end: MediaTime,
}

impl Snapshot {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.packets().next().is_none()
    }

    #[must_use]
    pub fn start(&self) -> Option<MediaTime> {
        self.chunks.first().map(|g| g.start())
    }

    #[must_use]
    pub fn payload_bytes(&self) -> u64 {
        self.packets().map(|p| p.data.len() as u64).sum()
    }

    pub fn packets(&self) -> impl Iterator<Item = &EncodedPacket> {
        let end = self.end;
        self.chunks
            .iter()
            .flat_map(|g| g.packets())
            .take_while(move |p| p.pts < end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use proptest::prelude::*;

    const FRAME: Duration = Duration::from_nanos(16_666_667);

    fn pkt(index: u32, keyframe: bool, size: usize) -> EncodedPacket {
        let pts = MediaTime::ZERO + FRAME * index;
        EncodedPacket {
            pts,
            dts: pts,
            duration: FRAME,
            keyframe,
            data: Bytes::from(vec![0; size]),
        }
    }

    fn limits(secs: u64) -> RingLimits {
        RingLimits::memory(Duration::from_secs(secs), usize::MAX)
    }

    /// A packet whose payload says which frame it is, to check content after spilling.
    fn marked(index: u32, keyframe: bool) -> EncodedPacket {
        let mut packet = pkt(index, keyframe, 0);
        packet.data = Bytes::from(index.to_le_bytes().repeat(25));
        packet
    }

    /// Moves the next chunk out, the way the disk store does (into one new buffer).
    fn spill_one(ring: &mut GopRing) -> bool {
        let Some(gop) = ring.next_to_spill() else {
            return false;
        };
        let payload: Vec<u8> = gop.packets().iter().flat_map(|p| p.data.to_vec()).collect();
        let moved = gop
            .spilled_into(&Bytes::from(payload))
            .expect("same length");
        ring.replace_spilled(&gop, moved)
    }

    #[test]
    fn spilled_chunks_read_the_same_and_move_their_bytes() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(60));
        for i in 0..100 {
            let _ = ring.push(marked(i, i % 10 == 0));
        }
        let before: Vec<EncodedPacket> = ring.packets_after(None);
        let early = ring.snapshot(MediaTime::ZERO, MediaTime::ZERO + FRAME * 100);
        let total = ring.byte_len();
        let mut moved = 0;
        while spill_one(&mut ring) {
            moved += 1;
        }
        assert_eq!(moved, 9);
        assert_eq!(ring.byte_len(), total);
        assert_eq!(ring.memory_bytes(), 10 * 100);
        assert_eq!(ring.spilled_bytes(), 90 * 100);
        assert_eq!(
            ring.packets_after(None),
            before,
            "same packets, same content"
        );
        assert_eq!(early.packets().count(), 100);
        assert!(early.packets().zip(&before).all(|(a, b)| a == b));
    }

    #[test]
    fn replacing_an_evicted_chunk_changes_nothing() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(1));
        for i in 0..30 {
            let _ = ring.push(marked(i, i % 10 == 0));
        }
        let gop = ring.next_to_spill().expect("sealed chunk");
        for i in 30..200 {
            let _ = ring.push(marked(i, i % 10 == 0));
        }
        let payload: Vec<u8> = gop.packets().iter().flat_map(|p| p.data.to_vec()).collect();
        let moved = gop.spilled_into(&Bytes::from(payload)).expect("length");
        let bytes = ring.byte_len();
        assert!(!ring.replace_spilled(&gop, moved));
        assert_eq!(ring.byte_len(), bytes);
        assert_eq!(ring.spilled_bytes(), 0);
    }

    #[test]
    fn a_wrong_length_payload_is_refused() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(60));
        for i in 0..20 {
            let _ = ring.push(marked(i, i % 10 == 0));
        }
        let gop = ring.next_to_spill().expect("sealed");
        assert!(gop.spilled_into(&Bytes::from(vec![0u8; 3])).is_none());
    }

    #[test]
    fn each_ceiling_evicts_its_own_kind() {
        let mut ring = GopRing::new(
            ChunkPolicy::Keyframe,
            RingLimits {
                max_duration: Duration::from_hours(1),
                max_bytes: usize::MAX,
                max_spilled_bytes: 3 * 1000,
            },
        );
        for i in 0..100 {
            let _ = ring.push(marked(i, i % 10 == 0));
            while spill_one(&mut ring) {}
        }
        assert_eq!(ring.spilled_bytes(), 3 * 1000, "moved chunks capped");
        assert_eq!(ring.memory_bytes(), 1000, "only the open chunk in memory");
        assert!(ring.packets_after(None)[0].keyframe);

        // Memory over its ceiling while the oldest chunk was moved out: nothing is cut,
        // because cutting moved chunks frees no memory.
        let mut ring = GopRing::new(
            ChunkPolicy::Keyframe,
            RingLimits {
                max_duration: Duration::from_hours(1),
                max_bytes: 2500,
                max_spilled_bytes: usize::MAX,
            },
        );
        for i in 0..20 {
            let _ = ring.push(marked(i, i % 10 == 0));
        }
        assert!(spill_one(&mut ring));
        for i in 20..60 {
            let _ = ring.push(marked(i, i % 10 == 0));
        }
        assert_eq!(ring.spilled_bytes(), 1000, "the moved chunk stays");
        assert!(ring.memory_bytes() > 2500, "memory waits for the mover");
    }

    #[test]
    fn limits_change_in_place() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(10));
        feed(&mut ring, 60 * 20, 60);
        assert!(ring.span() >= Duration::from_secs(10));
        ring.set_limits(limits(3));
        assert!(
            ring.span() < Duration::from_secs(5),
            "shorter evicts at once"
        );
        assert!(ring.packets_after(None)[0].keyframe);
        ring.set_limits(limits(30));
        for i in 0..60 * 20 {
            let _ = ring.push(pkt(60 * 20 + i, i % 60 == 0, 100));
        }
        assert!(
            ring.span() > Duration::from_secs(20),
            "longer keeps growing"
        );
    }

    fn feed(ring: &mut GopRing, frames: u32, gop: u32) {
        for i in 0..frames {
            let _ = ring.push(pkt(i, i % gop == 0, 100));
        }
    }

    #[test]
    fn packets_after_follows_a_live_stream_without_gaps_or_repeats() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(10));
        feed(&mut ring, 100, 30);
        assert_eq!(
            ring.newest_chunk_start(),
            Some(MediaTime::ZERO + FRAME * 90)
        );

        let start = ring.newest_chunk_start().expect("data");
        let first = ring.packets_after(Some(start - Duration::from_nanos(1)));
        assert_eq!(first.len(), 10);
        assert!(first[0].keyframe);

        let mut cursor = first.last().map(|p| p.pts);
        let mut seen = first.len();
        for i in 100..250 {
            let _ = ring.push(pkt(i, i % 30 == 0, 100));
            if i % 7 == 0 {
                let new = ring.packets_after(cursor);
                for pair in new.windows(2) {
                    assert_eq!(pair[1].pts.saturating_since(pair[0].pts), FRAME, "no gaps");
                }
                if let (Some(c), Some(p)) = (cursor, new.first()) {
                    assert_eq!(
                        p.pts.saturating_since(c),
                        FRAME,
                        "continues right after the cursor"
                    );
                }
                seen += new.len();
                cursor = new.last().map(|p| p.pts).or(cursor);
            }
        }
        seen += ring.packets_after(cursor).len();
        assert_eq!(seen, 160, "every frame from 90 to 249 exactly once");
        // 250 frames at 60 fps fit the 10 s limit, so everything is still there.
        assert_eq!(ring.packets_after(None).len(), 250);
    }

    #[test]
    fn waits_for_first_keyframe() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(10));
        assert_eq!(ring.push(pkt(0, false, 1)), PushOutcome::AwaitingKeyframe);
        assert!(ring.is_empty());
        assert_eq!(ring.push(pkt(1, true, 1)), PushOutcome::Stored);
        assert!(!ring.is_empty());
    }

    #[test]
    fn rejects_out_of_order() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(10));
        assert_eq!(ring.push(pkt(5, true, 1)), PushOutcome::Stored);
        assert_eq!(ring.push(pkt(4, false, 1)), PushOutcome::OutOfOrder);
    }

    #[test]
    fn evicts_whole_gops_but_keeps_max_duration() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(10));
        feed(&mut ring, 60 * 30, 120); // 30 s of video, 2 s GOPs
        assert!(ring.span() >= Duration::from_secs(10));
        assert!(
            ring.span() < Duration::from_secs(12),
            "span {:?}",
            ring.span()
        );
        let snap = ring.snapshot(MediaTime::ZERO, MediaTime::from_nanos(i64::MAX));
        assert!(snap.packets().next().is_some_and(|p| p.keyframe));
    }

    #[test]
    fn respects_memory_ceiling() {
        let lim = RingLimits::memory(Duration::from_hours(1), 10_000);
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, lim);
        feed(&mut ring, 1000, 10); // 100 bytes a frame, 1000-byte GOPs
        assert!(ring.byte_len() <= 10_000);
    }

    #[test]
    fn oversized_chunk_resets() {
        let lim = RingLimits::memory(Duration::from_mins(1), 500);
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, lim);
        let mut last = PushOutcome::Stored;
        for i in 0..10 {
            last = ring.push(pkt(i, i == 0, 100));
        }
        assert_eq!(last, PushOutcome::AwaitingKeyframe);
        assert!(ring.is_empty());
    }

    #[test]
    fn snapshot_starts_on_keyframe_at_or_before_request() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(60));
        feed(&mut ring, 600, 120);
        // Ask for a start in the middle of the GOP that begins at frame 240.
        let start = MediaTime::ZERO + FRAME * 300;
        let end = MediaTime::ZERO + FRAME * 500;
        let snap = ring.snapshot(start, end);
        let first = snap.packets().next().expect("non-empty");
        assert!(first.keyframe);
        assert_eq!(first.pts, MediaTime::ZERO + FRAME * 240);
        let last = snap.packets().last().expect("non-empty");
        assert!(last.pts < end);
    }

    #[test]
    fn snapshot_survives_eviction() {
        let mut ring = GopRing::new(ChunkPolicy::Keyframe, limits(2));
        feed(&mut ring, 240, 60);
        let snap = ring.snapshot(MediaTime::ZERO, MediaTime::from_nanos(i64::MAX));
        let before = snap.packets().count();
        for i in 240..2000 {
            let _ = ring.push(pkt(i, i % 60 == 0, 100));
        }
        assert_eq!(
            snap.packets().count(),
            before,
            "pinned chunks must not change"
        );
    }

    #[test]
    fn span_policy_groups_audio() {
        let mut ring = GopRing::new(ChunkPolicy::Span(Duration::from_secs(1)), limits(60));
        for i in 0..600 {
            let _ = ring.push(pkt(i, true, 10));
        }
        assert!(
            ring.sealed.len() >= 9 && ring.sealed.len() <= 10,
            "{}",
            ring.sealed.len()
        );
    }

    proptest! {
        #[test]
        fn spilling_and_resizing_keep_the_books(
            steps in proptest::collection::vec((0u8..4, 1u32..40), 1..200),
        ) {
            let mut ring = GopRing::new(
                ChunkPolicy::Keyframe,
                RingLimits { max_duration: Duration::from_secs(2), max_bytes: 20_000, max_spilled_bytes: 30_000 },
            );
            let mut frame = 0u32;
            for (action, amount) in steps {
                match action {
                    0 | 1 => for _ in 0..amount {
                        let _ = ring.push(pkt(frame, frame.is_multiple_of(12), 300));
                        frame += 1;
                    },
                    2 => { let _ = spill_one(&mut ring); }
                    _ => ring.set_limits(RingLimits {
                        max_duration: Duration::from_millis(u64::from(amount) * 100),
                        max_bytes: 20_000,
                        max_spilled_bytes: 30_000,
                    }),
                }
                let packets = ring.packets_after(None);
                let total: usize = packets.iter().map(|p| p.data.len()).sum();
                prop_assert_eq!(ring.byte_len(), total);
                prop_assert!(packets.first().is_none_or(|p| p.keyframe));
                prop_assert!(packets.windows(2).all(|w| w[0].pts < w[1].pts));
                prop_assert!(ring.spilled_bytes() <= 30_000);
            }
        }
    }

    proptest! {
        #[test]
        fn invariants_hold(
            sizes in proptest::collection::vec(1usize..5_000, 1..800),
            gop in 1u32..240,
            max_secs in 1u64..20,
            max_bytes in 10_000usize..2_000_000,
        ) {
            let lim = RingLimits::memory(Duration::from_secs(max_secs), max_bytes);
            let mut ring = GopRing::new(ChunkPolicy::Keyframe, lim);
            for (i, size) in (0u32..).zip(&sizes) {
                let _ = ring.push(pkt(i, i % gop == 0, *size));
                if ring.sealed.len() > 1 {
                    prop_assert!(ring.byte_len() <= max_bytes);
                }
            }
            let snap = ring.snapshot(MediaTime::ZERO, MediaTime::from_nanos(i64::MAX));
            let mut prev: Option<MediaTime> = None;
            for (n, p) in snap.packets().enumerate() {
                if n == 0 { prop_assert!(p.keyframe); }
                if let Some(prev) = prev { prop_assert!(p.dts > prev); }
                prev = Some(p.dts);
            }
            let total: usize = ring.sealed.iter().map(|g| g.byte_len()).sum::<usize>()
                + ring.open.as_ref().map_or(0, Gop::byte_len);
            prop_assert_eq!(total, ring.byte_len());
        }
    }
}
