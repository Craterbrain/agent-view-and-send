#!/bin/sh
# Builds libavsterm.so (the JNI bridge, libghostty-vt linked in statically) for each ABI into $1/lib/<abi>/.
# libghostty-vt comes from native/lib (tools/fetch-libghostty.sh downloads it; tools/build-libghostty.sh builds it).
set -e
cd "$(dirname "$0")/.."
OUT=${1:-build}
SDK=${ANDROID_HOME:-$HOME/Android/Sdk}
NDK=${ANDROID_NDK_HOME:-$(ls -d "$SDK"/ndk/* 2>/dev/null | sort -V | tail -1)}
TC=$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin
[ -d "$TC" ] || { echo "no Android NDK (set ANDROID_NDK_HOME)"; exit 1; }
[ -f lib/arm64-v8a/libghostty-vt.a ] || ../tools/fetch-libghostty.sh
for pair in arm64-v8a:aarch64 x86_64:x86_64; do
  abi=${pair%%:*}; arch=${pair##*:}
  mkdir -p "$OUT/lib/$abi"
  "$TC/$arch-linux-android26-clang" -O2 -Wall -fPIC -shared -Iinclude jni/avsterm.c "lib/$abi/libghostty-vt.a" \
    -Wl,--version-script=jni/exports.map -Wl,--gc-sections -Wl,-z,max-page-size=16384 -s -o "$OUT/lib/$abi/libavsterm.so"
done
ls -la "$OUT"/lib/*/libavsterm.so
