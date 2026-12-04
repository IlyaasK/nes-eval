#!/usr/bin/env bash
# Fast sub-2s dev-loop check for NES Eval v2.1:
#   ./scripts/dev-check.sh [--site]
set -euo pipefail
REPO=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO"
T0=$(date +%s%3N)

cargo test --workspace --quiet
python3 tests/test_security_and_abi.py
python3 scripts/check_spec_parity.py
python3 harbor/validate_harbor.py
bash -n quickstart/run-agent.sh quickstart/grade.sh harbor/nes-eval/solution/solve.sh harbor/nes-eval/tests/test.sh

if [ "${1:-}" = "--site" ]; then
  TMP_SITE=$(mktemp -d)
  trap 'rm -rf "$TMP_SITE"' EXIT
  python3 site/build.py "$TMP_SITE"
fi

T1=$(date +%s%3N)
printf 'dev-check completed in %.3fs\n' "$(python3 -c "print(($T1 - $T0)/1000.0)")"
