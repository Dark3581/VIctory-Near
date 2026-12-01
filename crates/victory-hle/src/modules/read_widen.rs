//! Small DirectStorage reads widened to whole blocks of their file
//! (`VICTORY_DSTORAGE_WIDEN_KB`), for packages on a hard disk.
//!
//! A hard disk pays a seek for every read, whatever its size: about 12 ms
//! against 1.7 ms for 256 KiB more at 150 MB/s. The title's streaming reads
//! are mostly small (of the 166,161 ranges a 26-minute run recorded, 67% were
//! 16 KiB or less) and land near each other: 46,203 started within 256 KiB
//! after the previous range of their file. So a read shorter than a block
//! reads the whole aligned block (two when it crosses a boundary) through the
//! same buffered handle; the bytes around it wait in the host's file cache,
//! and the neighbours' reads are served from there. Played against that
//! record (first touches, a 2 GiB cache, 12 ms a seek), 256 KiB blocks take
//! the disk's time from 1,826 s to 973 s; 128 KiB to 1,070 s.
//!
//! The blocks read are kept in an index (by file and block, oldest dropped
//! past `VICTORY_DSTORAGE_WIDEN_MB`, 2048): a read whose blocks are in it is
//! read as asked (from the cache). One whose blocks another worker is reading
//! is read as asked at once (`VICTORY_DSTORAGE_WIDEN_WAIT_MS`, default 0),
//! where the host's cache joins it to that read if it has begun; with a wait
//! it waits up to that long for the other read first. Waiting (2 s, the
//! first version) made such reads wait 110 ms on average in a run with 32
//! threads: the other read was itself queued at the disk, and a small batch
//! a load waits for waited with it. The index only steers: a block the host
//! has dropped from its cache since is read from the disk as asked, as
//! before.
//!
//! Off by default (unset, `0` or `off`: every read as asked, as before
//! 2026-11-28; it was on at 256 for a day, but with more threads it raised
//! the latency of reads a load waits for). `VICTORY_DSTORAGE_WIDEN_KB=256`
//! turns it on; values are clamped to 4..1024 and rounded down to a
//! multiple of 4 KiB. Not for `VICTORY_DSTORAGE_IO=direct`, whose reads
//! skip the cache.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The default block, KiB (0: off).
const BLOCK_KB: u64 = 0;
/// The default index, MiB of blocks.
const INDEX_MB: u64 = 2048;
/// The default of `VICTORY_DSTORAGE_WIDEN_WAIT_MS`.
const WAIT_MS: u64 = 0;
/// How often the summary line comes, while there are reads.
const REPORT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Block {
    /// A worker reads it now.
    Reading,
    /// Read; in the host's cache unless the host dropped it since.
    Read,
}

struct Index {
    blocks: HashMap<(u64, u64), Block>,
    /// Blocks read, oldest first, for dropping past `most`.
    order: VecDeque<(u64, u64)>,
    most: usize,
}

/// Counters since the last summary line.
#[derive(Default)]
struct Counts {
    /// Reads widened, and the bytes they read.
    widened: AtomicU64,
    widened_bytes: AtomicU64,
    /// Short reads whose blocks were read already.
    cached: AtomicU64,
    /// Short reads that waited for another worker's read of their block,
    /// and how long in all.
    waited: AtomicU64,
    waited_nanos: AtomicU64,
    /// Short reads whose block another worker was reading, read as asked
    /// at once (no wait).
    in_flight: AtomicU64,
    /// Widened reads that failed (then read as asked).
    failed: AtomicU64,
    /// Reads of a block or more, read as asked.
    long: AtomicU64,
}

pub(crate) struct Widen {
    block: u64,
    /// The longest a read waits for another worker's read of its block.
    wait: Duration,
    index: Mutex<Index>,
    /// A block's read is over.
    over: Condvar,
    counts: Counts,
    since: Mutex<Instant>,
}

/// The block size in bytes from `VICTORY_DSTORAGE_WIDEN_KB`'s value; 0: off.
pub(crate) fn block_bytes(value: Option<&str>) -> u64 {
    let kb = match value.map(str::trim) {
        None | Some("") => BLOCK_KB,
        Some(v) if v.eq_ignore_ascii_case("off") => 0,
        Some(v) => v.parse::<u64>().unwrap_or(0),
    };
    if kb == 0 {
        0
    } else {
        (kb.clamp(4, 1024) & !3) << 10
    }
}

/// The widening the switches ask for; `None` when off.
pub(crate) fn widen() -> Option<&'static Widen> {
    static WIDEN: OnceLock<Option<Widen>> = OnceLock::new();
    WIDEN
        .get_or_init(|| {
            let block = block_bytes(std::env::var("VICTORY_DSTORAGE_WIDEN_KB").ok().as_deref());
            let index_mb = std::env::var("VICTORY_DSTORAGE_WIDEN_MB")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(INDEX_MB)
                .max(1);
            tracing::info!(
                block_kb = block >> 10,
                index_mb,
                "dstorage: short reads widened to whole blocks (VICTORY_DSTORAGE_WIDEN_KB, 0: off; VICTORY_DSTORAGE_WIDEN_MB)"
            );
            let wait_ms = std::env::var("VICTORY_DSTORAGE_WIDEN_WAIT_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(WAIT_MS)
                .min(10_000);
            tracing::info!(wait_ms, "dstorage: a short read whose block another worker reads waits at most (VICTORY_DSTORAGE_WIDEN_WAIT_MS)");
            (block != 0).then(|| {
                Widen::new(block, ((index_mb << 20) / block).max(16) as usize, Duration::from_millis(wait_ms))
            })
        })
        .as_ref()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    /// This worker's buffer for a widened read: two blocks at most.
    static SPAN: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Widen {
    pub(crate) fn new(block: u64, most: usize, wait: Duration) -> Widen {
        Widen {
            block,
            wait,
            index: Mutex::new(Index {
                blocks: HashMap::new(),
                order: VecDeque::new(),
                most,
            }),
            over: Condvar::new(),
            counts: Counts::default(),
            since: Mutex::new(Instant::now()),
        }
    }

    /// Fills the start of `out` with the bytes of file `file` (any number
    /// that names it for as long as it is open) at `offset`, through
    /// `read_at` (as [`std::os::windows::fs::FileExt::seek_read`]), when the
    /// read is short and its blocks have not been read yet: the whole
    /// blocks are read and, with `copy`, the asked part copied. Returns how
    /// many bytes of `out` are filled: all of them, fewer at the file's end,
    /// or 0 (the caller reads as asked: a long read, blocks read already or
    /// by another worker just now, a failed read, or not `copy`). Without
    /// `copy` (`out` is title memory, which only the kernel's reads may
    /// write as before) the blocks are only brought into the host's cache,
    /// and the caller's read as asked is served from there.
    pub(crate) fn read(
        &self,
        file: u64,
        offset: u64,
        out: &mut [u8],
        copy: bool,
        mut read_at: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    ) -> usize {
        let len = out.len() as u64;
        if len == 0 {
            return 0;
        }
        if len >= self.block {
            self.counts.long.fetch_add(1, Ordering::Relaxed);
            self.report();
            return 0;
        }
        let first = offset / self.block;
        let last = (offset + len - 1) / self.block;
        let blocks = first..=last;
        let mut index = lock(&self.index);
        let started = Instant::now();
        let mut waited = false;
        let claimed: Vec<u64> = loop {
            let states: Vec<Option<Block>> = blocks
                .clone()
                .map(|b| index.blocks.get(&(file, b)).copied())
                .collect();
            if states.contains(&None) {
                let claimed = blocks
                    .clone()
                    .zip(&states)
                    .filter(|(_, s)| s.is_none())
                    .map(|(b, _)| b)
                    .collect::<Vec<_>>();
                for &b in &claimed {
                    index.blocks.insert((file, b), Block::Reading);
                }
                break claimed;
            }
            // Read already, or still being read after the longest wait: as
            // asked, from the cache (or the disk, as before).
            if !states.contains(&Some(Block::Reading)) || started.elapsed() >= self.wait {
                if !waited && states.contains(&Some(Block::Reading)) {
                    drop(index);
                    self.counts.in_flight.fetch_add(1, Ordering::Relaxed);
                    self.report();
                    return 0;
                }
                drop(index);
                if waited {
                    self.counts.waited.fetch_add(1, Ordering::Relaxed);
                    self.counts
                        .waited_nanos
                        .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                } else {
                    self.counts.cached.fetch_add(1, Ordering::Relaxed);
                }
                self.report();
                return 0;
            }
            waited = true;
            index = self
                .over
                .wait_timeout(index, self.wait.saturating_sub(started.elapsed()))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        };
        drop(index);
        let start = first * self.block;
        let span = ((last + 1 - first) * self.block) as usize;
        let filled = SPAN.with_borrow_mut(|buffer| {
            if buffer.len() < span {
                buffer.resize(span, 0);
            }
            let buffer = &mut buffer[..span];
            let mut got = 0;
            while got < span {
                match read_at(&mut buffer[got..], start + got as u64) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(_) => return None,
                }
            }
            if !copy {
                return Some((0, got));
            }
            let skip = (offset - start) as usize;
            let n = got.saturating_sub(skip).min(out.len());
            out[..n].copy_from_slice(&buffer[skip..skip + n]);
            Some((n, got))
        });
        let mut index = lock(&self.index);
        match filled {
            Some((_, got)) => {
                for &b in &claimed {
                    index.blocks.insert((file, b), Block::Read);
                    index.order.push_back((file, b));
                }
                while index.order.len() > index.most {
                    if let Some(old) = index.order.pop_front() {
                        index.blocks.remove(&old);
                    }
                }
                self.counts.widened.fetch_add(1, Ordering::Relaxed);
                self.counts
                    .widened_bytes
                    .fetch_add(got as u64, Ordering::Relaxed);
            }
            None => {
                for &b in &claimed {
                    index.blocks.remove(&(file, b));
                }
                self.counts.failed.fetch_add(1, Ordering::Relaxed);
            }
        }
        drop(index);
        self.over.notify_all();
        self.report();
        filled.map_or(0, |(n, _)| n)
    }

    /// A long read ([`Widen::read`] returned 0 for it) is over with `len`
    /// bytes: the blocks wholly inside them are read (in the host's cache).
    pub(crate) fn long_read(&self, file: u64, offset: u64, len: u64) {
        if len < self.block {
            return;
        }
        let first = offset.div_ceil(self.block);
        let end = (offset + len) / self.block;
        if first >= end {
            return;
        }
        let mut guard = lock(&self.index);
        let index = &mut *guard;
        for b in first..end {
            if let std::collections::hash_map::Entry::Vacant(e) = index.blocks.entry((file, b)) {
                e.insert(Block::Read);
                index.order.push_back((file, b));
            }
        }
        while index.order.len() > index.most {
            if let Some(old) = index.order.pop_front() {
                index.blocks.remove(&old);
            }
        }
    }

    /// Every [`REPORT`] while there are reads, a line of what was widened.
    fn report(&self) {
        let mut since = match self.since.try_lock() {
            Ok(since) => since,
            Err(_) => return,
        };
        let elapsed = since.elapsed();
        if elapsed < REPORT {
            return;
        }
        *since = Instant::now();
        drop(since);
        let c = &self.counts;
        let take = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
        let in_flight = take(&c.in_flight);
        let (widened, bytes, cached, waited, waited_nanos, failed, long) = (
            take(&c.widened),
            take(&c.widened_bytes),
            take(&c.cached),
            take(&c.waited),
            take(&c.waited_nanos),
            take(&c.failed),
            take(&c.long),
        );
        if widened + cached + waited + failed + long + in_flight == 0 {
            return;
        }
        let blocks = lock(&self.index).order.len();
        tracing::info!(
            widened,
            widened_mb = format_args!("{:.1}", bytes as f64 / 1e6),
            already_read = cached,
            waited_for_a_neighbour = waited,
            neighbour_reading_not_waited = in_flight,
            wait_ms_mean = format_args!(
                "{:.1}",
                if waited == 0 {
                    0.0
                } else {
                    waited_nanos as f64 / waited as f64 / 1e6
                }
            ),
            failed,
            long_reads = long,
            blocks_known = blocks,
            "dstorage: short reads widened in the last {:.0} s (VICTORY_DSTORAGE_WIDEN_KB)",
            elapsed.as_secs_f64()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    /// A reader over `data` that counts its reads.
    fn reader<'a>(
        data: &'a [u8],
        reads: &'a AtomicUsize,
    ) -> impl FnMut(&mut [u8], u64) -> std::io::Result<usize> + 'a {
        move |out, at| {
            reads.fetch_add(1, Ordering::Relaxed);
            let at = (at as usize).min(data.len());
            let n = out.len().min(data.len() - at);
            out[..n].copy_from_slice(&data[at..at + n]);
            Ok(n)
        }
    }

    #[test]
    fn the_switch() {
        assert_eq!(block_bytes(None), 0);
        assert_eq!(block_bytes(Some("")), 0);
        assert_eq!(block_bytes(Some("256")), 256 << 10);
        assert_eq!(block_bytes(Some("0")), 0);
        assert_eq!(block_bytes(Some("off")), 0);
        assert_eq!(block_bytes(Some("128")), 128 << 10);
        assert_eq!(block_bytes(Some("1")), 4 << 10);
        assert_eq!(block_bytes(Some("99999")), 1024 << 10);
        assert_eq!(block_bytes(Some("130")), 128 << 10);
        assert_eq!(block_bytes(Some("x")), 0);
    }

    #[test]
    fn short_reads_get_their_bytes_and_neighbours_come_from_the_block() {
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        let w = Widen::new(64 << 10, 1024, Duration::from_secs(2));
        let mut out = vec![0; 5000];
        assert_eq!(w.read(1, 70_000, &mut out, true, reader(&data, &reads)), 5000);
        assert_eq!(out, data[70_000..75_000]);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        // The same block: read as asked by the caller.
        assert_eq!(w.read(1, 80_000, &mut out, true, reader(&data, &reads)), 0);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        // Another file's same block is its own.
        assert_eq!(w.read(2, 80_000, &mut out, true, reader(&data, &reads)), 5000);
        assert_eq!(out, data[80_000..85_000]);
    }

    #[test]
    fn a_read_across_a_boundary_reads_both_blocks() {
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        let w = Widen::new(64 << 10, 1024, Duration::from_secs(2));
        let mut out = vec![0; 10_000];
        let at = (64 << 10) - 3000;
        assert_eq!(w.read(1, at, &mut out, true, reader(&data, &reads)), 10_000);
        assert_eq!(out, data[at as usize..at as usize + 10_000]);
        let mut small = vec![0; 100];
        assert_eq!(
            w.read(1, 3 * (64 << 10) / 2, &mut small, true, reader(&data, &reads)),
            0
        );
        assert_eq!(w.read(1, 10, &mut small, true, reader(&data, &reads)), 0);
    }

    #[test]
    fn long_reads_and_the_end_of_the_file() {
        let data = bytes(100_000);
        let reads = AtomicUsize::new(0);
        let w = Widen::new(64 << 10, 1024, Duration::from_secs(2));
        let mut long = vec![0; 64 << 10];
        assert_eq!(w.read(1, 0, &mut long, true, reader(&data, &reads)), 0);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        // Past what the file holds: what there is.
        let mut out = vec![0; 4000];
        assert_eq!(w.read(1, 98_000, &mut out, true, reader(&data, &reads)), 2000);
        assert_eq!(out[..2000], data[98_000..]);
        let mut out = vec![0; 10];
        assert_eq!(w.read(1, 200_000, &mut out, true, reader(&data, &reads)), 0);
    }

    #[test]
    fn blocks_inside_a_long_read_count_as_read() {
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        let w = Widen::new(64 << 10, 1024, Duration::from_secs(2));
        // 10,000..210,000 holds blocks 1 and 2 whole, 0 and 3 in part.
        w.long_read(1, 10_000, 200_000);
        let mut out = vec![0; 100];
        assert_eq!(w.read(1, 70_000, &mut out, true, reader(&data, &reads)), 0);
        assert_eq!(w.read(1, 140_000, &mut out, true, reader(&data, &reads)), 0);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        assert_eq!(w.read(1, 20_000, &mut out, true, reader(&data, &reads)), 100);
        assert_eq!(w.read(1, 200_000, &mut out, true, reader(&data, &reads)), 100);
        assert_eq!(out, data[200_000..200_100]);
    }

    #[test]
    fn without_copy_the_block_is_read_and_left_to_the_caller() {
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        let w = Widen::new(64 << 10, 1024, Duration::from_secs(2));
        let mut out = vec![0; 100];
        assert_eq!(w.read(1, 1000, &mut out, false, reader(&data, &reads)), 0);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(out, vec![0; 100]);
        assert_eq!(w.read(1, 2000, &mut out, true, reader(&data, &reads)), 0);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_failed_read_leaves_the_block_unread() {
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        let w = Widen::new(64 << 10, 1024, Duration::from_secs(2));
        let mut out = vec![0; 100];
        let failing = |_: &mut [u8], _: u64| Err(std::io::Error::other("no"));
        assert_eq!(w.read(1, 0, &mut out, true, failing), 0);
        assert_eq!(w.read(1, 0, &mut out, true, reader(&data, &reads)), 100);
        assert_eq!(out, data[..100]);
    }

    #[test]
    fn the_oldest_blocks_are_forgotten() {
        let data = bytes(1 << 20);
        let reads = AtomicUsize::new(0);
        let w = Widen::new(4 << 10, 2, Duration::from_secs(2));
        let mut out = vec![0; 10];
        for b in 0..3u64 {
            assert_eq!(w.read(1, b * 4096, &mut out, true, reader(&data, &reads)), 10);
        }
        // Block 0 was dropped, 1 and 2 are known.
        assert_eq!(w.read(1, 4096, &mut out, true, reader(&data, &reads)), 0);
        assert_eq!(w.read(1, 0, &mut out, true, reader(&data, &reads)), 10);
    }

    #[test]
    fn without_a_wait_a_neighbour_reads_at_once() {
        let data = bytes(1 << 20);
        let w = Widen::new(64 << 10, 1024, Duration::ZERO);
        let reads = AtomicUsize::new(0);
        let entered = std::sync::Barrier::new(2);
        let leave = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut out = vec![0; 100];
                let mut inner = reader(&data, &reads);
                let slow = |buf: &mut [u8], at: u64| {
                    entered.wait();
                    leave.wait();
                    inner(buf, at)
                };
                assert_eq!(w.read(1, 0, &mut out, true, slow), 100);
            });
            entered.wait();
            let mut out = vec![0; 100];
            let other = AtomicUsize::new(0);
            assert_eq!(w.read(1, 1000, &mut out, true, reader(&data, &other)), 0);
            leave.wait();
        });
        assert_eq!(w.counts.in_flight.load(Ordering::Relaxed), 1);
        assert_eq!(w.counts.waited.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_neighbour_waits_for_the_read_of_its_block() {
        let data = bytes(1 << 20);
        let w = Widen::new(64 << 10, 1024, Duration::from_secs(2));
        let reads = AtomicUsize::new(0);
        let entered = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut out = vec![0; 100];
                let mut inner = reader(&data, &reads);
                let slow = |buf: &mut [u8], at: u64| {
                    entered.wait();
                    std::thread::sleep(Duration::from_millis(100));
                    inner(buf, at)
                };
                assert_eq!(w.read(1, 0, &mut out, true, slow), 100);
            });
            entered.wait();
            let started = Instant::now();
            let mut out = vec![0; 100];
            let other = AtomicUsize::new(0);
            assert_eq!(w.read(1, 1000, &mut out, true, reader(&data, &other)), 0);
            assert!(started.elapsed() >= Duration::from_millis(50));
            assert_eq!(other.load(Ordering::Relaxed), 0);
        });
        assert_eq!(w.counts.waited.load(Ordering::Relaxed), 1);
    }
}
