//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! A request starts once it is submitted, not before: the title maps the
//! pages a batch is read into, and fills in their page lists, in its own
//! submit (`submit`).
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination (an address, or physical pages). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! For a package on a hard disk, whose seeks bound the streaming (about 130
//! reads a second): a batch's reads start by file and offset
//! (`VICTORY_DSTORAGE_SORT`, on, [`sort_reads`]); small batches start before
//! bulk ones, whose reads hold at most a few threads
//! (`VICTORY_DSTORAGE_BULK_DEPTH`, on, [`bulk_depth`]) and start in one
//! sweep over every queue's, neighbours of any queue read together
//! (`VICTORY_DSTORAGE_ELEVATOR`, on, [`elevator`]), those into memory of
//! textures shaders read now first (`VICTORY_DSTORAGE_WANTED`, on,
//! [`wanted`]); a merged read's
//! compressed requests are unpacked by helpers too
//! (`VICTORY_DSTORAGE_MERGE_THREADS`, 3, [`merge_helpers`]); latency lines
//! every 5 s (`VICTORY_DSTORAGE_LATENCY_LOG`, on). Off by default: the
//! package's blocks kept on a fast disk and read from there
//! (`VICTORY_BLOCK_CACHE_GB`, [`super::block_cache`]: it takes that much
//! room). Off by default, as they cost
//! latency: more threads than workers waiting for the disk
//! (`VICTORY_DSTORAGE_DEPTH`, [`pool`]) and short reads widened to their
//! block (`VICTORY_DSTORAGE_WIDEN_KB`, [`super::read_widen`]).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

use victory_formats::bcpack::{self, Tables};
use victory_gpu::wanted::Wanted;

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// The factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            no_interface(out)
        }
    }
}

/// `IUnknown`.
const IUNKNOWN: Guid = Guid::new(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

/// A failed `QueryInterface`: `*out` null, as COM callers expect.
fn no_interface(out: Out) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    E_NOINTERFACE
}

/// The factory's `QueryInterface`: itself for `IUnknown` and the factory's
/// id. (The ids of the factory's older levels are not public.)
extern "system" fn query_factory(this: Factory, iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY || iid == IUNKNOWN => put(out, this.cast_mut().cast()),
        _ => no_interface(out),
    }
}

/// `QueryInterface` of our other objects: itself, with a reference, for
/// `IUnknown`. (Their interface ids are not public.)
extern "system" fn query_instance<T>(this: *const Instance<T>, iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: as above.
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == IUNKNOWN => {
            add_ref_instance(this);
            put(out, this.cast_mut().cast())
        }
        _ => no_interface(out),
    }
}

/// Method `slot` (byte offset) of one of the title's COM objects (a
/// D3D12 fence).
fn com<F: Copy>(object: usize, slot: usize) -> F {
    assert_eq!(size_of::<F>(), size_of::<usize>());
    // SAFETY: a live COM object: its first field is its method table, which
    // has the slot.
    unsafe { std::mem::transmute_copy(&*(*(object as *const *const usize)).add(slot / 8)) }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    let kept = name.clone();
    tracing::info!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let cache = super::block_cache::known(&file);
    let files = Files::new(file, Io::chosen());
    // Recorded and read ahead by host path (`read_load`, off unless asked).
    let load = super::read_load::file_of_handle(handle);
    if super::read_load::prefetching() && Io::chosen() == Io::Direct {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!("dstorage: VICTORY_DSTORAGE_IO=direct reads past the file cache: bytes read ahead do not reach these reads")
        });
    }
    let key = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File { files, load, key, cache });
    if stream_log::on() {
        stream_log::line(format_args!("F\t{:x}\t{kept}", file as usize));
    }
    WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner()).push((file as usize, kept));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::info!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let written = (0..capacity).map(|_| AtomicU64::new(0)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries, written },
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus a field the title sets to 1.
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name);
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        unknown = desc.unknown,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let lane = Lane::new(desc.priority, desc.capacity);
    lanes.lanes.insert(id, lane);
    drop(lanes);
    let queue = Queue {
        id,
        source_type: desc.source_type,
        capacity: desc.capacity,
        priority: desc.priority,
        name: desc.name,
    };
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), queue),
    )
}

/// `IDStorageFactoryX::CreateQueue`: `DSTORAGE_QUEUE_DESC` is the newer
/// description without its options (the first 0x18 bytes), so the queue
/// has the default options.
extern "system" fn create_queue_legacy(
    factory: Factory,
    desc: *const u8,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    if desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: zero is a valid description (null name, no options).
    let mut full: QueueDesc = unsafe { std::mem::zeroed() };
    // SAFETY: the title passes a DSTORAGE_QUEUE_DESC, 0x18 bytes.
    unsafe { desc.copy_to_nonoverlapping((&raw mut full).cast::<u8>(), 0x18) };
    create_queue(factory, &full, iid, out)
}

/// The title asks for 32 MiB and stops if this fails. Give PC worker threads
/// enough staging headroom (default 256 MiB) so multi-MB RPF chunks don't
/// starve the remaining cores.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    static FLOOR_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let floor = *FLOOR_MB.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_STAGING_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(256)
    }) << 20;
    tracing::info!(size, floor, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = u64::from(size).max(floor);
    }
    S_OK
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

static FACTORY_VTABLE: Methods<16> = Methods([
    query_factory as *const (),
    add_ref as *const (),
    add_ref as *const (),
    create_queue_legacy as *const (),     // 0x18
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

struct File {
    files: Files,
    /// Its id in `read_load`, when reads are recorded or read ahead.
    load: Option<u32>,
    /// A number no other file opened in this run has (`read_widen`'s index).
    key: u64,
    /// The file as the block cache knows it (`VICTORY_BLOCK_CACHE_GB`, off
    /// unless asked).
    cache: Option<super::block_cache::Known>,
}

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// How files are read (`VICTORY_DSTORAGE_IO`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Io {
    /// `one`: all workers through the one handle, as before. The host does
    /// the reads of a handle one after the other.
    One,
    /// `handles`: a handle for each worker.
    Handles,
    /// `overlapped`: one handle, whose reads the host does side by side.
    Overlapped,
    /// `direct`: a handle for each worker, past the host's file cache.
    Direct,
}

impl Io {
    fn chosen() -> Io {
        static CHOSEN: OnceLock<Io> = OnceLock::new();
        *CHOSEN.get_or_init(|| {
            let io = match std::env::var("VICTORY_DSTORAGE_IO").as_deref().map(str::trim) {
                Ok("one") => Io::One,
                Ok("handles") => Io::Handles,
                Ok("overlapped") => Io::Overlapped,
                Ok("direct") => Io::Direct,
                _ => Io::DEFAULT,
            };
            tracing::info!(?io, "dstorage: how files are read (VICTORY_DSTORAGE_IO)");
            io
        })
    }

    const DEFAULT: Io = Io::Handles;
}

/// A file as the workers read it: the handle the title opened, and those
/// made from it when a worker first reads.
struct Files {
    first: std::fs::File,
    others: Box<[OnceLock<Option<std::fs::File>>]>,
    io: Io,
}

impl Files {
    fn new(first: std::fs::File, io: Io) -> Files {
        // A handle for each of the threads that run requests ([`pool`]): the
        // host does the reads of one (not overlapped) handle one at a time.
        let threads = pool().threads;
        let others = match io {
            Io::One => 0,
            Io::Overlapped => 1,
            Io::Handles | Io::Direct => threads,
        };
        Files { first, others: (0..others).map(|_| OnceLock::new()).collect(), io }
    }

    #[cfg(test)]
    fn open_for_test(path: &str, io: Io) -> Files {
        Files::new(std::fs::File::open(path).unwrap(), io)
    }

    /// Reads at `offset`; as [`FileExt::seek_read`].
    fn read_at(&self, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED};
        let flags = match self.io {
            Io::One | Io::Handles => 0,
            Io::Overlapped => FILE_FLAG_OVERLAPPED,
            Io::Direct => FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING,
        };
        let other = match self.others.len() {
            0 => None,
            n => self.others[this_thread() % n].get_or_init(|| reopen(&self.first, flags)).as_ref(),
        };
        match (other, self.io) {
            (Some(file), Io::Overlapped) => read_overlapped(file, out, offset),
            (Some(file), Io::Direct) => read_direct(file, out, offset),
            (file, _) => file.unwrap_or(&self.first).seek_read(out, offset),
        }
    }
}

/// A number for this thread: 0 for the first that asks, and so on.
fn this_thread() -> usize {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    thread_local! {
        static NUMBER: usize = NEXT.fetch_add(1, Ordering::Relaxed) as usize;
    }
    NUMBER.with(|n| *n)
}

/// Another handle to `file`, for reading; `None` if the host gives none
/// (then the first one is used).
fn reopen(file: &std::fs::File, flags: u32) -> Option<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};
    // SAFETY: a file we hold open.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, flags) };
    if handle == INVALID_HANDLE_VALUE {
        tracing::warn!(error = %std::io::Error::last_os_error(), flags, "dstorage: a file could not be opened again");
        return None;
    }
    // SAFETY: a handle just opened, ours alone.
    Some(unsafe { std::fs::File::from_raw_handle(handle) })
}

/// A read through a handle opened for overlapped reads, waited for.
fn read_overlapped(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_HANDLE_EOF, ERROR_IO_PENDING, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::CreateEventW;
    /// Set when this thread's read is done.
    struct Event(HANDLE);
    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: our own event.
            unsafe { CloseHandle(self.0) };
        }
    }
    thread_local! {
        static DONE: Event =
            // SAFETY: a plain manual-reset event.
            Event(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
    }
    DONE.with(|done| {
        if done.0.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED { hEvent: done.0, ..Default::default() };
        overlapped.Anonymous.Anonymous.Offset = offset as u32;
        overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        let len = out.len().min(1 << 30) as u32;
        let mut n = 0;
        // SAFETY: `out` and `overlapped` stay until the read is done, which
        // is waited for.
        let mut read = unsafe {
            ReadFile(file.as_raw_handle(), out.as_mut_ptr(), len, std::ptr::null_mut(), &mut overlapped)
        } != 0;
        let mut error = std::io::Error::last_os_error();
        if read || error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            // SAFETY: as above.
            read = unsafe { GetOverlappedResult(file.as_raw_handle(), &overlapped, &mut n, 1) } != 0;
            error = std::io::Error::last_os_error();
        }
        match error.raw_os_error() {
            _ if read => Ok(n as usize),
            Some(code) if code == ERROR_HANDLE_EOF as i32 => Ok(0),
            _ => Err(error),
        }
    })
}

/// A read past the file cache: of the whole sectors around the bytes, into
/// a buffer of this thread's, unless `out` takes them as they are.
fn read_direct(file: &std::fs::File, out: &mut [u8], offset: u64) -> std::io::Result<usize> {
    /// Every disk's sectors are at most this; offsets, sizes and addresses
    /// are multiples of it.
    const SECTOR: usize = 4096;
    /// Read at a time.
    const MOST: usize = 1 << 20;
    let sector = SECTOR as u64;
    if offset.is_multiple_of(sector) && out.len().is_multiple_of(SECTOR) && (out.as_ptr() as usize).is_multiple_of(SECTOR) {
        return read_overlapped(file, out, offset);
    }
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; MOST + SECTOR]);
    }
    BUFFER.with_borrow_mut(|buffer| {
        let skip = buffer.as_ptr().align_offset(SECTOR);
        let before = (offset % sector) as usize;
        let len = (before + out.len()).next_multiple_of(SECTOR).min(MOST);
        let aligned = &mut buffer[skip..skip + len];
        let read = read_overlapped(file, aligned, offset - before as u64)?;
        let n = read.saturating_sub(before).min(out.len());
        out[..n].copy_from_slice(&aligned[before..before + n]);
        Ok(n)
    })
}

/// Padded past the slots known, so a later interface's method logs
/// instead of jumping through whatever follows the table.
static FILE_VTABLE: Methods<12> = Methods([
    query_instance::<File> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
    missing::<8> as *const (),
    missing::<9> as *const (),
    missing::<10> as *const (),
    missing::<11> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
    /// For the log: when each entry was written ([`stream_log::now`]); 0
    /// once the title has seen it.
    written: Box<[AtomicU64]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    let done = status_result(this, index) != E_PENDING;
    if done && stream_log::on() {
        // SAFETY: as above.
        let written = &unsafe { &*this }.state.written;
        if let Some(at) = written.get(index as usize).map(|w| w.swap(0, Ordering::Relaxed)).filter(|&at| at != 0) {
            stream_log::line(format_args!("P\t{:x}\t{at}\t{}", this as usize, stream_log::now()));
        }
    }
    done
}

/// Padded as `FILE_VTABLE`.
static STATUS_VTABLE: Methods<8> = Methods([
    query_instance::<StatusArray> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Queues.

/// A queue object: its lane in the scheduler, and its description for
/// `Query`.
struct Queue {
    id: u64,
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const COST: [u64; 3] = [100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 3],
    now: u64,
    lane_now: [u64; 3],
    /// Since the last debug summary: requests, bytes written, time spent
    /// running them.
    done: (u64, u64, std::time::Duration),
    refused: u64,
    /// BCPack bytes written and time spent on them.
    bcpack: (u64, std::time::Duration),
    since: Option<std::time::Instant>,
    /// Reads of bulk batches running ([`bulk_depth`]), and starts held back
    /// for it since the last latency line.
    bulk_running: usize,
    held_bulk: u64,
    /// For the latency lines ([`latency_log`]).
    latency: Latency,
    /// Merged reads since the last queue lines ([`merge_span`]).
    merge: Merged,
    /// With [`elevator`] on: every lane's file reads not started, by place;
    /// where the sweep's last start ended; and since the last latency line,
    /// its starts and how often it went round.
    waiting: BTreeMap<Place, Waiter>,
    head: (usize, u64),
    swept: u64,
    sweep_rounds: u64,
    /// The sweep's last start, or when it last had reads waiting after none.
    sweep_turn: Option<std::time::Instant>,
    /// Reads what is drawn now waits for ([`wanted`]).
    promotion: Promotion,
}

/// Counts of merged reads.
#[derive(Default)]
struct Merged {
    /// Host reads that served more than one request, the requests in them,
    /// their bytes and the gap bytes read between requests.
    groups: u64,
    reads: u64,
    bytes: u64,
    gap: u64,
    /// With merging off: starts whose next read could have joined.
    could: u64,
    /// Requests in them from another queue than the first's ([`elevator`]).
    other_queues: u64,
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Failures since the error record was last retrieved, and the first;
    /// the error event (made when the title first asks for it, 0 before) is
    /// set at each.
    errors: u32,
    first_error: HRESULT,
    error_event: usize,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started, status entries
    /// not written, reads running, and failures not yet reported.
    reads: Waiting,
    statuses: VecDeque<(u64, Notice)>,
    running: BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
    /// Bytes of the reads not started ([`Lanes::pick`]).
    waiting_bytes: u64,
    /// The last start of one of its reads.
    last_start: Option<std::time::Instant>,
    /// By the sequence number of a status entry not written yet: when its
    /// batch was submitted, its reads and bytes; and the batches written
    /// since the last latency line (milliseconds, reads).
    batches: HashMap<u64, (std::time::Instant, u32, u64)>,
    written: Vec<(u32, u32)>,
}

// SAFETY: requests point into title memory and our own objects, which stay
// valid until the title has seen them complete; status arrays count their
// references atomically.
unsafe impl Send for Lane {}

/// A lane's reads not started, in the order they start in (a sorted
/// batch's), each under its number in that order, so that the sweep
/// ([`elevator`]) can take one from the middle. Taking any of them keeps the
/// rest in order, so the front read stays in the earliest batch with reads
/// waiting ([`Lane::flush`]).
#[derive(Default)]
struct Waiting {
    next: u64,
    reads: BTreeMap<u64, (u64, Read)>,
}

impl Waiting {
    fn front(&self) -> Option<&(u64, Read)> {
        self.reads.first_key_value().map(|(_, r)| r)
    }

    /// The front read with its number.
    fn front_entry(&self) -> Option<(u64, &(u64, Read))> {
        self.reads.first_key_value().map(|(&order, r)| (order, r))
    }

    fn get(&self, order: u64) -> Option<&(u64, Read)> {
        self.reads.get(&order)
    }

    /// Adds a read at the back; returns its number.
    fn push_back(&mut self, read: (u64, Read)) -> u64 {
        let order = self.next;
        self.next += 1;
        self.reads.insert(order, read);
        order
    }

    fn remove(&mut self, order: u64) -> Option<(u64, Read)> {
        self.reads.remove(&order)
    }

    fn len(&self) -> usize {
        self.reads.len()
    }

    fn is_empty(&self) -> bool {
        self.reads.is_empty()
    }

    fn clear(&mut self) {
        self.reads.clear();
    }

    fn values(&self) -> impl Iterator<Item = &(u64, Read)> {
        self.reads.values()
    }
}

/// A file read's place on the disk for the sweep ([`elevator`]): our file
/// object's address, the offset, and the sequence number (which keeps
/// equal places apart).
type Place = (usize, u64, u64);

/// A read waiting in [`Lanes::waiting`]: its lane, its number there, the
/// lane's class, and the bytes it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Waiter {
    lane: u64,
    order: u64,
    class: usize,
    len: u64,
}

/// The read [`Lanes::pick`] chose: lane, number there, whether the sweep
/// chose it and went round for it.
#[derive(Clone, Copy, Debug)]
struct Pick {
    lane: u64,
    order: u64,
    swept: bool,
    round: bool,
    /// Taken as one that what is drawn now waits for ([`wanted`]).
    wanted: bool,
}

/// A read's [`Place`], for reads of a file (not memory sources).
fn place_of(request: &Request, seq: u64) -> Option<Place> {
    (request.options & MEMORY_SOURCE == 0 && !request.source.is_null())
        .then(|| (request.source as usize, request.offset, seq))
}

/// The sweep's next read (C-SCAN): the first waiting read at or past
/// `head` (a file and offset) that `eligible` admits, else the first one
/// from the start, with whether the sweep went round.
fn sweep_next<V>(waiting: &BTreeMap<Place, V>, head: (usize, u64), mut eligible: impl FnMut(&V) -> bool) -> Option<(Place, bool)> {
    let from = (head.0, head.1, 0);
    if let Some((&place, _)) = waiting.range(from..).find(|(_, v)| eligible(v)) {
        return Some((place, false));
    }
    waiting.range(..from).find(|(_, v)| eligible(v)).map(|(&place, _)| (place, true))
}

/// The waiting reads one host read takes with `leader` (a read of `len`
/// bytes at its place, not in `waiting` or ignored there): the next ones
/// in place order, of any lane, of the same file, each starting at most
/// `gap` bytes past the end so far, while the whole stays within `span`
/// bytes, at most `most` of them. With `span` 0 (merging off) none, and
/// whether one could have joined.
fn neighbours<V>(
    waiting: &BTreeMap<Place, V>,
    leader: Place,
    len: u64,
    span: u64,
    gap: u64,
    most: usize,
    len_of: impl Fn(&V) -> u64,
) -> (Vec<Place>, bool) {
    use std::ops::Bound::{Excluded, Unbounded};
    let (file, first, _) = leader;
    let mut end = first + len;
    let mut with = Vec::new();
    for (&place, v) in waiting.range((Excluded(leader), Unbounded)) {
        if with.len() >= most {
            break;
        }
        let (next_file, offset, _) = place;
        let next_end = offset + len_of(v);
        let near = next_file == file
            && offset >= first
            && offset <= end + gap
            && next_end.max(end) - first <= if span == 0 { 1 << 20 } else { span };
        if !near {
            break;
        }
        if span == 0 {
            return (Vec::new(), true);
        }
        end = end.max(next_end);
        with.push(place);
    }
    (with, false)
}

/// Where a read writes, for [`wanted`]: up to two runs (section, from, to),
/// bytes of a physical section (its handle, as `xmem` gives it to the GPU
/// side), or with section 0 title addresses. A destination of more runs
/// keeps its first two (it is matched by them alone).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Dest {
    runs: [(usize, u64, u64); 2],
    n: u8,
}

impl Dest {
    fn of_runs(runs: &[(usize, u64, u64)]) -> Dest {
        let mut dest = Dest::default();
        for (slot, &run) in dest.runs.iter_mut().zip(runs) {
            *slot = run;
            dest.n += 1;
        }
        dest
    }

    /// A read into an address (not into pages): its destination's bytes.
    fn of_address(request: &Request) -> Dest {
        let start = request.destination as u64;
        if request.options & PAGE_DESTINATION != 0 || start == 0 || request.destination_size == 0 {
            return Dest::default();
        }
        Dest::of_runs(&[(0, start, start.saturating_add(u64::from(request.destination_size)))])
    }

    /// Whether `set` wants any of it.
    fn wanted_by(&self, set: &Wanted) -> bool {
        self.runs[..usize::from(self.n)].iter().any(|&(section, from, to)| match section {
            0 => set.address(from, to),
            section => set.physical(section, from, to),
        })
    }
}

/// Where a read into pages writes, from its page list (valid from the
/// title's submit on, [`half_submits`]).
fn page_dest(request: &Request) -> Dest {
    if request.options & PAGE_DESTINATION == 0 || request.destination.is_null() {
        return Dest::default();
    }
    let (offset, len) = Traced::bytes(request);
    let pages = read_list(request.destination.cast(), offset, len);
    Dest::of_runs(&super::xmem::physical_ranges(&pages, offset, len))
}

/// Whether the next bulk start goes to a read what is drawn now waits for
/// ([`wanted`]): while fewer than `run` of them started in a row, or when
/// nothing else waits; so at least one start in `run + 1` stays the
/// sweep's while it has reads.
fn wanted_goes(streak: u32, run: u32, wanted_waiting: bool, others_waiting: bool) -> bool {
    wanted_waiting && (streak < run || !others_waiting)
}

/// [`wanted`]'s state in the scheduler.
#[derive(Default)]
struct Promotion {
    /// The GPU side's set and its number.
    set: Option<std::sync::Arc<Wanted>>,
    generation: u64,
    /// Bulk reads of files waiting ([`Lanes::waiting`]) that the set wants,
    /// by place, with their class.
    waiting: BTreeMap<Place, usize>,
    /// Where their own sweep's last start ended, and how many of them
    /// started in a row ([`wanted_goes`]).
    head: (usize, u64),
    streak: u32,
    /// Since the last line: starts chosen for the set, requests started
    /// that it wanted (with the neighbours read with them), reads found
    /// wanted at their submit, scans of the waiting reads for a new set;
    /// milliseconds from submit to done and to start of the bulk reads it
    /// wanted and of the other bulk reads.
    picks: u64,
    reads: u64,
    at_submit: u64,
    rescans: u64,
    request_ms: Vec<u32>,
    to_start_ms: Vec<u32>,
    other_request_ms: Vec<u32>,
    other_to_start_ms: Vec<u32>,
}

/// Bulk reads whose destination is memory of textures shaders read now go
/// first (`VICTORY_DSTORAGE_WANTED`, default 1 with the marks,
/// `VICTORY_SAMPLED_MARKS`, and the sweep, [`elevator`]; 0: off). While a
/// scene streams in, thousands of bulk reads wait (bulk_held 3,000 to
/// 10,000, request_ms up to 4.7 to 14.8 s, nearly all of it before the
/// start), and what is on screen waits with them. The GPU side publishes the
/// memory of the texture slots shaders marked lately
/// (`victory_gpu::wanted`); a read into it (by address, or by the physical
/// pages its list names) starts before the other bulk reads, in a sweep of
/// its own by file and offset, behind small batches, and at most
/// [`wanted_run`] of them in a row before the main sweep has a start.
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| elevator() && victory_gpu::wanted::on())
}

/// How many wanted reads start in a row at most before the main sweep has
/// one (`VICTORY_DSTORAGE_WANTED_RUN`, default 3, 1 to 64).
fn wanted_run() -> u32 {
    static RUN: OnceLock<u32> = OnceLock::new();
    *RUN.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_WANTED_RUN")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(3)
            .clamp(1, 64)
    })
}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: Request,
    note: Note,
    staging: u64,
    /// Reads of the same file next to this one, read with it in one host
    /// read and then done one after the other ([`merge_span`]).
    with: Vec<Job>,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: STAGING,
                    starved: false,
                    clock: [0; 3],
                    now: 0,
                    lane_now: [0; 3],
                    done: Default::default(),
                    refused: 0,
                    bcpack: Default::default(),
                    since: None,
                    bulk_running: 0,
                    held_bulk: 0,
                    latency: Latency::default(),
                    merge: Merged::default(),
                    waiting: BTreeMap::new(),
                    head: (0, 0),
                    swept: 0,
                    sweep_rounds: 0,
                    sweep_turn: None,
                    promotion: Promotion::default(),
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        // Workers as [`pool`] says (by default as many as the processors of the half that is
        // not the frame's where the process was placed), below normal priority
        // (`VICTORY_DSTORAGE_PRIORITY=<-2..2>`, 0: normal, as before
        // 2026-11-27). While a scene streams in, all workers unpack at once: in a crowded
        // cutscene (timeline tl5, 176 s into a new game, 62 ms a frame) 16 workers ran 10 ms
        // a frame each beside 8 listing threads of 20 ms, and the threads a frame waits for
        // stood "woken, not running yet" for 9.5 ms of each frame's chain. Below them in
        // priority the workers take the processors nobody of the frame wants. The process
        // runs above normal (`runtime::ahead_of_other_programs`), so they still come before
        // other programs' threads.
        let priority = worker_priority();
        let Pool { workers, threads } = pool();
        let started = (0..threads)
            .filter(|i| {
                std::thread::Builder::new()
                    .name(format!("dstorage {i}"))
                    .spawn(move || {
                        as_a_worker();
                        work(scheduler)
                    })
                    .is_ok()
            })
            .count();
        tracing::info!(
            workers,
            threads = started,
            priority,
            sorted = sort_reads(),
            bulk_depth = bulk_depth(),
            bulk_reads = bulk_reads(),
            elevator = elevator(),
            wanted = wanted(),
            wanted_run = wanted_run(),
            latency_log = latency_log(),
            "dstorage: workers (VICTORY_DSTORAGE_WORKERS: unpacking at once; VICTORY_DSTORAGE_DEPTH: requests in progress at once; VICTORY_DSTORAGE_PRIORITY; VICTORY_DSTORAGE_SORT; VICTORY_DSTORAGE_BULK_DEPTH, VICTORY_DSTORAGE_BULK_READS; VICTORY_DSTORAGE_ELEVATOR; VICTORY_DSTORAGE_WANTED, VICTORY_DSTORAGE_WANTED_RUN; VICTORY_DSTORAGE_LATENCY_LOG)"
        );
        // Read now, so its line comes with these.
        let _ = super::read_widen::widen();
    });
    Some(scheduler)
}

/// The workers' thread priority (`VICTORY_DSTORAGE_PRIORITY=<-2..2>`, default
/// -1, below normal; [`scheduler`]).
fn worker_priority() -> i32 {
    static PRIORITY: OnceLock<i32> = OnceLock::new();
    *PRIORITY.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_PRIORITY")
            .ok()
            .and_then(|v| v.trim().parse::<i32>().ok())
            .map_or(-1, |p| p.clamp(-2, 2))
    })
}

/// Places this thread as a worker: off the frame's processors, at the
/// workers' priority.
fn as_a_worker() {
    #[cfg(windows)]
    victory_gpu::keep_off_the_frames_cores("dstorage");
    #[cfg(windows)]
    {
        let priority = worker_priority();
        if priority != 0 {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
            // SAFETY: this thread's own priority.
            unsafe { SetThreadPriority(GetCurrentThread(), priority) };
        }
    }
}

/// The workers: how many unpack at once, and how many threads run requests.
#[derive(Clone, Copy)]
struct Pool {
    workers: usize,
    threads: usize,
}

/// As many workers as the processors of the half that is not the frame's
/// (upstream's default; `VICTORY_DSTORAGE_WORKERS=<n>`: that many),
/// on at least `VICTORY_DSTORAGE_DEPTH` threads (default 0: as many as
/// workers, as before; 32 was the default for a day): a request waiting for
/// the disk holds a thread but no processor, so more of them keep the disk's
/// queue full while scarcely more unpack than before (at most `workers` at
/// once, [`unpacking`]). With 12 threads on a hard disk 7.3 reads were in
/// progress on average over a 26-minute run, at 21.7 ms each, and a request
/// whose bytes were in the host's cache (61% of them took under 1 ms) waited
/// for a thread behind the ones waiting for the disk. But each read then
/// waits behind more at the disk: with 32 threads (and widened reads) the
/// median 5 s window's read took 56.6 ms (p90 123 ms); with 12 and neither,
/// 34.0 ms (p90 59 ms). Loads wait for particular requests, so latency
/// wins: off by default, [`bulk_depth`] keeps threads for small batches.
fn pool() -> Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    *POOL.get_or_init(|| {
        let number = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<i64>().ok());
        let workers = match number("VICTORY_DSTORAGE_WORKERS") {
            Some(n) if n > 0 => n as usize,
            _ => victory_gpu::off_the_frames_cores(),
        };
        let depth = number("VICTORY_DSTORAGE_DEPTH").map_or(DEPTH, |d| d.clamp(0, 256) as usize);
        Pool { workers, threads: workers.max(depth) }
    })
}

/// Reads submitted and not finished, over every queue.
static OUTSTANDING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether the title has reads submitted that are not done (the read-ahead
/// keeps off the disk then: `read_load`).
pub(crate) fn title_reads_outstanding() -> usize {
    OUTSTANDING.load(Ordering::Relaxed)
}

/// The default of `VICTORY_DSTORAGE_DEPTH` (0: as many threads as workers).
const DEPTH: usize = 0;

/// At most [`Pool::workers`] requests inflate or unpack at once.
struct Unpacking;

static UNPACKERS: Mutex<usize> = Mutex::new(0);
static UNPACKER_FREE: Condvar = Condvar::new();

/// Waits for one of the unpacking places; it is free again when dropped.
fn unpacking() -> Unpacking {
    let most = pool().workers;
    let mut busy = UNPACKERS.lock().unwrap_or_else(|e| e.into_inner());
    while *busy >= most {
        busy = UNPACKER_FREE.wait(busy).unwrap_or_else(|e| e.into_inner());
    }
    *busy += 1;
    Unpacking
}

impl Drop for Unpacking {
    fn drop(&mut self) {
        *UNPACKERS.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        UNPACKER_FREE.notify_one();
    }
}

/// Whether a submitted batch's reads start in the order of their files and
/// offsets (`VICTORY_DSTORAGE_SORT`, default 1; 0: in the title's order, as
/// before 2026-11-28). The title waits for a whole batch (its status entry
/// comes after the last read), so the order inside one changes nothing it
/// sees, and the workers read in parallel anyway; in order, a hard disk's
/// head sweeps a file instead of jumping, and neighbours start together, so
/// widened reads ([`super::read_widen`]) serve them.
fn sort_reads() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_DSTORAGE_SORT").map_or(true, |v| v.trim() != "0"))
}

/// The order to start a batch's commands in: by `keys` (a read's place),
/// stably, between the status entries (`None`), which stay where they are.
fn batch_order<K: Ord + Copy>(keys: &[Option<K>]) -> Vec<usize> {
    let mut order = Vec::with_capacity(keys.len());
    let mut start = 0;
    for end in (0..=keys.len()).filter(|&i| i == keys.len() || keys[i].is_none()) {
        let mut reads: Vec<usize> = (start..end).collect();
        reads.sort_by_key(|&i| keys[i]);
        order.extend(reads);
        if end < keys.len() {
            order.push(end);
        }
        start = end + 1;
    }
    order
}

/// A read's place for [`batch_order`]: memory sources first (no disk), then
/// by file and offset.
fn place(request: &Request) -> (bool, usize, u64) {
    let file = request.options & MEMORY_SOURCE == 0;
    (file, if file { request.source as usize } else { 0 }, if file { request.offset } else { 0 })
}

/// `commands` (with their sequence numbers) in [`batch_order`].
fn sorted_batch(commands: Vec<(u64, Command)>) -> Vec<(u64, Command)> {
    let keys: Vec<Option<(bool, usize, u64)>> = commands
        .iter()
        .map(|(_, c)| match c {
            Command::Read(read) => Some(place(&read.request)),
            Command::Status(_) | Command::Signal(_) => None,
        })
        .collect();
    let order = batch_order(&keys);
    let mut slots: Vec<Option<(u64, Command)>> = commands.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

/// How many reads of bulk batches run at once (`VICTORY_DSTORAGE_BULK_DEPTH`,
/// default 8; 0: no limit, and lanes picked by bytes started, as before
/// 2026-11-28). The title creates all its queues alike (17, priority 2,
/// capacity 4,159, one status entry each), so its priorities say nothing of
/// what a load waits for. A batch is waited for whole, so a small one (a
/// weapon, a model a scene needs now) ends soonest when it starts first and
/// finds the disk's queue short: on a hard disk a read waits for those ahead
/// of it (32 at once made a read 56.6 ms in the median 5 s window and 123 ms
/// at p90, against 21.7 ms with 12). So small batches start before bulk
/// ones, and bulk reads hold at most this many threads; the rest stay free
/// for small batches, also with `VICTORY_DSTORAGE_DEPTH=0`.
fn bulk_depth() -> usize {
    static DEPTH: OnceLock<usize> = OnceLock::new();
    *DEPTH.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_BULK_DEPTH")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(8)
    })
}

/// Whether bulk reads start in one sweep over the disk (an elevator,
/// C-SCAN) and a start takes the waiting neighbours of every queue
/// (`VICTORY_DSTORAGE_ELEVATOR`, default 1; 0: bulk queues by turns, each
/// its batch in order, and only a queue's own next reads merged, as before
/// 2026-11-29). While a scene streams in the title keeps thousands of reads
/// waiting on its 16 streaming queues (a bulk batch of 100 to 550 reads on
/// each), and a hard disk serves about 130 to 210 host reads a second at 6
/// to 12 MB/s, whatever the threads (32 in flight gave no more than 12): a
/// request's time is almost all waiting for its start (request_ms
/// 4690/7077/7215 against to_start_ms 4690/7077/7210 in one 5 s window).
/// Taken by turns, the reads in flight lie in up to 16 batches anywhere in
/// the package; in a sweep they are the next ones by file and offset, so
/// each seek is short, and a neighbour of another queue's batch is read in
/// the same host read. Small batches still start first, but the sweep goes
/// before them once it started nothing for [`STALE`]; a read in the sweep
/// waits at most about one round of it.
fn elevator() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_DSTORAGE_ELEVATOR").map_or(true, |v| v.trim() != "0"))
}

/// A batch of more reads than this is bulk (`VICTORY_DSTORAGE_BULK_READS`,
/// default 64).
fn bulk_reads() -> usize {
    static READS: OnceLock<usize> = OnceLock::new();
    *READS.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_BULK_READS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(64)
    })
}

/// Requests of one file next to each other in a lane, at most this many
/// bytes from the first's offset to the last one's end, are read in one host
/// read (`VICTORY_DSTORAGE_MERGE_KB`, default 1024; 0: each on its own, as
/// before 2026-11-28, and the latency lines count what could have joined).
/// The title's batches are about 45 reads (16 queues of 40 to 52 reads a
/// batch over runs of 15 to 26 minutes), sorted by file and offset they lie
/// in order, and on a hard disk each read is a seek (10 to 15 ms) while the
/// bytes between two near ones cost about 0.4 ms per 64 KiB; under host
/// memory pressure the disk's reads are also the only ones left. The
/// requests of a merged read are done one after the other on one worker.
fn merge_span() -> u64 {
    static SPAN: OnceLock<u64> = OnceLock::new();
    *SPAN.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_MERGE_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(1024)
            .min(16 * 1024)
            << 10
    })
}

/// The most bytes between two merged requests that are read with them
/// (`VICTORY_DSTORAGE_MERGE_GAP_KB`, default 64; 0: touching ones only).
fn merge_gap() -> u64 {
    static GAP: OnceLock<u64> = OnceLock::new();
    *GAP.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_MERGE_GAP_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(64)
            .min(4096)
            << 10
    })
}

/// The most requests in one merged read.
const MERGE_MOST: usize = 64;

/// A lane that started nothing for this long goes first, so bulk batches
/// are never starved by a stream of small ones.
const STALE: std::time::Duration = std::time::Duration::from_millis(500);

/// A lane's order in [`Lanes::pick`]: stale lanes, then small batches by
/// bytes waiting, then bulk ones by bytes started (`clock`); then by
/// sequence.
type LaneRank = (u8, u64, u64);

fn lane_rank(stale: bool, bulk: bool, waiting_bytes: u64, clock: u64, seq: u64) -> LaneRank {
    match (stale, bulk) {
        (true, _) => (0, waiting_bytes, seq),
        (false, false) => (1, waiting_bytes, seq),
        (false, true) => (2, clock, seq),
    }
}

/// Bytes a read moves: what it reads, or what it writes from memory.
fn read_bytes(request: &Request) -> u64 {
    u64::from(request.source_size.max(request.destination_size)).max(1)
}

/// The latency lines (`VICTORY_DSTORAGE_LATENCY_LOG`, default 1; 0: none):
/// every 5 s with requests done, per priority class, how long requests took
/// from the title's submit to done and to their start, and how long batches
/// (a status entry's reads) took from submit to the entry written, small and
/// bulk apart (p50, p95, max ms); every 30 s a line per queue with batches.
fn latency_log() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_DSTORAGE_LATENCY_LOG").map_or(true, |v| v.trim() != "0"))
}

/// Samples kept per kind between two lines; past it new ones are left out.
const MOST_SAMPLES: usize = 200_000;

fn millis(d: std::time::Duration) -> u32 {
    d.as_millis().min(u128::from(u32::MAX)) as u32
}

/// p50, p95 and the largest of `v` (sorted here); zeros when empty.
fn percentiles(v: &mut [u32]) -> (u32, u32, u32) {
    if v.is_empty() {
        return (0, 0, 0);
    }
    v.sort_unstable();
    let at = |q: usize| v[((v.len() - 1) * q).div_ceil(100)];
    (at(50), at(95), v[v.len() - 1])
}

/// Latency samples since the last line ([`latency_log`]), by class.
#[derive(Default)]
struct Latency {
    requests: [Vec<u32>; 3],
    waiting: [Vec<u32>; 3],
    small: [Vec<u32>; 3],
    bulk: [Vec<u32>; 3],
    since: Option<std::time::Instant>,
    /// Per queue since the last queue lines: batches, reads, their ms in
    /// all and the longest.
    queues: BTreeMap<u64, (u64, u64, u64, u32)>,
    queues_since: Option<std::time::Instant>,
}

impl Lanes {
    /// The latency lines, when they are due ([`latency_log`]).
    fn report_latency(&mut self) {
        let since = *self.latency.since.get_or_insert_with(std::time::Instant::now);
        if since.elapsed().as_secs() < 5 {
            return;
        }
        let bulk_reads = bulk_reads();
        for (&id, lane) in &mut self.lanes {
            let class = lane.class;
            for (ms, reads) in lane.written.drain(..) {
                let into = if reads as usize > bulk_reads { &mut self.latency.bulk } else { &mut self.latency.small };
                if into[class].len() < MOST_SAMPLES {
                    into[class].push(ms);
                }
                let q = self.latency.queues.entry(id).or_default();
                q.0 += 1;
                q.1 += u64::from(reads);
                q.2 += u64::from(ms);
                q.3 = q.3.max(ms);
            }
        }
        let held = std::mem::take(&mut self.held_bulk);
        let swept = std::mem::take(&mut self.swept);
        let sweep_rounds = std::mem::take(&mut self.sweep_rounds);
        let sweep_waiting = self.waiting.len();
        if wanted() {
            let p = &mut self.promotion;
            let (wanted_done, other_done) = (p.request_ms.len(), p.other_request_ms.len());
            let (r50, r95, rmax) = percentiles(&mut p.request_ms);
            let (w50, w95, wmax) = percentiles(&mut p.to_start_ms);
            let (o50, o95, omax) = percentiles(&mut p.other_request_ms);
            let (s50, s95, smax) = percentiles(&mut p.other_to_start_ms);
            let (addresses, physical) = p.set.as_ref().map_or((0, 0), |s| s.ranges());
            tracing::info!(
                promoted_starts = std::mem::take(&mut p.picks),
                wanted_requests_started = std::mem::take(&mut p.reads),
                wanted_done,
                wanted_request_ms = format_args!("{r50}/{r95}/{rmax}"),
                wanted_to_start_ms = format_args!("{w50}/{w95}/{wmax}"),
                other_bulk_done = other_done,
                other_bulk_request_ms = format_args!("{o50}/{o95}/{omax}"),
                other_bulk_to_start_ms = format_args!("{s50}/{s95}/{smax}"),
                wanted_waiting = p.waiting.len(),
                sweep_waiting,
                found_at_submit = std::mem::take(&mut p.at_submit),
                new_sets = std::mem::take(&mut p.rescans),
                set_textures = p.set.as_ref().map_or(0, |s| s.textures),
                set_mapped = p.set.as_ref().map_or(0, |s| s.mapped),
                set_address_ranges = addresses,
                set_physical_ranges = physical,
                "dstorage: bulk reads for textures drawn now, p50/p95/max against the other bulk reads, in the last {:.1} s (VICTORY_DSTORAGE_WANTED, VICTORY_DSTORAGE_WANTED_RUN)",
                since.elapsed().as_secs_f64()
            );
            for v in [&mut p.request_ms, &mut p.to_start_ms, &mut p.other_request_ms, &mut p.other_to_start_ms] {
                v.clear();
            }
        }
        let l = &mut self.latency;
        for class in 0..3 {
            if l.requests[class].is_empty() && l.small[class].is_empty() && l.bulk[class].is_empty() {
                continue;
            }
            let requests = l.requests[class].len();
            let small_batches = l.small[class].len();
            let bulk_batches = l.bulk[class].len();
            let (r50, r95, rmax) = percentiles(&mut l.requests[class]);
            let (w50, w95, wmax) = percentiles(&mut l.waiting[class]);
            let (s50, s95, smax) = percentiles(&mut l.small[class]);
            let (b50, b95, bmax) = percentiles(&mut l.bulk[class]);
            tracing::info!(
                priority = class as i32 - 1,
                requests,
                request_ms = format_args!("{r50}/{r95}/{rmax}"),
                to_start_ms = format_args!("{w50}/{w95}/{wmax}"),
                small_batches,
                small_batch_ms = format_args!("{s50}/{s95}/{smax}"),
                bulk_batches,
                bulk_batch_ms = format_args!("{b50}/{b95}/{bmax}"),
                bulk_running = self.bulk_running,
                bulk_held = held,
                swept,
                sweep_rounds,
                sweep_waiting,
                "dstorage: latency in the last {:.1} s, p50/p95/max (priority -1 low .. 1 high and real-time; VICTORY_DSTORAGE_BULK_DEPTH, VICTORY_DSTORAGE_BULK_READS, VICTORY_DSTORAGE_ELEVATOR)",
                since.elapsed().as_secs_f64()
            );
        }
        for v in l.requests.iter_mut().chain(&mut l.waiting).chain(&mut l.small).chain(&mut l.bulk) {
            v.clear();
        }
        l.since = None;
        let queues_since = *l.queues_since.get_or_insert_with(std::time::Instant::now);
        if queues_since.elapsed().as_secs() >= 30 {
            let m = std::mem::take(&mut self.merge);
            tracing::info!(
                merged_reads = m.groups,
                requests_in_them = m.reads,
                mb = format_args!("{:.1}", m.bytes as f64 / 1e6),
                gap_mb = format_args!("{:.1}", m.gap as f64 / 1e6),
                could_merge_with_it_off = m.could,
                from_other_queues = m.other_queues,
                unpacked_with_helpers_since_start = HELPED.load(Ordering::Relaxed),
                span_kb = merge_span() >> 10,
                gap_kb = merge_gap() >> 10,
                "dstorage: requests read together in the last {:.0} s (VICTORY_DSTORAGE_MERGE_KB, VICTORY_DSTORAGE_MERGE_GAP_KB)",
                queues_since.elapsed().as_secs_f64()
            );
            for (queue, (batches, reads, ms, longest)) in std::mem::take(&mut l.queues) {
                tracing::info!(
                    queue,
                    batches,
                    reads_per_batch = format_args!("{:.1}", reads as f64 / batches.max(1) as f64),
                    batch_ms_mean = format_args!("{:.0}", ms as f64 / batches.max(1) as f64),
                    batch_ms_max = longest,
                    "dstorage: a queue's batches in the last {:.0} s",
                    queues_since.elapsed().as_secs_f64()
                );
            }
            l.queues_since = None;
        }
    }
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The walls trace (`VICTORY_WALLS_TRACE`): 0 or unset: off; 1: a line for
/// every read request that fails, with its file; 2: for every request (the
/// list of a launch's reads, by file and offset, is what a launch with the
/// first room's walls and one without are compared by).
fn walls_trace() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_WALLS_TRACE").ok().and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(0)
    })
}

/// The files opened, by the address of our file object, with their paths
/// (for the walls trace: a request names its file by that address).
static WALLS_FILES: Mutex<Vec<(usize, String)>> = Mutex::new(Vec::new());

/// The walls trace's line for a request that is done.
fn walls_request(request: &Request, result: &Result<(), HRESULT>, started: std::time::Instant) {
    let level = walls_trace();
    if level == 0 || (level == 1 && result.is_ok()) {
        return;
    }
    let file = if request.options & MEMORY_SOURCE != 0 {
        "memory".to_string()
    } else {
        let files = WALLS_FILES.lock().unwrap_or_else(|e| e.into_inner());
        let source = request.source as usize;
        files.iter().find(|f| f.0 == source).map_or_else(|| "?".to_string(), |f| f.1.clone())
    };
    let hr = match result {
        Ok(()) => 0,
        Err(hr) => *hr as u32,
    };
    tracing::info!(
        file,
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        to_pages = request.options & PAGE_DESTINATION != 0,
        options = format_args!("{:#x}", request.options),
        ms = started.elapsed().as_millis() as u64,
        ok = result.is_ok(),
        hr = format_args!("{hr:#010x}"),
        "walls trace: a read request is done"
    );
}

/// The streaming log (`VICTORY_DSTORAGE_LOG=<file>`): a line for every
/// request (`R`: queue, number, file, offset, source bytes, destination
/// bytes, options, when enqueued, submitted, started, done, result), every
/// status entry written (`S`: array, number, when enqueued, when written),
/// the title's first look at it after (`P`: array, when written, when
/// seen), every file opened (`F`), and each second what the title's mapping
/// calls cost (`M`, `xmem::map_costs`). Times are milliseconds since the
/// Unix epoch.
pub(crate) mod stream_log {
    use super::*;
    use std::io::Write;

    type Log = Mutex<std::io::BufWriter<std::fs::File>>;

    fn log() -> Option<&'static Log> {
        static LOG: OnceLock<Option<Log>> = OnceLock::new();
        LOG.get_or_init(|| {
            let path = std::env::var_os("VICTORY_DSTORAGE_LOG")?;
            let file = std::fs::File::create(&path).ok()?;
            std::thread::spawn(|| {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    if let Some(costs) = super::super::xmem::map_costs() {
                        line(format_args!("M\t{}\t{costs}", now()));
                    }
                    if let Some(log) = log() {
                        let _ = log.lock().unwrap_or_else(|e| e.into_inner()).flush();
                    }
                }
            });
            Some(Mutex::new(std::io::BufWriter::with_capacity(1 << 20, file)))
        })
        .as_ref()
    }

    pub(crate) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_LOG").is_some())
    }

    /// Milliseconds since the Unix epoch.
    pub(super) fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |t| t.as_millis() as u64)
    }

    pub(super) fn line(text: std::fmt::Arguments) {
        if let Some(log) = log() {
            let _ = writeln!(log.lock().unwrap_or_else(|e| e.into_inner()), "{text}");
        }
    }

    pub(super) fn request(job: &Job, started: std::time::Instant, result: &Result<(), HRESULT>) {
        if !on() {
            return;
        }
        let now = now();
        let ago = |t: Option<std::time::Instant>| now - t.map_or(0, |t| t.elapsed().as_millis() as u64);
        let r = &job.request;
        line(format_args!(
            "R\t{}\t{}\t{:x}\t{}\t{}\t{}\t{:x}\t{}\t{}\t{}\t{now}\t{:x}",
            job.lane,
            job.seq,
            r.source as usize,
            r.offset,
            r.source_size,
            r.destination_size,
            r.options,
            ago(job.note.enqueued),
            ago(job.note.submitted),
            ago(Some(started)),
            result.err().unwrap_or(0)
        ));
    }
}

/// A worker: runs the next read of the most deserving queue.
fn work(scheduler: &'static Scheduler) {
    let mut lanes = scheduler.lock();
    loop {
        let Some(job) = lanes.start() else {
            lanes = scheduler.work.wait(lanes).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        drop(lanes);
        let started = std::time::Instant::now();
        let traced = Traced::start(&job);
        let reading = victory_gpu::timeline::span("streaming: a request");
        let (result, others) = if job.with.is_empty() {
            (execute(&job.request), Vec::new())
        } else {
            execute_merged(&job)
        };
        reading.end();
        walls_request(&job.request, &result, started);
        stream_log::request(&job, started, &result);
        for (member, result) in job.with.iter().zip(&others) {
            walls_request(&member.request, result, started);
            stream_log::request(member, started, result);
        }
        if let Some(traced) = traced {
            traced.end(&job, &result);
        }
        lanes = scheduler.lock();
        lanes.finish(&job, result);
        lanes.count(&job, started);
        for (member, result) in job.with.iter().zip(others) {
            lanes.finish(member, result);
            lanes.count(member, started);
        }
        if std::mem::take(&mut lanes.starved) {
            scheduler.work.notify_all();
        }
        scheduler.finished.notify_all();
    }
}

impl Lanes {
    /// Counts a finished request; every 5 s a debug line sums them up.
    fn count(&mut self, job: &Job, started: std::time::Instant) {
        if latency_log() {
            self.report_latency();
        }
        let (requests, bytes, busy) = &mut self.done;
        *requests += 1;
        *bytes += u64::from(job.request.destination_size);
        *busy += started.elapsed();
        if job.request.options & BCPACK != 0 {
            self.bcpack.0 += u64::from(job.request.destination_size);
            self.bcpack.1 += started.elapsed();
        }
        let since = *self.since.get_or_insert(started);
        let elapsed = since.elapsed();
        if elapsed.as_secs() >= 5 {
            let waiting: usize = self.lanes.values().map(|l| l.reads.len()).sum();
            let reading = READING.swap(0, Ordering::Relaxed) as f64 / 1e9;
            tracing::debug!(
                requests = *requests,
                mb_per_s = format_args!("{:.1}", *bytes as f64 / elapsed.as_secs_f64() / 1e6),
                busy_workers = format_args!("{:.2}", busy.as_secs_f64() / elapsed.as_secs_f64()),
                reading_workers = format_args!("{:.2}", reading / elapsed.as_secs_f64()),
                staging_waits = std::mem::take(&mut self.refused),
                bcpack_mb = self.bcpack.0 / 1_000_000,
                bcpack_workers = format_args!("{:.2}", self.bcpack.1.as_secs_f64() / elapsed.as_secs_f64()),
                waiting,
                "dstorage: last {:.1} s",
                elapsed.as_secs_f64()
            );
            self.done = Default::default();
            self.bcpack = Default::default();
            self.since = None;
        }
    }

    /// Starts the next read ([`Lanes::pick`]) if the staging buffer has room
    /// for it (or nothing else holds any), with the neighbours one host read
    /// takes with it ([`merge_span`]).
    fn start(&mut self) -> Option<Job> {
        self.refresh_wanted();
        let pick = self.pick()?;
        let &(_, Read { request, .. }) = self.lanes.get(&pick.lane)?.reads.get(pick.order)?;
        let staging = staging_bytes(&request);
        if self.staged > 0 && self.staged + staging > self.staging {
            self.starved = true;
            self.refused += 1;
            return None;
        }
        let mut job = self.take(pick.lane, pick.order)?;
        let (span, gap) = (merge_span(), merge_gap());
        if elevator() {
            let Some(leader) = place_of(&request, job.seq) else {
                return Some(job);
            };
            // Its neighbours in the file, of every queue.
            let len = u64::from(request.source_size);
            let (with, could) = neighbours(&self.waiting, leader, len, span, gap, MERGE_MOST - 1, |w| w.len);
            self.merge.could += u64::from(could);
            let first = request.offset;
            let mut end = first + len;
            for place in with {
                let Some(&w) = self.waiting.get(&place) else {
                    break;
                };
                let Some(member) = self.take(w.lane, w.order) else {
                    break;
                };
                self.merge.gap += place.1.saturating_sub(end);
                end = end.max(place.1 + w.len);
                self.merge.other_queues += u64::from(member.lane != job.lane);
                job.with.push(member);
            }
            if !job.with.is_empty() {
                self.merge.groups += 1;
                self.merge.reads += job.with.len() as u64 + 1;
                self.merge.bytes += end - first;
            }
            if pick.swept {
                self.sweep_turn = Some(std::time::Instant::now());
                if pick.wanted {
                    self.promotion.picks += 1;
                    self.promotion.streak += 1;
                    self.promotion.head = (leader.0, end);
                } else {
                    self.promotion.streak = 0;
                    self.swept += 1;
                    self.sweep_rounds += u64::from(pick.round);
                    self.head = (leader.0, end);
                }
            }
            return Some(job);
        }
        // Its neighbours in the file, next in the lane (a sorted batch puts
        // them there): read with it in one host read ([`merge_span`]).
        if request.options & MEMORY_SOURCE == 0 && !request.source.is_null() {
            let first = request.offset;
            let mut end = first + u64::from(request.source_size);
            while job.with.len() + 1 < MERGE_MOST {
                let Some((order, &(_, Read { request: next, .. }))) = self.lanes.get(&pick.lane)?.reads.front_entry() else {
                    break;
                };
                let next_end = next.offset + u64::from(next.source_size);
                let near = next.options & MEMORY_SOURCE == 0
                    && next.source == request.source
                    && next.offset >= first
                    && next.offset <= end + gap
                    && next_end.max(end) - first <= if span == 0 { 1 << 20 } else { span };
                if !near {
                    break;
                }
                if span == 0 {
                    // Off: only counted, to show what merging would join.
                    self.merge.could += 1;
                    break;
                }
                self.merge.gap += next.offset.saturating_sub(end);
                end = end.max(next_end);
                let member = self.take(pick.lane, order)?;
                job.with.push(member);
            }
            if !job.with.is_empty() {
                self.merge.groups += 1;
                self.merge.reads += job.with.len() as u64 + 1;
                self.merge.bytes += end - first;
            }
        }
        Some(job)
    }

    /// Takes read `order` of lane `id` to run, with its bookkeeping.
    fn take(&mut self, id: u64, order: u64) -> Option<Job> {
        let class = self.lanes.get(&id)?.class;
        let lane = self.lanes.get_mut(&id)?;
        let (seq, Read { request, mut note }) = lane.reads.remove(order)?;
        if let Some(place) = place_of(&request, seq) {
            self.waiting.remove(&place);
            note.wanted = self.promotion.waiting.remove(&place).is_some();
        }
        let staging = staging_bytes(&request);
        lane.running.insert(seq);
        lane.waiting_bytes = lane.waiting_bytes.saturating_sub(read_bytes(&request));
        lane.last_start = Some(std::time::Instant::now());
        if note.bulk {
            self.bulk_running += 1;
        }
        if let Some(submitted) = note.submitted
            && self.latency.waiting[class].len() < MOST_SAMPLES
        {
            self.latency.waiting[class].push(millis(submitted.elapsed()));
        }
        if note.bulk
            && let Some(submitted) = note.submitted
        {
            let p = &mut self.promotion;
            p.reads += u64::from(note.wanted);
            let into = if note.wanted { &mut p.to_start_ms } else { &mut p.other_to_start_ms };
            if into.len() < MOST_SAMPLES {
                into.push(millis(submitted.elapsed()));
            }
        }
        self.staged += staging;
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            note,
            staging,
            with: Vec::new(),
        })
    }

    /// The read that starts next. By priority class first (weighted round
    /// robin, as before); inside a class, with [`bulk_depth`] on, lanes
    /// that started nothing for [`STALE`] first, then small batches by the
    /// fewest bytes waiting, then bulk ones by the fewest bytes started
    /// (round robin, as before); a bulk read only while fewer than
    /// `bulk_depth` run. With [`elevator`] on, bulk reads of files come
    /// from the sweep instead, after small batches (before them once the
    /// sweep started nothing for [`STALE`]). Both off: the lane that started the fewest bytes, as
    /// before 2026-11-28.
    fn pick(&mut self) -> Option<Pick> {
        let busy = || self.lanes.iter().filter(|(_, l)| !l.reads.is_empty());
        let most = bulk_depth();
        let sweeping = elevator();
        if most == 0 && !sweeping {
            let (_, class) = busy().map(|(_, l)| (self.clock[l.class], l.class)).min()?;
            let (_, _, id, order) = busy()
                .filter(|(_, l)| l.class == class)
                .filter_map(|(&id, l)| {
                    let (order, &(seq, _)) = l.reads.front_entry()?;
                    Some((l.clock, seq, id, order))
                })
                .min()?;
            return Some(Pick { lane: id, order, swept: false, round: false, wanted: false });
        }
        let mut classes: Vec<(u64, usize)> = busy().map(|(_, l)| (self.clock[l.class], l.class)).collect();
        classes.sort_unstable();
        classes.dedup_by_key(|c| c.1);
        let bulk_full = most != 0 && self.bulk_running >= most;
        let mut held = false;
        let sweep_stale = self.sweep_turn.is_some_and(|t| t.elapsed() >= STALE);
        for (_, class) in classes {
            let mut lanes: Vec<(LaneRank, u64, u64, bool)> = busy()
                .filter(|(_, l)| l.class == class)
                .filter_map(|(&id, l)| {
                    let (order, &(seq, read)) = l.reads.front_entry()?;
                    let stale = l.last_start.is_some_and(|t| t.elapsed() >= STALE);
                    if sweeping && read.note.bulk && place_of(&read.request, seq).is_some() {
                        return None; // the sweep's
                    }
                    let rank = lane_rank(stale, read.note.bulk, l.waiting_bytes, l.clock, seq);
                    Some((rank, id, order, read.note.bulk))
                })
                .collect();
            // What is drawn now waits for some, which go first ([`wanted`]).
            let sweep = |lanes: &Lanes| {
                lanes.wanted_pick(class).or_else(|| {
                    sweep_next(&lanes.waiting, lanes.head, |w| w.class == class).map(|(place, round)| {
                        let w = lanes.waiting[&place];
                        Pick { lane: w.lane, order: w.order, swept: true, round, wanted: false }
                    })
                })
            };
            if sweeping && sweep_stale && !bulk_full
                && let Some(pick) = sweep(self)
            {
                return Some(pick);
            }
            lanes.sort_unstable();
            for (_, id, order, bulk) in lanes {
                if bulk && bulk_full {
                    held = true;
                    continue;
                }
                return Some(Pick { lane: id, order, swept: false, round: false, wanted: false });
            }
            if sweeping {
                if bulk_full {
                    held |= !self.waiting.is_empty();
                } else if let Some(pick) = sweep(self) {
                    return Some(pick);
                }
            }
        }
        if held {
            // Started again when a bulk read finishes (`work`).
            self.starved = true;
            self.held_bulk += 1;
        }
        None
    }

    /// The next of the reads the set wants ([`wanted`]) of `class`, in
    /// their own sweep, if one goes now ([`wanted_goes`]).
    fn wanted_pick(&self, class: usize) -> Option<Pick> {
        let p = &self.promotion;
        let others = self.waiting.len() > p.waiting.len();
        if !wanted_goes(p.streak, wanted_run(), !p.waiting.is_empty(), others) {
            return None;
        }
        let (place, _) = sweep_next(&p.waiting, p.head, |&c| c == class)?;
        let w = self.waiting.get(&place)?;
        Some(Pick { lane: w.lane, order: w.order, swept: true, round: false, wanted: true })
    }

    /// Takes the GPU side's set if it has a new one ([`wanted`]).
    fn refresh_wanted(&mut self) {
        if !wanted() || victory_gpu::wanted::generation() == self.promotion.generation {
            return;
        }
        // (Its lock busy for a moment: at the next start.)
        if let Some((generation, set)) = victory_gpu::wanted::current() {
            self.set_wanted(generation, Some(set));
        }
    }

    /// Uses `set` from now on: the waiting bulk reads it wants are found
    /// again.
    fn set_wanted(&mut self, generation: u64, set: Option<std::sync::Arc<Wanted>>) {
        let Lanes { lanes, waiting, promotion, .. } = self;
        promotion.generation = generation;
        promotion.set = set;
        promotion.waiting.clear();
        promotion.rescans += 1;
        let Some(set) = promotion.set.as_deref().filter(|s| !s.is_empty()) else {
            return;
        };
        for (&place, w) in waiting.iter() {
            let Some((_, read)) = lanes.get(&w.lane).and_then(|l| l.reads.get(w.order)) else {
                continue;
            };
            if read.note.bulk && read.note.dest.wanted_by(set) {
                promotion.waiting.insert(place, w.class);
            }
        }
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        OUTSTANDING.fetch_sub(1, Ordering::Relaxed);
        if job.note.bulk {
            self.bulk_running = self.bulk_running.saturating_sub(1);
        }
        if let Some(class) = self.lanes.get(&job.lane).map(|l| l.class)
            && let Some(submitted) = job.note.submitted
            && self.latency.requests[class].len() < MOST_SAMPLES
        {
            self.latency.requests[class].push(millis(submitted.elapsed()));
        }
        if job.note.bulk
            && let Some(submitted) = job.note.submitted
        {
            let p = &mut self.promotion;
            let into = if job.note.wanted { &mut p.request_ms } else { &mut p.other_request_ms };
            if into.len() < MOST_SAMPLES {
                into.push(millis(submitted.elapsed()));
            }
        }
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            lane.running.remove(&job.seq);
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
                lane.failed(hr);
            }
            lane.flush();
        }
    }

    /// Moves a queue's enqueued commands to the workers; `early` when the
    /// title has not asked for it ([`queue`]).
    fn submit(&mut self, id: u64, early: bool) {
        self.submit_with(id, early, &[]);
    }

    /// [`Lanes::submit`], with where the batch's reads into pages write
    /// ([`page_dest`], looked up before the lock: `dests`, in the order of
    /// those reads, each with its request; a request that is not the one
    /// expected there gets none).
    fn submit_with(&mut self, id: u64, early: bool, dests: &[(Request, Dest)]) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        trace_batch(id, &lane.unsubmitted, early);
        // Numbered in the title's order (a status reports the first failure
        // in it); started in place order when sorted ([`sort_reads`]), which
        // never moves a read past a status entry, so the front read is still
        // in the earliest segment with reads waiting ([`Lane::flush`]).
        let mut commands: Vec<(u64, Command)> = std::mem::take(&mut lane.unsubmitted)
            .into_iter()
            .map(|command| {
                let seq = self.next_seq;
                self.next_seq += 1;
                (seq, command)
            })
            .collect();
        // A batch: the reads up to a status entry. One of more than
        // `VICTORY_DSTORAGE_BULK_READS` reads is bulk ([`bulk_depth`]).
        let now = std::time::Instant::now();
        let mut segment_start = 0;
        for end in 0..=commands.len() {
            if end < commands.len() && matches!(commands[end].1, Command::Read(_)) {
                continue;
            }
            let reads = (end - segment_start) as u32;
            let bytes: u64 = commands[segment_start..end]
                .iter()
                .map(|(_, c)| match c {
                    Command::Read(read) => read_bytes(&read.request),
                    Command::Status(_) | Command::Signal(_) => 0,
                })
                .sum();
            let bulk = reads as usize > bulk_reads();
            for (_, command) in &mut commands[segment_start..end] {
                if let Command::Read(read) = command {
                    read.note.bulk = bulk;
                }
            }
            if end < commands.len() {
                lane.batches.insert(commands[end].0, (now, reads, bytes));
            }
            segment_start = end + 1;
        }
        let promoting = wanted();
        if promoting {
            let mut dests = dests.iter();
            for (_, command) in &mut commands {
                let Command::Read(read) = command else { continue };
                let r = &read.request;
                read.note.dest = if r.options & PAGE_DESTINATION == 0 {
                    Dest::of_address(r)
                } else {
                    dests
                        .next()
                        .filter(|(d, _)| (d.destination, d.page_offset, d.source, d.offset) == (r.destination, r.page_offset, r.source, r.offset))
                        .map_or_else(Dest::default, |&(_, dest)| dest)
                };
            }
        }
        if sort_reads() {
            commands = sorted_batch(commands);
        }
        let set = self.promotion.set.clone().filter(|s| promoting && !s.is_empty());
        for (seq, command) in commands {
            match command {
                Command::Read(mut read) => {
                    read.note.submitted(&read.request, early);
                    lane.waiting_bytes += read_bytes(&read.request);
                    OUTSTANDING.fetch_add(1, Ordering::Relaxed);
                    let place = place_of(&read.request, seq);
                    let len = u64::from(read.request.source_size);
                    let order = lane.reads.push_back((seq, read));
                    if let Some(place) = place.filter(|_| elevator()) {
                        if self.waiting.is_empty() {
                            self.sweep_turn = Some(std::time::Instant::now());
                        }
                        self.waiting.insert(place, Waiter { lane: id, order, class, len });
                        let (bulk, dest) = (read.note.bulk, read.note.dest);
                        if bulk && set.as_deref().is_some_and(|s| dest.wanted_by(s)) {
                            self.promotion.waiting.insert(place, class);
                            self.promotion.at_submit += 1;
                        }
                    }
                }
                Command::Status(status) => lane.statuses.push_back((seq, Notice::Status(status))),
                Command::Signal(signal) => lane.statuses.push_back((seq, Notice::Signal(signal))),
            }
        }
        lane.flush();
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            class: priority.clamp(-1, 1).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            errors: 0,
            first_error: S_OK,
            error_event: 0,
            unsubmitted: Vec::new(),
            reads: Waiting::default(),
            statuses: VecDeque::new(),
            running: BTreeSet::new(),
            failures: BTreeMap::new(),
            closed: false,
            waiting_bytes: 0,
            last_start: None,
            batches: HashMap::new(),
            written: Vec::new(),
        }
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some(&(seq, _)) = self.statuses.front() {
            let waiting = self.reads.front().map(|r| r.0);
            if waiting.into_iter().chain(self.running.first().copied()).any(|s| s < seq) {
                return;
            }
            let Some((_, notice)) = self.statuses.pop_front() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            if let Some((submitted, reads, _)) = self.batches.remove(&seq)
                && self.written.len() < MOST_SAMPLES
            {
                self.written.push((millis(submitted.elapsed()), reads));
            }
            let status = match notice {
                Notice::Status(status) => status,
                // A fence closes the failure window too: a status entry
                // reports failures since the "previous status entry or
                // fence" (`IDStorageStatusArrayX::GetHResult`).
                Notice::Signal(signal) => {
                    signal_later(signal);
                    continue;
                }
            };
            if stream_log::on() {
                let at = stream_log::now();
                stream_log::line(format_args!("S\t{:x}\t{seq}\t{}\t{at}", status.array as usize, status.enqueued));
                status.written().store(at, Ordering::Relaxed);
            }
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
        }
    }

    /// A request failed: counted for the error record, and the error event
    /// is set.
    fn failed(&mut self, hr: HRESULT) {
        if self.errors == 0 {
            self.first_error = hr;
        }
        self.errors = self.errors.saturating_add(1);
        if self.error_event != 0 {
            // SAFETY: our event, open while the lane is.
            unsafe { windows_sys::Win32::System::Threading::SetEvent(self.error_event as *mut c_void) };
        }
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        if self.error_event != 0 {
            // SAFETY: our event; the queue is gone.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.error_event as *mut c_void) };
        }
    }
}

/// Fences are signalled on a thread of ours, in the order their turns come,
/// not under the scheduler's lock: a signal runs what GPU queues held behind
/// the fence.
fn signal_later(signal: Signal) {
    static LINE: OnceLock<std::sync::mpsc::Sender<Signal>> = OnceLock::new();
    let line = LINE.get_or_init(|| {
        let (line, signals) = std::sync::mpsc::channel::<Signal>();
        let _ = std::thread::Builder::new()
            .name("dstorage signals".into())
            .spawn(move || {
                for signal in signals {
                    // ID3D12Fence::Signal; the reference goes with `signal`.
                    com::<extern "system" fn(usize, u64) -> HRESULT>(signal.fence, 0x50)(signal.fence, signal.value);
                }
            });
        line
    });
    // Without the thread the signal is dropped, and its reference with it.
    let _ = line.send(signal);
}

/// Staging bytes a request holds while it runs: what it buffers between
/// the file and the destination. Raw reads go straight to their
/// destination, memory sources need none (as on the console).
fn staging_bytes(request: &Request) -> u64 {
    let buffered = request.options & (ZLIB | BCPACK | PAGE_DESTINATION) != 0;
    if buffered && request.options & MEMORY_SOURCE == 0 {
        u64::from(request.source_size)
    } else {
        0
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let all = &mut *lanes;
    let Some(lane) = all.lanes.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    lane.unsubmitted.clear();
    OUTSTANDING.fetch_sub(lane.reads.len(), Ordering::Relaxed);
    for &(seq, read) in lane.reads.values() {
        if let Some(place) = place_of(&read.request, seq) {
            all.waiting.remove(&place);
            all.promotion.waiting.remove(&place);
        }
    }
    lane.reads.clear();
    lane.waiting_bytes = 0;
    lane.batches.clear();
    lane.statuses.clear(); // releases their arrays
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers.
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

const PAGE: usize = 64 * 1024;

enum Command {
    Read(Read),
    Status(Status),
    Signal(Signal),
}

/// An enqueued request, and what the trace knows of it.
#[derive(Clone, Copy)]
struct Read {
    request: Request,
    note: Note,
}

/// The streaming trace (`VICTORY_DSTORAGE_TRACE`): 0 or unset: off; 1: a
/// line for every batch, and for every request whose page list, or whose
/// pages' mapping, changed when it should not have, or whose bytes another
/// running request writes too; 2: a line for every request.
fn trace() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_TRACE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    })
}

/// When a request was enqueued and submitted, and what its page list held
/// then (a hash; 0 without a list). Only filled in for the trace, but for
/// `early`.
#[derive(Clone, Copy, Default)]
struct Note {
    enqueued: Option<std::time::Instant>,
    at_enqueue: u64,
    submitted: Option<std::time::Instant>,
    at_submit: u64,
    /// Started before the title's submit.
    early: bool,
    /// Of a bulk batch ([`bulk_depth`]).
    bulk: bool,
    /// Where it writes, for [`wanted`]; and whether what is drawn now
    /// wanted it when it started.
    dest: Dest,
    wanted: bool,
}

impl Note {
    fn enqueued(request: &Request) -> Note {
        match trace() {
            0 if stream_log::on() => Note { enqueued: Some(std::time::Instant::now()), ..Note::default() },
            0 => Note::default(),
            _ => Note {
                enqueued: Some(std::time::Instant::now()),
                at_enqueue: list_hash(request),
                ..Note::default()
            },
        }
    }

    fn submitted(&mut self, request: &Request, early: bool) {
        self.early = early;
        // Always now: the latency lines time requests from here.
        self.submitted = Some(std::time::Instant::now());
        if trace() > 0 {
            self.at_submit = list_hash(request);
        }
    }
}

/// A hash of the page numbers a request's list holds now; 0 without one.
fn list_hash(request: &Request) -> u64 {
    list_of(request).map_or(0, |pages| {
        // FNV-1a; never 0.
        pages.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &p| (h ^ p as u64).wrapping_mul(0x100_0000_01b3)) | 1
    })
}

/// The page numbers a request's list holds now.
fn list_of(request: &Request) -> Option<Vec<usize>> {
    (request.options & PAGE_DESTINATION != 0 && !request.destination.is_null()).then(|| {
        let (offset, len) = Traced::bytes(request);
        read_list(request.destination.cast(), offset, len)
    })
}

/// The trace's line for a batch: how much of it goes to pages, and how many
/// of those lists the title filled in since it enqueued them (its protocol:
/// most of them; a batch started `early` runs on what they held before).
fn trace_batch(queue: u64, commands: &[Command], early: bool) {
    if trace() == 0 {
        return;
    }
    let reads = || {
        commands.iter().filter_map(|c| match c {
            Command::Read(read) => Some(read),
            Command::Status(_) | Command::Signal(_) => None,
        })
    };
    let (mut to_pages, mut filled, mut empty) = (0, 0, 0);
    for read in reads().filter(|r| r.request.options & PAGE_DESTINATION != 0) {
        to_pages += 1;
        filled += usize::from(list_hash(&read.request) != read.note.at_enqueue);
        empty += usize::from(list_of(&read.request).is_some_and(|l| l.contains(&0)));
    }
    tracing::info!(
        queue,
        early,
        commands = commands.len(),
        to_pages,
        lists_filled_since_enqueued = filled,
        lists_not_filled = empty,
        oldest_ms = reads().next().and_then(|r| r.note.enqueued).map_or(0, |t| t.elapsed().as_millis() as u64),
        "dstorage trace: a batch"
    );
}

/// The bytes of pages that running requests write, for the trace: by page
/// number, the request and its bytes in the page.
type Writers = HashMap<usize, Vec<(u64, usize, usize)>>;
static WRITERS: Mutex<Option<Writers>> = Mutex::new(None);

/// A running request in the trace.
struct Traced {
    pages: Vec<usize>,
    at_start: u64,
    shown: Vec<(usize, usize)>,
}

impl Traced {
    fn start(job: &Job) -> Option<Traced> {
        if trace() == 0 {
            return None;
        }
        let at_start = list_hash(&job.request);
        let pages = list_of(&job.request).unwrap_or_default();
        let (offset, len) = Traced::bytes(&job.request);
        {
            let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            let writers = writers.get_or_insert_with(Writers::new);
            for (i, &page) in pages.iter().enumerate().filter(|(_, p)| **p != 0) {
                let from = offset.max(i * PAGE) - i * PAGE;
                let to = (offset + len).min((i + 1) * PAGE) - i * PAGE;
                let others = writers.entry(page).or_default();
                for &(other, a, b) in others.iter().filter(|&&(_, a, b)| a < to && from < b) {
                    tracing::warn!(
                        page,
                        from,
                        to,
                        seq = job.seq,
                        other,
                        other_from = a,
                        other_to = b,
                        "dstorage trace: two running requests write the same bytes of a page"
                    );
                }
                others.push((job.seq, from, to));
            }
        }
        let shown = super::xmem::pages_shown(&pages, offset, len);
        Some(Traced { pages, at_start, shown })
    }

    /// Where in its first page a request's destination starts, and its size.
    fn bytes(request: &Request) -> (usize, usize) {
        ((request.page_offset & 0xffff) as usize, request.destination_size as usize)
    }

    fn end(self, job: &Job, result: &Result<(), HRESULT>) {
        let (offset, len) = Traced::bytes(&job.request);
        let at_end = list_hash(&job.request);
        let moved = super::xmem::pages_shown(&self.pages, offset, len) != self.shown;
        {
            let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            let writers = writers.get_or_insert_with(Writers::new);
            for page in &self.pages {
                if let Some(others) = writers.get_mut(page) {
                    others.retain(|w| w.0 != job.seq);
                    if others.is_empty() {
                        writers.remove(page);
                    }
                }
            }
        }
        let note = &job.note;
        // A request of the title's submit: its list is filled in by then,
        // and stays.
        let late = note.at_submit != self.at_start || self.at_start != at_end;
        if trace() < 2 && !late && !moved && !note.early && result.is_ok() {
            return;
        }
        let since = |t: Option<std::time::Instant>| t.map_or(0, |t| t.elapsed().as_millis() as u64);
        tracing::info!(
            seq = job.seq,
            queue = job.lane,
            early = note.early,
            list = format_args!("{:p}", job.request.destination),
            page_offset = job.request.page_offset,
            size = len,
            enqueued_ms_ago = since(note.enqueued),
            submitted_ms_ago = since(note.submitted),
            at_enqueue = format_args!("{:016x}", note.at_enqueue),
            at_submit = format_args!("{:016x}", note.at_submit),
            at_start = format_args!("{:016x}", self.at_start),
            at_end = format_args!("{at_end:016x}"),
            list_changed_late = late,
            mapping_changed = moved,
            first_page = self.pages.first().copied().unwrap_or(0),
            ok = result.is_ok(),
            "dstorage trace: a request"
        );
    }
}

/// What completes in queue order once every earlier read is done.
enum Notice {
    Status(Status),
    Signal(Signal),
}

/// A fence to signal (the title's `ID3D12Fence`), holding a reference on it.
struct Signal {
    fence: usize,
    value: u64,
}

impl Drop for Signal {
    fn drop(&mut self) {
        com::<extern "system" fn(usize) -> u32>(self.fence, 0x10)(self.fence);
    }
}

/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// For the log.
    enqueued: u64,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }

    fn written(&self) -> &AtomicU64 {
        // SAFETY: as above.
        &unsafe { &*self.array }.state.written[self.index as usize]
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let note = Note::enqueued(&request);
    queue(this, Command::Read(Read { request, note }));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    let enqueued = stream_log::now();
    queue(this, Command::Status(Status { array, index, enqueued }));
}

/// Whether a queue submits itself once half of it is enqueued
/// (`VICTORY_DSTORAGE_HALF=1`), as DirectStorage for the PC does and as ours
/// did. The title's batches (up to 4,095 requests, in queues of 4,159) hold
/// more than half now and then, and it maps the pages they go to and fills
/// in their page lists in its own submit, after it has enqueued them all
/// (image +0xe88f0: the batch's mapping list first, at +0xf2c470, which
/// writes the page lists at +0x55aa6a0; then the status entry; then our
/// submit). So 2,079 requests, three or four times a load, ran on lists of
/// page 0, or, worse, of the pages the addresses had shown before: their
/// data went into whatever those pages belonged to by then, and the pages it
/// was for stayed as they were.
fn half_submits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSTORAGE_HALF").is_some_and(|v| v == "1"))
}

/// Adds a command to the queue; blocks while the queue is full. A queue
/// that is full of commands nobody submitted submits itself, since nothing
/// else could make room.
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            return; // closed: dropped (a status releases its array)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        if !lane.unsubmitted.is_empty() && lane.reads.is_empty() && lane.running.is_empty() {
            tracing::warn!(
                queue = id,
                commands = lane.unsubmitted.len(),
                "dstorage: a queue full of commands that are not submitted submits itself"
            );
            lanes.submit(id, true);
            scheduler.work.notify_all();
            continue;
        }
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.unsubmitted.push(command);
    if half_submits() && lane.unsubmitted.len() >= (lane.capacity / 2).max(1) {
        lanes.submit(id, true);
        scheduler.work.notify_all();
    }
}

/// The title's submit, where its page lists become valid ([`half_submits`]):
/// the pages are mapped just before, also those under addresses without a
/// list (memory only the CPU sees).
extern "system" fn submit(this: QueueRef) {
    let _called = victory_gpu::timeline::span("the title's DirectStorage Submit");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    // Where its reads into pages write ([`wanted`]): their lists are filled
    // in now, and the pages are looked up without the scheduler's lock,
    // which the workers want.
    let dests: Vec<(Request, Dest)> = if wanted() {
        let requests: Vec<Request> = scheduler.lock().lanes.get(&id).map_or_else(Vec::new, |l| {
            l.unsubmitted
                .iter()
                .filter_map(|c| match c {
                    Command::Read(read) if read.request.options & PAGE_DESTINATION != 0 => Some(read.request),
                    _ => None,
                })
                .collect()
        });
        requests.into_iter().map(|r| (r, page_dest(&r))).collect()
    } else {
        Vec::new()
    };
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::debug!(commands = pending, "dstorage: submit");
    lanes.submit_with(id, false, &dests);
    scheduler.work.notify_all();
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// `EnqueueSignal`: the fence is signalled with `value` "when all requests
/// enqueued before the fence complete" ([`Notice`]).
extern "system" fn enqueue_signal(this: QueueRef, fence: *mut c_void, value: u64) {
    if fence.is_null() {
        return;
    }
    let fence = fence as usize;
    com::<extern "system" fn(usize) -> u32>(fence, 0x08)(fence);
    queue(this, Command::Signal(Signal { fence, value }));
}

/// `GetErrorEvent`: an event set when a request of the queue fails, made on
/// first use; the queue owns it. Null once the queue is closed.
extern "system" fn error_event(this: QueueRef) -> *mut c_void {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return std::ptr::null_mut();
    };
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return std::ptr::null_mut();
    };
    if lane.error_event == 0 {
        // SAFETY: a manual-reset event, set already if a request failed.
        let event = unsafe {
            windows_sys::Win32::System::Threading::CreateEventW(std::ptr::null(), 1, i32::from(lane.errors > 0), std::ptr::null())
        };
        lane.error_event = event as usize;
    }
    lane.error_event as *mut c_void
}

/// `RetrieveErrorRecord`: the number of failures since the last call and
/// the first one's HRESULT; the error event is reset. The record's layout
/// is not public: this writes its start as DirectStorage for the PC lays
/// it out (a 32-bit count, then at 8 the first failure's HRESULT and
/// command type, -1 for none, 0 for a request) and leaves the rest.
extern "system" fn error_record(this: QueueRef, record: *mut u8) {
    if record.is_null() {
        return;
    }
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let (count, first) = scheduler()
        .and_then(|scheduler| {
            let mut lanes = scheduler.lock();
            let lane = lanes.lanes.get_mut(&id)?;
            if lane.error_event != 0 {
                // SAFETY: our event.
                unsafe { windows_sys::Win32::System::Threading::ResetEvent(lane.error_event as *mut c_void) };
            }
            Some((std::mem::take(&mut lane.errors), std::mem::replace(&mut lane.first_error, S_OK)))
        })
        .unwrap_or((0, S_OK));
    let command: i32 = if count == 0 { -1 } else { 0 };
    // SAFETY: the title passes its record, larger than these 16 bytes.
    unsafe {
        record.cast::<u32>().write_unaligned(count);
        record.add(4).cast::<u32>().write_unaligned(0);
        record.add(8).cast::<HRESULT>().write_unaligned(first);
        record.add(12).cast::<i32>().write_unaligned(command);
    }
}

/// `DSTORAGE_QUEUE_INFO`: the description (`DSTORAGE_QUEUE_DESC`, 0x18
/// bytes), then the empty slots and the entries still to enqueue before the
/// queue submits itself (a 16-bit count each). The layout is DirectStorage
/// for the PC's with the console's description.
#[repr(C)]
struct QueueInfo {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    empty_slots: u16,
    until_auto_submit: u16,
}

/// `Query`.
extern "system" fn query_queue(this: QueueRef, out: *mut QueueInfo) {
    // SAFETY: as above.
    let queue = &unsafe { &*this }.state;
    let (empty_slots, until_auto_submit) = scheduler()
        .and_then(|scheduler| {
            let lanes = scheduler.lock();
            let lane = lanes.lanes.get(&queue.id)?;
            // One slot stays free ([`queue`]).
            let empty = lane.capacity.max(2).saturating_sub(lane.entries() + 1);
            let until = (lane.capacity / 2).max(1).saturating_sub(lane.unsubmitted.len());
            Some((empty as u16, until as u16))
        })
        .unwrap_or((0, 0));
    put(
        out,
        QueueInfo {
            source_type: queue.source_type,
            capacity: queue.capacity,
            priority: queue.priority,
            name: queue.name,
            empty_slots,
            until_auto_submit,
        },
    );
}

/// Reads, inflates and/or unpacks, and writes one request.
fn execute(request: &Request) -> Result<(), HRESULT> {
    execute_from(request, None)
}

/// A merged job ([`merge_span`]): one host read of the bytes from the first
/// request's offset to the last one's end, then each request done from its
/// part of them, in turn. If that read fails or ends early each request is
/// done on its own, as without merging. Results in the order of `job.with`
/// after the first's.
fn execute_merged(job: &Job) -> (Result<(), HRESULT>, Vec<Result<(), HRESULT>>) {
    let all: Vec<&Request> = std::iter::once(&job.request).chain(job.with.iter().map(|j| &j.request)).collect();
    let first = all.iter().map(|r| r.offset).min().unwrap_or(0);
    let end = all.iter().map(|r| r.offset + u64::from(r.source_size)).max().unwrap_or(0);
    let alone = || {
        let mut results = all.iter().map(|r| execute(r));
        let head = results.next().unwrap_or(Ok(()));
        (head, results.collect())
    };
    let Ok(len) = usize::try_from(end - first) else {
        return alone();
    };
    // SAFETY: a file object we created; the title keeps it open.
    let file = &unsafe { &*job.request.source.cast::<Instance<File>>() }.state;
    let reading = file.load.and_then(|id| super::read_load::begin(id, first, len as u64));
    let started = std::time::Instant::now();
    let mut span = vec![0u8; len];
    // From the block cache, or its window kept there (`VICTORY_BLOCK_CACHE_GB`).
    let cache = file.cache.zip(super::block_cache::cache());
    let mut done = match cache {
        Some((known, cache)) => match cache.read(known, first, &mut span, |b, at| file.files.read_at(b, at)) {
            super::block_cache::Outcome::Served(n) => n,
            super::block_cache::Outcome::Pass => 0,
        },
        None => 0,
    };
    let offer = done == 0;
    let mut tries = 0;
    let read = loop {
        if done == len {
            break true;
        }
        match file.files.read_at(&mut span[done..], first + done as u64) {
            Ok(0) => break false,
            Ok(n) => done += n,
            Err(_) if tries < READ_RETRIES => {
                std::thread::sleep(std::time::Duration::from_millis(1 << tries));
                tries += 1;
            }
            Err(_) => break false,
        }
    };
    READING.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    if let Some(reading) = reading {
        reading.end(done as u64);
    }
    if !read {
        return alone();
    }
    if offer && let Some((known, cache)) = cache {
        cache.offer(known, first, &span);
    }
    // Compressed requests are unpacked by helpers too ([`merge_helpers`]).
    let packed = all.iter().filter(|r| r.options & (ZLIB | BCPACK) != 0).count();
    let helpers = merge_helpers().min(packed.saturating_sub(1));
    if helpers > 0
        && let Some(line) = helper_line()
    {
        HELPED.fetch_add(1, Ordering::Relaxed);
        let group = std::sync::Arc::new(Group::new(all.iter().map(|r| **r).collect(), first, span));
        for _ in 0..helpers {
            if line.send(group.clone()).is_err() {
                break;
            }
        }
        group.run();
        let mut results = group.results();
        let head = results.next().unwrap_or(Ok(()));
        return (head, results.collect());
    }
    let part = |r: &Request| {
        let at = (r.offset - first) as usize;
        &span[at..at + r.source_size as usize]
    };
    let mut results = all.iter().map(|r| execute_from(r, Some(part(r))));
    let head = results.next().unwrap_or(Ok(()));
    (head, results.collect())
}

/// Helper threads that unpack a merged read's compressed requests beside
/// its worker (`VICTORY_DSTORAGE_MERGE_THREADS`, default 3; 0: the worker
/// does them one after the other, as before 2026-11-29). A merged read
/// joins up to 64 requests, and with the sweep ([`elevator`]) of several
/// queues; one after the other on one worker, the last of them waits for
/// every inflate and BCPack decode before it, while the other workers'
/// reads wait for the disk. The helpers take requests while they are free,
/// as many unpacking at once as before ([`unpacking`]); the worker takes
/// them too, so a busy helper only means the worker does more.
fn merge_helpers() -> usize {
    static HELPERS: OnceLock<usize> = OnceLock::new();
    *HELPERS.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_MERGE_THREADS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(3)
            .min(16)
    })
}

/// Merged reads whose requests the helpers took part in, since the start.
static HELPED: AtomicU64 = AtomicU64::new(0);

/// The helpers' line, started on first use; `None` if none could start.
fn helper_line() -> Option<&'static std::sync::mpsc::Sender<std::sync::Arc<Group>>> {
    static LINE: OnceLock<Option<std::sync::mpsc::Sender<std::sync::Arc<Group>>>> = OnceLock::new();
    LINE.get_or_init(|| {
        let (line, groups) = std::sync::mpsc::channel::<std::sync::Arc<Group>>();
        let groups = std::sync::Arc::new(Mutex::new(groups));
        let started = (0..merge_helpers())
            .filter(|i| {
                let groups = groups.clone();
                std::thread::Builder::new()
                    .name(format!("dstorage helper {i}"))
                    .spawn(move || {
                        as_a_worker();
                        loop {
                            let group = groups.lock().unwrap_or_else(|e| e.into_inner()).recv();
                            match group {
                                Ok(group) => group.run(),
                                Err(_) => return,
                            }
                        }
                    })
                    .is_ok()
            })
            .count();
        tracing::info!(helpers = started, "dstorage: merged reads unpacked by helpers too (VICTORY_DSTORAGE_MERGE_THREADS)");
        (started > 0).then_some(line)
    })
    .as_ref()
}

/// A merged read's requests and their bytes, each done by whichever of
/// the worker and the helpers takes it next.
struct Group {
    requests: Vec<Request>,
    first: u64,
    span: Vec<u8>,
    next: std::sync::atomic::AtomicUsize,
    results: Vec<OnceLock<Result<(), HRESULT>>>,
    left: Mutex<usize>,
    over: Condvar,
}

// SAFETY: the requests point into title memory and our file objects, which
// stay valid until the title sees them complete, after the worker's
// `Group::run` returned; workers run requests on any thread.
unsafe impl Send for Group {}
unsafe impl Sync for Group {}

impl Group {
    fn new(requests: Vec<Request>, first: u64, span: Vec<u8>) -> Group {
        let n = requests.len();
        Group {
            requests,
            first,
            span,
            next: std::sync::atomic::AtomicUsize::new(0),
            results: (0..n).map(|_| OnceLock::new()).collect(),
            left: Mutex::new(n),
            over: Condvar::new(),
        }
    }

    /// Does requests while there are any left to take (a helper's turn, or
    /// the worker's before it waits in [`Group::results`]).
    fn run(&self) {
        loop {
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(request) = self.requests.get(i) else {
                return;
            };
            let at = (request.offset - self.first) as usize;
            let result = execute_from(request, Some(&self.span[at..at + request.source_size as usize]));
            let _ = self.results[i].set(result);
            let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
            *left -= 1;
            if *left == 0 {
                self.over.notify_all();
            }
        }
    }

    /// The results in order, once every request is done.
    fn results(&self) -> impl Iterator<Item = Result<(), HRESULT>> + '_ {
        let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
        while *left > 0 {
            left = self.over.wait(left).unwrap_or_else(|e| e.into_inner());
        }
        drop(left);
        self.results.iter().map(|r| r.get().copied().unwrap_or(Err(INVALID_DATA)))
    }
}

/// [`execute`], with the source bytes read already when `source` is given.
fn execute_from(request: &Request, source: Option<&[u8]>) -> Result<(), HRESULT> {
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| {
        tracing::warn!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name),
            hr = format_args!("{:#010x}", hr as u32),
            "dstorage: request failed: {why}"
        );
        hr
    };
    if options & !(ZLIB | BCPACK | PAGE_DESTINATION | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        return into_destination(request, size, |out| match source {
            // Copied in from user mode, as `files::fread` does: a block the
            // GPU side guards faults into its guard like the title's writes.
            Some(bytes) => {
                out.copy_from_slice(&bytes[..size]);
                Ok(size)
            }
            None => read_into(request, out).map(|()| size),
        })
        .map_err(|hr| fail(hr, "copying"));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    let source: Cow<[u8]> = match source {
        Some(bytes) => Cow::Borrowed(bytes),
        None => read_source(request).map_err(|hr| fail(hr, "reading the source"))?,
    };
    // The console's order: zlib first, then BCPack.
    // Read; now unpacked by at most as many workers at once as before
    // (`VICTORY_DSTORAGE_DEPTH`, [`pool`]).
    let source = if bc != 0 && options & ZLIB != 0 {
        let _unpacking = unpacking();
        let mut packed = vec![0; request.intermediate_size as usize];
        let n = inflate(&source, &mut packed).map_err(|hr| fail(hr, "zlib"))?;
        packed.truncate(n);
        Cow::Owned(packed)
    } else {
        source
    };
    into_destination(request, size, |out| {
        let _unpacking = unpacking();
        match tables {
            Some(tables) => bcpack::decode(bc, &source, out, tables)
                .map(|()| out.len())
                .map_err(|e| fail(INVALID_DATA, &e.to_string())),
            None => inflate(&source, out).map_err(|hr| fail(hr, "zlib")),
        }
    })?;
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(())
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream from
        // an insufficient buffer when `avail_out == 0`, so use a 1-byte scratch
        // destination and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            match state.decompress(
                &source[in_pos..],
                &mut dest[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            ) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why} (more at debug)");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::debug!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables VIctory ships with.
#[cfg(not(test))]
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// Tests decode streams made against tables of their own, from this folder.
#[cfg(test)]
static BCPACK_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

#[cfg(test)]
fn use_bcpack_tables(dir: std::path::PathBuf) {
    let _ = BCPACK_DIR.set(dir);
}

#[cfg(test)]
fn load_bcpack_tables() -> Result<Tables, String> {
    let dir = BCPACK_DIR.get().ok_or("no folder set for the test tables")?;
    let bytes = std::fs::read(dir.join("tables.bin")).map_err(|e| e.to_string())?;
    Tables::parse(&bytes).map_err(|e| e.to_string())
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source(request: &Request) -> Result<Cow<'static, [u8]>, HRESULT> {
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Cow::Borrowed(bytes));
    }
    let mut bytes = vec![0; size];
    read_into(request, &mut bytes)?;
    Ok(Cow::Owned(bytes))
}

/// Nanoseconds workers spent reading files, for the debug summary.
static READING: AtomicU64 = AtomicU64::new(0);

/// How often a read the host refuses is tried again (about 0.25 s in all).
const READ_RETRIES: u32 = 8;

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let files = &file.files;
    let reading = file.load.and_then(|id| super::read_load::begin(id, request.offset, out.len() as u64));
    let started = std::time::Instant::now();
    // From the block cache, or its window kept there (`VICTORY_BLOCK_CACHE_GB`);
    // copied into title memory as a merged read's bytes are (`execute_from`).
    let cache = file.cache.zip(super::block_cache::cache());
    let cached = match cache {
        Some((known, cache)) => match cache.read(known, request.offset, out, |buf, at| files.read_at(buf, at)) {
            super::block_cache::Outcome::Served(n) => Some(n),
            super::block_cache::Outcome::Pass => None,
        },
        None => None,
    };
    // A short read takes its whole block (`VICTORY_DSTORAGE_WIDEN_KB`); not
    // past the host's cache, which keeps the rest for the neighbours. Copied
    // from there only into a compressed request's source (our buffer); title
    // memory is still written by the kernel's read, as before.
    let widened = match super::read_widen::widen() {
        _ if cached.is_some() => 0,
        Some(widen) if files.io != Io::Direct => {
            let ours = request.options & (ZLIB | BCPACK) != 0;
            widen.read(file.key, request.offset, out, ours, |buf, at| files.read_at(buf, at))
        }
        _ => 0,
    };
    let (mut done, mut tries) = (cached.unwrap_or(widened), 0);
    let result = loop {
        if done == out.len() {
            break Ok(());
        }
        let error = match files.read_at(&mut out[done..], request.offset + done as u64) {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => {
                done += n;
                continue;
            }
            Err(error) => error,
        };
        // Title memory the GPU side guards again in the moment between our
        // opening it and the kernel's write fails the read (and a busy host
        // can refuse one): opened again and tried again, since the title
        // never learns of a failed read.
        tracing::warn!(
            %error,
            offset = request.offset,
            size = out.len(),
            done,
            tries,
            "dstorage: a read of the file failed"
        );
        if tries == READ_RETRIES {
            break Err(from_win32(&error));
        }
        std::thread::sleep(std::time::Duration::from_millis(1 << tries));
        tries += 1;
        victory_gpu::kernel_will_write(out.as_ptr() as usize + done, out.len() - done);
    };
    READING.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    if cached.is_none()
        && result.is_ok()
        && let Some((known, cache)) = cache
    {
        cache.offer(known, request.offset, &out[..done]);
    }
    if let Some(widen) = super::read_widen::widen()
        && cached.is_none()
        && widened == 0
        && result.is_ok()
        && files.io != Io::Direct
    {
        widen.long_read(file.key, request.offset, done as u64);
    }
    if let Some(reading) = reading {
        reading.end(done as u64);
    }
    result
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so an address is written in place;
/// physical pages are too when they are consecutive pages of one
/// allocation, and otherwise go through a buffer.
fn into_destination(
    request: &Request,
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    if request.options & PAGE_DESTINATION == 0 {
        // Raw reads land through the kernel, which does not fault into the
        // GPU side's guard on title buffers; open them first, and until the
        // bytes are there.
        let writing = victory_gpu::kernel_writing(request.destination as usize, len);
        // SAFETY: the title's destination holds `destination_size` bytes, at
        // least `len`, and nothing else writes it until completion.
        let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
        let filled = fill(out).map(drop);
        drop(writing);
        // Again now that the bytes are there: a texture looked at in between
        // was uploaded without them (`xmem::pages_written`).
        if super::xmem::stream_notice() {
            victory_gpu::kernel_will_write(request.destination as usize, len);
        } else {
            victory_gpu::title_memory_written(request.destination as usize, len, false);
        }
        return filled;
    }
    let offset = (request.page_offset & 0xffff) as usize;
    let list = request.destination.cast();
    let mut pages = page_list(list, offset, len);
    // The title sees its destination through the pages its list names: if
    // it names others by the time the data is written, they get it as well.
    // (Said aloud: by the title's protocol a submitted request's list stays
    // as it is.)
    for _ in 0..3 {
        into_pages(&pages, offset, len, &mut fill)?;
        let now = read_list(list, offset, len);
        if now == pages || !super::xmem::pages_known(&now, offset, len) {
            break;
        }
        tracing::warn!(
            list = format_args!("{list:p}"),
            offset,
            len,
            first = pages.first(),
            first_now = now.first(),
            "dstorage: a destination's page list changed during the write; written to its new pages too"
        );
        pages = now;
    }
    Ok(())
}

/// Runs `fill` on `len` bytes of `pages`, from `offset` into the first.
fn into_pages(
    pages: &[usize],
    offset: usize,
    len: usize,
    mut fill: impl FnMut(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    // Consecutive pages of one allocation (the usual case): written in
    // place through one view.
    if let Some(mut window) = super::xmem::page_window(pages, offset, len) {
        let filled = fill(window.bytes()).map(drop);
        super::xmem::pages_written(pages, offset, len);
        return filled;
    }
    let mut data = vec![0; len];
    let n = fill(&mut data)?;
    // A page the title has just made, or a view the host refuses for a moment (commit
    // or address space short while a load maps many at once), can come right a little
    // later: tried again before the request fails (`VICTORY_DSTORAGE_RETRIES`, default 12,
    // about 1.5 s in all).
    static RETRIES: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let retries = *RETRIES.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_RETRIES").ok().and_then(|v| v.parse().ok()).unwrap_or(12)
    });
    let mut written = super::xmem::write_physical(pages, offset, &data[..n]);
    let mut tries = 0;
    while !written && tries < retries {
        std::thread::sleep(std::time::Duration::from_millis((2u64 << tries.min(6)).min(128)));
        tries += 1;
        written = super::xmem::write_physical(pages, offset, &data[..n]);
    }
    if written {
        super::xmem::pages_written(pages, offset, n);
        if tries > 0 {
            tracing::info!(offset, len, tries, "dstorage: a destination's physical pages written after a retry");
        }
        Ok(())
    } else {
        let known = super::xmem::pages_known(pages, offset, len);
        tracing::warn!(known, last_error = std::io::Error::last_os_error().raw_os_error(), "dstorage: retries used up");
        // Said aloud: the title never reads a request's result
        // (it only polls for completion), so a destination left unwritten
        // is a model or texture that silently holds whatever its pages
        // held before.
        tracing::warn!(
            offset,
            len,
            pages = pages.len(),
            "dstorage: a destination's physical pages could not be written (unknown page or a host failure); its request fails"
        );
        Err(E_INVALIDARG)
    }
}

/// The page numbers `list` holds now, one per 64 KiB of destination.
fn read_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    (0..(offset + len).div_ceil(PAGE))
        // SAFETY: the title passes a page number per 64 KiB of
        // destination, which holds at least `len` bytes from `offset`;
        // it may be writing them.
        .map(|i| unsafe { list.add(i).read_volatile() })
        .collect()
}

/// The request's page numbers. A list is the part of the title's own page
/// table (one number per 64 KiB of its address range) that describes the
/// destination, filled in when the title submits the batch, so it is valid
/// here. It is only ever overwritten: an address the title unmapped keeps
/// the number of the page it had, which the title maps elsewhere soon after,
/// so a number the title owns says nothing about whether it is the right
/// one ([`half_submits`]). Page 0 does (an address never mapped yet): a list
/// with a page the title does not own is read again for a while, up to
/// 1.5 s; what it holds then is used as it is.
fn page_list(list: *const usize, offset: usize, len: usize) -> Vec<usize> {
    let mut pages = read_list(list, offset, len);
    if super::xmem::pages_known(&pages, offset, len) {
        return pages;
    }
    // Timed from here: what took long before was the lock on the page table
    // (which the title's mapping calls hold), not the list.
    let started = std::time::Instant::now();
    let mut known = false;
    while !known && started.elapsed().as_millis() < 1500 {
        std::thread::sleep(std::time::Duration::from_millis(1));
        pages = read_list(list, offset, len);
        known = super::xmem::pages_known(&pages, offset, len);
    }
    tracing::warn!(
        ms = started.elapsed().as_millis() as u64,
        known,
        "dstorage: a destination's page list was not filled in yet"
    );
    pages
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
/// Padded past them, so a later interface's method (`EnqueueSetEvent`)
/// logs instead of jumping through whatever follows the table.
static QUEUE_VTABLE: Methods<16> = Methods([
    query_instance::<Queue> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    enqueue_signal as *const (),  // 0x28
    submit as *const (),          // 0x30
    missing::<7> as *const (),    // 0x38 (2020: cancel by tag)
    close as *const (),           // 0x40
    error_event as *const (),     // 0x48
    error_record as *const (),    // 0x50
    query_queue as *const (),     // 0x58
    missing::<12> as *const (),   // 0x60 (X1: event)
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::modules::xgameruntime::method;

    fn call<F: Copy>(object: *mut c_void, slot: usize) -> F {
        // SAFETY: every object here starts with the runtime header.
        method(unsafe { &*object.cast::<Object>() }, slot)
    }

    fn factory() -> *mut c_void {
        let mut factory = std::ptr::null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        factory
    }

    fn open(path: &std::path::Path) -> *mut c_void {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let open: extern "system" fn(*mut c_void, *const u16, *const Guid, Out) -> HRESULT =
            call(factory(), 0x20);
        let mut file = std::ptr::null_mut();
        assert_eq!(
            open(factory(), wide.as_ptr(), std::ptr::null(), &mut file),
            S_OK
        );
        file
    }

    fn status_array(capacity: u32) -> *mut c_void {
        let create: extern "system" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const Guid,
            Out,
        ) -> HRESULT = call(factory(), 0x28);
        let mut array = std::ptr::null_mut();
        let name = c"test".as_ptr();
        assert_eq!(
            create(factory(), capacity, name, std::ptr::null(), &mut array),
            S_OK
        );
        array
    }

    fn new_queue(source_type: u64) -> *mut c_void {
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type,
            capacity: 0x80,
            priority: 0,
            name: c"test".as_ptr(),
            unknown: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        queue
    }

    fn request(
        options: u64,
        destination: *mut c_void,
        destination_size: usize,
        source: *const c_void,
        offset: u64,
        source_size: usize,
    ) -> Request {
        Request {
            options,
            destination,
            page_offset: 0,
            destination_size: destination_size as u32,
            source,
            offset,
            source_size: source_size as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn enqueue(queue: *mut c_void, request: &Request) {
        let f: extern "system" fn(*mut c_void, *const Request) = call(queue, 0x18);
        f(queue, request);
    }

    fn enqueue_status(queue: *mut c_void, array: *mut c_void, index: u32) {
        let f: extern "system" fn(*mut c_void, *mut c_void, u32) = call(queue, 0x20);
        f(queue, array, index);
    }

    fn void(object: *mut c_void, slot: usize) {
        let f: extern "system" fn(*mut c_void) = call(object, slot);
        f(object);
    }

    fn result(array: *mut c_void, index: u32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, u32) -> HRESULT = call(array, 0x20);
        f(array, index)
    }

    /// Polls as the title does, then returns the entry's result.
    fn wait(array: *mut c_void, index: u32) -> HRESULT {
        let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
        let start = Instant::now();
        while !done(array, index) {
            assert!(start.elapsed() < Duration::from_secs(10), "never completed");
            std::thread::sleep(Duration::from_millis(1));
        }
        result(array, index)
    }

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, *mut c_void) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, bytes).unwrap();
        let file = open(&path);
        (dir, file)
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn request_layout_is_the_titles() {
        assert_eq!(size_of::<Request>(), 0x48);
        assert_eq!(std::mem::offset_of!(Request, destination_size), 0x18);
        assert_eq!(std::mem::offset_of!(Request, source), 0x20);
        assert_eq!(std::mem::offset_of!(Request, source_size), 0x30);
        assert_eq!(std::mem::offset_of!(Request, name), 0x40);
        assert_eq!(std::mem::offset_of!(QueueDesc, unknown), 0x18);
    }

    fn compress_zlib(plain: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; zlib_rs::compress_bound(plain.len())];
        let (packed, rc) =
            zlib_rs::compress_slice(&mut buf, plain, zlib_rs::DeflateConfig::new(6));
        assert_eq!(rc, zlib_rs::ReturnCode::Ok);
        packed.to_vec()
    }

    #[test]
    fn raw_and_zlib_reads_from_a_file() {
        let plain = pattern(300_000);
        let packed = compress_zlib(&plain);
        let mut contents = plain.clone();
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));

        let mut raw = vec![0u8; 1000];
        let mut inflated = vec![0u8; plain.len()];
        let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
        enqueue(queue, &request(0, at(&mut raw), 1000, file, 5000, 1000));
        let offset = plain.len() as u64;
        let zlib = request(
            ZLIB,
            at(&mut inflated),
            plain.len(),
            file,
            offset,
            packed.len(),
        );
        enqueue(queue, &zlib);
        enqueue_status(queue, array, 0);
        assert_eq!(result(array, 0), E_PENDING, "pending until done");
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(raw, plain[5000..6000]);
        assert_eq!(inflated, plain);
        void(queue, 0x40);
    }

    #[test]
    fn neighbouring_requests_read_together_get_their_own_bytes() {
        let plain = pattern(300_000);
        let packed = compress_zlib(&plain[..100_000]);
        let mut contents = plain.clone();
        let zlib_at = contents.len() as u64;
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        // Raw reads touching and with small gaps, enqueued out of order, a
        // zlib one right after the plain bytes, and one past the end.
        let offsets = [8192u64, 0, 4096, 20_000, 12_288, 299_000];
        let mut raws: Vec<Vec<u8>> = offsets.iter().map(|_| vec![0u8; 4096]).collect();
        for (o, b) in offsets.iter().zip(raws.iter_mut()) {
            let len = if *o == 299_000 { 1000 } else { 4096 };
            enqueue(queue, &request(0, b.as_mut_ptr().cast(), 4096, file, *o, len));
        }
        let mut inflated = vec![0u8; 100_000];
        enqueue(
            queue,
            &request(ZLIB, inflated.as_mut_ptr().cast(), 100_000, file, zlib_at, packed.len()),
        );
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        for (o, b) in offsets.iter().zip(&raws) {
            let o = *o as usize;
            let len = if o == 299_000 { 1000 } else { 4096 };
            assert_eq!(b[..len], plain[o..o + len], "at {o}");
        }
        assert_eq!(inflated, plain[..100_000]);
        void(queue, 0x40);
    }

    #[test]
    fn compressed_neighbours_read_together_are_unpacked_each_into_its_own() {
        // Twelve zlib streams side by side, and a raw read between them:
        // one merged read, its compressed requests spread over the helpers
        // ([`merge_helpers`]); a bad stream fails only its own request.
        let plain = pattern(12 * 20_000);
        let mut contents = Vec::new();
        let mut chunks = Vec::new();
        for k in 0..12 {
            let mut packed = compress_zlib(&plain[k * 20_000..(k + 1) * 20_000]);
            if k == 7 {
                packed[2..12].fill(0xff);
            }
            chunks.push((contents.len() as u64, packed.len()));
            contents.extend_from_slice(&packed);
            if k == 3 {
                contents.extend_from_slice(&plain[..500]);
            }
        }
        let raw_at = chunks[3].0 + chunks[3].1 as u64;
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(2));
        let mut outs: Vec<Vec<u8>> = (0..12).map(|_| vec![0u8; 20_000]).collect();
        for (k, out) in outs.iter_mut().enumerate().filter(|(k, _)| *k != 7) {
            let (at, len) = chunks[k];
            enqueue(queue, &request(ZLIB, out.as_mut_ptr().cast(), 20_000, file, at, len));
        }
        let mut raw = vec![0u8; 500];
        enqueue(queue, &request(0, raw.as_mut_ptr().cast(), 500, file, raw_at, 500));
        enqueue_status(queue, array, 0);
        let (at, len) = chunks[7];
        enqueue(queue, &request(ZLIB, outs[7].as_mut_ptr().cast(), 20_000, file, at, len));
        enqueue_status(queue, array, 1);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(wait(array, 1), INVALID_DATA);
        for (k, out) in outs.iter().enumerate().filter(|(k, _)| *k != 7) {
            assert_eq!(out[..], plain[k * 20_000..(k + 1) * 20_000], "chunk {k}");
        }
        assert_eq!(raw, plain[..500]);
        if merge_span() > 0 && merge_helpers() > 0 {
            assert!(HELPED.load(Ordering::Relaxed) > 0);
        }
        void(queue, 0x40);
    }

    #[test]
    fn a_merged_read_past_the_end_fails_only_the_request_past_it() {
        let contents = pattern(10_000);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        enqueue(queue, &request(0, a.as_mut_ptr().cast(), 16, file, 9_000, 16));
        enqueue(queue, &request(0, b.as_mut_ptr().cast(), 16, file, 9_990, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), END_OF_FILE);
        assert_eq!(a, contents[9_000..9_016]);
        void(queue, 0x40);
    }

    #[test]
    fn a_start_takes_the_neighbours_of_its_file() {
        if merge_span() == 0 {
            return; // switched off for this run
        }
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 4096));
        let (file, other) = (0x1000 as *const c_void, 0x2000 as *const c_void);
        let mut push = |source, offset| {
            let r = request(0, std::ptr::null_mut(), 4096, source, offset, 4096);
            l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Read(Read { request: r, note: Note::default() }));
        };
        push(file, 4096);
        push(file, 0);
        push(file, 12_288 + merge_gap() + 1); // past the last end by more than the gap
        push(other, 8192);
        push(file, 8192);
        l.submit(0, false);
        let job = l.start().unwrap();
        let offsets: Vec<u64> = std::iter::once(&job).chain(&job.with).map(|j| j.request.offset).collect();
        assert_eq!(offsets, [0, 4096, 8192]);
        assert_eq!(l.merge.groups, 1);
        let next = l.start().unwrap();
        assert!(next.with.is_empty());
        assert_eq!(next.request.offset, 12_288 + merge_gap() + 1);
    }

    #[test]
    fn memory_sources_inflate_too() {
        let plain = pattern(70_000);
        let packed = compress_zlib(&plain);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut out = vec![0u8; plain.len()];
        let options = ZLIB | MEMORY_SOURCE;
        let r = request(
            options,
            out.as_mut_ptr().cast(),
            out.len(),
            packed.as_ptr().cast(),
            0,
            packed.len(),
        );
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, plain);
    }

    #[test]
    fn statuses_complete_in_order_with_the_first_failure() {
        let contents = pattern(4096);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(3));
        // Requests in flight together run in any order, so none of them
        // shares a destination (failed ones leave theirs undefined).
        let mut buffers = [[0u8; 16]; 5];
        let [failed, failed_too, out, other, bcpack] = buffers.each_mut().map(|b| b.as_mut_ptr().cast());

        // Segment 0: a read past the end, then a bad stream; the first wins.
        enqueue(queue, &request(0, failed, 16, file, 4090, 16));
        enqueue(queue, &request(ZLIB, failed_too, 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        // Segment 1: two reads.
        enqueue(queue, &request(0, other, 16, file, 0, 16));
        enqueue(queue, &request(0, out, 16, file, 100, 16));
        enqueue_status(queue, array, 1);
        void(queue, 0x30);
        // Segment 2: a BCPack request (BC7) whose stream is empty fails.
        with_test_tables();
        enqueue(queue, &request(7 << 1, bcpack, 16, file, 0, 0));
        enqueue_status(queue, array, 2);
        void(queue, 0x30);

        assert_eq!(wait(array, 2), INVALID_DATA);
        assert_eq!(result(array, 0), END_OF_FILE);
        assert_eq!(result(array, 1), S_OK);
        assert_eq!(buffers[2], contents[100..116]);
        assert_eq!(buffers[3], contents[..16]);
    }

    #[test]
    fn half_a_queue_waits_for_the_submit() {
        use crate::modules::xmem;
        // Two pages the title owns: the one its list still names from
        // earlier, and the one it maps for this batch when it submits.
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let [stale, right] = pages;
        let plain = pattern(64);
        let mut list = [stale];
        let (queue, array) = (new_queue(1), status_array(1));
        // More than half of the queue's 128.
        for i in 0..100 {
            let mut r = request(
                PAGE_DESTINATION | MEMORY_SOURCE,
                list.as_mut_ptr().cast(),
                plain.len(),
                plain.as_ptr().cast(),
                0,
                plain.len(),
            );
            r.page_offset = i * 64;
            enqueue(queue, &r);
        }
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: our own list, which a worker may be reading.
        unsafe { std::ptr::write_volatile(list.as_mut_ptr(), right) };
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        let bytes = |page: usize| -> Vec<u8> {
            xmem::page_window(&[page], 0, 6400).unwrap().bytes().to_vec()
        };
        assert!(bytes(stale) == [0; 6400], "written to the page the list named before");
        assert!(bytes(right) == plain.repeat(100), "not written to the page the list names");
    }

    #[test]
    fn a_full_queue_submits_itself() {
        let (_dir, file) = file_with(&pattern(64));
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type: 0,
            capacity: 4,
            priority: 1,
            name: c"small".as_ptr(),
            unknown: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut outs = [[0u8; 16]; 4];
        for out in &mut outs[..2] {
            enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        }
        enqueue_status(queue, array, 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(result(array, 0), E_PENDING, "three of four: not submitted");
        // One more than fits: would wait for good.
        for out in &mut outs[2..] {
            enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        }
        assert_eq!(wait(array, 0), S_OK);
        void(queue, 0x40);
        assert!(outs[..2].iter().all(|out| out[..] == pattern(64)[8..24]));
    }

    #[test]
    fn a_list_that_changes_during_the_write_has_its_new_pages_written() {
        use crate::modules::xmem;
        let mut pages = [0usize; 4];
        let mut n = 4;
        assert_eq!(xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        // In place (consecutive pages) and through a buffer.
        for old in [[pages[0], pages[1]], [pages[1], pages[0]]] {
            let new = [pages[3], pages[2]];
            let mut list = old;
            let at = list.as_mut_ptr();
            let len = PAGE + 100;
            let r = request(PAGE_DESTINATION, at.cast(), len, std::ptr::null(), 0, len);
            let mut runs = 0;
            let written = into_destination(&r, len, |out| {
                runs += 1;
                out.fill(0xa5);
                // SAFETY: our own list.
                unsafe { at.cast::<[usize; 2]>().write_volatile(new) };
                Ok(out.len())
            });
            assert_eq!((written, runs), (Ok(()), 2));
            assert!(xmem::page_window(&new[..1], 0, PAGE).unwrap().bytes().iter().all(|&b| b == 0xa5));
            assert!(xmem::page_window(&new[1..], 0, 100).unwrap().bytes().iter().all(|&b| b == 0xa5));
            for page in new {
                xmem::page_window(&[page], 0, PAGE).unwrap().bytes().fill(0);
            }
        }
    }

    #[test]
    fn a_read_into_memory_guarded_for_a_moment_is_tried_again() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, PAGE_READONLY, VirtualAlloc, VirtualProtect,
        };
        let plain = pattern(3 * 4096);
        let (_dir, file) = file_with(&plain);
        // SAFETY: a fresh allocation; its middle page is read-only until the
        // thread opens it, as a guard of the GPU side's would be.
        let at = unsafe {
            VirtualAlloc(std::ptr::null(), plain.len(), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        } as usize;
        assert_ne!(at, 0);
        let protect = move |to| {
            let mut old = 0;
            // SAFETY: as above.
            unsafe { VirtualProtect((at + 4096) as *const _, 4096, to, &mut old) }
        };
        assert_ne!(protect(PAGE_READONLY), 0);
        let opener = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            protect(PAGE_READWRITE)
        });
        let r = request(0, at as *mut c_void, plain.len(), file, 0, plain.len());
        assert_eq!(execute(&r), Ok(()));
        assert_ne!(opener.join().unwrap(), 0);
        // SAFETY: as above, all of it readable.
        assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, plain.len()) }, plain);
    }

    /// What ways of reading a file give, at `VICTORY_BENCH_FILE` (a file of
    /// the title's, only read): 24 threads, requests of 48 KiB at random,
    /// first from places nobody read lately, then the same once more.
    /// `VICTORY_BENCH_FILE=... cargo test --release -p victory-hle --lib
    /// read_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "a benchmark"]
    fn read_bench() {
        const THREADS: usize = 24;
        const SIZE: usize = 48 << 10;
        const READS: usize = 12_000;
        let path = std::env::var("VICTORY_BENCH_FILE").expect("VICTORY_BENCH_FILE");
        let len = std::fs::metadata(&path).unwrap().len();
        let mut seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..2 {
            for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct] {
                let file = Files::open_for_test(&path, mode);
                let at: Vec<u64> = (0..READS).map(|_| (random() % (len - SIZE as u64)) & !15).collect();
                for pass in ["cold", "again"] {
                    let next = std::sync::atomic::AtomicUsize::new(0);
                    let busy = AtomicU64::new(0);
                    let start = Instant::now();
                    std::thread::scope(|s| {
                        for _ in 0..THREADS {
                            s.spawn(|| {
                                let mut out = vec![0u8; SIZE];
                                while let Some(&at) = at.get(next.fetch_add(1, Ordering::Relaxed)) {
                                    let began = Instant::now();
                                    let mut done = 0;
                                    while done < SIZE {
                                        done += file.read_at(&mut out[done..], at + done as u64).unwrap();
                                    }
                                    busy.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                                }
                            });
                        }
                    });
                    let took = start.elapsed().as_secs_f64();
                    println!(
                        "{round} {mode:?} {pass}: {:.0} MB/s, {:.2} ms a read",
                        (READS * SIZE) as f64 / took / 1e6,
                        busy.load(Ordering::Relaxed) as f64 / READS as f64 / 1e3
                    );
                }
            }
        }
    }

    /// Every way of reading a file gives its bytes, also past its end.
    #[test]
    fn every_way_of_reading_gives_the_same_bytes() {
        let plain = pattern(300_001);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, &plain).unwrap();
        for mode in [Io::One, Io::Handles, Io::Overlapped, Io::Direct] {
            let file = Files::open_for_test(path.to_str().unwrap(), mode);
            for (at, len) in [(0, 4096), (1, 100), (4095, 2), (8192, 200_000), (12_345, 250_000), (299_990, 11), (300_000, 1)] {
                let mut out = vec![0u8; len];
                let mut done = 0;
                while done < len {
                    let n = file.read_at(&mut out[done..], (at + done) as u64).unwrap();
                    assert_ne!(n, 0, "{mode:?} {at} {len}");
                    done += n;
                }
                assert!(out == plain[at..at + len], "{mode:?} {at} {len}");
            }
            let mut out = [0u8; 16];
            assert_eq!(file.read_at(&mut out, 299_999).unwrap(), 2, "{mode:?}");
            assert_eq!(file.read_at(&mut out, 300_001).unwrap(), 0, "{mode:?}");
            assert_eq!(file.read_at(&mut out, 400_000).unwrap(), 0, "{mode:?}");
        }
    }

    /// Lanes without workers: what `start` picks, and when statuses land.
    fn lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            starved: false,
            clock: [0; 3],
            now: 0,
            lane_now: [0; 3],
            done: Default::default(),
            refused: 0,
            bcpack: Default::default(),
            since: None,
            bulk_running: 0,
            held_bulk: 0,
            latency: Latency::default(),
            merge: Merged::default(),
            waiting: BTreeMap::new(),
            head: (0, 0),
            swept: 0,
            sweep_rounds: 0,
            sweep_turn: None,
            promotion: Promotion::default(),
        }
    }

    fn read(lanes: &mut Lanes, id: u64, options: u64, size: u32) {
        let mut r = request(options, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
        (r.destination_size, r.source_size) = (size, size);
        let lane = lanes.lanes.get_mut(&id).unwrap();
        let note = Note::default();
        lane.unsubmitted.push(Command::Read(Read { request: r, note }));
    }

    #[test]
    fn priorities_share_by_bytes_about_tenfold() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 4096));
        l.lanes.insert(1, Lane::new(1, 4096));
        l.lanes.insert(2, Lane::new(2, 4096)); // real-time: as high
        for _ in 0..400 {
            for id in 0..3 {
                read(&mut l, id, 0, 4096);
            }
        }
        (0..3).for_each(|id| l.submit(id, false));
        let mut started = [0u32; 3];
        for _ in 0..330 {
            let job = l.start().unwrap();
            started[job.lane as usize] += 1;
            l.finish(&job, Ok(()));
        }
        // Normal gets about a tenth of what high and real-time get together.
        assert_eq!(started[1] + started[2], 300, "{started:?}");
        assert_eq!(started[0], 30, "{started:?}");
        assert!(started[1].abs_diff(started[2]) <= 1, "{started:?}");
    }

    #[test]
    fn staging_bounds_compressed_bytes_in_flight() {
        let mut l = lanes(100);
        l.lanes.insert(0, Lane::new(0, 64));
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, 0, 1000); // raw: straight to its destination
        l.submit(0, false);
        let first = l.start().unwrap();
        assert!(l.start().is_none(), "60 + 60 > 100");
        l.finish(&first, Ok(()));
        let second = l.start().unwrap();
        let raw = l.start().unwrap();
        assert_eq!((second.staging, raw.staging), (60, 0));
        // Alone, a request larger than the buffer still runs.
        read(&mut l, 0, ZLIB, 500);
        l.submit(0, false);
        assert!(l.start().is_none());
        l.finish(&second, Ok(()));
        assert!(l.start().is_some());
    }

    #[test]
    fn a_status_waits_for_every_earlier_read() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let status = |index| {
            add_ref_instance(array);
            Command::Status(Status { array, index, enqueued: 0 })
        };
        read(&mut l, 0, 0, 16);
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
        // SAFETY: an array we created.
        for entry in unsafe { &(*array).state.entries }.iter() {
            entry.store(E_PENDING, Ordering::Release);
        }
        l.submit(0, false);
        let jobs: Vec<Job> = (0..3).map(|_| l.start().unwrap()).collect();
        // The last read and the first finish; the second then fails.
        l.finish(&jobs[2], Ok(()));
        l.finish(&jobs[0], Ok(()));
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        l.finish(&jobs[1], Err(INVALID_DATA));
        assert_eq!(results(), (INVALID_DATA, S_OK));
    }

    #[test]
    fn percentiles_of_samples() {
        assert_eq!(percentiles(&mut []), (0, 0, 0));
        assert_eq!(percentiles(&mut [7]), (7, 7, 7));
        let mut v: Vec<u32> = (1..=100).rev().collect();
        assert_eq!(percentiles(&mut v), (51, 96, 100));
    }

    #[test]
    fn lanes_rank_stale_then_small_then_bulk() {
        assert!(lane_rank(true, true, 1 << 30, 0, 9) < lane_rank(false, false, 1, 0, 0));
        assert!(lane_rank(false, false, 1 << 30, 0, 9) < lane_rank(false, true, 1, 0, 0));
        assert!(lane_rank(false, false, 10, 0, 9) < lane_rank(false, false, 11, 0, 0));
        // Bulk lanes take turns by bytes started.
        assert!(lane_rank(false, true, 1 << 30, 5, 9) < lane_rank(false, true, 1, 6, 0));
    }

    /// A batch of `n` reads of `size` bytes and a status entry on lane `id`.
    fn batch(l: &mut Lanes, id: u64, n: usize, size: u32, array: *mut Instance<StatusArray>, index: u32) {
        for _ in 0..n {
            read(l, id, 0, size);
        }
        add_ref_instance(array);
        l.lanes.get_mut(&id).unwrap().unsubmitted.push(Command::Status(Status { array, index, enqueued: 0 }));
        l.submit(id, false);
    }

    #[test]
    fn a_small_batch_starts_before_a_bulk_one_and_bulk_reads_are_held() {
        if bulk_depth() == 0 {
            return; // switched off for this run
        }
        let mut l = lanes(1 << 40);
        l.lanes.insert(0, Lane::new(2, 4096));
        l.lanes.insert(1, Lane::new(2, 4096));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let bulk = bulk_reads() + 100;
        batch(&mut l, 0, bulk, 1 << 16, array, 0);
        // The bulk batch runs up to its limit, then waits.
        let first: Vec<Job> = (0..bulk_depth()).map(|_| l.start().unwrap()).collect();
        assert!(first.iter().all(|j| j.lane == 0 && j.note.bulk));
        assert!(l.start().is_none());
        assert_eq!(l.held_bulk, 1);
        // A small batch on another queue starts at once, all of it.
        batch(&mut l, 1, 3, 1 << 12, array, 1);
        let small: Vec<Job> = (0..3).map(|_| l.start().unwrap()).collect();
        assert!(small.iter().all(|j| j.lane == 1 && !j.note.bulk));
        for job in &small {
            l.finish(job, Ok(()));
        }
        assert_eq!(result(array.cast(), 1), S_OK);
        // A bulk read finishing lets the next one start.
        l.finish(&first[0], Ok(()));
        let next = l.start().unwrap();
        assert_eq!((next.lane, next.note.bulk), (0, true));
    }

    #[test]
    fn a_batch_starts_by_place_between_its_statuses() {
        let keys = [Some((1, 300)), Some((0, 9)), Some((1, 100)), None, Some((0, 5)), Some((0, 1)), None];
        assert_eq!(batch_order(&keys), vec![1, 2, 0, 3, 5, 4, 6]);
        assert_eq!(batch_order::<u8>(&[]), Vec::<usize>::new());
        assert_eq!(batch_order(&[None::<u8>, None]), vec![0, 1]);
        // Equal places keep the title's order.
        assert_eq!(batch_order(&[Some(2), Some(1), Some(2), Some(1)]), vec![1, 3, 0, 2]);
    }

    #[test]
    fn a_sorted_batch_starts_by_offset_and_completes_its_status() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(1).cast::<Instance<StatusArray>>();
        // Not read: the requests only need a file to sort by.
        let file = 0x1000 as *const c_void;
        for offset in [300, 100, 200] {
            let r = request(0, std::ptr::null_mut(), 16, file, offset, 16);
            let lane = l.lanes.get_mut(&0).unwrap();
            lane.unsubmitted.push(Command::Read(Read { request: r, note: Note::default() }));
        }
        add_ref_instance(array);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Status(Status { array, index: 0, enqueued: 0 }));
        // SAFETY: an array we created.
        let entries = unsafe { &(*array).state.entries };
        entries[0].store(E_PENDING, Ordering::Release);
        l.submit(0, false);
        // Started one by one, or as one merged read ([`merge_span`]).
        let mut jobs: Vec<Job> = Vec::new();
        while let Some(mut job) = l.start() {
            let with = std::mem::take(&mut job.with);
            jobs.push(job);
            jobs.extend(with);
        }
        let offsets: Vec<u64> = jobs.iter().map(|j| j.request.offset).collect();
        if sort_reads() {
            assert_eq!(offsets, [100, 200, 300]);
        }
        l.finish(&jobs[0], Ok(()));
        l.finish(&jobs[1], Ok(()));
        assert_eq!(result(array.cast(), 0), E_PENDING);
        l.finish(&jobs[2], Ok(()));
        assert_eq!(result(array.cast(), 0), S_OK);
    }

    #[test]
    fn the_sweep_goes_on_from_its_head_then_round() {
        let w = |lane| Waiter { lane, order: 0, class: 1, len: 1 };
        let waiting: BTreeMap<Place, Waiter> =
            [((1, 100, 7), w(0)), ((1, 500, 3), w(1)), ((2, 0, 9), w(2)), ((2, 50, 1), w(3))].into_iter().collect();
        assert_eq!(sweep_next(&waiting, (0, 0), |_| true), Some(((1, 100, 7), false)));
        assert_eq!(sweep_next(&waiting, (1, 100), |_| true), Some(((1, 100, 7), false)));
        assert_eq!(sweep_next(&waiting, (1, 101), |_| true), Some(((1, 500, 3), false)));
        assert_eq!(sweep_next(&waiting, (1, 501), |_| true), Some(((2, 0, 9), false)));
        assert_eq!(sweep_next(&waiting, (2, 51), |_| true), Some(((1, 100, 7), true)));
        // Only what it admits, round the end too.
        assert_eq!(sweep_next(&waiting, (1, 101), |v| v.lane == 0), Some(((1, 100, 7), true)));
        assert_eq!(sweep_next(&waiting, (0, 0), |v| v.lane == 9), None);
        assert_eq!(sweep_next(&BTreeMap::<Place, Waiter>::new(), (0, 0), |_| true), None);
    }

    #[test]
    fn neighbours_of_any_queue_join_within_the_gap_and_the_span() {
        let w = |lane, len| Waiter { lane, order: 0, class: 1, len };
        let waiting: BTreeMap<Place, Waiter> = [
            ((1, 0, 0), w(0, 4096)),
            ((1, 4096, 5), w(1, 4096)),    // touching, another queue
            ((1, 4096 + 4096 + 100, 2), w(2, 50)), // a gap of 100
            ((1, 1 << 20, 3), w(0, 4096)), // past the gap
            ((2, 9000, 1), w(1, 10)),      // another file
        ]
        .into_iter()
        .collect();
        let len_of = |w: &Waiter| w.len;
        let leader = (1, 0, 0);
        assert_eq!(
            neighbours(&waiting, leader, 4096, 1 << 20, 64 << 10, 63, len_of),
            (vec![(1, 4096, 5), (1, 8292, 2)], false)
        );
        // No gap: touching ones only.
        assert_eq!(neighbours(&waiting, leader, 4096, 1 << 20, 0, 63, len_of), (vec![(1, 4096, 5)], false));
        // The span bounds the whole read; the count bounds the members.
        assert_eq!(neighbours(&waiting, leader, 4096, 8191, 64 << 10, 63, len_of), (vec![], false));
        assert_eq!(neighbours(&waiting, leader, 4096, 1 << 20, 64 << 10, 1, len_of), (vec![(1, 4096, 5)], false));
        // Merging off: none, but one could have joined.
        assert_eq!(neighbours(&waiting, leader, 4096, 0, 64 << 10, 63, len_of), (vec![], true));
        // From the gap on, other files, or nothing after it: none.
        assert_eq!(neighbours(&waiting, (1, 1 << 20, 3), 4096, 1 << 20, 64 << 10, 63, len_of), (vec![], false));
    }

    #[test]
    fn bulk_reads_start_in_one_sweep_and_take_other_queues_neighbours() {
        if !elevator() || bulk_depth() == 0 || merge_span() == 0 || merge_gap() < 8192 {
            return; // switched off for this run
        }
        let mut l = lanes(1 << 40);
        l.lanes.insert(0, Lane::new(2, 4096));
        l.lanes.insert(1, Lane::new(2, 4096));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        // SAFETY: an array we created.
        let entries = unsafe { &(*array).state.entries };
        let file = 0x1000 as *const c_void;
        let block = 4u64 << 20;
        let n = bulk_reads() as u64 + 1;
        let push = |l: &mut Lanes, id: u64, offset: u64| {
            let r = request(0, std::ptr::null_mut(), 4096, file, offset, 4096);
            l.lanes.get_mut(&id).unwrap().unsubmitted.push(Command::Read(Read { request: r, note: Note::default() }));
        };
        // Queue 0 reads the start of every 4 MiB, queue 1 8 KiB after it
        // (a neighbour) and 2 MiB after it (alone), in the title's order
        // from the end.
        for k in (0..n).rev() {
            push(&mut l, 0, k * block);
            push(&mut l, 1, k * block + 8192);
            push(&mut l, 1, k * block + (2 << 20));
        }
        for id in 0..2 {
            add_ref_instance(array);
            let status = Command::Status(Status { array, index: id as u32, enqueued: 0 });
            l.lanes.get_mut(&id).unwrap().unsubmitted.push(status);
            entries[id as usize].store(E_PENDING, Ordering::Release);
            l.submit(id, false);
        }
        assert_eq!(l.waiting.len() as u64, 3 * n);
        let mut leaders = Vec::new();
        let mut done = 0;
        while let Some(job) = l.start() {
            assert!(job.note.bulk);
            leaders.push((job.request.offset, job.lane));
            let members: Vec<(u64, u64)> = job.with.iter().map(|j| (j.request.offset, j.lane)).collect();
            if job.request.offset % block == 0 {
                assert_eq!(members, [(job.request.offset + 8192, 1)]);
            } else {
                assert!(members.is_empty());
            }
            for member in &job.with {
                l.finish(member, Ok(()));
                done += 1;
            }
            l.finish(&job, Ok(()));
            done += 1;
        }
        assert_eq!(done, 3 * n);
        // One sweep up the file, whichever queue a read is on.
        let expected: Vec<(u64, u64)> = (0..n).flat_map(|k| [(k * block, 0), (k * block + (2 << 20), 1)]).collect();
        assert_eq!(leaders, expected);
        assert_eq!((l.swept, l.sweep_rounds, l.merge.other_queues), (2 * n, 0, n));
        assert!(l.waiting.is_empty());
        assert_eq!((result(array.cast(), 0), result(array.cast(), 1)), (S_OK, S_OK));
        // A batch behind the head: the sweep goes round for it.
        for k in 0..n {
            push(&mut l, 0, k * block);
        }
        l.submit(0, false);
        let job = l.start().unwrap();
        assert_eq!((job.request.offset, l.sweep_rounds), (0, 1));
    }

    #[test]
    fn wanted_reads_go_while_the_run_lasts_or_nothing_else_waits() {
        assert!(wanted_goes(0, 3, true, true));
        assert!(wanted_goes(2, 3, true, true));
        assert!(!wanted_goes(3, 3, true, true));
        assert!(wanted_goes(9, 3, true, false));
        assert!(!wanted_goes(0, 3, false, true));
        assert!(!wanted_goes(0, 3, false, false));
    }

    #[test]
    fn a_destination_is_wanted_by_its_address_or_its_physical_bytes() {
        let set = Wanted::from_ranges(vec![(0x1000, 0x2000)], vec![(77, 0x10000, 0x20000)]);
        let mut r = request(0, 0x1800 as *mut c_void, 16, std::ptr::null(), 0, 16);
        assert!(Dest::of_address(&r).wanted_by(&set));
        r.destination = 0x2000 as *mut c_void;
        assert!(!Dest::of_address(&r).wanted_by(&set));
        // A read into pages has no address of its own.
        r.options = PAGE_DESTINATION;
        assert_eq!(Dest::of_address(&r), Dest::default());
        assert!(!Dest::default().wanted_by(&set));
        // Its pages' bytes: by the second run too, and not past two.
        let pages = Dest::of_runs(&[(5, 0, 0x10000), (77, 0x1ff00, 0x20100), (78, 0, 1)]);
        assert_eq!(pages.n, 2);
        assert!(pages.wanted_by(&set));
        assert!(!Dest::of_runs(&[(77, 0x20000, 0x30000), (0, 0, 0x1000)]).wanted_by(&set));
    }

    #[test]
    fn bulk_reads_for_what_is_drawn_go_first_in_their_own_sweep() {
        if !wanted() || bulk_depth() == 0 || wanted_run() != 3 {
            return; // switched off for this run
        }
        let mut l = lanes(1 << 40);
        l.lanes.insert(0, Lane::new(2, 4096));
        let array = status_array(1).cast::<Instance<StatusArray>>();
        // SAFETY: an array we created.
        let entries = unsafe { &(*array).state.entries };
        let file = 0x1000 as *const c_void;
        // 4 MiB apart, so none is read with another.
        let block = 4u64 << 20;
        let n = bulk_reads() as u64 + 40;
        let at = |k: u64| 0x10_0000_0000 + k * 0x1_0000;
        let wanted_ones = [5, 6, 7, 20, 30];
        let set = Wanted::from_ranges(wanted_ones.iter().map(|&k| (at(k), at(k) + 4096)).collect(), Vec::new());
        l.set_wanted(1, Some(std::sync::Arc::new(set)));
        for k in (0..n).rev() {
            let r = request(0, at(k) as *mut c_void, 4096, file, k * block, 4096);
            l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Read(Read { request: r, note: Note::default() }));
        }
        add_ref_instance(array);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Status(Status { array, index: 0, enqueued: 0 }));
        entries[0].store(E_PENDING, Ordering::Release);
        l.submit(0, false);
        assert_eq!(l.promotion.waiting.len(), wanted_ones.len());
        assert_eq!(l.promotion.at_submit, wanted_ones.len() as u64);
        let mut order = Vec::new();
        while let Some(job) = l.start() {
            assert!(job.with.is_empty());
            order.push((job.request.offset / block, job.note.wanted));
            l.finish(&job, Ok(()));
        }
        // Three wanted in a row, one of the sweep, then the rest of them,
        // then the sweep on from where it was.
        let expected: Vec<(u64, bool)> = [(5, true), (6, true), (7, true), (0, false), (20, true), (30, true)]
            .into_iter()
            .chain((1..n).filter(|k| !wanted_ones.contains(k)).map(|k| (k, false)))
            .collect();
        assert_eq!(order, expected);
        assert_eq!((l.promotion.picks, l.promotion.reads), (5, 5));
        assert_eq!(l.promotion.request_ms.len(), 5);
        assert_eq!(l.promotion.other_request_ms.len() as u64, n - 5);
        assert_eq!(result(array.cast(), 0), S_OK);
        // A new set finds the reads it wants among those waiting.
        for k in 0..n {
            let r = request(0, at(k) as *mut c_void, 4096, file, k * block, 4096);
            l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Read(Read { request: r, note: Note::default() }));
        }
        l.submit(0, false);
        assert_eq!(l.promotion.waiting.len(), wanted_ones.len());
        let set = Wanted::from_ranges(vec![(at(9), at(9) + 1)], Vec::new());
        l.set_wanted(2, Some(std::sync::Arc::new(set)));
        assert_eq!(l.promotion.waiting.len(), 1);
        let job = l.start().unwrap();
        assert_eq!((job.request.offset / block, job.note.wanted), (9, true));
        // No set: none.
        l.set_wanted(3, None);
        assert!(l.promotion.waiting.is_empty());
    }

    #[test]
    fn a_read_taken_from_the_middle_of_a_queue_keeps_its_statuses_in_order() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        // SAFETY: an array we created.
        let entries = unsafe { &(*array).state.entries };
        let file = 0x1000 as *const c_void;
        let status = |index| {
            add_ref_instance(array);
            entries[index as usize].store(E_PENDING, Ordering::Release);
            Command::Status(Status { array, index, enqueued: 0 })
        };
        for (offset, then) in [(0, None), (100, Some(0)), (200, None), (300, Some(1))] {
            let r = request(0, std::ptr::null_mut(), 16, file, offset, 16);
            let lane = l.lanes.get_mut(&0).unwrap();
            lane.unsubmitted.push(Command::Read(Read { request: r, note: Note::default() }));
            if let Some(index) = then {
                lane.unsubmitted.push(status(index));
            }
        }
        l.submit(0, false);
        // The second batch's first read, taken before the first batch's.
        let order = l.lanes[&0].reads.values().position(|(_, r)| r.request.offset == 200).unwrap() as u64;
        let middle = l.take(0, order).unwrap();
        l.finish(&middle, Ok(()));
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        let orders: Vec<u64> = l.lanes[&0].reads.reads.keys().copied().collect();
        let rest: Vec<Job> = orders.into_iter().map(|o| l.take(0, o).unwrap()).collect();
        assert_eq!(rest.iter().map(|j| j.request.offset).collect::<Vec<_>>(), [0, 100, 300]);
        l.finish(&rest[0], Ok(()));
        l.finish(&rest[1], Ok(()));
        assert_eq!(results(), (S_OK, E_PENDING));
        l.finish(&rest[2], Ok(()));
        assert_eq!(results(), (S_OK, S_OK));
    }

    #[test]
    fn zlib_then_bcpack() {
        with_test_tables();
        let packed = compress_zlib(&BC4_STREAM);
        let (_dir, file) = file_with(&packed);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        let options = ZLIB | 4 << 1;
        let mut r = request(options, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
        r.intermediate_size = BC4_STREAM.len() as u32;
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    /// BCPack tables we made (uniform models; BC4 index pairs: low 3 bits,
    /// next 3 bits), in a folder kept for the test process.
    fn with_test_tables() {
        static DIR: OnceLock<()> = OnceLock::new();
        DIR.get_or_init(|| {
            let mut t = Vec::new();
            for m in 0..128 {
                let g = m / 16;
                for b in 0..9 {
                    let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                    t.extend_from_slice(&f.to_le_bytes());
                }
            }
            t.extend([0; 256 + 64 + 256]);
            t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4));
            t.resize(bcpack::TABLES_SIZE, 0);
            let dir = tempfile::tempdir().unwrap().keep();
            std::fs::write(dir.join("tables.bin"), t).unwrap();
            use_bcpack_tables(dir);
        });
    }

    /// Two BC4 blocks from the format's test encoder: endpoints 10, -3 with
    /// indices p -> p & 7, then the same block plus 1 everywhere.
    const BC4_STREAM: [u8; 88] = [
        0, 0, 0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 4, 4, 4, 4, 1, 1, 1, 1, 0x10, 0x10, 0x10, 0x10, 2, 1,
        0, 0, 0, 0, 0, 0, 0, 0, 0x14, 5, 0x20, 0x68, 0xb0, 0xf8, 3, 3, 2, 2, 0x24, 0x24, 0x24,
        0x24, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0x10, 0x10, 0x10, 0x10, 0, 0, 0, 0,
        0x20, 0x68, 0xb0, 0xf8, 0x24, 0x24, 0x24, 0x24, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// What `BC4_STREAM` unpacks to.
    fn bc4_blocks() -> [u8; 16] {
        let code = [0u64, 2, 3, 4, 5, 6, 7, 1];
        let block = |e0: u64, e1: u64, add: usize| {
            let bits = (0..16).fold(0, |a, p| a | code[(p + add) & 7] << (16 + 3 * p));
            (e0 | e1 << 8 | bits).to_le_bytes()
        };
        let mut out = [0; 16];
        out[..8].copy_from_slice(&block(138, 125, 0));
        out[8..].copy_from_slice(&block(139, 126, 1));
        out
    }

    #[test]
    fn bcpack_requests_unpack_into_the_destination() {
        with_test_tables();
        let mut contents = pattern(100);
        contents.extend_from_slice(&BC4_STREAM);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    #[test]
    fn a_closed_queue_completes_nothing() {
        let (_dir, file) = file_with(&pattern(64));
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x40);
        void(queue, 0x30);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(result(array, 0), E_PENDING);
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn physical_page_destinations() {
        use crate::modules::xmem;
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()),
            1
        );
        // Where the title would see them: a reservation of 64 KiB pages.
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()),
            mapped
        );

        let plain = pattern(100);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            pages.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        r.page_offset = (PAGE - 40) as u64; // across the page boundary
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        // SAFETY: both pages are mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE - 40), 100) };
        assert_eq!(seen, plain);
    }
    #[test]
    fn zlib_into_pages_in_place_and_across_allocations() {
        use crate::modules::xmem;
        let allocate = |n: usize| {
            let (mut pages, mut given) = (vec![0usize; n], n);
            assert_eq!(
                xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
                1
            );
            pages
        };
        let (a, b) = (allocate(3), allocate(1));
        let plain = pattern(2 * PAGE + 100);
        let packed = compress_zlib(&plain);
        // One allocation's pages in order (one window), then pages of two
        // (through a buffer), both from 50 bytes into the first.
        let mut destinations = [a.clone(), vec![a[0], a[1], b[0]]];
        let (queue, array) = (new_queue(1), status_array(1));
        for pages in &mut destinations {
            let mut r = request(
                ZLIB | PAGE_DESTINATION | MEMORY_SOURCE,
                pages.as_mut_ptr().cast(),
                plain.len(),
                packed.as_ptr().cast(),
                0,
                packed.len(),
            );
            r.page_offset = 50;
            enqueue(queue, &r);
        }
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        for pages in &destinations {
            let mapped = xmem::XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                0x2000 | 0x2040_0000, // reserve, 64 KiB pages
                0,
                0x04,
            );
            assert!(!mapped.is_null());
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, pages.as_ptr()),
                mapped
            );
            // SAFETY: all three pages are mapped read-write.
            let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), 3 * PAGE) };
            assert!(seen[..50].iter().all(|&b| b == 0));
            assert_eq!(seen[50..50 + plain.len()], plain);
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, std::ptr::null()),
                mapped
            );
        }
        assert_eq!(xmem::XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(xmem::XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn zlib_inflate_handles_short_exact_empty_and_bad_streams() {
        let plain = pattern(65_537);
        let packed = compress_zlib(&plain);

        // Exact fit.
        let mut exact = vec![0u8; plain.len()];
        assert_eq!(inflate(&packed, &mut exact), Ok(plain.len()));
        assert_eq!(exact, plain);

        // Short stream into a larger buffer passes and returns bytes written;
        // guard bytes outside the slice passed to `inflate` stay untouched.
        let mut larger = vec![0xAA; plain.len() + 64];
        assert_eq!(
            inflate(&packed, &mut larger[..plain.len() + 32]),
            Ok(plain.len())
        );
        assert_eq!(&larger[..plain.len()], &plain[..]);
        assert!(larger[plain.len() + 32..].iter().all(|&b| b == 0xAA));

        // Empty valid stream passes for empty or non-empty destinations.
        let empty = compress_zlib(&[]);
        assert_eq!(inflate(&empty, &mut []), Ok(0));
        let mut scratch = [0x55u8; 4];
        assert_eq!(inflate(&empty, &mut scratch), Ok(0));

        // Oversized stream (destination too small, including empty) fails.
        let mut small = vec![0u8; plain.len() - 1];
        assert_eq!(inflate(&packed, &mut small), Err(INVALID_DATA));
        assert_eq!(inflate(&packed, &mut []), Err(INVALID_DATA));

        // Truncated stream (missing trailer or payload bytes) fails.
        let mut out = vec![0u8; plain.len()];
        assert_eq!(
            inflate(&packed[..packed.len() - 1], &mut out),
            Err(INVALID_DATA)
        );
        assert_eq!(
            inflate(&packed[..packed.len() / 2], &mut out),
            Err(INVALID_DATA)
        );
        assert_eq!(inflate(&[], &mut out), Err(INVALID_DATA));

        // Corrupt Adler-32 trailer fails.
        let mut bad_adler = packed.clone();
        *bad_adler.last_mut().unwrap() ^= 1;
        assert_eq!(inflate(&bad_adler, &mut out), Err(INVALID_DATA));

        // Corrupt header/payload fails, and subsequent valid inflate on the
        // same thread still succeeds (verifies thread-local state reset).
        let mut bad_body = packed.clone();
        bad_body[2] ^= 0xFF;
        assert_eq!(inflate(&bad_body, &mut out), Err(INVALID_DATA));
        assert_eq!(inflate(&packed, &mut out), Ok(plain.len()));
        assert_eq!(out, plain);
    }

    /// A D3D12 fence of ours, as the title's device makes it.
    fn d3d12_fence() -> usize {
        type CreateFence = extern "system" fn(usize, u64, u32, *const [u8; 16], *mut usize) -> HRESULT;
        let mut device = std::ptr::null();
        let version = victory_gpu::device::CHECKED_VERSION;
        assert_eq!(victory_gpu::device::create(std::ptr::null(), &version, &victory_gpu::device::IID, &mut device), S_OK);
        let device = device as usize;
        // ID3D12Fence.
        let iid = victory_gpu::object::guid(0x0a753dcf, 0xc4d8, 0x4b91, [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76]);
        let mut fence = 0;
        assert_eq!(com::<CreateFence>(device, 0x120)(device, 0, 0, &iid, &mut fence), S_OK);
        fence
    }

    fn completed(fence: usize) -> u64 {
        com::<extern "system" fn(usize) -> u64>(fence, 0x40)(fence)
    }

    /// The tables reach past every slot a title is known to call, so a
    /// newer method logs instead of jumping through what follows them.
    #[test]
    fn method_tables_are_padded() {
        assert!(QUEUE_VTABLE.0.len() >= 16);
        assert!(FILE_VTABLE.0.len() >= 12);
        assert!(STATUS_VTABLE.0.len() >= 8);
        let queue = new_queue(1);
        let set_event: extern "system" fn(*mut c_void, *mut c_void) -> HRESULT = call(queue, 0x60);
        assert_eq!(set_event(queue, std::ptr::null_mut()), E_NOTIMPL);
        void(queue, 0x40);
    }

    /// EnqueueSignal sets the fence once every request enqueued before it is
    /// done, in queue order, and closes the failure window as a status
    /// entry does.
    #[test]
    fn a_signal_is_set_once_the_reads_before_it_are_done() {
        let data = pattern(64);
        let (_dir, file) = file_with(&data);
        let fence = d3d12_fence();
        let (queue, array) = (new_queue(0), status_array(1));
        let signal: extern "system" fn(*mut c_void, usize, u64) = call(queue, 0x28);
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        // Past the end of the file: fails.
        let mut bad = [0u8; 16];
        enqueue(queue, &request(0, bad.as_mut_ptr().cast(), 16, file, 1 << 20, 16));
        signal(queue, fence, 5);
        enqueue_status(queue, array, 0);
        assert_eq!(completed(fence), 0, "not before the submit");
        void(queue, 0x30);
        let start = Instant::now();
        while completed(fence) < 5 {
            assert!(start.elapsed() < Duration::from_secs(10), "never signalled");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(out, data[..16]);
        // The failure was before the fence: not this entry's.
        assert_eq!(wait(array, 0), S_OK);
        void(queue, 0x40);
        com::<extern "system" fn(usize) -> u32>(fence, 0x10)(fence);
    }

    /// GetErrorEvent, RetrieveErrorRecord and Query answer through their
    /// real signatures.
    #[test]
    fn errors_are_reported_and_the_queue_described() {
        let data = pattern(64);
        let (_dir, file) = file_with(&data);
        let (queue, array) = (new_queue(0), status_array(1));
        let event: extern "system" fn(*mut c_void) -> *mut c_void = call(queue, 0x48);
        let record: extern "system" fn(*mut c_void, *mut [u32; 8]) = call(queue, 0x50);
        let query: extern "system" fn(*mut c_void, *mut QueueInfo) = call(queue, 0x58);
        let handle = event(queue);
        assert!(!handle.is_null());
        assert_eq!(event(queue), handle, "the queue's one event");
        // SAFETY (below): our event.
        let set = || unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(handle, 0) } == 0;
        assert!(!set());
        let mut r = [0xffff_ffff_u32; 8];
        record(queue, &mut r);
        assert_eq!((r[0], r[2], r[3] as i32), (0, 0, -1), "no failure");

        let mut info: QueueInfo = unsafe { std::mem::zeroed() };
        enqueue(queue, &request(0, std::ptr::null_mut(), 16, file, 1 << 20, 16));
        query(queue, &mut info);
        assert_eq!((info.source_type, info.capacity), (0, 0x80));
        assert_eq!(text(info.name), "test");
        assert_eq!(info.empty_slots, 0x80 - 2);

        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        let failed = wait(array, 0);
        assert!(failed < 0);
        assert!(set(), "set at the failure");
        record(queue, &mut r);
        assert_eq!((r[0], r[2] as i32, r[3]), (1, failed, 0));
        assert!(!set(), "reset by the retrieve");
        record(queue, &mut r);
        assert_eq!(r[0], 0);
        void(queue, 0x40);
        assert!(event(queue).is_null(), "closed");
    }

    /// The legacy CreateQueue (factory 0x18) takes the description without
    /// options; QueryInterface answers for IUnknown and nulls `*out`
    /// otherwise, and so does DStorageGetFactory for an unknown id.
    #[test]
    fn the_legacy_queue_creation_and_query_interface() {
        let data = pattern(64);
        let (_dir, file) = file_with(&data);
        let create: extern "system" fn(*mut c_void, *const u8, *const Guid, Out) -> HRESULT = call(factory(), 0x18);
        // DSTORAGE_QUEUE_DESC: source type, capacity, priority, name.
        let mut desc = [0u8; 0x18];
        desc[8..10].copy_from_slice(&64u16.to_le_bytes());
        desc[16..].copy_from_slice(&(c"old".as_ptr() as usize).to_le_bytes());
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), desc.as_ptr(), std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, data[..16]);

        type Query = extern "system" fn(*mut c_void, *const Guid, Out) -> HRESULT;
        let other = Guid::new(1, 2, 3, [4; 8]);
        for object in [factory(), queue, array] {
            let mut found = std::ptr::null_mut();
            assert_eq!(call::<Query>(object, 0)(object, &IUNKNOWN, &mut found), S_OK);
            assert_eq!(found, object);
            let mut found = object;
            assert_eq!(call::<Query>(object, 0)(object, &other, &mut found), E_NOINTERFACE);
            assert!(found.is_null());
        }
        let mut found = factory();
        assert_eq!(call::<Query>(found, 0)(found, &FACTORY, &mut found), S_OK);
        assert_eq!(found, factory());
        let mut f = factory();
        assert_eq!(DStorageGetFactory(&other, &mut f), E_NOINTERFACE);
        assert!(f.is_null());
        void(queue, 0x40);
        void(queue, 0x10); // the reference QueryInterface took
    }
}
