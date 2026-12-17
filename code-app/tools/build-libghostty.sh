#!/usr/bin/env bash
# Builds libghostty-vt (Ghostty's terminal library) from its signed release tarballs for AVS Code's terminal:
#   native/lib/<abi>/   Android arm64-v8a and x86_64 (the phone and the emulator)
#   native/pc/          x86_64 Linux, for the PC's mirror terminal
#   native/include/     the C headers
# The phone and the PC always use the same release (the snapshot format is versioned apart from the stable C ABI).
# Needs zig (the version the release names in build.zig.zon), minisign, and the Android NDK. Re-runnable; tarballs are
# cached in native/.cache/, and nothing is fetched once they are there.
#   usage: tools/build-libghostty.sh [VERSION]
set -euo pipefail
VERSION="${1:-1.1.0}"
HERE="$(cd "$(dirname "$0")/.." && pwd)"
OUT="$HERE/native"
CACHE="$OUT/.cache"
NDK="${ANDROID_NDK_HOME:-$(ls -d "$HOME"/Android/Sdk/ndk/* | sort -V | tail -1)}"
KEY=RWQlAjJC23149WL2sEpT/l0QKy7hMIFhYdQOFy0Z7z7PbneUgvlsnYcV   # Ghostty's release key (PACKAGING-LIBGHOSTTY.md)
BASE="https://release.files.ghostty.org/libghostty-vt/$VERSION"
say() { printf '\n== %s\n' "$*"; }

mkdir -p "$CACHE"
for f in "libghostty-vt-$VERSION.tar.gz" "libghostty-vt-$VERSION-deps.tar.gz"; do
  for g in "$f" "$f.minisig"; do
    [ -s "$CACHE/$g" ] || curl -fsSL --retry 3 -o "$CACHE/$g" "$BASE/$g"
  done
  minisign -Vm "$CACHE/$f" -P "$KEY" -q || { echo "bad signature: $f" >&2; exit 1; }
done
say "signatures ok ($VERSION)"

WORK="$(mktemp -d)"; trap 'rm -rf "$WORK"' EXIT
tar -xzf "$CACHE/libghostty-vt-$VERSION.tar.gz" -C "$WORK"
tar -xzf "$CACHE/libghostty-vt-$VERSION-deps.tar.gz" -C "$WORK"
SRC="$WORK/libghostty-vt-$VERSION"
DEPS="$WORK/libghostty-vt-$VERSION-deps"
need="$(grep -o 'minimum_zig_version = "[^"]*"' "$SRC/build.zig.zon" | cut -d'"' -f2)"
have="$(zig version)"
[ "${need%.*}" = "${have%.*}" ] || { echo "libghostty-vt $VERSION needs zig $need, this is $have" >&2; exit 1; }
say "zig $have (needs $need), NDK $(basename "$NDK")"

build() { # TARGET DEST [extra zig args]
  local target="$1" dest="$2"; shift 2
  say "building $target"
  rm -rf "$dest"; mkdir -p "$dest"
  (cd "$SRC" && ZIG_GLOBAL_CACHE_DIR="$WORK/cache-$target" ANDROID_NDK_HOME="$NDK" \
    zig build --prefix "$WORK/out-$target" --system "$DEPS" -Doptimize=ReleaseFast -Dtarget="$target" "$@")
  cp -a "$WORK/out-$target/lib/." "$dest/"
  [ -n "$(ls -A "$OUT/include")" ] || cp -a "$WORK/out-$target/include/." "$OUT/include/"
}
rm -rf "$OUT/include"; mkdir -p "$OUT/include"
build aarch64-linux-android "$OUT/lib/arm64-v8a"
build x86_64-linux-android  "$OUT/lib/x86_64"
build x86_64-linux-gnu      "$OUT/pc" -Dcpu=baseline

{
  echo "libghostty-vt $VERSION"
  echo "zig $have, NDK $(basename "$NDK")"
  (cd "$CACHE" && sha256sum "libghostty-vt-$VERSION.tar.gz" "libghostty-vt-$VERSION-deps.tar.gz")
  (cd "$OUT" && find lib pc -type f -name '*.so*' -o -type f -name '*.a' | sort | xargs sha256sum)
} > "$OUT/VERSION"
cp "$SRC/LICENSE" "$OUT/LICENSE-ghostty" 2>/dev/null || true
say "done"; cat "$OUT/VERSION"
