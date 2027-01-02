#!/usr/bin/env bash
# Official c2lpp Unified C + C++17 (2 TUs) + Rust Cross-Language Torture Gauntlet
# Compiles and links unit_c.c + unit_cpp.cpp + unit_cpp2.cpp + unit_rs.rs natively
# AND through c2lpp (C2LPP_SAFETY=1), then verifies bit-for-bit identical output.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
C2LPP_CC="${C2LPP_CC:-$REPO_ROOT/packages/c2lpp/bin/c2lpp-cc}"
C2LPP_CXX="${C2LPP_CXX:-$REPO_ROOT/packages/c2lpp/bin/c2lpp-cxx}"
LPP_BIN="${LPP_BIN:-$REPO_ROOT/target/release/lpp}"
C2LPP_BIN="${C2LPP_BIN:-/tmp/lpp_c2lpp_cc/c2lpp}"
RUSTC="${RUSTC:-$(cd "$REPO_ROOT" && rustup which rustc 2>/dev/null || command -v rustc)}"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/c2lpp_gauntlet.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

cp "$SCRIPT_DIR"/*.h "$SCRIPT_DIR"/*.hpp "$SCRIPT_DIR"/*.c "$SCRIPT_DIR"/*.cpp "$SCRIPT_DIR"/*.rs "$TMP/"
cd "$TMP"

if [ ! -x "$C2LPP_BIN" ]; then
    mkdir -p "$(dirname "$C2LPP_BIN")"
    "$LPP_BIN" "$REPO_ROOT/packages/c2lpp/src/main.lpp" -O2 -o "$C2LPP_BIN"
fi

echo "[gauntlet] Building native C + C++17 + Rust baseline..."
clang -O2 -c unit_c.c -o native_c.o
clang++ -std=gnu++17 -fno-exceptions -O2 -c unit_cpp.cpp -o native_cpp.o
clang++ -std=gnu++17 -fno-exceptions -O2 -c unit_cpp2.cpp -o native_cpp2.o
"$RUSTC" --crate-type=lib --emit=obj -C opt-level=2 -C panic=abort unit_rs.rs -o native_rs.o
clang++ -o native_gauntlet native_c.o native_cpp.o native_cpp2.o native_rs.o -lpthread -lm
./native_gauntlet > native.out

echo "[gauntlet] Building c2lpp (C2LPP_SAFETY=1) C + C++17 + Rust binary..."
export C2LPP_BIN LPP_BIN C2LPP_SAFETY=1
"$C2LPP_CC" -O2 -c unit_c.c -o c2_c.o
"$C2LPP_CXX" -std=gnu++17 -fno-exceptions -O2 -c unit_cpp.cpp -o c2_cpp.o
"$C2LPP_CXX" -std=gnu++17 -fno-exceptions -O2 -c unit_cpp2.cpp -o c2_cpp2.o
"$RUSTC" --crate-type=lib --emit=llvm-ir -C opt-level=2 -C panic=abort unit_rs.rs -o unit_rs.ll
"$C2LPP_BIN" --from-ll unit_rs.ll -o unit_rs.lpp --unit u_unit_rs --no-runtime --safety=true
"$LPP_BIN" unit_rs.lpp --emit-object -O2 -o c2_rs.o
"$C2LPP_CXX" -o c2_gauntlet c2_c.o c2_cpp.o c2_cpp2.o c2_rs.o -lpthread -lm
./c2_gauntlet > c2.out

diff -u native.out c2.out
cat c2.out
echo "[gauntlet] PASS: c2lpp matches native C + C++17 + Rust baseline 100%!"
