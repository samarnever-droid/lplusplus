#!/usr/bin/env sh
# Run from a source checkout. Keep the build artifacts outside the installed
# prefix and exercise the user-facing compiler after moving that prefix.
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
WORK=$(mktemp -d "${TMPDIR:-/tmp}/lpp-source-install.XXXXXX")
trap 'rm -rf "$WORK"' EXIT HUP INT TERM

unset LPP_RUNTIME_LIB LPP_RUNTIME_DIR
LPP_FROM_SOURCE=1 LPP_INSTALL_DIR="$WORK/original prefix" sh "$ROOT/install.sh"
mv "$WORK/original prefix" "$WORK/relocated prefix"
PREFIX="$WORK/relocated prefix"
cd "$WORK"

[ -f "$PREFIX/lib/liblpp_runtime.so" ]
"$PREFIX/bin/lpp" doctor | grep -Fx "native runtime: $PREFIX/lib/liblpp_runtime.so"
printf 'def main():\n    print_int(42)\n' > hello.lpp
[ "$("$PREFIX/bin/lpp" run hello.lpp -o hello)" = "42" ]
echo "PASS relocated Linux source install"
