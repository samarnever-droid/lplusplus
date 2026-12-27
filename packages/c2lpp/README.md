# c2lpp v0.11.0 — Native-First C-to-L++ Translator & Safety Compiler

`c2lpp` translates C headers and full C implementations / amalgamations (via Clang LLVM IR, multi-file `llvm-link -S`, and streaming emission) into pure native L++ with exact C11 layout (`@repr(C)`), zero-shell `fork`/`execvp` subprocess invocation, optional `--freestanding` bare-metal output (`static_zero_buf` `.bss` + `cpu_hlt()`), and `--safety=true` deterministic bounds/UAF/double-free/CFI protection backed by a `.bss` L1 Bloom bitset and function-wide SSA safety proving.

## CLI Usage
```bash
# Full C implementation translation via LLVM IR (default for .c inputs, --full, --translate)
c2lpp input.c -o output.lpp [--safety=true] [--freestanding] [--auto-deps] [-- <clang flags...>]
c2lpp --full input.c -o output.lpp [--safety=true] [--freestanding] [--auto-deps] [-I...]
c2lpp --from-ll input.ll -o output.lpp [--safety=true] [--freestanding]

# C header binding generation
c2lpp header.h -o bindings.lpp

# Built-in self-test and benchmark
c2lpp --selftest
c2lpp --bench
```

### Vectorized LLVM IR

For vector instructions such as those introduced by Clang `-O2`, the CLI
runs LLVM `opt -S -passes=scalarizer -scalarize-load-store` before translation.
Install a matching LLVM `opt` on `PATH` for these inputs. Scalar IR does
not require `opt`. The default C pipeline disables loop and SLP vectorization.

The scalarizer writes to a private directory under `TMPDIR` (default `/tmp`).
The CLI rejects remaining vector operations, including unsupported vector
function signatures, before opening the output file. Safety checks apply
to the resulting scalar IR.
