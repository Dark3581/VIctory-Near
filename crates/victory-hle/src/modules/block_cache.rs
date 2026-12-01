//! The package's 64 KiB blocks kept on a fast disk (`VICTORY_BLOCK_CACHE_GB`),
//! for a package on a hard disk: a DirectStorage read whose blocks are there
//! is read from there, one that misses reads its aligned window from the
//! package and leaves the window's blocks there for later.
//!
//! Why (tools/read_sim.py and tools/read_sim_ssd.py over the read records
//! of 2026-11-27..29 and tools/read_logsum.py over their logs, a hard
//! disk modelled at 9 ms a seek plus 150 MB/s): the title reads the same
//! bytes again and again. Sessions of 42 and 70 minutes read 54 and 57 GB,
//! while everything every session ever read is 17.1 GiB (22.9 GiB in 64 KiB
//! blocks); about 20% of title reads took over a millisecond (the disk), and
//! in the 42-minute drive into new streets two thirds of those were bytes
//! read before. First reads cluster: with the window's blocks kept, 51%
//! (64 KiB) to 58% (128 KiB) of a session's first reads found their blocks
//! already there, halving the disk's seeks for them.
//!
//! Where: `%LOCALAPPDATA%\victory\cache\blocks` (`VICTORY_BLOCK_CACHE_DIR`):
//! `blocks.dat` (slot `n` at `n * 64 KiB`, grown up to the cap), `slots.dat`
//! (a 32-byte entry per slot: file, block, length, the block's hash and the
//! entry's own check), `files.txt` (each package file by path, size and
//! modification time) and `lock` (held while a run uses the cache; a second
//! run at the same time goes without).
//!
//! Correctness: a block is served only when its package file has the size
//! and modification time it had when the block was written, and only after
//! the bytes read from the cache hash to what was written (xxHash64);
//! anything else is a miss, read from the package as before. A slot is
//! marked empty on disk before it is written again, and its entry written
//! after its bytes.
//!
//! Switches (read once, at start):
//!
//! - `VICTORY_BLOCK_CACHE_GB` (0: off): the most the cache holds, GiB, at
//!   most 1024. Off by default: it takes that much of the fast disk.
//! - `VICTORY_BLOCK_CACHE_DIR`: where, in place of the default.
//! - `VICTORY_BLOCK_CACHE_WINDOW_KB` (128): what a miss reads, aligned, a
//!   multiple of 64 between 64 and 1024. 64: only the request's own blocks.
//! - `VICTORY_BLOCK_CACHE_FILL` (1): blocks of the read record
//!   (`VICTORY_READ_PREFETCH`, else `VICTORY_READ_RECORD`) read into the
//!   cache in the background, while the title has no DirectStorage read
//!   outstanding, at low I/O priority, by file and offset in reads of at
//!   most 1 MiB, into free slots only (the 22.9 GiB of blocks the records
//!   hold, gaps of up to 256 KiB with them: 26.5 GiB in 63,558 reads, at
//!   most 13 minutes of the disk by the model). 0: off; any other value: the record at that
//!   path.
//! - `VICTORY_BLOCK_CACHE_FILL_MOST_KB` (0: any): only the record's ranges
//!   of at most this many KiB are filled in: those cost a hard disk the
//!   most seeks for the least room (of 188,934 distinct ranges recorded by
//!   2026-11-30, 99% are of at most 1 MiB).
//! - `VICTORY_BLOCK_CACHE_FILL_QUIET_MS` (100): how long the title's reads
//!   must have been done before the background fill reads on.
//! - `VICTORY_BLOCK_CACHE_RESERVE_GB` (10): the cache does not grow while
//!   its disk has less free than this.
//!
//! Every 30 s with reads, a line "block cache: last 30 s".
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

/// A block of a package file, and a slot of the cache.
pub(crate) const BLOCK: u64 = 64 << 10;
const BLOCK_USIZE: usize = BLOCK as usize;
/// The default of `VICTORY_BLOCK_CACHE_WINDOW_KB`.
const WINDOW_KB: u64 = 128;
/// A miss whose window is longer is read as asked, its blocks offered after.
const MOST_SPAN: u64 = 2 << 20;
/// A request of more blocks is not looked up.
const MOST_BLOCKS: u64 = 1024;
/// Bytes waiting to be written to the cache at most; past it a miss is read
/// as asked and its blocks are not kept.
const QUEUE_BYTES: u64 = 64 << 20;
const QUEUE_BLOCKS: usize = (QUEUE_BYTES / BLOCK) as usize;
const MOST_GB: u64 = 1024;
const RESERVE_GB: u64 = 10;
/// Package files the table holds at most.
const MOST_FILES: usize = 65_536;
/// The background fill: runs of at most this many blocks (1 MiB: the
/// longest a title read waits behind one, about 16 ms on the hard disk),
/// joined across at most `FILL_GAP` blocks the record does not have (read
/// and kept too).
const FILL_RUN: u32 = 16;
const FILL_GAP: u32 = 4;
const FILL_QUIET_MS: u64 = 100;
/// The cache grows by this many slots between looks at its disk's free room.
const GROW_STEP: u32 = 256;
const REPORT: Duration = Duration::from_secs(30);
/// `slots.dat`: a 64-byte header, then an entry per slot.
const HEADER: u64 = 64;
const ENTRY: u64 = 32;
const SLOTS_TEXT: &[u8] = b"victory block cache slots 1\n";
const FILES_HEADER: &str = "# victory block cache files 1";

// Switches (pure).

/// The cap in bytes from `VICTORY_BLOCK_CACHE_GB`'s value; 0: off.
pub(crate) fn cap_bytes(value: Option<&str>) -> u64 {
    let gb = match value.map(str::trim) {
        None | Some("") => 0,
        Some(v) if v.eq_ignore_ascii_case("off") => 0,
        Some(v) => v.parse::<u64>().unwrap_or(0),
    };
    gb.min(MOST_GB) << 30
}

/// The window in bytes from `VICTORY_BLOCK_CACHE_WINDOW_KB`'s value.
pub(crate) fn window_bytes(value: Option<&str>) -> u64 {
    let kb = value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(WINDOW_KB)
        .clamp(64, 1024);
    (kb - kb % 64) << 10
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

// Hashing, entries and the file table (pure).

/// xxHash64 with seed 0.
pub(crate) fn hash64(data: &[u8]) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;
    fn round(acc: u64, input: u64) -> u64 {
        acc.wrapping_add(input.wrapping_mul(P2))
            .rotate_left(31)
            .wrapping_mul(P1)
    }
    fn merge(acc: u64, v: u64) -> u64 {
        (acc ^ round(0, v)).wrapping_mul(P1).wrapping_add(P4)
    }
    fn word(b: &[u8]) -> u64 {
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }
    let mut rest = data;
    let mut h = if data.len() >= 32 {
        let mut v = [P1.wrapping_add(P2), P2, 0, 0u64.wrapping_sub(P1)];
        let mut stripes = data.chunks_exact(32);
        for s in &mut stripes {
            for (i, lane) in v.iter_mut().enumerate() {
                *lane = round(*lane, word(&s[i * 8..]));
            }
        }
        rest = stripes.remainder();
        let mut h = v[0]
            .rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18));
        for lane in v {
            h = merge(h, lane);
        }
        h
    } else {
        P5
    };
    h = h.wrapping_add(data.len() as u64);
    while rest.len() >= 8 {
        h ^= round(0, word(rest));
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        rest = &rest[8..];
    }
    if rest.len() >= 4 {
        let w = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
        h ^= u64::from(w).wrapping_mul(P1);
        h = h.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        rest = &rest[4..];
    }
    for &b in rest {
        h ^= u64::from(b).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^ (h >> 32)
}

/// What a slot holds: `len` bytes (all of the block, or less at the end of
/// the file) of block `block` of file `file`, hashing to `hash`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub file: u32,
    pub block: u32,
    pub len: u32,
    pub hash: u64,
}

impl Entry {
    /// `file, block, len, 1` (u32 each), `hash`, then the hash of those 24
    /// bytes (a torn write is no entry); little-endian.
    pub(crate) fn encode(&self) -> [u8; ENTRY as usize] {
        let mut b = [0u8; ENTRY as usize];
        b[0..4].copy_from_slice(&self.file.to_le_bytes());
        b[4..8].copy_from_slice(&self.block.to_le_bytes());
        b[8..12].copy_from_slice(&self.len.to_le_bytes());
        b[12..16].copy_from_slice(&1u32.to_le_bytes());
        b[16..24].copy_from_slice(&self.hash.to_le_bytes());
        let check = hash64(&b[..24]);
        b[24..32].copy_from_slice(&check.to_le_bytes());
        b
    }

    pub(crate) fn decode(b: &[u8]) -> Option<Entry> {
        if b.len() < ENTRY as usize {
            return None;
        }
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let u64_at = |i: usize| u64::from(u32_at(i)) | u64::from(u32_at(i + 4)) << 32;
        if u32_at(12) != 1 || u64_at(24) != hash64(&b[..24]) {
            return None;
        }
        let len = u32_at(8);
        if len == 0 || u64::from(len) > BLOCK {
            return None;
        }
        Some(Entry {
            file: u32_at(0),
            block: u32_at(4),
            len,
            hash: u64_at(16),
        })
    }
}

/// A package file as the cache knows it: its blocks stand while it has
/// this size and modification time (ns since 1970).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Package {
    pub path: String,
    pub size: u64,
    pub stamp: u64,
}

/// `files.txt`: the header, then `<id> <size> <stamp> <path>` (tabs).
pub(crate) fn write_files(files: &[Option<Package>]) -> String {
    let mut out = format!("{FILES_HEADER}\n");
    for (id, p) in files.iter().enumerate() {
        if let Some(p) = p {
            out += &format!("{id}\t{}\t{}\t{}\n", p.size, p.stamp, p.path);
        }
    }
    out
}

/// The table `files.txt` holds, by id; a malformed line is no file (its
/// blocks are dropped), a wrong header no table.
pub(crate) fn parse_files(text: &str) -> Vec<Option<Package>> {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some(FILES_HEADER) {
        return Vec::new();
    }
    let mut files: Vec<Option<Package>> = Vec::new();
    for line in lines {
        let mut f = line.trim_end_matches('\r').splitn(4, '\t');
        let (Some(id), Some(size), Some(stamp), Some(path)) = (f.next(), f.next(), f.next(), f.next()) else {
            continue;
        };
        let (Ok(id), Ok(size), Ok(stamp)) = (id.parse::<usize>(), size.parse::<u64>(), stamp.parse::<u64>()) else {
            continue;
        };
        if id >= MOST_FILES || path.is_empty() {
            continue;
        }
        if files.len() <= id {
            files.resize(id + 1, None);
        }
        files[id] = Some(Package { path: path.to_owned(), size, stamp });
    }
    files
}

/// The aligned window of `window` bytes around `offset..offset + len`, cut
/// at the file's end `file_len`.
pub(crate) fn window_of(offset: u64, len: u64, window: u64, file_len: u64) -> (u64, u64) {
    let start = offset - offset % window;
    let end = offset
        .saturating_add(len)
        .div_ceil(window)
        .saturating_mul(window)
        .min(file_len);
    (start, end.max(start))
}

/// The background fill's reads for `blocks` (file, block): by file and
/// block, each a run of at most `most` blocks, blocks at most `gap` apart
/// joined (the gap read with them). Returns (file, first block, blocks).
pub(crate) fn fill_plan(mut blocks: Vec<(u32, u32)>, gap: u32, most: u32) -> Vec<(u32, u32, u32)> {
    blocks.sort_unstable();
    blocks.dedup();
    let most = most.max(1);
    let mut runs: Vec<(u32, u32, u32)> = Vec::new();
    for (file, block) in blocks {
        if let Some(last) = runs.last_mut()
            && last.0 == file
            && block - (last.1 + last.2 - 1) <= gap + 1
            && block - last.1 < most
        {
            last.2 = block - last.1 + 1;
            continue;
        }
        runs.push((file, block, 1));
    }
    runs
}

/// What [`Cache::read`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The start of `out` holds the file's bytes: all of it, or fewer at
    /// the file's end.
    Served(usize),
    /// Nothing done; the caller reads as asked (and may [`Cache::offer`]).
    Pass,
}

/// A package file open for DirectStorage, as the cache knows it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Known {
    id: u32,
    len: u64,
}

// The cache.

struct Fill {
    file: u32,
    block: u32,
    /// From a title read (kept before others when room runs out).
    used: bool,
    data: Vec<u8>,
}

struct Index {
    /// (file, block) → slot.
    map: HashMap<u64, u32>,
    /// By slot.
    slots: Vec<Option<Entry>>,
}

fn key(file: u32, block: u32) -> u64 {
    u64::from(file) << 32 | u64::from(block)
}

/// The writer's own: free slots, the next slot never used, the clock hand.
struct Writer {
    free: Vec<u32>,
    next: u32,
    hand: u32,
    /// No more growing (the disk's reserve, or a failed write).
    grow_stopped: bool,
    room_checked: u32,
}

#[derive(Default)]
struct Counts {
    hits: AtomicU64,
    hit_bytes: AtomicU64,
    hit_nanos: AtomicU64,
    misses: AtomicU64,
    miss_read_bytes: AtomicU64,
    asked_bytes: AtomicU64,
    passed: AtomicU64,
    offered: AtomicU64,
    bad: AtomicU64,
    busy: AtomicU64,
    written: AtomicU64,
    dropped: AtomicU64,
    evicted: AtomicU64,
    fill_blocks: AtomicU64,
    fill_planned: AtomicU64,
}

pub(crate) struct Cache {
    dir: PathBuf,
    cap: u32,
    window: u64,
    reserve: u64,
    data: std::fs::File,
    meta: std::fs::File,
    _lock: std::fs::File,
    index: RwLock<Index>,
    refs: Box<[AtomicU8]>,
    files: Mutex<Vec<Option<Package>>>,
    files_dirty: AtomicBool,
    writer: Mutex<Writer>,
    tx: SyncSender<Fill>,
    rx: Mutex<Option<Receiver<Fill>>>,
    queued: AtomicU64,
    used: AtomicU64,
    /// A write failed: nothing more is kept.
    broken: AtomicBool,
    /// Slots whose bytes did not check, for the writer to free.
    spoiled: Mutex<Vec<(u32, Entry)>>,
    counts: Counts,
    since: Mutex<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn write_lock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

/// A read lock without waiting long: a few tries, then none.
fn try_read<T>(m: &RwLock<T>) -> Option<RwLockReadGuard<'_, T>> {
    for i in 0..64 {
        match m.try_read() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if i < 16 => std::hint::spin_loop(),
            Err(std::sync::TryLockError::WouldBlock) => std::thread::yield_now(),
        }
    }
    None
}

fn try_lock<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    for _ in 0..64 {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => std::thread::yield_now(),
        }
    }
    None
}

/// The modification time of `meta`, ns since 1970.
fn stamp(meta: &std::fs::Metadata) -> Option<u64> {
    let t = meta.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() as u64)
}

fn header() -> [u8; HEADER as usize] {
    let mut h = [0u8; HEADER as usize];
    h[..SLOTS_TEXT.len()].copy_from_slice(SLOTS_TEXT);
    h[48..52].copy_from_slice(&(BLOCK as u32).to_le_bytes());
    h
}

fn read_exact_at(file: &std::fs::File, out: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < out.len() {
        match file.seek_read(&mut out[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

fn write_all_at(file: &std::fs::File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => {
                data = &data[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

thread_local! {
    /// This worker's buffer for a miss's window.
    static SPAN: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    /// This worker's buffer for a block read in part.
    static ONE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Cache {
    /// Opens (or makes) the cache in `dir`, holding at most `cap` bytes,
    /// misses reading `window` bytes, not growing while `dir`'s disk has
    /// less than `reserve` bytes free (0: no look). Blocks of package files
    /// whose size or modification time changed, slots past the cap and
    /// entries that do not check are dropped.
    pub(crate) fn open(dir: &Path, cap: u64, window: u64, reserve: u64) -> io::Result<Cache> {
        let cap = u32::try_from(cap / BLOCK).unwrap_or(u32::MAX);
        if cap == 0 {
            return Err(io::Error::other("no room"));
        }
        std::fs::create_dir_all(dir)?;
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(dir.join("lock"))?;
        let open = |name: &str| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(name))
        };
        let data = open("blocks.dat")?;
        let meta = open("slots.dat")?;
        let mut files = std::fs::read_to_string(dir.join("files.txt"))
            .map(|t| parse_files(&t))
            .unwrap_or_default();
        let mut files_dirty = false;
        for f in files.iter_mut() {
            let same = f.as_ref().is_some_and(|p| {
                std::fs::metadata(&p.path)
                    .is_ok_and(|m| m.len() == p.size && stamp(&m) == Some(p.stamp))
            });
            if !same && f.is_some() {
                *f = None;
                files_dirty = true;
            }
        }
        let mut head = [0u8; HEADER as usize];
        let fresh = read_exact_at(&meta, &mut head, 0)? < HEADER as usize || head != header();
        if fresh {
            meta.set_len(0)?;
            data.set_len(0)?;
            write_all_at(&meta, &header(), 0)?;
        }
        // The last slot may hold a file's last block, shorter than a block.
        let mut slots_on_disk = u32::try_from(data.metadata()?.len().div_ceil(BLOCK)).unwrap_or(u32::MAX);
        if slots_on_disk > cap {
            data.set_len(u64::from(cap) * BLOCK)?;
            slots_on_disk = cap;
        }
        let mut raw = vec![0u8; slots_on_disk as usize * ENTRY as usize];
        let got = read_exact_at(&meta, &mut raw, HEADER)?;
        raw.truncate(got);
        meta.set_len(HEADER + u64::from(slots_on_disk) * ENTRY)?;
        let mut index = Index {
            map: HashMap::new(),
            slots: vec![None; slots_on_disk as usize],
        };
        let mut free = Vec::new();
        for slot in 0..slots_on_disk {
            let at = slot as usize * ENTRY as usize;
            let entry = raw.get(at..at + ENTRY as usize).and_then(Entry::decode).filter(|e| {
                files.get(e.file as usize).and_then(Option::as_ref).is_some_and(|p| {
                    let start = u64::from(e.block) * BLOCK;
                    let end = start + u64::from(e.len);
                    // Whole blocks, or the file's last one.
                    end <= p.size && (u64::from(e.len) == BLOCK || end == p.size)
                })
            });
            match entry {
                Some(e) if !index.map.contains_key(&key(e.file, e.block)) => {
                    index.map.insert(key(e.file, e.block), slot);
                    index.slots[slot as usize] = Some(e);
                }
                _ => free.push(slot),
            }
        }
        // Lowest first.
        free.reverse();
        let used = index.map.len() as u64;
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE_BLOCKS);
        let cache = Cache {
            dir: dir.to_owned(),
            cap,
            window,
            reserve,
            data,
            meta,
            _lock: lock_file,
            index: RwLock::new(index),
            refs: (0..cap).map(|_| AtomicU8::new(0)).collect(),
            files: Mutex::new(files),
            files_dirty: AtomicBool::new(files_dirty),
            writer: Mutex::new(Writer {
                free,
                next: slots_on_disk,
                hand: 0,
                grow_stopped: false,
                room_checked: slots_on_disk,
            }),
            tx,
            rx: Mutex::new(Some(rx)),
            queued: AtomicU64::new(0),
            used: AtomicU64::new(used),
            broken: AtomicBool::new(false),
            spoiled: Mutex::new(Vec::new()),
            counts: Counts::default(),
            since: Mutex::new(Instant::now()),
        };
        if cache.files_dirty.load(Ordering::Relaxed) {
            cache.write_files();
        }
        Ok(cache)
    }

    /// The id of package file `path` of `size` bytes modified at `stamp`
    /// (a new one if it changed); `None` past [`MOST_FILES`] or when the
    /// table is busy.
    pub(crate) fn register(&self, path: &str, size: u64, stamp: u64) -> Option<u32> {
        let mut files = try_lock(&self.files)?;
        let package = Package { path: path.to_owned(), size, stamp };
        if let Some(id) = files.iter().position(|f| f.as_ref() == Some(&package)) {
            return Some(id as u32);
        }
        if files.len() >= MOST_FILES {
            return None;
        }
        // The same path with another size or time: its blocks are no more.
        for f in files.iter_mut() {
            if f.as_ref().is_some_and(|p| p.path == path) {
                *f = None;
            }
        }
        files.push(Some(package));
        self.files_dirty.store(true, Ordering::Release);
        Some(files.len() as u32 - 1)
    }

    /// The cache's view of an open package file.
    pub(crate) fn known(&self, path: &str, meta: &std::fs::Metadata) -> Option<Known> {
        let id = self.register(path, meta.len(), stamp(meta)?)?;
        Some(Known { id, len: meta.len() })
    }

    /// Writes `files.txt` anew (temp file, then renamed over).
    fn write_files(&self) -> bool {
        let text = write_files(&lock(&self.files));
        let temp = self.dir.join("files.writing");
        let ok = std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, self.dir.join("files.txt")));
        if let Err(error) = &ok {
            tracing::warn!(%error, dir = %self.dir.display(), "block cache: files.txt cannot be written; nothing more is kept");
        }
        ok.is_ok()
    }

    /// Fills the start of `out` with file `known`'s bytes at `offset`: from
    /// the cache when every block is there, else (a miss) from the window
    /// around them read through `read_at` (as [`FileExt::seek_read`]),
    /// whose blocks are then kept.
    pub(crate) fn read(
        &self,
        known: Known,
        offset: u64,
        out: &mut [u8],
        mut read_at: impl FnMut(&mut [u8], u64) -> io::Result<usize>,
    ) -> Outcome {
        let len = out.len() as u64;
        let Some(end) = offset.checked_add(len) else {
            return Outcome::Pass;
        };
        if len == 0 || end.div_ceil(BLOCK) > u64::from(u32::MAX) {
            return Outcome::Pass;
        }
        let started = Instant::now();
        if (end - 1) / BLOCK - offset / BLOCK < MOST_BLOCKS
            && let Some(n) = self.serve(known, offset, out)
        {
            let c = &self.counts;
            c.hits.fetch_add(1, Ordering::Relaxed);
            c.hit_bytes.fetch_add(n as u64, Ordering::Relaxed);
            c.hit_nanos
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            self.report();
            return Outcome::Served(n);
        }
        let outcome = self.miss(known, offset, out, &mut read_at);
        self.report();
        outcome
    }

    /// `out` from the cache, if every block is there and checks.
    fn serve(&self, known: Known, offset: u64, out: &mut [u8]) -> Option<usize> {
        let end = offset + out.len() as u64;
        let (first, last) = (offset / BLOCK, (end - 1) / BLOCK);
        let entries: Vec<(u32, Entry)> = {
            let Some(index) = try_read(&self.index) else {
                self.counts.busy.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            let mut v = Vec::with_capacity((last - first + 1) as usize);
            for b in first..=last {
                let slot = *index.map.get(&key(known.id, b as u32))?;
                v.push((slot, index.slots.get(slot as usize).copied().flatten()?));
            }
            v
        };
        let mut served = 0usize;
        for (i, &(slot, e)) in entries.iter().enumerate() {
            let start = u64::from(e.block) * BLOCK;
            let stop = start + u64::from(e.len);
            let lo = offset.max(start);
            let hi = end.min(stop);
            if hi <= lo {
                // Past the file's end: only after its last block.
                return (i > 0 && served > 0).then_some(served);
            }
            let to = &mut out[(lo - offset) as usize..(hi - offset) as usize];
            let at = u64::from(slot) * BLOCK;
            let good = if lo == start && hi == stop {
                read_exact_at(&self.data, to, at).ok() == Some(to.len()) && hash64(to) == e.hash
            } else {
                ONE.with_borrow_mut(|one| {
                    one.resize(e.len as usize, 0);
                    let ok = read_exact_at(&self.data, one, at).ok() == Some(one.len()) && hash64(one) == e.hash;
                    if ok {
                        to.copy_from_slice(&one[(lo - start) as usize..(hi - start) as usize]);
                    }
                    ok
                })
            };
            if !good {
                self.counts.bad.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut spoiled) = self.spoiled.try_lock()
                    && spoiled.len() < 4096
                {
                    spoiled.push((slot, e));
                }
                return None;
            }
            self.refs[slot as usize].store(1, Ordering::Relaxed);
            served = (hi - offset) as usize;
            if hi < end && stop < start + BLOCK {
                // The file ends inside this block.
                return Some(served);
            }
        }
        Some(served)
    }

    fn miss(
        &self,
        known: Known,
        offset: u64,
        out: &mut [u8],
        read_at: &mut impl FnMut(&mut [u8], u64) -> io::Result<usize>,
    ) -> Outcome {
        let c = &self.counts;
        let (start, stop) = window_of(offset, out.len() as u64, self.window, known.len);
        let span = stop - start;
        if stop <= offset
            || span > MOST_SPAN
            || self.queued.load(Ordering::Relaxed) + span > QUEUE_BYTES
            || self.broken.load(Ordering::Relaxed)
        {
            c.passed.fetch_add(1, Ordering::Relaxed);
            return Outcome::Pass;
        }
        let filled = SPAN.with_borrow_mut(|buffer| {
            buffer.resize(span as usize, 0);
            let mut got = 0;
            while got < buffer.len() {
                match read_at(&mut buffer[got..], start + got as u64) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(_) => return None,
                }
            }
            let skip = (offset - start) as usize;
            if got <= skip {
                return None;
            }
            let n = (got - skip).min(out.len());
            out[..n].copy_from_slice(&buffer[skip..skip + n]);
            self.keep(known, start, &buffer[..got], true);
            Some(n)
        });
        match filled {
            Some(n) => {
                c.misses.fetch_add(1, Ordering::Relaxed);
                c.miss_read_bytes.fetch_add(span, Ordering::Relaxed);
                c.asked_bytes.fetch_add(out.len() as u64, Ordering::Relaxed);
                Outcome::Served(n)
            }
            None => {
                c.passed.fetch_add(1, Ordering::Relaxed);
                Outcome::Pass
            }
        }
    }

    /// The bytes of file `known` at `offset` read as asked (after a
    /// [`Outcome::Pass`]): the blocks wholly in them, and the file's last
    /// one, are kept.
    pub(crate) fn offer(&self, known: Known, offset: u64, data: &[u8]) {
        let first = offset.div_ceil(BLOCK) * BLOCK;
        if first >= offset + data.len() as u64 {
            return;
        }
        self.counts.offered.fetch_add(1, Ordering::Relaxed);
        self.keep(known, first, &data[(first - offset) as usize..], true);
    }

    /// Queues the blocks of `data` (file bytes from `start`, a block
    /// boundary) to be written: whole ones, and the file's last.
    fn keep(&self, known: Known, start: u64, data: &[u8], used: bool) {
        debug_assert_eq!(start % BLOCK, 0);
        for (i, piece) in data.chunks(BLOCK_USIZE).enumerate() {
            let at = start + i as u64 * BLOCK;
            if piece.len() as u64 != BLOCK && at + piece.len() as u64 != known.len {
                break;
            }
            let Ok(block) = u32::try_from(at / BLOCK) else {
                return;
            };
            if !self.queue(known.id, block, piece, used, false) {
                return;
            }
        }
    }

    /// Hands a block to the writer; `wait`: blocking (our own threads).
    fn queue(&self, file: u32, block: u32, piece: &[u8], used: bool, wait: bool) -> bool {
        let n = piece.len() as u64;
        if !wait && self.queued.load(Ordering::Relaxed) + n > QUEUE_BYTES {
            self.counts.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.queued.fetch_add(n, Ordering::Relaxed);
        let fill = Fill { file, block, used, data: piece.to_vec() };
        let sent = if wait {
            self.tx.send(fill).is_ok()
        } else {
            match self.tx.try_send(fill) {
                Ok(()) => true,
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
            }
        };
        if !sent {
            self.queued.fetch_sub(n, Ordering::Relaxed);
            self.counts.dropped.fetch_add(1, Ordering::Relaxed);
        }
        sent
    }

    /// Writes what is queued (tests; the writer thread runs [`Cache::write_on`]).
    #[cfg(test)]
    fn pump(&self) {
        let rx = lock(&self.rx);
        if let Some(rx) = rx.as_ref() {
            while let Ok(fill) = rx.try_recv() {
                self.apply(fill);
            }
        }
    }

    /// The writer thread: writes every block handed to it.
    fn write_on(&self) {
        let Some(rx) = lock(&self.rx).take() else {
            return;
        };
        for fill in rx.iter() {
            self.apply(fill);
        }
    }

    /// A slot for a new block: a free one, a new one, else (with `evict`)
    /// the clock's next not used since it last passed.
    fn pick(&self, w: &mut Writer, evict: bool) -> Option<u32> {
        if let Some(slot) = w.free.pop() {
            return Some(slot);
        }
        if w.next < self.cap && !w.grow_stopped {
            if self.reserve > 0 && w.next >= w.room_checked {
                w.room_checked = w.next.saturating_add(GROW_STEP);
                if free_bytes(&self.dir).is_some_and(|free| free < self.reserve + u64::from(GROW_STEP) * BLOCK) {
                    w.grow_stopped = true;
                    tracing::info!(slots = w.next, reserve_gb = self.reserve >> 30, "block cache: its disk is near the reserve; not growing (VICTORY_BLOCK_CACHE_RESERVE_GB)");
                }
            }
            if !w.grow_stopped {
                w.next += 1;
                return Some(w.next - 1);
            }
        }
        if !evict || w.next == 0 {
            return None;
        }
        for _ in 0..2 * u64::from(w.next) {
            let h = w.hand;
            w.hand = (h + 1) % w.next;
            if self.refs[h as usize].swap(0, Ordering::Relaxed) == 0 {
                return Some(h);
            }
        }
        Some(w.hand)
    }

    fn apply(&self, fill: Fill) {
        self.queued.fetch_sub(fill.data.len() as u64, Ordering::Relaxed);
        if self.broken.load(Ordering::Relaxed) {
            return;
        }
        let mut w = lock(&self.writer);
        // Blocks that did not check, if their slots still hold them.
        let spoiled = std::mem::take(&mut *lock(&self.spoiled));
        for (slot, e) in spoiled {
            let mut ix = write_lock(&self.index);
            if ix.slots.get(slot as usize).copied().flatten() == Some(e) {
                ix.map.remove(&key(e.file, e.block));
                ix.slots[slot as usize] = None;
                drop(ix);
                self.used.fetch_sub(1, Ordering::Relaxed);
                if write_all_at(&self.meta, &[0u8; ENTRY as usize], HEADER + u64::from(slot) * ENTRY).is_err() {
                    self.broken.store(true, Ordering::Relaxed);
                    return;
                }
                w.free.push(slot);
            }
        }
        let k = key(fill.file, fill.block);
        if self.index.read().unwrap_or_else(|e| e.into_inner()).map.contains_key(&k) {
            return;
        }
        if self.files_dirty.swap(false, Ordering::AcqRel) && !self.write_files() {
            self.broken.store(true, Ordering::Relaxed);
            return;
        }
        let Some(slot) = self.pick(&mut w, fill.used) else {
            self.counts.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let old = {
            let mut ix = write_lock(&self.index);
            let old = ix.slots.get(slot as usize).copied().flatten();
            if let Some(o) = old {
                ix.map.remove(&key(o.file, o.block));
                ix.slots[slot as usize] = None;
            }
            old
        };
        let entry_at = HEADER + u64::from(slot) * ENTRY;
        let entry = Entry {
            file: fill.file,
            block: fill.block,
            len: fill.data.len() as u32,
            hash: hash64(&fill.data),
        };
        let written = (if old.is_some() {
            self.used.fetch_sub(1, Ordering::Relaxed);
            self.counts.evicted.fetch_add(1, Ordering::Relaxed);
            write_all_at(&self.meta, &[0u8; ENTRY as usize], entry_at)
        } else {
            Ok(())
        })
        .and_then(|()| write_all_at(&self.data, &fill.data, u64::from(slot) * BLOCK))
        .and_then(|()| write_all_at(&self.meta, &entry.encode(), entry_at));
        if let Err(error) = written {
            tracing::warn!(%error, dir = %self.dir.display(), "block cache: a write failed; nothing more is kept");
            self.broken.store(true, Ordering::Relaxed);
            return;
        }
        {
            let mut ix = write_lock(&self.index);
            if ix.slots.len() <= slot as usize {
                ix.slots.resize(slot as usize + 1, None);
            }
            ix.slots[slot as usize] = Some(entry);
            ix.map.insert(k, slot);
        }
        self.refs[slot as usize].store(u8::from(fill.used), Ordering::Relaxed);
        self.used.fetch_add(1, Ordering::Relaxed);
        self.counts.written.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether every block of `start..end` of file `id` is held.
    fn holds(&self, id: u32, start: u64, end: u64) -> bool {
        if end <= start {
            return true;
        }
        let Some(ix) = try_read(&self.index) else {
            return false;
        };
        (start / BLOCK..=(end - 1) / BLOCK).all(|b| u32::try_from(b).is_ok_and(|b| ix.map.contains_key(&key(id, b))))
    }

    /// Whether the blocks are full and no slot may be taken without eviction.
    fn full(&self) -> bool {
        if self.broken.load(Ordering::Relaxed) {
            return true;
        }
        let w = lock(&self.writer);
        w.free.is_empty() && (w.next >= self.cap || w.grow_stopped)
    }

    fn report(&self) {
        let Ok(mut since) = self.since.try_lock() else {
            return;
        };
        let elapsed = since.elapsed();
        if elapsed < REPORT {
            return;
        }
        *since = Instant::now();
        drop(since);
        let c = &self.counts;
        let take = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
        let (hits, hit_bytes, hit_nanos, misses, miss_bytes, asked) = (
            take(&c.hits),
            take(&c.hit_bytes),
            take(&c.hit_nanos),
            take(&c.misses),
            take(&c.miss_read_bytes),
            take(&c.asked_bytes),
        );
        let (passed, offered, bad, busy, written, dropped, evicted) = (
            take(&c.passed),
            take(&c.offered),
            take(&c.bad),
            take(&c.busy),
            take(&c.written),
            take(&c.dropped),
            take(&c.evicted),
        );
        let mb = |b: u64| format!("{:.1}", b as f64 / 1e6);
        tracing::info!(
            hits,
            hit_mb = mb(hit_bytes),
            hit_ms_mean = format_args!("{:.2}", if hits == 0 { 0.0 } else { hit_nanos as f64 / hits as f64 / 1e6 }),
            misses,
            miss_read_mb = mb(miss_bytes),
            miss_asked_mb = mb(asked),
            passed,
            offered,
            bad,
            busy,
            written_blocks = written,
            dropped_blocks = dropped,
            evicted,
            held_gb = format_args!("{:.2}", self.used.load(Ordering::Relaxed) as f64 * BLOCK as f64 / f64::from(1u32 << 30)),
            cap_gb = (u64::from(self.cap) * BLOCK) >> 30,
            fill_blocks = c.fill_blocks.load(Ordering::Relaxed),
            fill_planned = c.fill_planned.load(Ordering::Relaxed),
            "block cache: last {:.0} s (VICTORY_BLOCK_CACHE_GB, VICTORY_BLOCK_CACHE_WINDOW_KB, VICTORY_BLOCK_CACHE_FILL)",
            elapsed.as_secs_f64()
        );
    }
}

/// Free bytes for the caller on `dir`'s disk.
fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path; the out pointers are ours or null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

// The run's cache.

static CACHE: OnceLock<Option<&'static Cache>> = OnceLock::new();

/// The cache, when it is on and open.
pub(crate) fn cache() -> Option<&'static Cache> {
    CACHE.get().copied().flatten()
}

/// Opens the cache as the switches ask, with its writer and its background
/// fill; once, before the title's first instruction. Nothing without
/// `VICTORY_BLOCK_CACHE_GB`.
pub fn start() {
    CACHE.get_or_init(|| {
        let cap = cap_bytes(std::env::var("VICTORY_BLOCK_CACHE_GB").ok().as_deref());
        let window = window_bytes(std::env::var("VICTORY_BLOCK_CACHE_WINDOW_KB").ok().as_deref());
        let dir = std::env::var_os("VICTORY_BLOCK_CACHE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(|base| PathBuf::from(base).join("victory").join("cache").join("blocks"))
            });
        tracing::info!(
            cap_gb = cap >> 30,
            window_kb = window >> 10,
            dir = dir.as_ref().map(|d| d.display().to_string()),
            "block cache (VICTORY_BLOCK_CACHE_GB, 0: off; VICTORY_BLOCK_CACHE_WINDOW_KB; VICTORY_BLOCK_CACHE_DIR)"
        );
        if cap == 0 {
            return None;
        }
        let dir = dir?;
        let reserve = number("VICTORY_BLOCK_CACHE_RESERVE_GB", RESERVE_GB).min(1 << 20) << 30;
        let started = Instant::now();
        let cache = match Cache::open(&dir, cap, window, reserve) {
            Ok(cache) => &*Box::leak(Box::new(cache)),
            Err(error) => {
                tracing::warn!(%error, dir = %dir.display(), "block cache: cannot be opened (another run may hold it); running without");
                return None;
            }
        };
        tracing::info!(
            held_gb = format_args!("{:.2}", cache.used.load(Ordering::Relaxed) as f64 * BLOCK as f64 / f64::from(1u32 << 30)),
            files = lock(&cache.files).iter().flatten().count(),
            ms = started.elapsed().as_millis() as u64,
            "block cache: open"
        );
        if std::thread::Builder::new()
            .name("block cache".into())
            .spawn(move || cache.write_on())
            .is_err()
        {
            tracing::warn!("block cache: no writer thread; running without");
            return None;
        }
        if let Some(record) = fill_record() {
            let quiet = Duration::from_millis(number("VICTORY_BLOCK_CACHE_FILL_QUIET_MS", FILL_QUIET_MS).min(60_000));
            let _ = std::thread::Builder::new()
                .name("block cache fill".into())
                .spawn(move || fill(cache, &record, quiet));
        }
        Some(cache)
    });
}

/// Fills the cache from `record` now, with no title running (`victory
/// cache-fill`); a line every 10 s. What was held after it, in blocks.
pub fn fill_now(record: &Path) -> Result<u64, String> {
    // (The fill is run here, not beside a title.)
    // SAFETY: called before any other thread of ours is started.
    unsafe { std::env::set_var("VICTORY_BLOCK_CACHE_FILL", "0") };
    start();
    let cache = cache().ok_or("the cache is off or cannot be opened (VICTORY_BLOCK_CACHE_GB; another run may hold it)")?;
    let before = cache.used.load(Ordering::Relaxed);
    let began = Instant::now();
    println!("{before} blocks of 64 KiB held before");
    std::thread::scope(|s| {
        let filling = s.spawn(|| fill(cache, record, Duration::ZERO));
        let mut said = Instant::now();
        while !filling.is_finished() || cache.queued.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(100));
            if cache.broken.load(Ordering::Relaxed) {
                break;
            }
            if said.elapsed() >= Duration::from_secs(10) {
                said = Instant::now();
                println!(
                    "{} of {} blocks read, {} held, {} s",
                    cache.counts.fill_blocks.load(Ordering::Relaxed),
                    cache.counts.fill_planned.load(Ordering::Relaxed),
                    cache.used.load(Ordering::Relaxed),
                    began.elapsed().as_secs()
                );
            }
        }
    });
    // The block the writer took last is in its slot once its lock is free.
    drop(lock(&cache.writer));
    if cache.broken.load(Ordering::Relaxed) {
        return Err("the cache could not be written".into());
    }
    let held = cache.used.load(Ordering::Relaxed);
    println!("{held} blocks held after {} s ({} more)", began.elapsed().as_secs(), held.saturating_sub(before));
    Ok(held)
}

/// The record `VICTORY_BLOCK_CACHE_FILL` names (module comment).
fn fill_record() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    match std::env::var("VICTORY_BLOCK_CACHE_FILL").as_deref().map(str::trim) {
        Ok("0") | Ok("off") => None,
        Err(_) | Ok("") | Ok("1") => var("VICTORY_READ_PREFETCH").or_else(|| var("VICTORY_READ_RECORD")),
        Ok(path) => Some(PathBuf::from(path)),
    }
}

/// The cache's view of a package file the title opened, if the cache is on.
pub(crate) fn known(file: &std::fs::File) -> Option<Known> {
    use std::os::windows::io::AsRawHandle;
    let cache = cache()?;
    let path = super::read_load::final_path(file.as_raw_handle())?;
    cache.known(&path, &file.metadata().ok()?)
}

/// Whether the cache holds every block of `start..end` of the file at host
/// path `path` (the read-ahead leaves those out).
pub(crate) fn holds_path(path: &str, start: u64, end: u64) -> bool {
    let Some(cache) = cache() else {
        return false;
    };
    let id = {
        let Some(files) = try_lock(&cache.files) else {
            return false;
        };
        match files.iter().rposition(|f| f.as_ref().is_some_and(|p| p.path == path)) {
            Some(id) => id as u32,
            None => return false,
        }
    };
    cache.holds(id, start, end)
}

/// The background fill: the record's blocks not held yet, read by file and
/// offset while the title's DirectStorage reads are done, into free slots.
fn fill(cache: &'static Cache, record: &Path, quiet: Duration) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // SAFETY: our own thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let parsed = std::fs::read_to_string(record)
        .map_err(|e| e.to_string())
        .and_then(|t| super::read_load::parse_record(&t));
    let record_data = match parsed {
        Ok(r) => r,
        Err(error) => {
            tracing::warn!(path = %record.display(), error, "block cache: no record to fill from");
            return;
        }
    };
    // Each recorded file: its id, length and a low-priority handle.
    let mut opened: Vec<Option<(Known, std::fs::File)>> = Vec::with_capacity(record_data.files.len());
    for path in &record_data.files {
        let entry = std::fs::File::open(path).ok().and_then(|f| {
            let known = cache.known(path, &f.metadata().ok()?)?;
            let hint = FILE_IO_PRIORITY_HINT_INFO { PriorityHint: IoPriorityHintLow };
            // SAFETY: our handle; a structure of the size given.
            unsafe {
                SetFileInformationByHandle(
                    f.as_raw_handle(),
                    FileIoPriorityHintInfo,
                    std::ptr::from_ref(&hint).cast(),
                    size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
                )
            };
            Some((known, f))
        });
        opened.push(entry);
    }
    let most = cache.cap as usize;
    let mut blocks: Vec<(u32, u32)> = Vec::new();
    let mut by_id: HashMap<u32, usize> = HashMap::new();
    let largest = match number("VICTORY_BLOCK_CACHE_FILL_MOST_KB", 0) {
        0 => u64::MAX,
        kb => kb.saturating_mul(1024),
    };
    for r in &record_data.ranges {
        if r.len > largest {
            continue;
        }
        let Some((known, _)) = opened.get(r.file as usize).and_then(Option::as_ref) else {
            continue;
        };
        by_id.insert(known.id, r.file as usize);
        let end = r.offset.saturating_add(r.len).min(known.len);
        if end <= r.offset {
            continue;
        }
        for b in r.offset / BLOCK..=(end - 1) / BLOCK {
            if let Ok(b) = u32::try_from(b) {
                blocks.push((known.id, b));
            }
        }
        if blocks.len() > 4 * most {
            break;
        }
    }
    let held = {
        let ix = cache.index.read().unwrap_or_else(|e| e.into_inner());
        blocks.retain(|&(f, b)| !ix.map.contains_key(&key(f, b)));
        ix.map.len()
    };
    let plan = fill_plan(blocks, FILL_GAP, FILL_RUN);
    let planned: u64 = plan.iter().map(|r| u64::from(r.2)).sum();
    cache.counts.fill_planned.store(planned, Ordering::Relaxed);
    tracing::info!(
        path = %record.display(),
        reads = plan.len(),
        planned_gb = format_args!("{:.2}", planned as f64 * BLOCK as f64 / f64::from(1u32 << 30)),
        held_blocks = held,
        quiet_ms = quiet.as_millis() as u64,
        "block cache: filling from the record (VICTORY_BLOCK_CACHE_FILL, VICTORY_BLOCK_CACHE_FILL_QUIET_MS)"
    );
    let started = Instant::now();
    let mut buffer = vec![0u8; FILL_RUN as usize * BLOCK_USIZE];
    let mut done = 0u64;
    let mut stopped = "done";
    for (id, first, count) in plan {
        if cache.full() {
            stopped = "the cache is full";
            break;
        }
        let Some((known, file)) = by_id.get(&id).and_then(|&i| opened[i].as_ref()) else {
            continue;
        };
        if cache.holds(id, u64::from(first) * BLOCK, u64::from(first + count) * BLOCK) {
            continue;
        }
        wait_quiet(cache, quiet);
        let at = u64::from(first) * BLOCK;
        let len = (u64::from(count) * BLOCK).min(known.len.saturating_sub(at)) as usize;
        let got = match read_exact_at(file, &mut buffer[..len], at) {
            Ok(n) => n,
            Err(error) => {
                tracing::warn!(%error, "block cache: a fill read failed; that file left out");
                continue;
            }
        };
        for (i, piece) in buffer[..got].chunks(BLOCK_USIZE).enumerate() {
            let pos = at + i as u64 * BLOCK;
            if piece.len() as u64 != BLOCK && pos + piece.len() as u64 != known.len {
                break;
            }
            if cache.queue(id, first + i as u32, piece, false, true) {
                done += 1;
            }
        }
        cache.counts.fill_blocks.store(done, Ordering::Relaxed);
    }
    tracing::info!(
        blocks = done,
        gb = format_args!("{:.2}", done as f64 * BLOCK as f64 / f64::from(1u32 << 30)),
        seconds = started.elapsed().as_secs(),
        stopped,
        "block cache: fill from the record over"
    );
}

/// Waits until the title has had no DirectStorage read outstanding for
/// `quiet`, and the writer's queue is at most half full.
fn wait_quiet(cache: &Cache, quiet: Duration) {
    let mut since = Instant::now();
    loop {
        if super::dstorage::title_reads_outstanding() > 0 || cache.queued.load(Ordering::Relaxed) > QUEUE_BYTES / 2 {
            since = Instant::now();
        } else if since.elapsed() >= quiet {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251 + i / 65_536) as u8).collect()
    }

    fn reader<'a>(data: &'a [u8], reads: &'a AtomicUsize) -> impl FnMut(&mut [u8], u64) -> io::Result<usize> + 'a {
        move |out, at| {
            reads.fetch_add(1, Ordering::Relaxed);
            let at = (at as usize).min(data.len());
            let n = out.len().min(data.len() - at);
            out[..n].copy_from_slice(&data[at..at + n]);
            Ok(n)
        }
    }

    /// A package file in `dir` with `data`, the cache's id for it.
    fn package(cache: &Cache, dir: &Path, name: &str, data: &[u8]) -> Known {
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        cache.known(path.to_str().unwrap(), &meta).unwrap()
    }

    #[test]
    fn the_switches() {
        assert_eq!(cap_bytes(None), 0);
        assert_eq!(cap_bytes(Some("")), 0);
        assert_eq!(cap_bytes(Some("0")), 0);
        assert_eq!(cap_bytes(Some("off")), 0);
        assert_eq!(cap_bytes(Some("x")), 0);
        assert_eq!(cap_bytes(Some("40")), 40 << 30);
        assert_eq!(cap_bytes(Some("99999")), 1024 << 30);
        assert_eq!(window_bytes(None), 128 << 10);
        assert_eq!(window_bytes(Some("64")), 64 << 10);
        assert_eq!(window_bytes(Some("200")), 192 << 10);
        assert_eq!(window_bytes(Some("1")), 64 << 10);
        assert_eq!(window_bytes(Some("5000")), 1024 << 10);
    }

    #[test]
    fn xxhash64_vectors() {
        assert_eq!(hash64(b""), 0xEF46_DB37_51D8_E999);
        assert_eq!(hash64(b"abc"), 0x44BC_2CF5_AD77_0999);
        let long = bytes(1000);
        assert_ne!(hash64(&long), hash64(&long[..999]));
    }

    #[test]
    fn entries_round_trip_and_torn_ones_are_none() {
        let e = Entry { file: 3, block: 77, len: 65_536, hash: 0x1234_5678_9abc_def0 };
        let mut b = e.encode();
        assert_eq!(Entry::decode(&b), Some(e));
        b[5] ^= 1;
        assert_eq!(Entry::decode(&b), None);
        assert_eq!(Entry::decode(&[0u8; 32]), None);
        let short = Entry { len: 0, ..e };
        assert_eq!(Entry::decode(&short.encode()), None);
    }

    #[test]
    fn the_file_table_round_trips() {
        let files = vec![
            Some(Package { path: r"F:\a b\levels.rpf".into(), size: 76_155_065_056, stamp: 1_700_000_000_123_456_700 }),
            None,
            Some(Package { path: r"F:\x.ttpf".into(), size: 1, stamp: 2 }),
        ];
        assert_eq!(parse_files(&write_files(&files)), files);
        assert!(parse_files("nonsense\n0\t1\t2\tF:\\a\n").is_empty());
        let bad = format!("{FILES_HEADER}\n0\tx\t2\tF:\\a\n1\t5\t6\tF:\\b\n");
        assert_eq!(parse_files(&bad), vec![None, Some(Package { path: r"F:\b".into(), size: 5, stamp: 6 })]);
    }

    #[test]
    fn windows_are_aligned_and_cut_at_the_end() {
        let w = 128 << 10;
        assert_eq!(window_of(100, 10, w, 1 << 30), (0, w));
        assert_eq!(window_of(w - 5, 10, w, 1 << 30), (0, 2 * w));
        assert_eq!(window_of(w, w, w, 1 << 30), (w, 2 * w));
        assert_eq!(window_of(1000, 10, w, 5000), (0, 5000));
    }

    #[test]
    fn the_fill_plan_joins_neighbours() {
        let plan = fill_plan(vec![(1, 10), (0, 5), (1, 11), (1, 16), (1, 30), (0, 5), (0, 6)], 4, 64);
        assert_eq!(plan, vec![(0, 5, 2), (1, 10, 7), (1, 30, 1)]);
        let long: Vec<(u32, u32)> = (0..10).map(|b| (0, b)).collect();
        assert_eq!(fill_plan(long, 0, 4), vec![(0, 0, 4), (0, 4, 4), (0, 8, 2)]);
    }

    #[test]
    fn a_miss_keeps_its_window_and_the_next_read_comes_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("c"), 64 << 20, 128 << 10, 0).unwrap();
        let data = bytes(1 << 20);
        let known = package(&cache, dir.path(), "p.rpf", &data);
        let reads = AtomicUsize::new(0);
        let mut out = vec![0u8; 5000];
        assert_eq!(cache.read(known, 70_000, &mut out, reader(&data, &reads)), Outcome::Served(5000));
        assert_eq!(out, data[70_000..75_000]);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        cache.pump();
        // Both blocks of the 128 KiB window are there now.
        let mut out = vec![0u8; 100_000];
        assert_eq!(cache.read(known, 20_000, &mut out, reader(&data, &reads)), Outcome::Served(100_000));
        assert_eq!(out, data[20_000..120_000]);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(cache.counts.hits.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn blocks_stay_for_the_next_run_while_the_file_is_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("c");
        let data = bytes(300_000);
        let reads = AtomicUsize::new(0);
        let known = {
            let cache = Cache::open(&at, 64 << 20, 64 << 10, 0).unwrap();
            let known = package(&cache, dir.path(), "p.rpf", &data);
            let mut out = vec![0u8; 300_000];
            assert_eq!(cache.read(known, 0, &mut out, reader(&data, &reads)), Outcome::Served(300_000));
            cache.pump();
            known
        };
        let cache = Cache::open(&at, 64 << 20, 64 << 10, 0).unwrap();
        let path = dir.path().join("p.rpf");
        let again = cache.known(path.to_str().unwrap(), &std::fs::metadata(&path).unwrap()).unwrap();
        assert_eq!(again.id, known.id);
        let mut out = vec![0u8; 1000];
        // The file's last block, partly.
        assert_eq!(cache.read(again, 299_500, &mut out, reader(&data, &reads)), Outcome::Served(500));
        assert_eq!(out[..500], data[299_500..]);
        assert_eq!(cache.read(again, 1, &mut out, reader(&data, &reads)), Outcome::Served(1000));
        assert_eq!(out, data[1..1001]);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        drop(cache);
        // Changed: its blocks are gone.
        let changed = bytes(300_001);
        std::fs::write(&path, &changed).unwrap();
        let cache = Cache::open(&at, 64 << 20, 64 << 10, 0).unwrap();
        assert_eq!(cache.index.read().unwrap().map.len(), 0);
        let k = cache.known(path.to_str().unwrap(), &std::fs::metadata(&path).unwrap()).unwrap();
        assert_eq!(cache.read(k, 1, &mut out, reader(&changed, &reads)), Outcome::Served(1000));
        assert_eq!(out, changed[1..1001]);
    }

    #[test]
    fn a_block_that_does_not_check_is_read_from_the_package() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("c");
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        let cache = Cache::open(&at, 64 << 20, 64 << 10, 0).unwrap();
        let known = package(&cache, dir.path(), "p.rpf", &data);
        let mut out = vec![0u8; 100];
        cache.read(known, 0, &mut out, reader(&data, &reads));
        cache.pump();
        // Spoil the cached bytes behind the cache's back.
        write_all_at(&cache.data, &[0xAA; 16], 10).unwrap();
        assert_eq!(cache.read(known, 0, &mut out, reader(&data, &reads)), Outcome::Served(100));
        assert_eq!(out, data[..100]);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert_eq!(cache.counts.bad.load(Ordering::Relaxed), 1);
        // Written again from that read: from the cache once more.
        cache.pump();
        assert_eq!(cache.read(known, 0, &mut out, reader(&data, &reads)), Outcome::Served(100));
        assert_eq!(out, data[..100]);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_full_cache_takes_the_blocks_not_used_since() {
        let dir = tempfile::tempdir().unwrap();
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        // Four slots.
        let cache = Cache::open(&dir.path().join("c"), 4 * BLOCK, 64 << 10, 0).unwrap();
        let known = package(&cache, dir.path(), "p.rpf", &data);
        let mut out = vec![0u8; 10];
        for b in 0..6u64 {
            assert_eq!(cache.read(known, b * BLOCK + 7, &mut out, reader(&data, &reads)), Outcome::Served(10));
            assert_eq!(out, data[(b * BLOCK + 7) as usize..(b * BLOCK + 17) as usize]);
            cache.pump();
        }
        assert_eq!(cache.index.read().unwrap().map.len(), 4);
        assert_eq!(std::fs::metadata(dir.path().join("c").join("blocks.dat")).unwrap().len(), 4 * BLOCK);
        for b in 0..6u64 {
            assert_eq!(cache.read(known, b * BLOCK + 3, &mut out, reader(&data, &reads)), Outcome::Served(10));
            assert_eq!(out, data[(b * BLOCK + 3) as usize..(b * BLOCK + 13) as usize]);
            cache.pump();
        }
        drop(cache);
        // A smaller cap: the file is cut to it.
        let cache = Cache::open(&dir.path().join("c"), 2 * BLOCK, 64 << 10, 0).unwrap();
        assert!(cache.index.read().unwrap().map.len() <= 2);
        assert_eq!(std::fs::metadata(dir.path().join("c").join("blocks.dat")).unwrap().len(), 2 * BLOCK);
    }

    #[test]
    fn a_long_read_passes_and_its_blocks_are_offered() {
        let dir = tempfile::tempdir().unwrap();
        let data = bytes(8 << 20);
        let reads = AtomicUsize::new(0);
        let cache = Cache::open(&dir.path().join("c"), 64 << 20, 128 << 10, 0).unwrap();
        let known = package(&cache, dir.path(), "p.rpf", &data);
        let mut out = vec![0u8; 3 << 20];
        assert_eq!(cache.read(known, 1000, &mut out, reader(&data, &reads)), Outcome::Pass);
        out.copy_from_slice(&data[1000..1000 + (3 << 20)]);
        cache.offer(known, 1000, &out);
        cache.pump();
        // Blocks 1..=47 are wholly inside; 0 is not.
        assert!(cache.holds(known.id, BLOCK, 48 * BLOCK));
        assert!(!cache.holds(known.id, 0, BLOCK));
        let mut part = vec![0u8; 200_000];
        assert_eq!(cache.read(known, 2 * BLOCK + 5, &mut part, reader(&data, &reads)), Outcome::Served(200_000));
        assert_eq!(part, data[(2 * BLOCK + 5) as usize..(2 * BLOCK + 5) as usize + 200_000]);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_failed_read_passes_and_keeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("c"), 64 << 20, 128 << 10, 0).unwrap();
        let known = package(&cache, dir.path(), "p.rpf", &bytes(1 << 20));
        let mut out = vec![0u8; 100];
        let failing = |_: &mut [u8], _: u64| Err(io::Error::other("no"));
        assert_eq!(cache.read(known, 0, &mut out, failing), Outcome::Pass);
        cache.pump();
        assert_eq!(cache.index.read().unwrap().map.len(), 0);
    }

    #[test]
    fn a_second_run_does_not_open_a_cache_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let first = Cache::open(&dir.path().join("c"), 64 << 20, 128 << 10, 0).unwrap();
        assert!(Cache::open(&dir.path().join("c"), 64 << 20, 128 << 10, 0).is_err());
        drop(first);
        assert!(Cache::open(&dir.path().join("c"), 64 << 20, 128 << 10, 0).is_ok());
    }

    #[test]
    fn concurrent_reads_and_writes_give_the_files_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let data = bytes(4 << 20);
        // Few slots, so slots are taken again while read.
        let cache = Cache::open(&dir.path().join("c"), 8 * BLOCK, 64 << 10, 0).unwrap();
        let known = package(&cache, dir.path(), "p.rpf", &data);
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    cache.pump();
                    std::thread::yield_now();
                }
            });
            let mut readers = Vec::new();
            for t in 0..4u64 {
                let (cache, data) = (&cache, &data);
                readers.push(s.spawn(move || {
                    let reads = AtomicUsize::new(0);
                    let mut out = vec![0u8; 3000];
                    for i in 0..400u64 {
                        let at = (i * 7919 + t * 104_729) % (data.len() as u64 - 3000);
                        let at = at % (16 * BLOCK);
                        match cache.read(known, at, &mut out, reader(data, &reads)) {
                            Outcome::Served(n) => assert_eq!(out[..n], data[at as usize..at as usize + n]),
                            Outcome::Pass => {}
                        }
                    }
                }));
            }
            for r in readers {
                r.join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert!(cache.counts.hits.load(Ordering::Relaxed) + cache.counts.misses.load(Ordering::Relaxed) > 0);
    }
}
