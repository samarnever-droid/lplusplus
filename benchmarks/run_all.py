import time
import subprocess
import os
import json
import sys

LPP_FILE = "bench_pillars.lpp"
RUST_FILE = "bench_pillars.rs"
NUM_SETS = 1500  # 1500 * 65 = ~97,500 lines

def run_benchmark():
    # The 100k LOC inputs are generated on demand and intentionally not tracked.
    if not os.path.exists(LPP_FILE) or not os.path.exists(RUST_FILE):
        print("Generating large benchmark inputs...")
        subprocess.run([sys.executable, "generate_benchmark_pillars.py"], check=True)

    # Build L++
    print("Building L++ compiler in release mode...")
    subprocess.run(["cargo", "build", "--release"], cwd="..", check=True)
    lpp_binary = "lpp.exe" if os.name == "nt" else "lpp"
    lpp_executable = os.path.join("..", "target", "release", lpp_binary)

    print("Benchmarking L++ build stages...")
    env = os.environ.copy()
    env["BENCHMARK"] = "1"
    
    # Run L++ and measure TOTAL LATENCY (from Python's perspective)
    ext_start = time.time()
    result = subprocess.run([lpp_executable, LPP_FILE], env=env, capture_output=True, text=True)
    lpp_external_latency = time.time() - ext_start
    
    # Parse L++ internal timings
    timings = None
    for line in result.stdout.splitlines():
        if line.startswith("TIMING_JSON:"):
            timings = json.loads(line.replace("TIMING_JSON: ", ""))
            
    if not timings:
        print("Failed to get timings from L++")
        print(result.stdout)
        print(result.stderr)
        return

    print("Benchmarking Rust (rustc parsing, macros, and full compile)...")
    ext_start = time.time()
    subprocess.run(["rustc", RUST_FILE], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    rust_time = time.time() - ext_start

    # Read lines of code
    with open(LPP_FILE) as f:
        lpp_lines = len(f.readlines())
    with open(RUST_FILE) as f:
        rust_lines = len(f.readlines())

    # Generate Markdown
    md = f"""# L++ Compiler Benchmarks

This report contains comprehensive benchmarks tracking **L++** memory model analysis performance on a generated file containing all 4 core Memory Model Pillars + 5 Additional tests (If/Else, While, Nested Closures, Rule 3, Relational Ops).

> **Note on Methodology**: The inputs exercise compiler stages from process launch through compilation. The two compilers build different generated programs.

## Workload details
- **L++ Lines of Code**: {lpp_lines}
- **Rust Lines of Code**: {rust_lines}
- **Pillars & Tests Exercised**: Value (Stack), Reference Returns (Managed Heap), Closure Captures (Managed Heap), Spawn Closures (Managed Heap), Self-Referential Structs (Arenas), If/Else, While, Nested Closures, Rule 3, Relational Ops.

## 1. Overall Compile Time (External Latency)
This measures the complete end-to-end time from launching the process to the process exiting.
- **L++**: `{lpp_external_latency:.4f} seconds` (Compile and link)
- **Rust**: `{rust_time:.4f} seconds` (Full backend compilation)

---

## L++ internal stage timings

| Phase | Seconds | Operations |
|-------|--------:|------------|
| Frontend | {timings['frontend']:.4f} | Source loading, parsing, HIR lowering and type inference |
| MIR | {timings['mir']:.4f} | MIR construction, optimization, verification and ownership |
| AOT | {timings['aot']:.4f} | Backend lowering and object generation |
| Link | {timings['link']:.4f} | Native executable link |
| Total | {timings['total']:.4f} | Compiler pipeline wall time |
"""

    # We will write this md file to the artifacts directory in the main script
    with open("Benchmarks.md", "w") as f:
        f.write(md)
    print("Wrote Benchmarks.md")

if __name__ == "__main__":
    run_benchmark()
