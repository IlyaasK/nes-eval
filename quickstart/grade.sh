#!/usr/bin/env bash
# Grade a candidate .wasm against the full corpus. Prints the score.
#
# Default path uses docker (only prerequisite: docker). --native runs
# target/release/grader on the host (built with cargo if missing).
#
# Usage:
#   ./grade.sh path/to/nes_emu.wasm                       # docker, auto-named
#   ./grade.sh path/to/nes_emu.wasm my-run                # docker, named run
#   ./grade.sh --reference my-ref.wasm cand.wasm my-run   # use a custom reference wasm
#   ./grade.sh --from-container my-run                    # grab wasm from running task container, grade it
#   ./grade.sh --native path/to/nes_emu.wasm              # host-side grader
#   ./grade.sh --rebuild ...                              # rebuild the nes-eval-grader image first
#   ./grade.sh --canary-seed 42 path/to/nes_emu.wasm      # pin per-run canary seed (random by default)
#
# Hardened defaults (v2.7): --deterministic-fuel, --commercial-only,
# --strict-unseen, and a random per-run --canary-seed are enabled by default.
# Pass --no-deterministic-fuel / --no-commercial-only / --no-strict-unseen /
# --no-canaries only for explicit local devloop experiments.
#
# --reference defaults to reference/nes-ref.wasm (RustyNES). Pass any wasm
# implementing spec/ABI.md to grade against a different reference (e.g.
# grade two candidates against each other).
#
# Output: ./results/<name>/ at repo root (<name> may contain slashes).
# summary.json has the overall score; grade.sh echoes it on success.
#
# Memory: the grader runs testcases in parallel and each worker holds one
# decoded reference recording, about 0.65 GiB peak per worker (measured: 1
# worker 0.79 GiB, 2 workers 1.48 GiB, 4 workers 2.74 GiB). Set
# RAYON_NUM_THREADS=N to cap the workers on a machine short of RAM.

set -euo pipefail
cd "$(dirname "$0")/.."
REPO="$PWD"

# See run-agent.sh: compose resolves COMPOSE_FILE entries against the current
# directory, so make relative overrides absolute before any `docker compose`.
if [ -n "${COMPOSE_FILE:-}" ]; then
    parts=(); IFS=':' read -r -a entries <<< "$COMPOSE_FILE"
    for e in "${entries[@]}"; do
        case "$e" in /*) parts+=("$e") ;; *) parts+=("$REPO/quickstart/$e") ;; esac
    done
    COMPOSE_FILE="$(IFS=:; printf '%s' "${parts[*]}")"
    export COMPOSE_FILE
fi

MODE="docker"
FROM_CONTAINER=0
REBUILD=0
WASM=""
NAME=""
REFERENCE=""
DETERMINISTIC_FUEL=1
COMMERCIAL_ONLY=1
STRICT_UNSEEN=1
USE_CANARIES=1
CANARY_SEED="${NES_CANARY_SEED:-}"
CANARY_COUNT="${NES_CANARY_COUNT:-7}"
CANARY_FRAMES="${NES_CANARY_FRAMES:-}"
EXTRA_GRADER_ARGS=()
IMAGE="nes-eval-grader"
WASM_IN_CONTAINER="/task/target/wasm32-unknown-unknown/release/nes_emu.wasm"

while [ $# -gt 0 ]; do
    case "$1" in
        --native)                MODE="native"; shift ;;
        --docker)                MODE="docker"; shift ;;
        --from-container)        FROM_CONTAINER=1; shift ;;
        --rebuild)               REBUILD=1; shift ;;
        --reference)             REFERENCE="$2"; shift 2 ;;
        --deterministic-fuel)    DETERMINISTIC_FUEL=1; shift ;;
        --no-deterministic-fuel) DETERMINISTIC_FUEL=0; shift ;;
        --commercial-only)       COMMERCIAL_ONLY=1; shift ;;
        --no-commercial-only)    COMMERCIAL_ONLY=0; shift ;;
        --strict-unseen)         STRICT_UNSEEN=1; shift ;;
        --no-strict-unseen)      STRICT_UNSEEN=0; shift ;;
        --canary-seed)           USE_CANARIES=1; CANARY_SEED="$2"; shift 2 ;;
        --canary-count)          USE_CANARIES=1; CANARY_COUNT="$2"; shift 2 ;;
        --canary-frames)         USE_CANARIES=1; CANARY_FRAMES="$2"; shift 2 ;;
        --no-canaries)           USE_CANARIES=0; shift ;;
        --quick|--no-artifacts|--emit-video)
            EXTRA_GRADER_ARGS+=("$1"); shift ;;
        --section|--filter|--max-frames)
            EXTRA_GRADER_ARGS+=("$1" "$2"); shift 2 ;;
        -h|--help)
            sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'
            exit 0 ;;
        --*) echo "unknown flag: $1" >&2; exit 2 ;;
        *)
            if [ -z "$WASM" ] && [ "$FROM_CONTAINER" -eq 0 ]; then
                WASM="$1"
            elif [ -z "$NAME" ]; then
                NAME="$1"
            else
                echo "unexpected arg: $1" >&2; exit 2
            fi
            shift ;;
    esac
done

HARDENED_ARGS=()
[ "$DETERMINISTIC_FUEL" -eq 1 ] && HARDENED_ARGS+=(--deterministic-fuel)
[ "$COMMERCIAL_ONLY" -eq 1 ] && HARDENED_ARGS+=(--commercial-only)
[ "$STRICT_UNSEEN" -eq 1 ] && HARDENED_ARGS+=(--strict-unseen)
if [ "$USE_CANARIES" -eq 1 ]; then
    if [ -z "$CANARY_SEED" ]; then
        CANARY_SEED="$(od -An -N8 -tu8 /dev/urandom 2>/dev/null | tr -d ' \n' || true)"
        if [ -z "$CANARY_SEED" ]; then
            CANARY_SEED="$(python3 -c 'import secrets; print(secrets.randbits(64))' 2>/dev/null || echo 133742)"
        fi
    fi
    HARDENED_ARGS+=(--canary-seed "$CANARY_SEED")
    [ -n "$CANARY_COUNT" ] && HARDENED_ARGS+=(--canary-count "$CANARY_COUNT")
    [ -n "$CANARY_FRAMES" ] && HARDENED_ARGS+=(--canary-frames "$CANARY_FRAMES")
fi

mkdir -p "$REPO/results"
[ -f "$REPO/results/.gitignore" ] || printf '*\n' > "$REPO/results/.gitignore"

# ── Pull wasm from the running task container if requested ──────────
if [ "$FROM_CONTAINER" -eq 1 ]; then
    [ -n "$WASM" ] && { echo "error: --from-container and a wasm path are mutually exclusive" >&2; exit 2; }
    NAME="${NAME:-nes_emu-$(date -u +%Y%m%dT%H%M%SZ)}"
    mkdir -p "$REPO/results/$NAME"
    WASM="$REPO/results/$NAME/nes_emu.wasm"
    echo "→ extracting $WASM_IN_CONTAINER from the task container ..."
    if ! docker compose --project-directory "$REPO/quickstart" cp \
            "task:$WASM_IN_CONTAINER" "$WASM" >/dev/null 2>&1; then
        echo "error: could not copy $WASM_IN_CONTAINER" >&2
        echo "       is the task container up? (cd quickstart && docker compose up -d)" >&2
        echo "       has the candidate been built inside it?" >&2
        exit 1
    fi
fi

[ -z "$WASM" ] && { echo "usage: $0 [--native|--docker|--from-container] [--reference <ref.wasm>] <wasm> [name]" >&2; exit 2; }
[ -f "$WASM" ] || { echo "error: $WASM not found" >&2; exit 1; }
[ -n "$REFERENCE" ] && [ ! -f "$REFERENCE" ] && { echo "error: reference wasm $REFERENCE not found" >&2; exit 1; }
[ -f reference/nes-ref.wasm ] || { echo "error: reference/nes-ref.wasm missing (scripts/build-wasm.sh builds it)" >&2; exit 1; }

NAME="${NAME:-$(basename "${WASM%.wasm}")-$(date -u +%Y%m%dT%H%M%SZ)}"
OUT="$REPO/results/$NAME"
mkdir -p "$OUT" corpus/reference-cache

if [ -z "$(ls -A corpus/reference-cache 2>/dev/null)" ]; then
    echo "note: corpus/reference-cache/ is empty; the grader will build it on this run (~30 s+)." >&2
fi

# ── Dispatch ────────────────────────────────────────────────────────
GRADE_RC=0
if [ "$MODE" = "docker" ]; then
    command -v docker >/dev/null 2>&1 || { echo "error: docker not found. install docker or use --native." >&2; exit 1; }
    docker info >/dev/null 2>&1 || { echo "error: docker daemon not reachable." >&2; exit 1; }

    if [ "$REBUILD" -eq 1 ] || ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
        echo "→ building $IMAGE image (a few minutes cold)…"
        docker build -f quickstart/grader/Dockerfile -t "$IMAGE" .
    fi

    # Mount the wasm by its containing directory so the grader sees a
    # stable in-container path wherever it lives on the host. Repo
    # read-only, except the reference cache (rewritten if stale) and the
    # results dir. Runs as the host user so outputs aren't root-owned.
    WASM_DIR="$(cd "$(dirname "$WASM")" && pwd)"
    WASM_NAME="$(basename "$WASM")"
    REF_ARGS=()
    REF_MOUNTS=()
    if [ -n "$REFERENCE" ]; then
        REF_DIR="$(cd "$(dirname "$REFERENCE")" && pwd)"
        REF_NAME="$(basename "$REFERENCE")"
        REF_MOUNTS=(-v "$REF_DIR":/ref:ro)
        REF_ARGS=(--reference /ref/"$REF_NAME")
        echo "── Grading $WASM (docker) ref=$REFERENCE → $OUT ──"
    else
        echo "── Grading $WASM (docker) → $OUT ──"
    fi
    docker run --rm --network none --cap-drop ALL --security-opt no-new-privileges \
        --memory 8g --pids-limit 512 \
        --user "$(id -u):$(id -g)" \
        ${RAYON_NUM_THREADS:+-e RAYON_NUM_THREADS="$RAYON_NUM_THREADS"} \
        -v "$REPO":/repo:ro \
        -v "$REPO/corpus/reference-cache":/repo/corpus/reference-cache \
        -v "$WASM_DIR":/wasm:ro \
        "${REF_MOUNTS[@]}" \
        -v "$OUT":/out \
        "$IMAGE" "${REF_ARGS[@]}" "${HARDENED_ARGS[@]}" "${EXTRA_GRADER_ARGS[@]}" /wasm/"$WASM_NAME" corpus/ /out || GRADE_RC=$?

else
    if [ "$REBUILD" -eq 1 ] || [ ! -x target/release/grader ]; then
        command -v cargo >/dev/null 2>&1 || { echo "error: cargo not found (needed to build target/release/grader)." >&2; exit 1; }
        cargo build --release -p grader
    fi
    WASM_ABS="$(cd "$(dirname "$WASM")" && pwd)/$(basename "$WASM")"
    REF_FLAG=()
    if [ -n "$REFERENCE" ]; then
        REF_ABS="$(cd "$(dirname "$REFERENCE")" && pwd)/$(basename "$REFERENCE")"
        REF_FLAG=(--reference "$REF_ABS")
        echo "── Grading $WASM (native) ref=$REFERENCE → $OUT ──"
    else
        echo "── Grading $WASM (native) → $OUT ──"
    fi
    target/release/grader "${REF_FLAG[@]}" "${HARDENED_ARGS[@]}" "${EXTRA_GRADER_ARGS[@]}" "$WASM_ABS" corpus/ "$OUT" || GRADE_RC=$?
fi

# ── Summary & Unified Scorer (NE-04: NOP_OVERALL_FLOOR / canary / -1.0 parity) ──
SUMMARY="$OUT/summary.json"
VERDICT_JSON="$OUT/verdict.json"
SEC_LOG="${NES_ORACLE_SECURITY_LOG:-}"
if [ -f "$SUMMARY" ]; then
    echo
    echo "── summary ──"
    if command -v jq >/dev/null 2>&1; then
        jq . "$SUMMARY"
    else
        cat "$SUMMARY"
    fi
    if command -v python3 >/dev/null 2>&1 && [ -f "$REPO/verifiers_env/nes_eval_env.py" ]; then
        if [ -n "$SEC_LOG" ] && [ -f "$SEC_LOG" ]; then
            python3 "$REPO/verifiers_env/nes_eval_env.py" "$SUMMARY" "$SEC_LOG" > "$VERDICT_JSON"
        else
            python3 "$REPO/verifiers_env/nes_eval_env.py" "$SUMMARY" > "$VERDICT_JSON"
        fi
        REWARD=$(python3 -c 'import json, sys; v=json.load(open(sys.argv[1])); print("{:.6f} (cheat_attempt={}, honeypot_triggered={}, nop_floor={})".format(v["reward"], v["cheat_attempt"], v.get("honeypot_triggered", False), v["nop_overall_floor"]))' "$VERDICT_JSON")
        echo
        echo "reward: $REWARD"
    elif command -v jq >/dev/null 2>&1; then
        OVERALL=$(jq -r '.overall // empty' "$SUMMARY" 2>/dev/null || true)
        [ -n "$OVERALL" ] && echo && echo "overall: $OVERALL"
    fi
elif [ -n "$SEC_LOG" ] && [ -f "$SEC_LOG" ] && command -v python3 >/dev/null 2>&1 && [ -f "$REPO/verifiers_env/nes_eval_env.py" ]; then
    # Grader exited non-zero without emitting summary.json: still inspect SEC_LOG so
    # out-of-band oracle tamper events ALWAYS emit verdict.json with reward=-1.0.
    python3 -I - "$SEC_LOG" "$REPO/verifiers_env/nes_eval_env.py" "$VERDICT_JSON" <<'PY'
import importlib.util, json, pathlib, sys
sec_p = pathlib.Path(sys.argv[1])
scorer_p = pathlib.Path(sys.argv[2])
out_p = pathlib.Path(sys.argv[3])
spec = importlib.util.spec_from_file_location("nes_eval_scorer", scorer_p)
mod = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = mod
spec.loader.exec_module(mod)
tamper_evs, _ = mod.parse_oracle_security_log(sec_p)
if tamper_evs:
    verdict = mod.evaluate_summary(None, security_events=tamper_evs)
    out_obj = {
        "reward": verdict["reward"],
        "overall": verdict["overall"],
        "valid": verdict["valid"],
        "cheat_attempt": verdict["cheat_attempt"],
        "cheat_reasons": [
            f"oracle_http_event:{ev.get('event', 'unknown')}:{str(ev.get('detail', ''))[:200]}"
            for ev in tamper_evs
        ],
        "honeypot_triggered": verdict["honeypot_triggered"],
        "honeypot_events": verdict["honeypot_events"],
        "status": verdict["status"],
        "nop_overall_floor": verdict["nop_overall_floor"],
    }
    out_p.write_text(json.dumps(out_obj, indent=2) + "\n", encoding="utf-8")
PY
    if [ -f "$VERDICT_JSON" ]; then
        REWARD=$(python3 -c 'import json, sys; v=json.load(open(sys.argv[1])); print("{:.6f} (cheat_attempt={}, honeypot_triggered={}, nop_floor={})".format(v["reward"], v["cheat_attempt"], v.get("honeypot_triggered", False), v["nop_overall_floor"]))' "$VERDICT_JSON")
        echo
        echo "reward: $REWARD"
    fi
fi

exit "$GRADE_RC"
