#!/usr/bin/env python3
"""Run from the repository root with a release lpp, clang and GCC liblsan (Linux)."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
SOURCE = r'''def check(i: Int) -> Int:
    lines := str_lines("alpha\r\n\nbeta")
    mut m := map_new()
    alias := m
    map_put(m, str_concat(lines[0], lines[2]), i)
    m = map_new()
    map_put(m, i, 1)
    return map_get(alias, "alphabeta") + map_get(m, i)

def main():
    mut total := 0
    for i in 0..1024:
        total = total + check(i)
    print(total)
'''
IR = """define i32 @foo(i32 %x) {
  %y = add i32 %x, 10
  ret i32 %y
}
define i32 @main() {
  %v = call i32 @foo(i32 1)
  ret i32 %v
}
"""


def main():
    lpp = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / "target/release/lpp").resolve()
    lsan = subprocess.check_output(["gcc", "-print-file-name=liblsan.so"], text=True).strip()
    if not Path(lsan).is_file():
        raise SystemExit("GCC liblsan is required")
    env = dict(os.environ, LD_PRELOAD=lsan, LSAN_OPTIONS="detect_leaks=1:exitcode=23")
    with tempfile.TemporaryDirectory() as td:
        work = Path(td)
        # Prove leak detection really works in this environment.
        control = work / "control"
        subprocess.run(["gcc", "-x", "c", "-", "-o", control], check=True, text=True,
                       input="#include <stdlib.h>\nint main(void){return malloc(12345)==NULL;}\n")
        positive = subprocess.run([control], env=env, capture_output=True, timeout=15)
        assert positive.returncode == 23 and b"12345 byte" in positive.stderr, positive.stderr
        src = work / "ownership.lpp"
        src.write_text(SOURCE)
        ir = work / "tiny.ll"
        ir.write_text(IR)
        for backend in ("cranelift", "llvm"):
            def compile_program(source, output):
                subprocess.run([lpp, "-O3", "--backend", backend, source, "-o", output],
                               check=True, timeout=240)

            # The inferred map, its alias and its replacement must all keep
            # their correct lifetimes. Exercise CRLF and the final line.
            exe = work / "ownership"
            compile_program(src, exe)
            assert subprocess.check_output([exe], env=env, timeout=15) == b"524800\n"

            translator = work / "c2lpp"
            generated = work / "tiny.lpp"
            compile_program(ROOT / "packages/c2lpp/src/main.lpp", translator)
            subprocess.run([translator, "--from-ll", ir, "-o", generated],
                           check=True, env=env, timeout=30)
            assert "def c_main(" in generated.read_text()
            print(f"PASS {backend} ownership and c2lpp under LeakSanitizer")


if __name__ == "__main__":
    main()
