# Next Version TODO (v0.4.1 / v0.5.0) — Extended Stress Audit

Source audit bundle: `LPP-Extended-Stress-Audit.zip` (`docs/LPP-Audit-Full.md`, audited on commit [`d390e09`](https://github.com/samarnever-droid/lplusplus/commit/d390e09e6c4f41269af99217aea3671d06df732f), L++ v0.4.0).

## Prioritized Fix & Optimization Checklist

### P0 — Release Blockers
- [ ] **Source installer (`install.sh` / PowerShell) omits `lpp-runtime` shared library** in a clean relocated prefix (`LPP_FROM_SOURCE=1`): build/package `lpp-runtime` in the same profile alongside the toolchain and add a relocated-prefix smoke test to `install.sh` + CI (plus audit PowerShell installer).
- [ ] **Default Cranelift backend panics (`exit 101`) compiling `packages/c2lpp/src/main.lpp`** at `crates/lpp-codegen-cranelift/src/lower/validation.rs:168`: align validation/lowering on list element classification, emit typed diagnostics for unsupported cases, and add `c2lpp` default-backend build + `--selftest` + equivalence to CI.
- [ ] **Cycle collector hang on acyclic recursive chains at 256 iterations** (512-root threshold reentrant `COLLECTOR_LOCK` deadlock in both Cranelift & LLVM): make mutator read access reentrant on the same thread, defer threshold collection until outermost mutator exit, verify concurrency ordering, and add a bounded 255/256/257 regression test on both backends.

### P1 — High Priority
- [ ] **Direct ELF linker (`lpp-link`) discards DWARF debug sections** (`.debug_info` / `.debug_line`) under `-g`: preserve debug sections & relocations in direct ELF link (or auto-fallback to host linker with explanation) and regression-test the final executable with `readelf -SW`.
- [ ] **WASI duplicate export validation error (`show`)** on `tests/generic_trait_impls.lpp --target wasm32-wasip1`: deduplicate / disambiguate impl method export names so WASI module validation passes; add a two-same-named-impl-methods WASI test.
- [ ] **Linux native executables are not relocatable standalone** (`DT_NEEDED liblpp_runtime.so` + absolute `RUNPATH` to build tree): add a static linking option or relocatable `$ORIGIN` runtime bundle and test outside the build tree.
- [ ] **Repeated cycle-collector scans dominate construction of large live recursive graphs** (`1k / 10k / 50k` nodes: `0.20 / 19.3 / 531.7 ms`; 100 collector calls at 50k nodes): profile candidate visits & scratch costs and suppress duplicate threshold scans of live construction graphs without retaining garbage longer than intended.

### P2 — Developer Experience, Concurrency & Throughput
- [ ] **`lpp --list-targets` advertises unsupported `armv7-linux-androideabi`**: derive advertised targets from actual driver/target support or implement the target and CI-test object emission.
- [ ] **`BENCHMARK=1` emits synthetic equal stage times** (divides total by 8 / 5): measure and print real per-stage timings or omit unmeasured stages.
- [ ] **Inverted type mismatch diagnostic & `--check` contract mismatch**: fix expected/actual ordering in type errors (`expected Str, found Int` for `"wrong"` passed to `Int`), align `--check` help text and buildability checks (2 vector/variadic corpus cases pass `--check` then fail `E5001` in build).
- [ ] **Driver-only `SIGTERM` cancellation (`lpp run`)**: handle signal forwarding / process replacement / reaping cleanly so stdout pipe closes without needing process-group cleanup.
- [ ] **Docs, versions & test discovery hygiene**: update README source-install version (`v0.3.2` vs latest), set executable mode on repo `./lpp` wrapper, unify `c2lpp` version string (`v0.5.0` vs `v0.11.0`), align `AGENTS.md` match syntax with compiler/corpus (`:` arms vs `=>`), and reconcile `lpp test` (`@test`) vs `keel test` (`main`) conventions.
- [ ] **Concurrency & scheduler polish**: implement real `thread_pin` CPU affinity (currently a stub) or report unsupported, allow 1-worker async pool selection (currently clamped to 2), reconcile `docs/CONCURRENCY.md` claims, and reduce tiny-task scheduler/allocator contention.
- [ ] **Compiler & runtime throughput**: optimize `c2lpp` IR->text pipeline (~12.35s on SQLite via streaming/span parsing + Clang IR caching), LLVM large-dispatch compile time (~86.4s on SQLite), `int_to_str` + concat string allocation hot path, and Cranelift recursive call/scalar codegen (`Fib(39)` 3.3x GCC).

---

## Full Verbatim Audit Report (`docs/LPP-Audit-Full.md`)

# L++ Developer Audit

**Main was compiled from source, not taken from the release.** The primary audit used commit [`d390e09`](https://github.com/samarnever-droid/lplusplus/commit/d390e09e6c4f41269af99217aea3671d06df732f), which reported L++ **v0.4.0**. I also verified and installed published **v0.3.3** separately. Debian 13 x86-64 cloud VM, Rust 1.98.0, GCC 14.2, Clang/LLVM 19.1.7 and Node WASI. No repository changes, push or release.

# What works

- **Source build and developer workflow:** locked native build (compiler, Rust runtime and Keel), formatting check, native and MIR unit-test CLI, and a fresh Keel project's scaffolding/build/run worked. v0.3.3 installed from the checksum-verified Linux asset without Rust on its PATH. The v0.4.0 source *installer* has a separate defect below.
- **Language and backends:** 57/57 repository parity inputs matched expected stdout on Cranelift and 57/57 on LLVM, including representative ARC, maps, closures, generics, enums and other language cases. WASI was 8/9 for a selected subset under Node, not full parity. AArch64 Linux, AArch64 Android and x86-64 bare-metal emitted objects; no device boot or deployment was tested.
- **C → L++:** compiling c2lpp with **LLVM** on v0.4.0 works. Its self-test and simple header generation passed. Fib, rolling checksum and a struct-array case matched the native C results; the translated programs compiled on both native backends. Safety mode preserved the tested outputs; these tests do not prove memory-safety coverage.
- **Kill and exit:** direct SIGTERM/SIGKILL and process-group SIGINT terminated the smoke workload. Child exit 7 propagated as 7; child SIGTERM through the driver returned 143. Driver-PID-only termination showed a separate issue below.
- **Workspace:** 927 passed and 1 failed after giving Keel a writable `XDG_CACHE_HOME`. The remaining sanitizer test failed because LeakSanitizer could not run in this VM; a trivial C sanitizer probe failed the same way. Disabling leak detection is diagnostic only, not a leak-check pass.

# Fix in this order

**P0 · Source installer reports success but omits the Rust runtime.** Run `LPP_FROM_SOURCE=1 LPP_INSTALL_DIR=/tmp/lpp-audit-install sh install.sh` in a clean clone. Once source-tree runtime artifacts are absent, installed `lpp doctor` says runtime not found and compiling even hello exits 1. An existing checkout runtime hid this on the first try. Build/package `lpp-runtime` in the same profile, add the platform shared library beside the toolchain, and make installation smoke-test a relocated prefix. Review the PowerShell counterpart separately; it was not run.

**P0 · Default Cranelift can panic building the repository’s own c2lpp.** `lpp -O3 packages/c2lpp/src/main.lpp -o c2lpp` exits 101 in `crates/lpp-codegen-cranelift/src/lower/validation.rs:168` (list element classification assumes the pre-scan already covered the case). Make validation/lowering agree and return a typed diagnostic for unsupported cases; make the translator build and run on the default backend if supported. Add the translator build, self-test and an output-equivalence case to CI. **Workaround:** add `--backend llvm` on the current commit, with Clang installed. The old v0.3.3 compiler is not a valid substitute for this translator.

**P1 · Direct ELF link discards emitted DWARF.** Compile a hello with `-g`; `readelf -SW` shows neither `.debug_info` nor `.debug_line` in the direct-linked binary, although the object and the host-linked executable contain both. Preserve debug sections/relocations, or automatically use the host linker for debug builds and explain why. Regression-test the final executable, not just the object. Workaround: `-g --linker host`.

**P1 · WASI duplicate export.** `lpp tests/generic_trait_impls.lpp --target wasm32-wasip1 -o demo.wasm` fails validation with duplicate export `show`; both native backends pass it. Export only the intended ABI surface or use unique export names; add a WASI validation/run case with two same-named impl methods.

**P1 · Linux native output is not relocatable by itself.** A default native executable has `DT_NEEDED liblpp_runtime.so` and an absolute RUNPATH to its build toolchain. Hiding the runtime in an isolated v0.3.3 toolchain made hello exit 127. Provide a static option or a documented relocatable bundle with a relative loader path; test it outside the original toolchain. Until then document the runtime dependency wherever “standalone” is claimed.

# Other fixes and developer experience

- **False target advertisement:** `lpp --list-targets` lists `armv7-linux-androideabi`, but requesting it exits 2 as unsupported. Derive advertised targets from the actual parser/build capabilities, or implement the advertised path and add a CI object test. The AArch64 Android object smoke worked; Android runtime was not tested.
- **Misleading benchmark stages:** `BENCHMARK=1 lpp hello.lpp -o hello` prints equal values for all eight stages; the driver divides the measured total by eight (five for check). Emit measured stage times or omit unknown fields. Do not use the current synthetic stage values in performance claims. The comparison below uses independent process timing.
- **Wrong diagnostic orientation:** passing `"wrong"` to `twice(x: Int)` correctly rejects but says “expected Str, found Int.” Preserve the improved source location and fix expected/actual ordering; add a golden CLI test. Help also says `--check` emits an object, whereas the ordinary native check only validates.
- **Driver-only cancellation:** in the Linux smoke, SIGTERM sent only to the `lpp run` PID returned -15 while its inherited stdout pipe remained open until group cleanup. Ctrl-C-like group SIGINT closed it. On Unix, consider exec replacement after compilation or signal forwarding/reaping; add a subprocess regression test around the chosen contract.
- **Release docs and wrapper:** README source-install instructions pin v0.3.2 while latest published was v0.3.3; a checkout’s tracked `lpp` shell wrapper is mode 100644. Distinguish old stable release docs from main, and either set executable mode or document `sh ./lpp`. c2lpp header output stamps v0.5.0 while its package and self-test report v0.11.0; use one version source.

# C comparison

Two output-checked workloads. Median **child CPU ms** from ten runs per executable after two warmups, interleaved on one allowed virtual CPU; process startup included. Native C uses GCC or Clang `-O3`, handwritten L++ uses `-O3`, translated L++ uses c2lpp’s default Clang IR settings and the stated backend at `-O3`. Same expected stdout (Fib 63245986; checksum 913985438). This is a VM microbenchmark, not a general language ranking.

| Path | Fib(39), CPU ms | Rolling checksum, CPU ms |
|---|---:|---:|
| C / GCC | 151.0 | 56.3 |
| C / Clang | 194.5 | 57.5 |
| Handwritten L++ / Cranelift | 504.4 | 72.3 |
| Handwritten L++ / LLVM | 182.2 | 55.8 |
| C → L++ / Cranelift | 275.4 | 68.8 |
| C → L++ / LLVM | 207.3 | 55.8 |

**Takeaway:** handwritten Cranelift was about **3.3× slower than GCC on this recursive Fib**, but only **1.28× slower on the checksum**. The LLVM translation was near Clang on these two tasks; the ranges overlap, so the checksum does not establish a winner. Handwritten Cranelift compile+link was much quicker than GCC in the interleaved wall samples (10–19 ms versus 119–144 ms medians). c2lpp added roughly 130–146 ms of translation before build; those are observed samples, not a compile-time guarantee. Main was also tested at O0; raw data distinguishes that case. Do not compare generated executable sizes as standalone: the native L++ executable needs the shared runtime.

# Reproduce and hand off

```sh
git clone https://github.com/samarnever-droid/lplusplus.git
cd lplusplus
git switch --detach d390e09e6c4f41269af99217aea3671d06df732f
cargo build --release --locked -p lpp -p lpp-runtime -p keel
XDG_CACHE_HOME="$(mktemp -d)" cargo test --workspace --locked --no-fail-fast
./target/release/lpp -O3 packages/c2lpp/src/main.lpp -o /tmp/c2lpp-default
./target/release/lpp -O3 --backend llvm packages/c2lpp/src/main.lpp -o /tmp/c2lpp-llvm
/tmp/c2lpp-llvm --selftest
./target/release/lpp tests/generic_trait_impls.lpp --target wasm32-wasip1 -o /tmp/lpp-wasm-check.wasm
```

Start with source packaging and the default translator path, then the remaining confirmed regressions. Run both native backends, verify outputs before measuring speed, and keep all work off main until reviewed. Do not treat the VM’s LeakSanitizer limitation as an L++ bug or as a pass. Windows/macOS runtime, GPU/WebView, and writes to any public registry were not validated. The extended audit below covers full SQLite translation and local Keel publishing.

# Extended audit: multicore, cycle pressure, and full C translation

Same source-built v0.4.0 at `d390e09`; Linux x86-64 cloud VM. Re-ran the authored corpus: **193/193 passed in run/reject mode** (180 executes, 13 expected rejects; 23 skipped). **191/193 in check mode**. Two vector-as-list or variadic cases pass `--check` but fail the real build with E5001. Decide whether check is frontend-only or a buildability check; align CI, help text and diagnostics. Tests cover the exercised feature combinations, not every grammar combination or platform.

**My assessment:** Fast Cranelift rebuilds, workable Keel and end-to-end SQLite translation are genuine strengths. Fix the collector hang and release ergonomics before optimizing around them. For performance, measure compile stages and optimize based on workload: recursive numeric code, tiny async jobs, and collector-heavy graph construction behave differently.

# Concurrency: true serial vs one core vs more cores

Same eight checksum jobs and total work (96 million iterations), with output **3,892,173,289** on every measured run. Values are median wall ms from five runs after one warmup, interleaved and OS-pinned. The “one core” L++ async configuration asked for one worker but actually had two (runtime clamps to 2). Serial uses a simple loop, not the task pool. Numbers are specific to this VM and workload.

| Path | 1 core | 2 cores | 4 cores | 8 cores |
|---|---:|---:|---:|---:|
| L++ Cranelift, serial loop | 590.8 | — | — | — |
| L++ LLVM, serial loop | 428.8 | — | — | — |
| L++ Cranelift, async | 654.3 | 372.1 | 197.1 | 169.8 |
| L++ LLVM, async | 440.1 | 226.5 | 125.4 | 99.3 |
| C GCC, pthreads | 500.8 | 227.7 | 166.6 | 100.1 |
| C Clang, pthreads | 492.0 | 236.3 | 121.9 | 76.5 |

From one to eight cores: **3.85× Cranelift async and 4.43× LLVM async**. Packing eight workers onto one core did not help (678 and 465 ms). On the tiny-task integrated application, one core was fastest in our 50k smoke (Cranelift 206 ms for one vs 304 ms for eight; LLVM 83 vs 259 ms, one observed run per configuration). Treat the latter as a signal to benchmark scheduler/allocator contention by task size, not a stable performance ratio. Add batching/grain-size choices and report effective worker count.

Both native backends passed 14/14 atomics/lock checks and five repetitions of eight spawned threads with 160,000 expected atomic updates each. Workspace tests also passed nested await, multi-producer submission, managed results/fan-out, and concurrent cycle collection cases. **Thread pin is a stub:** `thread_pin` returned 1 for allowed CPU 8 and invalid CPU 99999 without changing `cpu_count()` under a two-CPU mask; runtime source ignores the requested core. Implement real affinity and meaningful errors or advertise unsupported. Clarify that one pool worker cannot currently be selected (a useful debugging/test mode), and reconcile contradictory guarantees in `docs/CONCURRENCY.md` rather than claiming general race freedom.

# Cycle collection: hang first, then throughput

**P0 · Acyclic chain hangs in the collector path.** In `cycles/churn.lpp`, keep a live ring as a correctness witness, then create and drop two-node non-cyclic chains of the same recursive type. **255 iterations passed 3/3 and 256 timed out 3/3 in both Cranelift and LLVM**; 257 and 1,000 also timed out, while cyclic-mode controls at the same sizes passed. Explicit collect every 64 iterations was a diagnostic control that completed 20,000 chains with the right checksum on both backends; it is not a recommended production workaround. Two roots per pair is consistent with the runtime’s 512-root threshold. Likely cause, based on source not debugger proof: a generated destructor recursively enters ARC release while the outer release still holds the collector read guard; the nested threshold trigger attempts to take the writer lock. The VM forbids ptrace. Make mutator read access reentrant on the same thread, defer threshold collection until outermost mutator exit, and verify ordering under concurrent mutation and collection. Add a bounded 255/256/257 regression on both native backends.

**P1 · Repeated scans dominate construction of large live recursive graphs.** Cranelift median build phase for 1k/10k/50k nodes: **0.20 / 19.3 / 531.7 ms**; LLVM **0.21 / 20.7 / 482.6 ms**. One explicit rooted scan at 50k was about 10 ms, and final collection was about 10–11 ms. An interposer observed 4 / 22 / 100 collector calls total for those sizes. In the instrumented 50k Cranelift sample it spent about 581 ms inside collector calls, versus about 565 ms in graph construction, including collector calls; the two times overlap, not sum. Source and counts point to threshold-driven repeated tracing of a growing reachable graph. Profile candidate visits, registry/scratch costs and pause distributions before changing the threshold; consider suppressing duplicate scans of live construction graphs or budgeting the work. Verify that latency improvements do not retain garbage longer than intended.

**Reclamation evidence, not a leak certificate:** for a million dropped two-node cycles plus the final live pair, runtime counters recorded **2,000,002 nodes reclaimed** in each backend. Median churn was about 577 ms (Cranelift) and 539 ms (LLVM). Runtime counters and this VM’s flat RSS readings cannot prove the absence of other leaks. LeakSanitizer itself failed on a trivial native C control here; full leak checking remains a separate validation step.

# Compiler speed by source size

Generated scalar chain: each function is used, and all native C and L++ outputs matched. Fresh compiler processes, one pinned virtual CPU, median of three interleaved runs after warmup. Times are wall ms, not exact per-stage timings.

| Functions / L++ LOC | L++ check | L++ Cranelift -O0 | L++ Cranelift -O3 | L++ LLVM -O3 | C GCC -O3 | C Clang -O3 |
|---|---:|---:|---:|---:|---:|---:|
| 10 / 33 | 5.2 | 7.1 | 8.2 | 86.9 | 64.8 | 102.2 |
| 120 / 363 | 7.5 | 20.4 | 28.1 | 223.1 | 305.8 | 232.4 |
| 600 / 1,803 | 21.3 | 84.0 | 270.2 | 1,345.2 | 1,572.3 | 947.7 |

At 600 functions, optimized Cranelift object-only emission was 287 ms (ranges overlap final build), so optimize/instrument the steps before linking, not the final link first. These aggregate commands do not isolate a specific pass. In five fresh 120-function Keel projects, first build took 55 ms median, unchanged cached build 34 ms, comment-only edit/rebuild 60 ms. Cache is real; skipping rebuilds when normalized inputs do not change is a possible improvement, not a correctness requirement.

**Representative feature costs:** 200k iterations, in-program median ms, seven output-checked samples. Cranelift: scalar baseline 0.62, list push/read 2.08, map put/get 3.22, integer-to-string plus concatenation 22.76. LLVM: 0.22, 2.04, 3.02, 20.76. These are different operation mixes, not isolated instructions. On this workload the string allocation/conversion path deserves attention before scalar arithmetic. Profile allocations and temporary strings; use a writer/builder or fewer intermediate ARC allocations where the API allows.

# Developer workflow and integrated project

**Keel was installed** in both the verified v0.3.3 release and the v0.4.0 source install. The local bare-Git registry lifecycle completed all 15 steps: publish, scaffold, resolve/fetch/run, tree/outdated/update/why, checksum verification, rejected tampered test artifact, and incremental build. No public registry was touched. The real repo’s `lppsqlite` passed 11 unit groups and **118/118** differential cases against SQLite; `compresslpp` passed its cross-verification suite, including ZIP64 with 65,600 entries, TAR and gzip.

**New stress project:** `pipeline-audit` is a small Keel batch CLI: JSON file I/O, structs, trait/generic dispatch, tagged enums/match, maps, async tasks and an ARC cycle. Both compiled native variants matched the Python oracle on 256, 10k and **50k jobs**, across 1, 4 and 8 pinned CPUs. Build/run/cache/fmt worked. `lpp test tests` accepts an `@test` Bool function without main; `keel test` rejects the same file for missing main but passes once we give it a standalone entry point. Keel documents the standalone convention, so this is a developer-experience mismatch, not a missing feature. Unify test discovery or make the CLI and generated template explain both modes. The repository’s agent-facing syntax sample used match arrows while the actual compiler/corpus uses colon arms; keep examples executable in CI.

The `?` success/error behavior was exercised by the repo’s enum payload test in both native parity runs: unwrap success, return the error variant early.

# Real-world C → L++: zlib and SQLite

**zlib v1.3.1 Adler-32.** The original zlib C code plus a deterministic 32 MiB checksum driver translated to 1,505 L++ lines. Both backends compiled it and produced exactly **1505799131**, matching both C compilers. Seven measured repetitions after warmup, one pinned vCPU:

| Path | Compile/link median wall ms | Execution median wall ms |
|---|---:|---:|
| C GCC -O3 | 142.1 | 13.0 |
| C Clang -O3 | 158.3 | 14.7 |
| Generated L++ Cranelift -O3 | 56.6 | 26.6 |
| Generated L++ LLVM -O3 | 172.2 | 13.5 |

Translation cost **93.4 ms** separately. Translation + Cranelift medians sum to ~150 ms, near native compilation here, but runtime was ~2.05× GCC. LLVM ran near both native C baselines, with a longer full build. This covers Adler-32, not all zlib compression algorithms.

**SQLite 3.46.1 full amalgamation plus a C driver.** Verified the repo-provided upstream archive and source checksums. SQLite input was 257,679 lines; c2lpp translated **1,492 functions** into **626,593 L++ lines / 32,780,379 bytes**. Both generated backends compiled and matched the native SQL oracle: a 20,000-row in-memory transaction plus query returned `66663333 6666`.

| Stage | Wall time | Evidence |
|---|---:|---|
| Native C Clang -O3 compile/link | 24.11 s | Valid native binary |
| Clang C → IR, translator-equivalent settings | 9.64 s | 14.56 MB LLVM IR |
| c2lpp IR → L++ in isolation | 12.35 s | ~229 MiB peak child RSS; byte-for-byte identical output to full translation |
| Complete c2lpp C → L++ | 22.26 s | Includes its own Clang invocation |
| L++ native `--check` in isolation | 5.73 s | ~687 MiB peak child RSS |
| Generated L++ Cranelift -O3 compile/link | 28.34 s | SQL output matched |
| Generated L++ LLVM -O3 compile/link | 86.40 s | SQL output matched |

The SQLite compile durations are single observed VM builds, not medians or isolated compiler pass times. Translation plus compile/link: roughly **50.6 s Cranelift / 108.7 s LLVM**. On 21 measured fresh executions, SQL wall medians were **9.54 ms native C, 19.91 ms translated Cranelift, 10.41 ms translated LLVM** (startup included; one vCPU).

**Where to optimize first:** c2lpp has two roughly comparable pieces on SQLite; address its own ~12 s IR→text path as well as caching Clang IR by toolchain, flags and input. Today it reads the full IR and splits it into strings, then analyzes/emits a much larger L++ program. Measure parse/analysis/emission separately and test streaming or span-based parsing and denser generated control-flow. For L++, instrument actual frontend, MIR, codegen and link timing and track peak memory. The LLVM build is the slow path on this generated workload; diagnose codegen and large function dispatch before promising any speedup. Preserve SQL output and differential tests at each optimization step.

Reproduce from the bundle: use the original SHA-pinned SQLite archive via the repo’s `packages/lpp-bindgen/scripts/fetch-sqlite-3460100.sh`, compile c2lpp using `--backend llvm` as above, then run `real-c/scale-run.py` and `real-c/sqlite-query-bench.py` with Clang on PATH. The bundle includes the generated SQLite L++ as well as the source driver and logs.

**Repeated SQL memory check:** A separate translated Cranelift build called the same driver 101 times in one process (warm-up + 100 iterations) and then shut down SQLite. All results matched native C; SQLite’s internal allocation counter was **0 bytes after the warm-up close, 0 after the final close, and 0 after shutdown**, in both variants. Process peak RSS was about 8.5 MiB in both samples; translated stress-variant build peaked at about 1.00 GiB child RSS. This checks SQLite-accounted memory and retained process size, not allocations outside SQLite or a full LeakSanitizer result.
