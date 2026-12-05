# neolab-media-engine (Rust): live media origin engine. One image for transcode.encoder none, cpu and gpu.
# Build:  docker build -t neolab-media-engine .
# Run:    docker run --network host -v /path/to/config-dir:/etc/neolab-media-engine:ro neolab-media-engine
#         (config-dir holds config.json; mount the directory so SIGHUP sees replaced files; see docs/operations.md §13)
# GPU:    add --gpus all (NVIDIA Container Toolkit on the host).

# Keep RUST_IMAGE in step with the channel in rust-toolchain.toml.
ARG RUST_IMAGE=rust:1.98.1-trixie
ARG RUNTIME_IMAGE=debian:trixie-slim

FROM ${RUST_IMAGE} AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY tests/vectors/nodeerr.json tests/vectors/status_codes.json ./tests/vectors/
RUN cargo build --release --locked

FROM ${RUNTIME_IMAGE}
# Debian 13 (trixie) ships FFmpeg 7.1 with libx264, h264_nvenc, the *_cuvid decoders and scale_cuda.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg \
 && rm -rf /var/lib/apt/lists/*
RUN useradd --uid 1000 --no-create-home --shell /usr/sbin/nologin engine
WORKDIR /app
COPY --from=build /build/target/release/neolab-media-engine ./neolab-media-engine
# D13: the GPU start check compiles FFmpeg's CUDA filter once (about 7 s) and caches it here; world-writable so any uid can write it.
# With a read-only root filesystem mount a writable volume at /var/cache/cuda.
RUN mkdir -p /var/cache/cuda && chmod 1777 /var/cache/cuda
ENV CUDA_CACHE_PATH=/var/cache/cuda
USER engine
# With --gpus, the container runtime then mounts the NVENC/NVDEC libraries; without a GPU the variable is ignored.
ENV NVIDIA_DRIVER_CAPABILITIES=compute,utility,video
EXPOSE 1935 8080 8090 9464
# The engine is PID 1 (exec form, no init): src/engine.rs handles SIGTERM, SIGINT and SIGHUP.
ENTRYPOINT ["/app/neolab-media-engine"]
CMD ["--config", "/etc/neolab-media-engine/config.json"]
