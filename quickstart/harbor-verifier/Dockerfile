# Separate clean-room Harbor verifier image for NES Eval v2.1.
#
# Contains ONLY:
#   - Rust toolchain with wasm32-unknown-unknown target (readable by `nobody` for Phase A offline builds)
#   - Hardened v2.1 `grader` binary (`/opt/nes-eval/bin/grader`, root-0700)
#   - Public/commercial-safe test corpus (`/opt/nes-eval/corpus`, root-0700)
#   - Reference WASM binary (`/opt/nes-eval/reference/nes-ref.wasm`, root-0700)
#   - Bundled `/tests/test.sh` (root-0700) implementing two-phase privilege-dropped verification:
#       Phase A (PRODUCE): `nobody` (65534:65534) compiles untrusted Rust source offline with zero
#                          read access to `/opt/nes-eval` or `/tests`.
#       Phase B (GRADE):   `root` grades the produced `.wasm` with zero untrusted native code in scope.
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
        ca-certificates python3 ffmpeg util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown \
    && chmod -R a+rX /usr/local/cargo /usr/local/rustup

RUN mkdir -p /opt/nes-eval/bin /opt/nes-eval/reference /task /tests
COPY --from=grader-builder /build/target/release/grader /opt/nes-eval/bin/grader
COPY reference/nes-ref.wasm /opt/nes-eval/reference/nes-ref.wasm
COPY corpus/ /opt/nes-eval/corpus/
COPY harbor/nes-eval/tests/ /tests/

# Lock down all verifier secrets & grader artifacts so Phase A (`nobody`) has ZERO access.
RUN chown -R root:root /opt/nes-eval /tests \
    && chmod 700 /opt/nes-eval /opt/nes-eval/bin /opt/nes-eval/reference /opt/nes-eval/corpus /tests \
    && chmod 700 /opt/nes-eval/bin/grader /tests/test.sh \
    && chmod 600 /opt/nes-eval/reference/nes-ref.wasm

WORKDIR /task
CMD ["sleep", "infinity"]
