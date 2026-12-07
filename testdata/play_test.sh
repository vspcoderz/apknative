#!/usr/bin/env bash
# End-to-end Canvas game test: compile a small touch game against stub
# android.* classes, dex it with d8, then `apknative play` it headless
# with a scripted touch and check the rasterized frame.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="$HERE/build/game"
R8="${APKNATIVE_D8:-$HOME/android-tools/r8.jar}"
BIN="${APKNATIVE_BIN:-$HERE/../target/release/apknative}"
for tool in "$R8" "$BIN"; do [ -e "$tool" ] || { echo "missing $tool" >&2; exit 2; }; done
rm -rf "$WORK"; mkdir -p "$WORK/classes"
echo "== compiling Canvas game =="
javac -nowarn -d "$WORK/classes" $(find "$HERE/game/src" -name '*.java') || exit 1
find "$WORK/classes" -name '*.class' -print0 | xargs -0 \
  java -cp "$R8" com.android.tools.r8.D8 --min-api 21 --output "$WORK" 2>/dev/null
[ -f "$WORK/classes.dex" ] || { echo "FAIL d8 produced no classes.dex"; exit 1; }
echo "== playing (60 frames, touch at frame 20) =="
out=$("$BIN" play "$WORK/classes.dex" --frames 60 --touch 300,400@20 \
  --out "$WORK/play.png" 2>&1)
printf '%s\n' "$out" | sed 's/^/  /'
"$BIN" play "$WORK/classes.dex" --frames 1 --out "$WORK/probe.png" >/dev/null 2>&1 || true
python3 - "$WORK/play.png" << 'PY'
import sys
data = open(sys.argv[1], "rb").read()
assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
w = int.from_bytes(data[16:20], "big"); h = int.from_bytes(data[20:24], "big")
assert (w, h) == (412, 915), (w, h)
# A drawn frame is bigger than a blank one (compressed-size sanity).
assert len(data) > 800, f"suspiciously small frame: {len(data)} bytes"
print(f"ok   play.png {w}x{h} {len(data)} bytes")
PY
[ $? -eq 0 ] || { echo "FAIL play_test"; exit 1; }
echo "=== Canvas game play: PASS ==="
