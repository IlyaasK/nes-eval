#!/usr/bin/env bash
# Harbor verifier for NES Eval v2.1.
# Mounted ONLY at verification time (never visible to the agent).
# 1. Sanitizes environment (PATH, LD_PRELOAD, RUSTFLAGS, PYTHONPATH).
# 2. Copies /task into an isolated scratch dir, strips any `.cargo/` config,
#    and builds `nes_emu.wasm` cleanly offline.
# 3. Runs the hardened `grader` with `--deterministic-fuel` (and `--commercial-only`
#    by default for commercial Harbor / Abundant Labs compliance; override via
#    NES_COMMERCIAL_ONLY=0 for full 85-testcase academic runs).
# 4. Enforces strict NOP = 0.0 rule and writes:
#    - /logs/verifier/reward.txt  (scalar reward in [0.0, 1.0])
#    - /logs/verifier/reward.json (section & efficiency breakdown)
set -euo pipefail

unset LD_PRELOAD LD_LIBRARY_PATH PYTHONPATH PYTHONSTARTUP BASH_ENV ENV RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
export PATH="/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

LOG_DIR="${NES_VERIFIER_LOG_DIR:-/logs/verifier}"
mkdir -p "$LOG_DIR"

TASK_DIR="${NES_TASK_DIR:-/task}"
GRADER_BIN="${NES_GRADER_BIN:-/opt/nes-eval/bin/grader}"
CORPUS_DIR="${NES_CORPUS_DIR:-/opt/nes-eval/corpus}"
REF_WASM="${NES_REF_WASM:-/opt/nes-eval/reference/nes-ref.wasm}"
COMMERCIAL_ONLY="${NES_COMMERCIAL_ONLY:-1}"
STRICT_UNSEEN="${NES_STRICT_UNSEEN:-1}"

WORK_DIR="$(mktemp -d /tmp/harbor-nes-grade.XXXXXX)"
trap 'rm -rf "$WORK_DIR"' EXIT

SRC_COPY="$WORK_DIR/src"
TARGET_DIR="$WORK_DIR/target"
OUT_DIR="$WORK_DIR/out"
mkdir -p "$SRC_COPY" "$TARGET_DIR" "$OUT_DIR"

# Copy clean source snapshot (reject symlinks pointing outside /task; strip .cargo/)
python3 - "$TASK_DIR" "$SRC_COPY" <<'PY'
import os, pathlib, shutil, sys
src_root = pathlib.Path(sys.argv[1]).resolve()
dst_root = pathlib.Path(sys.argv[2])
for name in ("Cargo.toml", "Cargo.lock", "src"):
    p = src_root / name
    if not p.exists():
        continue
    if p.is_symlink():
        raise SystemExit(f"disallowed symlink at root: {name}")
    if p.is_dir():
        for root, dirs, files in os.walk(p, followlinks=False):
            rel = pathlib.Path(root).relative_to(src_root)
            (dst_root / rel).mkdir(parents=True, exist_ok=True)
            for fn in files:
                fp = pathlib.Path(root) / fn
                if fp.is_symlink():
                    raise SystemExit(f"disallowed symlink in submission: {rel / fn}")
                shutil.copy2(fp, dst_root / rel / fn)
    else:
        shutil.copy2(p, dst_root / name)
PY

BUILD_RC=0
(
  cd "$SRC_COPY"
  CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --lib --target wasm32-unknown-unknown --offline
) >"$LOG_DIR/build.log" 2>&1 || BUILD_RC=$?

WASM="$TARGET_DIR/wasm32-unknown-unknown/release/nes_emu.wasm"
GRADE_RC=0
if [ "$BUILD_RC" -eq 0 ] && [ -f "$WASM" ]; then
  EXTRA_ARGS=(--deterministic-fuel --no-artifacts)
  if [ "$COMMERCIAL_ONLY" = "1" ]; then
    EXTRA_ARGS+=(--commercial-only)
  fi
  if [ "$STRICT_UNSEEN" = "1" ]; then
    EXTRA_ARGS+=(--strict-unseen)
  fi
  if [ -x "$GRADER_BIN" ] && [ -d "$CORPUS_DIR" ] && [ -f "$REF_WASM" ]; then
    "$GRADER_BIN" --reference "$REF_WASM" "${EXTRA_ARGS[@]}" "$WASM" "$CORPUS_DIR" "$OUT_DIR" >"$LOG_DIR/grader.log" 2>&1 || GRADE_RC=$?
  else
    echo "error: grader binary/corpus/reference not mounted at /opt/nes-eval" >"$LOG_DIR/grader.log"
    GRADE_RC=2
  fi
else
  GRADE_RC="${BUILD_RC:-1}"
fi

python3 - "$OUT_DIR/summary.json" "$LOG_DIR" "$BUILD_RC" "$GRADE_RC" <<'PY'
import json, pathlib, sys
summary_p = pathlib.Path(sys.argv[1])
log_dir = pathlib.Path(sys.argv[2])
build_rc = int(sys.argv[3])
grade_rc = int(sys.argv[4])

reward = 0.0
numeric_rewards = {
    "reward": 0.0,
    "overall": 0.0,
    "valid": 0,
}
details = {
    "status": "invalid",
    "build_rc": build_rc,
    "grade_rc": grade_rc,
    "overall": 0.0,
    "reward": 0.0,
    "sections": {},
}

if summary_p.is_file():
    s = json.loads(summary_p.read_text(encoding="utf-8"))
    overall = float(s.get("overall") or 0.0)
    err = s.get("error")
    # Strict NOP = 0.0 rule: an unmodified/blank stub scoring <= 0.01 yields 0.0 reward
    valid = (build_rc == 0) and (grade_rc == 0) and (not err) and (overall > 0.01)
    reward = round(max(0.0, min(1.0, overall)), 6) if valid else 0.0
    numeric_rewards = {
        "reward": reward,
        "overall": round(overall, 6),
        "valid": 1 if valid else 0,
    }
    for sec_name, sec_obj in sorted((s.get("sections") or {}).items()):
        if isinstance(sec_obj, dict) and isinstance(sec_obj.get("score"), (int, float)):
            numeric_rewards[f"section_{sec_name}"] = round(float(sec_obj["score"]), 6)
    details.update({
        "status": "valid" if valid else "invalid",
        "overall": round(overall, 6),
        "reward": reward,
        "sections": s.get("sections") or {},
        "candidate_sha256": s.get("candidate_sha256"),
        "error": err,
    })
    (log_dir / "summary.json").write_text(json.dumps(s, indent=2) + "\n", encoding="utf-8")

(log_dir / "reward.txt").write_text(f"{reward:.6f}\n", encoding="utf-8")
(log_dir / "reward.json").write_text(json.dumps(numeric_rewards, indent=2) + "\n", encoding="utf-8")
(log_dir / "details.json").write_text(json.dumps(details, indent=2) + "\n", encoding="utf-8")
print(json.dumps(details, indent=2))
PY
