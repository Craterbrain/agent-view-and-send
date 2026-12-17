#!/usr/bin/env bash
# Puts libghostty-vt into native/ (lib/<abi>/ for the phone, pc/ for the PC mirror, include/) from a release of
# github.com/Craterbrain/libghostty-vt-builds, which GitHub Actions builds daily from Ghostty's signed source.
# Checked against the release's SHA256SUMS. tools/build-libghostty.sh still builds locally if ever needed.
#   usage: tools/fetch-libghostty.sh [VERSION]      (default: the newest release there)
set -euo pipefail
REPO=Craterbrain/libghostty-vt-builds
HERE="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-$HERE/native}"
V="${1:-$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" | python3 -c 'import json,sys; print(json.load(sys.stdin)["tag_name"].lstrip("v"))')}"
BASE="https://github.com/$REPO/releases/download/v$V"
TMP="$(mktemp -d)"; trap 'rm -rf "$TMP"' EXIT
for f in SHA256SUMS "libghostty-vt-$V-android.tar.gz" "libghostty-vt-$V-linux-x86_64.tar.gz"; do
  curl -fsSL --retry 3 -o "$TMP/$f" "$BASE/$f"
done
(cd "$TMP" && grep -E "android.tar.gz|linux-x86_64.tar.gz" SHA256SUMS | sha256sum -c --quiet) || { echo "checksum mismatch" >&2; exit 1; }
rm -rf "$OUT/lib" "$OUT/pc" "$OUT/include"
tar -xzf "$TMP/libghostty-vt-$V-android.tar.gz" -C "$OUT"
tar -xzf "$TMP/libghostty-vt-$V-linux-x86_64.tar.gz" -C "$OUT"
echo "libghostty-vt $V in $OUT (lib/, pc/, include/)"
