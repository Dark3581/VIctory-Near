//! The PC's memory this process holds. Every ten seconds a line says where
//! it is ("host RAM, every 10 s:", in every build, [`line`]), and the pages
//! of the graphics driver's shader cache files that sit in the process's
//! working set are let go from it (`VICTORY_DRIVER_CACHE_TRIM`,
//! [`look_after_caches`]).
//!
//! Why the cache files: on the RTX 3070 Ti (8 GB) PC with 32 GB, Series X
//! profile, 2026-11-27 (log victory-nvidia-20261127-174830, the memory map
//! at 02:06), 12.9 GB of the process's 20.9 GB working set were views of
//! files and sections at host addresses (17.2 GB mapped, 16.6 GB of it
//! forty seconds after the start), and after the 91-minute preload the
//! driver's cache folder (`%LOCALAPPDATA%\NVIDIA\DXCache`) held one file of
//! 16 GiB and one of 2 GiB. The driver maps them and reads them while
//! pipelines are made; what it read stays in our working set, and Windows
//! trims a working set only once it is short of memory itself, well after
//! the layer's own line (3 GB free, `crate::residency`) has put texture
//! uploads on 64 MB a frame. Pages taken out of the working set stay in
//! Windows' file cache as standby memory, which counts as free, and come
//! back on the next read without the disk (a soft fault). Nothing of the
//! card's is touched: those files are the driver's CPU-side store of
//! compiled shaders. The same way of letting a mapped file go is what
//! `pipeline::library::trim` does for the pipeline library.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// The line and the look at the cache files, this often.
const EVERY_MS: u64 = 10_000;
/// The address space is walked for the cache files' views this often (and
/// at the first look): the driver maps them once.
const WALK_EVERY_MS: u64 = 120_000;
/// Views of files smaller than this are left alone.
const SMALLEST_VIEW: u64 = 64 << 20;
/// Taken out of the working set this much at a time, with a pause between:
/// each call holds the process's working-set lock for its length.
const PIECE: usize = 256 << 20;
/// One page asked about ([`resident`]) stands for this much of a view.
const SAMPLE: usize = 256 << 10;

/// The title's physical pages, in bytes: allocated and not given back
/// whole, and of those the pages the title freed whose allocation another
/// page still holds (the runtime keeps a pagefile-backed section per
/// allocation, committed page by page, and lets it go with its last page:
/// what a freed page held stays committed until then).
static TITLE_PAGES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The title's own `VirtualAlloc` calls (`xmem` passes them on and tells
/// them here): reservations of 64 MB and more and their bytes, and the
/// bytes of the commits it asked for. Its heaps through `XMemVirtualAlloc`
/// lie at console addresses; these lie wherever the host puts them, among
/// ours (four allocations of 1 GiB, committed bit by bit, had no owner in
/// the memory map of 2026-11-28).
static TITLE_ALLOCS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Called by the runtime (`xmem`) for each of the title's own `VirtualAlloc`
/// calls the host granted: `reserved` bytes of a new reservation (or 0) and
/// `committed` bytes asked to be committed.
pub fn title_virtual_alloc(reserved: u64, committed: u64) {
    if reserved >= SMALLEST_VIEW {
        TITLE_ALLOCS[0].fetch_add(1, Relaxed);
        TITLE_ALLOCS[1].fetch_add(reserved, Relaxed);
    }
    TITLE_ALLOCS[2].fetch_add(committed, Relaxed);
}

/// Called by the runtime (`xmem`): `allocated` bytes of physical pages
/// came (or, negative, went with their section), and `freed_held` bytes of
/// them were freed by the title while their section stays (or went with
/// it).
pub fn title_pages(allocated: i64, freed_held: i64) {
    // A negative delta wraps to the subtraction.
    TITLE_PAGES[0].fetch_add(allocated as u64, Relaxed);
    TITLE_PAGES[1].fetch_add(freed_held as u64, Relaxed);
}

/// What `VICTORY_DRIVER_CACHE_TRIM` lets go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Trim {
    /// `0`: nothing; the pages stay until Windows takes them.
    Off,
    /// Unset or anything else: views of graphics drivers' shader cache
    /// files ([`driver_cache`]).
    Caches,
    /// `all`: views of every file at all (64 MiB and more).
    All,
}

fn parse_trim(value: Option<&str>) -> Trim {
    match value.map(str::trim) {
        Some("0") => Trim::Off,
        Some(v) if v.eq_ignore_ascii_case("all") => Trim::All,
        _ => Trim::Caches,
    }
}

fn trim_mode() -> Trim {
    static MODE: OnceLock<Trim> = OnceLock::new();
    *MODE.get_or_init(|| parse_trim(std::env::var("VICTORY_DRIVER_CACHE_TRIM").ok().as_deref()))
}

/// The least of the cache files' pages in the working set that is let go
/// (`VICTORY_DRIVER_CACHE_TRIM_MB`, 256, 16 to 1048576).
fn trim_least() -> u64 {
    static LEAST: OnceLock<u64> = OnceLock::new();
    *LEAST.get_or_init(|| {
        let mb = std::env::var("VICTORY_DRIVER_CACHE_TRIM_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        mb.unwrap_or(256).clamp(16, 1 << 20) * MIB
    })
}

/// Whether a mapped file's name, as the kernel gives it
/// (`\Device\HarddiskVolume3\Users\...\NVIDIA\DXCache\....nvph`), is one of
/// a graphics driver's shader cache files: NVIDIA's `DXCache`, `GLCache`
/// and `NV_Cache`, AMD's `DxcCache` and `VkCache`, and the system's
/// `D3DSCache`.
fn driver_cache(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["\\dxcache\\", "\\glcache\\", "\\nv_cache\\", "\\dxccache\\", "\\vkcache\\", "\\d3dscache\\"]
        .iter()
        .any(|folder| name.contains(folder))
        || name.ends_with(".nvph")
}

/// Whether the cache files' pages in the working set (`resident` bytes)
/// are let go: `least` or more of them, on a PC of 32 GB or less
/// (`limited`), or with under 12 GiB of the PC's memory free.
fn trim_due(resident: u64, least: u64, available: Option<u64>, limited: bool) -> bool {
    resident >= least && (limited || available.is_none_or(|a| a < 12 * GIB))
}

/// A view of a file in the process: its allocation's base, the committed
/// regions of it, their bytes, and the file.
struct View {
    base: usize,
    regions: Vec<(usize, usize)>,
    bytes: u64,
    name: String,
}

/// The views the trim looks after and when the address space was last
/// walked for them; the bases already named in the log.
struct Views {
    walked: Option<u64>,
    views: Vec<View>,
    named: Vec<usize>,
}

static VIEWS: Mutex<Views> = Mutex::new(Views { walked: None, views: Vec::new(), named: Vec::new() });

/// For the line: the views and their bytes, about how much of them was in
/// the working set at the last look, the bytes let go since the start and
/// how many times.
static CACHES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// The name of the file mapped at `at`; none for a section backed by the
/// paging file.
fn mapped_name(at: usize) -> Option<String> {
    use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut name = [0u16; 1024];
    // SAFETY: our own process and a buffer of that many characters.
    let n = unsafe { K32GetMappedFileNameW(GetCurrentProcess(), at as *const _, name.as_mut_ptr(), name.len() as u32) };
    (n > 0).then(|| String::from_utf16_lossy(&name[..(n as usize).min(name.len())]))
}

/// The views of files of `SMALLEST_VIEW` and more in the process that
/// `mode` lets go, from a walk of the address space.
fn file_views(mode: Trim) -> Vec<View> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut out = Vec::new();
    // The allocation being walked: its base, committed regions and bytes.
    let mut current: Option<(usize, Vec<(usize, usize)>, u64)> = None;
    let finish = |done: Option<(usize, Vec<(usize, usize)>, u64)>, out: &mut Vec<View>| {
        if let Some((base, regions, bytes)) = done
            && bytes >= SMALLEST_VIEW
            && let Some(name) = mapped_name(base)
            && (mode == Trim::All || driver_cache(&name))
        {
            out.push(View { base, regions, bytes, name });
        }
    };
    let mut at = 0usize;
    loop {
        // SAFETY: plain data the query fills in.
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut m, size_of_val(&m)) } == 0 {
            break;
        }
        let (start, size) = (m.BaseAddress as usize, m.RegionSize);
        if m.State == MEM_COMMIT && m.Type == MEM_MAPPED {
            let base = m.AllocationBase as usize;
            match &mut current {
                Some((b, regions, bytes)) if *b == base => {
                    regions.push((start, size));
                    *bytes += size as u64;
                }
                _ => {
                    let done = current.replace((base, vec![(start, size)], size as u64));
                    finish(done, &mut out);
                }
            }
        }
        let next = start.saturating_add(size);
        if next <= at {
            break;
        }
        at = next;
    }
    finish(current, &mut out);
    out
}

/// About how many bytes of `view` are in the working set: one page asked
/// about for every `SAMPLE` bytes.
fn resident(view: &View) -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const BATCH: usize = 4096;
    let mut asked: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = Vec::with_capacity(BATCH);
    let mut stands: Vec<u64> = Vec::with_capacity(BATCH);
    let mut there = 0u64;
    let mut ask = |asked: &mut Vec<PSAPI_WORKING_SET_EX_INFORMATION>, stands: &mut Vec<u64>| {
        // SAFETY: `asked` holds that many entries; our own process.
        let ok = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                asked.as_mut_ptr().cast(),
                (asked.len() * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        if ok {
            for (entry, &bytes) in asked.iter().zip(stands.iter()) {
                // Bit 0 of the answer: the page is in the working set.
                // SAFETY: plain data the query filled in.
                if unsafe { entry.VirtualAttributes.Flags } & 1 != 0 {
                    there += bytes;
                }
            }
        }
        asked.clear();
        stands.clear();
    };
    for &(start, size) in &view.regions {
        let mut offset = 0;
        while offset < size {
            // SAFETY: plain data; the address is the one field asked with.
            let mut entry: PSAPI_WORKING_SET_EX_INFORMATION = unsafe { std::mem::zeroed() };
            entry.VirtualAddress = (start + offset) as *mut _;
            asked.push(entry);
            stands.push(SAMPLE.min(size - offset) as u64);
            if asked.len() == BATCH {
                ask(&mut asked, &mut stands);
            }
            offset += SAMPLE;
        }
    }
    if !asked.is_empty() {
        ask(&mut asked, &mut stands);
    }
    there.min(view.bytes)
}

/// Takes `view`'s pages out of the working set, `PIECE` at a time.
fn let_go(view: &View) {
    use windows_sys::Win32::System::Memory::VirtualUnlock;
    for &(start, size) in &view.regions {
        let mut offset = 0;
        while offset < size {
            let len = PIECE.min(size - offset);
            // SAFETY: pages of the process's own address space. Unlocking
            // pages that are not locked fails, as expected, and takes them
            // out of the working set: the documented way to let pages go.
            // Nothing is freed or changed: had the driver unmapped the view
            // since the walk, the call fails, or trims what is there now,
            // which Windows may do to any page at any time.
            unsafe { VirtualUnlock((start + offset) as *const _, len) };
            offset += len;
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Every [`EVERY_MS`]: walks for the cache files' views if it is time,
/// asks how much of them is in the working set, and lets it go if
/// [`trim_due`] says so.
fn look_after_caches() {
    let mode = trim_mode();
    if mode == Trim::Off {
        return;
    }
    let now = crate::host::now_ms();
    let mut views = VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    if views.walked.is_none_or(|at| now >= at + WALK_EVERY_MS) {
        views.views = file_views(mode);
        views.walked = Some(now);
        let Views { views: found, named, .. } = &mut *views;
        for view in found.iter() {
            if !named.contains(&view.base) {
                named.push(view.base);
                tracing::info!(
                    "host RAM: a view of a file the trim looks after (VICTORY_DRIVER_CACHE_TRIM): {} MB at {:#x}, {}",
                    view.bytes / MIB,
                    view.base,
                    view.name
                );
            }
        }
        CACHES[0].store(found.len() as u64, Relaxed);
        CACHES[1].store(found.iter().map(|v| v.bytes).sum(), Relaxed);
    }
    let there: u64 = views.views.iter().map(resident).sum();
    CACHES[2].store(there, Relaxed);
    let available = crate::host::available_physical_ram();
    if trim_due(there, trim_least(), available, crate::residency::limited_host_ram()) {
        for view in &views.views {
            let_go(view);
        }
        CACHES[3].fetch_add(there, Relaxed);
        CACHES[4].fetch_add(1, Relaxed);
        crate::host::trail(|| format!("host RAM: about {} MB of the driver's cache files let go from the working set", there / MIB));
    }
}

/// The process's working set and private bytes.
fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    if ok { (c.WorkingSetSize as u64, c.PagefileUsage as u64) } else { (0, 0) }
}

/// The PC's memory: total, free, and left to commit.
fn system_memory() -> Option<(u64, u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some((m.ullTotalPhys, m.ullAvailPhys, m.ullAvailPageFile))
}

/// The line: the process and the PC, then what of the PC's memory the
/// layer holds by kind.
fn line() {
    let mb = |v: u64| v / MIB;
    let (working, private) = process_memory();
    let (total, free, commit) = system_memory().unwrap_or_default();
    let copies = crate::shadow::host_copy_bytes();
    let alive: Vec<u64> = crate::host::ALIVE.iter().map(|a| a.load(Relaxed)).collect();
    let kept = crate::pipeline::kept();
    let card = crate::host::host_made().and_then(|h| h.video_memory()).unwrap_or_default();
    let caches: Vec<u64> = CACHES.iter().map(|c| c.load(Relaxed)).collect();
    tracing::info!(
        "host RAM, every 10 s: this process {} MB in its working set, {} MB private; the PC {} MB free of {} MB, {} MB left \
         to commit, host memory pressure {}, {} MB of the PC's memory in use outside this process's working set (other \
         programs, the system, and what of ours the card keeps resident outside it); the title's physical pages {} MB \
         allocated, {} MB of them freed by the title and \
         still held by their allocation; the driver's cache files (VICTORY_DRIVER_CACHE_TRIM={}): {} views {} MB, about {} \
         MB of them in the working set at the last look, {} MB let go in {} trims so far; host copies of title memory: {} \
         alive {} MB (their CPU sides, the PC's memory), of them {} windows outside buffers {} MB, and {} MB of sides in \
         the card's memory; texture staging {} MB; lists' scratch {} MB ({} MB of it spare) and other upload buffers {} MB, \
         {} host lists ({} list and {} prelude allocators taken anew so far, VICTORY_ALLOCATOR_TRIM); submissions' send memory kept spare {} MB (VICTORY_SEND_KEPT_MB); the title's own VirtualAlloc \
         reservations of 64 MB and more {} in {} MB, {} MB of commits asked; shader containers {} MB, translations {} MB; \
         the card's memory {} MB in use of {} MB, the PC's memory shared with the card {} MB in use",
        mb(working),
        mb(private),
        mb(free),
        mb(total),
        mb(commit),
        if crate::residency::pressured() { "on" } else { "off" },
        mb(total.saturating_sub(free).saturating_sub(working)),
        mb(TITLE_PAGES[0].load(Relaxed)),
        mb(TITLE_PAGES[1].load(Relaxed)),
        match trim_mode() {
            Trim::Off => "0",
            Trim::Caches => "caches",
            Trim::All => "all",
        },
        caches[0],
        mb(caches[1]),
        mb(caches[2]),
        mb(caches[3]),
        caches[4],
        copies[0],
        mb(copies[1]),
        copies[2],
        mb(copies[3]),
        mb(copies[4]),
        mb(crate::texture::live_staging_bytes()),
        mb(alive[2]),
        mb(alive[4]),
        mb(alive[7]),
        alive[0],
        crate::host::ALLOCATOR_TRIMS[0].load(Relaxed),
        crate::host::ALLOCATOR_TRIMS[1].load(Relaxed),
        mb(crate::host::SEND_SPARE_BYTES.load(Relaxed)),
        TITLE_ALLOCS[0].load(Relaxed),
        mb(TITLE_ALLOCS[1].load(Relaxed)),
        mb(TITLE_ALLOCS[2].load(Relaxed)),
        mb(kept[1]),
        mb(kept[3]),
        mb(card[1]),
        mb(card[0]),
        mb(card[3]),
    );
}

/// Called by the host's sweep (once a second while the title submits):
/// starts the thread that, every [`EVERY_MS`], looks after the cache files
/// and says the line. It runs below normal priority and lives as long as
/// the process.
pub(crate) fn tick() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Relaxed) {
        return;
    }
    let work = || {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        loop {
            std::thread::sleep(Duration::from_millis(EVERY_MS));
            look_after_caches();
            line();
        }
    };
    if std::thread::Builder::new().name("victory-ram".into()).spawn(work).is_err() {
        STARTED.store(false, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_off_caches_and_all() {
        assert_eq!(parse_trim(None), Trim::Caches);
        assert_eq!(parse_trim(Some("1")), Trim::Caches);
        assert_eq!(parse_trim(Some(" 0 ")), Trim::Off);
        assert_eq!(parse_trim(Some("ALL")), Trim::All);
    }

    #[test]
    fn driver_cache_files_are_told_by_folder_or_ending() {
        assert!(driver_cache(r"\Device\HarddiskVolume3\Users\x\AppData\Local\NVIDIA\DXCache\1c68a9dbd953f4b6.nvph"));
        assert!(driver_cache(r"\Device\HarddiskVolume3\Users\x\AppData\Local\AMD\DxcCache\a.parc"));
        assert!(driver_cache(r"\Device\HarddiskVolume3\Users\x\AppData\Local\D3DSCache\b\c.idx"));
        assert!(driver_cache(r"\Device\HarddiskVolume2\elsewhere\2.NVPH"));
        assert!(!driver_cache(r"\Device\HarddiskVolume3\Games\Title\update.rpf"));
        assert!(!driver_cache(r"\Device\HarddiskVolume3\Users\x\AppData\Local\victory\cache\pipelines.bin"));
    }

    #[test]
    fn a_trim_needs_enough_in_memory_and_a_pc_not_rich_in_memory() {
        let least = 256 * MIB;
        assert!(!trim_due(least - 1, least, Some(GIB), true));
        assert!(trim_due(least, least, Some(20 * GIB), true));
        assert!(!trim_due(least, least, Some(20 * GIB), false));
        assert!(trim_due(least, least, Some(12 * GIB - 1), false));
        assert!(trim_due(least, least, None, false));
    }

    #[test]
    fn title_page_deltas_add_and_take_away() {
        let before = [0, 1].map(|i| TITLE_PAGES[i].load(Relaxed));
        title_pages(3 << 16, 0);
        title_pages(0, 1 << 16);
        title_pages(-(3 << 16), -(1 << 16));
        assert_eq!([0, 1].map(|i| TITLE_PAGES[i].load(Relaxed)), before);
    }

    /// A file's view read whole is in the working set, a section backed
    /// by the paging file has no name, and the trim takes the file's pages
    /// out of the working set and leaves its bytes as they were.
    #[test]
    fn a_read_file_view_is_found_and_let_go_with_its_bytes_intact() {
        use std::io::Write as _;
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY, PAGE_READWRITE,
            UnmapViewOfFile,
        };
        const LEN: usize = 72 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.nvph");
        {
            let mut file = std::fs::File::create(&path).unwrap();
            let block: Vec<u8> = (0..1 << 20).map(|i| (i % 251) as u8).collect();
            for _ in 0..LEN >> 20 {
                file.write_all(&block).unwrap();
            }
        }
        let file = std::fs::File::open(&path).unwrap();
        // SAFETY: a mapping of our own file and of the paging file, and views of them.
        let (mapping, at, section, other) = unsafe {
            let mapping = CreateFileMappingW(file.as_raw_handle() as _, std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null());
            assert!(!mapping.is_null());
            let at = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0).Value as usize;
            assert_ne!(at, 0);
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, LEN as u32, std::ptr::null());
            let other = MapViewOfFile(section, FILE_MAP_READ, 0, 0, 0).Value as usize;
            assert_ne!(other, 0);
            (mapping, at, section, other)
        };
        assert!(mapped_name(at).is_some_and(|n| n.to_ascii_lowercase().ends_with("a.nvph")));
        assert_eq!(mapped_name(other), None, "a section of the paging file has no file");
        let mut sum = 0u64;
        for offset in (0..LEN).step_by(4096) {
            // SAFETY: inside the view.
            sum += u64::from(unsafe { *((at + offset) as *const u8) });
        }
        let views = file_views(Trim::Caches);
        let view = views.iter().find(|v| v.base == at).expect("the view is found");
        assert_eq!(view.bytes, LEN as u64);
        assert!(views.iter().all(|v| v.base != other));
        let before = resident(view);
        assert!(before >= (LEN as u64) * 9 / 10, "read whole: {before} bytes in the working set");
        let_go(view);
        let after = resident(view);
        assert!(after <= (LEN as u64) / 10, "let go: {after} bytes still in the working set");
        let mut again = 0u64;
        for offset in (0..LEN).step_by(4096) {
            // SAFETY: inside the view.
            again += u64::from(unsafe { *((at + offset) as *const u8) });
        }
        assert_eq!(again, sum, "the bytes come back as they were");
        // SAFETY: our views and handles.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: at as *mut _ });
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: other as *mut _ });
            windows_sys::Win32::Foundation::CloseHandle(mapping);
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }
}
