//! Trial-deletion cycle collection for ARC (Bacon & Rajan), the
//! runtime half of L++'s static cycle breaking.
//!
//! The ownership plan (`lpp-ownership`) classifies every type that can
//! participate in a reference cycle as `Shared`. Generated code marks
//! each `Shared` allocation *collectible* here, together with a trace
//! function that enumerates its owned ARC children. Everything else
//! keeps plain refcounting and frees deterministically at zero.
//!
//! Collectible objects are also refcounted normally — an acyclic value
//! of a recursive type frees promptly at zero. Only when a release
//! leaves a collectible object alive can
//! it be part of a garbage cycle, so that release buffers it as a
//! possible cycle root. A collection (threshold-triggered, or explicit
//! via `lpp_arc_collect_cycles`) then proves which buffered subgraphs
//! are referenced solely from themselves and reclaims exactly those.
//!
//! The algorithm never scans roots (no stack walk): liveness is proven
//! from refcounts alone. Trial deletion subtracts one scratch count
//! per edge inside the candidate subgraph; a node whose scratch count
//! stays positive is referenced from outside and keeps its whole
//! reachable subgraph alive. The remainder is freed together, with the
//! magic cleared first so the members' destructors release only
//! references that leave the garbage set.
//!
//! Concurrency: refcounts stay atomic; the registry, the root buffer,
//! and collections are serialized by mutexes, and at most one
//! collection runs at a time. The S2 safety boundary
//! (`docs/Safety_Mission.md`) already excludes unsynchronized
//! cross-thread transfer/mutation of the same graph.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, RwLock, RwLockReadGuard};

use libc::{c_void, free};

use crate::arc::{
    destructor_and_allocation_base, destructor_of, flags_cell, generation_cell, is_immortal,
    is_valid_arc_ptr, lpp__runtime_drop_count, magic_cell, refcount_cell,
};
use crate::layout::{ARC_FLAG_BUFFERED, ARC_FLAG_COLLECTIBLE};

/// Enumerates the owned ARC children of one collectible payload by
/// calling `lpp_trace_visit(ctx, child)` once per owning edge
/// (duplicates included). Generated per aggregate/closure-env by the
/// compiler; the runtime provides `lpp_list_trace`, `lpp_tuple_trace`,
/// `lpp_task_trace`, and `lpp_closure_trace` for its own types.
pub type LppTraceFn = unsafe extern "C" fn(*mut c_void, *mut c_void);

/// Buffered possible roots that trigger an opportunistic collection.
const COLLECT_THRESHOLD: usize = 512;

// The hosted runtime owns the high bits of the flags word. A buffered
// root uses them for a one-based position under the root mutex. The
// exclusive collector drains the buffer before tracing, reusing those
// bits for a one-based trial index. Neither use changes the header size.
const SLOT_SHIFT: u32 = 3;
const FLAGS: u32 = (1 << SLOT_SHIFT) - 1;
#[cfg(not(test))]
const MAX_SLOT: usize = (u32::MAX >> SLOT_SHIFT) as usize;
// Force the overflow path on ordinary test graphs.
#[cfg(test)]
const MAX_SLOT: usize = 63;

fn store_slot(addr: usize, slot: usize, flags: u32) {
    let word = (flags & FLAGS) | ((slot as u32) << SLOT_SHIFT);
    unsafe { (*flags_cell(addr as *mut c_void)).store(word, Ordering::Release) };
}

/// Registered trace function per collectible destructor or payload address.
static REGISTRY: Mutex<Option<HashMap<usize, usize>>> = Mutex::new(None);
/// Freeing a buffered payload removes it under the mutator lock, before its
/// storage can be reused. Track threshold pressure separately so dropping an
/// acyclic candidate doesn't postpone a collection of the remaining roots.
#[derive(Default)]
struct RootBuffer {
    candidates: Vec<usize>,
    buffered_since_collection: usize,
}

static ROOT_BUFFER: LazyLock<Mutex<RootBuffer>> = LazyLock::new(Mutex::default);
/// At most one collection at a time; nested triggers (releases issued
/// by destructors during collection) defer to the next round.
static COLLECTING: AtomicBool = AtomicBool::new(false);
/// Collector-exclusion protocol lock: collectible mutator releases take a
/// shared read lock while trial deletion holds the exclusive write lock.
/// Acyclic (`Owned`) ARC objects never touch this lock.
static COLLECTOR_LOCK: RwLock<()> = RwLock::new(());

thread_local! {
    // Destructor registrations are permanent. The per-object fallback
    // must always register, since those keys can be freed and recycled.
    static LAST_REGISTERED: Cell<usize> = const { Cell::new(0) };
    static IN_COLLECTOR: Cell<bool> = const { Cell::new(false) };
    static MUTATOR_DEPTH: Cell<usize> = const { Cell::new(0) };
    static COLLECTION_REQUESTED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct CollectorReadGuard {
    lock: Option<RwLockReadGuard<'static, ()>>,
}

impl Drop for CollectorReadGuard {
    fn drop(&mut self) {
        MUTATOR_DEPTH.with(|depth| depth.set(depth.get() - 1));
        if let Some(lock) = self.lock.take() {
            drop(lock);
            if COLLECTION_REQUESTED.with(|requested| requested.replace(false)) {
                unsafe { lpp_arc_collect_cycles() };
            }
        }
    }
}

/// Destructors can release children recursively. Only the outer mutator
/// takes the read lock, since even a second read can block behind a writer.
/// The collector's own destructors run while it already holds the write lock.
pub(crate) fn enter_collectible_mutator() -> CollectorReadGuard {
    let outermost = MUTATOR_DEPTH.with(|depth| {
        let previous = depth.get();
        depth.set(previous + 1);
        previous == 0
    });
    let lock = (outermost && !IN_COLLECTOR.with(Cell::get))
        .then(|| COLLECTOR_LOCK.read().unwrap_or_else(|e| e.into_inner()));
    CollectorReadGuard { lock }
}

struct ActiveCollectorScope;

impl ActiveCollectorScope {
    fn enter() -> Self {
        IN_COLLECTOR.with(|flag| flag.set(true));
        Self
    }
}

impl Drop for ActiveCollectorScope {
    fn drop(&mut self) {
        IN_COLLECTOR.with(|flag| flag.set(false));
        COLLECTING.store(false, Ordering::Release);
    }
}

/// Observability for gates and tests: nodes reclaimed by the collector.
#[unsafe(no_mangle)]
pub static lpp__cycle_collected_count: AtomicUsize = AtomicUsize::new(0);

fn with_registry<R>(f: impl FnOnce(&mut HashMap<usize, usize>) -> R) -> R {
    let mut guard = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

/// The registry is keyed by *destructor address*, not by object: each
/// collectible type has exactly one generated destructor and one
/// trace walking the same fields, so one entry serves every instance.
/// That keeps the registry proportional to the type count, makes
/// marking idempotent, and — crucially — removes all registry traffic
/// from the free path (see `deregister`). Objects without a destructor
/// (not producible by current codegen for collectible types) fall
/// back to their own address as key; a heap address can never equal
/// a destructor address because the text page holding the destructor
/// is itself mapped.
fn registry_key(ptr: *mut c_void) -> usize {
    match unsafe { destructor_of(ptr) } {
        Some(destructor) => destructor as usize,
        None => ptr as usize,
    }
}

/// Mark a fresh ARC allocation collectible and register its trace
/// function. Called by generated code for every allocation whose type
/// the ownership plan classified `Shared`. Tolerates null, foreign,
/// and immortal pointers exactly like the retain/release entry points.
///
/// # Safety
///
/// Caller must uphold the L++ cycle-collector ABI; any non-null ARC payload, trace context, and trace callback pointers must be valid for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_mark_collectible(ptr: *mut c_void, trace: Option<LppTraceFn>) {
    let Some(trace) = trace else { return };
    if !is_valid_arc_ptr(ptr) || is_immortal(ptr) {
        return;
    }
    let key = registry_key(ptr);
    if key == ptr as usize || LAST_REGISTERED.with(Cell::get) != key {
        with_registry(|registry| {
            registry.entry(key).or_insert(trace as usize);
        });
        if key != ptr as usize {
            LAST_REGISTERED.with(|last| last.set(key));
        }
    }
    unsafe {
        (*flags_cell(ptr)).fetch_or(ARC_FLAG_COLLECTIBLE, Ordering::AcqRel);
    }
}

/// Remove a collectible before freeing it. The caller holds either the
/// collector write lock or a mutator guard.
pub(crate) fn deregister(ptr: *mut c_void) {
    let flags = unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) };
    if flags & ARC_FLAG_BUFFERED != 0 {
        let mut buffer = ROOT_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
        // Another removal may have moved us while we waited for the mutex.
        let slot = unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) } >> SLOT_SHIFT;
        let index = if slot as usize == MAX_SLOT {
            buffer
                .candidates
                .iter()
                .position(|&addr| addr == ptr as usize)
                .expect("buffered overflow root")
        } else {
            slot as usize - 1
        };
        let removed = buffer.candidates.swap_remove(index);
        debug_assert_eq!(removed, ptr as usize);
        if let Some(&moved) = buffer.candidates.get(index) {
            let flags = unsafe { (*flags_cell(moved as *mut c_void)).load(Ordering::Acquire) };
            store_slot(moved, (index + 1).min(MAX_SLOT), flags);
        }
    }
    if unsafe { destructor_of(ptr) }.is_none() {
        with_registry(|registry| {
            registry.remove(&(ptr as usize));
        });
    }
}

/// Buffer a collectible object before releasing one of multiple references.
pub(crate) fn note_possible_root_buffer(ptr: *mut c_void) {
    let flags = unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) };
    if flags & ARC_FLAG_BUFFERED != 0 {
        return;
    }
    let mut buffer = ROOT_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
    // Serialize the first insertion and publish the index together with
    // BUFFERED. The caller holds a reference and excludes trial deletion.
    let flags = unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) };
    if flags & ARC_FLAG_BUFFERED != 0 {
        return;
    }
    buffer.candidates.push(ptr as usize);
    store_slot(
        ptr as usize,
        buffer.candidates.len().min(MAX_SLOT),
        flags | ARC_FLAG_BUFFERED,
    );
    buffer.buffered_since_collection = buffer.buffered_since_collection.saturating_add(1);
    if buffer.buffered_since_collection >= COLLECT_THRESHOLD && !IN_COLLECTOR.with(Cell::get) {
        COLLECTION_REQUESTED.with(|requested| requested.set(true));
    }
}

/// The trace sink: trace functions report each owned child here.
/// `ctx` is collector-internal state (a `*mut Trial`); trace
/// functions pass it through untouched. Validity filtering happens in
/// the collector core, so reporting a null or foreign child is safe.
///
/// # Safety
///
/// Caller must uphold the L++ cycle-collector ABI; any non-null ARC payload, trace context, and trace callback pointers must be valid for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_trace_visit(ctx: *mut c_void, child: *mut c_void) {
    if ctx.is_null() || child.is_null() {
        return;
    }
    let trial = unsafe { &mut *ctx.cast::<Trial>() };
    if let Some(index) = trial.visit(child as usize) {
        trial.nodes[index].remaining -= 1;
        trial.edges.push(index);
    }
}

/// Run trial deletion until the root buffer drains (releases issued by
/// garbage destructors can expose further garbage, e.g. a cycle held
/// only by another cycle). Called explicitly from the generated `main`
/// wrapper for programs with `Shared` types, and automatically when
/// the buffer reaches `COLLECT_THRESHOLD`.
///
/// # Safety
///
/// Caller must uphold the L++ cycle-collector ABI; any non-null ARC payload, trace context, and trace callback pointers must be valid for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_arc_collect_cycles() {
    if IN_COLLECTOR.with(Cell::get) {
        return;
    }
    if MUTATOR_DEPTH.with(Cell::get) != 0 {
        COLLECTION_REQUESTED.with(|requested| requested.set(true));
        return;
    }
    if COLLECTING.swap(true, Ordering::AcqRel) {
        return;
    }
    let _write_guard = COLLECTOR_LOCK.write().unwrap_or_else(|e| e.into_inner());
    let _scope = ActiveCollectorScope::enter();
    loop {
        let freed = unsafe { collect_round() };
        let pending = !ROOT_BUFFER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .candidates
            .is_empty();
        if freed == 0 || !pending {
            break;
        }
    }
}

struct TrialNode {
    addr: usize,
    trace: LppTraceFn,
    remaining: i32,
    end: usize,
    live: bool,
}

struct Trial {
    registry: HashMap<usize, usize>,
    last_trace: Option<(usize, LppTraceFn)>,
    nodes: Vec<TrialNode>,
    edges: Vec<usize>,
    // Only used if a trial exceeds the available bits. Never truncate
    // a graph or alias two indices to meet a storage bound.
    overflow: HashMap<usize, usize>,
}

impl Trial {
    fn visit(&mut self, addr: usize) -> Option<usize> {
        let ptr = addr as *mut c_void;
        if !is_valid_arc_ptr(ptr) || is_immortal(ptr) {
            return None;
        }
        let flags = unsafe { (*flags_cell(ptr)).load(Ordering::Acquire) };
        if flags & ARC_FLAG_COLLECTIBLE == 0 {
            return None;
        }
        let slot = (flags >> SLOT_SHIFT) as usize;
        if slot != 0 {
            return Some(if slot == MAX_SLOT {
                self.overflow[&addr]
            } else {
                slot - 1
            });
        }
        let remaining = unsafe { (*refcount_cell(ptr)).load(Ordering::Acquire) };
        if remaining <= 0 {
            return None;
        }
        let key = registry_key(ptr);
        let trace = match self.last_trace {
            Some((last, trace)) if last == key => trace,
            _ => {
                let raw = *self.registry.get(&key)?;
                let trace = unsafe { std::mem::transmute::<usize, LppTraceFn>(raw) };
                self.last_trace = Some((key, trace));
                trace
            }
        };
        let index = self.nodes.len();
        self.nodes.push(TrialNode {
            addr,
            trace,
            remaining,
            end: 0,
            live: false,
        });
        if index + 1 >= MAX_SLOT {
            self.overflow.insert(addr, index);
        }
        store_slot(addr, (index + 1).min(MAX_SLOT), flags);
        Some(index)
    }
}

/// One trial-deletion round over the currently buffered roots.
/// Returns how many nodes were reclaimed.
unsafe fn collect_round() -> usize {
    let mut buffer = ROOT_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
    buffer.buffered_since_collection = 0;
    if buffer.candidates.is_empty() {
        return 0;
    }
    // Snapshot once per round. No registry or root lock during callbacks.
    let mut trial = Trial {
        registry: with_registry(|registry| registry.clone()),
        last_trace: None,
        nodes: Vec::with_capacity(buffer.candidates.len()),
        overflow: HashMap::new(),
        edges: Vec::with_capacity(buffer.candidates.len()),
    };
    for addr in buffer.candidates.drain(..) {
        let flags = unsafe { (*flags_cell(addr as *mut c_void)).load(Ordering::Acquire) };
        store_slot(addr, 0, flags & !ARC_FLAG_BUFFERED);
        trial.visit(addr);
    }
    drop(buffer);

    // Mark gray. Trace once per node, retaining every in-graph edge,
    // including duplicates. Adjacency ranges share consecutive endpoints.
    let mut scanned = 0;
    while scanned < trial.nodes.len() {
        // A trace may grow nodes. Copy its inputs before handing out the
        // context so no reference into the vector is live across the call.
        let TrialNode { addr, trace, .. } = trial.nodes[scanned];
        let ctx = (&raw mut trial).cast::<c_void>();
        unsafe { trace(addr as *mut c_void, ctx) };
        trial.nodes[scanned].end = trial.edges.len();
        scanned += 1;
    }
    let Trial {
        mut nodes, edges, ..
    } = trial;

    // Seed externally referenced nodes and propagate liveness while
    // clearing trial slots. Only a back edge can reach a node whose turn
    // has passed. The worklist handles those without recursion.
    let mut live = Vec::new();
    let mut live_count = 0;
    let mut cursor = 0;
    loop {
        let index = if cursor < nodes.len() {
            let index = cursor;
            cursor += 1;
            let node = &mut nodes[index];
            let flags = unsafe { (*flags_cell(node.addr as *mut c_void)).load(Ordering::Acquire) };
            store_slot(node.addr, 0, flags);
            if !node.live && node.remaining <= 0 {
                continue;
            }
            node.live = true;
            index
        } else if let Some(index) = live.pop() {
            index
        } else {
            break;
        };
        live_count += 1;
        let start = if index == 0 { 0 } else { nodes[index - 1].end };
        for &child in &edges[start..nodes[index].end] {
            if !nodes[child].live {
                nodes[child].live = true;
                if child < cursor {
                    live.push(child);
                }
            }
        }
    }
    let garbage_count = nodes.len() - live_count;
    if garbage_count == 0 {
        return 0;
    }

    // Collect: invalidate every garbage header and deregister first —
    // a member's destructor releasing another member must be a no-op —
    // then run destructors (which release references leaving the set)
    // and free the blocks with the same accounting as a normal drop.
    drop(edges);
    let mut doomed: Vec<(usize, Option<unsafe extern "C" fn(*mut c_void)>, usize)> =
        Vec::with_capacity(garbage_count);
    for node in nodes.iter().filter(|node| !node.live) {
        let ptr = node.addr as *mut c_void;
        // Capture both values before clearing flags: HAS_DTOR lives in the
        // flags word and determines whether an 8-byte prefix exists.
        let (destructor, base) = unsafe { destructor_and_allocation_base(ptr) };
        let base = base as usize;
        deregister(ptr);
        crate::arc::revoke_weak(ptr);
        unsafe {
            // Exclusive trial deletion is the only writer of this generation.
            let generation = (*generation_cell(ptr)).load(Ordering::Relaxed);
            (*generation_cell(ptr)).store(generation.wrapping_add(1), Ordering::Release);
            (*magic_cell(ptr)).store(0, Ordering::Release);
            (*flags_cell(ptr)).store(0, Ordering::Release);
        }
        doomed.push((node.addr, destructor, base));
    }
    drop(nodes);
    // Deterministic teardown order (address order) across runs.
    // Destructors first, storage second: a member destructor that
    // releases another member must land on that member's intact
    // (invalidated) header, never on recycled memory.
    doomed.sort_unstable_by_key(|(addr, _, _)| *addr);
    for (addr, destructor, _) in &doomed {
        let ptr = *addr as *mut c_void;
        lpp__runtime_drop_count.fetch_add(1, Ordering::Relaxed);
        lpp__cycle_collected_count.fetch_add(1, Ordering::Relaxed);
        if let Some(destructor) = destructor {
            unsafe { destructor(ptr) };
        }
    }
    for (_, _, base) in doomed {
        unsafe { free(base as *mut c_void) };
    }
    garbage_count
}

#[cfg(test)]
mod tests;
