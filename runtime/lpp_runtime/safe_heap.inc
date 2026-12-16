/* ── Hardware-MMU Page-Guarded Safe Heap (c2lpp --safety=true) ─────────── */
#if !defined(_WIN32)
#  include <sys/mman.h>
#  if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L && !defined(__STDC_NO_ATOMICS__)
#    include <stdatomic.h>
#  endif

#  ifndef MAP_ANONYMOUS
#    define MAP_ANONYMOUS MAP_ANON
#  endif

#  define LPP_MAX_SMALL_ARENAS 4
#  define LPP_SMALL_SLOTS 8192
#  define LPP_SMALL_SLOT_BYTES 8192
#  define LPP_SMALL_Q_LEN 256
#  define LPP_LARGE_TOMB ((uintptr_t)-1)

static _Atomic(uintptr_t) g_lpp_stk_base = 0;
static _Atomic(uintptr_t) g_lpp_stk_end  = 0;
static _Atomic(uintptr_t) g_lpp_glob_base = 0;
static _Atomic(uintptr_t) g_lpp_glob_end  = 0;

static _Atomic(size_t)    g_lpp_small_cnt = 0;
static _Atomic(uintptr_t) g_lpp_small_base[LPP_MAX_SMALL_ARENAS];
static _Atomic(uintptr_t) g_lpp_small_end[LPP_MAX_SMALL_ARENAS];

static _Atomic(int) g_lpp_safe_lock = 0;

static inline void lpp_safe_lock_acquire(void) {
    int expected = 0;
    while (!atomic_compare_exchange_weak_explicit(
        &g_lpp_safe_lock, &expected, 1, memory_order_acquire, memory_order_relaxed)) {
        expected = 0;
    }
}

static inline void lpp_safe_lock_release(void) {
    atomic_store_explicit(&g_lpp_safe_lock, 0, memory_order_release);
}

static void lpp_safe_trap_exit(const char *msg, size_t len) {
    ssize_t ignored = write(STDOUT_FILENO, msg, len);
    (void)ignored;
    _exit(99);
}

static const char *lpp_classify_fault_msg(uintptr_t addr, size_t *out_len) {
    static const char m_null[]  = "c2lpp SAFETY TRAP: C2-SAFE-NULL: null or low-page pointer dereference\n";
    static const char m_stk[]   = "c2lpp SAFETY TRAP: C2-SAFE-STACK-OOB: shadow-stack out-of-bounds or use-after-return\n";
    static const char m_hoob[]  = "c2lpp SAFETY TRAP: C2-SAFE-HEAP-OOB: direct load/store exceeds allocation size\n";
    static const char m_uaf[]   = "c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n";

    if (addr < 4096) {
        *out_len = sizeof(m_null) - 1;
        return m_null;
    }
    uintptr_t sb = atomic_load_explicit(&g_lpp_stk_base, memory_order_relaxed);
    uintptr_t se = atomic_load_explicit(&g_lpp_stk_end, memory_order_relaxed);
    if (sb != 0 && addr >= sb && addr < se) {
        *out_len = sizeof(m_stk) - 1;
        return m_stk;
    }
    size_t cnt = atomic_load_explicit(&g_lpp_small_cnt, memory_order_acquire);
    if (cnt > LPP_MAX_SMALL_ARENAS) cnt = LPP_MAX_SMALL_ARENAS;
    for (size_t i = 0; i < cnt; i++) {
        uintptr_t base = atomic_load_explicit(&g_lpp_small_base[i], memory_order_relaxed);
        uintptr_t end  = atomic_load_explicit(&g_lpp_small_end[i], memory_order_relaxed);
        if (addr >= base && addr < end) {
            if (((addr - base) & (LPP_SMALL_SLOT_BYTES - 1)) >= 4096) {
                *out_len = sizeof(m_hoob) - 1;
                return m_hoob;
            }
            *out_len = sizeof(m_uaf) - 1;
            return m_uaf;
        }
    }
    *out_len = sizeof(m_uaf) - 1;
    return m_uaf;
}

typedef struct {
    uintptr_t user_ptr;
    size_t req_sz;
    uint8_t state; /* 0 = UNUSED, 1 = LIVE, 2 = FREED */
} LppSmallSlot;

typedef struct {
    uintptr_t base;
    uintptr_t end;
    LppSmallSlot *slots;
    uint16_t qring[LPP_SMALL_Q_LEN];
    size_t qhead;
    size_t qtail;
    size_t qcount;
    uint16_t *ready;
    size_t ready_len;
    size_t ready_cap;
    size_t bump;
} LppSmallArena;

typedef struct {
    uintptr_t key;
    uintptr_t base;
    size_t data_bytes;
    size_t req_sz;
    uint8_t state;
} LppLargeEntry;

typedef struct {
    uintptr_t user_ptr;
    uintptr_t base;
    size_t data_bytes;
    uint64_t free_seq;
} LppLargeCached;

static LppSmallArena g_small_arenas[LPP_MAX_SMALL_ARENAS];
static size_t g_small_arena_len = 0;

static LppLargeEntry *g_large_ht = NULL;
static size_t g_large_ht_cap = 0;
static size_t g_large_ht_used = 0;

static LppLargeCached g_large_cache[65];
static size_t g_large_cache_head = 0;
static size_t g_large_cache_len = 0;
static size_t g_large_cached_bytes = 0;
static uint64_t g_large_free_seq = 0;

static inline size_t lpp_large_hash(uintptr_t k) {
    return (size_t)((k >> 4) ^ (k >> 17));
}

static void lpp_large_ht_ensure_init(void) {
    if (!g_large_ht) {
        g_large_ht_cap = 4096;
        g_large_ht = (LppLargeEntry *)calloc(g_large_ht_cap, sizeof(LppLargeEntry));
    }
}

static void lpp_large_ht_insert(LppLargeEntry entry);

static void lpp_large_ht_rehash(void) {
    size_t old_cap = g_large_ht_cap;
    LppLargeEntry *old = g_large_ht;
    size_t live = 0;
    for (size_t i = 0; i < old_cap; i++) {
        if (old[i].key != 0 && old[i].key != LPP_LARGE_TOMB) live++;
    }
    size_t new_cap = (live * 2 >= old_cap) ? (old_cap * 2) : old_cap;
    g_large_ht = (LppLargeEntry *)calloc(new_cap, sizeof(LppLargeEntry));
    g_large_ht_cap = new_cap;
    g_large_ht_used = 0;
    for (size_t i = 0; i < old_cap; i++) {
        if (old[i].key != 0 && old[i].key != LPP_LARGE_TOMB) {
            lpp_large_ht_insert(old[i]);
        }
    }
    free(old);
}

static void lpp_large_ht_insert(LppLargeEntry entry) {
    lpp_large_ht_ensure_init();
    if ((g_large_ht_used + 1) * 10 >= g_large_ht_cap * 7) {
        lpp_large_ht_rehash();
    }
    size_t mask = g_large_ht_cap - 1;
    size_t idx = lpp_large_hash(entry.key) & mask;
    size_t first_tomb = (size_t)-1;
    for (;;) {
        uintptr_t cur = g_large_ht[idx].key;
        if (cur == 0) {
            size_t dst = (first_tomb != (size_t)-1) ? first_tomb : idx;
            if (g_large_ht[dst].key == 0) g_large_ht_used++;
            g_large_ht[dst] = entry;
            return;
        }
        if (cur == entry.key) {
            g_large_ht[idx] = entry;
            return;
        }
        if (cur == LPP_LARGE_TOMB && first_tomb == (size_t)-1) {
            first_tomb = idx;
        }
        idx = (idx + 1) & mask;
    }
}

static LppLargeEntry *lpp_large_ht_find(uintptr_t key) {
    if (!g_large_ht) return NULL;
    size_t mask = g_large_ht_cap - 1;
    size_t idx = lpp_large_hash(key) & mask;
    for (;;) {
        uintptr_t cur = g_large_ht[idx].key;
        if (cur == 0) return NULL;
        if (cur == key) return &g_large_ht[idx];
        idx = (idx + 1) & mask;
    }
}

static void lpp_large_ht_remove(uintptr_t key) {
    if (!g_large_ht) return;
    size_t mask = g_large_ht_cap - 1;
    size_t idx = lpp_large_hash(key) & mask;
    for (;;) {
        uintptr_t cur = g_large_ht[idx].key;
        if (cur == 0) return;
        if (cur == key) {
            g_large_ht[idx].key = LPP_LARGE_TOMB;
            g_large_ht[idx].state = 0;
            return;
        }
        idx = (idx + 1) & mask;
    }
}

static int lpp_small_arena_init(void) {
    if (g_small_arena_len >= LPP_MAX_SMALL_ARENAS) return 0;
    size_t bytes = (size_t)LPP_SMALL_SLOTS * (size_t)LPP_SMALL_SLOT_BYTES;
    void *ptr = mmap(NULL, bytes, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (ptr == MAP_FAILED || !ptr) return 0;
    size_t idx = g_small_arena_len;
    LppSmallArena *a = &g_small_arenas[idx];
    memset(a, 0, sizeof(*a));
    a->base = (uintptr_t)ptr;
    a->end = a->base + bytes;
    a->slots = (LppSmallSlot *)calloc(LPP_SMALL_SLOTS, sizeof(LppSmallSlot));
    atomic_store_explicit(&g_lpp_small_base[idx], a->base, memory_order_relaxed);
    atomic_store_explicit(&g_lpp_small_end[idx], a->end, memory_order_relaxed);
    g_small_arena_len = idx + 1;
    atomic_store_explicit(&g_lpp_small_cnt, g_small_arena_len, memory_order_release);
    return 1;
}

static int lpp_small_pop_slot(LppSmallArena *a, size_t *out_slot) {
    if (a->ready_len > 0) {
        *out_slot = (size_t)a->ready[--a->ready_len];
        return 1;
    }
    if (a->qcount >= LPP_SMALL_Q_LEN) {
        *out_slot = (size_t)a->qring[a->qhead];
        a->qhead = (a->qhead + 1) & (LPP_SMALL_Q_LEN - 1);
        a->qcount--;
        return 1;
    }
    if (a->bump < LPP_SMALL_SLOTS) {
        *out_slot = a->bump++;
        return 1;
    }
    return 0;
}

static void lpp_small_push_freed(LppSmallArena *a, size_t slot_idx) {
    if (a->qcount == LPP_SMALL_Q_LEN) {
        uint16_t ev = a->qring[a->qhead];
        a->qhead = (a->qhead + 1) & (LPP_SMALL_Q_LEN - 1);
        a->qcount--;
        if (a->ready_len == a->ready_cap) {
            size_t nc = a->ready_cap ? (a->ready_cap * 2) : 256;
            a->ready = (uint16_t *)realloc(a->ready, nc * sizeof(uint16_t));
            a->ready_cap = nc;
        }
        a->ready[a->ready_len++] = ev;
    }
    a->qring[a->qtail] = (uint16_t)slot_idx;
    a->qtail = (a->qtail + 1) & (LPP_SMALL_Q_LEN - 1);
    a->qcount++;
}

static inline size_t lpp_small_align_off(size_t sz) {
    if (sz == 0) return 1;
    if (sz < 4) return sz;
    if (sz < 8) return (sz + 3) & ~(size_t)3;
    if (sz < 16) return (sz + 7) & ~(size_t)7;
    return (sz + 15) & ~(size_t)15;
}

static inline int lpp_find_small(uintptr_t addr, size_t *out_ai, size_t *out_si) {
    for (size_t i = 0; i < g_small_arena_len; i++) {
        if (addr >= g_small_arenas[i].base && addr < g_small_arenas[i].end) {
            *out_ai = i;
            *out_si = (size_t)((addr - g_small_arenas[i].base) >> 13);
            return 1;
        }
    }
    return 0;
}

static uintptr_t lpp_alloc_small_locked(size_t sz) {
    if (g_small_arena_len == 0) lpp_small_arena_init();
    size_t off = lpp_small_align_off(sz);
    for (size_t i = 0; i < g_small_arena_len; i++) {
        size_t si = 0;
        if (lpp_small_pop_slot(&g_small_arenas[i], &si)) {
            uintptr_t sbase = g_small_arenas[i].base + si * LPP_SMALL_SLOT_BYTES;
            mprotect((void *)sbase, 4096, PROT_READ | PROT_WRITE);
            uintptr_t up = sbase + 4096 - off;
            g_small_arenas[i].slots[si].user_ptr = up;
            g_small_arenas[i].slots[si].req_sz = sz;
            g_small_arenas[i].slots[si].state = 1;
            return up;
        }
    }
    if (lpp_small_arena_init()) {
        size_t i = g_small_arena_len - 1;
        size_t si = 0;
        if (lpp_small_pop_slot(&g_small_arenas[i], &si)) {
            uintptr_t sbase = g_small_arenas[i].base + si * LPP_SMALL_SLOT_BYTES;
            mprotect((void *)sbase, 4096, PROT_READ | PROT_WRITE);
            uintptr_t up = sbase + 4096 - off;
            g_small_arenas[i].slots[si].user_ptr = up;
            g_small_arenas[i].slots[si].req_sz = sz;
            g_small_arenas[i].slots[si].state = 1;
            return up;
        }
    }
    return 0;
}

static uintptr_t lpp_alloc_large_locked(size_t sz) {
    size_t data_bytes = (sz + 4095) & ~(size_t)4095;
    size_t off = (sz + 15) & ~(size_t)15;
    uintptr_t base = 0;
    for (size_t k = 0; k < g_large_cache_len; k++) {
        size_t pos = (g_large_cache_head + k) % 65;
        LppLargeCached *c = &g_large_cache[pos];
        if (c->data_bytes == data_bytes && (g_large_free_seq - c->free_seq) >= 16) {
            base = c->base;
            g_large_cached_bytes -= c->data_bytes;
            lpp_large_ht_remove(c->user_ptr);
            /* shift remaining elements */
            for (size_t m = k; m + 1 < g_large_cache_len; m++) {
                size_t p0 = (g_large_cache_head + m) % 65;
                size_t p1 = (g_large_cache_head + m + 1) % 65;
                g_large_cache[p0] = g_large_cache[p1];
            }
            g_large_cache_len--;
            mprotect((void *)base, data_bytes, PROT_READ | PROT_WRITE);
            break;
        }
    }
    if (!base) {
        void *ptr = mmap(NULL, data_bytes + 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (ptr == MAP_FAILED || !ptr) return 0;
        base = (uintptr_t)ptr;
        mprotect((void *)(base + data_bytes), 4096, PROT_NONE);
    }
    uintptr_t up = base + data_bytes - off;
    LppLargeEntry e = { up, base, data_bytes, sz, 1 };
    lpp_large_ht_insert(e);
    return up;
}

void lpp_safe_set_regions(int64_t stk_base, int64_t stk_end, int64_t gbase, int64_t gend) {
    atomic_store_explicit(&g_lpp_stk_base, (uintptr_t)stk_base, memory_order_relaxed);
    atomic_store_explicit(&g_lpp_stk_end, (uintptr_t)stk_end, memory_order_relaxed);
    atomic_store_explicit(&g_lpp_glob_base, (uintptr_t)gbase, memory_order_relaxed);
    atomic_store_explicit(&g_lpp_glob_end, (uintptr_t)gend, memory_order_relaxed);
}

int64_t lpp_safe_malloc(int64_t sz) {
    if (sz < 0) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-ALLOC: negative allocation size\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }
    size_t usz = (size_t)sz;
    lpp_safe_lock_acquire();
    uintptr_t p = (usz <= 4096) ? lpp_alloc_small_locked(usz) : 0;
    if (!p) p = lpp_alloc_large_locked(usz);
    lpp_safe_lock_release();
    return (int64_t)p;
}

int64_t lpp_safe_calloc(int64_t nmemb, int64_t sz) {
    if (nmemb < 0 || sz < 0) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-ALLOC: negative allocation size\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }
    uint64_t tot = (uint64_t)nmemb * (uint64_t)sz;
    int64_t p = lpp_safe_malloc((int64_t)tot);
    if (p != 0 && tot > 0) memset((void *)(uintptr_t)p, 0, (size_t)tot);
    return p;
}

void lpp_safe_free(int64_t p) {
    if (p == 0) return;
    uintptr_t up = (uintptr_t)p;
    if (up < 4096) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }
    uintptr_t sb = atomic_load_explicit(&g_lpp_stk_base, memory_order_relaxed);
    uintptr_t se = atomic_load_explicit(&g_lpp_stk_end, memory_order_relaxed);
    if (sb != 0 && up >= sb && up < se) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }
    uintptr_t gb = atomic_load_explicit(&g_lpp_glob_base, memory_order_relaxed);
    uintptr_t ge = atomic_load_explicit(&g_lpp_glob_end, memory_order_relaxed);
    if (gb != 0 && up >= gb && up < ge) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }

    lpp_safe_lock_acquire();
    size_t ai = 0, si = 0;
    if (lpp_find_small(up, &ai, &si)) {
        LppSmallSlot *slot = &g_small_arenas[ai].slots[si];
        if (slot->state == 2 && slot->user_ptr == up) {
            lpp_safe_lock_release();
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-DOUBLE-FREE: double free detected\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        if (slot->state != 1 || slot->user_ptr != up) {
            lpp_safe_lock_release();
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        slot->state = 2;
        uintptr_t sbase = g_small_arenas[ai].base + si * LPP_SMALL_SLOT_BYTES;
        mprotect((void *)sbase, 4096, PROT_NONE);
        lpp_small_push_freed(&g_small_arenas[ai], si);
        lpp_safe_lock_release();
        return;
    }
    LppLargeEntry *e = lpp_large_ht_find(up);
    if (e) {
        if (e->state == 2) {
            lpp_safe_lock_release();
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-DOUBLE-FREE: double free detected\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        e->state = 2;
        uintptr_t base = e->base;
        size_t data_bytes = e->data_bytes;
        mprotect((void *)base, data_bytes, PROT_NONE);
        g_large_free_seq++;
        size_t tail = (g_large_cache_head + g_large_cache_len) % 65;
        g_large_cache[tail].user_ptr = up;
        g_large_cache[tail].base = base;
        g_large_cache[tail].data_bytes = data_bytes;
        g_large_cache[tail].free_seq = g_large_free_seq;
        g_large_cache_len++;
        g_large_cached_bytes += data_bytes;
        while (g_large_cache_len > 64 || g_large_cached_bytes > 64ULL * 1024ULL * 1024ULL) {
            LppLargeCached ev = g_large_cache[g_large_cache_head];
            g_large_cache_head = (g_large_cache_head + 1) % 65;
            g_large_cache_len--;
            g_large_cached_bytes -= ev.data_bytes;
            lpp_large_ht_remove(ev.user_ptr);
            munmap((void *)ev.base, ev.data_bytes + 4096);
        }
        lpp_safe_lock_release();
        return;
    }
    lpp_safe_lock_release();
    free((void *)up);
}

int64_t lpp_safe_realloc(int64_t p, int64_t sz) {
    if (sz < 0) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-ALLOC: negative allocation size\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }
    if (p == 0) return lpp_safe_malloc(sz);
    uintptr_t up = (uintptr_t)p;
    int tracked = 0;
    size_t old_sz = 0;
    lpp_safe_lock_acquire();
    size_t ai = 0, si = 0;
    if (lpp_find_small(up, &ai, &si)) {
        LppSmallSlot *slot = &g_small_arenas[ai].slots[si];
        if (slot->state == 2 && slot->user_ptr == up) {
            lpp_safe_lock_release();
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        if (slot->state != 1 || slot->user_ptr != up) {
            lpp_safe_lock_release();
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-PROVENANCE: free() on invalid or non-heap pointer\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        tracked = 1;
        old_sz = slot->req_sz;
    } else {
        LppLargeEntry *e = lpp_large_ht_find(up);
        if (e) {
            if (e->state == 2) {
                lpp_safe_lock_release();
                static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n";
                lpp_safe_trap_exit(m, sizeof(m) - 1);
            }
            tracked = 1;
            old_sz = e->req_sz;
        }
    }
    lpp_safe_lock_release();
    if (!tracked) return (int64_t)(uintptr_t)realloc((void *)up, (size_t)sz);
    if (sz == 0) {
        lpp_safe_free(p);
        return 0;
    }
    int64_t np = lpp_safe_malloc(sz);
    if (np != 0 && old_sz > 0) {
        size_t cpy = (old_sz < (size_t)sz) ? old_sz : (size_t)sz;
        memcpy((void *)(uintptr_t)np, (const void *)up, cpy);
    }
    lpp_safe_free(p);
    return np;
}

void lpp_safe_chk_range(int64_t dst, int64_t n) {
    if (n == 0) return;
    if (n < 0) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-MEMOP: negative length\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }
    uintptr_t udst = (uintptr_t)dst;
    if (udst < 4096) {
        static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-NULL: null or low-page pointer dereference\n";
        lpp_safe_trap_exit(m, sizeof(m) - 1);
    }
    size_t un = (size_t)n;
    lpp_safe_lock_acquire();
    size_t ai = 0, si = 0;
    if (lpp_find_small(udst, &ai, &si)) {
        LppSmallSlot slot = g_small_arenas[ai].slots[si];
        lpp_safe_lock_release();
        if (slot.state == 2) {
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        if (slot.state != 1 || udst < slot.user_ptr || (udst - slot.user_ptr) + un > slot.req_sz) {
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-HEAP-OOB: direct load/store exceeds allocation size\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        return;
    }
    LppLargeEntry *e = lpp_large_ht_find(udst);
    if (e) {
        uint8_t st = e->state;
        size_t rsz = e->req_sz;
        lpp_safe_lock_release();
        if (st == 2) {
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-UAF: direct load/store on freed heap block\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        if (un > rsz) {
            static const char m[] = "c2lpp SAFETY TRAP: C2-SAFE-HEAP-OOB: direct load/store exceeds allocation size\n";
            lpp_safe_trap_exit(m, sizeof(m) - 1);
        }
        return;
    }
    lpp_safe_lock_release();
}
#else
void lpp_safe_set_regions(int64_t stk_base, int64_t stk_end, int64_t gbase, int64_t gend) {
    (void)stk_base; (void)stk_end; (void)gbase; (void)gend;
}
int64_t lpp_safe_malloc(int64_t sz) {
    return (sz < 0) ? 0 : (int64_t)(uintptr_t)malloc((size_t)sz);
}
int64_t lpp_safe_calloc(int64_t nmemb, int64_t sz) {
    return (nmemb < 0 || sz < 0) ? 0 : (int64_t)(uintptr_t)calloc((size_t)nmemb, (size_t)sz);
}
int64_t lpp_safe_realloc(int64_t p, int64_t sz) {
    return (sz < 0) ? 0 : (int64_t)(uintptr_t)realloc((void *)(uintptr_t)p, (size_t)sz);
}
void lpp_safe_free(int64_t p) { free((void *)(uintptr_t)p); }
void lpp_safe_chk_range(int64_t dst, int64_t n) { (void)dst; (void)n; }
#endif
