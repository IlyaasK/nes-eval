# Separate clean-room Harbor verifier image for NES Eval v2.1.
#
# Contains ONLY:
#   - Rust toolchain with wasm32-unknown-unknown target (for offline clean rebuilds)
#   - Hardened v2.1 `grader` binary (`/opt/nes-eval/bin/grader`)
#   - Public/commercial-safe test corpus (`/opt/nes-eval/corpus`)
#   - Reference WASM binary (`/opt/nes-eval/reference/nes-ref.wasm`)
#
# NEVER visible to the agent container (`nes-eval-task:latest`).
# Build from the nes-eval repo root:
#   docker build -f quickstart/harbor-verifier/Dockerfile -t nes-eval-harbor-verifier:latest .

FROM rust:1.96-bookworm AS grader-builder

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY harness/ harness/
COPY spec/nes_palette.pal spec/
RUN sed -i 's#^members = .*#members = ["harness/lockstep", "harness/grader"]#; /^rustynes-core/d' Cargo.toml
RUN cargo build --release -p grader && strip target/release/grader

FROM rust:1.96-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates python3 ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown

RUN mkdir -p /opt/nes-eval/bin /opt/nes-eval/reference /task
COPY --from=grader-builder /build/target/release/grader /opt/nes-eval/bin/grader
COPY reference/nes-ref.wasm /opt/nes-eval/reference/nes-ref.wasm
COPY corpus/ /opt/nes-eval/corpus/
COPY harbor/nes-eval/tests/ /tests/
RUN chmod +x /tests/test.sh

WORKDIR /task
CMD ["sleep", "infinity"]
