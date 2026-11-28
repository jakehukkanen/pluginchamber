# syntax=docker/dockerfile:1
# Ubuntu 22.04 ships Mesa llvmpipe with GLX_FRAMEBUFFER_SRGB_CAPABLE_ARB=1 FBConfigs under Xvfb
# (required by baseview/nih-plug plugins; Ubuntu 24.04's Mesa 25.2.8 omits sRGB FBConfigs on Xvfb)
# and matches GitHub Actions ubuntu-22.04 CI.
FROM ubuntu:22.04

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH \
    LIBGL_ALWAYS_SOFTWARE=1 \
    GALLIUM_DRIVER=llvmpipe \
    PLUGINCHAMBER_SCREEN_GEOMETRY=3840x2160x24

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    clang \
    cmake \
    curl \
    git \
    pkg-config \
    python3 \
    xvfb \
    x11-utils \
    xauth \
    xdotool \
    libgl1 \
    libgl1-mesa-dev \
    libgl1-mesa-dri \
    libglx-mesa0 \
    libglu1-mesa \
    libegl1 \
    libjack-jackd2-dev \
    libwayland-dev \
    libx11-dev \
    libx11-xcb-dev \
    libxcb1-dev \
    libxcb-dri2-0-dev \
    libxcb-glx0-dev \
    libxcb-icccm4-dev \
    libxcb-keysyms1-dev \
    libxcb-randr0-dev \
    libxcb-shape0-dev \
    libxcb-util-dev \
    libxcb-xfixes0-dev \
    libxcursor-dev \
    libxext-dev \
    libxi-dev \
    libxinerama-dev \
    libxrandr-dev \
    libxrender-dev \
    libxtst-dev \
    libxkbcommon-dev \
    libxkbcommon-x11-dev \
    libasound2-dev \
    libfontconfig1-dev \
    libfreetype6-dev \
    && rm -rf /var/lib/apt/lists/*

# Install stable Rust toolchain with rustfmt and clippy
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain stable -c rustfmt -c clippy \
    && rustc --version && cargo --version

WORKDIR /workspace

COPY docker/entrypoint.sh /usr/local/bin/pluginchamber-entrypoint.sh
RUN chmod +x /usr/local/bin/pluginchamber-entrypoint.sh

ENTRYPOINT ["/usr/local/bin/pluginchamber-entrypoint.sh"]
CMD ["bash"]
