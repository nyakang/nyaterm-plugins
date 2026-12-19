#!/usr/bin/env bash
# Prepare the static C libraries the musl helpers link against:
#   - alsa-lib   (rdp helper, ironrdp sound backend)
#   - FFmpeg     (android helper, H.264 decode; pinned to the same commit the
#                 official glibc android component ships, but built static)
#
# Outputs are installed under $MUSL_DEPS (default /opt/musl-deps) with
# pkg-config files under $MUSL_DEPS/lib/pkgconfig so build.sh can compile the
# helpers fully static (0 NEEDED, 0 PT_INTERP).
#
# Toolchain selection: a musl cross compiler wins when present ($TARGET-cc, i.e.
# on glibc hosts / CI); on a musl host (Alpine, ...) the native gcc already
# produces musl objects, so plain cc/gcc/ar are used.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR/../../.."

MUSL_DEPS="${MUSL_DEPS:-/opt/musl-deps}"
TARGET="${TARGET:-x86_64-unknown-linux-musl}"
JOBS="${JOBS:-$(nproc 2>/dev/null || echo 4)}"

# --- pick the compiler / binutils ---------------------------------------
NATIVE_MUSL=0
if command -v "$TARGET-cc" >/dev/null 2>&1; then
  CROSS="$TARGET-cc"                      # cross musl gcc (glibc hosts / CI)
  PREFIX="${TARGET}-"
elif command -v cc >/dev/null 2>&1 && cc -dumpmachine 2>/dev/null | grep -q musl; then
  CROSS=cc                                # native musl gcc (Alpine, ...)
  PREFIX=""
  NATIVE_MUSL=1
  TARGET="$(cc -dumpmachine 2>/dev/null)" # e.g. x86_64-alpine-linux-musl; keep autotools native
else
  echo "no musl compiler found (wanted $TARGET-cc or a musl-native cc)" >&2
  echo "  - glibc host: install musl-cross (e.g. x86_64-unknown-linux-musl-gcc)" >&2
  echo "  - Alpine host: none needed (native gcc is musl)" >&2
  exit 1
fi
pick() { # name -> prefixed tool when it exists, else plain
  local n="$1"
  if [ -n "$PREFIX" ] && command -v "${PREFIX}${n}" >/dev/null 2>&1; then
    echo "${PREFIX}${n}"
  elif command -v "$n" >/dev/null 2>&1; then
    echo "$n"
  else
    echo ""; return 1
  fi
}
AR="$(pick ar)";   RANLIB="$(pick ranlib)"; NM="$(pick nm)"
LD="$(pick ld)";   STRIP="$(pick strip)"
for t in AR RANLIB NM STRIP; do
  [ -n "${!t}" ] || { echo "missing ${t,,} needed to build musl C deps" >&2; exit 1; }
done
export CC="$CROSS" AR RANLIB NM STRIP LD

# --- versions --------------------------------------------
ALSA_VER=1.2.15.3
ALSA_SHA256=7b079d614d582cade7ab8db2364e65271d0877a37df8757ac4ac0c8970be861e
ALSA_URL="https://www.alsa-project.org/files/pub/lib/alsa-lib-${ALSA_VER}.tar.bz2"

# FFmpeg: reuse android-package.json so the musl android helper ships the same
# decoder surface as the official glibc component (8.0.1 / commit 894da5c).
FFMPEG_JSON="scripts/release/android-package.json"
FFMPEG_URL="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["ffmpeg"]["url"])' "$FFMPEG_JSON")"
FFMPEG_SHA256="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["ffmpeg"]["sha256"])' "$FFMPEG_JSON")"
FFMPEG_ARCHIVE="ffmpeg-$(basename "$FFMPEG_URL" .tar.gz).tar.gz"

mkdir -p "$MUSL_DEPS/downloads" "$MUSL_DEPS/src" "$MUSL_DEPS/lib/pkgconfig"

dl() { # url sha256 out
  local url="$1" sha="$2" out="$3"
  if [ ! -f "$out" ]; then
    echo "download: $url"
    curl -fsSL --retry 3 "$url" -o "$out.part" && mv "$out.part" "$out"
  fi
  printf '%s  %s\n' "$sha" "$out" | sha256sum -c - >/dev/null \
    || { echo "checksum mismatch: $out" >&2; exit 1; }
}

stamp() {
  {
    command -v "$CROSS"; "$CROSS" -dumpmachine 2>/dev/null || true
    "$CROSS" -dM -E - </dev/null
    echo "$ALSA_VER $ALSA_SHA256"
    echo "$FFMPEG_SHA256"
  } | sha256sum | cut -d' ' -f1
}

NEED_ALSA=0; NEED_FFMPEG=0
case "${1:-all}" in
  alsa)    NEED_ALSA=1 ;;
  ffmpeg)  NEED_FFMPEG=1 ;;
  all)     NEED_ALSA=1; NEED_FFMPEG=1 ;;
  *) echo "usage: prepare-musl-deps.sh [alsa|ffmpeg|all]" >&2; exit 2 ;;
esac

# Idempotence: each component records its own stamp, so a later `alsa` (or
# `all`) run rebuilds only what changed and a partial prior run is honoured.
up_to_date() { # component
  [ -f "$MUSL_DEPS/.prepared.$1" ] && [ "$(cat "$MUSL_DEPS/.prepared.$1")" = "$(stamp)" ]
}
if [ "$NEED_ALSA" = 1 ] && up_to_date alsa; then
  echo "alsa-lib deps already prepared ($MUSL_DEPS)"; NEED_ALSA=0
fi
if [ "$NEED_FFMPEG" = 1 ] && up_to_date ffmpeg; then
  echo "FFmpeg deps already prepared ($MUSL_DEPS)"; NEED_FFMPEG=0
fi
if [ "$NEED_ALSA" = 0 ] && [ "$NEED_FFMPEG" = 0 ]; then
  echo "musl deps already prepared ($MUSL_DEPS)"
  exit 0
fi

BUILD_DIR="$MUSL_DEPS/src"

if [ "$NEED_ALSA" = 1 ]; then
  echo "==> alsa-lib $ALSA_VER (static) using $CROSS"
  A="$MUSL_DEPS/downloads/alsa-lib-${ALSA_VER}.tar.bz2"
  dl "$ALSA_URL" "$ALSA_SHA256" "$A"
  rm -rf "$BUILD_DIR/alsa"; mkdir -p "$BUILD_DIR/alsa"
  tar xf "$A" -C "$BUILD_DIR/alsa"
  ALSA_SRC="$BUILD_DIR/alsa/alsa-lib-${ALSA_VER}"
  mkdir -p "$BUILD_DIR/alsa-build"
  (
    cd "$BUILD_DIR/alsa-build"
    "$ALSA_SRC/configure" \
      --host="$TARGET" --prefix="$MUSL_DEPS" \
      --enable-static --disable-shared --disable-python --without-debug \
      --disable-dependency-tracking
    make -j"$JOBS"
    make install
  )
fi

if [ "$NEED_FFMPEG" = 1 ]; then
  echo "==> FFmpeg (static, pinned to official android commit) using $CROSS"
  F="$MUSL_DEPS/downloads/$FFMPEG_ARCHIVE"
  dl "$FFMPEG_URL" "$FFMPEG_SHA256" "$F"
  rm -rf "$BUILD_DIR/ffmpeg"; mkdir -p "$BUILD_DIR/ffmpeg"
  tar xzf "$F" -C "$BUILD_DIR/ffmpeg"
  FFMPEG_SRC="$(find "$BUILD_DIR/ffmpeg" -maxdepth 1 -type d -name 'FFmpeg-*' | head -1)"
  [ -n "$FFMPEG_SRC" ] || { echo "ffmpeg source dir not found" >&2; exit 1; }
  mkdir -p "$BUILD_DIR/ffmpeg-build"
  FFMPEG_CONFIGURE=(
    --prefix="$MUSL_DEPS" --disable-autodetect --disable-everything
    --enable-avcodec --enable-avutil --enable-avformat --enable-swscale
    --disable-avdevice --disable-avfilter --disable-swresample
    --enable-decoder=h264 --enable-parser=h264
    --enable-static --disable-shared --enable-pic
    --disable-programs --disable-doc --disable-network
    --disable-gpl --disable-nonfree --disable-x86asm
    --arch=x86_64 --target-os=linux
    --cc="$CROSS" --ranlib="$RANLIB" --ar="$AR" --nm="$NM" --strip="$STRIP"
  )
  # Native musl hosts compile in-host; cross (glibc host) needs the flag.
  if [ "$NATIVE_MUSL" = 0 ]; then
    FFMPEG_CONFIGURE+=(--enable-cross-compile)
  fi
  (
    cd "$BUILD_DIR/ffmpeg-build"
    "$FFMPEG_SRC/configure" "${FFMPEG_CONFIGURE[@]}"
    make -j"$JOBS"
    make install
  )
fi

# pkg-config files land in $MUSL_DEPS/lib/pkgconfig (configured prefix).
# Double-check the two the Rust crates need.
[ -f "$MUSL_DEPS/lib/pkgconfig/alsa.pc" ] || { [ "$NEED_ALSA" = 1 ] && { echo "alsa.pc missing" >&2; exit 1; }; }
[ -f "$MUSL_DEPS/lib/pkgconfig/libavcodec.pc" ] || { [ "$NEED_FFMPEG" = 1 ] && { echo "libavcodec.pc missing" >&2; exit 1; }; }

# Every component built in this run gets a fresh stamp; stale collective stamp
# from the previous layout is removed so `all` re-derives per-component state.
[ "$NEED_ALSA" = 1 ]   && stamp > "$MUSL_DEPS/.prepared.alsa"
[ "$NEED_FFMPEG" = 1 ] && stamp > "$MUSL_DEPS/.prepared.ffmpeg"
rm -f "$MUSL_DEPS/.prepared"
echo "musl deps prepared at $MUSL_DEPS"