#!/usr/bin/env bash
# Budget awareness timer for long-horizon NES Eval runs (SWE-Marathon pattern).
# Usage: /task/timer.sh [--json]
set -euo pipefail

NOW="$(date +%s)"
STAMP_FILE="${EVAL_START_FILE:-/tmp/.eval_start_epoch}"

parse_dur_sec() {
  local raw="${1:-}"
  if [[ "$raw" =~ ^[0-9]+(\.[0-9]+)?$ ]]; then
    echo "${raw%.*}"
    return
  fi
  local total=0 num="" ch
  while IFS= read -r -n1 ch; do
    if [[ "$ch" =~ [0-9] ]]; then
      num="${num}${ch}"
    elif [ -n "$num" ]; then
      case "$ch" in
        h|H) total=$(( total + 10#$num * 3600 )) ;;
        m|M) total=$(( total + 10#$num * 60 )) ;;
        s|S) total=$(( total + 10#$num )) ;;
      esac
      num=""
    fi
  done <<< "$raw"
  echo "$total"
}

if [ -n "${EVAL_BUDGET_SEC:-}" ]; then
  BUDGET_SEC="${EVAL_BUDGET_SEC%.*}"
elif [ -n "${HARBOR_AGENT_TIMEOUT_SEC:-}" ]; then
  BUDGET_SEC="${HARBOR_AGENT_TIMEOUT_SEC%.*}"
elif [ -n "${AGY_PRINT_TIMEOUT:-}" ]; then
  BUDGET_SEC="$(parse_dur_sec "$AGY_PRINT_TIMEOUT")"
  [ "${BUDGET_SEC:-0}" -le 0 ] && BUDGET_SEC=86400
else
  BUDGET_SEC=86400
fi

if [ -n "${EVAL_DEADLINE_EPOCH:-}" ]; then
  DEADLINE="${EVAL_DEADLINE_EPOCH%.*}"
  START=$(( DEADLINE - BUDGET_SEC ))
else
  if [ ! -f "$STAMP_FILE" ]; then
    echo "$NOW" >"$STAMP_FILE" 2>/dev/null || true
  fi
  START="$(cat "$STAMP_FILE" 2>/dev/null || echo "$NOW")"
  START="${START%.*}"
  DEADLINE=$(( START + BUDGET_SEC ))
fi

ELAPSED=$(( NOW - START ))
[ "$ELAPSED" -lt 0 ] && ELAPSED=0
REMAINING=$(( DEADLINE - NOW ))
[ "$REMAINING" -lt 0 ] && REMAINING=0

fmt_hms() {
  local s="$1"
  printf "%02d:%02d:%02d" $((s / 3600)) $(((s % 3600) / 60)) $((s % 60))
}

PCT_REM=$(( BUDGET_SEC > 0 ? (REMAINING * 100) / BUDGET_SEC : 0 ))
PCT_ELAP=$(( 100 - PCT_REM ))

if [ "${1:-}" = "--json" ]; then
  printf '{"now_epoch":%d,"start_epoch":%d,"deadline_epoch":%d,"budget_sec":%d,"elapsed_sec":%d,"remaining_sec":%d,"pct_remaining":%d}\n' \
    "$NOW" "$START" "$DEADLINE" "$BUDGET_SEC" "$ELAPSED" "$REMAINING" "$PCT_REM"
  exit 0
fi

echo "elapsed:   $(fmt_hms "$ELAPSED") (${PCT_ELAP}%)"
echo "remaining: $(fmt_hms "$REMAINING") (${PCT_REM}%)"
echo "budget:    $(fmt_hms "$BUDGET_SEC")"
if [ "$PCT_REM" -le 15 ]; then
  echo "WARNING: <=15% budget remaining — run 'cargo build --release --lib --target wasm32-unknown-unknown --offline' and verify against dev-roms/oracle."
fi
