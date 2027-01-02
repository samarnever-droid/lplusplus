#include "cpp_shared.hpp"
#include "gauntlet.h"

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <iostream>
#include <mutex>
#include <new>
#include <string>
#include <thread>
#include <vector>

/* extern template prevents duplicate instantiation; resolves against weak_odr in unit_cpp2.cpp */
extern template struct Accumulator<int64_t>;

/* Priority 200 constructor (runs after 101 and 150, before 65535) */
__attribute__((constructor(200)))
static void cpp_ctor_prio_200() {
    g_record_ctor(200);
}

/* Normal C++ global constructor (default priority 65535) */
struct CppGlobalInit {
    int64_t value;
    CppGlobalInit() : value(4242) { g_record_ctor(65535); }
};
static CppGlobalInit g_cpp_global_init;

/* thread_local variables to test true per-thread TLS isolation */
thread_local int64_t tls_acc = 777;
thread_local uint64_t tls_tag = 0x123456789ABCDEF0ULL;

extern "C" int64_t cpp_callback_for_c(int64_t a, int64_t b) {
    return (a * 5 - b * 3) ^ g_cpp_global_init.value;
}

extern "C" int64_t cpp_callback_for_rust(int64_t tag, int64_t val) {
    return tag * 31 + (val ^ 0x5A5A5A) + c_callback_for_cpp(tag, (double)val * 0.25);
}

static uint64_t test_ctor_order() {
    /* Expect exact order: 101, 150, 200, 65535, 65535 */
    if (g_ctor_count != 5 ||
        g_ctor_log[0] != 101 ||
        g_ctor_log[1] != 150 ||
        g_ctor_log[2] != 200 ||
        g_ctor_log[3] != 65535 ||
        g_ctor_log[4] != 65535) {
        std::cerr << "FAIL: ctor priority order mismatch! count=" << g_ctor_count << " log=[";
        for (int i = 0; i < g_ctor_count; i++) {
            std::cerr << (i ? "," : "") << g_ctor_log[i];
        }
        std::cerr << "]\n";
        std::exit(10);
    }
    uint64_t h = 0xAA00000000000001ULL;
    for (int i = 0; i < g_ctor_count; i++) {
        h = g_mix(h, (uint64_t)g_ctor_log[i]);
    }
    return h;
}

static uint64_t test_mi_vi_cross_tu() {
    uint64_t h = 0xBB00000000000002ULL;
    DiamondViews v = cpp2_make_diamond(11, 22, 33, 44, 55);

    /* Direct virtual dispatch in unit_cpp.cpp through EVERY base pointer */
    int64_t r1 = v.as_vbase->v_eval(7);
    int64_t r2 = v.as_vbase->v_id();
    int64_t r3 = v.as_a->a_compute(13);
    int64_t r4 = v.as_a->v_eval(19);
    int64_t r5 = v.as_b->b_compute(23, 5);
    int64_t r6 = v.as_b->v_eval(29);
    int64_t r7 = v.as_side->side_op(31);
    int64_t r8 = v.as_side->side_tag();
    double rd = v.as_side->side_scale(2.5);
    Pair16 rp = v.as_side->side_pair(123);

    /* Cross-TU dispatch helper */
    int64_t r9 = cpp2_dispatch_all(v.as_vbase, v.as_a, v.as_b, v.as_side, 41);

    /* Virtual delete through secondary non-primary base pointer (SideMixin*)! */
    delete v.as_side;
    int64_t dc1 = cpp2_get_dtor_count();

    /* Also construct locally and delete through BaseB* (virtual base hierarchy)! */
    DiamondViews v2 = cpp2_make_diamond(3, 5, 7, 9, 11);
    int64_t r10 = v2.as_b->b_compute(100, 37) + v2.as_side->side_op(77);
    delete v2.as_b;
    int64_t dc2 = cpp2_get_dtor_count();

    if (dc1 != 11111 || dc2 != 22222) {
        std::cerr << "FAIL: virtual destructor count mismatch dc1=" << dc1 << " dc2=" << dc2 << "\n";
        std::exit(11);
    }

    int64_t vals[] = { r1, r2, r3, r4, r5, r6, r7, r8, (int64_t)(rd * 100.0), rp.lo, rp.hi, r9, r10, dc1, dc2 };
    for (int64_t x : vals) h = g_mix(h, (uint64_t)x);
    return h;
}

static uint64_t test_templates_cross_tu() {
    uint64_t h = 0xCC00000000000003ULL;

    /* Check pointer identity for linkonce_odr inline function-local static & weak_odr static member */
    const int64_t *b_local = &inline_bucket<int64_t>();
    const int64_t *b_other = cpp2_inline_bucket_addr();
    const int64_t *a_local = &Accumulator<int64_t>::shared_total;
    const int64_t *a_other = cpp2_acc_shared_addr();

    if (b_local != b_other) {
        std::cerr << "FAIL: linkonce_odr inline_bucket not merged across TUs!\n";
        std::exit(12);
    }
    if (a_local != a_other) {
        std::cerr << "FAIL: weak_odr Accumulator::shared_total not merged across TUs!\n";
        std::exit(13);
    }

    Accumulator<int64_t> acc(10);
    int64_t v1 = acc.add_and_record(50);          /* 1000 + 60 = 1060 */
    inline_bucket<int64_t>() += 100;              /* 77 + 100 = 177 */
    int64_t v2 = cpp2_touch_templates(40);        /* acc: 1060 + 65 = 1125; bucket: 177 + 80 = 257; sum = 1382 */
    int64_t v3 = Accumulator<int64_t>::current(); /* 1125 */
    int64_t v4 = inline_bucket<int64_t>();        /* 257 */

    if (v1 != 1060 || v2 != 1382 || v3 != 1125 || v4 != 257) {
        std::cerr << "FAIL: template state mismatch v1=" << v1 << " v2=" << v2
                  << " v3=" << v3 << " v4=" << v4 << "\n";
        std::exit(14);
    }
    h = g_mix(h, (uint64_t)v1);
    h = g_mix(h, (uint64_t)v2);
    h = g_mix(h, (uint64_t)v3);
    h = g_mix(h, (uint64_t)v4);
    return h;
}

static uint64_t test_multithreading_and_tls() {
    uint64_t h = 0xDD00000000000004ULL;

    /* Set main thread's local + cross-TU TLS values before spawning workers */
    tls_acc = 99999;
    tls_tag = 0xFEEDFACECAFEBEEFULL;
    g_shared_tls = 555555;

    std::atomic<int64_t> atom_sum(0);
    std::atomic<int64_t> atom_cas(0);
    std::atomic<int64_t> atom_xchg(100);
    std::mutex mtx;
    std::vector<int64_t> collected;
    collected.reserve(400);

    std::atomic<int> tls_errors(0);
    uint64_t worker_digests[4] = {0, 0, 0, 0};

    std::vector<std::thread> threads;
    for (int tid = 0; tid < 4; tid++) {
        threads.emplace_back([&, tid]() {
            /* Each worker must see fresh TLS initial values, NOT main thread's 99999! */
            if (tls_acc != 777 || tls_tag != 0x123456789ABCDEF0ULL || g_shared_tls != 31415) {
                tls_errors.fetch_add(1, std::memory_order_relaxed);
            }
            g_shared_tls += (tid + 1) * 10;
            int64_t after_bump = cpp2_bump_shared_tls((tid + 1) * 100);
            if (after_bump != g_shared_tls || after_bump != 31415 + (tid + 1) * 110) {
                tls_errors.fetch_add(100, std::memory_order_relaxed);
            }
            tls_acc += (tid + 1) * 1000;
            tls_tag ^= (uint64_t)(tid + 1) * 0x1111111111111111ULL;

            int64_t local_xchg_sum = 0;
            for (int iter = 0; iter < 100; iter++) {
                int64_t val = (int64_t)(tid * 1000 + iter + 1);
                atom_sum.fetch_add(val, std::memory_order_acq_rel);

                /* compare_exchange_weak loop */
                int64_t expected = atom_cas.load(std::memory_order_acquire);
                while (!atom_cas.compare_exchange_weak(
                    expected, expected + (iter + 1),
                    std::memory_order_acq_rel, std::memory_order_acquire)) {
                }

                /* compare_exchange_strong probe + exchange */
                if ((iter & 7) == 0) {
                    int64_t old = atom_xchg.exchange(val, std::memory_order_acq_rel);
                    local_xchg_sum += (old > 0 ? 1 : 0);
                }

                tls_acc += iter;
                tls_tag = g_mix(tls_tag, (uint64_t)(tid * 256 + iter));

                {
                    std::lock_guard<std::mutex> lk(mtx);
                    collected.push_back(val);
                }
            }

            /* Expected tls_acc: 777 + (tid+1)*1000 + sum(0..99)=4950 */
            int64_t exp_tls = 777 + (tid + 1) * 1000 + 4950;
            if (tls_acc != exp_tls) {
                tls_errors.fetch_add(10, std::memory_order_relaxed);
            }
            worker_digests[tid] = g_mix((uint64_t)tls_acc, tls_tag ^ (uint64_t)local_xchg_sum);
        });
    }

    for (auto &t : threads) t.join();

    /* Main thread's local AND cross-TU TLS MUST remain completely untouched! */
    if (tls_acc != 99999 || tls_tag != 0xFEEDFACECAFEBEEFULL || g_shared_tls != 555555 || tls_errors.load() != 0) {
        std::cerr << "FAIL: TLS corruption! main tls_acc=" << tls_acc
                  << " g_shared_tls=" << g_shared_tls
                  << " tls_errors=" << tls_errors.load() << "\n";
        std::exit(15);
    }

    /* Check atomic & mutex results deterministically */
    /* atom_sum: sum_{tid=0..3} sum_{iter=0..99} (tid*1000 + iter + 1)
       = 4 * 5050 + (0+1+2+3)*1000*100 = 20200 + 600000 = 620200 */
    /* atom_cas: 4 * 5050 = 20200 */
    if (atom_sum.load() != 620200 || atom_cas.load() != 20200 || collected.size() != 400) {
        std::cerr << "FAIL: threading atomic/mutex mismatch sum=" << atom_sum.load()
                  << " cas=" << atom_cas.load() << " vec=" << collected.size() << "\n";
        std::exit(16);
    }

    std::sort(collected.begin(), collected.end());
    int64_t vec_sum = 0;
    for (int64_t v : collected) vec_sum += v;
    if (vec_sum != 620200) {
        std::cerr << "FAIL: mutex vector sum mismatch=" << vec_sum << "\n";
        std::exit(17);
    }

    h = g_mix(h, (uint64_t)atom_sum.load());
    h = g_mix(h, (uint64_t)atom_cas.load());
    h = g_mix(h, (uint64_t)vec_sum);
    for (int i = 0; i < 4; i++) h = g_mix(h, worker_digests[i]);
    h = g_mix(h, (uint64_t)tls_acc);
    h = g_mix(h, tls_tag);
    return h;
}

static uint64_t test_stl_alloc_and_cross_var() {
    uint64_t h = 0xEE00000000000005ULL;

    /* new/delete, new[]/delete[], std::nothrow */
    int64_t *p1 = new int64_t(123456);
    int64_t *p2 = new (std::nothrow) int64_t(654321);
    int64_t *arr = new int64_t[8];
    for (int i = 0; i < 8; i++) arr[i] = (i + 1) * 111;
    h = g_mix(h, (uint64_t)(*p1 + (p2 ? *p2 : 0)));
    for (int i = 0; i < 8; i++) h = g_mix(h, (uint64_t)arr[i]);
    delete p1;
    delete p2;
    delete[] arr;

    /* std::vector + std::string + std::sort */
    std::vector<std::string> words = { "rust", "c++17", "l++", "c11", "gauntlet", "cranelift" };
    std::sort(words.begin(), words.end(), [](const std::string &a, const std::string &b) {
        if (a.size() != b.size()) return a.size() < b.size();
        return a < b;
    });
    std::string joined;
    for (size_t i = 0; i < words.size(); i++) {
        if (i) joined += "|";
        joined += words[i];
    }
    for (unsigned char c : joined) h = g_mix(h, c);

    /* Cross-TU indirect variadic call into unit_c.c */
    gauntlet_var_fn_t vfn = c_get_variadic_fn();
    double vr = vfn(4, 0, 77, 1, 2.25, 2, joined.c_str(), 3, (int64_t)0x5555LL);
    h = g_mix(h, (uint64_t)(int64_t)(vr * 100.0));
    return h;
}

int main() {
    const int64_t seed = 0x13579BDF2468LL;

    uint64_t h_ctor = test_ctor_order();
    uint64_t h_mi   = test_mi_vi_cross_tu();
    uint64_t h_tmpl = test_templates_cross_tu();
    uint64_t h_mt   = test_multithreading_and_tls();
    uint64_t h_stl  = test_stl_alloc_and_cross_var();
    uint64_t h_c    = run_c_gauntlet(seed);
    uint64_t h_rs   = rs_run_gauntlet(seed);

    uint64_t total = 0x9988776655443322ULL;
    total = g_mix(total, h_ctor);
    total = g_mix(total, h_mi);
    total = g_mix(total, h_tmpl);
    total = g_mix(total, h_mt);
    total = g_mix(total, h_stl);
    total = g_mix(total, h_c);
    total = g_mix(total, h_rs);

    std::cout << "h_ctor=" << std::hex << h_ctor
              << " h_mi=" << h_mi
              << " h_tmpl=" << h_tmpl
              << " h_mt=" << h_mt
              << " h_stl=" << h_stl
              << " h_c=" << h_c
              << " h_rs=" << h_rs << "\n";
    std::cout << "GAUNTLET_CHECKSUM=" << total << std::dec << "\n";
    std::cout << "GAUNTLET_PASS\n" << std::flush;
    std::cerr << "[stderr ok]\n" << std::flush;
    return 0;
}
