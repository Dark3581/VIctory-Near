//! Diagnostics builds: a watch on the submitting thread. Each submission
//! notes its time ([`submitted`]); the thread that submits says where it is
//! ([`enter`]: the sweep, slot eviction's steps and the locks they take). A
//! thread of ours looks once a second; when no submission began for
//! [`QUIET_MS`] it logs where the thread that submitted last is, and for how
//! long, again every [`AGAIN_MS`] while it stays so, and once more when
//! submissions come again. The title's own hang watchdog ends the run some
//! 30 s into such a stall (2026-11-29 00:44), with nothing of ours in its
//! dump's log. A build without `diagnostics` has none of it: [`enter`]
//! gives a guard that does nothing.
#![cfg_attr(not(feature = "diagnostics"), allow(dead_code))]

/// Where the submitting thread is ([`enter`]).
pub(crate) type Phase = u32;

/// Not in a step that says where it is.
pub(crate) const OUTSIDE: Phase = 0;
/// In a submission, before or after the steps below.
pub(crate) const SUBMIT: Phase = 1;
/// The sweep before a submission (`crate::host::sweep`).
pub(crate) const SWEEP: Phase = 2;
/// The sweep's look over host copies (`crate::resource::let_go_idle`).
pub(crate) const SWEEP_TEXTURES: Phase = 3;
/// Slot eviction: the look over textures (their table, each copy's lock).
pub(crate) const SLOT_LOOK: Phase = 4;
/// Slot eviction: the look over the view heaps' slots (the heaps' lock,
/// each slot's).
pub(crate) const SLOT_SLOTS: Phase = 5;
/// Slot eviction: a texture's slots put back to waiting (the heaps' lock,
/// the slot's lock of 512).
pub(crate) const SLOT_RESET: Phase = 6;
/// Slot eviction: a host copy taken (the textures' table, the copy's lock).
pub(crate) const SLOT_TAKE: Phase = 7;
/// Waiting for the submission lock (`Host::submit`).
pub(crate) const SUBMIT_LOCK: Phase = 8;

/// What each [`Phase`] is, for the log.
#[cfg_attr(not(all(windows, feature = "diagnostics")), allow(dead_code))]
pub(crate) fn name(phase: Phase) -> &'static str {
    match phase {
        OUTSIDE => "outside a submission",
        SUBMIT => "a submission (no step of the sweep)",
        SWEEP => "the sweep before a submission",
        SWEEP_TEXTURES => "the sweep's look over host copies (the textures' table, a copy's lock)",
        SLOT_LOOK => "slot eviction: looking at textures (the textures' table, a copy's lock)",
        SLOT_SLOTS => "slot eviction: looking at the view heaps' slots (the heaps' lock, a slot's lock)",
        SLOT_RESET => "slot eviction: a texture's slots put back to waiting (the heaps' lock, a slot's lock of 512)",
        SLOT_TAKE => "slot eviction: taking a host copy (the textures' table, the copy's lock)",
        SUBMIT_LOCK => "waiting for the submission lock",
        _ => "unknown",
    }
}

/// No submission for this long is a stall to tell of.
pub(crate) const QUIET_MS: u64 = 5_000;
/// A stall that goes on is told of again this often.
pub(crate) const AGAIN_MS: u64 = 10_000;

/// Whether the watch tells of a stall now: at `now` (ms), the last
/// submission at `last` (0: none yet, nothing to watch), the last line at
/// `told` (0: none). Once [`QUIET_MS`] passed since the last submission; a
/// stall already told of again after [`AGAIN_MS`].
#[cfg_attr(not(all(windows, feature = "diagnostics")), allow(dead_code))]
pub(crate) fn due(now: u64, last: u64, told: u64) -> bool {
    last != 0 && now >= last.saturating_add(QUIET_MS) && (told < last || now >= told.saturating_add(AGAIN_MS))
}

#[cfg(all(windows, feature = "diagnostics"))]
mod watch {
    use super::{AGAIN_MS, OUTSIDE, Phase, due, name};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

    /// Threads that said where they are, at most this many (the submitting
    /// thread, and the few others that submit at times).
    const THREADS: usize = 8;
    /// By thread: its id (0: free), its phase and since when (ms,
    /// [`crate::host::now_ms`]).
    static IDS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
    static PHASES: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
    static SINCE: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
    /// When the last submission began (ms, at least 1).
    static LAST: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        /// This thread's entry; `usize::MAX`: none free.
        static ENTRY: usize = claim();
    }

    fn claim() -> usize {
        // SAFETY: no arguments, no failure.
        let id = u64::from(unsafe { windows::Win32::System::Threading::GetCurrentThreadId() });
        static FULL: AtomicUsize = AtomicUsize::new(0);
        for (i, slot) in IDS.iter().enumerate() {
            if slot.compare_exchange(0, id, Relaxed, Relaxed).is_ok() {
                return i;
            }
        }
        FULL.fetch_add(1, Relaxed);
        usize::MAX
    }

    fn set(entry: usize, phase: Phase) {
        if entry < THREADS {
            PHASES[entry].store(u64::from(phase), Relaxed);
            SINCE[entry].store(crate::host::now_ms(), Relaxed);
        }
    }

    /// The phase before; it is the phase again when this is dropped.
    pub(crate) struct Guard(usize, Phase);

    impl Drop for Guard {
        fn drop(&mut self) {
            set(self.0, self.1);
        }
    }

    pub(crate) fn enter(phase: Phase) -> Guard {
        let entry = ENTRY.try_with(|e| *e).unwrap_or(usize::MAX);
        let before = if entry < THREADS { PHASES[entry].load(Relaxed) as Phase } else { OUTSIDE };
        set(entry, phase);
        Guard(entry, before)
    }

    pub(crate) fn submitted() {
        LAST.store(crate::host::now_ms().max(1), Relaxed);
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let _ = std::thread::Builder::new().name("victory-stall-watch".into()).spawn(look);
        });
    }

    fn look() {
        let mut told = 0u64;
        let mut stalled_since = 0u64;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1000));
            let now = crate::host::now_ms();
            let last = LAST.load(Relaxed);
            if stalled_since != 0 && last > stalled_since {
                tracing::warn!(
                    "stall watch (diagnostics): submissions again after {} ms without one",
                    last.saturating_sub(stalled_since)
                );
                stalled_since = 0;
            }
            if !due(now, last, told) {
                continue;
            }
            if stalled_since == 0 {
                stalled_since = last;
            }
            told = now;
            let (started, finished) = crate::host::submissions();
            let mut threads = String::new();
            for i in 0..THREADS {
                let id = IDS[i].load(Relaxed);
                if id == 0 {
                    continue;
                }
                let phase = PHASES[i].load(Relaxed) as Phase;
                if !threads.is_empty() {
                    threads.push_str("; ");
                }
                threads.push_str(&format!(
                    "thread {id} in \"{}\" for {} ms",
                    name(phase),
                    now.saturating_sub(SINCE[i].load(Relaxed))
                ));
            }
            tracing::warn!(
                "stall watch (diagnostics): no submission for {} ms; {threads}; submissions begun {started}, finished {finished} (told again every {} s while it lasts)",
                now.saturating_sub(last),
                AGAIN_MS / 1000,
            );
        }
    }
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) use watch::{enter, submitted};

/// The phase before; it is the phase again when this is dropped (nothing
/// without `diagnostics`).
#[cfg(not(all(windows, feature = "diagnostics")))]
pub(crate) struct Guard;

/// The submitting thread is in `phase` until the guard is dropped.
#[cfg(not(all(windows, feature = "diagnostics")))]
#[inline(always)]
pub(crate) fn enter(_phase: Phase) -> Guard {
    Guard
}

/// A submission begins.
#[cfg(not(all(windows, feature = "diagnostics")))]
#[inline(always)]
pub(crate) fn submitted() {}

#[cfg(test)]
mod tests {
    use super::{AGAIN_MS, QUIET_MS, due};

    #[test]
    fn a_stall_is_told_after_the_quiet_time_and_again_while_it_lasts() {
        // Nothing submitted yet: nothing to watch.
        assert!(!due(60_000, 0, 0));
        // Quiet, but not for long enough.
        assert!(!due(1_000 + QUIET_MS - 1, 1_000, 0));
        assert!(due(1_000 + QUIET_MS, 1_000, 0));
        // Told at 6 s: not again until 10 s later.
        let told = 1_000 + QUIET_MS;
        assert!(!due(told + AGAIN_MS - 1, 1_000, told));
        assert!(due(told + AGAIN_MS, 1_000, told));
        // Submissions came again after the line, then a new stall: told
        // after its own quiet time, whatever the last line's time.
        let last = told + 2_000;
        assert!(!due(last + QUIET_MS - 1, last, told));
        assert!(due(last + QUIET_MS, last, told));
    }
}
