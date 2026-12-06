use std::path::{Path, PathBuf};

use lpp_driver::{CompilerSession, DriverRequest, RewriteEngine};

fn workdir(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("lpp_rewrite_cli_{}_{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn source(directory: &Path) -> PathBuf {
    let entry = directory.join("main.lpp");
    std::fs::write(&entry, "def main() -> Int:\n    return 0\n").unwrap();
    entry
}

fn execute(directory: &Path, arguments: &[String]) -> i32 {
    let request = DriverRequest::from_args(
        std::iter::once("lpp".to_string()).chain(arguments.iter().cloned()),
        directory,
    )
    .unwrap();
    let mut session = CompilerSession::new(RewriteEngine);
    session.execute(&request).exit_code()
}

#[test]
fn keel_project_commands_use_the_request_working_directory() {
    let root = workdir("keel-routing");
    let directory = root.join("project");
    std::fs::create_dir_all(&directory).unwrap();
    assert_eq!(execute(&directory, &["init".into()]), 0);
    assert!(directory.join("Keel.toml").is_file());

    assert_eq!(
        execute(&directory, &["add".into(), "example@^1.2".into()]),
        0
    );
    let manifest = std::fs::read_to_string(directory.join("Keel.toml")).unwrap();
    assert!(manifest.contains("example = \"^1.2\""), "{manifest}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn common_project_commands_no_longer_defer_to_legacy() {
    let scratch = workdir("help-clean-routing");
    assert_eq!(execute(&scratch, &["help".into()]), 0);
    assert_eq!(execute(&scratch, &["doctor".into()]), 0);
    assert_eq!(execute(&scratch, &["doctor".into(), "extra".into()]), 2);
    assert_eq!(
        execute(&scratch, &["create".into(), "child-project".into()]),
        0
    );
    assert!(scratch.join("child-project/Keel.toml").is_file());
    let root = scratch.join("project");
    std::fs::create_dir_all(&root).unwrap();
    assert_eq!(execute(&root, &["init".into()]), 0);
    assert_eq!(execute(&root, &["install".into()]), 0);
    assert_eq!(execute(&root, &["metadata".into()]), 0);
    assert_eq!(execute(&root, &["list".into()]), 0);
    assert_eq!(execute(&root, &["workspace".into()]), 0);
    assert_eq!(execute(&root, &["workspace".into(), "graph".into()]), 0);
    assert_eq!(execute(&root, &["version".into()]), 0);

    let artifact = root.join("target/debug/program");
    std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    std::fs::write(&artifact, b"artifact").unwrap();
    assert!(artifact.is_file());

    assert_eq!(execute(&root, &["clean".into()]), 0);
    assert!(!root.join("target").exists());
    let _ = std::fs::remove_dir_all(scratch);
}

#[test]
fn rejects_unknown_flags_and_missing_option_values() {
    let directory = workdir("malformed-options");
    let entry = source(&directory).to_string_lossy().into_owned();
    assert_eq!(execute(&directory, &[entry.clone(), "--mystery".into()]), 2);
    assert_eq!(execute(&directory, &[entry.clone(), "--backend".into()]), 2);
    assert_eq!(execute(&directory, &[entry.clone(), "--target".into()]), 2);
    assert_eq!(execute(&directory, &[entry.clone(), "--pgo-use".into()]), 2);
    assert_eq!(execute(&directory, &[entry, "-o".into()]), 2);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn rejects_source_type_mismatches_before_object_emission() {
    let directory = workdir("type-mismatches");
    let cases = [
        (
            "bad-local.lpp",
            concat!("def main():\n", "    age: Int = \"thirty years old\"\n",),
        ),
        (
            "bad-argument.lpp",
            concat!(
                "def foo(x: Int):\n",
                "    return\n",
                "def main():\n",
                "    foo(\"hello world\")\n",
            ),
        ),
    ];

    for (filename, text) in cases {
        let entry = directory.join(filename);
        let output = entry.with_extension("o");
        std::fs::write(&entry, text).unwrap();
        assert_eq!(
            execute(
                &directory,
                &[
                    entry.to_string_lossy().into_owned(),
                    "--emit-object".into(),
                    "-o".into(),
                    output.to_string_lossy().into_owned(),
                ]
            ),
            1,
            "type-invalid source should fail: {filename}"
        );
        assert!(
            !output.exists(),
            "type-invalid source emitted an object: {filename}"
        );
    }
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn lto_flag_routes_through_the_whole_program_optimizer() {
    let directory = workdir("lto-cli");
    let entry = directory.join("lto.lpp");
    std::fs::write(
        &entry,
        concat!(
            "def plus_one(value: Int) -> Int:\n",
            "    return value + 1\n",
            "def main() -> Int:\n",
            "    return plus_one(41)\n",
        ),
    )
    .unwrap();
    assert_eq!(
        execute(
            &directory,
            &[
                entry.to_string_lossy().into_owned(),
                "--lto".into(),
                "--check".into(),
            ],
        ),
        0
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn pgo_generation_requires_native_cranelift_and_accepts_the_cli_flag() {
    let directory = workdir("pgo-cli");
    let entry = source(&directory).to_string_lossy().into_owned();
    assert_eq!(
        execute(
            &directory,
            &[entry.clone(), "--pgo-generate".into(), "--check".into()],
        ),
        0
    );
    assert_eq!(
        execute(
            &directory,
            &[
                entry,
                "--target".into(),
                "wasm32-wasip1".into(),
                "--pgo-generate".into(),
                "--check".into(),
            ],
        ),
        1
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn validates_wasm_target_spelling_strictly() {
    let directory = workdir("wasm-target");
    let entry = source(&directory).to_string_lossy().into_owned();
    assert_eq!(
        execute(
            &directory,
            &[
                entry,
                "--target".into(),
                "wasm64-whatever".into(),
                "--check".into()
            ]
        ),
        2
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn wasm_check_validates_without_writing_a_module() {
    let directory = workdir("wasm-check");
    let entry = source(&directory).to_string_lossy().into_owned();
    assert_eq!(
        execute(
            &directory,
            &[
                entry,
                "--target".into(),
                "wasm32-wasip1".into(),
                "--check".into()
            ]
        ),
        0
    );
    assert!(!directory.join("main.wasm").exists());
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn formatted_strings_reach_the_wasm_backend() {
    let directory = workdir("wasm-formatted-string");
    let entry = directory.join("main.lpp");
    std::fs::write(
        &entry,
        "def main() -> Int:\n    name := \"world\"\n    message := f\"hello {name}!\"\n    print_str(message)\n    return 0\n",
    )
    .unwrap();
    assert_eq!(
        execute(
            &directory,
            &[
                entry.to_string_lossy().into_owned(),
                "--target".into(),
                "wasm32-wasip1".into(),
                "--check".into(),
            ]
        ),
        0
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn tuples_and_projections_reach_the_wasm_backend() {
    let directory = workdir("wasm-tuples");
    let entry = directory.join("main.lpp");
    std::fs::write(
        &entry,
        "def main() -> Int:\n    pair := (20, 22)\n    text_pair := (\"left\", \"right\")\n    print_str(text_pair.1)\n    return pair.0 + pair[1]\n",
    )
    .unwrap();
    assert_eq!(
        execute(
            &directory,
            &[
                entry.to_string_lossy().into_owned(),
                "--target".into(),
                "wasm32-wasip1".into(),
                "--check".into(),
            ]
        ),
        0
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn aarch64_is_selectable_for_object_emission() {
    let directory = workdir("aarch64-object");
    let entry = source(&directory).to_string_lossy().into_owned();
    let output = directory.join("main-aarch64.o");
    assert_eq!(
        execute(
            &directory,
            &[
                entry,
                "--target".into(),
                "aarch64".into(),
                "--emit-object".into(),
                "-o".into(),
                output.to_string_lossy().into_owned(),
            ]
        ),
        0
    );
    assert!(output.is_file());
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn slices_and_maps_reach_the_wasm_backend() {
    let directory = workdir("wasm-slices-maps");
    let entry = directory.join("main.lpp");
    std::fs::write(
        &entry,
        concat!(
            "def map_value() -> Int:\n",
            "    mut values := map_new()\n",
            "    map_put(values, \"answer\", 42)\n",
            "    return map_get(values, \"answer\")\n",
            "\n",
            "def main() -> Int:\n",
            "    numbers := [10, 20, 30]\n",
            "    view := slice(numbers, 1, 2)\n",
            "    print_int(slice_get(view, 0))\n",
            "    return map_value()\n",
        ),
    )
    .unwrap();
    assert_eq!(
        execute(
            &directory,
            &[
                entry.to_string_lossy().into_owned(),
                "--target".into(),
                "wasm32-wasip1".into(),
                "--check".into(),
            ]
        ),
        0
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[cfg(target_os = "linux")]
#[test]
fn o3_inlines_pod_enum_and_closure_without_heap_arc_on_llvm() {
    let directory = workdir("llvm-o3-pod-enum-closure");
    let enum_entry = directory.join("enum_only.lpp");
    std::fs::write(
        &enum_entry,
        concat!(
            "enum Res:\n",
            "    Ok(v: Int)\n",
            "    Err(e: Int)\n",
            "\n",
            "def compute(x: Int) -> Res:\n",
            "    if x > 0:\n",
            "        return Res.Ok(x + 10)\n",
            "    return Res.Err(-1)\n",
            "\n",
            "def main() -> Int:\n",
            "    mut total := 0\n",
            "    for i in 1..4:\n",
            "        match compute(i + 7):\n",
            "            Res.Ok(n):\n",
            "                total = total + n\n",
            "            Res.Err(_):\n",
            "                total = total - 1\n",
            "    print(total)\n",
            "    return 0\n",
        ),
    )
    .unwrap();
    let mut opts = lpp_driver::CompileOptions::for_backend(lpp_driver::BackendChoice::Llvm);
    opts.optimization = lpp_common::OptimizationLevel::O3;
    let module = lpp_driver::compile_entry_with_options(
        &enum_entry,
        "pod_enum_o3",
        lpp_driver::BackendChoice::Llvm,
        opts.clone(),
    )
    .expect("O3 LLVM compilation should succeed");
    let enum_obj = directory.join("enum_only.o");
    std::fs::write(&enum_obj, &module.object).unwrap();
    if let Ok(disasm) = std::process::Command::new("objdump")
        .args(["-dr", enum_obj.to_str().unwrap()])
        .output()
        && disasm.status.success()
    {
        let text = String::from_utf8_lossy(&disasm.stdout);
        if let Some(after_main) = text.split("<lpp_main>:").nth(1) {
            let main_body = after_main.split("\n\n00").next().unwrap_or(after_main);
            assert!(
                !main_body.contains("lpp_arc_alloc_with_destructor"),
                "lpp_main should inline compute() into stack/registers with zero ARC allocs:\n{main_body}"
            );
        }
    }

    let closure_entry = directory.join("closure_enum.lpp");
    std::fs::write(
        &closure_entry,
        concat!(
            "enum Res:\n",
            "    Ok(v: Int)\n",
            "    Err(e: Int)\n",
            "\n",
            "def compute(x: Int) -> Res:\n",
            "    if x > 0:\n",
            "        return Res.Ok(x + 10)\n",
            "    return Res.Err(-1)\n",
            "\n",
            "def apply(f: fn(Int) -> Int, v: Int) -> Int:\n",
            "    return f(v)\n",
            "\n",
            "def main() -> Int:\n",
            "    bias := 7\n",
            "    add_bias := fn(x: Int) -> Int: x + bias\n",
            "    mut total := 0\n",
            "    for i in 1..4:\n",
            "        v := apply(add_bias, i)\n",
            "        match compute(v):\n",
            "            Res.Ok(n):\n",
            "                total = total + n\n",
            "            Res.Err(_):\n",
            "                total = total - 1\n",
            "    print(total)\n",
            "    return 0\n",
        ),
    )
    .unwrap();
    let exe = directory.join("closure_enum_bin");
    let runtime = lpp_driver::runtime_library_path().expect("runtime library built");
    lpp_driver::build_executable_configured(
        &closure_entry,
        "closure_enum_o3",
        lpp_driver::BackendChoice::Llvm,
        opts,
        &exe,
        runtime.parent().unwrap(),
        Some("cc"),
    )
    .expect("build O3 LLVM executable with POD enum + closure");
    let out = std::process::Command::new(&exe).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "57\n");
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn type_error_includes_file_line_col_and_human_type_names() {
    let directory = workdir("human-type-error");
    let entry = directory.join("broken.lpp");
    std::fs::write(
        &entry,
        "def main() -> Int:\n    x: Int = \"not-an-int\"\n    return x\n",
    )
    .unwrap();
    let err = lpp_driver::check_entry_with_options(
        &entry,
        "broken",
        lpp_driver::BackendChoice::Cranelift,
        lpp_driver::CompileOptions::for_backend(lpp_driver::BackendChoice::Cranelift),
    )
    .expect_err("type error expected");
    let msg = err.to_string();
    assert!(
        msg.contains(":2:") && msg.contains("Int") && msg.contains("Str"),
        "expected file:line:col and human type names Int/Str, got: {msg}"
    );
    assert!(
        !msg.contains("TypeId("),
        "error message leaked raw TypeId: {msg}"
    );
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn two_package_keel_workspace_install_check_and_run_e2e() {
    let root = workdir("keel-two-pkg-ws");
    std::fs::write(
        root.join("Keel.toml"),
        "[workspace]\nmembers = [\"ledgerlib\", \"app\"]\n",
    )
    .unwrap();
    let lib = root.join("ledgerlib");
    let app = root.join("app");
    std::fs::create_dir_all(lib.join("src")).unwrap();
    std::fs::create_dir_all(app.join("src")).unwrap();
    std::fs::write(
        lib.join("Keel.toml"),
        "[package]\nname = \"ledgerlib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        lib.join("src/lib.lpp"),
        "def ledger_sum(a: Int, b: Int) -> Int:\n    return a + b\n",
    )
    .unwrap();
    std::fs::write(
        app.join("Keel.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nledgerlib = { path = \"../ledgerlib\" }\n",
    )
    .unwrap();
    std::fs::write(
        app.join("src/main.lpp"),
        "import ledgerlib\ndef main() -> Int:\n    print(ledger_sum(19, 23))\n    return 0\n",
    )
    .unwrap();

    assert_eq!(execute(&root, &["install".into()]), 0);
    assert!(
        root.join(".lpp_packages/ledgerlib").is_dir(),
        "keel install must stage ledgerlib into workspace .lpp_packages"
    );
    assert_eq!(
        execute(
            &app,
            &[
                app.join("src/main.lpp").to_string_lossy().into_owned(),
                "--check".into(),
            ]
        ),
        0,
        "workspace member check must find workspace root .lpp_packages"
    );
    let exe = app.join("app_bin");
    let runtime = lpp_driver::runtime_library_path().expect("runtime library built");
    lpp_driver::build_executable_configured(
        &app.join("src/main.lpp"),
        "app",
        lpp_driver::BackendChoice::Cranelift,
        lpp_driver::CompileOptions::for_backend(lpp_driver::BackendChoice::Cranelift),
        &exe,
        runtime.parent().unwrap(),
        Some("cc"),
    )
    .expect("workspace member build should resolve staged ledgerlib");
    let out = std::process::Command::new(&exe).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "42\n");
    let _ = std::fs::remove_dir_all(root);
}
