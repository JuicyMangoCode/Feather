// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The disk side of the rolling buffer: memory-mapped segment files.
//!
//! Sealed GOPs are copied into 64 MiB segment files on the clips drive and their packets
//! re-pointed at the copy (see [`feather_core::GopRing::replace_spilled`]). The files are
//! mapped whole, so the copy is a `memcpy` into the page cache and Windows writes it out
//! (or not, for a short buffer: the files are marked temporary) and drops it from RAM
//! under memory pressure.
//!
//! Every packet payload in a segment holds the segment through its `Bytes` owner, so a
//! segment is reused only once nothing points into it any more: an evicted GOP lets its
//! segment go, a clip being saved keeps it. When every segment is busy (a long save while
//! the ring wraps), a new one is created; spare segments beyond a couple are closed again.
//!
//! The files are opened delete-on-close: Windows removes them when the last handle goes,
//! even if Feather crashes. Leftovers from a power cut are cleared at the next start.
//!
//! The store is generic over its [`Backing`] so the allocation, reuse and pinning rules
//! are tested on any platform with heap memory standing in for the files.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use feather_core::{Gop, GopRing};
use parking_lot::Mutex;

pub const SEGMENT_BYTES: usize = 64 * 1024 * 1024;
const SPARE_SEGMENTS: usize = 2;
/// How often the mover looks for newly sealed GOPs. A GOP is about a second of video.
const POLL: Duration = Duration::from_millis(100);

/// Memory a segment lives in.
///
/// # Safety
///
/// `base()` must point to `size()` writable bytes that stay valid, and are not used by
/// anything else, for as long as the value exists.
pub unsafe trait Backing: Send + Sync + 'static {
    fn base(&self) -> *mut u8;
    fn size(&self) -> usize;
}

pub type MakeBacking<B> = Box<dyn FnMut(usize) -> io::Result<B> + Send>;

/// Bytes of one GOP inside a segment: the owner behind its packets' `Bytes`.
struct Region<B: Backing> {
    segment: Arc<B>,
    start: usize,
    len: usize,
}

impl<B: Backing> AsRef<[u8]> for Region<B> {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `start + len` is within the backing (checked when the region was made),
        // the backing lives as long as `segment`, and these bytes were written before the
        // region existed and are never written again while it does (see `store`).
        unsafe { std::slice::from_raw_parts(self.segment.base().add(self.start), self.len) }
    }
}

pub struct SegmentStore<B: Backing> {
    make: MakeBacking<B>,
    segment_bytes: usize,
    segments: Vec<Arc<B>>,
    current: Option<(usize, usize)>,
}

impl<B: Backing> std::fmt::Debug for SegmentStore<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentStore")
            .field("segments", &self.segments.len())
            .field("current", &self.current)
            .finish_non_exhaustive()
    }
}

impl<B: Backing> SegmentStore<B> {
    /// A store whose segments of `segment_bytes` (bigger for a bigger GOP) come from
    /// `make`.
    #[must_use]
    pub fn new(make: MakeBacking<B>, segment_bytes: usize) -> Self {
        Self {
            make,
            segment_bytes,
            segments: Vec::new(),
            current: None,
        }
    }

    #[must_use]
    pub fn footprint(&self) -> (usize, u64) {
        let bytes = self.segments.iter().map(|s| s.size() as u64).sum();
        (self.segments.len(), bytes)
    }

    /// Copies `gop`'s payload into a segment and returns the GOP re-pointed at it.
    pub fn store(&mut self, gop: &Gop) -> io::Result<Gop> {
        let len = gop.byte_len();
        let (index, start) = self.room(len)?;
        let segment = Arc::clone(&self.segments[index]);
        if start + len > segment.size() {
            return Err(io::Error::other("segment smaller than requested"));
        }
        let mut at = start;
        for packet in gop.packets() {
            let data = &packet.data;
            // SAFETY: `[start, start + len)` is inside the backing (checked above) and
            // covered by no region: it lies past every region handed out from this segment,
            // or the segment was free, with no regions at all. Source and destination
            // cannot overlap: the payload is not in a segment range being written.
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), segment.base().add(at), data.len());
            }
            at += data.len();
        }
        self.current = Some((index, start + len));
        let payload = Bytes::from_owner(Region {
            segment,
            start,
            len,
        });
        self.trim_spares();
        gop.spilled_into(&payload)
            .ok_or_else(|| io::Error::other("payload length mismatch"))
    }

    /// Where `len` bytes go: the current segment if they fit, else a free one, else a new
    /// one (sized to fit an unusually large GOP).
    fn room(&mut self, len: usize) -> io::Result<(usize, usize)> {
        if let Some((index, used)) = self.current
            && used + len <= self.segments[index].size()
        {
            return Ok((index, used));
        }
        let current = self.current.map(|(index, _)| index);
        let free =
            self.segments.iter().enumerate().position(|(i, s)| {
                Some(i) != current && Arc::strong_count(s) == 1 && s.size() >= len
            });
        if let Some(index) = free {
            return Ok((index, 0));
        }
        let segment = (self.make)(len.max(self.segment_bytes))?;
        self.segments.push(Arc::new(segment));
        Ok((self.segments.len() - 1, 0))
    }

    /// Closes free segments beyond a couple of spares, so a buffer that shrank or a save
    /// that pinned many segments gives the space back.
    fn trim_spares(&mut self) {
        let mut spares = 0;
        let mut index = 0;
        while index < self.segments.len() {
            let current = self.current.map(|(c, _)| c);
            let free = Some(index) != current && Arc::strong_count(&self.segments[index]) == 1;
            if free {
                spares += 1;
                if spares > SPARE_SEGMENTS {
                    self.segments.remove(index);
                    if let Some((c, used)) = self.current
                        && c > index
                    {
                        self.current = Some((c - 1, used));
                    }
                    continue;
                }
            }
            index += 1;
        }
    }
}

#[derive(Debug, Default)]
pub struct MoverState {
    pub footprint: Mutex<(usize, u64)>,
    /// Why moving stopped, if it failed. The ring then keeps everything in memory.
    pub failure: Mutex<Option<String>>,
}

/// A thread that moves sealed GOPs from a ring into a segment store.
#[derive(Debug)]
pub struct Mover {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    state: Arc<MoverState>,
}

impl Mover {
    pub fn start<B: Backing>(
        ring: Arc<Mutex<GopRing>>,
        mut store: SegmentStore<B>,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(MoverState::default());
        let thread = std::thread::Builder::new()
            .name("buffer-disk".into())
            .spawn({
                let stop = Arc::clone(&stop);
                let state = Arc::clone(&state);
                move || run(&ring, &mut store, &stop, &state)
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
            state,
        })
    }

    #[must_use]
    pub fn state(&self) -> Arc<MoverState> {
        Arc::clone(&self.state)
    }

    /// Stops moving. GOPs already moved stay readable until the ring lets them go.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Mover {
    fn drop(&mut self) {
        self.stop();
    }
}

fn move_pending<B: Backing>(
    ring: &Mutex<GopRing>,
    store: &mut SegmentStore<B>,
    stop: &AtomicBool,
) -> io::Result<()> {
    loop {
        let next = ring.lock().next_to_spill();
        let Some(gop) = next else { return Ok(()) };
        let moved = store.store(&gop)?;
        let _ = ring.lock().replace_spilled(&gop, moved);
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
    }
}

fn run<B: Backing>(
    ring: &Mutex<GopRing>,
    store: &mut SegmentStore<B>,
    stop: &AtomicBool,
    state: &MoverState,
) {
    while !stop.load(Ordering::Acquire) {
        if let Err(error) = move_pending(ring, store, stop) {
            tracing::error!("buffer disk write failed; keeping the buffer in memory: {error}");
            *state.failure.lock() = Some(error.to_string());
            return;
        }
        *state.footprint.lock() = store.footprint();
        std::thread::sleep(POLL);
    }
}

#[cfg(windows)]
pub mod files {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
        MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
    };
    use windows::core::PCWSTR;

    use super::{Backing, SEGMENT_BYTES, SegmentStore};

    const PREFIX: &str = "segment-";

    #[derive(Debug)]
    pub struct MappedFile {
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        mapping: HANDLE,
        len: usize,
        _file: File,
    }

    // SAFETY: the view and mapping handles are process-wide; the memory is written only by
    // the store at ranges no region covers, and read through regions.
    unsafe impl Send for MappedFile {}
    // SAFETY: as above; shared access only reads.
    unsafe impl Sync for MappedFile {}

    // SAFETY: the view maps the whole file (`len` bytes, read-write) until drop, and the
    // file is opened with no sharing, so nothing else uses it.
    unsafe impl Backing for MappedFile {
        fn base(&self) -> *mut u8 {
            self.view.Value.cast()
        }

        fn size(&self) -> usize {
            self.len
        }
    }

    impl MappedFile {
        fn create(path: &Path, len: usize) -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .share_mode(0)
                .attributes((FILE_ATTRIBUTE_TEMPORARY | FILE_ATTRIBUTE_HIDDEN).0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
                .open(path)?;
            let len64 = len as u64;
            // Reserve the space now, so a full drive fails here and not mid-buffer.
            file.set_len(len64)?;
            let raw = HANDLE(file.as_raw_handle());
            // SAFETY: a file handle we own; the size matches the file.
            let mapping = unsafe {
                CreateFileMappingW(
                    raw,
                    None,
                    PAGE_READWRITE,
                    u32::try_from(len64 >> 32).unwrap_or(0),
                    u32::try_from(len64 & 0xFFFF_FFFF).unwrap_or(0),
                    PCWSTR::null(),
                )
            }
            .map_err(io::Error::other)?;
            // SAFETY: a mapping we just created; the whole file is mapped.
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, len) };
            if view.Value.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: our own handle, closed once.
                let _ = unsafe { CloseHandle(mapping) };
                return Err(error);
            }
            Ok(Self {
                view,
                mapping,
                len,
                _file: file,
            })
        }
    }

    impl Drop for MappedFile {
        fn drop(&mut self) {
            // SAFETY: the view and mapping are ours and released exactly once; no region
            // exists any more (each holds an `Arc` to this file).
            unsafe {
                let _ = UnmapViewOfFile(self.view);
                let _ = CloseHandle(self.mapping);
            }
        }
    }

    /// A store of segment files in `dir` (on the clips drive), after clearing files a
    /// power cut left there.
    pub fn store_in(dir: &Path) -> io::Result<SegmentStore<MappedFile>> {
        std::fs::create_dir_all(dir)?;
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let stale = entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(PREFIX));
                if stale {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let dir = dir.to_owned();
        let mut created = 0u64;
        Ok(SegmentStore::new(
            Box::new(move |len| {
                created += 1;
                MappedFile::create(&dir.join(format!("{PREFIX}{created}.bin")), len)
            }),
            SEGMENT_BYTES,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::UnsafeCell;
    use std::sync::atomic::AtomicUsize;

    use feather_core::{ChunkPolicy, EncodedPacket, MediaTime, RingLimits};

    use super::*;

    struct Heap {
        memory: Box<[UnsafeCell<u8>]>,
        alive: Arc<AtomicUsize>,
    }

    // SAFETY: the store writes only to ranges no region reads (the rule under test).
    unsafe impl Send for Heap {}
    // SAFETY: as above.
    unsafe impl Sync for Heap {}

    // SAFETY: the boxed slice is `len` bytes, lives as long as the value and is ours.
    unsafe impl Backing for Heap {
        fn base(&self) -> *mut u8 {
            UnsafeCell::raw_get(self.memory.as_ptr())
        }

        fn size(&self) -> usize {
            self.memory.len()
        }
    }

    impl Drop for Heap {
        fn drop(&mut self) {
            self.alive.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A store with segments of `size` bytes; the counter says how many are alive.
    fn store(size: usize) -> (SegmentStore<Heap>, Arc<AtomicUsize>) {
        let alive = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&alive);
        let make: MakeBacking<Heap> = Box::new(move |len| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Heap {
                memory: (0..len).map(|_| UnsafeCell::new(0)).collect(),
                alive: Arc::clone(&counter),
            })
        });
        (SegmentStore::new(make, size), alive)
    }

    const FRAME: Duration = Duration::from_millis(100);

    fn frame(index: u32, keyframe: bool) -> EncodedPacket {
        let pts = MediaTime::ZERO + FRAME * index;
        EncodedPacket {
            pts,
            dts: pts,
            duration: FRAME,
            keyframe,
            data: Bytes::from(index.to_le_bytes().repeat(250)),
        }
    }

    fn ring(seconds: u64) -> GopRing {
        GopRing::new(
            ChunkPolicy::Keyframe,
            RingLimits::memory(Duration::from_secs(seconds), usize::MAX),
        )
    }

    /// Pushes frames `from..to` (a GOP every 10) and moves sealed GOPs to the store.
    fn record(ring: &Mutex<GopRing>, store: &mut SegmentStore<Heap>, from: u32, to: u32) {
        let stop = AtomicBool::new(false);
        for i in from..to {
            let _ = ring.lock().push(frame(i, i % 10 == 0));
            move_pending(ring, store, &stop).expect("store");
        }
    }

    fn content_ok(packets: &[EncodedPacket]) -> bool {
        packets.iter().all(|p| {
            let index = u32::try_from(p.pts.saturating_since(MediaTime::ZERO).as_millis() / 100)
                .expect("small");
            p.data == index.to_le_bytes().repeat(250)
        })
    }

    #[test]
    fn moved_gops_read_back_and_segments_are_reused() {
        // Segments of three GOPs (10 frames × 1000 bytes each); the ring keeps 6 s.
        let (mut store, alive) = store(30_000);
        let ring = Mutex::new(ring(6));
        record(&ring, &mut store, 0, 400);
        let packets = ring.lock().packets_after(None);
        assert!(
            content_ok(&packets),
            "every byte reads back from its segment"
        );
        assert_eq!(
            ring.lock().memory_bytes(),
            10_000,
            "only the open GOP in memory"
        );
        // 40 GOPs went through, but segments were reused: what the ring holds plus spares.
        let live = alive.load(Ordering::SeqCst);
        assert!(live <= 3 + SPARE_SEGMENTS, "{live} segments alive");
    }

    #[test]
    fn a_save_pins_its_segments_while_the_ring_wraps() {
        let (mut store, alive) = store(30_000);
        let ring = Mutex::new(ring(6));
        record(&ring, &mut store, 0, 100);
        let saved = ring
            .lock()
            .snapshot(MediaTime::ZERO, MediaTime::ZERO + FRAME * 100);
        let expected: Vec<EncodedPacket> = saved.packets().cloned().collect();
        record(&ring, &mut store, 100, 600);
        let after: Vec<EncodedPacket> = saved.packets().cloned().collect();
        assert_eq!(after, expected, "pinned data is never overwritten");
        assert!(content_ok(&after));
        assert!(
            alive.load(Ordering::SeqCst) > 3,
            "pinned segments forced new ones"
        );
        drop((saved, expected, after));
        record(&ring, &mut store, 600, 700);
        assert!(alive.load(Ordering::SeqCst) <= 3 + SPARE_SEGMENTS);
        assert!(content_ok(&ring.lock().packets_after(None)));
    }

    #[test]
    fn a_gop_bigger_than_a_segment_gets_its_own() {
        let (mut store, _) = store(5_000);
        let ring = Mutex::new(ring(60));
        record(&ring, &mut store, 0, 25);
        assert!(content_ok(&ring.lock().packets_after(None)));
        assert_eq!(
            ring.lock().memory_bytes(),
            5_000,
            "only the open GOP in memory"
        );
    }

    #[test]
    fn a_failing_disk_stops_with_an_error_and_keeps_memory() {
        let make: MakeBacking<Heap> = Box::new(|_| Err(io::Error::other("disk full")));
        let mut store = SegmentStore::new(make, 30_000);
        let ring = Mutex::new(ring(60));
        let _ = ring.lock().push(frame(0, true));
        let _ = ring.lock().push(frame(1, true));
        assert!(move_pending(&ring, &mut store, &AtomicBool::new(false)).is_err());
        assert_eq!(ring.lock().spilled_bytes(), 0);
        assert!(content_ok(&ring.lock().packets_after(None)));
    }
}
