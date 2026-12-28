//! Hash map runtime — a high-performance Rust implementation of the L++ map
//! ABI using a split 1-byte control-tag array + compact 16-byte `(key, val)`
//! slot array.
//!
//! Layout benefits:
//! - Control tags (`1 B/slot`) stay L1/L2 cache-resident during linear probing,
//!   carrying a 6-bit hash fingerprint (`h2`) plus the `is_str_key` bit so 63/64
//!   probe mismatches skip touching the 16-byte `(key, val)` slot completely.
//! - Only the compact `ctrl` byte array is zero-allocated (`calloc(cap, 1)`);
//!   the 16-byte `slots` array uses `malloc` and avoids 24x memory zeroing on
//!   growth.
//! - Dedicated integer-key fast paths avoid string-key branches and use a
//!   grouped Fibonacci hash.

use libc::{c_char, c_void, calloc, free, malloc, memcpy, memset, strcmp, strlen};

use crate::arc::{lpp_arc_alloc, lpp_arc_alloc_with_destructor, lpp_arc_release, lpp_arc_retain};
use crate::list::{lpp_list_new, lpp_list_new_arc, lpp_list_push, lpp_list_push_arc};
use crate::panic::runtime_panic;

const CTRL_EMPTY: u8 = 0x00;
const CTRL_TOMB: u8 = 0x01;
const CTRL_LIVE_BIT: u8 = 0x80;
const CTRL_STR_BIT: u8 = 0x40;
const CTRL_H2_MASK: u8 = 0x3F;

#[inline(always)]
fn ctrl_is_live(c: u8) -> bool {
    (c & CTRL_LIVE_BIT) != 0
}

#[inline(always)]
fn ctrl_is_str(c: u8) -> bool {
    (c & CTRL_STR_BIT) != 0
}

#[inline(always)]
fn ctrl_tag_int(hash: u64) -> u8 {
    CTRL_LIVE_BIT | (((hash >> 32) as u8) & CTRL_H2_MASK)
}

#[inline(always)]
fn ctrl_tag_str(hash: u64) -> u8 {
    CTRL_LIVE_BIT | CTRL_STR_BIT | (((hash >> 58) as u8) & CTRL_H2_MASK)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LppMapSlot {
    key: i64,
    val: i64,
}

#[repr(C)]
struct LppMap {
    ctrl: *mut u8,
    slots: *mut LppMapSlot,
    cap: i64,
    len: i64,
    /// Number of non-empty slots (live + tombstone) so load factor checks stay O(1).
    used_slots: i64,
    /// 1 = values are ARC-managed pointers; retain on insert, release on
    /// overwrite / remove / destroy.
    arc_values: i32,
    // Conservative until clear. Fits the existing tail padding.
    may_have_strings: bool,
    // While every key fits in [0, cap), the key itself is the slot index.
    // The first out-of-range or string insertion switches to hashing.
    dense: bool,
}

#[inline(always)]
fn hash_str(s: *const c_char) -> u64 {
    if s.is_null() {
        return 0;
    }
    let mut hash: u64 = 14695981039346656037;
    let mut p = s.cast::<u8>();
    unsafe {
        while *p != 0 {
            hash ^= *p as u64;
            hash = hash.wrapping_mul(1099511628211);
            p = p.add(1);
        }
    }
    hash
}

#[inline(always)]
fn hash_int(key: i64) -> u64 {
    (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

// Fibonacci hashing uses the high log2(cap) product bits. Preserve locality
// within four-slot (64 byte) groups by hashing the group number and mixing
// it into the slot selector, so aligned keys still use every lane.
#[inline(always)]
fn int_index(key: i64, mask: usize) -> usize {
    let group = hash_int(key >> 2);
    let prefix = group >> (mask as u64).leading_zeros();
    ((prefix as usize) & !3) | ((((group >> 32) as usize) ^ (key as usize)) & 3)
}

unsafe fn alloc_table(cap: i64) -> (*mut u8, *mut LppMapSlot) {
    let n = cap.max(0) as libc::size_t;
    let ctrl = unsafe { calloc(n, 1) }.cast::<u8>();
    if ctrl.is_null() {
        runtime_panic("out of memory while allocating map ctrl table");
    }
    let slots = unsafe { malloc(n * std::mem::size_of::<LppMapSlot>()) }.cast::<LppMapSlot>();
    if slots.is_null() {
        unsafe { free(ctrl.cast::<c_void>()) };
        runtime_panic("out of memory while allocating map slots");
    }
    (ctrl, slots)
}

/// ARC destructor for a map payload: release managed values, then free tables.
unsafe extern "C" fn map_destroy(payload: *mut c_void) {
    if payload.is_null() {
        return;
    }
    let m = unsafe { &mut *(payload as *mut LppMap) };
    if !m.ctrl.is_null() && !m.slots.is_null() {
        if m.may_have_strings || m.arc_values != 0 {
            let cap = m.cap as usize;
            for i in 0..cap {
                let c = unsafe { *m.ctrl.add(i) };
                if ctrl_is_live(c) {
                    let s = unsafe { &*m.slots.add(i) };
                    if ctrl_is_str(c) {
                        unsafe { lpp_arc_release(s.key as *mut c_void) };
                    }
                    if m.arc_values != 0 {
                        unsafe { lpp_arc_release(s.val as *mut c_void) };
                    }
                }
            }
        }
        unsafe {
            free(m.ctrl.cast::<c_void>());
            free(m.slots.cast::<c_void>());
        }
    }
    m.ctrl = std::ptr::null_mut();
    m.slots = std::ptr::null_mut();
    m.cap = 0;
    m.len = 0;
    m.used_slots = 0;
}

unsafe fn new_with_mode(arc_values: i32) -> *mut c_void {
    let payload = unsafe {
        lpp_arc_alloc_with_destructor(std::mem::size_of::<LppMap>() as i64, Some(map_destroy))
    };
    if payload.is_null() {
        return std::ptr::null_mut();
    }
    let m = unsafe { &mut *(payload as *mut LppMap) };
    m.cap = 16;
    m.len = 0;
    m.used_slots = 0;
    m.arc_values = arc_values;
    m.may_have_strings = false;
    m.dense = true;
    let (ctrl, slots) = unsafe { alloc_table(m.cap) };
    m.ctrl = ctrl;
    m.slots = slots;
    payload
}

/// `map_new()` — a fresh map holding plain `i64` values.
///
/// # Safety
///
/// Caller must uphold the L++ runtime C FFI ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_new() -> *mut c_void {
    unsafe { new_with_mode(0) }
}

/// `map_new_arc()` — a map whose values are ARC-managed pointers.
///
/// # Safety
///
/// Caller must uphold the L++ runtime C FFI ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_new_arc() -> *mut c_void {
    unsafe { new_with_mode(1) }
}

#[cold]
#[inline(never)]
unsafe fn rehash(m: &mut LppMap, new_cap: i64) {
    let old_cap = m.cap as usize;
    let old_ctrl = m.ctrl;
    let old_slots = m.slots;

    if m.dense && m.used_slots == m.len && new_cap > m.cap {
        // Direct indices survive growth. No tombstones need removing and
        // the prefix, including any owned values, can stay in place.
        let cap = new_cap as usize;
        let bytes = cap
            .checked_mul(std::mem::size_of::<LppMapSlot>())
            .unwrap_or_else(|| runtime_panic("map capacity overflow"));
        let ctrl = unsafe { libc::realloc(old_ctrl.cast(), cap) }.cast::<u8>();
        if ctrl.is_null() {
            runtime_panic("out of memory while growing map ctrl table");
        }
        m.ctrl = ctrl;
        unsafe { ctrl.add(old_cap).write_bytes(CTRL_EMPTY, cap - old_cap) };
        let slots = unsafe { libc::realloc(old_slots.cast(), bytes) }.cast::<LppMapSlot>();
        if slots.is_null() {
            runtime_panic("out of memory while growing map slots");
        }
        m.slots = slots;
        m.cap = new_cap;
        return;
    }
    let (new_ctrl, new_slots) = unsafe { alloc_table(new_cap) };
    m.cap = new_cap;
    m.ctrl = new_ctrl;
    m.slots = new_slots;
    m.used_slots = m.len;

    let mask = (new_cap - 1) as usize;
    for i in 0..old_cap {
        let c = unsafe { *old_ctrl.add(i) };
        if ctrl_is_live(c) {
            let src = unsafe { *old_slots.add(i) };
            let mut idx = if m.dense {
                src.key as usize
            } else if ctrl_is_str(c) {
                hash_str(src.key as *const c_char) as usize & mask
            } else {
                int_index(src.key, mask)
            };
            while unsafe { *new_ctrl.add(idx) } != CTRL_EMPTY {
                idx = (idx + 1) & mask;
            }
            unsafe {
                *new_ctrl.add(idx) = c;
                *new_slots.add(idx) = src;
            }
        }
    }
    unsafe {
        free(old_ctrl.cast::<c_void>());
        free(old_slots.cast::<c_void>());
    }
}

#[inline(always)]
unsafe fn maybe_rehash(m: &mut LppMap) {
    if m.used_slots * 10 >= m.cap * 7 {
        let new_cap = if m.len * 100 < m.cap * 35 {
            m.cap
        } else {
            m.cap * 2
        };
        let new_cap = if new_cap < 16 { 16 } else { new_cap };
        unsafe { rehash(m, new_cap) };
    }
}

#[cold]
unsafe fn switch_to_hashing(m: &mut LppMap) {
    m.dense = false;
    if m.used_slots != 0 {
        unsafe { rehash(m, m.cap) };
    }
}

#[inline(always)]
unsafe fn find_int(m: &LppMap, key: i64) -> Option<usize> {
    if m.dense {
        return ((key as u64) < m.cap as u64 && ctrl_is_live(unsafe { *m.ctrl.add(key as usize) }))
            .then_some(key as usize);
    }
    let mask = (m.cap - 1) as usize;
    let tag = ctrl_tag_int(hash_int(key));
    let start = int_index(key, mask);
    let mut idx = start;
    loop {
        let c = unsafe { *m.ctrl.add(idx) };
        if c == CTRL_EMPTY {
            return None;
        }
        if c == tag && unsafe { (*m.slots.add(idx)).key == key } {
            return Some(idx);
        }
        idx = (idx + 1) & mask;
        if idx == start {
            return None;
        }
    }
}

/// `map_put(m, int_key, int_val)`.
///
/// # Safety
///
/// Any non-null map, key, or value pointer must be a valid L++ runtime object matching the map's key/value kind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_put(map: *mut c_void, key: i64, val: i64) {
    if map.is_null() {
        return;
    }
    let m = unsafe { &mut *(map as *mut LppMap) };
    unsafe { maybe_rehash(m) };

    if m.dense {
        if (key as u64) < m.cap as u64 {
            let idx = key as usize;
            let ctrl = unsafe { &mut *m.ctrl.add(idx) };
            let slot = unsafe { m.slots.add(idx) };
            if m.arc_values != 0 {
                unsafe { lpp_arc_retain(val as *mut c_void) };
                if ctrl_is_live(*ctrl) {
                    unsafe { lpp_arc_release((*slot).val as *mut c_void) };
                }
            }
            m.len += i64::from(!ctrl_is_live(*ctrl));
            m.used_slots += i64::from(*ctrl == CTRL_EMPTY);
            *ctrl = ctrl_tag_int(hash_int(key));
            unsafe { slot.write(LppMapSlot { key, val }) };
            return;
        }
        unsafe { switch_to_hashing(m) };
    }
    let mask = (m.cap - 1) as usize;
    let h = hash_int(key);
    let tag = ctrl_tag_int(h);
    let mut idx = int_index(key, mask);
    let mut first_tomb: usize = usize::MAX;
    let ctrl = m.ctrl;
    let slots = m.slots;

    loop {
        let c = unsafe { *ctrl.add(idx) };
        if c == CTRL_EMPTY {
            break;
        }
        if c == tag {
            let s = unsafe { &mut *slots.add(idx) };
            if s.key == key {
                if m.arc_values != 0 {
                    unsafe {
                        lpp_arc_retain(val as *mut c_void);
                        lpp_arc_release(s.val as *mut c_void);
                    }
                }
                s.val = val;
                return;
            }
        } else if c == CTRL_TOMB && first_tomb == usize::MAX {
            first_tomb = idx;
        }
        idx = (idx + 1) & mask;
    }

    let reused = first_tomb != usize::MAX;
    if reused {
        idx = first_tomb;
    }
    if m.arc_values != 0 {
        unsafe { lpp_arc_retain(val as *mut c_void) };
    }
    unsafe {
        *ctrl.add(idx) = tag;
        *slots.add(idx) = LppMapSlot { key, val };
    }
    m.len += 1;
    if !reused {
        m.used_slots += 1;
    }
}

/// `map_put(m, str_key, int_val)`.
///
/// # Safety
///
/// Any non-null map, key, or value pointer must be a valid L++ runtime object (or NUL-terminated C string where applicable) matching the map's key/value kind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_put_str(map: *mut c_void, key: *const c_char, val: i64) {
    if map.is_null() {
        return;
    }
    let m = unsafe { &mut *(map as *mut LppMap) };
    unsafe { maybe_rehash(m) };

    if m.dense {
        unsafe { switch_to_hashing(m) };
    }
    let mask = (m.cap - 1) as usize;
    let h = hash_str(key);
    let tag = ctrl_tag_str(h);
    let mut idx = (h as usize) & mask;
    let mut first_tomb: usize = usize::MAX;
    let ctrl = m.ctrl;
    let slots = m.slots;

    loop {
        let c = unsafe { *ctrl.add(idx) };
        if c == CTRL_EMPTY {
            break;
        }
        if c == tag {
            let s = unsafe { &mut *slots.add(idx) };
            if unsafe { strcmp(s.key as *const c_char, key) == 0 } {
                if m.arc_values != 0 {
                    unsafe {
                        lpp_arc_retain(val as *mut c_void);
                        lpp_arc_release(s.val as *mut c_void);
                    }
                }
                s.val = val;
                return;
            }
        } else if c == CTRL_TOMB && first_tomb == usize::MAX {
            first_tomb = idx;
        }
        idx = (idx + 1) & mask;
    }

    let reused = first_tomb != usize::MAX;
    if reused {
        idx = first_tomb;
    }
    m.may_have_strings = true;
    unsafe { lpp_arc_retain(key as *mut c_void) };
    if m.arc_values != 0 {
        unsafe { lpp_arc_retain(val as *mut c_void) };
    }
    unsafe {
        *ctrl.add(idx) = tag;
        *slots.add(idx) = LppMapSlot {
            key: key as i64,
            val,
        };
    }
    m.len += 1;
    if !reused {
        m.used_slots += 1;
    }
}

/// `map_get(m, int_key)` → value or `0`.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_get(map: *mut c_void, key: i64) -> i64 {
    if map.is_null() {
        return 0;
    }
    let m = unsafe { &*(map as *mut LppMap) };
    if m.len == 0 {
        return 0;
    }
    unsafe { find_int(m, key).map_or(0, |idx| (*m.slots.add(idx)).val) }
}

/// `map_get(m, str_key)` → value or `0`.
///
/// # Safety
///
/// Any non-null map or key pointer must be a valid L++ runtime object (or NUL-terminated C string).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_get_str(map: *mut c_void, key: *const c_char) -> i64 {
    if map.is_null() || key.is_null() {
        return 0;
    }
    let m = unsafe { &*(map as *mut LppMap) };
    if m.len == 0 || !m.may_have_strings {
        return 0;
    }
    let mask = (m.cap - 1) as usize;
    let h = hash_str(key);
    let tag = ctrl_tag_str(h);
    let mut idx = (h as usize) & mask;
    let start = idx;
    let ctrl = m.ctrl;
    let slots = m.slots;
    loop {
        let c = unsafe { *ctrl.add(idx) };
        if c == CTRL_EMPTY {
            return 0;
        }
        if c == tag {
            let s = unsafe { &*slots.add(idx) };
            if unsafe { strcmp(s.key as *const c_char, key) == 0 } {
                return s.val;
            }
        }
        idx = (idx + 1) & mask;
        if idx == start {
            return 0;
        }
    }
}

/// `map_has(m, int_key)` → `1`/`0`.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_has(map: *mut c_void, key: i64) -> i64 {
    if map.is_null() {
        return 0;
    }
    let m = unsafe { &*(map as *mut LppMap) };
    if m.len == 0 {
        return 0;
    }
    i64::from(unsafe { find_int(m, key) }.is_some())
}

/// `map_has(m, str_key)` → `1`/`0`.
///
/// # Safety
///
/// Any non-null map or key pointer must be a valid L++ runtime object (or NUL-terminated C string).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_has_str(map: *mut c_void, key: *const c_char) -> i64 {
    if map.is_null() || key.is_null() {
        return 0;
    }
    let m = unsafe { &*(map as *mut LppMap) };
    if m.len == 0 || !m.may_have_strings {
        return 0;
    }
    let mask = (m.cap - 1) as usize;
    let h = hash_str(key);
    let tag = ctrl_tag_str(h);
    let mut idx = (h as usize) & mask;
    let start = idx;
    let ctrl = m.ctrl;
    let slots = m.slots;
    loop {
        let c = unsafe { *ctrl.add(idx) };
        if c == CTRL_EMPTY {
            return 0;
        }
        if c == tag && unsafe { strcmp((*slots.add(idx)).key as *const c_char, key) == 0 } {
            return 1;
        }
        idx = (idx + 1) & mask;
        if idx == start {
            return 0;
        }
    }
}

/// `map_len(m)`.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_len(map: *mut c_void) -> i64 {
    if map.is_null() {
        return 0;
    }
    unsafe { (*(map as *mut LppMap)).len }
}

/// `map_remove(m, int_key)` — tombstone the entry if present.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_remove(map: *mut c_void, key: i64) {
    if map.is_null() {
        return;
    }
    let m = unsafe { &mut *(map as *mut LppMap) };
    if m.len == 0 {
        return;
    }
    if let Some(idx) = unsafe { find_int(m, key) } {
        if m.arc_values != 0 {
            unsafe { lpp_arc_release((*m.slots.add(idx)).val as *mut c_void) };
        }
        unsafe { *m.ctrl.add(idx) = CTRL_TOMB };
        m.len -= 1;
    }
}

/// `map_remove(m, str_key)` — tombstone the entry if present.
///
/// # Safety
///
/// Any non-null map or key pointer must be a valid L++ runtime object (or NUL-terminated C string).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_remove_str(map: *mut c_void, key: *const c_char) {
    if map.is_null() || key.is_null() {
        return;
    }
    let m = unsafe { &mut *(map as *mut LppMap) };
    if m.len == 0 || !m.may_have_strings {
        return;
    }
    let mask = (m.cap - 1) as usize;
    let h = hash_str(key);
    let tag = ctrl_tag_str(h);
    let mut idx = (h as usize) & mask;
    let start = idx;
    let ctrl = m.ctrl;
    let slots = m.slots;
    loop {
        let c = unsafe { *ctrl.add(idx) };
        if c == CTRL_EMPTY {
            return;
        }
        if c == tag {
            let s = unsafe { &*slots.add(idx) };
            if unsafe { strcmp(s.key as *const c_char, key) == 0 } {
                unsafe { lpp_arc_release(s.key as *mut c_void) };
                if m.arc_values != 0 {
                    unsafe { lpp_arc_release(s.val as *mut c_void) };
                }
                unsafe { *ctrl.add(idx) = CTRL_TOMB };
                m.len -= 1;
                return;
            }
        }
        idx = (idx + 1) & mask;
        if idx == start {
            return;
        }
    }
}

/// `map_put(m, int_key, float_val)` — the float is bit-packed into the slot.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_put_float(map: *mut c_void, key: i64, val: f64) {
    unsafe { lpp_map_put(map, key, val.to_bits() as i64) };
}

/// `map_get(m, int_key)` reinterpreted as a float.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_get_float(map: *mut c_void, key: i64) -> f64 {
    f64::from_bits(unsafe { lpp_map_get(map, key) } as u64)
}

/// `map_put(m, str_key, float_val)`.
///
/// # Safety
///
/// Any non-null map or key pointer must be a valid L++ runtime object (or NUL-terminated C string).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_put_str_float(map: *mut c_void, key: *const c_char, val: f64) {
    unsafe { lpp_map_put_str(map, key, val.to_bits() as i64) };
}

/// `map_get(m, str_key)` reinterpreted as a float.
///
/// # Safety
///
/// Any non-null map or key pointer must be a valid L++ runtime object (or NUL-terminated C string).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_get_str_float(map: *mut c_void, key: *const c_char) -> f64 {
    f64::from_bits(unsafe { lpp_map_get_str(map, key) } as u64)
}

/// `map_keys(m)` → a `List` of the live keys (a fresh ARC-owning list of string
/// copies when any key is a string, else a plain integer list).
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_keys(map: *mut c_void) -> *mut c_void {
    if map.is_null() {
        return unsafe { lpp_list_new() };
    }
    let m = unsafe { &*(map as *mut LppMap) };
    if m.len == 0 {
        return unsafe { lpp_list_new() };
    }
    let cap = m.cap as usize;
    let mut has_str_key = false;
    for i in 0..cap {
        let c = unsafe { *m.ctrl.add(i) };
        if ctrl_is_live(c) && ctrl_is_str(c) {
            has_str_key = true;
            break;
        }
    }
    let lst = if has_str_key {
        unsafe { lpp_list_new_arc() }
    } else {
        unsafe { lpp_list_new() }
    };
    for i in 0..cap {
        let c = unsafe { *m.ctrl.add(i) };
        if !ctrl_is_live(c) {
            continue;
        }
        let s = unsafe { &*m.slots.add(i) };
        if ctrl_is_str(c) {
            let cs = s.key as *const c_char;
            let len = if cs.is_null() {
                0
            } else {
                unsafe { strlen(cs) as i64 }
            };
            let copy = unsafe { lpp_arc_alloc(len + 1) } as *mut c_char;
            if !copy.is_null() {
                if !cs.is_null() && len > 0 {
                    unsafe {
                        memcpy(
                            copy.cast::<c_void>(),
                            cs.cast::<c_void>(),
                            len as libc::size_t,
                        );
                    }
                }
                unsafe { *copy.add(len as usize) = 0 };
            }
            unsafe { crate::list::push_owned(lst, copy.cast::<c_void>()) };
        } else {
            unsafe { lpp_list_push(lst, s.key) };
        }
    }
    lst
}

/// `map_values(m)` → a `List` of the live values.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_values(map: *mut c_void) -> *mut c_void {
    if map.is_null() {
        return unsafe { lpp_list_new() };
    }
    let m = unsafe { &*(map as *mut LppMap) };
    if m.len == 0 {
        return unsafe { lpp_list_new() };
    }
    let lst = if m.arc_values != 0 {
        unsafe { lpp_list_new_arc() }
    } else {
        unsafe { lpp_list_new() }
    };
    let cap = m.cap as usize;
    for i in 0..cap {
        let c = unsafe { *m.ctrl.add(i) };
        if !ctrl_is_live(c) {
            continue;
        }
        let s = unsafe { &*m.slots.add(i) };
        if m.arc_values != 0 {
            unsafe { lpp_list_push_arc(lst, s.val as *mut c_void) };
        } else {
            unsafe { lpp_list_push(lst, s.val) };
        }
    }
    lst
}

/// `map_clear(m)` — release managed values and reset the control table.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_clear(map: *mut c_void) {
    if map.is_null() {
        return;
    }
    let m = unsafe { &mut *(map as *mut LppMap) };
    if m.ctrl.is_null() || m.slots.is_null() {
        return;
    }
    let cap = m.cap as usize;
    if m.may_have_strings || m.arc_values != 0 {
        for i in 0..cap {
            let c = unsafe { *m.ctrl.add(i) };
            if ctrl_is_live(c) {
                let s = unsafe { &*m.slots.add(i) };
                if ctrl_is_str(c) {
                    unsafe { lpp_arc_release(s.key as *mut c_void) };
                }
                if m.arc_values != 0 {
                    unsafe { lpp_arc_release(s.val as *mut c_void) };
                }
            }
        }
    }
    m.may_have_strings = false;
    m.dense = true;
    unsafe { memset(m.ctrl.cast::<c_void>(), 0, cap) };
    m.len = 0;
    m.used_slots = 0;
}

/// `map_capacity(m)` — the current entry-table size.
///
/// # Safety
///
/// Any non-null map pointer must be a valid L++ runtime map.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lpp_map_capacity(map: *mut c_void) -> i64 {
    if map.is_null() {
        return 0;
    }
    unsafe { (*(map as *mut LppMap)).cap }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_slots_survive_tombstones_sparse_keys_and_string_conversion() {
        unsafe {
            let m = lpp_map_new();
            for key in 0..12 {
                lpp_map_put(m, key, 3 * key);
            }
            for key in 0..8 {
                lpp_map_remove(m, key);
            }
            lpp_map_put(m, 1, 10);
            assert_eq!(lpp_map_capacity(m), 16);
            lpp_map_put(m, 1, 11);
            assert_eq!(lpp_map_len(m), 5);
            for key in [-1, 16, i64::MAX, i64::MIN] {
                assert_eq!(lpp_map_has(m, key), 0);
                lpp_map_remove(m, key);
            }
            lpp_map_put(m, i64::MIN, 91);
            assert_eq!(lpp_map_get(m, i64::MIN), 91);
            assert_eq!(lpp_map_get(m, 1), 11);
            for key in 8..12 {
                assert_eq!(lpp_map_get(m, key), 3 * key);
            }

            lpp_map_clear(m);
            lpp_map_put(m, 4, 44);
            let name = lpp_arc_alloc(2).cast::<c_char>();
            *name = b'x' as c_char;
            lpp_map_put_str(m, name, 55);
            lpp_arc_release(name.cast());
            assert_eq!(lpp_map_get(m, 4), 44);
            assert_eq!(lpp_map_get_str(m, c"x".as_ptr()), 55);
            lpp_arc_release(m);
        }
    }

    #[test]
    fn direct_growth_and_hash_conversion_transfer_arc_values_once() {
        use crate::arc::refcount_cell;
        use std::sync::atomic::Ordering;
        unsafe {
            let m = lpp_map_new_arc();
            let value = lpp_arc_alloc(8);
            for key in 0..512 {
                lpp_map_put(m, key, value as i64);
            }
            lpp_map_put(m, 2, value as i64);
            lpp_map_remove(m, 3);
            lpp_map_put(m, -1, value as i64);
            assert_eq!((*refcount_cell(value)).load(Ordering::Relaxed), 513);
            lpp_map_clear(m);
            assert_eq!((*refcount_cell(value)).load(Ordering::Relaxed), 1);
            lpp_arc_release(m);
            lpp_arc_release(value);
        }
    }

    #[test]
    fn aligned_and_signed_keys_survive_growth_and_tombstones() {
        unsafe {
            let m = lpp_map_new();
            for shift in [0, 12, 48] {
                for i in -1024i64..1024 {
                    lpp_map_put(m, i << shift, i);
                }
                for i in (-1024i64..1024).step_by(2) {
                    lpp_map_remove(m, i << shift);
                }
                for i in -1024i64..1024 {
                    assert_eq!(lpp_map_has(m, i << shift), i & 1);
                    if i & 1 != 0 {
                        assert_eq!(lpp_map_get(m, i << shift), i);
                    }
                }
                lpp_map_clear(m);
            }
            lpp_arc_release(m);
        }
    }

    #[test]
    fn map_o1_put_get_remove_rehash_and_clear() {
        unsafe {
            let m = lpp_map_new();
            for i in 0..200 {
                lpp_map_put(m, i, i * 7 + 3);
            }
            assert_eq!(lpp_map_len(m), 200);
            for i in 0..200 {
                assert_eq!(lpp_map_has(m, i), 1);
                assert_eq!(lpp_map_get(m, i), i * 7 + 3);
            }
            for i in (0..200).step_by(2) {
                lpp_map_remove(m, i);
            }
            assert_eq!(lpp_map_len(m), 100);
            for i in 0..200 {
                assert_eq!(lpp_map_has(m, i), if i % 2 == 0 { 0 } else { 1 });
            }
            // Re-insert into tombstones and trigger rehash cleanly.
            for i in (0..400).step_by(2) {
                lpp_map_put(m, i, i + 1000);
            }
            assert_eq!(lpp_map_len(m), 300);
            assert_eq!(lpp_map_get(m, 0), 1000);
            assert_eq!(lpp_map_get(m, 1), 10);
            assert_eq!(lpp_map_get(m, 398), 1398);

            lpp_map_clear(m);
            assert_eq!(lpp_map_len(m), 0);
            lpp_map_put(m, 42, 99);
            assert_eq!(lpp_map_get(m, 42), 99);
            lpp_arc_release(m);
        }
    }

    #[test]
    fn map_50k_inserts_and_lookups_scale_linearly() {
        let start = std::time::Instant::now();
        unsafe {
            let m = lpp_map_new();
            for i in 0..50_000i64 {
                lpp_map_put(m, i, i ^ 0x55AA);
            }
            let mut sum = 0i64;
            for i in 0..50_000i64 {
                sum = sum.wrapping_add(lpp_map_get(m, i));
            }
            assert_eq!(lpp_map_len(m), 50_000);
            assert_ne!(sum, 0);
            lpp_arc_release(m);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "50k map inserts + lookups took {elapsed:?} (expected O(1) < 500ms)"
        );
    }
}
