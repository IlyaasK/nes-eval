#!/usr/bin/env bash
# Harbor oracle solution for NES Eval v2.1:
# Builds the clean, MIT-licensed from-scratch baseline emulator (`candidates/nes-core`)
# into `/task/target/wasm32-unknown-unknown/release/nes_emu.wasm` (~0.86+ v2 overall).
# Never uses the GPL reference emulator (RustyNES) as a solution.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
NES_CORE_SRC="${NES_CORE_SRC:-$SCRIPT_DIR/nes-core}"
if [ ! -d "$NES_CORE_SRC" ] && [ -d "/opt/nes-eval/candidates/nes-core" ]; then
  NES_CORE_SRC="/opt/nes-eval/candidates/nes-core"
fi
TASK_DIR="${NES_TASK_DIR:-/task}"

if [ ! -d "$NES_CORE_SRC" ]; then
  echo "error: MIT baseline source not mounted at $NES_CORE_SRC" >&2
  exit 1
fi

cd "$TASK_DIR"
rm -rf src Cargo.toml Cargo.lock
cp -a "$NES_CORE_SRC/Cargo.toml" "$TASK_DIR/Cargo.toml"
[ -f "$NES_CORE_SRC/Cargo.lock" ] && cp -a "$NES_CORE_SRC/Cargo.lock" "$TASK_DIR/Cargo.lock"
cp -a "$NES_CORE_SRC/src" "$TASK_DIR/src"

# Normalize package name to `nes_emu` per TASK.md contract
python3 - <<'PY'
import pathlib, re
p = pathlib.Path("Cargo.toml")
txt = p.read_text(encoding="utf-8")
txt = re.sub(r'^name\s*=\s*"[^"]+"', 'name = "nes_emu"', txt, count=1, flags=re.MULTILINE)
p.write_text(txt, encoding="utf-8")
PY

unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
rm -rf .cargo
cargo build --release --lib --target wasm32-unknown-unknown
ls -lh target/wasm32-unknown-unknown/release/nes_emu.wasm
