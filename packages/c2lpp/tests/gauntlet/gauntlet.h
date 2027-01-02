#ifndef GAUNTLET_H
#define GAUNTLET_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Deterministic splitmix64-style checksum mixer */
static inline uint64_t g_mix(uint64_t h, uint64_t v) {
    h ^= v + 0x9e3779b97f4a7c15ULL + (h << 6) + (h >> 2);
    h ^= h >> 30;
    h *= 0xbf58476d1ce4e5b9ULL;
    h ^= h >> 27;
    h *= 0x94d049bb133111ebULL;
    h ^= h >> 31;
    return h;
}

/* Shared static constructor order log */
extern int g_ctor_log[16];
extern int g_ctor_count;
void g_record_ctor(int id);

/* Cross-TU variadic function pointer exported by C */
typedef double (*gauntlet_var_fn_t)(int count, ...);
double c_variadic_mixed(int count, ...);
gauntlet_var_fn_t c_get_variadic_fn(void);

/* Cross-TU __int128 functions across C, C++, and Rust */
__int128 c_i128_combine(__int128 a, __int128 b, int shift);
__int128 cpp2_i128_mul_add(__int128 a, __int128 b, __int128 c);
__int128 rs_i128_direct_math(__int128 a, __int128 b);
void rs_i128_checked_ops(uint64_t alo, uint64_t ahi, uint64_t blo, uint64_t bhi,
                         uint64_t *out_lo, uint64_t *out_hi, uint32_t *out_flags);

/* Large >16B sret struct passed/returned by value across C, C++, and Rust */
typedef struct {
    int64_t v[5];
} BigResult;

BigResult rs_make_big_sret(int64_t a, int64_t b);
BigResult cpp2_transform_big_sret(BigResult in, int64_t k);

/* Cross-language function pointer passed from C/C++ into Rust */
typedef int64_t (*binop_cb_t)(int64_t, int64_t);
int64_t rs_invoke_callback(binop_cb_t cb, int64_t a, int64_t b);

/* Cross-language callbacks */
int64_t c_callback_for_rust(int64_t x, int64_t y);
int64_t c_callback_for_cpp(int64_t a, double b);
int64_t cpp_callback_for_c(int64_t a, int64_t b);
int64_t cpp_callback_for_rust(int64_t tag, int64_t val);

/* Rust entrypoints */
uint64_t rs_run_gauntlet(int64_t seed);
int64_t rs_callback_for_c(int64_t x, int64_t y);
uint64_t rs_bitops_and_sat(uint64_t x, uint64_t y, int64_t sx, int64_t sy);
uint64_t rs_sat_narrow(int8_t a8, int8_t b8, int16_t a16, int16_t b16,
                       uint32_t u32a, uint32_t u32b, int32_t s32a, int32_t s32b);
uint64_t rs_vec_autovec_kernel(const int32_t *a, const int32_t *b, int32_t *out, size_t n);
int64_t rs_vec_i64_dot(const int64_t *a, const int64_t *b, size_t n);

/* C entrypoint */
uint64_t run_c_gauntlet(int64_t seed);

#ifdef __cplusplus
}
#endif

#endif /* GAUNTLET_H */
