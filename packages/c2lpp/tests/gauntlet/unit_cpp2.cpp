#include "cpp_shared.hpp"
#include "gauntlet.h"

static int64_t g_dtor_count = 0;

/* Priority 101 constructor (must run FIRST before C 150, C++ 200, and default 65535) */
__attribute__((constructor(101)))
static void cpp2_ctor_prio_101() {
    g_record_ctor(101);
}

/* Normal C++ global object constructor (default priority 65535) */
struct Cpp2GlobalInit {
    Cpp2GlobalInit() { g_record_ctor(65535); }
};
static Cpp2GlobalInit g_cpp2_global_init;

/* Out-of-line implementations for multiple + virtual inheritance */
VBase::VBase(int64_t s) : v_seed(s) {}
VBase::~VBase() { g_dtor_count += 1; }
int64_t VBase::v_eval(int64_t x) const { return v_seed + x; }
int64_t VBase::v_id() const { return 10; }

BaseA::BaseA(int64_t s, int64_t a) : VBase(s), a_val(a) {}
BaseA::~BaseA() { g_dtor_count += 10; }
int64_t BaseA::a_compute(int64_t x) const { return a_val * 3 + x + v_seed; }
int64_t BaseA::v_eval(int64_t x) const { return a_val + v_seed + x * 2; }

BaseB::BaseB(int64_t s, int64_t b) : VBase(s), b_val(b) {}
BaseB::~BaseB() { g_dtor_count += 100; }
int64_t BaseB::b_compute(int64_t x, int64_t y) const { return b_val * 5 + x - y + v_seed; }
int64_t BaseB::v_eval(int64_t x) const { return b_val + v_seed + x * 3; }

SideMixin::SideMixin(int64_t t) : m_tag(t) {}
SideMixin::~SideMixin() { g_dtor_count += 1000; }
int64_t SideMixin::side_op(int64_t x) const { return m_tag ^ x; }
int64_t SideMixin::side_tag() const { return m_tag; }
double SideMixin::side_scale(double x) const { return x * (double)m_tag; }
Pair16 SideMixin::side_pair(int64_t x) const { return Pair16{ m_tag + x, m_tag - x }; }

Diamond::Diamond(int64_t s, int64_t a, int64_t b, int64_t m, int64_t d)
    : VBase(s), BaseA(s, a), BaseB(s, b), SideMixin(m), d_extra(d) {}
Diamond::~Diamond() { g_dtor_count += 10000; }
int64_t Diamond::v_eval(int64_t x) const {
    return v_seed * 2 + a_val * 3 + b_val * 5 + m_tag * 7 + d_extra * 11 + x;
}
int64_t Diamond::v_id() const { return 99 + d_extra; }
int64_t Diamond::a_compute(int64_t x) const { return a_val + d_extra + x * 4 + v_seed; }
int64_t Diamond::b_compute(int64_t x, int64_t y) const { return b_val + d_extra * 2 + x * 3 - y + m_tag; }
int64_t Diamond::side_op(int64_t x) const { return (m_tag * 13 + d_extra + b_val + v_seed) ^ x; }
double Diamond::side_scale(double x) const { return x * (double)(m_tag + d_extra) + (double)v_seed * 0.5; }
Pair16 Diamond::side_pair(int64_t x) const { return Pair16{ d_extra * 100 + x + v_seed, m_tag * 50 - x + a_val }; }

/* Cross-TU thread_local owned by unit_cpp2.cpp */
thread_local int64_t g_shared_tls = 31415;

int64_t cpp2_bump_shared_tls(int64_t delta) {
    g_shared_tls += delta;
    return g_shared_tls;
}

DiamondViews cpp2_make_diamond(int64_t s, int64_t a, int64_t b, int64_t m, int64_t d) {
    Diamond *p = new Diamond(s, a, b, m, d);
    DiamondViews v;
    v.as_diamond = p;
    v.as_vbase = static_cast<VBase *>(p);
    v.as_a = static_cast<BaseA *>(p);
    v.as_b = static_cast<BaseB *>(p);
    v.as_side = static_cast<SideMixin *>(p);
    return v;
}

int64_t cpp2_dispatch_all(VBase *vb, BaseA *ba, BaseB *bb, SideMixin *sm, int64_t x) {
    int64_t r = 0;
    r += vb->v_eval(x) * 3;
    r ^= vb->v_id() * 17;
    r += ba->a_compute(x + 1);
    r += ba->v_eval(x + 2);
    r += bb->b_compute(x + 3, x - 5);
    r += bb->v_eval(x + 4);
    r ^= sm->side_op(x + 5);
    r += sm->side_tag() * 19;
    return r;
}

int64_t cpp2_get_dtor_count() {
    return g_dtor_count;
}

/* Explicit template instantiation -> emits weak_odr symbols! */
template struct Accumulator<int64_t>;

int64_t cpp2_touch_templates(int64_t delta) {
    Accumulator<int64_t> acc(25);
    int64_t t = acc.add_and_record(delta);
    int64_t &b = inline_bucket<int64_t>();
    b += delta * 2;
    return t + b;
}

const int64_t *cpp2_inline_bucket_addr() {
    return &inline_bucket<int64_t>();
}

const int64_t *cpp2_acc_shared_addr() {
    return &Accumulator<int64_t>::shared_total;
}

extern "C" __int128 cpp2_i128_mul_add(__int128 a, __int128 b, __int128 c) {
    return a * b + c * 7 - (a >> 2);
}

extern "C" BigResult cpp2_transform_big_sret(BigResult in, int64_t k) {
    BigResult out;
    for (int i = 0; i < 5; i++) {
        out.v[i] = in.v[4 - i] * k + (int64_t)(i * 101);
    }
    return out;
}
