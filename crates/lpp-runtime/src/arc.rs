//! The ARC core of the L++ runtime (Phase 6B.1).
//!
//! Rust re-implementation of the `lpp_runtime.c` ARC primitives with
//! **identical ABI**: same header layout, same immortal sentinel, same
//! memory ordering (acq_rel atomic retain/release, relaxed local fast
//! path), same generation protocol for weak handles, same allocator
//! (libc calloc/free with bounded reuse of small plain blocks). The v1 C
//! runtime remains the behavioral reference — see
//! `tests/runtime_gate.rs`, which runs differential sequences against
//! both implementations.

use std::cell::Cell;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use libc::{c_void, calloc, free};

use crate::layout::{
    ARC_CYCLE_FLAGS_OFFSET, ARC_DESTRUCTOR_PREFIX_SIZE, ARC_FLAG_COLLECTIBLE, ARC_FLAG_HAS_DTOR,
    ARC_GENERATION_OFFSET, ARC_HEADER_SIZE, ARC_IMMORTAL, ARC_MAGIC, ARC_MAGIC_OFFSET,
    ARC_REFCOUNT_OFFSET, EMPTY_STR_BLOB_WORDS, EMPTY_STR_PAYLOAD_WORD, MIN_VALID_ADDR,
};

/// Monotonic source of object generations. Internal to the runtime — the v1
/// C reference keeps it `static` (unexported), and generated objects reach
/// generations only through `lpp_weak_generation`, never this global, so it
/// is deliberately NOT part of the exported ABI. First allocation gets
/// generation 2 (starting at 1) — the same off-by-one
/// the C runtime has, deliberately.
// Only the low word is public. Keep the epoch internally to reject stale
// allocation records even if another thread frees and recycles the address.
static GENERATION_COUNTER: AtomicU64 = AtomicU64::new(1);

// Reserve the last epoch for uncached allocation. The public generation
// keeps wrapping, but a TLS size record can never become valid again.
const UNCACHED_EPOCH: u64 = (u32::MAX as u64) << 32;

fn advance_generation(current: u64) -> u64 {
    current.checked_add(1).unwrap_or(UNCACHED_EPOCH)
}

fn next_generation() -> u64 {
    let previous = GENERATION_COUNTER
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some(advance_generation(n))
        })
        .unwrap();
    advance_generation(previous)
}

// The hidden header lives `ARC_HEADER_SIZE` bytes before the payload.

pub(crate) fn header_of(payload: *const c_void) -> *mut c_void {
    unsafe { payload.cast::<u8>().sub(ARC_HEADER_SIZE) }
        .cast_mut()
        .cast::<c_void>()
}

pub(crate) fn magic_cell(payload: *const c_void) -> *mut AtomicU32 {
    let hdr = header_of(payload).cast::<AtomicU32>();
    unsafe { hdr.add(ARC_MAGIC_OFFSET / 4) }
}

pub(crate) fn refcount_cell(payload: *const c_void) -> *mut AtomicI32 {
    let hdr = header_of(payload).cast::<AtomicI32>();
    unsafe { hdr.add(ARC_REFCOUNT_OFFSET / 4) }
}

pub(crate) fn generation_cell(payload: *const c_void) -> *mut AtomicI32 {
    let hdr = header_of(payload).cast::<AtomicI32>();
    unsafe { hdr.add(ARC_GENERATION_OFFSET / 4) }
}

/// The cycle-collector/runtime flags word at offset 12.
pub(crate) fn flags_cell(payload: *const c_void) -> *mut AtomicU32 {
    let hdr = header_of(payload).cast::<AtomicU32>();
    unsafe { hdr.add(ARC_CYCLE_FLAGS_OFFSET / 4) }
}

/// Read the optional destructor and allocation base from one flags-word load.
pub(crate) unsafe fn destructor_and_allocation_base(
    payload: *const c_void,
) -> (Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void) {
    let header = header_of(payload).cast::<u8>();
    let flags = unsafe { (*flags_cell(payload)).load(Ordering::Acquire) };
    if flags & ARC_FLAG_HAS_DTOR != 0 {
        let base = unsafe { header.sub(ARC_DESTRUCTOR_PREFIX_SIZE) };
        let cell = base.cast::<Option<unsafe extern "C" fn(*mut c_void)>>();
        (unsafe { *cell }, base.cast::<c_void>())
    } else {
        (None, header.cast::<c_void>())
    }
}

pub(crate) unsafe fn destructor_of(
    payload: *const c_void,
) -> Option<unsafe extern "C" fn(*mut c_void)> {
    unsafe { destructor_and_allocation_base(payload).0 }
}

/// Allocation base, including the optional destructor prefix.
#[cfg(test)]
pub(crate) unsafe fn allocation_base(payload: *const c_void) -> *mut c_void {
    unsafe { destructor_and_allocation_base(payload).1 }
}

pub(crate) fn is_immortal(payload: *const c_void) -> bool {
    let rc = unsafe { (*refcount_cell(payload)).load(Ordering::Relaxed) };
    rc as u32 == ARC_IMMORTAL
}

/// Mirrors C `lpp__is_valid_arc_ptr`: non-null, 8-aligned, beyond the guard
/// pages, and a live magic in the hidden header.
pub(crate) fn is_valid_arc_ptr(ptr: *const c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    let addr = ptr as usize;
    if !addr.is_multiple_of(8) || addr < MIN_VALID_ADDR {
        return false;
    }
    let magic = unsafe { (*magic_cell(ptr)).load(Ordering::Acquire) };
    magic == ARC_MAGIC
}

// The compact ABI has no size field. Track a small window of allocations
// on this thread, and fall back to libc for misses (including remote drops).
// Recent entries are non-owning addresses and are never dereferenced.
const CACHE_CLASSES: usize = 8;
const CACHE_DEPTH: usize = 8;
const RECENT: usize = 2 * CACHE_DEPTH;
#[derive(Clone, Copy)]
struct Allocation {
    address: usize,
    generation: u64,
    class: usize,
}

struct PlainBlocks {
    free: [[Cell<*mut c_void>; CACHE_DEPTH]; CACHE_CLASSES],
    lengths: [Cell<usize>; CACHE_CLASSES],
    recent: [Cell<Option<Allocation>>; RECENT],
}

impl PlainBlocks {
    fn pop(&self, index: usize) -> *mut c_void {
        let len = &self.lengths[index];
        let Some(top) = len.get().checked_sub(1) else {
            return std::ptr::null_mut();
        };
        len.set(top);
        self.free[index][top].take()
    }

    fn push(&self, index: usize, base: *mut c_void) -> bool {
        let len = &self.lengths[index];
        let top = len.get();
        if top >= CACHE_DEPTH {
            return false;
        }
        self.free[index][top].set(base);
        len.set(top + 1);
        true
    }
}

impl Drop for PlainBlocks {
    fn drop(&mut self) {
        for slot in self.free.iter().flatten() {
            unsafe { free(slot.get()) };
        }
    }
}

thread_local! {
    // Eight blocks per size class, at most 3328 bytes plus allocator overhead.
    static PLAIN_BLOCKS: PlainBlocks = const { PlainBlocks {
        free: [const { [const { Cell::new(std::ptr::null_mut()) }; CACHE_DEPTH] }; CACHE_CLASSES],
        lengths: [const { Cell::new(0) }; CACHE_CLASSES],
        recent: [const { Cell::new(None) }; RECENT],
    }};
}

/// Allocate an ARC object with an optional type-specific destructor.
///
/// The common header is 16 bytes. When a destructor exists, its 8-byte
/// function pointer is stored immediately before that header, preserving a
/// total 24-byte prefix for destructor-bearing objects. No-destructor objects
/// (including ordinary strings) use only 16 bytes. The returned payload stays
/// a plain pointer, and all ARC entry points use the common header.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_alloc_with_destructor(
    size: i64,
    destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) -> *mut c_void {
    let payload_size = size.max(0) as usize;
    let has_destructor = destructor.is_some();
    let destructor_prefix = if has_destructor {
        ARC_DESTRUCTOR_PREFIX_SIZE
    } else {
        0
    };
    let Some(total_size) = ARC_HEADER_SIZE
        .checked_add(destructor_prefix)
        .and_then(|prefix| prefix.checked_add(payload_size))
    else {
        return std::ptr::null_mut();
    };
    let small = !has_destructor
        && (1..=CACHE_CLASSES * 8).contains(&payload_size)
        && payload_size.is_multiple_of(8);
    // Pop and record under one TLS lookup. During TLS teardown use libc
    // directly, just as for large or destructor-bearing allocations.
    let cached = small.then(|| {
        PLAIN_BLOCKS.try_with(|cache| {
            let class = payload_size / 8 - 1;
            let block = cache.pop(class);
            let base = if block.is_null() {
                unsafe { calloc(1, total_size) }
            } else {
                // The header stays invalid until the fresh generation is installed.
                let payload = unsafe { block.cast::<u8>().add(ARC_HEADER_SIZE) };
                unsafe {
                    match payload_size {
                        8 => payload.write_bytes(0, 8),
                        16 => payload.write_bytes(0, 16),
                        24 => payload.write_bytes(0, 24),
                        32 => payload.write_bytes(0, 32),
                        _ => payload.write_bytes(0, payload_size),
                    }
                }
                block
            };
            if base.is_null() {
                return (base, 0);
            }
            let generation = next_generation();
            if generation < UNCACHED_EPOCH {
                cache.recent[generation as usize % RECENT].set(Some(Allocation {
                    address: base as usize,
                    generation,
                    class,
                }));
            }
            (base, generation)
        })
    });
    let (base, generation) = if let Some(Ok(pair)) = cached {
        pair
    } else {
        let base = unsafe { calloc(1, total_size) };
        if base.is_null() {
            return std::ptr::null_mut();
        }
        (base, next_generation())
    };
    if base.is_null() {
        return std::ptr::null_mut();
    }
    let header_base = unsafe { base.cast::<u8>().add(destructor_prefix) };
    let payload = unsafe { header_base.add(ARC_HEADER_SIZE) }.cast::<c_void>();
    unsafe {
        (*refcount_cell(payload)).store(1, Ordering::Relaxed);
        (*generation_cell(payload)).store(generation as i32, Ordering::Relaxed);
        (*flags_cell(payload)).store(
            if has_destructor { ARC_FLAG_HAS_DTOR } else { 0 },
            Ordering::Relaxed,
        );
        if let Some(dtor) = destructor {
            let cell = header_base
                .sub(ARC_DESTRUCTOR_PREFIX_SIZE)
                .cast::<Option<unsafe extern "C" fn(*mut c_void)>>();
            cell.write(Some(dtor));
        }
        (*magic_cell(payload)).store(ARC_MAGIC, Ordering::Release);
    }
    payload
}

/// Backwards-compatible allocation with no destructor.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_alloc(size: i64) -> *mut c_void {
    unsafe { lpp_arc_alloc_with_destructor(size, None) }
}

/// Increment the refcount. No-op for NULL, foreign, or immortal pointers.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_retain(ptr: *mut c_void) {
    if !is_valid_arc_ptr(ptr) || is_immortal(ptr) {
        return;
    }
    unsafe { (*refcount_cell(ptr)).fetch_add(1, Ordering::AcqRel) };
}

/// Decrement the refcount. Frees (generation bump, magic clear, destructor,
/// then deallocation) when it reaches zero.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_release(ptr: *mut c_void) {
    unsafe { release_arc(ptr, Ordering::AcqRel) };
}

/// Collectible releases keep the object (and any descendant releases from
/// its destructor) inside the collector's mutator exclusion lock.
#[inline(always)]
unsafe fn release_arc(ptr: *mut c_void, ordering: Ordering) {
    if !is_valid_arc_ptr(ptr) {
        return;
    }
    let rc = unsafe { &*refcount_cell(ptr) };
    let count = rc.load(Ordering::Acquire);
    if count as u32 == ARC_IMMORTAL {
        return;
    }
    let is_collectible =
        unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) } & ARC_FLAG_COLLECTIBLE != 0;
    // A retain requires an existing owner. Weak views only validate a
    // borrow, never upgrade to an owner. With the sole reference and no
    // collector there can be no competing writer. Acquire pairs with the
    // last sibling's release before the destructor reads the payload.
    if !is_collectible && count == 1 {
        rc.store(0, Ordering::Release);
        unsafe { drop_arc(ptr) };
        return;
    }
    let _collector_guard = is_collectible.then(crate::collect::enter_collectible_mutator);
    // Buffer while this caller still owns a strong reference. A sibling
    // thread releasing the last reference cannot free the header under us.
    if is_collectible && unsafe { (*refcount_cell(ptr)).load(Ordering::Acquire) } > 1 {
        crate::collect::note_possible_root_buffer(ptr);
    }
    if unsafe { (*refcount_cell(ptr)).fetch_sub(1, ordering) } == 1 {
        unsafe { drop_arc(ptr) };
    }
}

/// Hold a live object's traceable edges stable while mutating them.
pub(crate) fn guard_collectible_edges(
    ptr: *mut c_void,
) -> Option<crate::collect::CollectorReadGuard> {
    if ptr.is_null() {
        return None;
    }
    let flags = unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) };
    (flags & ARC_FLAG_COLLECTIBLE != 0).then(crate::collect::enter_collectible_mutator)
}

/// Replace an owned aggregate edge, transferring the caller's new reference
/// into the field. The old reference is released only after it has left the graph.
///
/// # Safety
/// The live owner must have a managed pointer field at the given byte offset.
/// The caller must already own one counted reference to the new value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_replace_owned(
    owner: *mut c_void,
    offset: usize,
    value: *mut c_void,
) {
    let slot = unsafe { owner.cast::<u8>().add(offset).cast::<*mut c_void>() };
    let old = {
        let _guard = guard_collectible_edges(owner);
        let old = unsafe { slot.read_unaligned() };
        unsafe { slot.write_unaligned(value) };
        old
    };
    unsafe { lpp_arc_release(old) };
}

/// Free-path tail shared by both release variants: capture the optional
/// prefix information, bump the generation before freeing, invalidate the
/// common header, run the destructor exactly once, then free the true block
/// base (which may precede the common header by eight bytes).
unsafe fn drop_arc(ptr: *mut c_void) {
    lpp__runtime_drop_count.fetch_add(1, Ordering::Relaxed);
    let flags = unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) };
    if flags & ARC_FLAG_COLLECTIBLE != 0 {
        crate::collect::deregister(ptr);
    }
    revoke_weak(ptr);
    let (destructor, base) = unsafe { destructor_and_allocation_base(ptr) };
    unsafe {
        // Only the final owner can invalidate the generation. Weak readers
        // still see an atomic release store, without a locked read-modify-write.
        let generation = (*generation_cell(ptr)).load(Ordering::Relaxed);
        (*generation_cell(ptr)).store(generation.wrapping_add(1), Ordering::Release);
        (*magic_cell(ptr)).store(0, Ordering::Release);
        if let Some(f) = destructor {
            f(ptr);
        } else if flags & ARC_FLAG_COLLECTIBLE == 0 {
            let cached = PLAIN_BLOCKS.try_with(|cache| {
                let Some(entry) = cache.recent[generation as usize % RECENT].take() else {
                    return false;
                };
                if entry.address != base as usize
                    || entry.generation as i32 != generation
                    || entry.generation >> 32 != GENERATION_COUNTER.load(Ordering::Relaxed) >> 32
                {
                    return false;
                }
                cache.push(entry.class, base)
            });
            if cached == Ok(true) {
                return;
            }
        }
        free(base);
    }
}

/// Thread-local ARC fast path: identical semantics to [`lpp_arc_retain`]
/// with relaxed ordering, emitted by the compiler for programs proven
/// single-threaded (no `spawn`).
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_retain_local(ptr: *mut c_void) {
    if !is_valid_arc_ptr(ptr) || is_immortal(ptr) {
        return;
    }
    unsafe { (*refcount_cell(ptr)).fetch_add(1, Ordering::Relaxed) };
}

/// Thread-local release: relaxed ordering, same free contract.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_release_local(ptr: *mut c_void) {
    unsafe { release_arc(ptr, Ordering::Relaxed) };
}

mod weak {
    use libc::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard};

    // Lookup must never probe a freed header. Only addresses handed out by
    // lpp_weak_generation are registered. Serialization is per shard, and
    // the lock is never held across a callback or a destructor.
    struct Shard {
        active: AtomicBool,
        addresses: Mutex<Vec<usize>>,
    }

    static IN_USE: AtomicBool = AtomicBool::new(false);

    fn shard(ptr: *const c_void) -> &'static Shard {
        static SHARDS: [Shard; 1024] = [const {
            Shard {
                active: AtomicBool::new(false),
                addresses: Mutex::new(Vec::new()),
            }
        }; 1024];
        &SHARDS[((ptr as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize]
    }

    pub(super) fn register(ptr: *mut c_void) {
        if !IN_USE.load(Ordering::Acquire) {
            IN_USE.store(true, Ordering::Release);
        }
        let shard = shard(ptr);
        let mut addresses = shard.addresses.lock().unwrap_or_else(|e| e.into_inner());
        if !addresses.contains(&(ptr as usize)) {
            addresses.push(ptr as usize);
            shard.active.store(true, Ordering::Release);
        }
    }

    pub(super) fn guard(ptr: *mut c_void) -> Option<MutexGuard<'static, Vec<usize>>> {
        let addresses = shard(ptr)
            .addresses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        addresses.contains(&(ptr as usize)).then_some(addresses)
    }

    // Registration requires an owner, so publication precedes the final
    // release. Avoid the lock when no handle could refer to this object.
    #[inline(always)]
    pub(crate) fn revoke(ptr: *mut c_void) {
        if IN_USE.load(Ordering::Acquire) {
            remove(ptr);
        }
    }

    #[inline(never)]
    fn remove(ptr: *mut c_void) {
        let shard = shard(ptr);
        if shard.active.load(Ordering::Acquire) {
            let mut addresses = shard.addresses.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = addresses.iter().position(|&addr| addr == ptr as usize) {
                addresses.swap_remove(index);
                shard.active.store(!addresses.is_empty(), Ordering::Release);
            }
        }
    }
}
pub(crate) use weak::revoke as revoke_weak;

/// The current generation of a live object (for weak handles). Immortal
/// objects report the sentinel itself; invalid pointers report 0.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_weak_generation(ptr: *mut c_void) -> i64 {
    if !is_valid_arc_ptr(ptr) {
        return 0;
    }
    weak::register(ptr);
    if is_immortal(ptr) {
        return ARC_IMMORTAL as i64;
    }
    i64::from(unsafe { (*generation_cell(ptr)).load(Ordering::Acquire) })
}

/// Resolve a handle issued by `lpp_weak_generation`, or return zero for
/// an expired, invalid or unset handle.
///
/// # Safety
///
/// A successful lookup is a borrow. The caller must keep the source
/// alive while using the result, as required by the L++ slice ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_weak_get(raw: i64, expected_generation: i64) -> i64 {
    let ptr = raw as *mut c_void;
    if raw == 0 || expected_generation == 0 {
        return 0;
    }
    let Some(_guard) = weak::guard(ptr) else {
        return 0;
    };
    if !is_valid_arc_ptr(ptr) {
        return 0;
    }
    if is_immortal(ptr) {
        return if expected_generation == ARC_IMMORTAL as i64 {
            raw
        } else {
            0
        };
    }
    let now = i64::from(unsafe { (*generation_cell(ptr)).load(Ordering::Acquire) });
    if now != expected_generation {
        return 0;
    }
    raw
}

/// The shared immortal empty string: one 16-aligned blob whose first two
/// words hold the magic/immortal constants, payload `""` at word 4.
#[repr(align(16))]
pub struct EmptyStrBlob(pub [u32; EMPTY_STR_BLOB_WORDS]);

#[unsafe(no_mangle)]
pub static lpp__empty_str_blob: EmptyStrBlob =
    EmptyStrBlob([ARC_MAGIC, ARC_IMMORTAL, 0, 0, 0, 0, 0, 0]);

/// Pointer to the (empty) payload of the immortal empty-string blob.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_empty_str() -> *mut c_void {
    let base = lpp__empty_str_blob.0.as_ptr() as *mut u8;
    unsafe { base.add(EMPTY_STR_PAYLOAD_WORD * 4) }.cast::<c_void>()
}

/// An ARC-managed closure payload is two pointer-sized words:
/// `[code pointer, environment pointer]`. The code pointer is non-owning;
/// the environment is an owned ARC reference released here.
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_closure_destroy(closure: *mut c_void) {
    if closure.is_null() {
        return;
    }
    let parts = closure as *mut *mut c_void;
    unsafe {
        lpp_arc_release(*parts.add(1));
    }
}

/// Trace for a closure capsule: the environment pointer is its one
/// owned ARC child (mirrors `lpp_closure_destroy`).
///
/// # Safety
///
/// Caller must uphold the L++ ARC ABI; any non-null pointer must refer to a live ARC payload allocated by this runtime (or an immortal sentinel) and any destructor callback must be valid for the payload.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_closure_trace(closure: *mut c_void, ctx: *mut c_void) {
    if closure.is_null() {
        return;
    }
    let parts = closure as *mut *mut c_void;
    unsafe {
        crate::collect::lpp_trace_visit(ctx, *parts.add(1));
    }
}

/// Observability hook for the differential gates: how many ARC drops have
/// run in this process. Not part of the v1 ABI (the C reference counts
/// destructors through its own test shim), so the name is internal.
#[unsafe(no_mangle)]
pub static lpp__runtime_drop_count: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The v1 C reference produces this exact fingerprint for the ARC
    /// scenario (pinned in `tests/runtime_gate.rs`). Bool fields are printed
    /// as 1/0 to match C's `%d`, so the two runtimes are byte-comparable.
    const GOLDEN: &str = "A genpos=1 live=1 drops=1 dead=1 B drops=1 emptypos=1";

    static DTOR_COUNT: AtomicUsize = AtomicUsize::new(0);

    /// The destructor-count tests share one process-global counter, so they
    /// must not run concurrently. Each grabs this lock for its duration.
    static SERIAL: Mutex<()> = Mutex::new(());

    unsafe extern "C" fn test_destructor(_payload: *mut c_void) {
        DTOR_COUNT.fetch_add(1, Ordering::Relaxed);
    }

    fn b2i(b: bool) -> i32 {
        i32::from(b)
    }

    fn scenario_fingerprint() -> String {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        DTOR_COUNT.store(0, Ordering::Relaxed);
        unsafe {
            let a = lpp_arc_alloc_with_destructor(32, Some(test_destructor));
            let ga = lpp_weak_generation(a);
            let live = lpp_weak_get(a as i64, ga) == a as i64;
            let mut out = format!("A genpos={} live={} ", b2i(ga > 0), b2i(live));
            lpp_arc_retain(a);
            lpp_arc_release(a);
            lpp_arc_release(a);
            let dead = lpp_weak_get(a as i64, ga) == 0;
            out.push_str(&format!(
                "drops={} dead={} ",
                DTOR_COUNT.load(Ordering::Relaxed),
                b2i(dead)
            ));
            let b = lpp_arc_alloc(16);
            lpp_arc_retain_local(b);
            lpp_arc_release_local(b);
            lpp_arc_release_local(b);
            let e = lpp_empty_str();
            lpp_arc_retain(e);
            lpp_arc_release(e);
            let epos = lpp_weak_generation(e) == 0x4152_4331_i64;
            out.push_str(&format!(
                "B drops={} emptypos={}",
                DTOR_COUNT.load(Ordering::Relaxed),
                b2i(epos)
            ));
            out
        }
    }

    #[test]
    fn generation_epoch_cannot_wrap_back_into_cache() {
        assert_eq!(advance_generation(u32::MAX as u64), 1 << 32);
        assert_eq!(advance_generation(u64::MAX), UNCACHED_EPOCH);
    }

    #[test]
    fn plain_cache_reinitializes_each_size_and_rejects_stale_weak_handles() {
        unsafe {
            for size in (8..=64).step_by(8) {
                let first = lpp_arc_alloc(size);
                first.cast::<u8>().write_bytes(0xab, size as usize);
                let generation = lpp_weak_generation(first);
                lpp_arc_release(first);
                assert_eq!(lpp_weak_get(first as i64, generation), 0);
                let next = lpp_arc_alloc(size);
                assert_eq!(first, next);
                assert_ne!(generation, lpp_weak_generation(next));
                assert_eq!(lpp_weak_get(first as i64, generation), 0);
                assert!(
                    std::slice::from_raw_parts(next.cast::<u8>(), size as usize)
                        .iter()
                        .all(|&b| b == 0)
                );
                lpp_arc_release_local(next);
            }
        }
    }

    #[test]
    fn plain_cache_reuses_a_burst_in_reverse_order() {
        // Exercise the LIFO directly. Concurrent allocations can legitimately
        // evict size records from the generation-indexed recent window.
        PLAIN_BLOCKS.with(|cache| {
            let blocks = [(); CACHE_DEPTH].map(|_| unsafe { calloc(1, ARC_HEADER_SIZE + 24) });
            for p in blocks {
                assert!(!p.is_null());
                assert!(cache.push(2, p));
            }
            for p in blocks.into_iter().rev() {
                assert_eq!(cache.pop(2), p);
                unsafe { free(p) };
            }
            assert!(cache.pop(2).is_null());
        });
    }

    #[test]
    fn scenario_fingerprint_is_golden() {
        assert_eq!(
            scenario_fingerprint(),
            GOLDEN,
            "Rust runtime diverges from the C reference"
        );
    }

    #[test]
    fn arc_retain_release_accounting() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        DTOR_COUNT.store(0, Ordering::Relaxed);
        unsafe {
            let p = lpp_arc_alloc_with_destructor(32, Some(test_destructor));
            assert!(!p.is_null());
            let g = lpp_weak_generation(p);
            assert!(g > 0, "fresh object must have a nonzero generation");
            assert_eq!(
                lpp_weak_get(p as i64, g),
                p as i64,
                "live weak handle resolves"
            );

            // rc 1 -> 3 -> 2 -> 1 -> 0: destructor fires exactly once, at the end.
            lpp_arc_retain(p);
            lpp_arc_retain(p);
            lpp_arc_release(p);
            assert_eq!(DTOR_COUNT.load(Ordering::Relaxed), 0, "alive at rc 2");
            lpp_arc_release(p);
            assert_eq!(DTOR_COUNT.load(Ordering::Relaxed), 0, "alive at rc 1");
            lpp_arc_release(p);
            assert_eq!(DTOR_COUNT.load(Ordering::Relaxed), 1, "freed at rc 0");

            // A stale weak handle must not resolve (generation bumped at free).
            assert_eq!(lpp_weak_get(p as i64, g), 0, "stale weak handle rejects");
        }
    }

    #[test]
    fn no_destructor_uses_compact_header_and_destructor_uses_prefix() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        DTOR_COUNT.store(0, Ordering::Relaxed);
        unsafe {
            let compact = lpp_arc_alloc(7);
            let compact_header = header_of(compact);
            assert_eq!(compact as usize - compact_header as usize, ARC_HEADER_SIZE);
            assert_eq!(allocation_base(compact), compact_header);
            assert_eq!(
                (*flags_cell(compact)).load(Ordering::Relaxed) & ARC_FLAG_HAS_DTOR,
                0
            );
            lpp_arc_release(compact);

            let extended = lpp_arc_alloc_with_destructor(7, Some(test_destructor));
            let extended_header = header_of(extended);
            assert_eq!(
                extended as usize - extended_header as usize,
                ARC_HEADER_SIZE
            );
            assert_eq!(
                extended_header as usize - allocation_base(extended) as usize,
                ARC_DESTRUCTOR_PREFIX_SIZE
            );
            assert!(destructor_of(extended).is_some());
            assert_ne!(
                (*flags_cell(extended)).load(Ordering::Relaxed) & ARC_FLAG_HAS_DTOR,
                0
            );
            lpp_arc_release(extended);
            assert_eq!(DTOR_COUNT.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn arc_local_fast_path_matches() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        DTOR_COUNT.store(0, Ordering::Relaxed);
        unsafe {
            let p = lpp_arc_alloc_with_destructor(16, Some(test_destructor));
            lpp_arc_retain_local(p);
            lpp_arc_retain_local(p);
            lpp_arc_release_local(p);
            assert_eq!(DTOR_COUNT.load(Ordering::Relaxed), 0, "alive at rc 2");
            lpp_arc_release_local(p);
            lpp_arc_release_local(p);
            assert_eq!(DTOR_COUNT.load(Ordering::Relaxed), 1, "freed at rc 0");
        }
    }

    #[test]
    fn foreign_and_null_pointers_are_tolerated() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        DTOR_COUNT.store(0, Ordering::Relaxed);
        unsafe {
            lpp_arc_retain(std::ptr::null_mut());
            lpp_arc_release(std::ptr::null_mut());
            assert_eq!(lpp_weak_generation(std::ptr::null_mut()), 0);
            assert_eq!(lpp_weak_get(0, 1), 0);
            assert_eq!(lpp_weak_get(1, 0), 0);

            // Supply an aligned foreign payload with readable prefix bytes,
            // but no ARC magic. The header probe must stay inside the buffer.
            let mut buf = [0u64; 10];
            let p = buf.as_mut_ptr().byte_add(ARC_HEADER_SIZE).cast::<c_void>();
            lpp_arc_retain(p);
            lpp_arc_release(p);
            assert_eq!(DTOR_COUNT.load(Ordering::Relaxed), 0);
            assert_eq!(lpp_weak_generation(p), 0);
            assert_eq!(buf, [0; 10]);
        }
    }

    #[test]
    fn empty_str_is_immortal_and_valid() {
        unsafe {
            let e = lpp_empty_str();
            assert!(!e.is_null());
            let hdr = e.cast::<u8>().sub(ARC_HEADER_SIZE);
            assert_eq!(*(hdr as *const u32), 0x4152_4331, "magic at offset 0");
            assert_eq!(
                *(hdr.add(4) as *const u32),
                0x4152_4331,
                "immortal at offset 4"
            );
            lpp_arc_retain(e);
            lpp_arc_release(e);
            assert_eq!(lpp_weak_generation(e), 0x4152_4331_i64);
            assert_eq!(lpp_weak_get(e as i64, 0x4152_4331_i64), e as i64);
            assert_eq!(lpp_weak_get(e as i64, 42), 0, "wrong generation rejects");
        }
    }

    #[test]
    fn closure_destroy_releases_the_environment() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        DTOR_COUNT.store(0, Ordering::Relaxed);
        unsafe {
            let env = lpp_arc_alloc_with_destructor(8, Some(test_destructor));
            let code = 0x1234usize as *mut c_void;
            let closure = Box::into_raw(Box::new([code, env]));
            lpp_closure_destroy(closure as *mut c_void);
            assert_eq!(
                DTOR_COUNT.load(Ordering::Relaxed),
                1,
                "environment released"
            );
            std::mem::drop(Box::from_raw(closure));
        }
    }
}
