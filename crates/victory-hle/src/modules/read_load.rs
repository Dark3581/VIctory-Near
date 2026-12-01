//! Package reads recorded in one run and read ahead of the title in the
//! next, for a package on a hard disk: what the title read, and when, is
//! written down; on a later start a background reader reads the same
//! ranges, in the same order, before the title asks for them.
//!
//! The title's reads are buffered (DirectStorage's files are opened and
//! reopened without `FILE_FLAG_NO_BUFFERING` unless `VICTORY_DSTORAGE_IO`
//! is `direct`), so the reader needs no cache of its own: it reads with
//! buffered reads too, which leave the bytes in the host's file cache, and
//! the title's later reads of them are served from there. Memory stays the
//! host's to manage: cached bytes not yet used are given up before anything
//! else runs short. While prefetching, the title's own opens that ask for no
//! buffering (read-only ones) are made buffered, so their reads reach the
//! cache too.
//!
//! The switches (read once, at start):
//!
//! - `VICTORY_READ_RECORD=<file>`: every title file read (DirectStorage
//!   requests and the title's `ReadFile`) is added to that record: seconds
//!   since start, file, offset and length, joined into ranges. The record is
//!   merged with what the file already holds (it grows as more is played;
//!   delete it to start again), compacted at start, then appended to and
//!   handed to the host every 3 s and at exit, so a killed process loses at
//!   most those seconds.
//! - `VICTORY_READ_PREFETCH=<file>`: the record read ahead. Its ranges are
//!   read in recorded order: in windows of 5 s of the record, sorted by file
//!   and offset, ranges at most 512 KiB apart joined into one read (up to
//!   64 MiB), read 1 MiB at a time by one low-priority thread that waits
//!   while any title read is in progress. Bytes the title has read already
//!   are not read again. A missing or unreadable record is a warning; the
//!   run goes on without. The same file may be named by both switches.
//! - `VICTORY_READ_PREFETCH_MB=<n>` (10240): the most read ahead, gaps
//!   included; ranges past it in recorded order are left out. The default
//!   suits a 32 GB machine whose title takes 11 to 16 GB.
//! - `VICTORY_READ_PREFETCH_SKIP` (1): ranges the record has before the
//!   time since start are left out, so a reader that fell behind (it was 83 s
//!   behind in one run, reading what the title had read already or no longer
//!   needed, and only taking the disk from it) jumps to the title's time.
//!   0: every range in order, as before 2026-11-28.
//! - `VICTORY_READ_PREFETCH_QUIET_MS` (50): a piece is read only once no
//!   title read has been in progress for that long, so the reader takes the
//!   disk in the title's pauses, not between two of its reads. 0: as soon as
//!   none is in progress, as before 2026-11-28.
//! - `VICTORY_READ_PREFETCH_YIELD` (1): nor while the title has DirectStorage
//!   reads submitted and not done (a batch waiting for its turn is the
//!   title's too, and a hard disk's queue of 12 holds 150 ms of seeks). 0:
//!   only reads in progress count, as before 2026-11-28.
//! - `VICTORY_READ_PREFETCH_FREE_MB` (4096): nor while the PC has less
//!   physical memory free than this. Under host memory pressure the bytes
//!   read ahead are dropped from the host's cache before the title reads
//!   them (in a run with 1.2 GB free in the median, title reads of ranges
//!   read ahead took 5 to 27 ms on average: from the disk again), so the
//!   read only took the disk. 0: whatever is free.
//!
//! Every 5 s with reads or prefetching, a line "read load: last 5 s" says
//! what was read ahead, how many title reads found their bytes read ahead
//! (`ram_`) or not (`disk_`), with their mean time and how many took under
//! a millisecond, and how far in the record the reader is against the time
//! since start.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The record's first line.
const HEADER: &str = "# victory read record 1";
/// Reads of one file that touch and lie at most this far apart in time are
/// one range.
const JOIN_MS: u32 = 2_000;
/// Prefetch order: windows of the record, sorted by file and offset inside.
const WINDOW_MS: u32 = 5_000;
/// Ranges at most this far apart are read together, the gap with them.
const GAP: u64 = 512 << 10;
/// The longest one joined read.
const RUN: u64 = 64 << 20;
/// Read at a time; the longest a title read waits behind the reader.
const PIECE: u64 = 1 << 20;
const BUDGET_MB: u64 = 10_240;
/// Ranges kept in memory for the record (and for each other set); past it
/// new ones are not recorded.
const MOST_RANGES: usize = 1_000_000;
/// Title reads waiting to be folded in; past it they are dropped.
const MOST_EVENTS: usize = 1_000_000;

// The record format (pure).

/// One recorded range: when it was first read (ms since start), which file
/// (an index into [`Record::files`]), and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    pub t_ms: u32,
    pub file: u32,
    pub offset: u64,
    pub len: u64,
}

/// A record: host paths, and ranges naming them by index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Record {
    pub files: Vec<String>,
    pub ranges: Vec<Range>,
}

fn seconds(t_ms: u32) -> String {
    format!("{}.{:03}", t_ms / 1000, t_ms % 1000)
}

fn file_line(id: u32, path: &str) -> String {
    format!("F\t{id}\t{path}\n")
}

fn range_line(r: &Range) -> String {
    format!(
        "R\t{}\t{}\t{}\t{}\n",
        seconds(r.t_ms),
        r.file,
        r.offset,
        r.len
    )
}

/// The record as text: the header, `F <id> <path>` for each file, then
/// `R <seconds> <file id> <offset> <length>` for each range (tabs between).
pub(crate) fn write_record(record: &Record) -> String {
    let mut out = format!("{HEADER}\n");
    for (id, path) in record.files.iter().enumerate() {
        out += &file_line(id as u32, path);
    }
    for r in &record.ranges {
        out += &range_line(r);
    }
    out
}

/// Reads a record. File ids may be any numbers, defined before use (later
/// lines may define more files, as appends do); they become indices in
/// order of definition. A last line without its line end (a write cut
/// short) is left out; anything else malformed fails the whole record.
pub(crate) fn parse_record(text: &str) -> Result<Record, String> {
    let complete = match text.rfind('\n') {
        Some(end) => &text[..end],
        None => "",
    };
    let mut lines = complete.lines().enumerate();
    match lines.next() {
        Some((_, first)) if first.trim_end() == HEADER => {}
        _ => return Err("not a read record (first line)".into()),
    }
    let mut record = Record::default();
    let mut ids: HashMap<u32, u32> = HashMap::new();
    for (n, line) in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || format!("line {}: {line:?}", n + 1);
        let mut fields = line.split('\t');
        match fields.next() {
            Some("F") => {
                let id = fields
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    .ok_or_else(bad)?;
                let path = fields.next().filter(|p| !p.is_empty()).ok_or_else(bad)?;
                if fields.next().is_some() {
                    return Err(bad());
                }
                let index = record.files.len() as u32;
                record.files.push(path.to_owned());
                ids.insert(id, index);
            }
            Some("R") => {
                let secs = fields
                    .next()
                    .and_then(|v| v.parse::<f64>().ok())
                    .ok_or_else(bad)?;
                let id = fields
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    .ok_or_else(bad)?;
                let offset = fields
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or_else(bad)?;
                let len = fields
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or_else(bad)?;
                if fields.next().is_some() || !secs.is_finite() || !(0.0..=4.0e6).contains(&secs) {
                    return Err(bad());
                }
                let file = *ids.get(&id).ok_or_else(bad)?;
                if len == 0 || offset.checked_add(len).is_none() {
                    return Err(bad());
                }
                record.ranges.push(Range {
                    t_ms: (secs * 1000.0).round() as u32,
                    file,
                    offset,
                    len,
                });
            }
            _ => return Err(bad()),
        }
    }
    Ok(record)
}

// Ranges of one file (pure).

/// Disjoint byte ranges of one file, each with the time it was first read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ranges {
    /// Start: (end, ms).
    map: BTreeMap<u64, (u64, u32)>,
}

impl Ranges {
    /// Adds `start..end` read at `t_ms`: only the parts not held yet, each
    /// joined to a held range it touches whose time is at most `join_ms`
    /// from `t_ms` (the joined range keeps the earlier time). Returns the
    /// parts that were new.
    pub fn add(&mut self, start: u64, end: u64, t_ms: u32, join_ms: u32) -> Vec<(u64, u64)> {
        let mut new = Vec::new();
        if end <= start {
            return new;
        }
        let mut at = start;
        if let Some((_, &(e, _))) = self.map.range(..=start).next_back() {
            at = at.max(e);
        }
        for (&s, &(e, _)) in self.map.range(start..end) {
            if s > at {
                new.push((at, s));
            }
            at = at.max(e);
        }
        if at < end {
            new.push((at, end));
        }
        for &(s, e) in &new {
            self.insert(s, e, t_ms, join_ms);
        }
        new
    }

    /// Puts in `s..e`, which overlaps nothing held.
    fn insert(&mut self, mut s: u64, mut e: u64, t_ms: u32, join_ms: u32) {
        let mut t = t_ms;
        if let Some((&ls, &(le, lt))) = self.map.range(..s).next_back()
            && le == s
            && lt.abs_diff(t_ms) <= join_ms
        {
            self.map.remove(&ls);
            s = ls;
            t = t.min(lt);
        }
        if let Some(&(re, rt)) = self.map.get(&e)
            && rt.abs_diff(t_ms) <= join_ms
        {
            self.map.remove(&e);
            e = re;
            t = t.min(rt);
        }
        self.map.insert(s, (e, t));
    }

    /// Whether every byte of `start..end` is held.
    pub fn covers(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        while at < end {
            match self.map.range(..=at).next_back() {
                Some((_, &(e, _))) if e > at => at = e,
                _ => return false,
            }
        }
        true
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// `(start, end, ms)` in offset order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64, u32)> + '_ {
        self.map.iter().map(|(&s, &(e, t))| (s, e, t))
    }
}

// The prefetch plan (pure).

/// One read of the plan: `len` bytes of `file` at `offset`, for a part of
/// the record first read at `t_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub t_ms: u32,
    pub file: u32,
    pub offset: u64,
    pub len: u64,
}

/// The reads for `ranges`, in recorded order: windows of `window_ms` (each
/// starting at the earliest range not in an earlier one), inside a window by
/// file and offset, ranges of a file at most `gap` apart joined while the
/// read stays within `most` bytes. At most `budget` bytes in all, gaps
/// included: the read that crosses it is cut there, and the rest left out.
pub(crate) fn plan(ranges: &[Range], window_ms: u32, gap: u64, most: u64, budget: u64) -> Vec<Run> {
    let mut sorted: Vec<Range> = ranges.iter().copied().filter(|r| r.len > 0).collect();
    sorted.sort_by_key(|r| (r.t_ms, r.file, r.offset));
    let mut runs = Vec::new();
    let mut total = 0u64;
    let mut i = 0;
    while i < sorted.len() {
        let end = u64::from(sorted[i].t_ms) + u64::from(window_ms);
        let j = i + sorted[i..]
            .iter()
            .take_while(|r| u64::from(r.t_ms) < end)
            .count();
        let window = &mut sorted[i..j];
        window.sort_by_key(|r| (r.file, r.offset));
        let mut joined: Vec<Run> = Vec::new();
        for r in window.iter() {
            let r_end = r.offset.saturating_add(r.len);
            if let Some(last) = joined.last_mut()
                && last.file == r.file
                && r.offset <= (last.offset + last.len).saturating_add(gap)
                && r_end.max(last.offset + last.len) - last.offset <= most
            {
                last.len = r_end.max(last.offset + last.len) - last.offset;
                last.t_ms = last.t_ms.min(r.t_ms);
                continue;
            }
            joined.push(Run {
                t_ms: r.t_ms,
                file: r.file,
                offset: r.offset,
                len: r.len,
            });
        }
        for mut run in joined {
            let room = budget - total;
            if room == 0 {
                return runs;
            }
            run.len = run.len.min(room);
            total += run.len;
            runs.push(run);
        }
        i = j;
    }
    runs
}

/// `offset..offset + len` in reads of at most `piece` bytes.
pub(crate) fn pieces(offset: u64, len: u64, piece: u64) -> impl Iterator<Item = (u64, u64)> {
    let end = offset.saturating_add(len);
    let piece = piece.max(1);
    (0..len.div_ceil(piece)).map(move |i| {
        let s = offset + i * piece;
        (s, (s + piece).min(end))
    })
}

/// The read-ahead budget in bytes from `VICTORY_READ_PREFETCH_MB`'s value.
pub(crate) fn budget_bytes(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(BUDGET_MB)
        .min(1 << 24)
        << 20
}

// The run's state.

struct Settings {
    record: Option<PathBuf>,
    prefetch: Option<PathBuf>,
    budget: u64,
}

impl Settings {
    /// The switches, as the module's comment describes them:
    /// `VICTORY_READ_RECORD=<file>` (record the title's reads there),
    /// `VICTORY_READ_PREFETCH=<file>` (read that record ahead) and
    /// `VICTORY_READ_PREFETCH_MB=<n>` (the most read ahead, 10240).
    fn read() -> Settings {
        // Absolute now: the title may change the current directory later.
        let path = |name: &str| {
            let path = PathBuf::from(std::env::var_os(name).filter(|v| !v.is_empty())?);
            Some(std::path::absolute(&path).unwrap_or(path))
        };
        Settings {
            record: path("VICTORY_READ_RECORD"),
            prefetch: path("VICTORY_READ_PREFETCH"),
            budget: budget_bytes(std::env::var("VICTORY_READ_PREFETCH_MB").ok().as_deref()),
        }
    }
}

/// A title read, waiting to be folded into the sets.
struct Event {
    t_ms: u32,
    file: u32,
    offset: u64,
    len: u64,
}

#[derive(Default)]
struct Names {
    ids: HashMap<String, u32>,
    paths: Vec<String>,
}

/// Counters, since the last line or in all.
#[derive(Default)]
struct Counts {
    reads: [AtomicU64; 2],
    bytes: [AtomicU64; 2],
    nanos: [AtomicU64; 2],
    quick: [AtomicU64; 2],
    later: AtomicU64,
    dropped: AtomicU64,
}

struct Recorder {
    path: PathBuf,
    ranges: HashMap<u32, Ranges>,
    count: usize,
    out: Option<std::io::BufWriter<std::fs::File>>,
    named: Vec<bool>,
    full: bool,
}

struct State {
    t0: Instant,
    prefetching: bool,
    names: Mutex<Names>,
    events: Mutex<Vec<Event>>,
    /// Title reads in progress.
    pending: AtomicU32,
    /// What the reader has read, and what the title has (prefetch only).
    prefetched: Mutex<HashMap<u32, Ranges>>,
    seen: Mutex<HashMap<u32, Ranges>>,
    recorder: Option<Mutex<Recorder>>,
    counts: Counts,
    /// The reader: bytes read, bytes planned, bytes the title had already,
    /// the record time it is at, and whether it is still going.
    prefetched_bytes: AtomicU64,
    planned_bytes: AtomicU64,
    skipped_bytes: AtomicU64,
    reader_at_ms: AtomicU64,
    reading: AtomicBool,
    /// Bytes of the plan left out as behind the title's time.
    behind_bytes: AtomicU64,
    /// When a title read last began or ended (ms since `t0`).
    title_ms: AtomicU64,
    /// Times the reader paused for want of free memory.
    memory_pauses: AtomicU64,
    /// Title handles opened through `files`, with their file ids.
    handles: Mutex<HashMap<usize, u32>>,
}

static STATE: OnceLock<Option<State>> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn state() -> Option<&'static State> {
    STATE.get().and_then(Option::as_ref)
}

/// Starts recording and/or prefetching as the switches ask; called once,
/// before the title's first instruction. Nothing happens without them.
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    // The package's blocks on a fast disk (`VICTORY_BLOCK_CACHE_GB`, off unless asked).
    super::block_cache::start();
    STATE.get_or_init(|| {
        let settings = Settings::read();
        if settings.record.is_none() && settings.prefetch.is_none() {
            return None;
        }
        Some(State::new(
            settings.record.as_deref(),
            settings.prefetch.is_some(),
        ))
    });
    let Some(state) = state() else {
        return;
    };
    let settings = Settings::read();
    tracing::info!(
        record = settings.record.as_ref().map(|p| p.display().to_string()),
        prefetch = settings.prefetch.as_ref().map(|p| p.display().to_string()),
        budget_mb = settings.budget >> 20,
        "read load: on (VICTORY_READ_RECORD, VICTORY_READ_PREFETCH, VICTORY_READ_PREFETCH_MB)"
    );
    if let Some(recorder) = &state.recorder {
        lock(recorder).compact(state);
    }
    if std::thread::Builder::new()
        .name("read load".into())
        .spawn(move || keep(state))
        .is_err()
    {
        tracing::warn!("read load: no thread; the record is written at exit only");
    }
    if let Some(path) = settings.prefetch {
        state.reading.store(true, Ordering::Relaxed);
        let budget = settings.budget;
        if std::thread::Builder::new()
            .name("read prefetch".into())
            .spawn(move || prefetch(state, &path, budget))
            .is_err()
        {
            state.reading.store(false, Ordering::Relaxed);
            tracing::warn!("read load: no thread to read ahead with");
        }
    }
}

/// Whether reads are recorded or read ahead.
pub fn active() -> bool {
    state().is_some()
}

/// Whether reads are read ahead (then the title's unbuffered opens are made
/// buffered: [`open_flags`]).
pub fn prefetching() -> bool {
    state().is_some_and(|s| s.prefetching)
}

impl State {
    fn new(record: Option<&Path>, prefetching: bool) -> State {
        State {
            t0: Instant::now(),
            prefetching,
            names: Mutex::default(),
            events: Mutex::default(),
            pending: AtomicU32::new(0),
            prefetched: Mutex::default(),
            seen: Mutex::default(),
            recorder: record.map(|path| Mutex::new(Recorder::open(path))),
            counts: Counts::default(),
            prefetched_bytes: AtomicU64::new(0),
            planned_bytes: AtomicU64::new(0),
            skipped_bytes: AtomicU64::new(0),
            reader_at_ms: AtomicU64::new(0),
            reading: AtomicBool::new(false),
            behind_bytes: AtomicU64::new(0),
            title_ms: AtomicU64::new(0),
            memory_pauses: AtomicU64::new(0),
            handles: Mutex::default(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    fn begin(&'static self, file: u32, offset: u64, len: u64) -> Reading {
        self.pending.fetch_add(1, Ordering::AcqRel);
        self.title_ms.store(self.now_ms(), Ordering::Relaxed);
        let ahead = self.prefetching
            && lock(&self.prefetched)
                .get(&file)
                .is_some_and(|r| r.covers(offset, offset.saturating_add(len)));
        Reading {
            state: self,
            file,
            offset,
            len,
            ahead,
            started: Instant::now(),
            done: None,
        }
    }

    fn intern(&self, path: &str) -> u32 {
        let mut names = lock(&self.names);
        if let Some(&id) = names.ids.get(path) {
            return id;
        }
        let id = names.paths.len() as u32;
        names.paths.push(path.to_owned());
        names.ids.insert(path.to_owned(), id);
        id
    }

    fn path(&self, id: u32) -> Option<String> {
        lock(&self.names).paths.get(id as usize).cloned()
    }

    /// Folds the title reads waiting in: into the record, and into what the
    /// title has read.
    fn fold(&self) {
        let events = std::mem::take(&mut *lock(&self.events));
        if events.is_empty() {
            return;
        }
        if self.prefetching {
            let mut seen = lock(&self.seen);
            let count: usize = seen.values().map(Ranges::len).sum();
            if count < MOST_RANGES {
                for e in &events {
                    seen.entry(e.file)
                        .or_default()
                        .add(e.offset, e.offset + e.len, 0, u32::MAX);
                }
            }
        }
        if let Some(recorder) = &self.recorder {
            lock(recorder).add(self, &events);
        }
    }
}

// Title reads.

/// A title read in progress ([`begin`]); counted when dropped.
pub struct Reading {
    state: &'static State,
    file: u32,
    offset: u64,
    len: u64,
    ahead: bool,
    started: Instant,
    /// Bytes read; `None`: the read goes on after the call (not timed).
    done: Option<u64>,
}

/// A title read of `len` bytes of file `file` ([`file_of_handle`]) at
/// `offset` begins: the reader waits until it is over.
pub fn begin(file: u32, offset: u64, len: u64) -> Option<Reading> {
    Some(state()?.begin(file, offset, len))
}

impl Reading {
    /// The read is over, with `n` bytes read.
    pub fn end(mut self, n: u64) {
        self.done = Some(n);
    }

    /// The read goes on after the call: recorded as asked, not timed.
    pub fn later(self) {}
}

impl Drop for Reading {
    fn drop(&mut self) {
        let state = self.state;
        state.title_ms.store(state.now_ms(), Ordering::Relaxed);
        state.pending.fetch_sub(1, Ordering::AcqRel);
        let counts = &state.counts;
        let len = match self.done {
            Some(n) => {
                let k = usize::from(!self.ahead);
                let took = self.started.elapsed();
                counts.reads[k].fetch_add(1, Ordering::Relaxed);
                counts.bytes[k].fetch_add(n, Ordering::Relaxed);
                counts.nanos[k].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
                if took < Duration::from_millis(1) {
                    counts.quick[k].fetch_add(1, Ordering::Relaxed);
                }
                n
            }
            None => {
                counts.later.fetch_add(1, Ordering::Relaxed);
                self.len
            }
        };
        if len == 0 {
            return;
        }
        let mut events = lock(&state.events);
        if events.len() >= MOST_EVENTS {
            counts.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let t_ms = self
            .started
            .saturating_duration_since(state.t0)
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        events.push(Event {
            t_ms,
            file: self.file,
            offset: self.offset,
            len,
        });
    }
}

/// The host path of an open file (without `\\?\`), if it is a disk file.
pub(crate) fn final_path(handle: *mut std::ffi::c_void) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_TYPE_DISK, GetFileType, GetFinalPathNameByHandleW,
    };
    // SAFETY: a handle the caller holds; buffers we own.
    unsafe {
        if handle.is_null() || handle as isize == -1 || GetFileType(handle) != FILE_TYPE_DISK {
            return None;
        }
        let mut buffer = vec![0u16; 1024];
        let mut n =
            GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), buffer.len() as u32, 0) as usize;
        if n >= buffer.len() {
            buffer = vec![0u16; n + 1];
            n = GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), buffer.len() as u32, 0)
                as usize;
        }
        if n == 0 || n >= buffer.len() {
            return None;
        }
        let path = String::from_utf16_lossy(&buffer[..n]);
        Some(
            path.strip_prefix(r"\\?\")
                .map(str::to_owned)
                .unwrap_or(path),
        )
    }
}

/// The file id of a handle the title opened (named by its host path), if
/// reads are recorded or read ahead. The host's last error is kept.
pub fn file_of_handle(handle: *mut std::ffi::c_void) -> Option<u32> {
    let state = state()?;
    if let Some(&id) = lock(&state.handles).get(&(handle as usize)) {
        return Some(id);
    }
    remember(state, handle)
}

fn remember(state: &State, handle: *mut std::ffi::c_void) -> Option<u32> {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    // SAFETY: plain calls.
    let error = unsafe { GetLastError() };
    let id = final_path(handle).map(|path| state.intern(&path));
    // SAFETY: as above.
    unsafe { SetLastError(error) };
    let id = id?;
    let mut handles = lock(&state.handles);
    if handles.len() >= 65_536 {
        handles.clear();
    }
    handles.insert(handle as usize, id);
    Some(id)
}

/// The title opened `handle` through `files` (its value may be one a closed
/// file had). The host's last error is kept.
pub fn title_opened(handle: *mut std::ffi::c_void) {
    if let Some(state) = state()
        && !handle.is_null()
        && handle as isize != -1
    {
        lock(&state.handles).remove(&(handle as usize));
        remember(state, handle);
    }
}

/// The flags a title open goes to the host with: while prefetching, a
/// read-only open of an existing file loses `FILE_FLAG_NO_BUFFERING`, so its
/// reads are served from the host's file cache (buffered reads take any
/// offset, length and address, so the title's aligned ones still work).
pub fn open_flags(access: u32, disposition: u32, flags: u32) -> u32 {
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, OPEN_EXISTING};
    /// `GENERIC_WRITE`, `GENERIC_ALL`, `FILE_WRITE_DATA`, `FILE_APPEND_DATA`.
    const WRITES: u32 = 0x4000_0000 | 0x1000_0000 | 0x2 | 0x4;
    if flags & FILE_FLAG_NO_BUFFERING == 0
        || access & WRITES != 0
        || disposition != OPEN_EXISTING
        || !prefetching()
    {
        return flags;
    }
    static MADE: AtomicU64 = AtomicU64::new(0);
    let n = MADE.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::info!(
            n,
            "read load: a title open without buffering made buffered, so read-ahead bytes reach it"
        );
    }
    flags & !FILE_FLAG_NO_BUFFERING
}

/// The title's `ReadFile` of `len` bytes from `handle`: where it reads (the
/// overlapped offset, else the file position), as a [`begin`].
pub fn title_read_file(
    handle: *mut std::ffi::c_void,
    len: u32,
    overlapped: *const std::ffi::c_void,
) -> Option<Reading> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_CURRENT, SetFilePointerEx};
    state()?;
    let file = file_of_handle(handle)?;
    let offset = if overlapped.is_null() {
        let mut at = 0i64;
        // SAFETY: a handle the title passed; `at` is ours.
        if unsafe { SetFilePointerEx(handle, 0, &mut at, FILE_CURRENT) } == 0 {
            return None;
        }
        at as u64
    } else {
        // SAFETY: the title's OVERLAPPED: `Offset` and `OffsetHigh` follow
        // two pointer-sized fields.
        unsafe {
            let o = overlapped
                .cast::<u8>()
                .add(2 * size_of::<usize>())
                .cast::<u32>();
            u64::from(o.read_unaligned()) | u64::from(o.add(1).read_unaligned()) << 32
        }
    };
    begin(file, offset, u64::from(len))
}

/// Folds in what is waiting and hands the record to the host; at exit (and
/// every 3 s from our own thread).
pub fn flush() {
    if let Some(state) = state() {
        state.fold();
        if let Some(recorder) = &state.recorder {
            lock(recorder).flush();
        }
    }
}

// The record file.

impl Recorder {
    fn open(path: &Path) -> Recorder {
        Recorder {
            path: path.to_owned(),
            ranges: HashMap::new(),
            count: 0,
            out: None,
            named: Vec::new(),
            full: false,
        }
    }

    /// Reads what the file holds, writes it back compacted, and opens it for
    /// appending.
    fn compact(&mut self, state: &State) {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => match parse_record(&text) {
                Ok(record) => {
                    let ids: Vec<u32> = record.files.iter().map(|p| state.intern(p)).collect();
                    for r in &record.ranges {
                        let id = ids[r.file as usize];
                        let new = self.ranges.entry(id).or_default().add(
                            r.offset,
                            r.offset + r.len,
                            r.t_ms,
                            JOIN_MS,
                        );
                        self.count += new.len();
                    }
                    tracing::info!(path = %self.path.display(), ranges = record.ranges.len(), "read load: recording onto the record there");
                }
                Err(error) => {
                    let kept = self.path.with_extension("unreadable");
                    let _ = std::fs::rename(&self.path, &kept);
                    tracing::warn!(path = %self.path.display(), error, kept = %kept.display(), "read load: the record is unreadable; set aside, a new one begins");
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(path = %self.path.display(), "read load: a new record");
            }
            Err(error) => {
                tracing::warn!(path = %self.path.display(), %error, "read load: the record cannot be read; not recording");
                self.full = true;
                return;
            }
        }
        let paths = lock(&state.names).paths.clone();
        let mut ranges: Vec<Range> = self
            .ranges
            .iter()
            .flat_map(|(&file, r)| {
                r.iter().map(move |(s, e, t)| Range {
                    t_ms: t,
                    file,
                    offset: s,
                    len: e - s,
                })
            })
            .collect();
        ranges.sort_by_key(|r| (r.t_ms, r.file, r.offset));
        let named = paths.len();
        let record = Record {
            files: paths,
            ranges,
        };
        let temp = self.path.with_extension("writing");
        let written = std::fs::write(&temp, write_record(&record))
            .and_then(|()| std::fs::rename(&temp, &self.path));
        if let Err(error) = written {
            tracing::warn!(path = %self.path.display(), %error, "read load: the record cannot be written; not recording");
            self.full = true;
            return;
        }
        // Files without ranges were written too; their ids stand.
        self.named = vec![true; named];
        match std::fs::OpenOptions::new().append(true).open(&self.path) {
            Ok(file) => self.out = Some(std::io::BufWriter::with_capacity(1 << 16, file)),
            Err(error) => {
                tracing::warn!(path = %self.path.display(), %error, "read load: the record cannot be appended to; not recording");
                self.full = true;
            }
        }
    }

    fn add(&mut self, state: &State, events: &[Event]) {
        if self.full {
            return;
        }
        let Some(out) = self.out.as_mut() else {
            return;
        };
        let mut text = String::new();
        for e in events {
            let new = self.ranges.entry(e.file).or_default().add(
                e.offset,
                e.offset + e.len,
                e.t_ms,
                JOIN_MS,
            );
            if new.is_empty() {
                continue;
            }
            let i = e.file as usize;
            if self.named.len() <= i {
                self.named.resize(i + 1, false);
            }
            if !self.named[i] {
                self.named[i] = true;
                text += &file_line(e.file, &state.path(e.file).unwrap_or_default());
            }
            for (s, end) in new {
                text += &range_line(&Range {
                    t_ms: e.t_ms,
                    file: e.file,
                    offset: s,
                    len: end - s,
                });
            }
            self.count += 1;
            if self.count >= MOST_RANGES {
                tracing::warn!(
                    ranges = self.count,
                    "read load: the record is full; later reads are not recorded"
                );
                self.full = true;
                break;
            }
        }
        if let Err(error) = out.write_all(text.as_bytes()) {
            tracing::warn!(%error, "read load: writing the record failed; not recording");
            self.full = true;
        }
    }

    fn flush(&mut self) {
        if let Some(out) = self.out.as_mut()
            && let Err(error) = out.flush()
        {
            tracing::warn!(%error, "read load: writing the record failed");
        }
    }
}

// Our threads.

/// Folds title reads in every 250 ms; every 3 s hands the record to the
/// host; every 5 s with something to say, the line.
fn keep(state: &'static State) {
    let mut ticks = 0u64;
    let mut last = 0u64;
    loop {
        std::thread::sleep(Duration::from_millis(250));
        ticks += 1;
        state.fold();
        if ticks.is_multiple_of(12)
            && let Some(recorder) = &state.recorder
        {
            lock(recorder).flush();
        }
        if ticks.is_multiple_of(20) {
            report(state, &mut last);
        }
    }
}

fn report(state: &State, last: &mut u64) {
    let c = &state.counts;
    let take = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
    let reads = [take(&c.reads[0]), take(&c.reads[1])];
    let bytes = [take(&c.bytes[0]), take(&c.bytes[1])];
    let nanos = [take(&c.nanos[0]), take(&c.nanos[1])];
    let quick = [take(&c.quick[0]), take(&c.quick[1])];
    let later = take(&c.later);
    let dropped = take(&c.dropped);
    let prefetched = state.prefetched_bytes.load(Ordering::Relaxed);
    let reading = state.reading.load(Ordering::Relaxed);
    let moved = prefetched != *last;
    *last = prefetched;
    if reads == [0, 0] && later == 0 && !moved && !reading {
        return;
    }
    let mb = |b: u64| format!("{:.1}", b as f64 / 1e6);
    let ms = |k: usize| {
        format!(
            "{:.2}",
            if reads[k] == 0 {
                0.0
            } else {
                nanos[k] as f64 / reads[k] as f64 / 1e6
            }
        )
    };
    let now = state.t0.elapsed().as_secs_f64();
    let at = state.reader_at_ms.load(Ordering::Relaxed) as f64 / 1000.0;
    tracing::info!(
        prefetched_mb = mb(prefetched),
        planned_mb = mb(state.planned_bytes.load(Ordering::Relaxed)),
        title_had_mb = mb(state.skipped_bytes.load(Ordering::Relaxed)),
        behind_mb = mb(state.behind_bytes.load(Ordering::Relaxed)),
        memory_pauses = state.memory_pauses.load(Ordering::Relaxed),
        prefetching = reading,
        ram_reads = reads[0],
        ram_mb = mb(bytes[0]),
        ram_ms = ms(0),
        ram_under_1ms = quick[0],
        disk_reads = reads[1],
        disk_mb = mb(bytes[1]),
        disk_ms = ms(1),
        disk_under_1ms = quick[1],
        later_reads = later,
        dropped,
        reader_at_s = format_args!("{at:.1}"),
        title_at_s = format_args!("{now:.1}"),
        ahead_s = format_args!("{:.1}", at - now),
        "read load: last 5 s"
    );
}

/// Reads the record at `path` ahead of the title, within `budget` bytes.
fn prefetch(state: &'static State, path: &Path, budget: u64) {
    let pause = Pause { quiet: quiet_ms(), batches: yield_to_batches(), free_mb: free_mb() };
    prefetch_with(state, path, budget, skip_behind(), pause);
}

/// When the reader keeps off the disk ([`wait_for_title`]).
#[derive(Clone, Copy)]
struct Pause {
    quiet: u64,
    batches: bool,
    free_mb: u64,
}

/// [`prefetch`] with its switches given.
fn prefetch_with(state: &'static State, path: &Path, budget: u64, skip: bool, pause: Pause) {
    struct Done(&'static State);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.reading.store(false, Ordering::Relaxed);
        }
    }
    let _done = Done(state);
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: our own thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let record = match std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|t| parse_record(&t))
    {
        Ok(record) => record,
        Err(error) => {
            tracing::warn!(path = %path.display(), error, "read load: no record to read ahead; running without");
            return;
        }
    };
    let ids: Vec<u32> = record.files.iter().map(|p| state.intern(p)).collect();
    let ranges: Vec<Range> = record
        .ranges
        .iter()
        .map(|r| Range {
            file: ids[r.file as usize],
            ..*r
        })
        .collect();
    let recorded: u64 = ranges.iter().map(|r| r.len).sum();
    let runs = plan(&ranges, WINDOW_MS, GAP, RUN, budget);
    let planned: u64 = runs.iter().map(|r| r.len).sum();
    state.planned_bytes.store(planned, Ordering::Relaxed);
    tracing::info!(
        path = %path.display(),
        files = record.files.len(),
        ranges = ranges.len(),
        recorded_mb = recorded >> 20,
        reads = runs.len(),
        planned_mb = planned >> 20,
        budget_mb = budget >> 20,
        last_s = ranges.iter().map(|r| r.t_ms).max().unwrap_or(0) / 1000,
        "read load: reading ahead"
    );
    let started = Instant::now();
    let mut files: HashMap<u32, Option<std::fs::File>> = HashMap::new();
    let mut buffer = vec![0u8; PIECE as usize];
    tracing::info!(
        skip,
        quiet_ms = pause.quiet,
        yield_to_batches = pause.batches,
        free_mb = pause.free_mb,
        "read load: read-ahead (VICTORY_READ_PREFETCH_SKIP, VICTORY_READ_PREFETCH_QUIET_MS, VICTORY_READ_PREFETCH_YIELD, VICTORY_READ_PREFETCH_FREE_MB)"
    );
    for run in &runs {
        if skip && u64::from(run.t_ms) < state.now_ms() {
            state.behind_bytes.fetch_add(run.len, Ordering::Relaxed);
            continue;
        }
        state
            .reader_at_ms
            .store(u64::from(run.t_ms), Ordering::Relaxed);
        let file = files
            .entry(run.file)
            .or_insert_with(|| open_for_prefetch(state, run.file));
        let Some(handle) = file.as_ref() else {
            continue;
        };
        let path = state.path(run.file).unwrap_or_default();
        for (s, e) in pieces(run.offset, run.len, PIECE) {
            // On the fast disk already (`block_cache`): nothing to read ahead.
            if super::block_cache::holds_path(&path, s, e) {
                state.skipped_bytes.fetch_add(e - s, Ordering::Relaxed);
                continue;
            }
            if lock(&state.seen)
                .get(&run.file)
                .is_some_and(|r| r.covers(s, e))
                || lock(&state.prefetched)
                    .get(&run.file)
                    .is_some_and(|r| r.covers(s, e))
            {
                state.skipped_bytes.fetch_add(e - s, Ordering::Relaxed);
                continue;
            }
            wait_for_title(state, pause);
            // Overtaken while waiting: the rest of this read is behind.
            if skip && u64::from(run.t_ms) < state.now_ms() {
                state.behind_bytes.fetch_add(run.offset + run.len - s, Ordering::Relaxed);
                break;
            }
            match read_fully(handle, &mut buffer[..(e - s) as usize], s) {
                Ok(n) => {
                    if n > 0 {
                        let mut prefetched = lock(&state.prefetched);
                        let count: usize = prefetched.get(&run.file).map_or(0, Ranges::len);
                        if count < MOST_RANGES {
                            prefetched.entry(run.file).or_default().add(
                                s,
                                s + n as u64,
                                0,
                                u32::MAX,
                            );
                        }
                    }
                    state
                        .prefetched_bytes
                        .fetch_add(n as u64, Ordering::Relaxed);
                    if n < (e - s) as usize {
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!(path = state.path(run.file), offset = s, %error, "read load: a read-ahead failed; the rest of this read left out");
                    break;
                }
            }
        }
    }
    tracing::info!(
        prefetched_mb = state.prefetched_bytes.load(Ordering::Relaxed) >> 20,
        title_had_mb = state.skipped_bytes.load(Ordering::Relaxed) >> 20,
        behind_mb = state.behind_bytes.load(Ordering::Relaxed) >> 20,
        seconds = started.elapsed().as_secs(),
        title_at_s = state.t0.elapsed().as_secs(),
        "read load: read ahead done"
    );
}

/// Waits while a title read is in progress, and until none has been for
/// `quiet` ms; with `batches`, also while DirectStorage reads are submitted
/// and not done; with `free_mb`, while less physical memory than that is
/// free.
fn wait_for_title(state: &State, pause: Pause) {
    let Pause { quiet, batches, free_mb } = pause;
    let mut paused = false;
    loop {
        if state.pending.load(Ordering::Acquire) > 0 {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        if batches && super::dstorage::title_reads_outstanding() > 0 {
            state.title_ms.store(state.now_ms(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        if free_mb > 0 && physical_free_mb().is_some_and(|free| free < free_mb) {
            if !paused {
                paused = true;
                state.memory_pauses.fetch_add(1, Ordering::Relaxed);
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let since = state.now_ms().saturating_sub(state.title_ms.load(Ordering::Relaxed));
        if since >= quiet {
            return;
        }
        std::thread::sleep(Duration::from_millis((quiet - since).clamp(1, 20)));
    }
}

/// The PC's free physical memory, MiB.
fn physical_free_mb() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: a structure of ours with its size set.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys >> 20)
}

/// `VICTORY_READ_PREFETCH_YIELD` (module comment).
fn yield_to_batches() -> bool {
    std::env::var("VICTORY_READ_PREFETCH_YIELD").map_or(true, |v| v.trim() != "0")
}

/// `VICTORY_READ_PREFETCH_FREE_MB` (module comment).
fn free_mb() -> u64 {
    std::env::var("VICTORY_READ_PREFETCH_FREE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(4096)
}

/// `VICTORY_READ_PREFETCH_SKIP` (module comment).
fn skip_behind() -> bool {
    std::env::var("VICTORY_READ_PREFETCH_SKIP").map_or(true, |v| v.trim() != "0")
}

/// `VICTORY_READ_PREFETCH_QUIET_MS` (module comment).
fn quiet_ms() -> u64 {
    std::env::var("VICTORY_READ_PREFETCH_QUIET_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(50)
        .min(10_000)
}

/// `out.len()` bytes at `offset`, fewer only at the file's end.
fn read_fully(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < out.len() {
        match file.seek_read(&mut out[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Opens a recorded file for reading ahead: buffered, sharing everything, at
/// low I/O priority.
fn open_for_prefetch(state: &State, file: u32) -> Option<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow,
        SetFileInformationByHandle,
    };
    let path = state.path(file)?;
    let opened = match std::fs::File::open(long_path(&path)) {
        Ok(f) => f,
        Err(error) => {
            tracing::warn!(path, %error, "read load: a recorded file cannot be opened; its ranges left out");
            return None;
        }
    };
    let hint = FILE_IO_PRIORITY_HINT_INFO {
        PriorityHint: IoPriorityHintLow,
    };
    // SAFETY: our handle; a structure of the size given.
    unsafe {
        SetFileInformationByHandle(
            opened.as_raw_handle(),
            FileIoPriorityHintInfo,
            std::ptr::from_ref(&hint).cast(),
            size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
        )
    };
    Some(opened)
}

/// A recorded path as the host opens it: `\\?\` before long ones.
fn long_path(path: &str) -> PathBuf {
    if path.len() >= 248 && !path.starts_with(r"\\") {
        PathBuf::from(format!(r"\\?\{path}"))
    } else {
        PathBuf::from(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(t_ms: u32, file: u32, offset: u64, len: u64) -> Range {
        Range {
            t_ms,
            file,
            offset,
            len,
        }
    }

    #[test]
    fn a_record_reads_back_as_written() {
        let record = Record {
            files: vec![r"F:\pkg\a.rpf".into(), r"F:\pkg\sub dir\b.rpf".into()],
            ranges: vec![
                r(0, 0, 0, 4096),
                r(1234, 1, 1 << 40, 24 << 10),
                r(4_000_001, 0, 7, 1),
            ],
        };
        let text = write_record(&record);
        assert_eq!(parse_record(&text).unwrap(), record);
        assert_eq!(write_record(&parse_record(&text).unwrap()), text);
    }

    #[test]
    fn appended_files_and_a_cut_last_line_are_read() {
        let text = format!(
            "{HEADER}\nF\t7\tx\nR\t0.5\t7\t0\t10\nF\t3\ty\nR\t1.000\t3\t10\t5\nR\t2.0\t3\t1"
        );
        let record = parse_record(&text).unwrap();
        assert_eq!(record.files, ["x", "y"]);
        assert_eq!(record.ranges, [r(500, 0, 0, 10), r(1000, 1, 10, 5)]);
    }

    #[test]
    fn a_bad_record_is_refused() {
        assert!(parse_record("").is_err());
        assert!(parse_record("something else\n").is_err());
        assert!(
            parse_record(&format!("{HEADER}\nR\t0\t0\t0\t1\n")).is_err(),
            "undefined file"
        );
        assert!(parse_record(&format!("{HEADER}\nF\t0\tx\nR\tnan\t0\t0\t1\n")).is_err());
        assert!(
            parse_record(&format!("{HEADER}\nF\t0\tx\nR\t1\t0\t0\t0\n")).is_err(),
            "empty range"
        );
        assert!(
            parse_record(&format!("{HEADER}\nF\t0\tx\nR\t1\t0\t{}\t2\n", u64::MAX)).is_err(),
            "past the end"
        );
        assert!(parse_record(&format!("{HEADER}\nQ\t1\n")).is_err());
        assert_eq!(
            parse_record(&format!("{HEADER}\n")).unwrap(),
            Record::default()
        );
    }

    #[test]
    fn touching_reads_close_in_time_join() {
        let mut ranges = Ranges::default();
        assert_eq!(ranges.add(0, 100, 0, JOIN_MS), [(0, 100)]);
        assert_eq!(ranges.add(100, 200, 1500, JOIN_MS), [(100, 200)]);
        assert_eq!(ranges.iter().collect::<Vec<_>>(), [(0, 200, 0)]);
        // Too late to join: a range of its own.
        ranges.add(200, 300, 2500, JOIN_MS);
        assert_eq!(
            ranges.iter().collect::<Vec<_>>(),
            [(0, 200, 0), (200, 300, 2500)]
        );
        // A gap is not joined across.
        ranges.add(301, 400, 2500, JOIN_MS);
        assert_eq!(ranges.len(), 3);
        // Filling the gap joins both sides that are close in time.
        ranges.add(300, 301, 2600, JOIN_MS);
        assert_eq!(
            ranges.iter().collect::<Vec<_>>(),
            [(0, 200, 0), (200, 400, 2500)]
        );
    }

    #[test]
    fn only_parts_not_held_are_added() {
        let mut ranges = Ranges::default();
        ranges.add(100, 200, 0, 0);
        ranges.add(300, 400, 0, 0);
        assert_eq!(
            ranges.add(50, 450, 9000, 0),
            [(50, 100), (200, 300), (400, 450)]
        );
        assert!(ranges.add(120, 180, 9000, 0).is_empty());
        assert!(ranges.covers(50, 450));
        assert!(!ranges.covers(40, 60));
        // First times are kept.
        assert!(ranges.iter().any(|(s, e, t)| (s, e, t) == (100, 200, 0)));
        assert!(ranges.iter().any(|(s, e, t)| (s, e, t) == (200, 300, 9000)));
        assert!(ranges.add(10, 10, 0, 0).is_empty());
    }

    #[test]
    fn covering_spans_touching_ranges() {
        let mut ranges = Ranges::default();
        ranges.add(0, 10, 0, 0);
        ranges.add(10, 20, 5000, 0);
        assert_eq!(ranges.len(), 2);
        assert!(ranges.covers(5, 15));
        assert!(ranges.covers(0, 20));
        assert!(!ranges.covers(0, 21));
        assert!(ranges.covers(3, 3));
    }

    #[test]
    fn the_plan_goes_window_by_window_sorted_inside() {
        let ranges = [
            r(0, 1, 1000, 10),
            r(100, 0, 5000, 10),
            r(200, 1, 0, 10),
            // The next window, though its offset is lower.
            r(6000, 0, 0, 10),
        ];
        let runs = plan(&ranges, 5000, 0, 1 << 30, u64::MAX);
        let order: Vec<_> = runs.iter().map(|r| (r.file, r.offset)).collect();
        assert_eq!(order, [(0, 5000), (1, 0), (1, 1000), (0, 0)]);
        assert_eq!(runs[1].t_ms, 200);
    }

    #[test]
    fn near_ranges_are_read_together_up_to_a_size() {
        let ranges = [
            r(0, 0, 0, 100),
            r(1, 0, 150, 100),
            r(2, 0, 1000, 100),
            r(3, 1, 250, 10),
        ];
        let runs = plan(&ranges, 5000, 100, 1 << 30, u64::MAX);
        assert_eq!(
            runs,
            [
                Run {
                    t_ms: 0,
                    file: 0,
                    offset: 0,
                    len: 250
                },
                Run {
                    t_ms: 2,
                    file: 0,
                    offset: 1000,
                    len: 100
                },
                Run {
                    t_ms: 3,
                    file: 1,
                    offset: 250,
                    len: 10
                },
            ]
        );
        // No read longer than `most`.
        let runs = plan(&ranges[..2], 5000, 100, 200, u64::MAX);
        assert_eq!(runs.len(), 2);
    }

    #[test]
    fn the_budget_cuts_in_recorded_order() {
        let ranges = [
            r(0, 0, 0, 100),
            r(10_000, 0, 1000, 100),
            r(20_000, 0, 5000, 100),
        ];
        let runs = plan(&ranges, 5000, 0, 1 << 30, 150);
        assert_eq!(
            runs,
            [
                Run {
                    t_ms: 0,
                    file: 0,
                    offset: 0,
                    len: 100
                },
                Run {
                    t_ms: 10_000,
                    file: 0,
                    offset: 1000,
                    len: 50
                }
            ]
        );
        assert!(plan(&ranges, 5000, 0, 1 << 30, 0).is_empty());
        assert_eq!(plan(&ranges, 5000, 0, 1 << 30, u64::MAX).len(), 3);
    }

    #[test]
    fn reads_go_in_pieces() {
        assert_eq!(
            pieces(10, 25, 10).collect::<Vec<_>>(),
            [(10, 20), (20, 30), (30, 35)]
        );
        assert_eq!(pieces(0, 0, 10).count(), 0);
    }

    #[test]
    fn the_budget_switch() {
        assert_eq!(budget_bytes(None), 10_240 << 20);
        assert_eq!(budget_bytes(Some(" 512 ")), 512 << 20);
        assert_eq!(budget_bytes(Some("lots")), 10_240 << 20);
        assert_eq!(budget_bytes(Some("0")), 0);
    }

    fn ours(record: Option<&Path>, prefetching: bool) -> &'static State {
        Box::leak(Box::new(State::new(record, prefetching)))
    }

    #[test]
    fn a_reader_behind_the_title_skips_to_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack.bin");
        std::fs::write(&pack, vec![7u8; 1 << 20]).unwrap();
        let rec = dir.path().join("reads.txt");
        // A range from the record's start (behind by now) and one an hour in.
        let text = format!(
            "{HEADER}\nF\t0\t{}\nR\t0.000\t0\t0\t4096\nR\t3600.000\t0\t524288\t4096\n",
            pack.to_string_lossy()
        );
        std::fs::write(&rec, text).unwrap();
        let state = ours(None, true);
        std::thread::sleep(Duration::from_millis(5));
        prefetch_with(state, &rec, u64::MAX, true, Pause { quiet: 0, batches: false, free_mb: 0 });
        let id = state.intern(&pack.to_string_lossy());
        let prefetched = lock(&state.prefetched).get(&id).cloned().unwrap();
        assert!(prefetched.covers(524_288, 524_288 + 4096));
        assert!(!prefetched.covers(0, 4096), "behind the title: left out");
        assert_eq!(state.behind_bytes.load(Ordering::Relaxed), 4096);
    }

    #[test]
    fn the_reader_waits_for_a_quiet_moment() {
        let state = ours(None, true);
        let started = Instant::now();
        state.begin(0, 0, 10).end(10);
        wait_for_title(state, Pause { quiet: 30, batches: false, free_mb: 0 });
        assert!(started.elapsed() >= Duration::from_millis(25));
        let started = Instant::now();
        wait_for_title(state, Pause { quiet: 0, batches: false, free_mb: 0 });
        // The free memory reading works on this host.
        assert!(physical_free_mb().is_some_and(|mb| mb > 0));
        assert!(started.elapsed() < Duration::from_millis(25));
    }

    #[test]
    fn reads_are_recorded_merged_and_read_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack.bin");
        let size = 3 * PIECE + 123;
        std::fs::write(&pack, (0..size).map(|i| i as u8).collect::<Vec<u8>>()).unwrap();
        let pack_name = pack.to_string_lossy().into_owned();
        let rec = dir.path().join("reads.txt");

        // A first run: two touching reads, one range.
        let state = ours(Some(&rec), false);
        lock(state.recorder.as_ref().unwrap()).compact(state);
        let id = state.intern(&pack_name);
        state.begin(id, 0, 4096).end(4096);
        state.begin(id, 4096, 4096).end(4096);
        state.begin(id, 1 << 20, 100).end(0);
        state.fold();
        lock(state.recorder.as_ref().unwrap()).flush();
        let record = parse_record(&std::fs::read_to_string(&rec).unwrap()).unwrap();
        assert_eq!(record.files, [pack_name.clone()]);
        let mut joined = Ranges::default();
        for r in &record.ranges {
            joined.add(r.offset, r.offset + r.len, r.t_ms, JOIN_MS);
        }
        assert_eq!(
            joined.iter().map(|(s, e, _)| (s, e)).collect::<Vec<_>>(),
            [(0, 8192)]
        );

        // A second run onto the same record: compacted, then only new parts
        // appended.
        let state = ours(Some(&rec), true);
        lock(state.recorder.as_ref().unwrap()).compact(state);
        let id = state.intern(&pack_name);
        state.begin(id, 4096, 2 * PIECE).end(2 * PIECE);
        state.begin(id, size - 23, 100).end(23);
        state.fold();
        lock(state.recorder.as_ref().unwrap()).flush();
        let text = std::fs::read_to_string(&rec).unwrap();
        let record = parse_record(&text).unwrap();
        let mut all = Ranges::default();
        let mut bytes = 0;
        for r in &record.ranges {
            assert_eq!(record.files[r.file as usize], pack_name);
            bytes += r.len;
            all.add(r.offset, r.offset + r.len, r.t_ms, u32::MAX);
        }
        assert_eq!(bytes, 4096 + 2 * PIECE + 23, "no byte twice");
        assert!(all.covers(0, 4096 + 2 * PIECE) && all.covers(size - 23, size));

        // Read ahead from it, with what the title has read left out.
        let state = ours(None, true);
        let id = state.intern(&pack_name);
        lock(&state.seen)
            .entry(id)
            .or_default()
            .add(0, PIECE, 0, u32::MAX);
        // A record of the first moments, so read in full (none skipped).
        prefetch_with(state, &rec, u64::MAX, false, Pause { quiet: 0, batches: false, free_mb: 0 });
        let prefetched = lock(&state.prefetched).get(&id).cloned().unwrap();
        assert!(prefetched.covers(PIECE, 4096 + 2 * PIECE), "{prefetched:?}");
        assert!(prefetched.covers(size - 23, size));
        assert!(!prefetched.covers(0, PIECE), "the title had it");
        assert!(state.skipped_bytes.load(Ordering::Relaxed) >= PIECE);
        // A title read of prefetched bytes counts as one from memory.
        state.begin(id, PIECE + 10, 10).end(10);
        state.begin(id, 0, 10).end(10);
        assert_eq!(state.counts.reads[0].load(Ordering::Relaxed), 1);
        assert_eq!(state.counts.reads[1].load(Ordering::Relaxed), 1);

        // A missing or bad record: nothing read, no panic.
        let state = ours(None, true);
        prefetch(state, &dir.path().join("none.txt"), u64::MAX);
        std::fs::write(dir.path().join("bad.txt"), "junk\n").unwrap();
        prefetch(state, &dir.path().join("bad.txt"), u64::MAX);
        assert_eq!(state.prefetched_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_unreadable_record_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let rec = dir.path().join("reads.txt");
        std::fs::write(&rec, "junk\n").unwrap();
        let state = ours(Some(&rec), false);
        lock(state.recorder.as_ref().unwrap()).compact(state);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("reads.unreadable")).unwrap(),
            "junk\n"
        );
        assert_eq!(
            parse_record(&std::fs::read_to_string(&rec).unwrap()).unwrap(),
            Record::default()
        );
    }

    #[test]
    fn unbuffered_title_opens_stay_without_prefetching() {
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, OPEN_EXISTING};
        // No switches in tests: nothing changes.
        assert_eq!(
            open_flags(0x8000_0000, OPEN_EXISTING, FILE_FLAG_NO_BUFFERING),
            FILE_FLAG_NO_BUFFERING
        );
    }
}
