# Harbor-compatible environment image for NES Eval v2.1.
# Prerequisite: build the clean-room task image via `cd quickstart && docker compose build task`.
# No private held-out ROMs, reference caches, or reference emulator binaries are included.
ARG NES_EVAL_TASK_IMAGE=nes-eval-task:latest
FROM ${NES_EVAL_TASK_IMAGE}

WORKDIR /task
USER agent
