# Build fully-static musl helper components on Alpine, so the kernels of
# NixOS (and any other system without /lib64) can execve them directly:
#   - rustup + musl target std
#   - musl cross gcc (alpine ships it as $TARGET-gcc; wrapper $TARGET-cc)
#   - libclang for bindgen (ffmpeg-sys-next, aws-lc-sys)
#   - static alsa-lib (rdp) + static FFmpeg (android), installed under
#     /opt/musl-deps and consumed by scripts/compat/linux-musl/build.sh
#
# Use: docker build --build-arg RUST_VERSION=1.99.1 -t native-musl \
#        scripts/compat/linux-musl
#      docker run --rm -e COMPONENT -e HOST_VERSION \
#        -v "$GITHUB_WORKSPACE:/src" -w /src/native native-musl \
#        bash scripts/compat/linux-musl/build.sh
FROM alpine:3.20

ARG DEBIAN_FRONTEND=noninteractive
# Must match native/rust-toolchain.toml, or rustup will silently reinstall.
ARG RUST_VERSION=1.99.1

RUN apk add --no-cache \
      build-base curl git python3 py3-pip pkgconf \
      musl-dev linux-headers \
      # bindgen
      clang libclang-dev llvm \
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
    TARGET=x86_64-unknown-linux-musl \
    CCC=${TARGET}-cc
COPY scripts/compat/linux-musl/prepare-musl-deps.sh /tmp/prepare-musl-deps.sh
RUN chmod +x /tmp/prepare-musl-deps.sh \
    && /tmp/prepare-musl-deps.sh all \
    && rm /tmp/prepare-musl-deps.sh

# Bound to one directory of trusted code.
WORKDIR /src
CMD ["bash", "scripts/compat/linux-musl/build.sh"]