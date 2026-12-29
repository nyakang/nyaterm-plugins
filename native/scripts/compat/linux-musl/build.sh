#!/usr/bin/env bash
# Build fully-static musl helpers for NixOS and other systems without /lib64.
#
# The three musl-capable components (vnc, rdp, android) are built as static-pie
# binaries with no NEEDED entries, no PT_INTERP and no GLIBC version references,
# so the kernel can execve them on stock NixOS without nix-ld. SPICE is excluded
# on purpose: it bundles dlopened glibc libraries (see NIXOS_NATIVE_PLAN.md).
#
# Packaging note: vnc/rdp get a full `components.py package` (their component
# zip is only the static helper + LICENSE). android is build-verified here but
# NOT packaged: its component also bundles a glibc-dynamic adb and dynamic
# ffmpeg .so (see NIXOS_NATIVE_PLAN.md §3 item 4b), which would not be static.
#
# The build is intentionally hermetic and cannot be driven by `components.py
# package` yet: validate_manifest / verify_binaries still whitelist only the
# glibc/windows/macos runtimes (that is Phase 1 items 1-3 in the plan). Until
# those land, this script builds the helper binary and statically verifies it;
# the signed-component packaging step below is where `components.py package`
# integration will hook in once the runtime whitelist gains musl.
set -euo pipefail
# Absolute directory of this script; safe to reuse after `cd` above.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR/../../.."

COMPONENT="${COMPONENT:?COMPONENT is required (vnc|rdp|android)}"
case "$COMPONENT" in
  vnc|rdp|android) ;;
  *) echo "musl components: vnc|rdp|android (spice/x11/browser excluded)" >&2; exit 1 ;;
esac

# ---------------------------------------------------------------------------
# 1. Toolchain. The Dockerfile (scripts/compat/linux-musl/Dockerfile) prepares
#    rustup + musl std, musl-cross gcc, pkg-config and the static C deps. For a
#    bare host, follow the "Local build flow" section of NIXOS_NATIVE_PLAN.md.
# ---------------------------------------------------------------------------
export RUSTUP_HOME="${RUSTUP_HOME:-/opt/rustup}"
export CARGO_HOME="${CARGO_HOME:-/opt/cargo}"
# In the container the toolchain lives in /opt/cargo; on a bare host the user
# points $PATH (or RUSTUP_HOME/CARGO_HOME) at their own rustup.
if ! command -v rustc >/dev/null 2>&1 && [ -x /opt/cargo/bin/rustc ]; then
  export PATH="/opt/cargo/bin:$PATH"
fi
command -v rustc >/dev/null 2>&1 || { echo "rustc not found (rustup toolchain)" >&2; exit 1; }
if ! rustup target list --installed 2>/dev/null | grep -qx x86_64-unknown-linux-musl; then
  echo "installing musl target (rustup target add x86_64-unknown-linux-musl)"
  rustup target add x86_64-unknown-linux-musl
fi
rustup target list --installed | grep -qx x86_64-unknown-linux-musl \
  || { echo "musl rust std is not installed" >&2; exit 1; }
TARGET=x86_64-unknown-linux-musl
# Musl compiler: prefer a cross gcc ($TARGET-cc), fall back to a musl-native cc
# (Alpine). Same selection as prepare-musl-deps.sh.
CROSS=""
if command -v "$TARGET-cc" >/dev/null 2>&1; then
  CROSS="$TARGET-cc"
elif command -v cc >/dev/null 2>&1 && cc -dumpmachine 2>/dev/null | grep -q musl; then
  CROSS=cc
fi
[ -n "$CROSS" ] || { echo "no musl compiler (wanted $TARGET-cc or musl-native cc)" >&2; exit 1; }
command -v pkg-config >/dev/null || { echo "pkg-config not found" >&2; exit 1; }
export CC_x86_64_unknown_linux_musl="$CROSS"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$CROSS"
export PKG_CONFIG_ALLOW_CROSS=1
# IronRDP's dual-tls profile uses native-tls on Linux. Select the static
# OpenSSL archives supplied by the musl image so the helper has no glibc or
# shared-library runtime dependency.
export OPENSSL_STATIC="${OPENSSL_STATIC:-1}"
export PKG_CONFIG_ALL_STATIC="${PKG_CONFIG_ALL_STATIC:-1}"

# rdp needs a static libasound; android needs a static ffmpeg. Both are
# prebuilt and installed under $MUSL_DEPS (default /opt/musl-deps, matching the
# Dockerfile). If they are absent, prepare-musl-deps.sh builds them from source
# (hermetic; requires only the cross gcc already checked above).
MUSL_DEPS="${MUSL_DEPS:-/opt/musl-deps}"
export PKG_CONFIG_PATH="$MUSL_DEPS/lib/pkgconfig"
export RUSTFLAGS="-L $MUSL_DEPS/lib"
case "$COMPONENT" in
  rdp)
    if [ -f "$MUSL_DEPS/lib/pkgconfig/alsa.pc" ]; then
      : # alsa static present
    else
      echo "==> preparing static alsa-lib (rdp)"
      "$SCRIPT_DIR/prepare-musl-deps.sh" alsa
    fi ;;
  android)
    if [ -f "$MUSL_DEPS/lib/pkgconfig/libavcodec.pc" ]; then
      : # ffmpeg static present
    else
      echo "==> preparing static FFmpeg (android)"
      "$SCRIPT_DIR/prepare-musl-deps.sh" ffmpeg
    fi ;;
esac

# bindgen (ffmpeg-sys-next, aws-lc-sys) needs libclang at build time.
LIBCLANG_PATH="${LIBCLANG_PATH:-}"
if [ -z "$LIBCLANG_PATH" ]; then
  for cand in /usr/lib /usr/lib64 "$(dirname "$(command -v clang 2>/dev/null || true)")"; do
    if [ -n "$cand" ] && find "$cand" -maxdepth 3 -name 'libclang.so*' 2>/dev/null | grep -q .; then
      LIBCLANG_PATH="$cand"; break
    fi
  done
fi
[ -n "$LIBCLANG_PATH" ] && export LIBCLANG_PATH

# Download size is a user-facing cost: shrink the static helpers without
# touching the official per-target release profile. These environment mirrors
# of a [profile.release] keep the official glibc/windows/macos builds unchanged.
export CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-fat}"
export CARGO_PROFILE_RELEASE_OPT_LEVEL="${CARGO_PROFILE_RELEASE_OPT_LEVEL:-s}"
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
export CARGO_PROFILE_RELEASE_STRIP=symbols

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/musl}"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-$(nproc 2>/dev/null || echo 4)}"

# ---------------------------------------------------------------------------
# 2. Build. Dependencies are already provided by the image / local flow: vnc
#    has none, rdp links static alsa, android links static ffmpeg.
# ---------------------------------------------------------------------------
cargo build --locked --release --target "$TARGET" -p "nyaterm-$COMPONENT-helper"

HELPER="$CARGO_TARGET_DIR/$TARGET/release/nyaterm-$COMPONENT-helper"
test -f "$HELPER"
echo "built: $HELPER ($(du -h "$HELPER" | cut -f1))"

# ---------------------------------------------------------------------------
# 3. Static verification: no dynamic deps, no interpreter, no glibc ABI refs.
# ---------------------------------------------------------------------------
if command -v readelf >/dev/null; then
  needed="$(readelf -dW "$HELPER" 2>/dev/null | grep -c 'NEEDED' || true)"
  interp="$(readelf -lW "$HELPER" 2>/dev/null | grep -c 'Requesting' || true)"
  glibc="$(readelf --version-info "$HELPER" 2>/dev/null | grep -c 'GLIBC_' || true)"
  echo "static check: NEEDED=$needed INTERP=$interp GLIBCrefs=$glibc (want 0 0 0)"
  test "$needed" = 0 && test "$interp" = 0 && test "$glibc" = 0 \
    || { echo "helper is not fully static" >&2; exit 1; }
else
  echo "warning: readelf not found; skip static verification" >&2
fi

# ---------------------------------------------------------------------------
# 4. Package via components.py (now that PLATFORMS/verify_binaries accept
#    musl). The signed-component packaging step gates the platform matrix, so
#    packaging here is what CI uploads. android is excluded until its bundled
#    adb/ffmpeg are also static (see NIXOS_NATIVE_PLAN.md §3, item 4b).
# ---------------------------------------------------------------------------
if [ "$COMPONENT" != "android" ]; then
  ARCHIVE="${ARCHIVE:-"dist/$COMPONENT-$TARGET-musl.zip"}"
  mkdir -p dist
  python3 scripts/release/components.py package \
    --component "$COMPONENT" --target "$TARGET" --runtime musl \
    --host-version "${HOST_VERSION:->=2.0.8, <3}" --archive "$ARCHIVE"
  echo "packaged: $ARCHIVE ($(du -h "$ARCHIVE" | cut -f1))"
fi
echo "override hint: NYATERM_$(echo "$COMPONENT" | tr a-z A-Z)_HELPER=\"$HELPER\""
