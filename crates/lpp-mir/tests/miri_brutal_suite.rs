use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lpp_hir::{
    FileSystem, FileSystemError, GraphBuilder, GraphRequest, PackageSpec, ResolutionMode,
    lower_package,
};
use lpp_mir::{
    ExecutionOutcome, ExecutionValue, InterpreterError, InterpreterErrorKind, InterpreterLimits,
    MirBuildOptions, MirFunctionId, StrictConfig, build_mir, execute_mir_brutal,
    execute_mir_strict,
};
use lpp_types::{ShadowInferenceOptions, TypeInterner, infer_hir_package};

#[derive(Debug)]
struct MemFs(BTreeMap<PathBuf, String>);

impl MemFs {
    fn new(src: &str) -> Self {
        Self(BTreeMap::from([(
            PathBuf::from("/miri/main.lpp"),
            src.to_owned(),
        )]))
    }
}

impl FileSystem for MemFs {
    fn is_file(&self, path: &Path) -> Result<bool, FileSystemError> {
        Ok(self.0.contains_key(path))
    }

    fn canonicalize(&self, path: &Path) -> Result<PathBuf, FileSystemError> {
        if self.0.contains_key(path) || self.0.keys().any(|f| f.starts_with(path)) {
            Ok(path.to_owned())
        } else {
            Err(FileSystemError::new("canonicalize", path, "not found"))
        }
    }

    fn read_to_string(&self, path: &Path) -> Result<String, FileSystemError> {
        self.0
            .get(path)
            .cloned()
            .ok_or_else(|| FileSystemError::new("read", path, "not found"))
    }
}

fn compile_mir(source: &str) -> (lpp_mir::MirProgram, TypeInterner, MirFunctionId) {
    let fs = MemFs::new(source);
    let graph = GraphBuilder::new(&fs)
        .build(GraphRequest::new(
            "/miri/main.lpp",
            PackageSpec::new("miri", "/miri"),
        ))
        .unwrap_or_else(|e| panic!("graph error: {e}"));
    let package = lower_package(&graph, ResolutionMode::Namespaced)
        .unwrap_or_else(|e| panic!("hir lower error: {e:?}"));
    let mut types = infer_hir_package(&package, ShadowInferenceOptions::default())
        .unwrap_or_else(|e| panic!("type error: {e}"));
    let program = build_mir(
        &package,
        &graph.sources,
        &mut types,
        MirBuildOptions::default(),
    )
    .unwrap_or_else(|e| panic!("mir build error: {e:?}"));
    let entry = program
        .functions()
        .find(|(_, f)| f.name.and_then(|sym| package.names.symbols.resolve(sym)) == Some("main"))
        .map(|(id, _)| id)
        .expect("program defines main");
    (program, types.interner, entry)
}

fn run_brutal(source: &str) -> Result<ExecutionOutcome, InterpreterError> {
    let (program, types, entry) = compile_mir(source);
    execute_mir_brutal(&program, &types, entry, &[], InterpreterLimits::default())
}

fn run_brutal_wrapping(source: &str) -> Result<ExecutionOutcome, InterpreterError> {
    let (program, types, entry) = compile_mir(source);
    execute_mir_strict(
        &program,
        &types,
        entry,
        &[],
        InterpreterLimits::default(),
        StrictConfig::brutal_wrapping(),
        &[],
    )
    .0
}

fn assert_ub(source: &str, expected: impl Fn(&InterpreterErrorKind) -> bool, label: &str) {
    let err = match run_brutal(source) {
        Ok(out) => panic!("[{label}] unexpectedly succeeded with {:?}", out.value),
        Err(e) => e,
    };
    assert_eq!(err.code(), "E4305", "[{label}] expected E4305, got {err:?}");
    assert!(
        expected(&err.kind),
        "[{label}] unexpected UB kind: {:?}",
        err.kind
    );
}

#[test]
fn miri_catches_null_pointer_derefs_and_null_offset() {
    assert_ub(
        r#"
unsafe def main() -> Int:
    p := ptr_null[U64]()
    return ptr_read[U64](p) as Int
"#,
        |k| matches!(k, InterpreterErrorKind::NullPointerDereference),
        "null_read",
    );

    assert_ub(
        r#"
unsafe def main() -> Int:
    p := ptr_null[U64]()
    ptr_write[U64](p, 1 as U64)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::NullPointerDereference),
        "null_write",
    );

    assert_ub(
        r#"
unsafe def main() -> Int:
    p := ptr_null[U8]()
    q := ptr_offset[U8](p, 1)
    return ptr_read[U8](q) as Int
"#,
        |k| matches!(k, InterpreterErrorKind::NullPointerDereference),
        "null_nonzero_offset",
    );

    // free(null) is guaranteed safe in C/Miri.
    let ok = run_brutal(
        r#"
extern "C":
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    free(ptr_null[U8]() as RawPtr)
    return 42
"#,
    )
    .expect("free(null) must succeed");
    assert_eq!(ok.value, ExecutionValue::Int(42));
}

#[test]
fn miri_catches_heap_use_after_free_double_free_and_invalid_free() {
    assert_ub(
        r#"
extern "C":
    def malloc(sz: USize) -> RawPtr
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    p := malloc(8 as USize) as Ptr[U64]
    ptr_write[U64](p, 123 as U64)
    free(p as RawPtr)
    return ptr_read[U64](p) as Int
"#,
        |k| matches!(k, InterpreterErrorKind::UseAfterFree),
        "heap_uaf_read",
    );

    assert_ub(
        r#"
extern "C":
    def malloc(sz: USize) -> RawPtr
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    p := malloc(8 as USize)
    free(p)
    free(p)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::DoubleFree),
        "double_free",
    );

    assert_ub(
        r#"
extern "C":
    def malloc(sz: USize) -> RawPtr
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    p := malloc(16 as USize) as Ptr[U8]
    q := ptr_offset[U8](p, 4)
    free(q as RawPtr)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::InvalidFree),
        "interior_free",
    );

    assert_ub(
        r#"
extern "C":
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    s := stack_alloc(16)
    free(s as RawPtr)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::InvalidFree),
        "free_stack",
    );

    assert_ub(
        r#"
extern "C":
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    s := static_zero_buf(7, 16)
    free(s as RawPtr)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::InvalidFree),
        "free_static",
    );
}

#[test]
fn miri_catches_stack_use_after_return() {
    assert_ub(
        r#"
unsafe def leak_stack_ptr() -> Ptr[U64]:
    s := stack_alloc(16) as Ptr[U64]
    ptr_write[U64](s, 999 as U64)
    return s

unsafe def main() -> Int:
    dangling := leak_stack_ptr()
    return ptr_read[U64](dangling) as Int
"#,
        |k| matches!(k, InterpreterErrorKind::UseAfterReturn),
        "stack_uar_read",
    );
}

#[test]
fn miri_catches_out_of_bounds_unaligned_and_provenance_violations() {
    assert_ub(
        r#"
extern "C":
    def calloc(n: USize, sz: USize) -> RawPtr
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    p := calloc(2 as USize, 4 as USize) as Ptr[U32]
    oob := ptr_offset[U32](p, 2)
    v := ptr_read[U32](oob) as Int
    free(p as RawPtr)
    return v
"#,
        |k| matches!(k, InterpreterErrorKind::PointerOutOfBounds { .. }),
        "oob_read_one_past_end",
    );

    // One-past-the-end pointer formation WITHOUT dereferencing is valid in C/Miri.
    let valid_end = run_brutal(
        r#"
extern "C":
    def calloc(n: USize, sz: USize) -> RawPtr
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    p := calloc(4 as USize, 8 as USize) as Ptr[U64]
    end_ptr := ptr_offset[U64](p, 4)
    in_bounds := ptr_offset[U64](end_ptr, -1)
    ptr_write[U64](in_bounds, 77 as U64)
    v := ptr_read[U64](in_bounds) as Int
    free(p as RawPtr)
    return v
"#,
    )
    .expect("one-past-end formation without deref is valid");
    assert_eq!(valid_end.value, ExecutionValue::Int(77));

    // Stepping two past the end is immediate UB on pointer offset.
    assert_ub(
        r#"
extern "C":
    def malloc(sz: USize) -> RawPtr

unsafe def main() -> Int:
    p := malloc(8 as USize) as Ptr[U64]
    _ := ptr_offset[U64](p, 2)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::PointerOutOfBounds { .. }),
        "oob_offset_two_past_end",
    );

    // Unaligned 8-byte access catches UnalignedPointerAccess.
    assert_ub(
        r#"
extern "C":
    def calloc(n: USize, sz: USize) -> RawPtr
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    p := calloc(16 as USize, 1 as USize) as Ptr[U8]
    q := ptr_offset[U8](p, 3) as Ptr[U64]
    v := ptr_read[U64](q) as Int
    free(p as RawPtr)
    return v
"#,
        |k| {
            matches!(
                k,
                InterpreterErrorKind::UnalignedPointerAccess { align: 8, .. }
            )
        },
        "unaligned_u64_read",
    );

    // Forged integer-to-pointer provenance trap.
    assert_ub(
        r#"
unsafe def main() -> Int:
    forged := (0xDEAD_BEEF as Ptr[U64])
    return ptr_read[U64](forged) as Int
"#,
        |k| matches!(k, InterpreterErrorKind::InvalidPointerProvenance { .. }),
        "forged_provenance",
    );
}

#[test]
fn miri_catches_uninit_memory_reads_and_overlapping_memcpy() {
    assert_ub(
        r#"
extern "C":
    def malloc(sz: USize) -> RawPtr
    def free(ptr: RawPtr)

unsafe def main() -> Int:
    p := malloc(8 as USize) as Ptr[U64]
    v := ptr_read[U64](p) as Int
    free(p as RawPtr)
    return v
"#,
        |k| matches!(k, InterpreterErrorKind::UninitializedMemoryRead { .. }),
        "uninit_malloc_read",
    );

    assert_ub(
        r#"
unsafe def main() -> Int:
    s := stack_alloc(8) as Ptr[U32]
    return ptr_read[U32](s) as Int
"#,
        |k| matches!(k, InterpreterErrorKind::UninitializedMemoryRead { .. }),
        "uninit_stack_alloc_read",
    );

    assert_ub(
        r#"
unsafe def main() -> Int:
    s := stack_alloc(16) as Ptr[U8]
    memset_raw(s, 1 as U8, 16 as USize)
    memcpy_raw(ptr_offset[U8](s, 2), s, 8 as USize)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::OverlappingMemoryCopy),
        "overlapping_memcpy_raw",
    );

    // memmove_raw allows overlapping copies and preserves exact bytes.
    let memmove_ok = run_brutal(
        r#"
unsafe def main() -> Int:
    s := stack_alloc(8) as Ptr[U8]
    ptr_write[U8](ptr_offset[U8](s, 0), 10 as U8)
    ptr_write[U8](ptr_offset[U8](s, 1), 20 as U8)
    ptr_write[U8](ptr_offset[U8](s, 2), 30 as U8)
    memmove_raw(ptr_offset[U8](s, 1), s, 3 as USize)
    return (ptr_read[U8](ptr_offset[U8](s, 1)) as Int) + (ptr_read[U8](ptr_offset[U8](s, 3)) as Int)
"#,
    )
    .expect("memmove_raw must handle overlap cleanly");
    assert_eq!(memmove_ok.value, ExecutionValue::Int(40));

    // Invalid boolean byte representation (2) trapped on PtrRead[Bool].
    assert_ub(
        r#"
unsafe def main() -> Int:
    s := stack_alloc(8) as Ptr[U8]
    ptr_write[U8](s, 2 as U8)
    if ptr_read[Bool](s as Ptr[Bool]):
        return 1
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::UndefinedBehavior(_)),
        "invalid_bool_byte",
    );
}

#[test]
fn miri_catches_raw_memory_and_collection_leaks_and_uaf() {
    assert_ub(
        r#"
extern "C":
    def malloc(sz: USize) -> RawPtr

unsafe def main() -> Int:
    _ := malloc(32 as USize)
    return 0
"#,
        |k| {
            matches!(
                k,
                InterpreterErrorKind::RawMemoryLeak {
                    allocations: 1,
                    bytes: 32
                }
            )
        },
        "raw_heap_leak",
    );

    assert_ub(
        r#"
def main() -> Int:
    s := set_new()
    set_add(s, 1)
    set_free(s)
    return set_len(s)
"#,
        |k| matches!(k, InterpreterErrorKind::CollectionUseAfterFree),
        "set_uaf",
    );

    assert_ub(
        r#"
def main() -> Int:
    s := set_new()
    set_free(s)
    set_free(s)
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::CollectionDoubleFree),
        "set_double_free",
    );

    assert_ub(
        r#"
def main() -> Int:
    d := deque_new()
    deque_push_back(d, 5)
    deque_free(d)
    return deque_len(d)
"#,
        |k| matches!(k, InterpreterErrorKind::CollectionUseAfterFree),
        "deque_uaf",
    );

    assert_ub(
        r#"
def main() -> Int:
    _ := set_new()
    return 0
"#,
        |k| matches!(k, InterpreterErrorKind::CollectionLeak { live: 1 }),
        "set_leak",
    );
}

#[test]
fn miri_catches_arithmetic_div_shift_and_cast_validity_ub() {
    // Signed division overflow: i64::MIN / -1 and i64::MIN % -1
    let err = run_brutal(
        r#"
def main() -> Int:
    min_v := -9223372036854775807 - 1
    neg := -1
    return min_v / neg
"#,
    )
    .expect_err("i64::MIN / -1 must trap");
    assert!(matches!(err.kind, InterpreterErrorKind::IntegerOverflow));

    let err_rem = run_brutal(
        r#"
def main() -> Int:
    min_v := -9223372036854775807 - 1
    neg := -1
    return min_v % neg
"#,
    )
    .expect_err("i64::MIN % -1 must trap");
    assert!(matches!(
        err_rem.kind,
        InterpreterErrorKind::IntegerOverflow
    ));

    // Shift overflow (>= 64 and negative shift)
    assert_ub(
        r#"
def main() -> Int:
    x := 1
    s := 64
    return x << s
"#,
        |k| matches!(k, InterpreterErrorKind::ShiftOverflow { shift: 64 }),
        "shift_64",
    );

    assert_ub(
        r#"
def main() -> Int:
    x := 8
    s := -1
    return x >> s
"#,
        |k| matches!(k, InterpreterErrorKind::ShiftOverflow { shift: -1 }),
        "shift_neg",
    );

    // Signed arithmetic overflow trapped in brutal(), allowed in brutal_wrapping()
    let overflow_src = r#"
def main() -> Int:
    x := 9223372036854775807
    return x + 1
"#;
    let ov_err = run_brutal(overflow_src).expect_err("brutal mode must trap i64 overflow");
    assert!(matches!(ov_err.kind, InterpreterErrorKind::IntegerOverflow));
    let wrap_ok = run_brutal_wrapping(overflow_src).expect("wrapping mode allows wraparound");
    assert_eq!(wrap_ok.value, ExecutionValue::Int(i64::MIN));

    // Surrogate & out-of-range Char casts
    assert_ub(
        r#"
def main() -> Int:
    v := 0xD800
    c := v as Char
    return c as Int
"#,
        |k| {
            matches!(
                k,
                InterpreterErrorKind::InvalidCharValue { codepoint: 0xD800 }
            )
        },
        "surrogate_char",
    );

    // NaN & Inf float-to-int casts
    assert_ub(
        r#"
def main() -> Int:
    z := 0.0
    nan := z / z
    return nan as Int
"#,
        |k| matches!(k, InterpreterErrorKind::InvalidFloatToIntCast),
        "nan_to_int",
    );
}

#[test]
fn miri_verifies_real_struct_layout_and_all_phase1_intrinsics_and_realloc() {
    let out = run_brutal(
        r#"
extern "C":
    def calloc(n: USize, sz: USize) -> RawPtr
    def realloc(ptr: RawPtr, sz: USize) -> RawPtr
    def free(ptr: RawPtr)
    def memcmp(a: RawPtr, b: RawPtr, n: USize) -> Int
    def memcpy(dst: RawPtr, src: RawPtr, n: USize) -> RawPtr

@repr(C)
@packed
struct PackedPair:
    tag: U8
    val: U32

@repr(C)
@align(16)
struct Aligned16:
    x: U64

unsafe def bump_static() -> Int:
    buf := static_zero_buf(42, 16) as Ptr[U64]
    cur := ptr_read[U64](buf) as Int
    ptr_write[U64](buf, (cur + 1) as U64)
    return cur + 1

unsafe def main() -> Int:
    s1 := bump_static()
    s2 := bump_static()
    if s1 != 1 || s2 != 2:
        return 100

    if size_of[PackedPair]() != 5 || align_of[PackedPair]() != 1:
        return 101
    if align_of[Aligned16]() != 16:
        return 102

    p := calloc(2 as USize, 8 as USize) as Ptr[U64]
    ptr_write[U64](p, 111 as U64)
    p2 := realloc(p as RawPtr, 24 as USize) as Ptr[U64]
    if (ptr_read[U64](p2) as Int) != 111:
        free(p2 as RawPtr)
        return 103
    ptr_write[U64](ptr_offset[U64](p2, 2), 222 as U64)
    val := (ptr_read[U64](ptr_offset[U64](p2, 2)) as Int)
    free(p2 as RawPtr)
    if val != 222:
        return 104

    if ctlz64(1) != 63 || cttz64(8) != 3 || ctpop64(0x55) != 4:
        return 105
    if bswap16_raw(0x1234) != 0x3412 || bswap32_raw(0x12345678) != 0x78563412:
        return 106
    if smin64(-5, 3) != -5 || smax64(-5, 3) != 3 || iabs64(-99) != 99:
        return 107
    if unchecked_sdiv(42, 6) != 7 || unchecked_srem(43, 6) != 1:
        return 108

    fbits := bitcast_f64_i64(sqrt_f64(16.0))
    if floor_f64(bitcast_i64_f64(fbits)) != 4.0:
        return 109
    if ceil_f64(2.2) != 3.0 || fabs_f64(-7.5) != 7.5 || fma_f64(2.0, 3.0, 4.0) != 10.0:
        return 110

    st := set_new()
    set_add(st, 10)
    has10 := set_has(st, 10)
    set_free(st)
    if !has10:
        return 111

    return 0
"#,
    )
    .expect("valid intrinsics & realloc program should pass brutal Miri");
    assert_eq!(out.value, ExecutionValue::Int(0));
}
