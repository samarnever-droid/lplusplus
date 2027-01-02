#![allow(clippy::missing_safety_doc)]

extern "C" {
    fn c_callback_for_rust(x: i64, y: i64) -> i64;
    fn cpp_callback_for_rust(tag: i64, val: i64) -> i64;
}

#[inline(always)]
fn r_mix(mut h: u64, v: u64) -> u64 {
    h ^= v.wrapping_add(0x9e3779b97f4a7c15u64)
          .wrapping_add(h << 6)
          .wrapping_add(h >> 2);
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58476d1ce4e5b9u64);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d049bb133111ebu64);
    h ^= h >> 31;
    h
}

/* Rust tagged union (enum with heterogeneous payloads) */
#[derive(Copy, Clone)]
enum ExprOp {
    Const(i64),
    Pair(i32, i32),
    Wide(u128),
    Blend { a: i64, b: i64, shift: u32 },
}

#[inline(never)]
fn eval_ops(ops: &[ExprOp], init: i64) -> u64 {
    let mut h = 0x5255535400000001u64;
    let mut acc = init;
    for (idx, op) in ops.iter().enumerate() {
        let v: i64 = match *op {
            ExprOp::Const(c) => c.wrapping_add(acc),
            ExprOp::Pair(x, y) => (x as i64).wrapping_mul(17).wrapping_sub(y as i64),
            ExprOp::Wide(w) => {
                let lo = w as u64;
                let hi = (w >> 64) as u64;
                (lo ^ hi.rotate_left(13)) as i64
            }
            ExprOp::Blend { a, b, shift } => {
                let s = shift & 31;
                a.wrapping_add(b.wrapping_shl(s)) ^ (acc >> 1)
            }
        };
        acc = acc.wrapping_mul(3).wrapping_add(v).wrapping_add(idx as i64);
        h = r_mix(h, acc as u64);
    }
    h
}

/* u128 / i128 checked & overflowing arithmetic (emits llvm.{u,s}{add,sub,mul}.with.overflow) */
#[no_mangle]
pub unsafe extern "C" fn rs_i128_checked_ops(
    alo: u64,
    ahi: u64,
    blo: u64,
    bhi: u64,
    out_lo: *mut u64,
    out_hi: *mut u64,
    out_flags: *mut u32,
) {
    let a: u128 = (alo as u128) | ((ahi as u128) << 64);
    let b: u128 = (blo as u128) | ((bhi as u128) << 64);
    let sa: i128 = a as i128;
    let sb: i128 = b as i128;

    let (ua, o_ua) = a.overflowing_add(b);
    let (us, o_us) = a.overflowing_sub(b);
    let (um, o_um) = a.overflowing_mul(b);

    let (sadd, o_sa) = sa.overflowing_add(sb);
    let (ssub, o_ss) = sa.overflowing_sub(sb);
    let (smul, o_sm) = (sa >> 32).overflowing_mul(sb >> 32);

    /* Force an actual overflow case too */
    let (max_add, o_max) = u128::MAX.overflowing_add(5);
    let (min_sub, o_min) = i128::MIN.overflowing_sub(3);

    /* 64-bit overflow intrinsics as well */
    let (u64m, o_u64m) = alo.overflowing_mul(blo | 0x8000_0000_0000_0001);
    let (i64a, o_i64a) = (i64::MAX - 10).overflowing_add(42);

    let comb: u128 = ua ^ us ^ um ^ (sadd as u128) ^ (ssub as u128) ^ (smul as u128)
        ^ max_add ^ (min_sub as u128) ^ (u64m as u128) ^ ((i64a as u64) as u128);

    let flags: u32 = ((o_ua as u32) << 0)
        | ((o_us as u32) << 1)
        | ((o_um as u32) << 2)
        | ((o_sa as u32) << 3)
        | ((o_ss as u32) << 4)
        | ((o_sm as u32) << 5)
        | ((o_max as u32) << 6)
        | ((o_min as u32) << 7)
        | ((o_u64m as u32) << 8)
        | ((o_i64a as u32) << 9);

    if !out_lo.is_null() {
        *out_lo = comb as u64;
    }
    if !out_hi.is_null() {
        *out_hi = (comb >> 64) as u64;
    }
    if !out_flags.is_null() {
        *out_flags = flags;
    }
}

/* Bit-manipulation intrinsics (ctlz, cttz, ctpop, bswap, fshl, fshr, bitreverse)
 * + saturating arithmetic (uadd.sat, usub.sat, sadd.sat, ssub.sat) */
#[no_mangle]
pub extern "C" fn rs_bitops_and_sat(x: u64, y: u64, sx: i64, sy: i64) -> u64 {
    let mut h = 0x5255535400000002u64;
    let lz64 = x.leading_zeros() as u64;
    let tz64 = x.trailing_zeros() as u64;
    let pop64 = x.count_ones() as u64;
    let bsw64 = x.swap_bytes();
    let rl64 = x.rotate_left((y & 63) as u32);
    let rr64 = y.rotate_right((x & 63) as u32);
    let brev64 = x.reverse_bits();

    let x32 = x as u32;
    let y32 = y as u32;
    let lz32 = x32.leading_zeros() as u64;
    let tz32 = y32.trailing_zeros() as u64;
    let pop32 = x32.count_ones() as u64;
    let bsw32 = x32.swap_bytes() as u64;
    let rl32 = x32.rotate_left((y32 & 31) as u32) as u64;
    let rr32 = y32.rotate_right((x32 & 31) as u32) as u64;

    /* Saturating arithmetic */
    let usat_a = x.saturating_add(0xFFFF_FFFF_FFFF_FF00u64);
    let usat_s = (x & 0xFF).saturating_sub(0x1000u64);
    let ssat_a = sx.saturating_add(i64::MAX - 10);
    let ssat_s = (-1000i64).saturating_sub(i64::MAX);
    let u32_sa = x32.saturating_add(u32::MAX - 5) as u64;
    let u32_ss = 10u32.saturating_sub(999u32) as u64;
    let i32_sa = (sx as i32).saturating_add(i32::MAX - 3) as i64 as u64;
    let i32_ss = (sy as i32).saturating_sub(i32::MAX) as i64 as u64;

    for v in [
        lz64, tz64, pop64, bsw64, rl64, rr64, brev64,
        lz32, tz32, pop32, bsw32, rl32, rr32,
        usat_a, usat_s, ssat_a as u64, ssat_s as u64,
        u32_sa, u32_ss, i32_sa, i32_ss,
    ] {
        h = r_mix(h, v);
    }
    h
}

/* Auto-vectorized tight loops -> emits <4 x i32> / <2 x i64> SIMD IR at -C opt-level=2! */
#[no_mangle]
pub unsafe extern "C" fn rs_vec_autovec_kernel(
    a: *const i32,
    b: *const i32,
    out: *mut i32,
    n: usize,
) -> u64 {
    if a.is_null() || b.is_null() || out.is_null() || n == 0 {
        return 0;
    }
    let sa = core::slice::from_raw_parts(a, n);
    let sb = core::slice::from_raw_parts(b, n);
    let so = core::slice::from_raw_parts_mut(out, n);

    for ((dst, &x), &y) in so.iter_mut().zip(sa.iter()).zip(sb.iter()) {
        *dst = x.wrapping_mul(3).wrapping_add(y ^ 0x5A5A);
    }

    let mut sum: i32 = 0;
    for &v in so.iter() {
        sum = sum.wrapping_add(v);
    }
    sum as i64 as u64
}

#[no_mangle]
pub unsafe extern "C" fn rs_vec_i64_dot(a: *const i64, b: *const i64, n: usize) -> i64 {
    if a.is_null() || b.is_null() || n == 0 {
        return 0;
    }
    let sa = core::slice::from_raw_parts(a, n);
    let sb = core::slice::from_raw_parts(b, n);
    let mut acc: i64 = 0;
    for (&x, &y) in sa.iter().zip(sb.iter()) {
        acc = acc.wrapping_add(x.wrapping_mul(y));
    }
    acc
}

#[repr(C)]
pub struct BigResult {
    pub v: [i64; 5],
}

#[no_mangle]
pub extern "C" fn rs_make_big_sret(a: i64, b: i64) -> BigResult {
    BigResult {
        v: [a + b, a - b, a ^ b, a.wrapping_mul(3) + b, b.wrapping_mul(7) - a],
    }
}

#[no_mangle]
pub extern "C" fn rs_invoke_callback(cb: extern "C" fn(i64, i64) -> i64, a: i64, b: i64) -> i64 {
    cb(a.wrapping_add(11), b.wrapping_sub(7))
}

#[no_mangle]
pub extern "C" fn rs_i128_direct_math(a: i128, b: i128) -> i128 {
    let (s, o1) = a.overflowing_add(b);
    let (d, o2) = a.overflowing_sub(b);
    let (ua, o3) = (a as u128).overflowing_add(b as u128);
    let (us, o4) = (a as u128).overflowing_sub(b as u128);
    let mask = ((o1 as i128) << 0) | ((o2 as i128) << 1) | ((o3 as i128) << 2) | ((o4 as i128) << 3);
    s ^ d ^ (ua as i128) ^ (us as i128) ^ mask
}

#[no_mangle]
pub extern "C" fn rs_sat_narrow(
    a8: i8,
    b8: i8,
    a16: i16,
    b16: i16,
    u32a: u32,
    u32b: u32,
    s32a: i32,
    s32b: i32,
) -> u64 {
    let mut h = 0x5255535400000009u64;
    for v in [
        a8.saturating_add(b8) as i64 as u64,
        a8.saturating_sub(b8) as i64 as u64,
        a16.saturating_add(b16) as i64 as u64,
        a16.saturating_sub(b16) as i64 as u64,
        u32a.saturating_add(u32b) as u64,
        u32a.saturating_sub(u32b) as u64,
        s32a.saturating_add(s32b) as i64 as u64,
        s32a.saturating_sub(s32b) as i64 as u64,
    ] {
        h = r_mix(h, v);
    }
    h
}

#[no_mangle]
pub extern "C" fn rs_callback_for_c(x: i64, y: i64) -> i64 {
    x.wrapping_mul(13).wrapping_add(y.rotate_left(7))
}

#[no_mangle]
pub extern "C" fn rs_run_gauntlet(seed: i64) -> u64 {
    let mut h = 0x52555354C0DE0000u64;

    /* 1. Rust enum slice evaluation */
    let ops = [
        ExprOp::Const(seed),
        ExprOp::Pair(-1234, 5678),
        ExprOp::Wide(((seed as u128) << 64) | 0xDEADBEEFCAFEBABEu128),
        ExprOp::Blend { a: seed ^ 0x12345, b: -77, shift: 9 },
        ExprOp::Const(-99999),
        ExprOp::Pair(42, -42),
    ];
    h = r_mix(h, eval_ops(&ops, seed));

    /* 2. Slice windows & chunks_exact iterators */
    let data: [i64; 12] = [
        seed, seed + 1, -seed, 42, 1337, -777,
        99999, -123456, 7, 11, 13, 17,
    ];
    let mut w_acc: i64 = 0;
    for w in data.windows(3) {
        if let [x, y, z] = *w {
            w_acc = w_acc.wrapping_add(x.wrapping_mul(3).wrapping_sub(y).wrapping_add(z));
        }
    }
    for ch in data.chunks_exact(4) {
        if let [a, b, c, d] = *ch {
            w_acc = w_acc ^ (a.wrapping_add(b).wrapping_sub(c).wrapping_add(d));
        }
    }
    h = r_mix(h, w_acc as u64);

    /* 3. Bitops + saturating arithmetic (including narrow i8/i16/i32/u32 runtime sat) */
    h = r_mix(h, rs_bitops_and_sat(seed as u64, 0xF0E1D2C3B4A59687u64, seed, -seed));
    h = r_mix(h, rs_bitops_and_sat(0, 1, i64::MIN / 2, i64::MAX / 2));
    h = r_mix(h, rs_sat_narrow(100, 90, -25000, 20000, 15, 9999, 2_000_000_000, 1_000_000_000));
    h = r_mix(h, rs_sat_narrow(-100, 90, 25000, -20000, u32::MAX - 5, 100, -2_000_000_000, 1_000_000_000));

    /* 4. Callbacks into BOTH C and C++ from Rust */
    let from_c = unsafe { c_callback_for_rust(seed, w_acc) };
    let from_cpp = unsafe { cpp_callback_for_rust(17, from_c) };
    h = r_mix(h, from_c as u64);
    h = r_mix(h, from_cpp as u64);

    h
}
