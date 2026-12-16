#!/usr/bin/env sh
# Android / Termux target-triple support.
#   * `--target aarch64-linux-android` emits a real AArch64 ELF object (cross
#     compilation), independent of the build host arch.
#   * `--list-targets` lists the supported AArch64 Android alias.
#   * host targets still build and run normally.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
COMPILER=${LPP:-$ROOT/target/release/lpp}
[ -x "$COMPILER" ] || COMPILER="$ROOT/target/debug/lpp"
[ -x "$COMPILER" ] || { echo "lpp compiler not found; set LPP" >&2; exit 2; }
if [ -f "$ROOT/target/release/liblpp_runtime.so" ]; then
    export LPP_RUNTIME_DIR="$ROOT/target/release"
elif [ -f "$ROOT/target/debug/liblpp_runtime.so" ]; then
    export LPP_RUNTIME_DIR="$ROOT/target/debug"
fi
TMP=$(mktemp -d "${TMPDIR:-/tmp}/lpp-target-android.XXXXXX")
trap 'rm -rf "$TMP"' EXIT HUP INT TERM

cat > "$TMP/prog.lpp" <<'EOF'
def main():
    print("hello-android")
EOF

# 1. Advertise the supported Android alias and reject the unsupported ISA.
TARGETS=$("$COMPILER" --list-targets)
printf '%s\n' "$TARGETS" | grep -qx "aarch64-linux-android"
if printf '%s\n' "$TARGETS" | grep -qx "armv7-linux-androideabi"; then
    echo "FAIL: ARMv7 is advertised without backend support" >&2
    exit 1
fi
if "$COMPILER" "$TMP/prog.lpp" --target armv7-linux-androideabi --emit-object >"$TMP/reject" 2>&1; then
    echo "FAIL: ARMv7 was unexpectedly accepted" >&2
    exit 1
fi
grep -q 'unsupported target' "$TMP/reject"
echo "PASS --list-targets advertises the supported Android alias"

# 2. Cross-compile to an AArch64 ELF object (written as prog.o next to source).
(cd "$TMP" && "$COMPILER" prog.lpp --target aarch64-linux-android --emit-object)
OBJ="$TMP/prog.o"
[ -f "$OBJ" ] || [ -f "$TMP/prog.obj" ] || { echo "FAIL: no aarch64 object emitted" >&2; exit 1; }
[ -f "$OBJ" ] || OBJ="$TMP/prog.obj"
if command -v readelf >/dev/null 2>&1; then
    readelf -h "$OBJ" | grep -q "AArch64" || { echo "FAIL: object is not AArch64" >&2; exit 1; }
fi
echo "PASS --target aarch64-linux-android emits an AArch64 ELF object"

# 3. Host target still builds and runs.
(cd "$TMP" && "$COMPILER" prog.lpp --target x86_64-unknown-linux-gnu --linker host)
BIN="$TMP/prog"
[ -x "$BIN" ] || [ -x "$TMP/prog.exe" ] || { echo "FAIL: host target binary not produced" >&2; exit 1; }
[ -x "$BIN" ] || BIN="$TMP/prog.exe"
OUT=$("$BIN")
[ "$OUT" = "hello-android" ] || { echo "FAIL: host binary output '$OUT' != hello-android" >&2; exit 1; }
echo "PASS host target still builds and runs"

echo "c2lpp android/termux target tests: PASS"
