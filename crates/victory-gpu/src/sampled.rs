//! `VICTORY_SAMPLED_MARKS` (on by default; `0`: off): which view heap slots
//! shaders read textures through. Translated shaders set a slot's bit in a
//! buffer of ours (`victory_shader::emit::SLOT_SAMPLED`) when they read or
//! sample a texture picked from the heap; the bits are taken into the frame
//! each slot was last marked in. Slot eviction cannot tell otherwise whether
//! a texture picked by index is used (`crate::resource::slot_evict`). With
//! `VICTORY_SAMPLED_EVICT` (on by default; `0`: off) it lets go of those no
//! shader marked for `VICTORY_SAMPLED_IDLE_MS` ([`evict_on`]).
//!
//! Where the bits live ([`Way`]): by default in the card's own memory,
//! copied every `VICTORY_SAMPLED_EVERY` frames into a buffer the CPU reads
//! and cleared by the same list of ours on the title's queue
//! ([`Way::Readback`]). `VICTORY_SAMPLED_MAPPED=1`: in card memory the CPU
//! maps where the card has it, else in the PC's, read and cleared by the CPU
//! a part a frame (upstream's way, [`Way::Mapped`]). In the PC's memory
//! every texture read of a shader crossed the bus for its mark (GPU time of
//! 3 ms a frame went to 200 ms), and Windows 10 has no card memory the CPU
//! maps; the read back has neither cost.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use victory_shader::emit::SAMPLED_MARKS;
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

struct Marks {
    buffer: ID3D12Resource,
    gpu: u64,
    way: Way,
    /// By slot: the frame (low 32 bits, at least 1) it was last marked in.
    seen: Box<[AtomicU32]>,
}

/// How the marks get to the CPU.
enum Way {
    /// The buffer's mapping: [`SAMPLED_MARKS`] dwords the CPU reads in
    /// place, a [`PARTS`]th a frame ([`take`]).
    Mapped(*mut u32),
    /// The buffer is the card's own; copies of it are read ([`tick`]).
    Readback(Mutex<Ring>),
}

/// The read backs of [`Way::Readback`] in flight and free.
struct Ring {
    fence: ID3D12Fence,
    /// The last value signalled on `fence`.
    sent: u64,
    /// Zeros the marks are cleared from (an upload buffer of the marks'
    /// size, never written again).
    zeros: ID3D12Resource,
    backs: Vec<Back>,
    /// Whether the whole buffer was cleared once (a first list clears all
    /// of it, not only the used dwords).
    cleared: bool,
    /// The frame of the last copy sent.
    last: u64,
}

/// One read back: our list, the buffer the CPU reads, and what it holds.
struct Back {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    buffer: ID3D12Resource,
    data: *const u32,
    /// The fence value its copy is done at; 0: free.
    value: u64,
    /// The frame it was sent in, and how many dwords it copied.
    frame: u64,
    words: usize,
}

// SAFETY: the mappings live as long as their buffers, which live as long as
// the process; the card's mapping is only touched atomically or by volatile
// reads, a read back's only after its fence and under the ring's lock.
// D3D12 objects are free-threaded; a ring's lists only under its lock.
unsafe impl Send for Marks {}
// SAFETY: as above.
unsafe impl Sync for Marks {}

static MARKS: std::sync::OnceLock<Option<Marks>> = std::sync::OnceLock::new();
/// The frame whose marks were last taken.
static TAKEN: AtomicU64 = AtomicU64::new(u64::MAX);

/// Parts taken ([`PARTS`] a sweep), slots marked so far in this sweep, and
/// the time of the last line.
static COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Of slot eviction's last pass: textures it may not take as a slot
/// shaders pick by index shows them, of them those no shader marked within
/// the idle time, and their bytes.
pub(crate) static COLD: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// [`Way::Readback`]: read backs taken, slots marked in the last one and
/// the frames it covered, copies not sent as all read backs were in flight,
/// and the time of the last line.
static BACKS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Read backs in flight at most.
const RING: usize = 4;

/// `VICTORY_SAMPLED_EVERY=<frames>` (2, 1 to 60): how often the marks are
/// copied back and cleared.
fn every() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_SAMPLED_EVERY").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(2).clamp(1, 60)
    })
}

fn mapped_way() -> bool {
    std::env::var_os("VICTORY_SAMPLED_MAPPED").is_some_and(|v| v == "1")
}

fn marks() -> Option<&'static Marks> {
    MARKS
        .get_or_init(|| {
            if !victory_shader::emit::sampled_marks_on() {
                return None;
            }
            let host = crate::host::host()?;
            let made = if mapped_way() { None } else { readback_marks(host) };
            let made = made.or_else(|| mapped_marks(host));
            if made.is_none() {
                // Translated shaders write `u<SLOT_SAMPLED>`; unbound, the
                // first of them would fault.
                tracing::error!(
                    "no buffer for the texture slots shaders mark (VICTORY_SAMPLED_MARKS): shaders that mark will fault; run with VICTORY_SAMPLED_MARKS=0 (a new shader preload)"
                );
            }
            made
        })
        .as_ref()
}

/// [`Way::Readback`]'s marks, ring and zeros.
fn readback_marks(host: &crate::host::Host) -> Option<Marks> {
    let bytes = u64::from(SAMPLED_MARKS) * 4;
    let buffer = host.uav_buffer(bytes)?;
    crate::host::name(&buffer, || "texture slots shaders sampled".into());
    let (zeros, data) = host.upload_buffer_own(bytes)?;
    // SAFETY: a fresh mapping of that many bytes.
    unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    let mut backs = Vec::with_capacity(RING);
    for _ in 0..RING {
        let (back, data) = host.shared_buffer_own(bytes)?;
        crate::host::name(&back, || "texture slots shaders sampled, read back".into());
        // SAFETY: plain object creation; the list is closed until used.
        let (allocator, list) = unsafe {
            let allocator: ID3D12CommandAllocator =
                host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let list: ID3D12GraphicsCommandList =
                host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).ok()?;
            list.Close().ok()?;
            (allocator, list)
        };
        backs.push(Back { allocator, list, buffer: back, data: data.cast(), value: 0, frame: 0, words: 0 });
    }
    // SAFETY: plain object creation; a live buffer.
    let (fence, gpu) = unsafe {
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        (fence, buffer.GetGPUVirtualAddress())
    };
    tracing::info!(
        every = every(),
        "texture slots shaders sample are marked (VICTORY_SAMPLED_MARKS) in the card's memory and read back every {} frames",
        every()
    );
    Some(Marks {
        buffer,
        gpu,
        way: Way::Readback(Mutex::new(Ring { fence, sent: 0, zeros, backs, cleared: false, last: 0 })),
        seen: (0..SAMPLED_MARKS as usize * 32).map(|_| AtomicU32::new(0)).collect(),
    })
}

/// [`Way::Mapped`]'s marks.
fn mapped_marks(host: &crate::host::Host) -> Option<Marks> {
    let bytes = u64::from(SAMPLED_MARKS) * 4;
    // In the card's memory where the CPU can map it: a shader reads
    // a mark at every texture read, and in the PC's memory each of
    // those crossed the bus (GPU time 3 ms a frame went to 200 ms).
    let card = host.mapped_card_buffer(bytes, true);
    let in_card = card.is_some();
    let (buffer, data) = match card {
        Some(made) => made,
        // (Its own: a buffer cut from a block would not start at the
        // block's GPU address.)
        None => host.shared_buffer_own(bytes)?,
    };
    crate::host::name(&buffer, || "texture slots shaders sampled".into());
    // SAFETY: a fresh mapping of at least that many bytes; a live buffer.
    let gpu = unsafe {
        std::ptr::write_bytes(data, 0, bytes as usize);
        buffer.GetGPUVirtualAddress()
    };
    tracing::info!(
        in_card,
        "texture slots shaders sample are marked (VICTORY_SAMPLED_MARKS) in a buffer the CPU maps{}",
        if in_card { "" } else { "; no card memory the CPU maps here, so in the PC's: slow" }
    );
    Some(Marks {
        buffer,
        gpu,
        way: Way::Mapped(data.cast()),
        seen: (0..SAMPLED_MARKS as usize * 32).map(|_| AtomicU32::new(0)).collect(),
    })
}

/// The marks' GPU address, for a draw whose shaders mark (`u<SLOT_SAMPLED>`);
/// the first call of a frame takes the marks of the frames before.
pub(crate) fn gpu() -> Option<u64> {
    let m = marks()?;
    let frame = crate::frame::current();
    if TAKEN.swap(frame, Relaxed) != frame {
        match &m.way {
            Way::Mapped(data) => take(m, *data, frame),
            // (Another thread at it: this frame's turn is skipped.)
            Way::Readback(ring) => {
                if let Ok(mut ring) = ring.try_lock() {
                    tick(m, &mut ring, frame);
                }
            }
        }
    }
    Some(m.gpu)
}

/// [`Way::Readback`] once a frame: takes the read backs whose copies are
/// done into `seen` (as of the frame each was sent in, oldest first), then,
/// every [`every`] frames, sends a list that copies the used dwords to a
/// free read back and clears them. The buffer is in the common state
/// between submissions (buffers decay); the list promotes it to a copy's
/// source, turns it into a copy's destination for the clear, and it decays
/// again. A bit a shader sets on another queue between the copy and the
/// clear is lost until it marks the slot again; there is one queue here.
fn tick(m: &Marks, ring: &mut Ring, frame: u64) {
    // SAFETY: a live fence.
    let done = unsafe { ring.fence.GetCompletedValue() };
    // A removed device answers u64::MAX: nothing is read, nothing sent.
    if done == u64::MAX {
        return;
    }
    let mut ready: Vec<usize> = (0..ring.backs.len()).filter(|&i| ring.backs[i].value != 0 && ring.backs[i].value <= done).collect();
    ready.sort_by_key(|&i| ring.backs[i].value);
    for i in ready {
        let back = &mut ring.backs[i];
        // SAFETY: the copy into it is done (its fence passed) and nothing
        // writes it until it is sent again, under this lock.
        let words = unsafe { std::slice::from_raw_parts(back.data, back.words) };
        let n = stamp_words(m, words, 0, back.frame);
        BACKS[0].fetch_add(1, Relaxed);
        BACKS[1].store(n, Relaxed);
        back.value = 0;
    }
    if frame < ring.last + every() && ring.cleared {
        return;
    }
    let Some(free) = ring.backs.iter().position(|b| b.value == 0) else {
        BACKS[3].fetch_add(1, Relaxed);
        return;
    };
    let Some(host) = crate::host::host() else {
        return;
    };
    let words = used_words();
    let clear = if ring.cleared { words } else { SAMPLED_MARKS as usize };
    let back = &mut ring.backs[free];
    // SAFETY: the read back is free: its last list is done (its fence
    // passed), so its allocator may be reset; all objects are live, and the
    // list holds the buffers it names until its fence passes (the marks,
    // zeros and read backs live as long as the process).
    let sent = unsafe {
        (|| -> windows::core::Result<()> {
            back.allocator.Reset()?;
            back.list.Reset(&back.allocator, None)?;
            back.list.CopyBufferRegion(&back.buffer, 0, &m.buffer, 0, words as u64 * 4);
            back.list.ResourceBarrier(&[crate::host::transition(
                &m.buffer,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            back.list.CopyBufferRegion(&m.buffer, 0, &ring.zeros, 0, clear as u64 * 4);
            back.list.Close()?;
            host.queue().ExecuteCommandLists(&[Some(back.list.cast()?)]);
            host.queue().Signal(&ring.fence, ring.sent + 1)
        })()
    };
    match sent {
        Ok(()) => {
            ring.sent += 1;
            back.value = ring.sent;
            back.frame = frame;
            back.words = words;
            ring.last = frame;
            ring.cleared = true;
            BACKS[2].store(every(), Relaxed);
        }
        Err(e) => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(error = %e, "the texture slots shaders marked were not read back"));
        }
    }
    line();
}

/// Stamps the slots whose bits are set in `words` (dwords from `base` on)
/// as marked in `frame`; slots of [`EVICTED`] among them are queued again.
/// Returns how many bits were set.
fn stamp_words(m: &Marks, words: &[u32], base: usize, frame: u64) -> u64 {
    let stamp = (frame as u32).max(1);
    let watched = !EVICTED.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    let wanted = crate::wanted::on();
    let mut again = Vec::new();
    let mut marked = Vec::new();
    let n = set_slots(words, base, |slot| {
        if let Some(seen) = m.seen.get(slot) {
            seen.store(stamp, Relaxed);
        }
        if watched {
            again.push(slot as u32);
        }
        if wanted {
            marked.push(slot as u32);
        }
    });
    queue_again(&again);
    crate::wanted::sampled(marked);
    n
}

/// Calls `each` with every slot whose bit is set in `words` (dwords from
/// `base` on: slot `32 * dword + bit`), in order; returns how many.
fn set_slots(words: &[u32], base: usize, mut each: impl FnMut(usize)) -> u64 {
    let mut n = 0u64;
    for (k, &word) in words.iter().enumerate() {
        let mut bits = word;
        n += u64::from(bits.count_ones());
        while bits != 0 {
            each((base + k) * 32 + bits.trailing_zeros() as usize);
            bits &= bits - 1;
        }
    }
    n
}

/// Slots of [`EVICTED`] among `slots` are queued again.
fn queue_again(slots: &[u32]) {
    if slots.is_empty() {
        return;
    }
    let back: Vec<(u32, Vec<usize>)> = {
        let mut e = EVICTED.lock().unwrap_or_else(|e| e.into_inner());
        slots.iter().filter_map(|&i| Some((i, e.remove(&i)?))).collect()
    };
    for (index, heaps) in back {
        for heap in heaps {
            crate::descriptor::sampled_again(heap, index);
            AGAIN[1].fetch_add(1, Relaxed);
        }
    }
}

/// The marks are taken a [`PARTS`]th at a time, one part a frame: reading
/// all 512 KiB of card memory from the CPU took 20 ms (RTX 5070 Laptop).
/// Only the dwords of slots a view heap has are read (to the null slot
/// shaders clamp to: 125 KiB with NVIDIA's 1,000,000 views, under 1 ms a
/// part). A bit waits up to that many frames, far less than slot
/// eviction's idle time; a texture slot eviction let go that a shader
/// reads shows nothing for that long and until it is made again.
const PARTS: usize = 8;

/// The dwords [`take`] reads: those of the slots a view heap has, a
/// multiple of `4 * PARTS`.
fn used_words() -> usize {
    used_words_for(victory_shader::emit::view_heap_limit())
}

/// [`used_words`] for a heap whose null slot is `null` (0: no limit).
fn used_words_for(null: u32) -> usize {
    let slots = match null {
        0 => SAMPLED_MARKS as usize * 32,
        null => null as usize + 1,
    };
    slots.div_ceil(32).next_multiple_of(4 * PARTS).min(SAMPLED_MARKS as usize)
}

/// `VICTORY_SAMPLED_EVICT` (on by default with the marks; `0`: off): slot
/// eviction lets go of textures picked by index that no shader marked for
/// [`idle_ms`] (`crate::descriptor::evictable_slots`), and a slot of theirs
/// a shader reads again is queued as a title write (see [`evicted`]). Runs
/// without `VICTORY_SLOT_EVICT=1` too, for such textures alone.
pub(crate) fn evict_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        victory_shader::emit::sampled_marks_on() && std::env::var_os("VICTORY_SAMPLED_EVICT").is_none_or(|v| v != "0")
    })
}

/// `VICTORY_SAMPLED_IDLE_MS` (10,000; 1,000 to 120,000): how long no shader
/// marked any slot of a texture picked by index before eviction may take it.
pub(crate) fn idle_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_SAMPLED_IDLE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(10_000)
            .clamp(1_000, 120_000)
    })
}

/// Slots picked by index that slot eviction put back to null, by index,
/// with the heaps (addresses) they are of.
static EVICTED: std::sync::Mutex<std::collections::BTreeMap<u32, Vec<usize>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Slots of [`EVICTED`] noted, and queued again when a shader read them.
pub(crate) static AGAIN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Slot `index` of heap `heap`, picked by index, was put back to null by
/// slot eviction: the next mark of it queues it again.
pub(crate) fn evicted(heap: usize, index: u32) {
    let mut e = EVICTED.lock().unwrap_or_else(|e| e.into_inner());
    let heaps = e.entry(index).or_default();
    if !heaps.contains(&heap) {
        heaps.push(heap);
        AGAIN[0].fetch_add(1, Relaxed);
    }
}

/// [`Way::Mapped`]: moves the bits set in this frame's part since it was
/// last taken into `seen` (as of this frame) and clears them; slots of
/// [`EVICTED`] among them are queued again.
fn take(m: &Marks, data: *mut u32, frame: u64) {
    let stamp = (frame as u32).max(1);
    let mut n = 0u64;
    let mut chunk = [0u32; 4];
    let part = used_words() / PARTS;
    let from = (COUNTS[0].load(Relaxed) as usize % PARTS) * part;
    let watched = !EVICTED.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
    let wanted = crate::wanted::on();
    let mut again = Vec::new();
    let mut marked = Vec::new();
    for w in (from..from + part).step_by(4) {
        // SAFETY: inside the mapping (above), 16-byte aligned (a buffer
        // starts on 64 KiB); the card may be writing it.
        unsafe { read16(data.add(w), &mut chunk) };
        for (k, &word) in chunk.iter().enumerate() {
            if word == 0 {
                continue;
            }
            // SAFETY: as above. A bit the card sets between the read and
            // this store is lost until it marks the slot again (at its
            // next read of the texture, at most a frame later).
            unsafe { data.add(w + k).write_volatile(0) };
            let mut bits = word;
            n += u64::from(bits.count_ones());
            while bits != 0 {
                let slot = (w + k) * 32 + bits.trailing_zeros() as usize;
                m.seen[slot].store(stamp, Relaxed);
                if watched {
                    again.push(slot as u32);
                }
                if wanted {
                    marked.push(slot as u32);
                }
                bits &= bits - 1;
            }
        }
    }
    queue_again(&again);
    crate::wanted::sampled(marked);
    let takes = COUNTS[0].fetch_add(1, Relaxed) + 1;
    let sweep = COUNTS[1].fetch_add(n, Relaxed) + n;
    if !(takes as usize).is_multiple_of(PARTS) {
        return;
    }
    // A sweep over every part is over.
    COUNTS[1].store(0, Relaxed);
    BACKS[0].fetch_add(1, Relaxed);
    BACKS[1].store(sweep, Relaxed);
    BACKS[2].store(PARTS as u64, Relaxed);
    line();
}

/// Every 5 s: the marks and what slot eviction did with them since the
/// last line (`crate::resource::SLOT_EVICT`).
fn line() {
    let now = crate::host::now_ms();
    let last = BACKS[4].load(Relaxed);
    if now < last + 5000 || BACKS[4].compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    static BEFORE: Mutex<[u64; 4]> = Mutex::new([0; 4]);
    let [went, bytes, _, back] = crate::resource::slot_evict_counts();
    let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
    let [went0, bytes0, back0, _] = *before;
    *before = [went, bytes, back, 0];
    drop(before);
    let [blocked, cold, cold_bytes] = COLD.each_ref().map(|c| c.load(Relaxed));
    let [noted, queued] = AGAIN.each_ref().map(|c| c.load(Relaxed));
    let waiting = EVICTED.lock().unwrap_or_else(|e| e.into_inner()).len();
    tracing::info!(
        "texture slots picked by index (VICTORY_SAMPLED_MARKS): {} slots sampled in the last read back ({} frames), {} read backs, {} skipped as all were in flight; \
         eviction (VICTORY_SAMPLED_EVICT{}): {} copies evicted, {} MB freed, {} made again after eviction in the last 5 s; \
         since the start {} copies, {} MB; slots picked by index put back to waiting {noted}, sampled again and queued {queued}, waiting now {waiting}; \
         last pass: {cold} of {blocked} textures shown by slots picked by index unsampled for {} ms ({} MB)",
        BACKS[1].load(Relaxed),
        BACKS[2].load(Relaxed),
        BACKS[0].load(Relaxed),
        BACKS[3].load(Relaxed),
        if evict_on() { ", on" } else { "=0, off" },
        went.saturating_sub(went0),
        bytes.saturating_sub(bytes0) >> 20,
        back.saturating_sub(back0),
        went,
        bytes >> 20,
        idle_ms(),
        cold_bytes >> 20,
    );
}

/// Reads 16 bytes at `at` into `out`: by a streaming load where the CPU has
/// one, which reads card memory a line at a time instead of a few bytes
/// per trip across the bus.
///
/// # Safety
/// `at` is 16-byte aligned with 16 readable bytes.
unsafe fn read16(at: *const u32, out: &mut [u32; 4]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: the caller's; SSE4.1 is there.
        unsafe { read16_stream(at, out) };
        return;
    }
    for (k, o) in out.iter_mut().enumerate() {
        // SAFETY: the caller's.
        *o = unsafe { at.add(k).read_volatile() };
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn read16_stream(at: *const u32, out: &mut [u32; 4]) {
    use std::arch::x86_64::{_mm_storeu_si128, _mm_stream_load_si128};
    // SAFETY: the caller's.
    unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), _mm_stream_load_si128(at.cast())) };
}

/// Whether a shader marked slot `index` in frame `cutoff` or later; `None`
/// without marks.
pub(crate) fn sampled_since(index: u32, cutoff: u64) -> Option<bool> {
    let m = MARKS.get()?.as_ref()?;
    Some(seen_since(m.seen.get(index as usize)?.load(Relaxed), cutoff))
}

/// The frame (low 32 bits) a shader last marked slot `index` in; `None`
/// without marks or if none did since they began.
pub(crate) fn last_sampled(index: u32) -> Option<u32> {
    let m = MARKS.get()?.as_ref()?;
    let stamp = m.seen.get(index as usize)?.load(Relaxed);
    (stamp != 0).then_some(stamp)
}

/// Whether a `seen` stamp is of frame `cutoff` or later (both by their low
/// 32 bits; 0: never marked).
fn seen_since(stamp: u32, cutoff: u64) -> bool {
    stamp != 0 && stamp.wrapping_sub(cutoff as u32) < 1 << 31
}

#[cfg(test)]
mod tests {
    /// By hand on a card: whether the marks can lie in card memory the CPU
    /// maps, and what reading them once a frame costs
    /// (`cargo test -p victory-gpu marks_read_cost -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn marks_read_cost() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let bytes = u64::from(super::SAMPLED_MARKS) * 4;
        let card = host.mapped_card_buffer(bytes, true);
        println!("card memory the CPU maps: {}", card.is_some());
        let Some((_buffer, data)) = card.or_else(|| host.shared_buffer(bytes)) else {
            return;
        };
        let data = data.cast::<u32>();
        let mut chunk = [0u32; 4];
        let mut sum = 0u64;
        let t = std::time::Instant::now();
        for _ in 0..10 {
            for w in (0..super::SAMPLED_MARKS as usize).step_by(4) {
                // SAFETY: inside the mapping, aligned.
                unsafe { super::read16(data.add(w), &mut chunk) };
                sum += u64::from(chunk[0] | chunk[3]);
            }
        }
        println!("reading {} KiB: {:.2} ms ({sum})", bytes >> 10, t.elapsed().as_secs_f64() * 100.0);
    }

    #[test]
    fn the_used_words_cover_the_heap_in_whole_parts() {
        use super::{PARTS, SAMPLED_MARKS, used_words_for};
        for null in [0, 999_999, (1 << 21) - 1, (1 << 22) - 1, 31] {
            let w = used_words_for(null);
            assert!(w.is_multiple_of(4 * PARTS) && w <= SAMPLED_MARKS as usize, "{null}");
            assert!(null == 0 || w * 32 > null as usize, "{null}");
        }
        assert_eq!(used_words_for(0), SAMPLED_MARKS as usize);
    }

    #[test]
    fn set_bits_name_their_slots_in_order() {
        let mut slots = Vec::new();
        let n = super::set_slots(&[0, 0b1001, 0x8000_0000], 4, |s| slots.push(s));
        assert_eq!(n, 3);
        assert_eq!(slots, [5 * 32, 5 * 32 + 3, 6 * 32 + 31]);
        assert_eq!(super::set_slots(&[0; 8], 0, |_| panic!("no bit is set")), 0);
    }

    #[test]
    fn a_stamp_counts_from_the_cutoff_on() {
        use super::seen_since;
        assert!(!seen_since(0, 0));
        assert!(seen_since(10, 10));
        assert!(seen_since(11, 10));
        assert!(!seen_since(9, 10));
        // Across the wrap of the low 32 bits.
        assert!(seen_since(3, u64::from(u32::MAX) - 2));
        assert!(!seen_since(u32::MAX - 3, (1u64 << 32) + 2));
    }
}
