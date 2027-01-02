#define __NO_INLINE__ 1
#include "gauntlet.h"

#include <alloca.h>
#include <emmintrin.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* Shared constructor log (owned by unit_c.c) */
int g_ctor_log[16];
int g_ctor_count = 0;
static volatile int g_ctor_barrier = 0;

__attribute__((noinline))
void g_record_ctor(int id) {
    g_ctor_barrier = id;
    if (g_ctor_count < 16) {
        g_ctor_log[g_ctor_count++] = id;
    }
}

__attribute__((constructor(150)))
static void c_ctor_prio_150(void) {
    g_record_ctor(150);
}

/* =========================================================================
 * 1. Nested variadic functions: va_list, va_copy, indirect variadic calls
 * ========================================================================= */
static double vsum_mixed_inner(int count, va_list ap) {
    double acc = 0.0;
    for (int i = 0; i < count; i++) {
        int tag = va_arg(ap, int);
        if (tag == 0) {
            int v = va_arg(ap, int);
            acc += (double)v;
        } else if (tag == 1) {
            double d = va_arg(ap, double);
            acc += d * 2.5;
        } else if (tag == 2) {
            const char *s = va_arg(ap, const char *);
            if (s) {
                for (size_t k = 0; s[k] != '\0'; k++) {
                    acc += (double)(unsigned char)s[k];
                }
            }
        } else {
            int64_t v64 = va_arg(ap, int64_t);
            acc += (double)(v64 & 0xFFFF);
        }
    }
    return acc;
}

double c_variadic_mixed(int count, ...) {
    va_list ap1, ap2;
    va_start(ap1, count);
    va_copy(ap2, ap1);
    double r1 = vsum_mixed_inner(count, ap1);
    double r2 = vsum_mixed_inner(count, ap2);
    va_end(ap2);
    va_end(ap1);
    return r1 + r2 * 0.5;
}

gauntlet_var_fn_t c_get_variadic_fn(void) {
    return &c_variadic_mixed;
}

static uint64_t test_variadics(void) {
    uint64_t h = 0x1111222233334444ULL;
    double d1 = c_variadic_mixed(4, 0, 42, 1, 3.5, 2, "L++", 3, (int64_t)0x123456789LL);
    gauntlet_var_fn_t volatile fp = c_get_variadic_fn();
    double d2 = fp(5, 1, -1.25, 0, -17, 2, "gauntlet", 3, (int64_t)987654321LL, 1, 8.75);
    int64_t q1 = (int64_t)(d1 * 100.0);
    int64_t q2 = (int64_t)(d2 * 100.0);
    h = g_mix(h, (uint64_t)q1);
    h = g_mix(h, (uint64_t)q2);
    return h;
}

/* =========================================================================
 * 2. qsort + bsearch with struct comparator function pointers
 * ========================================================================= */
typedef struct {
    int32_t key;
    int32_t subkey;
    int64_t payload;
} SortRec;

static int cmp_sort_rec(const void *pa, const void *pb) {
    const SortRec *a = (const SortRec *)pa;
    const SortRec *b = (const SortRec *)pb;
    if (a->key != b->key) return (a->key < b->key) ? -1 : 1;
    if (a->subkey != b->subkey) return (a->subkey < b->subkey) ? -1 : 1;
    return 0;
}

static int cmp_key_only(const void *pkey, const void *pelem) {
    int32_t k = *(const int32_t *)pkey;
    const SortRec *e = (const SortRec *)pelem;
    if (k != e->key) return (k < e->key) ? -1 : 1;
    return 0;
}

static uint64_t test_qsort_bsearch(void) {
    SortRec recs[12] = {
        { 50, 2, 1001 }, { -10, 4, 1002 }, { 30, 1, 1003 }, { 30, 0, 1004 },
        { 99, 9, 1005 }, { -10, 1, 1006 }, { 0, 5, 1007 },  { 77, 3, 1008 },
        { 12, 8, 1009 }, { 50, 0, 1010 },  { -99, 0, 1011 },{ 42, 7, 1012 }
    };
    qsort(recs, 12, sizeof(SortRec), cmp_sort_rec);
    uint64_t h = 0x2222333344445555ULL;
    for (int i = 0; i < 12; i++) {
        h = g_mix(h, (uint64_t)(uint32_t)recs[i].key);
        h = g_mix(h, (uint64_t)(uint32_t)recs[i].subkey);
        h = g_mix(h, (uint64_t)recs[i].payload);
    }
    int32_t keys[5] = { -99, 42, 99, -1000, 1000 };
    for (int i = 0; i < 5; i++) {
        const SortRec *r = (const SortRec *)bsearch(&keys[i], recs, 12, sizeof(SortRec), cmp_key_only);
        h = g_mix(h, r ? (uint64_t)r->payload : (0xCAFE0000ULL + (uint64_t)i));
    }
    return h;
}

/* =========================================================================
 * 3. Packed structs, unaligned loads/stores, bitfields, flexible array members
 * ========================================================================= */
typedef struct __attribute__((packed)) {
    uint8_t tag;
    int64_t big;
    uint16_t mid;
    double dbl;
    int32_t tail;
} PackedWire;

typedef struct {
    int32_t s5 : 5;       /* signed -16..15 */
    uint32_t u11 : 11;    /* crosses byte 0 -> byte 1 */
    int32_t s13 : 13;     /* crosses byte 1 -> byte 3 */
    uint32_t u3 : 3;      /* completes 32 bits */
    int64_t s37 : 37;     /* 64-bit signed bitfield crossing 32-bit boundary */
    uint64_t u27 : 27;
} BitBlob;

typedef struct {
    uint32_t magic;
    uint16_t count;
    uint8_t flags;
    uint8_t pad;
    int64_t items[];
} FlexPacket;

static uint64_t test_packed_bitfields_fam(void) {
    uint64_t h = 0x3333444455556666ULL;

    /* Packed struct at an intentionally odd offset inside a byte buffer */
    unsigned char raw[64];
    memset(raw, 0xA5, sizeof(raw));
    PackedWire *pw = (PackedWire *)(raw + 3);
    pw->tag = 0x7E;
    pw->big = -0x123456789ABCDEF0LL;
    pw->mid = 0xBEEF;
    pw->dbl = -123.625;
    pw->tail = -987654321;

    h = g_mix(h, pw->tag);
    h = g_mix(h, (uint64_t)pw->big);
    h = g_mix(h, pw->mid);
    int64_t dbl_bits = 0;
    double dcopy = pw->dbl;
    memcpy(&dbl_bits, &dcopy, sizeof(dbl_bits));
    h = g_mix(h, (uint64_t)dbl_bits);
    h = g_mix(h, (uint64_t)(uint32_t)pw->tail);

    /* Unaligned raw loads/stores */
    uint64_t uval = 0x0123456789ABCDEFULL;
    memcpy(raw + 5, &uval, sizeof(uval));
    uint64_t uread = 0;
    memcpy(&uread, raw + 5, sizeof(uread));
    h = g_mix(h, uread);

    /* Bitfields crossing byte & 32-bit boundaries */
    BitBlob bf;
    memset(&bf, 0, sizeof(bf));
    bf.s5 = -13;
    bf.u11 = 1973;
    bf.s13 = -3501;
    bf.u3 = 6;
    bf.s37 = -(1LL << 35) + 1234567LL;
    bf.u27 = 0x5ABCDEFU;
    h = g_mix(h, (uint64_t)(int64_t)bf.s5);
    h = g_mix(h, (uint64_t)bf.u11);
    h = g_mix(h, (uint64_t)(int64_t)bf.s13);
    h = g_mix(h, (uint64_t)bf.u3);
    h = g_mix(h, (uint64_t)bf.s37);
    h = g_mix(h, (uint64_t)bf.u27);

    /* Flexible array member */
    size_t n = 11;
    FlexPacket *fp = (FlexPacket *)malloc(sizeof(FlexPacket) + n * sizeof(int64_t));
    fp->magic = 0xF1E81234U;
    fp->count = (uint16_t)n;
    fp->flags = 0x5A;
    fp->pad = 0;
    for (size_t i = 0; i < n; i++) {
        fp->items[i] = (int64_t)(i * i * 7 - 19 * (int64_t)i + 5);
    }
    h = g_mix(h, fp->magic);
    h = g_mix(h, fp->count);
    for (size_t i = 0; i < fp->count; i++) {
        h = g_mix(h, (uint64_t)fp->items[i]);
    }
    free(fp);
    return h;
}

/* =========================================================================
 * 4. __int128 / unsigned __int128 arithmetic + cross-TU pass/return
 * ========================================================================= */
__int128 c_i128_combine(__int128 a, __int128 b, int shift) {
    __int128 prod = a * b;
    __int128 q = (b != 0) ? (prod / (b | 1)) : 0;
    __int128 r = (b != 0) ? (a % ((b < 0 ? -b : b) | 7)) : 0;
    return (q ^ (r << (shift & 31))) + (a >> 3);
}

static uint64_t test_i128(int64_t seed) {
    uint64_t h = 0x4444555566667777ULL;
    __int128 a = (((__int128)0x123456789ABCLL) << 64) | (unsigned __int128)0xFEDCBA9876543210ULL;
    __int128 b = -((((__int128)0x000000000007LL) << 64) | (unsigned __int128)0x0000000000001337ULL);
    __int128 c = (__int128)seed * 1000003;

    __int128 sum = a + b;
    __int128 diff = a - b;
    __int128 prod = (a >> 48) * (b >> 32);
    __int128 sdiv = a / b;
    __int128 srem = a % b;

    unsigned __int128 ua = (unsigned __int128)a;
    unsigned __int128 ub = (((unsigned __int128)0x3ULL) << 64) | 0x987654321ULL;
    unsigned __int128 udiv = ua / ub;
    unsigned __int128 urem = ua % ub;
    unsigned __int128 ushl = (ub << 41) | (ua >> 77);
    __int128 ashr = b >> 5;

    int cmp_bits = ((a > b) << 0) | ((b < a) << 1) | ((ua > ub) << 2) |
                   ((sum != diff) << 3) | ((sdiv * b + srem == a) << 4) |
                   ((udiv * ub + urem == ua) << 5);

    /* Cross-TU __int128 pass & return with C++2 and Rust */
    __int128 cross = cpp2_i128_mul_add(a >> 40, b >> 20, c);
    __int128 comb = c_i128_combine(cross, b, 13);
    __int128 from_rs = rs_i128_direct_math(cross, b);

    __int128 vals[9] = { sum, diff, prod, sdiv, srem, (__int128)udiv, (__int128)ushl, comb + ashr, from_rs };
    for (int i = 0; i < 9; i++) {
        uint64_t lo = (uint64_t)(unsigned __int128)vals[i];
        uint64_t hi = (uint64_t)((unsigned __int128)vals[i] >> 64);
        h = g_mix(h, lo);
        h = g_mix(h, hi);
    }
    h = g_mix(h, (uint64_t)cmp_bits);

    /* Cross-language Rust u128 checked/overflowing ops */
    uint64_t rlo = 0, rhi = 0;
    uint32_t rflags = 0;
    rs_i128_checked_ops((uint64_t)ua, (uint64_t)(ua >> 64),
                        (uint64_t)ub, (uint64_t)(ub >> 64),
                        &rlo, &rhi, &rflags);
    h = g_mix(h, rlo);
    h = g_mix(h, rhi);
    h = g_mix(h, rflags);
    return h;
}

/* =========================================================================
 * 5. Switch jump tables, indirect fnptr tables, volatile, alloca/VLA, memmove
 * ========================================================================= */
typedef int64_t (*binop_fn_t)(int64_t, int64_t);

static int64_t op_add(int64_t a, int64_t b) { return a + b * 3; }
static int64_t op_sub(int64_t a, int64_t b) { return a * 2 - b; }
static int64_t op_xor(int64_t a, int64_t b) { return (a ^ (b << 5)) + 7; }

static int64_t dense_switch(int k, int64_t x) {
    switch (k) {
        case 0: return x + 11;
        case 1: return x * 3 - 7;
        case 2: return x ^ 0x55AA;
        case 3: return (x >> 2) + 99;
        case 4: return x + 444;
        case 5: return -x + 17;
        case 6: /* intentional fallthrough */
            x += 13;
        case 7: return x * 5;
        case 8: return x - 888;
        case 9: return (x << 1) ^ 31;
        case 10: return x + 1010;
        case 11: return x / 3 + 11;
        case 12: return (x % 97) * 19;
        case 13: return x ^ 0x131313;
        case 14: return x + 1414;
        case 15: return x - 1515;
        case 16: return x * 7 + 16;
        case 17: return (x >> 1) - 17;
        case 18: return x + 1818;
        case 19: return x ^ 0xCAFE;
        default: return x + k * 23;
    }
}

static uint64_t test_vla_and_alloca(int n) {
    int64_t vla[n];
    int64_t *dyn = (int64_t *)alloca((size_t)n * sizeof(int64_t));
    for (int i = 0; i < n; i++) {
        vla[i] = (int64_t)(i * 17 - 5);
        dyn[i] = (int64_t)((n - i) * 31 + 3);
    }
    uint64_t h = 0x5555666677778888ULL;
    for (int i = 0; i < n; i++) {
        h = g_mix(h, (uint64_t)(vla[i] ^ dyn[n - 1 - i]));
    }
    return h;
}

static uint64_t test_control_mem_volatile(int64_t seed) {
    uint64_t h = 0x6666777788889999ULL;

    /* Dense switch jump table */
    int64_t acc = seed;
    for (int i = 0; i < 24; i++) {
        acc = dense_switch(i, acc);
        h = g_mix(h, (uint64_t)acc);
    }

    /* Indirect function pointer table mixing C, C++, and Rust functions! */
    binop_fn_t tbl[5] = {
        op_add, op_sub, op_xor, cpp_callback_for_c, rs_callback_for_c
    };
    volatile int idx_mask = 5;
    for (int i = 0; i < 10; i++) {
        int slot = i % idx_mask;
        int64_t r = tbl[slot](acc + i, seed - i * 3);
        h = g_mix(h, (uint64_t)r);
        acc = (acc ^ r) + 1;
    }

    /* Pass C and C++ function pointers INTO Rust for cross-language indirect CFI dispatch! */
    h = g_mix(h, (uint64_t)rs_invoke_callback(op_add, seed, acc));
    h = g_mix(h, (uint64_t)rs_invoke_callback(cpp_callback_for_c, acc, seed));

    /* Large sret (>16B) struct round-trip: Rust -> C++2 -> C */
    BigResult br = rs_make_big_sret(seed, acc);
    BigResult br2 = cpp2_transform_big_sret(br, 19);
    for (int i = 0; i < 5; i++) {
        h = g_mix(h, (uint64_t)br2.v[i]);
    }

    /* Volatile scalar accesses */
    volatile int64_t vreg = seed ^ 0xABCDEF01LL;
    for (int i = 0; i < 6; i++) {
        vreg = (vreg * 33) ^ (int64_t)(i * 97 + 1);
    }
    h = g_mix(h, (uint64_t)vreg);

    /* VLA + alloca with varying dynamic lengths */
    for (int sz = 5; sz <= 13; sz += 4) {
        h = g_mix(h, test_vla_and_alloca(sz));
    }

    /* Overlapping memmove: both forward (dst > src) and backward (dst < src) */
    unsigned char buf[64];
    for (int i = 0; i < 64; i++) buf[i] = (unsigned char)(i * 3 + 7);
    memmove(buf + 10, buf + 2, 30); /* overlapping forward */
    memmove(buf + 4, buf + 12, 28); /* overlapping backward */
    for (int i = 0; i < 64; i++) {
        h = g_mix(h, buf[i]);
    }
    return h;
}

/* =========================================================================
 * 6. Explicit SIMD vectors (vector_size(16), shufflevector, SSE2 intrinsics)
 * ========================================================================= */
typedef int32_t v4i32 __attribute__((vector_size(16)));
typedef int64_t v2i64 __attribute__((vector_size(16)));
typedef float   v4f32 __attribute__((vector_size(16)));

__attribute__((noinline))
static uint64_t test_simd_vectors(int64_t seed) {
    uint64_t h = 0x777788889999AAAAULL;

    v4i32 a = { (int32_t)seed, (int32_t)(seed + 11), (int32_t)(seed - 23), (int32_t)(seed * 3) };
    v4i32 b = { 101, -202, 303, -404 };
    v4i32 sum = a + b;
    v4i32 prod = sum * (v4i32){ 3, 5, 7, 11 };
    v4i32 shuf = __builtin_shufflevector(prod, sum, 3, 0, 5, 2);
    v4i32 cmp = (shuf > a); /* -1 or 0 per lane */
    v4i32 mixed = (shuf ^ cmp) + (a - b);

    for (int i = 0; i < 4; i++) {
        h = g_mix(h, (uint64_t)(uint32_t)mixed[i]);
    }

    v2i64 va = { seed * 13 + 7, -seed * 17 + 99 };
    v2i64 vb = { 0x102030405LL, -0x504030201LL };
    v2i64 vc = (va + vb) ^ __builtin_shufflevector(va, vb, 1, 2);
    v2i64 vcmp = (vc < va);
    h = g_mix(h, (uint64_t)(vc[0] + vcmp[0]));
    h = g_mix(h, (uint64_t)(vc[1] ^ vcmp[1]));

    v4f32 fa = { 1.5f, -2.25f, 4.75f, 8.125f };
    v4f32 fb = { 2.0f, 3.0f, -1.5f, 0.5f };
    v4f32 fc = fa * fb + __builtin_shufflevector(fa, fb, 2, 3, 0, 1);
    for (int i = 0; i < 4; i++) {
        h = g_mix(h, (uint64_t)(int64_t)(fc[i] * 1024.0f));
    }

    /* SSE2 intrinsics (<emmintrin.h>) */
    __m128i ma = _mm_set_epi32(mixed[3], mixed[2], mixed[1], mixed[0]);
    __m128i mb = _mm_set_epi32(19, -29, 37, -41);
    __m128i mc = _mm_add_epi32(_mm_shuffle_epi32(ma, 0xB1), mb);
    __m128i md = _mm_xor_si128(mc, _mm_slli_epi32(mb, 2));
    __m128i eqm = _mm_cmpeq_epi32(md, mc);
    int mask16 = _mm_movemask_epi8(eqm);
    __m128i madd = _mm_madd_epi16(md, mb);
    int32_t out_lanes[4];
    _mm_storeu_si128((__m128i *)out_lanes, _mm_add_epi32(md, madd));
    h = g_mix(h, (uint64_t)(uint32_t)mask16);
    for (int i = 0; i < 4; i++) {
        h = g_mix(h, (uint64_t)(uint32_t)out_lanes[i]);
    }
    return h;
}

/* Cross-language callbacks implemented in C */
int64_t c_callback_for_rust(int64_t x, int64_t y) {
    return (x * 7) ^ (y + 31337);
}

int64_t c_callback_for_cpp(int64_t a, double b) {
    return a * 11 + (int64_t)(b * 100.0);
}

uint64_t run_c_gauntlet(int64_t seed) {
    uint64_t h = 0xC0DEC0DEC0DE0001ULL;
    h = g_mix(h, test_variadics());
    h = g_mix(h, test_qsort_bsearch());
    h = g_mix(h, test_packed_bitfields_fam());
    h = g_mix(h, test_i128(seed));
    h = g_mix(h, test_control_mem_volatile(seed));
    h = g_mix(h, test_simd_vectors(seed));

    /* Call Rust auto-vectorized kernels from C */
    int32_t va[32], vb[32], vout[32];
    int64_t la[16], lb[16];
    for (int i = 0; i < 32; i++) {
        va[i] = (int32_t)(seed + i * 13 - 7);
        vb[i] = (int32_t)(i * 29 - 100);
    }
    for (int i = 0; i < 16; i++) {
        la[i] = seed + i * 101;
        lb[i] = 500 - i * 37;
    }
    uint64_t rvec = rs_vec_autovec_kernel(va, vb, vout, 32);
    h = g_mix(h, rvec);
    for (int i = 0; i < 32; i++) {
        h = g_mix(h, (uint64_t)(uint32_t)vout[i]);
    }
    h = g_mix(h, (uint64_t)rs_vec_i64_dot(la, lb, 16));
    return h;
}
