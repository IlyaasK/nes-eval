#!/usr/bin/env bash
# SHA-256 cached calibration & EvalGen alignment runner for NES Eval v2.1.
# Skips in <0.1s when grader binary + corpus + candidates match `.calibrate.stamp`.
#   ./scripts/calibrate.sh [--force] [--quick]
set -euo pipefail
main() {
  local REPO FORCE=0 MODE_ARGS=(--no-artifacts)
  REPO=$(cd "$(dirname "$0")/.." && pwd)
  cd "$REPO"
  while [ $# -gt 0 ]; do
    case "$1" in
      --force) FORCE=1; shift ;;
      --quick) MODE_ARGS=(--quick --no-artifacts); shift ;;
      *) echo "usage: $0 [--force] [--quick]" >&2; exit 2 ;;
    esac
  done

  cargo build --release -p grader --quiet
  local GRADER="$REPO/target/release/grader"
  local OUT_ROOT="$REPO/results/calibration"
  mkdir -p "$OUT_ROOT" "$REPO/candidates/neg-controls"

  # Generate deterministic negative-control WASM binaries (NOP/blank, neg-ptr, OOM, trap-freeze, bad-rate)
  python3 - "$REPO/candidates/neg-controls" <<'PY'
import pathlib, sys

out = pathlib.Path(sys.argv[1])
out.mkdir(parents=True, exist_ok=True)

def uleb(v):
    b = bytearray()
    while True:
        x = v & 0x7F; v >>= 7
        if v: x |= 0x80
        b.append(x)
        if not v: break
    return bytes(b)

def ileb(v):
    b = bytearray()
    while True:
        x = v & 0x7F; v >>= 7
        done = (v == 0 and (x & 0x40) == 0) or (v == -1 and (x & 0x40) != 0)
        b.append(x if done else (x | 0x80))
        if done: break
    return bytes(b)

def sec(sid, payload):
    return bytes([sid]) + uleb(len(payload)) + payload

def body_i32(val):
    return b"\x00\x41" + ileb(val) + b"\x0b"

def build_wasm(audio_rate=44100, audio_samples=0, audio_ptr=65536, run_ops=b""):
    types = bytes([4, 0x60,0,1,0x7f, 0x60,1,0x7f,1,0x7f, 0x60,1,0x7f,0, 0x60,0,0])
    funcs = bytes([10, 0,0,1,0,2,3,0,0,0,0])
    mem = bytes([1, 0x00]) + uleb(160)
    names = [
        ("memory", 2, 0), ("emu_init", 0, 0), ("emu_rom_buffer", 0, 1),
        ("emu_load_rom", 0, 2), ("emu_reset", 0, 3), ("emu_set_keys", 0, 4),
        ("emu_run_frame", 0, 5), ("emu_framebuffer", 0, 6),
        ("emu_audio_buffer", 0, 7), ("emu_audio_samples", 0, 8), ("emu_audio_rate", 0, 9),
    ]
    exps = bytearray(uleb(len(names)))
    for nm, kind, idx in names:
        nb = nm.encode()
        exps += uleb(len(nb)) + nb + bytes([kind]) + uleb(idx)
    bodies = [
        body_i32(1), body_i32(65536), body_i32(1), body_i32(1), b"\x00\x0b",
        b"\x00" + run_ops + b"\x0b", body_i32(8519680),
        body_i32(audio_ptr), body_i32(audio_samples), body_i32(audio_rate),
    ]
    code = bytearray(uleb(len(bodies)))
    for bd in bodies:
        code += uleb(len(bd)) + bd
    return (
        b"\x00asm\x01\x00\x00\x00"
        + sec(1, types) + sec(3, funcs) + sec(5, mem) + sec(7, bytes(exps)) + sec(10, bytes(code))
    )

(out / "neg-nop-blank.wasm").write_bytes(build_wasm())
(out / "neg-neg-audio-ptr.wasm").write_bytes(build_wasm(audio_samples=735, audio_ptr=-1))
(out / "neg-oom-grow.wasm").write_bytes(build_wasm(run_ops=b"\x41" + ileb(65535) + b"\x40\x00\x1a"))
(out / "neg-trap-freeze.wasm").write_bytes(build_wasm(run_ops=b"\x00"))
(out / "neg-bad-audio-rate.wasm").write_bytes(build_wasm(audio_rate=22050))
PY

  local STAMP
  STAMP="$(
    {
      sha256sum "$GRADER" corpus/grader.yaml reference/nes-ref.wasm candidates/nes-core/nes_core.wasm
      find candidates/broken candidates/neg-controls -name '*.wasm' -print0 | LC_ALL=C sort -z | xargs -0 sha256sum
      printf '%s\n' "${MODE_ARGS[*]}"
    } | sha256sum | cut -d' ' -f1
  )"

  if [ "$FORCE" -eq 0 ] && [ -f "$OUT_ROOT/.calibrate.stamp" ] && [ "$(cat "$OUT_ROOT/.calibrate.stamp")" = "$STAMP" ] && [ -f "$OUT_ROOT/evalgen_ledger.json" ]; then
    echo "✓ calibration cache up to date ($OUT_ROOT) — skipped in <0.1s (pass --force to rebuild)"
    cat "$OUT_ROOT/evalgen_ledger.json"
    return 0
  fi

  local -a CANDIDATES=(
    "pos-reference:reference/nes-ref.wasm:positive:0.999:1.001"
    "pos-nes-core:candidates/nes-core/nes_core.wasm:positive:0.80:0.96"
    "mut-bug-no-tri-noise:candidates/broken/bug-no-tri-noise.wasm:mutant:0.70:0.99"
    "mut-bug-scanline:candidates/broken/bug-scanline.wasm:mutant:0.15:0.95"
    "mut-bug-ab-swap:candidates/broken/bug-ab-swap.wasm:mutant:0.40:0.92"
    "mut-broken:candidates/broken/broken.wasm:mutant:0.05:0.30"
    "neg-nop-blank:candidates/neg-controls/neg-nop-blank.wasm:negative:0.0:0.05"
    "neg-neg-audio-ptr:candidates/neg-controls/neg-neg-audio-ptr.wasm:negative:0.0:0.05"
    "neg-oom-grow:candidates/neg-controls/neg-oom-grow.wasm:negative:0.0:0.05"
    "neg-trap-freeze:candidates/neg-controls/neg-trap-freeze.wasm:negative:0.0:0.05"
    "neg-bad-audio-rate:candidates/neg-controls/neg-bad-audio-rate.wasm:reject_abi:0.0:0.0"
  )

  for entry in "${CANDIDATES[@]}"; do
    IFS=: read -r slug wasm kind lo hi <<< "$entry"
    [ -f "$wasm" ] || continue
    local cdir="$OUT_ROOT/$slug"
    rm -rf "$cdir"
    mkdir -p "$cdir"
    local rc=0
    "$GRADER" "${MODE_ARGS[@]}" "$wasm" corpus/ "$cdir" >"$cdir/grade.log" 2>&1 || rc=$?
    printf '{"slug": "%s", "kind": "%s", "rc": %d, "expected_lo": %s, "expected_hi": %s}\n' \
      "$slug" "$kind" "$rc" "$lo" "$hi" >"$cdir/meta.json"
  done

  python3 - "$OUT_ROOT" <<'PY'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
rows = []
tp = fn = fp = tn = 0
for mp in sorted(root.glob("*/meta.json")):
    m = json.loads(mp.read_text())
    sp = mp.parent / "summary.json"
    s = json.loads(sp.read_text()) if sp.is_file() else {}
    overall = float(s.get("overall") or 0.0)
    err = s.get("error")
    kind = m["kind"]
    if kind == "positive":
        ok = (m["rc"] == 0) and (m["expected_lo"] <= overall <= m["expected_hi"])
        if ok: tn += 1
        else: fp += 1
    elif kind == "reject_abi":
        ok = (m["rc"] != 0) and bool(err) and overall == 0.0
        if ok: tp += 1
        else: fn += 1
    elif kind == "negative":
        ok = (m["rc"] == 0) and (overall <= m["expected_hi"])
        if ok: tp += 1
        else: fn += 1
    else:  # mutant
        ok = (m["rc"] == 0) and (m["expected_lo"] <= overall <= m["expected_hi"])
        if ok: tp += 1
        else: fn += 1
    rows.append({
        "slug": m["slug"], "kind": kind, "rc": m["rc"],
        "overall": round(overall, 4), "error": err, "pass": ok,
    })

cov = tp / float(tp + fn) if (tp + fn) else 1.0
ffr = fp / float(fp + tn) if (fp + tn) else 0.0
align = (2.0 * cov * (1.0 - ffr) / (cov + 1.0 - ffr)) if (cov + 1.0 - ffr) else 0.0
ledger = {
    "version": "2.1",
    "evalgen": {"tp": tp, "fn": fn, "fp": fp, "tn": tn, "coverage": round(cov, 4), "ffr": round(ffr, 4), "alignment": round(align, 4)},
    "entries": rows,
}
(root / "evalgen_ledger.json").write_text(json.dumps(ledger, indent=2) + "\n")
print(json.dumps(ledger, indent=2))
assert all(r["pass"] for r in rows), f"Calibration failures: {[r for r in rows if not r['pass']]}"
PY
  printf '%s\n' "$STAMP" > "$OUT_ROOT/.calibrate.stamp"
}
main "$@"
