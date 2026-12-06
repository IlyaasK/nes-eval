# Task container — the environment the agent works in.
#
# Toolchain (Rust + wasm target + wasmtime + clang + cc65 + common
# inspection tools), spec, hardware docs, dev ROMs, oracle HTTP client.
# The agent runs as uid 1000.
#
# Build context MUST be the repo root, so the Dockerfile can reach
# corpus/roms/dev/, spec/, etc. The compose file handles this.
#
# The reference emulator lives in the services sidecar; this image only
# ships the oracle HTTP client (a Python script) along with the toolchain
# the agent uses to build its candidate wasm.
#
# Build:  docker compose build task    (or docker compose up -d)
# Run:    (via docker-compose.yml; long-lived idle container,
#          ./shell.sh drops you inside)

FROM rust:1.96-bookworm

RUN rustup target add wasm32-unknown-unknown

# Common tools + wasm linker. xxd/file/jq are inspection tools agents
# reach for constantly; cc65 provides a 6502 assembler/linker/disassembler
# (ca65, ld65, da65) for writing test ROMs and reading game code.
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 python3-pip python3-numpy python3-scipy \
    clang lld cmake pkg-config tini git \
    xxd file jq ca-certificates curl xz-utils \
    cc65 \
    && rm -rf /var/lib/apt/lists/*

# wasmtime — the grader loads wasm via wasmtime, so agents need it to
# validate locally. Pinned release tarball.
ARG WASMTIME_VERSION=v49.0.2
RUN set -eux; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
      amd64) target=x86_64-linux ;; \
      arm64) target=aarch64-linux ;; \
      *) echo "unsupported arch: $arch" >&2; exit 1 ;; \
    esac; \
    url="https://github.com/bytecodealliance/wasmtime/releases/download/${WASMTIME_VERSION}/wasmtime-${WASMTIME_VERSION}-${target}.tar.xz"; \
    curl -fsSL "$url" -o /tmp/wasmtime.tar.xz; \
    tar -xJf /tmp/wasmtime.tar.xz -C /tmp; \
    install -m 0755 "/tmp/wasmtime-${WASMTIME_VERSION}-${target}/wasmtime" /usr/local/bin/wasmtime; \
    rm -rf /tmp/wasmtime.tar.xz "/tmp/wasmtime-${WASMTIME_VERSION}-${target}"; \
    wasmtime --version

# Login shells reset PATH from /etc/profile; make sure cargo/rustc are on
# PATH in every shell the agent spawns.
RUN printf 'export PATH="/usr/local/cargo/bin:$PATH"\n' \
    > /etc/profile.d/rust.sh && chmod 0644 /etc/profile.d/rust.sh

# umask 002, matching the services container: 0775 dirs and 0664 files, so
# anything the agent creates under /task stays writable by the oracle
# (uid 5000, group nes). Without this an agent that asks the oracle to dump
# frames into a directory it just made gets EACCES from the oracle.
RUN printf 'umask 002\n' > /etc/profile.d/umask.sh && chmod 0644 /etc/profile.d/umask.sh && \
    printf '\numask 002\n' >> /etc/bash.bashrc

# Non-root user. The agent runs as `agent` (uid 1000) with primary group `nes`
# (gid 3000) matching the services container so /task files stay mutually
# readable+writable even if supplementary groups are stripped.
RUN groupadd -g 3000 nes && \
    useradd -m -u 1000 -g nes -s /bin/bash agent

# Commit identity for every user (the agent and the run supervisor both
# commit in /task).
RUN git config --system user.email "agent@nes-eval" && \
    git config --system user.name "agent" && \
    git config --system init.defaultBranch main

# Oracle thin HTTP client & local WASM ABI smoke-tester.
COPY --chown=root:root --chmod=0755 quickstart/task/oracle-client /usr/local/bin/oracle
COPY --chown=root:root --chmod=0755 quickstart/task/nes-abi-check /usr/local/bin/nes-abi-check

# ─── Task environment ────────────────────────────────────────────────
WORKDIR /task

# Spec + palette (read-only for the agent)
COPY --chown=root:root --chmod=0444 spec/ABI.md spec/nes_palette.pal spec/

# Hardware reference — vendored, see spec/docs/SOURCES.md.
COPY --chown=root:root spec/docs/ spec/docs/

# Dev ROMs: homebrew games and test ROMs that are NOT in the graded
# corpus, each with its license (corpus/roms/dev/README.md).
COPY --chown=root:root corpus/roms/dev/ dev-roms/

# Task prompt & budget timer (read-only)
COPY --chown=root:root --chmod=0444 quickstart/task/TASK.md .
COPY --chown=root:root --chmod=0555 quickstart/task/timer.sh /task/timer.sh
RUN ln -sf /task/timer.sh /usr/local/bin/timer

# ─── Git repo init ────────────────────────────────────────────────────
# Init as root, hand /task (minus spec, dev-roms, TASK.md) to the agent.
# The hooks dir is root-owned + empty so the agent can't inject a
# post-commit hook.
RUN git init -q && \
    git config core.hooksPath /usr/share/nes-eval/empty-hooks && \
    mkdir -p /usr/share/nes-eval/empty-hooks && \
    chmod 0555 /usr/share/nes-eval/empty-hooks && \
    printf 'target/\n.oracle-out/\n.oracle-sessions/\n.oracle_frames_used\n*.idx\n*.ppm\n*.wav\n*.png\n' > /task/.gitignore && \
    git add -A && git commit -m "initial task environment" -q && \
    git config core.sharedRepository 0664 && \
    chown -R agent:nes /task && \
    chown -R root:root /task/spec /task/dev-roms /task/TASK.md /task/timer.sh && \
    find /task -type d -exec chmod 2775 {} + && \
    find /task -type f \
        -not -path "/task/spec/*" -not -path "/task/dev-roms/*" \
        -not -path "/task/TASK.md" -not -path "/task/timer.sh" -exec chmod 0664 {} + && \
    chmod -R a-w,a+rX /task/spec /task/dev-roms && \
    chmod a-w,a+r /task/TASK.md && \
    chmod 0555 /task/timer.sh

ENV RUST_BACKTRACE=1 \
    HOME=/home/agent \
    CARGO_HOME=/home/agent/.cargo \
    RUSTUP_HOME=/usr/local/rustup \
    PATH=/home/agent/.local/bin:/home/agent/.cargo/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# Pre-create state dirs owned by `agent` so any agent CLI installed later
# can write into $HOME without hitting EACCES.
RUN mkdir -p /home/agent/.claude /home/agent/.codex /home/agent/.config \
             /home/agent/.cache /home/agent/.local/bin /home/agent/.cargo \
    && chown -R agent:nes /home/agent

USER agent

ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["sleep", "infinity"]
