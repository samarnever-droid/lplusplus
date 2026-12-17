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

host=$(uname -s)
case "$host" in
    Linux) runtime=liblpp_runtime.so ;;
    Darwin)
        runtime=liblpp_runtime.dylib
        otool -D "$PREFIX/lib/$runtime" | grep -Fx "@rpath/$runtime"
        ;;
    *) exit 1 ;;
esac
[ -f "$PREFIX/lib/$runtime" ]
"$PREFIX/bin/lpp" doctor | grep -Fx "native runtime: $PREFIX/lib/$runtime"
printf 'def main():\n    print_int(42)\n' > hello.lpp
[ "$("$PREFIX/bin/lpp" run hello.lpp -o hello)" = "42" ]
echo "PASS relocated $host source install"
