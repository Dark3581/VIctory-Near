//! `VICTORY_DSTORAGE_WANTED` (on by default with `VICTORY_SAMPLED_MARKS`;
//! `0`: off): the memory of the textures shaders read now, for DirectStorage
//! to serve the reads that fill it before the rest of its bulk streaming
//! (`victory_hle`'s `dstorage`).
//!
//! The texture slots the last read back of the marks named
//! (`crate::sampled`) come here as a list ([`sampled`]); a thread of ours
//! looks up the placed texture each slot shows and where its bytes lie, and
//! every [`REFRESH`] publishes those of slots sampled within [`age_ms`] as a
//! [`Wanted`]: title address ranges, and the physical bytes (section,
//! offset) views show there. DirectStorage matches a read's destination
//! against it: an address, or physical pages (a read into pages matches
//! wherever the texture's view shows them, also through the GPU's page
//! mapping copies).
//!
//! Nothing here waits for a lock of the GPU side: the slots' records and
//! the views' table are read under `try_read`, and a refresh with a lock
//! busy keeps what it had. The set is handed over behind a lock held only
//! to swap or clone an `Arc` ([`current`]), with nothing taken under it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How often the set is built again.
pub const REFRESH: Duration = Duration::from_millis(200);

/// Ranges in the set at most, of either kind; past it ranges close to each
/// other are joined ([`cap_ranges`]).
pub const MOST_RANGES: usize = 8192;

/// Slots looked up at once under the locks.
const CHUNK: usize = 1024;

/// Slots kept between refreshes, and records remembered, at most.
const MOST_SLOTS: usize = 1 << 18;

/// Whether the set is made (`VICTORY_DSTORAGE_WANTED`, default 1; needs the
/// marks, `VICTORY_SAMPLED_MARKS`).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        victory_shader::emit::sampled_marks_on()
            && std::env::var("VICTORY_DSTORAGE_WANTED").map_or(true, |v| v.trim() != "0")
    })
}

/// How long a slot stays wanted after the last mark of it
/// (`VICTORY_DSTORAGE_WANTED_MS`, default 1000, 200 to 10,000).
pub fn age_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_WANTED_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(1000)
            .clamp(200, 10_000)
    })
}

/// The memory of the textures shaders read lately.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// Title addresses `[start, end)`, sorted, apart.
    addresses: Vec<(u64, u64)>,
    /// Physical bytes `(section, start, end)`, sorted, apart within a
    /// section.
    physical: Vec<(usize, u64, u64)>,
    /// Placed textures in it, and of them those whose memory views showed
    /// (some of it) when it was built.
    pub textures: u32,
    pub mapped: u32,
}

impl Wanted {
    /// A set of these ranges (any order, may overlap).
    pub fn from_ranges(mut addresses: Vec<(u64, u64)>, mut physical: Vec<(usize, u64, u64)>) -> Wanted {
        coalesce(&mut addresses, 0);
        cap_ranges(&mut addresses, MOST_RANGES);
        coalesce_physical(&mut physical, 0);
        cap_physical(&mut physical, MOST_RANGES);
        Wanted { addresses, physical, textures: 0, mapped: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty() && self.physical.is_empty()
    }

    /// Address ranges and physical ranges.
    pub fn ranges(&self) -> (usize, usize) {
        (self.addresses.len(), self.physical.len())
    }

    /// Whether title addresses `[start, end)` touch the set.
    pub fn address(&self, start: u64, end: u64) -> bool {
        overlaps(&self.addresses, start, end)
    }

    /// Whether bytes `[start, end)` of physical `section` touch the set.
    pub fn physical(&self, section: usize, start: u64, end: u64) -> bool {
        overlaps_physical(&self.physical, section, start, end)
    }
}

/// Sorts `ranges` (`[start, end)`; empty ones go) and joins those that
/// overlap or lie at most `gap` bytes apart.
pub fn coalesce(ranges: &mut Vec<(u64, u64)>, gap: u64) {
    ranges.retain(|r| r.0 < r.1);
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for &(start, end) in ranges.iter() {
        match out.last_mut() {
            Some(last) if start <= last.1.saturating_add(gap) => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    *ranges = out;
}

/// [`coalesce`] within each section.
pub fn coalesce_physical(ranges: &mut Vec<(usize, u64, u64)>, gap: u64) {
    ranges.retain(|r| r.1 < r.2);
    ranges.sort_unstable();
    let mut out: Vec<(usize, u64, u64)> = Vec::with_capacity(ranges.len());
    for &(section, start, end) in ranges.iter() {
        match out.last_mut() {
            Some(last) if last.0 == section && start <= last.2.saturating_add(gap) => last.2 = last.2.max(end),
            _ => out.push((section, start, end)),
        }
    }
    *ranges = out;
}

/// At most `most` ranges (coalesced): joined across growing gaps, from
/// 64 KiB on, until they fit. Joining only widens the set.
pub fn cap_ranges(ranges: &mut Vec<(u64, u64)>, most: usize) {
    let mut gap = 64 << 10;
    while ranges.len() > most.max(1) {
        coalesce(ranges, gap);
        gap = gap.saturating_mul(4);
    }
}

/// [`cap_ranges`] within each section; past every gap, a section's ranges
/// become one.
pub fn cap_physical(ranges: &mut Vec<(usize, u64, u64)>, most: usize) {
    let mut gap = 64 << 10;
    while ranges.len() > most.max(1) {
        let before = ranges.len();
        coalesce_physical(ranges, gap);
        if gap == u64::MAX && ranges.len() == before {
            // One range per section, more sections than room: the rest go.
            ranges.truncate(most.max(1));
        }
        gap = gap.saturating_mul(4);
    }
}

/// Whether `[start, end)` touches one of `sorted` (coalesced).
pub fn overlaps(sorted: &[(u64, u64)], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let i = sorted.partition_point(|r| r.1 <= start);
    sorted.get(i).is_some_and(|r| r.0 < end)
}

/// [`overlaps`] for bytes of `section`.
pub fn overlaps_physical(sorted: &[(usize, u64, u64)], section: usize, start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let i = sorted.partition_point(|r| r.0 < section || (r.0 == section && r.2 <= start));
    sorted.get(i).is_some_and(|r| r.0 == section && r.1 < end)
}

/// Drops the slots last marked more than `age` before `now`; returns how
/// many stay.
pub fn age_out(recent: &mut HashMap<u32, Instant>, now: Instant, age: Duration) -> usize {
    recent.retain(|_, &mut at| now.saturating_duration_since(at) <= age);
    recent.len()
}

/// The set and its number; the number changes with each new set.
static SET: Mutex<Option<Arc<Wanted>>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The number of the set now (0: none made yet).
pub fn generation() -> u64 {
    GENERATION.load(Relaxed)
}

/// The set now with its number; `None` if there is none, or the lock was
/// held for a moment (try again later).
pub fn current() -> Option<(u64, Arc<Wanted>)> {
    let set = SET.try_lock().ok()?;
    let generation = GENERATION.load(Relaxed);
    set.as_ref().map(|w| (generation, w.clone()))
}

fn publish(wanted: Wanted) {
    let mut set = SET.lock().unwrap_or_else(|e| e.into_inner());
    if set.as_deref() == Some(&wanted) {
        return;
    }
    *set = Some(Arc::new(wanted));
    GENERATION.fetch_add(1, Relaxed);
}

/// Counts for the line every 5 s: lists received, lists dropped (the
/// thread behind), sets built, builds that found a lock busy.
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn line() -> Option<&'static SyncSender<Vec<u32>>> {
    static LINE: OnceLock<Option<SyncSender<Vec<u32>>>> = OnceLock::new();
    LINE.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::sync_channel::<Vec<u32>>(4);
        std::thread::Builder::new()
            .name("victory wanted textures".into())
            .spawn(move || run(receive))
            .ok()
            .map(|_| send)
    })
    .as_ref()
}

/// The slots of a read back of the marks, as they were marked: handed to
/// the thread, never waited for (dropped while it is behind).
pub(crate) fn sampled(slots: Vec<u32>) {
    if slots.is_empty() || !on() {
        return;
    }
    let Some(line) = line() else {
        return;
    };
    COUNTS[0].fetch_add(1, Relaxed);
    if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = line.try_send(slots) {
        COUNTS[1].fetch_add(1, Relaxed);
    }
}

/// What the thread remembers of a slot's record: its words, and the
/// memory (address, bytes) of the placed texture it shows (`None`: another
/// kind of view).
type Known = HashMap<(usize, u32), ([u32; 2], Option<(u64, u64)>)>;

fn run(receive: Receiver<Vec<u32>>) {
    crate::cores::keep_off_the_frames_cores("wanted");
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    let age = Duration::from_millis(age_ms());
    let mut recent: HashMap<u32, Instant> = HashMap::new();
    let mut known: Known = HashMap::new();
    let mut built = Instant::now();
    let mut last_line = Instant::now();
    let mut build_ns = 0u64;
    let mut last = Wanted::default();
    loop {
        match receive.recv_timeout(REFRESH) {
            Ok(slots) => take(&mut recent, slots),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        while let Ok(slots) = receive.try_recv() {
            take(&mut recent, slots);
        }
        if built.elapsed() < REFRESH {
            continue;
        }
        let started = Instant::now();
        built = started;
        let slots = age_out(&mut recent, started, age);
        match build(&recent, &mut known) {
            Some(wanted) => {
                COUNTS[2].fetch_add(1, Relaxed);
                last = wanted.clone();
                publish(wanted);
            }
            None => {
                COUNTS[3].fetch_add(1, Relaxed);
            }
        }
        build_ns += started.elapsed().as_nanos() as u64;
        if last_line.elapsed().as_secs() >= 5 {
            let [lists, dropped, builds, busy] = COUNTS.each_ref().map(|c| c.swap(0, Relaxed));
            let (addresses, physical) = last.ranges();
            tracing::info!(
                slots_sampled_lately = slots,
                textures = last.textures,
                mapped = last.mapped,
                not_mapped = last.textures - last.mapped,
                address_ranges = addresses,
                physical_ranges = physical,
                lists,
                dropped,
                builds,
                builds_with_a_lock_busy = busy,
                build_ms = format_args!("{:.1}", build_ns as f64 / 1e6),
                age_ms = age.as_millis() as u64,
                "texture memory shaders read lately, for DirectStorage to read first, in the last {:.1} s (VICTORY_DSTORAGE_WANTED, VICTORY_DSTORAGE_WANTED_MS)",
                last_line.elapsed().as_secs_f64()
            );
            last_line = Instant::now();
            build_ns = 0;
        }
    }
}

fn take(recent: &mut HashMap<u32, Instant>, slots: Vec<u32>) {
    let now = Instant::now();
    for slot in slots {
        if recent.len() < MOST_SLOTS || recent.contains_key(&slot) {
            recent.insert(slot, now);
        }
    }
}

/// The set of the slots in `recent`: each one's texture memory, from
/// `known` where its record is the same, else looked up. `None` if a lock
/// was busy for the views' addresses (a slot not looked up for a busy
/// lock is left out until the next build).
fn build(recent: &HashMap<u32, Instant>, known: &mut Known) -> Option<Wanted> {
    if known.len() > MOST_SLOTS {
        known.clear();
    }
    let slots: Vec<u32> = recent.keys().copied().collect();
    let mut memory: Vec<(u64, u64)> = Vec::new();
    for chunk in slots.chunks(CHUNK) {
        let Some(words) = crate::descriptor::slot_words(chunk) else {
            continue;
        };
        let new: Vec<usize> = (0..words.len())
            .filter(|&k| known.get(&(words[k].0, words[k].1)).is_none_or(|(w, _)| *w != words[k].2))
            .collect();
        if !new.is_empty() {
            let asked: Vec<[u32; 2]> = new.iter().map(|&k| words[k].2).collect();
            if let Some(views) = crate::descriptor::views_of_words(&asked) {
                // Sizes outside the lock: they take the texture's layout.
                for (&k, view) in new.iter().zip(views) {
                    let found = match view {
                        Some(crate::descriptor::View::Placed(false, resource, desc)) => {
                            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                            crate::resource::placed_bytes(&resource).map(|len| (address, len))
                        }
                        _ => None,
                    };
                    known.insert((words[k].0, words[k].1), (words[k].2, found));
                }
            }
        }
        for (heap, slot, w) in words {
            if let Some((seen, Some((address, len)))) = known.get(&(heap, slot))
                && *seen == w
                && *len > 0
            {
                memory.push((*address, address.saturating_add(*len)));
            }
        }
    }
    memory.sort_unstable();
    memory.dedup();
    let textures = memory.len() as u32;
    let mut physical = Vec::new();
    let mut mapped = 0usize;
    for chunk in memory.chunks(CHUNK) {
        mapped += crate::inplace::physical_of(chunk, &mut physical)?;
    }
    let mut wanted = Wanted::from_ranges(memory, physical);
    wanted.textures = textures;
    wanted.mapped = mapped as u32;
    Some(wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_join_when_they_overlap_touch_or_lie_within_the_gap() {
        let mut r = vec![(50, 60), (0, 10), (10, 20), (5, 8), (30, 40), (7, 7)];
        coalesce(&mut r, 0);
        assert_eq!(r, [(0, 20), (30, 40), (50, 60)]);
        coalesce(&mut r, 9);
        assert_eq!(r, [(0, 20), (30, 40), (50, 60)]);
        coalesce(&mut r, 10);
        assert_eq!(r, [(0, 60)]);
        let mut p = vec![(2, 0, 10), (1, 10, 20), (1, 0, 10), (2, 20, 30)];
        coalesce_physical(&mut p, 0);
        assert_eq!(p, [(1, 0, 20), (2, 0, 10), (2, 20, 30)]);
    }

    #[test]
    fn a_range_touches_the_set_where_it_overlaps_one() {
        let set = [(100, 200), (300, 400)];
        assert!(!overlaps(&set, 0, 100));
        assert!(overlaps(&set, 0, 101));
        assert!(overlaps(&set, 199, 250));
        assert!(!overlaps(&set, 200, 300));
        assert!(overlaps(&set, 150, 350));
        assert!(!overlaps(&set, 400, 500));
        assert!(!overlaps(&set, 150, 150));
        assert!(!overlaps(&[], 0, u64::MAX));
        let p = [(1, 0, 64), (2, 128, 256), (3, 0, 10)];
        assert!(overlaps_physical(&p, 2, 200, 300));
        assert!(!overlaps_physical(&p, 2, 0, 128));
        assert!(!overlaps_physical(&p, 1, 64, 128));
        assert!(!overlaps_physical(&p, 4, 0, 10));
        assert!(overlaps_physical(&p, 3, 9, 10));
    }

    #[test]
    fn the_set_is_capped_by_joining_near_ranges() {
        let mut r: Vec<(u64, u64)> = (0..100u64).map(|k| (k << 20, (k << 20) + 4096)).collect();
        cap_ranges(&mut r, 10);
        assert!(r.len() <= 10, "{}", r.len());
        // Joining only widens: every range is still in it.
        assert!((0..100u64).all(|k| overlaps(&r, k << 20, (k << 20) + 4096)));
        let mut p: Vec<(usize, u64, u64)> = (0..50usize).map(|s| (s, 0, 4096)).collect();
        cap_physical(&mut p, 8);
        assert_eq!(p.len(), 8);
        let w = Wanted::from_ranges(vec![(10, 20), (0, 15)], vec![(7, 0, 1)]);
        assert_eq!(w.ranges(), (1, 1));
        assert!(w.address(19, 30) && !w.address(20, 30));
        assert!(w.physical(7, 0, 1) && !w.physical(6, 0, 1));
        assert!(!w.is_empty() && Wanted::default().is_empty());
    }

    #[test]
    fn slots_age_out() {
        let now = Instant::now();
        let mut recent: HashMap<u32, Instant> = HashMap::new();
        recent.insert(1, now);
        if let Some(old) = now.checked_sub(Duration::from_secs(5)) {
            recent.insert(2, old);
        }
        assert_eq!(age_out(&mut recent, now, Duration::from_secs(1)), 1);
        assert!(recent.contains_key(&1));
    }
}
