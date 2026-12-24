#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$DIR/../.." && pwd)"
TMP_OUT="$(mktemp -d)"
trap 'rm -rf "$TMP_OUT"' EXIT

echo "[1/3] Compiling two real ARM64 Mach-O guest binaries (guest_a, guest_b)..."
clang -arch arm64 -O2 -fPIC -fno-stack-protector -mno-outline-atomics -shared \
  -Wl,-undefined,dynamic_lookup -Wl,-no_fixup_chains \
  "$DIR/guest_a.c" -o "$TMP_OUT/guest_a.dylib"
clang -arch arm64 -O2 -fPIC -fno-stack-protector -mno-outline-atomics -shared \
  -Wl,-undefined,dynamic_lookup -Wl,-no_fixup_chains \
  "$DIR/guest_b.c" -o "$TMP_OUT/guest_b.dylib"

echo "[2/3] Building and running production Shared-TEXT AOT + Work-Stealing HmVThreadPool benchmark..."
clang++ -arch arm64 -O2 -std=c++17 \
  -I"$ROOT/native/platform" -I"$ROOT/native/include" \
  "$DIR/aot_vproc_poc.cpp" \
  "$ROOT/native/platform/vthread_pool.cpp" \
  "$ROOT/native/platform/vthread_switch.S" \
  "$ROOT/native/platform/signed_guest_view.cpp" \
  -o "$TMP_OUT/aot_vproc_poc" -pthread
"$TMP_OUT/aot_vproc_poc" "$TMP_OUT"

echo "[3/3] Building and running production native_vthread_pool integration tests..."
clang++ -arch arm64 -O2 -std=c++17 \
  -I"$ROOT/native/platform" -I"$ROOT/native/include" \
  "$ROOT/tests/native_vthread_pool.cpp" \
  "$ROOT/native/platform/vthread_pool.cpp" \
  "$ROOT/native/platform/vthread_switch.S" \
  "$ROOT/native/platform/signed_guest_view.cpp" \
  "$ROOT/native/platform/data_pager.cpp" \
  -o "$TMP_OUT/native_vthread_pool_test" -pthread
"$TMP_OUT/native_vthread_pool_test"
