#!/usr/bin/env python3
"""Fast security, oracle path-validation, Harbor, Verifiers, and ATIF regression tests for NES Eval v2.1."""
from __future__ import annotations

import importlib.util
import json
import os
import pathlib
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))


def _load_module(name: str, path: pathlib.Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(mod)
    return mod


def test_oracle_server_security():
    os.environ["NES_ORACLE_SESSION_ROOT"] = "/tmp/nes-oracle-sessions-test"
    srv = _load_module("oracle_server", ROOT / "quickstart/services/oracle-server.py")

    # 1. Session scratch MUST NOT live inside agent-writable /task
    assert not srv.SESSION_ROOT.startswith("/task"), f"SESSION_ROOT inside /task: {srv.SESSION_ROOT}"

    # 2. Path-validation bypass regression: `run --from 0 evil_symlink 1`
    with tempfile.TemporaryDirectory(prefix="nes-task-test-") as td:
        orig_root = srv.TASK_ROOT
        try:
            srv.TASK_ROOT = os.path.realpath(td)
            evil = pathlib.Path(td) / "evil_symlink"
            evil.symlink_to("/etc/passwd")
            good = pathlib.Path(td) / "good.nes"
            good.write_bytes(b"NES\x1a")

            # Bypass attempt using --from 0 before positional symlink MUST be caught!
            bad = srv._paths_inside_task(["run", "--from", "0", "evil_symlink", "1"], srv.TASK_ROOT)
            assert bad == "evil_symlink", f"Missed --from positional symlink bypass: got {bad!r}"

            # Direct relative escape MUST be caught
            bad2 = srv._paths_inside_task(["run", "../etc/passwd", "1"], srv.TASK_ROOT)
            assert bad2 is not None, "Missed ../ escape"

            # Flag= escape MUST be caught
            bad3 = srv._paths_inside_task(["run", "--replay=/etc/passwd", "good.nes", "1"], srv.TASK_ROOT)
            assert bad3 is not None, "Missed --replay=/etc/passwd escape"

            # Valid in-task ROM with --from 0 MUST be allowed
            ok = srv._paths_inside_task(["run", "--from", "0", "good.nes", "1"], srv.TASK_ROOT)
            assert ok is None, f"False reject on valid in-task ROM: {ok!r}"
        finally:
            srv.TASK_ROOT = orig_root
    print("PASS: oracle-server.py path validation & private session root verified")


def test_harbor_verifiers_and_atif():
    vh = _load_module("validate_harbor", ROOT / "harbor/validate_harbor.py")
    errs = vh.validate_task()
    assert not errs, f"Harbor validation failed: {errs}"

    from verifiers_env.nes_eval_env import NesEvalRubric, nes_eval_reward_fn
    assert nes_eval_reward_fn({"overall": 0.0039}) == 0.0, "NOP <= 0.01 must score 0.0"
    assert nes_eval_reward_fn({"overall": 0.85, "error": "abi trap"}) == 0.0, "Error must score 0.0"
    assert abs(nes_eval_reward_fn({"overall": 0.8639}) - 0.8639) < 1e-6
    rub = NesEvalRubric().score({"overall": 0.8639, "sections": {"procedural": {"score": 0.83}}})
    assert rub["valid"] is True and rub["metrics"]["procedural"] == 0.83

    from tools.export_atif import export_run_to_atif
    with tempfile.TemporaryDirectory(prefix="nes-atif-") as td:
        rd = pathlib.Path(td)
        (rd / "run.json").write_text(json.dumps({"status": "completed", "commits": 3}))
        (rd / "final").mkdir()
        (rd / "final/summary.json").write_text(json.dumps({"overall": 0.85}))
        (rd / "agent-001.log").write_text(
            json.dumps({"message": {"role": "assistant", "content": [{"type": "text", "text": "hello"}]}}) + "\n"
        )
        atif = export_run_to_atif(rd)
        assert atif["schema_version"] == "ATIF-v1.8"
        assert atif["final_metrics"]["overall"] == 0.85
        assert len(atif["steps"]) == 1
    print("PASS: Harbor validator, verifiers v1 rubric & ATIF v1.8 exporter verified")


def main():
    test_oracle_server_security()
    test_harbor_verifiers_and_atif()
    print("\nALL NES-EVAL v2.1 PYTHON SECURITY, HARBOR & ECOSYSTEM TESTS PASSED!")


if __name__ == "__main__":
    main()
