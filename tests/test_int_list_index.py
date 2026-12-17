#!/usr/bin/env python3
"""Exercise optimized hosted List[Int] lowering through the Linux x86-64 CLI."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile

FIXTURES = Path(__file__).resolve().parent / "fixtures" / "audit"


def run(*args, status=0, reason=None, env=None):
    result = subprocess.run(args, capture_output=True, text=True, timeout=30, env=env)
    assert result.returncode == status, (args, result)
    if reason is not None:
        assert "L++ RUNTIME PANIC" in result.stderr and reason in result.stderr, result
    return result.stdout


def main():
    lpp = Path(sys.argv[1]).resolve()
    runtime_dir = Path(sys.argv[2]).resolve().parent
    with tempfile.TemporaryDirectory() as temp:
        work = Path(temp)
        for backend in ("cranelift", "llvm"):
            args = (lpp, "-O3", "--backend", backend)
            exe = work / backend
            source = FIXTURES / "int_list_index.lpp"
            run(*args, "--deny-unsafe", source, "-o", exe)
            expected = "-99\n144\n-99\nold value\nnew value\n"
            assert run(exe, "normal", "0") == expected
            for mode in ("get", "read", "set", "write"):
                writing = mode in ("set", "write")
                operation = " on set" if writing else ""
                for index in ("-1", "2", "9223372036854775807"):
                    run(exe, mode, index, status=101,
                        reason=f"list index out of bounds{operation}: index {index}, len 2")
                assert run(exe, mode, "1") == ("" if writing else "20\n")
            run(exe, "empty", "0", status=101, reason="list index out of bounds: index 0, len 0")

            # An explicitly selected runtime uses ordinary API calls even at -O3.
            fallback = work / "fallback"
            run(*args, source, "-o", fallback,
                env={**os.environ, "LPP_RUNTIME_DIR": str(runtime_dir)})
            assert run(fallback, "normal", "0") == expected

            # Native interoperability with the same hosted runtime verifies
            # both null diagnostics and the generic setter's callback behavior.
            obj = work / "ffi.o"
            ffi = work / "ffi"
            run(*args, "-c", FIXTURES / "int_list_ffi.lpp", "-o", obj)
            run("cc", FIXTURES / "int_list_ffi.c", obj, "-L", runtime_dir,
                f"-Wl,-rpath,{runtime_dir}", "-llpp_runtime", "-o", ffi)
            run(ffi, "callbacks")
            run(ffi, "null_read", status=101,
                reason="list index access attempted on null list pointer")
            run(ffi, "null_write", status=101,
                reason="list set attempted on null list pointer")
            if backend == "llvm":
                # User-chosen export names may overlap an internal helper.
                collision = work / "export_name.lpp"
                collision.write_text(source.read_text() + """
@export_name("__lpp_checked_int_list_get")
def user_export() -> Int:
    return 1
""")
                run(*args, collision, "-o", fallback)
                assert run(fallback, "normal", "0") == expected
            print(f"PASS {backend} checked integer indexing, ownership and fallback")


if __name__ == "__main__":
    main()
