//! Thread-safe frame evidence, independent of guest Objective-C execution.
//!
//! Pixel inspection borrows the caller's frame only for the duration of the
//! FFI call. Session metadata uses owned, bounded history and a HashMap lookup.

use std::collections::{HashMap, VecDeque};
use std::mem::MaybeUninit;

const MAX_RECENT: usize = 64;
const MAX_VALID: usize = 4096;
const MAX_SESSIONS: usize = 64;
const MAX_TIMELINE: usize = 4096;
const FNV_OFFSET: u64 = 14695981039346656037;
const FNV_PRIME: u64 = 1099511628211;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameRecord {
    pub sequence: u64,
    pub source: u32,
    pub width: u32,
    pub height: u32,
    pub source_stride: u32,
    pub buffer_stride: u32,
    pub pixel_format: u32,
    pub hash: u64,
    pub timestamp_ns: u64,
    pub non_black: u64,
    pub non_transparent: u64,
    pub red: u64,
    pub blue: u64,
    pub session_id: u64,
    pub presented: bool,
    pub replayed: bool,
    pub sampled: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameProgress {
    pub valid_count: u64,
    pub first_sequence: u64,
    pub second_sequence: u64,
    pub latest_sequence: u64,
    pub first_hash: u64,
    pub second_hash: u64,
    pub latest_hash: u64,
    pub content_updated: bool,
    pub red_to_blue: bool,
    pub history_complete: bool,
}

struct Progress {
    frames: FrameProgress,
    sample_attempts: u64,
    recorded: u64,
    seen_red: bool,
    red_size: (u32, u32),
    discarded_through: u64,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            frames: FrameProgress {
                history_complete: true,
                ..FrameProgress::default()
            },
            sample_attempts: 0,
            recorded: 0,
            seen_red: false,
            red_size: (0, 0),
            discarded_through: 0,
        }
    }
}

impl Progress {
    fn add(&mut self, frame: &FrameRecord) {
        let visible = frame.non_transparent * 2 >= u64::from(frame.width) * u64::from(frame.height);
        let solid = |color| visible && color * 100 >= frame.non_transparent * 95;
        if solid(frame.red) {
            self.seen_red = true;
            self.red_size = (frame.width, frame.height);
        } else if self.seen_red && self.red_size == (frame.width, frame.height) && solid(frame.blue)
        {
            self.frames.red_to_blue = true;
        }
        if self.frames.valid_count == 0 {
            self.frames.first_sequence = frame.sequence;
            self.frames.first_hash = frame.hash;
        } else {
            if self.frames.valid_count == 1 {
                self.frames.second_sequence = frame.sequence;
                self.frames.second_hash = frame.hash;
            }
            self.frames.content_updated |= frame.hash != self.frames.latest_hash;
        }
        self.frames.valid_count += 1;
        self.frames.latest_sequence = frame.sequence;
        self.frames.latest_hash = frame.hash;
    }
}

#[derive(Default)]
struct Diagnostics {
    recent: VecDeque<FrameRecord>,
    valid: VecDeque<FrameRecord>,
    timeline: VecDeque<TimelineEntry>,
    sessions: HashMap<u64, Progress>,
    lifetime: Progress,
    total: u64,
    saturated: bool,
}

/// One presented frame, recorded without touching the pixels.
///
/// The pixel metrics above are sampled, so a transition that presents
/// hundreds of frames only keeps a few of them. The frame rate of a
/// transition needs every presented frame, with its sequence and its
/// timestamp, so those are recorded separately and cheaply.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TimelineEntry {
    pub sequence: u64,
    pub session_id: u64,
    pub timestamp_ns: u64,
    pub presented: bool,
    pub replayed: bool,
}

static DIAGNOSTICS: std::sync::LazyLock<std::sync::Mutex<Diagnostics>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Diagnostics::default()));

impl Diagnostics {
    fn session(&mut self, id: u64) -> Option<&mut Progress> {
        if !self.sessions.contains_key(&id) && self.sessions.len() == MAX_SESSIONS {
            self.saturated = true;
            return None;
        }
        Some(self.sessions.entry(id).or_default())
    }

    fn reserve_sample(&mut self, id: u64, pixels: u64, every_frame: bool) -> bool {
        let Some(session) = self.session(id) else {
            return true;
        };
        session.sample_attempts += 1;
        every_frame || pixels <= 16384 || session.sample_attempts <= 2
    }

    fn record(&mut self, mut frame: FrameRecord) {
        self.total += 1;
        frame.sequence = self.total;
        if let Some(session) = self.session(frame.session_id) {
            session.recorded += 1;
        }
        self.timeline.push_back(TimelineEntry {
            sequence: frame.sequence,
            session_id: frame.session_id,
            timestamp_ns: frame.timestamp_ns,
            presented: frame.presented,
            replayed: frame.replayed,
        });
        if self.timeline.len() > MAX_TIMELINE {
            self.timeline.pop_front();
        }
        self.recent.push_back(frame);
        if self.recent.len() > MAX_RECENT {
            self.recent.pop_front();
        }
        if frame.presented
            && frame.sampled
            && frame.non_black > 0
            && frame.non_transparent > 0
            && matches!(frame.source, 2 | 3)
        {
            self.valid.push_back(frame);
            self.lifetime.add(&frame);
            if let Some(session) = self.session(frame.session_id) {
                session.add(&frame);
            }
            if self.valid.len() > MAX_VALID {
                let removed = self.valid.pop_front().unwrap();
                self.lifetime.discarded_through = removed.sequence;
                if let Some(session) = self.session(removed.session_id) {
                    session.discarded_through = removed.sequence;
                }
            }
        }
    }

    fn progress(&self, id: Option<u64>, after: u64) -> FrameProgress {
        let summary = match id {
            Some(id) => self.sessions.get(&id),
            None => Some(&self.lifetime),
        };
        if let Some(summary) = summary {
            if summary.frames.valid_count > 0 && after < summary.frames.first_sequence {
                return summary.frames;
            }
        }
        let discarded = summary.map_or(0, |summary| summary.discarded_through);
        if after < discarded || (id.is_some() && summary.is_none() && self.saturated && after == 0)
        {
            return FrameProgress::default();
        }
        let mut selected = Progress::default();
        for frame in &self.valid {
            if frame.sequence > after && id.is_none_or(|id| frame.session_id == id) {
                selected.add(frame);
            }
        }
        selected.frames
    }
}

fn lock() -> std::sync::MutexGuard<'static, Diagnostics> {
    DIAGNOSTICS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn fnv1a_update(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, &byte| {
        (h ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

pub fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_update(FNV_OFFSET, bytes)
}

/// # Safety
/// `data` must be null or reference `size` readable bytes for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hm_rust_frame_fnv1a(data: *const u8, size: usize) -> u64 {
    if data.is_null() {
        return FNV_OFFSET;
    }
    fnv1a(unsafe { std::slice::from_raw_parts(data, size) })
}

/// # Safety
/// `pixels` must be null or reference `size` readable bytes for this call.
#[allow(clippy::too_many_arguments)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hm_rust_frame_record(
    mut frame: FrameRecord,
    pixels: *const u8,
    size: usize,
    mode: u32,
    timestamp_ns: u64,
) {
    let row_bytes = u64::from(frame.width) * 4;
    let complete = !pixels.is_null()
        && frame.width > 0
        && frame.height > 0
        && row_bytes <= u64::from(frame.source_stride)
        && u64::from(frame.height - 1) * u64::from(frame.source_stride) <= size as u64
        && row_bytes <= size as u64 - u64::from(frame.height - 1) * u64::from(frame.source_stride);
    let sampled = complete
        && lock().reserve_sample(
            frame.session_id,
            u64::from(frame.width) * u64::from(frame.height),
            mode >= 2,
        );
    frame.sampled = sampled;
    if sampled {
        let pixels = unsafe { std::slice::from_raw_parts(pixels, size) };
        let mut hash = FNV_OFFSET;
        for y in 0..frame.height as usize {
            let row = y * frame.source_stride as usize;
            let row = &pixels[row..row + row_bytes as usize];
            if mode >= 1 {
                hash = fnv1a_update(hash, row);
            }
            for pixel in row.as_chunks::<4>().0 {
                let (b, g, r, a) = (pixel[0], pixel[1], pixel[2], pixel[3]);
                frame.non_transparent += u64::from(a > 0);
                frame.non_black += u64::from(a > 0 && (b > 0 || g > 0 || r > 0));
                frame.red += u64::from(a >= 128 && r >= 192 && g <= 100 && b <= 100);
                frame.blue += u64::from(a >= 128 && b >= 192 && g <= 63 && r <= 63);
            }
        }
        if mode >= 1 {
            frame.hash = hash;
        }
    }
    frame.timestamp_ns = timestamp_ns;
    lock().record(frame);
}

#[unsafe(no_mangle)]
pub extern "C" fn hm_rust_frame_record_gpu_present(mut frame: FrameRecord, timestamp_ns: u64) {
    if frame.presented && frame.width > 0 && frame.height > 0 {
        let pixels = u64::from(frame.width) * u64::from(frame.height);
        frame.sampled = true;
        frame.non_black = pixels;
        frame.non_transparent = pixels;
        frame.hash = FNV_OFFSET
            ^ (u64::from(frame.width) << 32)
            ^ u64::from(frame.height)
            ^ timestamp_ns;
    } else {
        frame.sampled = false;
    }
    frame.timestamp_ns = timestamp_ns;
    lock().record(frame);
}

#[unsafe(no_mangle)]
pub extern "C" fn hm_rust_frame_reset() {
    *lock() = Diagnostics::default();
}

#[unsafe(no_mangle)]
pub extern "C" fn hm_rust_frame_total() -> u64 {
    lock().total
}

#[unsafe(no_mangle)]
pub extern "C" fn hm_rust_frame_valid_count() -> usize {
    lock().valid.len()
}

/// Copy the newest matching entries without an intermediate collection
/// while the diagnostics lock is held, preserving chronological order.
fn copy_latest_matching<'a, T: Copy + 'a>(
    entries: impl DoubleEndedIterator<Item = &'a T>,
    output: &mut [MaybeUninit<T>],
    mut matches: impl FnMut(&T) -> bool,
) -> usize {
    let mut count = 0;
    for (destination, entry) in output
        .iter_mut()
        .zip(entries.rev().filter(|entry| matches(entry)))
    {
        destination.write(*entry);
        count += 1;
    }
    output[..count].reverse();
    count
}

/// # Safety
/// `out` must have space for `capacity` records.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hm_rust_frame_snapshot(
    session_id: u64,
    filter_session: bool,
    capacity: usize,
    out: *mut FrameRecord,
) -> usize {
    if out.is_null() || capacity == 0 {
        return 0;
    }
    let diagnostics = lock();
    let output = unsafe { std::slice::from_raw_parts_mut(out.cast::<MaybeUninit<_>>(), capacity) };
    copy_latest_matching(diagnostics.recent.iter(), output, |frame| {
        !filter_session || frame.session_id == session_id
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn hm_rust_frame_progress(id: u64, filter: bool, after: u64) -> FrameProgress {
    lock().progress(filter.then_some(id), after)
}

#[unsafe(no_mangle)]
pub extern "C" fn hm_rust_frame_session_total(id: u64) -> u64 {
    lock()
        .sessions
        .get(&id)
        .map_or(0, |session| session.recorded)
}

/// Copies the presented-frame timeline of one session into `out`.
///
/// The entries are ordered by sequence. Only presented frames are
/// returned, because the timeline exists to measure when the user saw
/// something.
///
/// # Safety
/// `out` must have space for `capacity` entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hm_rust_frame_timeline(
    session_id: u64,
    filter_session: bool,
    capacity: usize,
    out: *mut TimelineEntry,
) -> usize {
    if out.is_null() || capacity == 0 {
        return 0;
    }
    let diagnostics = lock();
    let output = unsafe { std::slice::from_raw_parts_mut(out.cast::<MaybeUninit<_>>(), capacity) };
    copy_latest_matching(diagnostics.timeline.iter(), output, |entry| {
        entry.presented && !entry.replayed && (!filter_session || entry.session_id == session_id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    static GLOBAL_FFI_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn export_matches_previous_suffix_and_leaves_tail_untouched() {
        for len in 0..=16 {
            let mut queue = VecDeque::with_capacity(16);
            queue.extend(100..116);
            queue.drain(..10);
            queue.extend(0..len);
            for capacity in 0..=24 {
                for modulus in 1..=5 {
                    let expected: Vec<_> =
                        queue.iter().copied().filter(|n| n % modulus == 0).collect();
                    let expected = &expected[expected.len().saturating_sub(capacity)..];
                    let mut output = vec![MaybeUninit::new(u32::MAX); capacity];
                    let count =
                        copy_latest_matching(queue.iter(), &mut output, |n| n % modulus == 0);
                    assert_eq!(count, expected.len());
                    let output: Vec<_> = output
                        .into_iter()
                        .map(|n| unsafe { n.assume_init() })
                        .collect();
                    assert_eq!(&output[..count], expected);
                    assert!(output[count..].iter().all(|&n| n == u32::MAX));
                }
            }
        }
    }

    #[test]
    fn export_stops_scanning_when_full() {
        let queue: VecDeque<_> = (0..MAX_TIMELINE).collect();
        let mut output = [MaybeUninit::uninit(); 3];
        let mut tested = 0;
        let count = copy_latest_matching(queue.iter(), &mut output, |n| {
            tested += 1;
            n % 2 == 0
        });
        assert_eq!(count, 3);
        assert_eq!(
            output.map(|n| unsafe { n.assume_init() }),
            [4090, 4092, 4094]
        );
        assert_eq!(tested, 6);
        assert_eq!(
            copy_latest_matching(queue.iter(), &mut [], |_| panic!("zero capacity")),
            0
        );
    }

    #[test]
    fn ffi_exports_latest_session_frames_and_filters_timeline() {
        let _guard = GLOBAL_FFI_TEST.lock().unwrap();
        hm_rust_frame_reset();
        for (sid, presented, replayed) in [
            (1, true, false),
            (2, true, false),
            (1, false, false),
            (1, true, true),
            (1, true, false),
            (2, true, false),
        ] {
            lock().record(FrameRecord {
                session_id: sid,
                presented,
                replayed,
                ..FrameRecord::default()
            });
        }
        let mut frames = [FrameRecord {
            sequence: u64::MAX,
            ..FrameRecord::default()
        }; 5];
        assert_eq!(
            unsafe { hm_rust_frame_snapshot(1, true, 2, frames.as_mut_ptr()) },
            2
        );
        assert_eq!([frames[0].sequence, frames[1].sequence], [4, 5]);
        assert_eq!(frames[2].sequence, u64::MAX);
        assert_eq!(
            unsafe { hm_rust_frame_snapshot(0, false, 2, frames.as_mut_ptr()) },
            2
        );
        assert_eq!([frames[0].sequence, frames[1].sequence], [5, 6]);
        let mut uninitialized = [MaybeUninit::<FrameRecord>::uninit(); 5];
        assert_eq!(
            unsafe { hm_rust_frame_snapshot(1, true, 2, uninitialized.as_mut_ptr().cast()) },
            2
        );
        assert_eq!(unsafe { uninitialized[0].assume_init() }.sequence, 4);
        assert_eq!(unsafe { uninitialized[1].assume_init() }.sequence, 5);
        let mut timeline = [TimelineEntry {
            sequence: u64::MAX,
            ..TimelineEntry::default()
        }; 5];
        assert_eq!(
            unsafe { hm_rust_frame_timeline(1, true, 5, timeline.as_mut_ptr()) },
            2
        );
        assert_eq!([timeline[0].sequence, timeline[1].sequence], [1, 5]);
        assert_eq!(timeline[2].sequence, u64::MAX);
        assert_eq!(
            unsafe { hm_rust_frame_timeline(0, false, 2, timeline.as_mut_ptr()) },
            2
        );
        assert_eq!([timeline[0].sequence, timeline[1].sequence], [5, 6]);
        assert_eq!(
            unsafe { hm_rust_frame_timeline(9, true, 5, timeline.as_mut_ptr()) },
            0
        );
        assert_eq!(
            unsafe { hm_rust_frame_snapshot(1, true, 0, std::ptr::null_mut()) },
            0
        );
        assert_eq!(
            unsafe { hm_rust_frame_timeline(1, true, 0, std::ptr::null_mut()) },
            0
        );
    }

    #[test]
    fn fnv_matches_the_existing_abi() {
        assert_eq!(fnv1a(&[]), FNV_OFFSET);
        assert_eq!(fnv1a(&[1, 2, 3, 4]), 0xbe7a5e775165785d);
    }

    #[test]
    fn progress_survives_eviction_and_filters_sessions() {
        let mut diagnostics = Diagnostics::default();
        for (session_id, hash, red, blue) in [(1, 1, 4, 0), (2, 2, 0, 4), (1, 3, 0, 4)] {
            diagnostics.record(FrameRecord {
                session_id,
                hash,
                source: 2,
                width: 2,
                height: 2,
                non_black: 4,
                non_transparent: 4,
                red,
                blue,
                sampled: true,
                presented: true,
                ..FrameRecord::default()
            });
        }
        let first = diagnostics.progress(Some(1), 0);
        assert_eq!(first.valid_count, 2);
        assert!(first.red_to_blue && first.content_updated);
        let last = diagnostics.progress(Some(1), 2);
        assert_eq!(last.valid_count, 1);
        assert!(!last.content_updated && !last.red_to_blue);
    }

    #[test]
    fn sample_reservation_is_per_session() {
        let mut diagnostics = Diagnostics::default();
        assert_eq!(
            [
                diagnostics.reserve_sample(1, 100_000, false),
                diagnostics.reserve_sample(1, 100_000, false),
                diagnostics.reserve_sample(1, 100_000, false),
                diagnostics.reserve_sample(1, 100_000, false),
                diagnostics.reserve_sample(2, 100_000, false),
            ],
            [true, true, false, false, true],
        );
        assert!(!diagnostics.reserve_sample(1, 100_000, false));
        assert!(diagnostics.reserve_sample(1, 100_000, true));
        for id in 10..74 {
            diagnostics.reserve_sample(id, 1, false);
        }
        assert!(diagnostics.reserve_sample(100, 100_000, false));
        assert!(diagnostics.saturated);
    }

    #[test]
    fn gpu_present_records_valid_visible_frame_without_cpu_pixels() {
        let _guard = GLOBAL_FFI_TEST.lock().unwrap();
        hm_rust_frame_reset();
        let record = FrameRecord {
            source: 3,
            width: 1272,
            height: 2860,
            source_stride: 1272 * 4,
            buffer_stride: 1272 * 4,
            pixel_format: 12,
            session_id: 1000,
            presented: true,
            replayed: false,
            ..FrameRecord::default()
        };
        hm_rust_frame_record_gpu_present(record, 12345);
        let progress = hm_rust_frame_progress(1000, true, 0);
        assert_eq!(progress.valid_count, 1);
        let mut out = [FrameRecord::default(); 4];
        let count = unsafe { hm_rust_frame_snapshot(1000, true, out.len(), out.as_mut_ptr()) };
        assert_eq!(count, 1);
        assert!(out[0].presented);
        assert!(out[0].sampled);
        assert_eq!(out[0].non_black, 1272 * 2860);
        assert_eq!(out[0].non_transparent, 1272 * 2860);
    }

    #[test]
    fn frame_hash_reflects_top_row_changes() {
        let _guard = GLOBAL_FFI_TEST.lock().unwrap();
        hm_rust_frame_reset();
        let make = |top_b: u8, sid: u64| {
            let mut buf = [0u8; 2 * 4 * 2];
            buf[0] = top_b;
            buf[3] = 255;
            let rec = FrameRecord {
                source: 1,
                width: 2,
                height: 2,
                source_stride: 8,
                buffer_stride: 8,
                pixel_format: 12,
                session_id: sid,
                presented: true,
                ..FrameRecord::default()
            };
            unsafe { hm_rust_frame_record(rec, buf.as_ptr(), buf.len(), 1, 1) };
            let mut out = [FrameRecord::default(); 1];
            let n = unsafe { hm_rust_frame_snapshot(sid, true, 1, out.as_mut_ptr()) };
            assert_eq!(n, 1);
            out[0].hash
        };
        assert_ne!(make(10, 11), make(20, 12));
    }
}
