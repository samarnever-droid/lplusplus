#ifndef CPP_SHARED_HPP
#define CPP_SHARED_HPP

#include <cstdint>

/* Multiple + virtual inheritance hierarchy with secondary vtables & thunks */
struct VBase {
    int64_t v_seed;
    explicit VBase(int64_t s);
    virtual ~VBase();
    virtual int64_t v_eval(int64_t x) const;
    virtual int64_t v_id() const;
};

struct BaseA : virtual VBase {
    int64_t a_val;
    BaseA(int64_t s, int64_t a);
    ~BaseA() override;
    virtual int64_t a_compute(int64_t x) const;
    int64_t v_eval(int64_t x) const override;
};

struct BaseB : virtual VBase {
    int64_t b_val;
    BaseB(int64_t s, int64_t b);
    ~BaseB() override;
    virtual int64_t b_compute(int64_t x, int64_t y) const;
    int64_t v_eval(int64_t x) const override;
};

/* 16-byte struct returned by value across virtual dispatch */
struct Pair16 {
    int64_t lo;
    int64_t hi;
};

/* Non-virtual secondary base to force non-zero this-adjustment thunks */
struct SideMixin {
    int64_t m_tag;
    explicit SideMixin(int64_t t);
    virtual ~SideMixin();
    virtual int64_t side_op(int64_t x) const;
    virtual int64_t side_tag() const;
    virtual double side_scale(double x) const;
    virtual Pair16 side_pair(int64_t x) const;
};

struct Diamond : BaseA, BaseB, SideMixin {
    int64_t d_extra;
    Diamond(int64_t s, int64_t a, int64_t b, int64_t m, int64_t d);
    ~Diamond() override;
    int64_t v_eval(int64_t x) const override;
    int64_t v_id() const override;
    int64_t a_compute(int64_t x) const override;
    int64_t b_compute(int64_t x, int64_t y) const override;
    int64_t side_op(int64_t x) const override;
    double side_scale(double x) const override;
    Pair16 side_pair(int64_t x) const override;
};

/* Cross-TU extern thread_local variable owned by unit_cpp2.cpp */
extern thread_local int64_t g_shared_tls;
int64_t cpp2_bump_shared_tls(int64_t delta);

/* Cross-TU factories returning upcasted pointers */
struct DiamondViews {
    Diamond *as_diamond;
    VBase *as_vbase;
    BaseA *as_a;
    BaseB *as_b;
    SideMixin *as_side;
};

DiamondViews cpp2_make_diamond(int64_t s, int64_t a, int64_t b, int64_t m, int64_t d);
int64_t cpp2_dispatch_all(VBase *vb, BaseA *ba, BaseB *bb, SideMixin *sm, int64_t x);
int64_t cpp2_get_dtor_count();

/* weak_odr explicit template instantiation + extern template */
template <typename T>
struct Accumulator {
    static T shared_total;
    T bias;
    explicit Accumulator(T b) : bias(b) {}
    T add_and_record(T x) {
        T out = x + bias;
        shared_total += out;
        return shared_total;
    }
    static T current() { return shared_total; }
};

template <typename T>
T Accumulator<T>::shared_total = T(1000);

/* linkonce_odr function-local static merged across TUs */
template <typename T>
inline T &inline_bucket() {
    static T bucket = T(77);
    return bucket;
}

int64_t cpp2_touch_templates(int64_t delta);
const int64_t *cpp2_inline_bucket_addr();
const int64_t *cpp2_acc_shared_addr();

#endif /* CPP_SHARED_HPP */
