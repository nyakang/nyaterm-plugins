# Build fully-static musl helper components on Alpine, so the kernels of
# NixOS (and any other system without /lib64) can execve them directly:
#   - rustup + musl target std
#   - native Alpine musl gcc
#   - libclang for bindgen (ffmpeg-sys-next, aws-lc-sys)
#   - static alsa-lib (rdp) + static FFmpeg (android), installed under
#     /opt/musl-deps and consumed by scripts/compat/linux-musl/build.sh
#
# Use: docker build --build-arg RUST_VERSION=1.99.1 -t native-musl \
#        -f scripts/compat/linux-musl/Dockerfile .
#      docker run --rm -e COMPONENT -e HOST_VERSION \
#        -v "$GITHUB_WORKSPACE:/src" -w /src/native native-musl \
#        bash scripts/compat/linux-musl/build.sh
FROM alpine:3.20

# Must match native/rust-toolchain.toml, or rustup will silently reinstall.
ARG RUST_VERSION=1.99.1

RUN apk add --no-cache \
      bash build-base curl git python3 py3-pip pkgconf \
      openssl-dev openssl-libs-static \
      musl-dev linux-headers \
      # bindgen
      clang18 clang18-libclang llvm18 \
      # C tooling for prepared static deps
      autoconf automake libtool make nasm perl bison flex \
      # ffmpeg build tools
      xxd coreutils file

# --- Rust toolchain (musl target) ----------------------------------------
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
ENV PATH=/opt/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs -o /tmp/rustup.sh \
    && sh /tmp/rustup.sh -y --no-modify-path --profile minimal \
       --default-toolchain "$RUST_VERSION" \
    && rustup target add x86_64-unknown-linux-musl \
    && rm /tmp/rustup.sh

# --- Static C deps for the musl helpers ----------------------------------
# - rdp: alsa-lib (sound)
# - android: FFmpeg (H.264 decode, same commit as the official glibc package)
# Both are configured static and installed under /opt/musl-deps, which
# build.sh references via PKG_CONFIG_PATH / RUSTFLAGS.
ENV MUSL_DEPS=/opt/musl-deps \
    LIBCLANG_PATH=/usr/lib/llvm18/lib \
    TARGET=x86_64-unknown-linux-musl
# The preparation script resolves its native root from its own location and
# reads the pinned FFmpeg source from the Android package manifest.
COPY scripts/compat/linux-musl/prepare-musl-deps.sh /opt/native/scripts/compat/linux-musl/prepare-musl-deps.sh
COPY scripts/release/android-package.json /opt/native/scripts/release/android-package.json
RUN bash /opt/native/scripts/compat/linux-musl/prepare-musl-deps.sh all \
    && rm -rf /opt/native

# Bound to one directory of trusted code.
RUN git config --system --add safe.directory /src
WORKDIR /src
CMD ["bash", "scripts/compat/linux-musl/build.sh"]
