//! Hardware-MMU page-guarded heap allocator and fault classifier for `c2lpp --safety=true`.
//!
//! Small allocations (`sz <= 4096`) are placed right-aligned against a permanent
//! `PROT_NONE` guard page inside pre-reserved 64 MB virtual arenas (each slot is
//! `[4KB data page][4KB PROT_NONE guard page]`). Freed slots are immediately
//! `mprotect(..., PROT_NONE)`'d and held in a 256-slot FIFO quarantine before reuse.
//! Large allocations (`sz > 4096`) use page-aligned mappings with a trailing
//! `PROT_NONE` guard page and a bounded reuse cache after a 16-free quarantine window.
//!
//! Combined with an `SA_SIGINFO` `SIGSEGV`/`SIGBUS` handler in [`crate::panic`],
//! NULL dereferences, small/large UAFs, and right-side heap OOBs trap in hardware
//! with zero software check instructions per heap load/store.

use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(unix)]
use std::collections::VecDeque;
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};

pub(crate) static STK_BASE: AtomicUsize = AtomicUsize::new(0);
pub(crate) static STK_END: AtomicUsize = AtomicUsize::new(0);
pub(crate) static GLOB_BASE: AtomicUsize = AtomicUsize::new(0);
pub(crate) static GLOB_END: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
const MAX_SMALL_ARENAS: usize = 4;
#[cfg(unix)]
const SMALL_SLOTS_PER_ARENA: usize = 8192;
#[cfg(unix)]
const SMALL_SLOT_BYTES: usize = 8192; // 4096 data + 4096 permanent guard
#[cfg(unix)]
const SMALL_QUARANTINE_LEN: usize = 256;

#[cfg(unix)]
pub(crate) static SMALL_ARENA_COUNT: AtomicUsize = AtomicUsize::new(0);
#[cfg(unix)]
pub(crate) static SMALL_ARENA_BASE: [AtomicUsize; MAX_SMALL_ARENAS] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];
#[cfg(unix)]
pub(crate) static SMALL_ARENA_END: [AtomicUsize; MAX_SMALL_ARENAS] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

#[cfg(unix)]
#[inline(always)]
fn trap_exit(msg: &[u8]) -> ! {
    unsafe {
        let _ = libc::write(libc::STDOUT_FILENO, msg.as_ptr().cast(), msg.len());
        libc::_exit(99);
    }
}

/// Classify a faulting virtual address (`siginfo_t::si_addr`) using only lock-free
/// atomic loads so it is 100% async-signal-safe inside a `SIGSEGV`/`SIGBUS` handler.
#[cfg(unix)]
pub(crate) fn classify_fault_message(addr: usize) -> &'static [u8] {
    if addr < 4096 {
        return b"c2lpp SAFETY TRAP: C2-SAFE-NULL: null or low-page pointer dereference\n";
    }
    let sb = STK_BASE.load(Ordering::Relaxed);
    let se = STK_END.load(Ordering::Relaxed);
    if sb != 0 && addr >= sb && addr < se {
        return b"c2lpp SAFETY TRAP: C2-SAFE-STACK-OOB: shadow-stack out-of-bounds or use-after-return\n";
    }
    let count = SMALL_ARENA_COUNT
        .load(Ordering::Acquire)
        .min(MAX_SMALL_ARENAS);
    for i in 0..count {
        let base = SMALL_ARENA_BASE[i].load(Ordering::Relaxed);
        let end = SMALL_ARENA_END[i].load(Ordering::Relaxed);
        if addr >= base && addr < end {
            if ((addr - base) & (SMALL_SLOT_BYTES - 1)) >= 4096 {
                return b"c2lpp SAFETY TRAP: C2-SAFE-HEAP-OOB: direct load/store exceeds allocation size\n";
            }
            return b"c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n";
        }
    }
    b"c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n"
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct SmallSlot {
    user_ptr: usize,
    req_sz: usize,
    state: u8, // 0 = UNUSED, 1 = LIVE, 2 = FREED
}

#[cfg(unix)]
struct SmallArena {
    base: usize,
    end: usize,
    slots: Box<[SmallSlot]>,
    qring: [u16; SMALL_QUARANTINE_LEN],
    qhead: usize,
    qtail: usize,
    qcount: usize,
    ready: Vec<u16>,
    bump: usize,
}

#[cfg(unix)]
impl SmallArena {
    fn map_new() -> Option<Self> {
        let bytes = SMALL_SLOTS_PER_ARENA * SMALL_SLOT_BYTES;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            return None;
        }
        let base = ptr as usize;
        let slots = vec![
            SmallSlot {
                user_ptr: 0,
                req_sz: 0,
                state: 0,
            };
            SMALL_SLOTS_PER_ARENA
        ]
        .into_boxed_slice();
        Some(Self {
            base,
            end: base + bytes,
            slots,
            qring: [0; SMALL_QUARANTINE_LEN],
            qhead: 0,
            qtail: 0,
            qcount: 0,
            ready: Vec::new(),
            bump: 0,
        })
    }

    #[inline]
    fn pop_slot(&mut self) -> Option<usize> {
        if let Some(s) = self.ready.pop() {
            return Some(s as usize);
        }
        if self.qcount >= SMALL_QUARANTINE_LEN {
            let s = self.qring[self.qhead] as usize;
            self.qhead = (self.qhead + 1) & (SMALL_QUARANTINE_LEN - 1);
            self.qcount -= 1;
            return Some(s);
        }
        if self.bump < SMALL_SLOTS_PER_ARENA {
            let s = self.bump;
            self.bump += 1;
            return Some(s);
        }
        None
    }

    #[inline]
    fn push_freed(&mut self, slot_idx: usize) {
        if self.qcount == SMALL_QUARANTINE_LEN {
            let evicted = self.qring[self.qhead];
            self.qhead = (self.qhead + 1) & (SMALL_QUARANTINE_LEN - 1);
            self.qcount -= 1;
            self.ready.push(evicted);
        }
        self.qring[self.qtail] = slot_idx as u16;
        self.qtail = (self.qtail + 1) & (SMALL_QUARANTINE_LEN - 1);
        self.qcount += 1;
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct LargeEntry {
    key: usize, // 0 = EMPTY, usize::MAX = TOMBSTONE
    base: usize,
    data_bytes: usize,
    req_sz: usize,
    state: u8, // 1 = LIVE, 2 = FREED
}

#[cfg(unix)]
struct LargeTable {
    entries: Vec<LargeEntry>,
    mask: usize,
    live_plus_tombs: usize,
}

#[cfg(unix)]
const LARGE_TOMBSTONE: usize = usize::MAX;

#[cfg(unix)]
impl LargeTable {
    fn new(cap: usize) -> Self {
        let cap = cap.next_power_of_two().max(4096);
        Self {
            entries: vec![
                LargeEntry {
                    key: 0,
                    base: 0,
                    data_bytes: 0,
                    req_sz: 0,
                    state: 0,
                };
                cap
            ],
            mask: cap - 1,
            live_plus_tombs: 0,
        }
    }

    #[inline]
    fn hash(k: usize) -> usize {
        (k >> 4) ^ (k >> 17)
    }

    fn rehash(&mut self) {
        let live_cnt = self
            .entries
            .iter()
            .filter(|e| e.key != 0 && e.key != LARGE_TOMBSTONE)
            .count();
        let new_cap = if live_cnt * 2 >= self.entries.len() {
            self.entries.len() * 2
        } else {
            self.entries.len()
        };
        let old = std::mem::replace(
            &mut self.entries,
            vec![
                LargeEntry {
                    key: 0,
                    base: 0,
                    data_bytes: 0,
                    req_sz: 0,
                    state: 0,
                };
                new_cap
            ],
        );
        self.mask = new_cap - 1;
        self.live_plus_tombs = 0;
        for e in old {
            if e.key != 0 && e.key != LARGE_TOMBSTONE {
                self.insert(e);
            }
        }
    }

    fn insert(&mut self, entry: LargeEntry) {
        if (self.live_plus_tombs + 1) * 10 >= self.entries.len() * 7 {
            self.rehash();
        }
        let mut idx = Self::hash(entry.key) & self.mask;
        let mut first_tomb: Option<usize> = None;
        loop {
            let cur = self.entries[idx].key;
            if cur == 0 {
                let dst = first_tomb.unwrap_or(idx);
                if self.entries[dst].key == 0 {
                    self.live_plus_tombs += 1;
                }
                self.entries[dst] = entry;
                return;
            }
            if cur == entry.key {
                self.entries[idx] = entry;
                return;
            }
            if cur == LARGE_TOMBSTONE && first_tomb.is_none() {
                first_tomb = Some(idx);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn find_mut(&mut self, key: usize) -> Option<&mut LargeEntry> {
        let mut idx = Self::hash(key) & self.mask;
        loop {
            let cur = self.entries[idx].key;
            if cur == 0 {
                return None;
            }
            if cur == key {
                return Some(&mut self.entries[idx]);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    fn remove_tombstone(&mut self, key: usize) {
        let mut idx = Self::hash(key) & self.mask;
        loop {
            let cur = self.entries[idx].key;
            if cur == 0 {
                return;
            }
            if cur == key {
                self.entries[idx].key = LARGE_TOMBSTONE;
                self.entries[idx].state = 0;
                return;
            }
            idx = (idx + 1) & self.mask;
        }
    }
}

#[cfg(unix)]
struct LargeCached {
    user_ptr: usize,
    base: usize,
    data_bytes: usize,
    free_seq: u64,
}

#[cfg(unix)]
struct SafeHeapState {
    arenas: Vec<SmallArena>,
    large_ht: LargeTable,
    large_cache: VecDeque<LargeCached>,
    large_cached_bytes: usize,
    large_free_seq: u64,
}

#[cfg(unix)]
impl SafeHeapState {
    fn new() -> Self {
        let mut arenas = Vec::with_capacity(MAX_SMALL_ARENAS);
        if let Some(a) = SmallArena::map_new() {
            SMALL_ARENA_BASE[0].store(a.base, Ordering::Relaxed);
            SMALL_ARENA_END[0].store(a.end, Ordering::Relaxed);
            SMALL_ARENA_COUNT.store(1, Ordering::Release);
            arenas.push(a);
        }
        Self {
            arenas,
            large_ht: LargeTable::new(4096),
            large_cache: VecDeque::with_capacity(64),
            large_cached_bytes: 0,
            large_free_seq: 0,
        }
    }

    #[inline]
    fn small_right_align_off(sz: usize) -> usize {
        if sz == 0 {
            1
        } else if sz < 4 {
            sz
        } else if sz < 8 {
            (sz + 3) & !3
        } else if sz < 16 {
            (sz + 7) & !7
        } else {
            (sz + 15) & !15
        }
    }

    fn alloc_small(&mut self, sz: usize) -> Option<usize> {
        let off = Self::small_right_align_off(sz);
        for arena in &mut self.arenas {
            if let Some(slot_idx) = arena.pop_slot() {
                let slot_base = arena.base + slot_idx * SMALL_SLOT_BYTES;
                unsafe {
                    libc::mprotect(
                        slot_base as *mut libc::c_void,
                        4096,
                        libc::PROT_READ | libc::PROT_WRITE,
                    );
                }
                let user_ptr = slot_base + 4096 - off;
                arena.slots[slot_idx] = SmallSlot {
                    user_ptr,
                    req_sz: sz,
                    state: 1,
                };
                return Some(user_ptr);
            }
        }
        if self.arenas.len() < MAX_SMALL_ARENAS
            && let Some(mut a) = SmallArena::map_new()
        {
            let idx = self.arenas.len();
            SMALL_ARENA_BASE[idx].store(a.base, Ordering::Relaxed);
            SMALL_ARENA_END[idx].store(a.end, Ordering::Relaxed);
            SMALL_ARENA_COUNT.store(idx + 1, Ordering::Release);
            let slot_idx = a.pop_slot()?;
            let slot_base = a.base + slot_idx * SMALL_SLOT_BYTES;
            unsafe {
                libc::mprotect(
                    slot_base as *mut libc::c_void,
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
            }
            let user_ptr = slot_base + 4096 - off;
            a.slots[slot_idx] = SmallSlot {
                user_ptr,
                req_sz: sz,
                state: 1,
            };
            self.arenas.push(a);
            return Some(user_ptr);
        }
        None
    }

    fn alloc_large(&mut self, sz: usize) -> usize {
        let data_bytes = (sz + 4095) & !4095;
        let off = (sz + 15) & !15;
        let reuse_pos = self.large_cache.iter().position(|e| {
            e.data_bytes == data_bytes && self.large_free_seq.wrapping_sub(e.free_seq) >= 16
        });
        let base = if let Some(pos) = reuse_pos {
            let cached = self.large_cache.remove(pos).expect("valid pos");
            self.large_cached_bytes -= cached.data_bytes;
            self.large_ht.remove_tombstone(cached.user_ptr);
            unsafe {
                libc::mprotect(
                    cached.base as *mut libc::c_void,
                    cached.data_bytes,
                    libc::PROT_READ | libc::PROT_WRITE,
                );
            }
            cached.base
        } else {
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    data_bytes + 4096,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED || ptr.is_null() {
                return 0;
            }
            let base = ptr as usize;
            unsafe {
                libc::mprotect(
                    (base + data_bytes) as *mut libc::c_void,
                    4096,
                    libc::PROT_NONE,
                );
            }
            base
        };
        let user_ptr = base + data_bytes - off;
        self.large_ht.insert(LargeEntry {
            key: user_ptr,
            base,
            data_bytes,
            req_sz: sz,
            state: 1,
        });
        user_ptr
    }

    #[inline]
    fn find_small_arena_idx(&self, addr: usize) -> Option<(usize, usize)> {
        for (ai, arena) in self.arenas.iter().enumerate() {
            if addr >= arena.base && addr < arena.end {
                return Some((ai, (addr - arena.base) >> 13));
            }
        }
        None
    }
}

#[cfg(unix)]
static HEAP_STATE: OnceLock<Mutex<SafeHeapState>> = OnceLock::new();

#[cfg(unix)]
#[inline]
fn heap() -> &'static Mutex<SafeHeapState> {
    HEAP_STATE.get_or_init(|| Mutex::new(SafeHeapState::new()))
}

#[unsafe(no_mangle)]
pub extern "C" fn lpp_safe_set_regions(stk_base: i64, stk_end: i64, gbase: i64, gend: i64) {
    STK_BASE.store(stk_base as usize, Ordering::Relaxed);
    STK_END.store(stk_end as usize, Ordering::Relaxed);
    GLOB_BASE.store(gbase as usize, Ordering::Relaxed);
    GLOB_END.store(gend as usize, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn lpp_safe_malloc(sz: i64) -> i64 {
    if sz < 0 {
        #[cfg(unix)]
        trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-ALLOC: negative allocation size\n");
        #[cfg(not(unix))]
        return 0;
    }
    #[cfg(unix)]
    {
        let usz = sz as usize;
        let mut st = heap().lock().unwrap_or_else(|e| e.into_inner());
        if usz <= 4096
            && let Some(p) = st.alloc_small(usz)
        {
            return p as i64;
        }
        st.alloc_large(usz) as i64
    }
    #[cfg(not(unix))]
    unsafe {
        libc::malloc(sz as usize) as i64
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn lpp_safe_calloc(nmemb: i64, sz: i64) -> i64 {
    if nmemb < 0 || sz < 0 {
        #[cfg(unix)]
        trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-ALLOC: negative allocation size\n");
        #[cfg(not(unix))]
        return 0;
    }
    let tot = match (nmemb as u64).checked_mul(sz as u64) {
        Some(t) if t <= i64::MAX as u64 => t as i64,
        _ => return 0,
    };
    let p = lpp_safe_malloc(tot);
    if p != 0 && tot > 0 {
        unsafe {
            std::ptr::write_bytes(p as *mut u8, 0, tot as usize);
        }
    }
    p
}

#[unsafe(no_mangle)]
pub extern "C" fn lpp_safe_realloc(p: i64, sz: i64) -> i64 {
    if sz < 0 {
        #[cfg(unix)]
        trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-ALLOC: negative allocation size\n");
        #[cfg(not(unix))]
        return 0;
    }
    if p == 0 {
        return lpp_safe_malloc(sz);
    }
    #[cfg(unix)]
    {
        let up = p as usize;
        enum Lookup {
            Tracked(usize),
            NotTracked,
        }
        let lookup = {
            let mut st = heap().lock().unwrap_or_else(|e| e.into_inner());
            if let Some((ai, si)) = st.find_small_arena_idx(up) {
                let slot = st.arenas[ai].slots[si];
                if slot.state == 2 && slot.user_ptr == up {
                    trap_exit(
                        b"c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n",
                    );
                }
                if slot.state != 1 || slot.user_ptr != up {
                    trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n");
                }
                Lookup::Tracked(slot.req_sz)
            } else if let Some(entry) = st.large_ht.find_mut(up) {
                if entry.state == 2 {
                    trap_exit(
                        b"c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n",
                    );
                }
                Lookup::Tracked(entry.req_sz)
            } else {
                Lookup::NotTracked
            }
        };
        match lookup {
            Lookup::Tracked(old_sz) => {
                if sz == 0 {
                    lpp_safe_free(p);
                    return 0;
                }
                let np = lpp_safe_malloc(sz);
                if np != 0 && old_sz > 0 {
                    let cpy = old_sz.min(sz as usize);
                    unsafe {
                        std::ptr::copy_nonoverlapping(up as *const u8, np as *mut u8, cpy);
                    }
                }
                lpp_safe_free(p);
                np
            }
            Lookup::NotTracked => unsafe {
                libc::realloc(up as *mut libc::c_void, sz as usize) as i64
            },
        }
    }
    #[cfg(not(unix))]
    unsafe {
        libc::realloc(p as *mut libc::c_void, sz as usize) as i64
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn lpp_safe_free(p: i64) {
    if p == 0 {
        return;
    }
    #[cfg(unix)]
    {
        let up = p as usize;
        if up < 4096 {
            trap_exit(
                b"c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n",
            );
        }
        let sb = STK_BASE.load(Ordering::Relaxed);
        let se = STK_END.load(Ordering::Relaxed);
        if sb != 0 && up >= sb && up < se {
            trap_exit(
                b"c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n",
            );
        }
        let gb = GLOB_BASE.load(Ordering::Relaxed);
        let ge = GLOB_END.load(Ordering::Relaxed);
        if gb != 0 && up >= gb && up < ge {
            trap_exit(
                b"c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n",
            );
        }

        let mut st = heap().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ai, si)) = st.find_small_arena_idx(up) {
            let slot = st.arenas[ai].slots[si];
            if slot.state == 2 && slot.user_ptr == up {
                trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-DOUBLE-FREE: double free detected\n");
            }
            if slot.state != 1 || slot.user_ptr != up {
                trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n");
            }
            st.arenas[ai].slots[si].state = 2;
            let slot_base = st.arenas[ai].base + si * SMALL_SLOT_BYTES;
            unsafe {
                libc::mprotect(slot_base as *mut libc::c_void, 4096, libc::PROT_NONE);
            }
            st.arenas[ai].push_freed(si);
            return;
        }
        if let Some(entry) = st.large_ht.find_mut(up) {
            if entry.state == 2 {
                trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-DOUBLE-FREE: double free detected\n");
            }
            entry.state = 2;
            let base = entry.base;
            let data_bytes = entry.data_bytes;
            unsafe {
                libc::mprotect(base as *mut libc::c_void, data_bytes, libc::PROT_NONE);
            }
            st.large_free_seq = st.large_free_seq.wrapping_add(1);
            let seq = st.large_free_seq;
            st.large_cache.push_back(LargeCached {
                user_ptr: up,
                base,
                data_bytes,
                free_seq: seq,
            });
            st.large_cached_bytes += data_bytes;
            while st.large_cache.len() > 64 || st.large_cached_bytes > 64 * 1024 * 1024 {
                if let Some(ev) = st.large_cache.pop_front() {
                    st.large_cached_bytes -= ev.data_bytes;
                    st.large_ht.remove_tombstone(ev.user_ptr);
                    unsafe {
                        libc::munmap(ev.base as *mut libc::c_void, ev.data_bytes + 4096);
                    }
                }
            }
            return;
        }
        drop(st);
        unsafe {
            libc::free(up as *mut libc::c_void);
        }
    }
    #[cfg(not(unix))]
    unsafe {
        libc::free(p as *mut libc::c_void);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn lpp_safe_chk_range(dst: i64, n: i64) {
    if n == 0 {
        return;
    }
    #[cfg(unix)]
    {
        if n < 0 {
            trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-MEMOP: negative length\n");
        }
        let udst = dst as usize;
        if udst < 4096 {
            trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-NULL: null or low-page pointer dereference\n");
        }
        let un = n as usize;
        let mut st = heap().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ai, si)) = st.find_small_arena_idx(udst) {
            let slot = st.arenas[ai].slots[si];
            if slot.state == 2 {
                trap_exit(
                    b"c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n",
                );
            }
            if slot.state == 1 {
                if udst < slot.user_ptr || (udst - slot.user_ptr).saturating_add(un) > slot.req_sz {
                    trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-HEAP-OOB: direct load/store exceeds allocation size\n");
                }
            } else {
                trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-HEAP-OOB: direct load/store exceeds allocation size\n");
            }
            return;
        }
        if let Some(entry) = st.large_ht.find_mut(udst) {
            if entry.state == 2 {
                trap_exit(
                    b"c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n",
                );
            }
            if un > entry.req_sz {
                trap_exit(b"c2lpp SAFETY TRAP: C2-SAFE-HEAP-OOB: direct load/store exceeds allocation size\n");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dst;
    }
}
