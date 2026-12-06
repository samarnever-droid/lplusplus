//! Rust-parity integration test suite (`tests/ui`, `tests/mir-opt`, `tests/codegen-llvm`, Miri CLI).
//!
//! Verifies 4-way differential parity across:
//! 1. Brutal Miri-class MIR interpreter (`StrictConfig::brutal()`, O0 MIR)
//! 2. Brutal Miri-class MIR interpreter (`StrictConfig::brutal()`, optimized O2 MIR)
//! 3. Cranelift AOT (`OptimizationLevel::O2`)
//! 4. LLVM AOT (`OptimizationLevel::O3`)
//!
//! Plus Rust UI negative compile-fail diagnostics and `lpp miri` CLI execution.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use lpp_common::OptimizationLevel;
use lpp_driver::{
    BackendChoice, CompileOptions, CompilerSession, DriverRequest, RewriteEngine,
    build_executable_configured, check_entry_with_options, default_runtime_lib_dir,
    exec_output_retry, miri_entry_with_options, runtime_library_path,
};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);
static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();

fn workdir(tag: &str) -> PathBuf {
    let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "lpp-rust-parity-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ensure_runtime_dir() -> &'static PathBuf {
    RUNTIME_DIR.get_or_init(|| {
        if let Some(path) = runtime_library_path() {
            return path.parent().expect("runtime parent").to_path_buf();
        }
        let dir = default_runtime_lib_dir();
        let workspace = dir.parent().and_then(Path::parent).expect("workspace root");
        let out = std::process::Command::new("cargo")
            .args(["build", "--locked", "-p", "lpp-runtime"])
            .current_dir(workspace)
            .output()
            .expect("cargo build --locked -p lpp-runtime");
        assert!(
            out.status.success(),
            "runtime build failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        dir
    })
}

fn run_native(name: &str, source: &str, backend: BackendChoice, opt: OptimizationLevel) -> String {
    let dir = workdir(&format!("{name}_{backend:?}_{opt:?}"));
    let entry = dir.join("main.lpp");
    let exe = dir.join(format!("main{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&entry, source).unwrap();

    let rt_dir = ensure_runtime_dir();
    let mut opts = CompileOptions::for_backend(backend);
    opts.optimization = opt;
    build_executable_configured(
        &entry,
        "rust_parity",
        backend,
        opts,
        &exe,
        rt_dir,
        Some("cc"),
    )
    .unwrap_or_else(|e| panic!("build failed ({backend:?}/{opt:?}) for {name}: {e}"));

    let out = exec_output_retry(&exe)
        .unwrap_or_else(|e| panic!("exec failed ({backend:?}/{opt:?}) {name}: {e}"));
    assert!(
        out.status.success(),
        "run failed ({backend:?}/{opt:?}) for {name}: exit={:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n");
    let _ = std::fs::remove_dir_all(&dir);
    text
}

fn assert_4way_rust_parity(name: &str, source: &str, expected: &str) {
    let dir = workdir(&format!("{name}_miri"));
    let entry = dir.join("main.lpp");
    std::fs::write(&entry, source).unwrap();

    let mut miri_o0_opts = CompileOptions::for_backend(BackendChoice::Cranelift);
    miri_o0_opts.optimization = OptimizationLevel::O0;
    let miri_o0 = miri_entry_with_options(&entry, "rust_parity", miri_o0_opts)
        .unwrap_or_else(|e| panic!("[{name}] Brutal MIR O0 failed: {e}"))
        .output
        .concat()
        .replace("\r\n", "\n");
    assert_eq!(miri_o0, expected, "[{name}] Brutal MIR O0 mismatch");

    let mut miri_o2_opts = CompileOptions::for_backend(BackendChoice::Cranelift);
    miri_o2_opts.optimization = OptimizationLevel::O2;
    let miri_o2 = miri_entry_with_options(&entry, "rust_parity", miri_o2_opts)
        .unwrap_or_else(|e| panic!("[{name}] Brutal MIR O2 failed: {e}"))
        .output
        .concat()
        .replace("\r\n", "\n");
    assert_eq!(miri_o2, expected, "[{name}] Brutal MIR O2 mismatch");
    let _ = std::fs::remove_dir_all(&dir);

    let cranelift = run_native(
        name,
        source,
        BackendChoice::Cranelift,
        OptimizationLevel::O2,
    );
    assert_eq!(cranelift, expected, "[{name}] Cranelift O2 mismatch");

    if cfg!(target_os = "linux") {
        let llvm = run_native(name, source, BackendChoice::Llvm, OptimizationLevel::O3);
        assert_eq!(llvm, expected, "[{name}] LLVM O3 mismatch");
    }
}

#[test]
fn parity_generics_traits_closures_and_pod_enums() {
    let src = r#"
trait Scorer:
    def score(self, mult: Int) -> Int

struct Item:
    base: Int
    bonus: Int

impl Scorer for Item:
    def score(self, mult: Int) -> Int:
        return self.base * mult + self.bonus

enum Outcome:
    Val(v: Int)
    Empty

def evaluate[T: Scorer](item: T, mult: Int) -> Outcome:
    s := item.score(mult)
    if s > 0:
        return Outcome.Val(s)
    return Outcome.Empty

def apply(f: fn(Int) -> Int, x: Int) -> Int:
    return f(x)

def main() -> Int:
    mut acc := 0
    step := 3
    bump := fn(v: Int) -> Int: v + step
    for i in 0..4:
        it := Item(i, i * 2)
        match evaluate::<Item>(it, 10):
            Outcome.Val(s):
                acc = acc + apply(bump, s)
            Outcome.Empty:
                acc = acc + 1
    print(acc)
    return 0
"#;
    // i=0 -> s=0 -> Empty -> +1
    // i=1 -> s=12 -> 12+3 = 15
    // i=2 -> s=24 -> 24+3 = 27
    // i=3 -> s=36 -> 36+3 = 39
    // sum = 1 + 15 + 27 + 39 = 82
    assert_4way_rust_parity("generics_traits_closures_enums", src, "82\n");
}

#[test]
fn parity_async_await_spawn_closures_and_cycles() {
    let src = r#"
async def double_plus(n: Int, k: Int) -> Int:
    return n * 2 + k

def main() -> Int:
    mut shared := 10
    inc := fn(delta: Int) -> Int:
        shared = shared + delta
        return shared
    r1 := inc(5)
    t := double_plus(r1, 4)
    r2 := t.await
    bonus := 1
    spawn fn():
        _ := bonus + 1
    print(r1)
    print(r2)
    print(shared)
    return 0
"#;
    assert_4way_rust_parity("async_spawn_closures", src, "15\n34\n15\n");
}

#[test]
fn parity_unsafe_memory_bitops_and_collections() {
    let src = r#"
extern "C":
    def calloc(n: USize, sz: USize) -> RawPtr
    def realloc(ptr: RawPtr, sz: USize) -> RawPtr
    def free(ptr: RawPtr)

@repr(C)
@packed
struct Header:
    kind: U8
    len: U32

def main() -> Int:
    unsafe:
        p := calloc(2 as USize, 8 as USize) as Ptr[U64]
        ptr_write[U64](p, 100 as U64)
        p2 := realloc(p as RawPtr, 24 as USize) as Ptr[U64]
        ptr_write[U64](ptr_offset[U64](p2, 2), 250 as U64)
        sum := (ptr_read[U64](p2) as Int) + (ptr_read[U64](ptr_offset[U64](p2, 2)) as Int)
        free(p2 as RawPtr)

        buf := stack_alloc(16) as Ptr[U8]
        memset_raw(buf, 7 as U8, 8 as USize)
        copied := ptr_read[U8](ptr_offset[U8](buf, 5)) as Int

        st := set_new()
        set_add(st, sum + copied)
        has := set_has(st, 357)
        set_free(st)

        print(size_of[Header]())
        print(align_of[Header]())
        print(sum + copied)
        print(ctlz64(16))
        print(ctpop64(0xF0))
        if has:
            print_str("ok")
        else:
            print_str("bad")
    return 0
"#;
    assert_4way_rust_parity(
        "unsafe_memory_bitops_collections",
        src,
        "5\n1\n357\n59\n4\nok\n",
    );
}

#[test]
fn parity_strings_slices_fstrings_and_negative_ranges() {
    let src = r#"
def main() -> Int:
    text := "alpha_beta_gamma"
    mid := text[6..10]
    mut countdown := 0
    for i in range(10, 0, -4):
        countdown = countdown + i
    t := (mid, countdown, true)
    print_str(f"{t.0}:{t.1}:{t.2}")
    return 0
"#;
    assert_4way_rust_parity("strings_slices_fstrings_ranges", src, "beta:18:true\n");
}

#[test]
fn rust_ui_negative_compile_fail_diagnostics() {
    let cases = [
        (
            "type_mismatch_human",
            "def main() -> Int:\n    x: Int = \"hello\"\n    return x\n",
            &[":2:", "Int", "Str"][..],
        ),
        (
            "immutable_assign",
            "def main() -> Int:\n    x := 1\n    x = 2\n    return x\n",
            &["immutable"][..],
        ),
        (
            "tuple_oob",
            "def main() -> Int:\n    t := (1, 2)\n    return t.2\n",
            &["outside a tuple"][..],
        ),
        (
            "unsafe_in_safe_e3201",
            "def main() -> Int:\n    _ := ptr_read[U8](ptr_null[U8]())\n    return 0\n",
            &["[E3201]"][..],
        ),
        (
            "invalid_cast_e3202",
            "def main() -> Int:\n    return \"hi\" as Int\n",
            &["[E3202]"][..],
        ),
        (
            "capability_deny_e3204",
            "@deny(fs)\ndef bad() -> Str:\n    return read_file(\"x\")\ndef main() -> Int:\n    return 0\n",
            &["[E3204]"][..],
        ),
        (
            "spawn_capture_mut",
            "def main() -> Int:\n    mut x := 0\n    spawn fn():\n        x = x + 1\n    return x\n",
            &["captured variable"][..],
        ),
    ];

    for (name, src, needles) in cases {
        let dir = workdir(&format!("ui_{name}"));
        let entry = dir.join("fail.lpp");
        std::fs::write(&entry, src).unwrap();
        let err = check_entry_with_options(
            &entry,
            "ui_fail",
            BackendChoice::Cranelift,
            CompileOptions::for_backend(BackendChoice::Cranelift),
        )
        .expect_err(&format!("[{name}] expected compile failure"));
        let msg = err.to_string();
        for needle in needles {
            assert!(
                msg.contains(needle),
                "[{name}] expected diagnostic containing `{needle}`, got: {msg}"
            );
        }
        assert!(!msg.contains("TypeId("), "[{name}] leaked TypeId: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --deny-unsafe E4501
    let dir = workdir("ui_deny_unsafe");
    let entry = dir.join("unsafe.lpp");
    std::fs::write(
        &entry,
        "def main() -> Int:\n    unsafe:\n        _ := ptr_null[U8]()\n    return 0\n",
    )
    .unwrap();
    let mut opts = CompileOptions::for_backend(BackendChoice::Cranelift);
    opts.deny_unsafe = true;
    let err = check_entry_with_options(&entry, "deny_unsafe", BackendChoice::Cranelift, opts)
        .expect_err("expected E4501")
        .to_string();
    assert!(err.contains("[E4501]"), "expected E4501, got: {err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lpp_miri_cli_passes_valid_and_catches_ub_with_location() {
    let dir = workdir("cli_miri");
    let ok_src = dir.join("ok.lpp");
    std::fs::write(
        &ok_src,
        "def main() -> Int:\n    print_str(\"miri-ok\")\n    return 0\n",
    )
    .unwrap();
    let ok_req = DriverRequest::from_args(
        [
            "lpp".into(),
            "miri".into(),
            ok_src.to_string_lossy().into_owned(),
        ],
        &dir,
    )
    .unwrap();
    let mut session = CompilerSession::new(RewriteEngine);
    assert_eq!(session.execute(&ok_req).exit_code(), 0);

    let ub_src = dir.join("uaf.lpp");
    std::fs::write(
        &ub_src,
        concat!(
            "extern \"C\":\n",
            "    def malloc(sz: USize) -> RawPtr\n",
            "    def free(ptr: RawPtr)\n",
            "unsafe def main() -> Int:\n",
            "    p := malloc(8 as USize) as Ptr[U64]\n",
            "    free(p as RawPtr)\n",
            "    return ptr_read[U64](p) as Int\n",
        ),
    )
    .unwrap();
    let ub_err = miri_entry_with_options(
        &ub_src,
        "uaf",
        CompileOptions::for_backend(BackendChoice::Cranelift),
    )
    .expect_err("UAF must be caught by miri_entry_with_options")
    .to_string();
    assert!(
        ub_err.contains("[E4305]") && ub_err.contains("UseAfterFree") && ub_err.contains(":7:"),
        "expected [E4305] UseAfterFree with source location :7:, got: {ub_err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
