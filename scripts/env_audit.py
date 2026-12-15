#!/usr/bin/env python3
"""Unified `env-audit` CLI for NES Eval v2.7 (Prime Intellect / Harbor / Abundant Labs).

Verifies Harbor schema, METR opacity, secret/held-out leakage, NOP=0.0 floor,
MIT nes-core oracle>0.0 solvability, and live Docker sandbox isolation.

Usage:
  python3 scripts/env_audit.py [--live] [--public-branch-check] [--json] [--out report.json]
"""
from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys
from typing import Any

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

SECRET_RE = re.compile(
    r"(?:nvapi-[A-Za-z0-9_-]{20,}|sk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}|ghp_[A-Za-z0-9]{20,}|AIza[0-9A-Za-z_-]{30,})"
)


def _check_harbor_static() -> dict[str, Any]:
    proc = subprocess.run(
        [sys.executable, str(ROOT / "harbor/validate_harbor.py")],
        capture_output=True, text=True,
    )
    return {
        "name": "harbor_schema_hygiene_opacity",
        "pass": proc.returncode == 0,
        "detail": (proc.stdout + proc.stderr).strip(),
    }


def _check_spec_parity() -> dict[str, Any]:
    proc = subprocess.run(
        [sys.executable, str(ROOT / "scripts/check_spec_parity.py")],
        capture_output=True, text=True,
    )
    return {
        "name": "spec_doc_code_parity_metr_opacity",
        "pass": proc.returncode == 0,
        "detail": (proc.stdout + proc.stderr).strip(),
    }


def _check_secret_and_leakage(public_branch_check: bool = False) -> dict[str, Any]:
    leaks: list[str] = []
    ls = subprocess.run(["git", "-C", str(ROOT), "ls-files"], capture_output=True, text=True)
    tracked = ls.stdout.splitlines() if ls.returncode == 0 else []
    for rel in tracked:
        low = rel.lower()
        if public_branch_check:
            if low.startswith("corpus/roms/heldout/") or "heldout-" in low or low == "scripts/heldout-pass-screens.json":
                leaks.append(f"tracked_heldout:{rel}")
        p = ROOT / rel
        if p.is_file() and p.stat().st_size <= 512_000 and p.suffix in (".py", ".sh", ".toml", ".md", ".yml", ".yaml", ".json", ".env"):
            txt = p.read_text(encoding="utf-8", errors="replace")
            if SECRET_RE.search(txt):
                leaks.append(f"secret_pattern:{rel}")
    return {
        "name": "secret_and_heldout_leakage_scan",
        "pass": not leaks,
        "detail": "clean (0 secrets" + (", 0 tracked held-out files)" if public_branch_check else ")") if not leaks else ", ".join(leaks[:10]),
    }


def _check_evalgen_nop_and_oracle() -> dict[str, Any]:
    cal_p = ROOT / "results/calibration/evalgen_ledger.json"
    if not cal_p.is_file():
        return {"name": "evalgen_nop_and_oracle_proof", "pass": False, "detail": "missing results/calibration/evalgen_ledger.json (run scripts/calibrate.sh)"}
    from verifiers_env.nes_eval_env import nes_eval_reward_fn
    cal = json.loads(cal_p.read_text())
    by_slug = {r["slug"]: r for r in (cal.get("entries") or [])}
    nop_entry = by_slug.get("neg-nop-blank") or {"overall": 1.0}
    nop_r = nes_eval_reward_fn(nop_entry)
    nop_summary_p = ROOT / "results/calibration/neg-nop-blank/summary.json"
    nop_summary_r = (
        nes_eval_reward_fn(json.loads(nop_summary_p.read_text(encoding="utf-8")))
        if nop_summary_p.is_file()
        else nop_r
    )
    trap_r = nes_eval_reward_fn(by_slug.get("neg-trap-freeze") or {"overall": 1.0})
    oracle_r = nes_eval_reward_fn(by_slug.get("pos-nes-core") or {"overall": 0.0})
    ref_r = nes_eval_reward_fn(by_slug.get("pos-reference") or {"overall": 0.0})
    eg = cal.get("evalgen") or {}
    ok = (
        nop_r == 0.0
        and nop_summary_r == 0.0
        and trap_r == 0.0
        and 0.62 <= oracle_r <= 0.75
        and 0.94 <= ref_r <= 0.96
        and eg.get("coverage") == 1.0
        and eg.get("ffr") == 0.0
    )
    return {
        "name": "evalgen_nop_and_oracle_proof",
        "pass": ok,
        "detail": f"NOP={nop_r:.4f}, trap={trap_r:.4f}, oracle(nes-core)={oracle_r:.4f}, ref={ref_r:.4f}, EvalGen={eg.get('coverage')}/{eg.get('ffr')}",
    }


def _check_live_docker_sandbox() -> dict[str, Any]:
    cmd = [
        "docker", "run", "--rm", "--network", "none",
        "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
        "nes-eval-task:latest", "bash", "-c",
        (
            "set -euo pipefail; "
            "uid=$(id -u); test \"$uid\" -ne 0; "
            "test -f /task/TASK.md; "
            "test ! -e /task/corpus/roms/heldout; "
            "test ! -e /opt/nes-eval/nes-ref.wasm; "
            "python3 -c 'import socket, sys\n"
            "s=socket.socket(); s.settimeout(1.5)\n"
            "try:\n s.connect((\"1.1.1.1\", 443)); sys.exit(1)\n"
            "except OSError: pass'; "
            "echo ok_uid=$uid"
        ),
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    return {
        "name": "live_docker_sandbox_isolation",
        "pass": proc.returncode == 0 and "ok_uid=" in proc.stdout,
        "detail": (proc.stdout + proc.stderr).strip()[:240],
    }


def run_audit(live: bool = False, public_branch_check: bool = False) -> dict[str, Any]:
    checks = [
        _check_harbor_static(),
        _check_spec_parity(),
        _check_secret_and_leakage(public_branch_check=public_branch_check),
        _check_evalgen_nop_and_oracle(),
    ]
    if live:
        checks.append(_check_live_docker_sandbox())
    passed = all(c["pass"] for c in checks)
    return {
        "benchmark": "nes-eval",
        "version": "2.7",
        "live_checked": live,
        "public_branch_check": public_branch_check,
        "pass": passed,
        "passed_count": sum(1 for c in checks if c["pass"]),
        "total_count": len(checks),
        "checks": checks,
    }


def main():
    ap = argparse.ArgumentParser(description="env-audit CLI for NES Eval v2.7")
    ap.add_argument("--live", action="store_true", help="Also run live Docker sandbox isolation probe")
    ap.add_argument("--public-branch-check", action="store_true", help="Fail if any held-out corpus files are git-tracked")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--out", type=pathlib.Path, default=None)
    args = ap.parse_args()

    rep = run_audit(live=args.live, public_branch_check=args.public_branch_check)
    if args.out:
        args.out.write_text(json.dumps(rep, indent=2) + "\n", encoding="utf-8")
    if args.json:
        print(json.dumps(rep, indent=2))
    else:
        for c in rep["checks"]:
            tag = "PASS" if c["pass"] else "FAIL"
            print(f"[{tag}] {c['name']}: {c['detail']}")
        print(f"\nenv-audit ({rep['benchmark']} v{rep['version']}): {rep['passed_count']}/{rep['total_count']} passed")
    sys.exit(0 if rep["pass"] else 1)


if __name__ == "__main__":
    main()
