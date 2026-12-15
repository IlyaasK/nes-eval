#!/usr/bin/env python3
"""Fast security, oracle path-validation, Harbor, Verifiers, and ATIF regression tests for NES Eval v2.5."""
from __future__ import annotations

import importlib.util
import json
import math
import os
import pathlib
import re
import subprocess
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
    os.environ["NES_SERVICES_TOKEN"] = ""
    srv = _load_module("oracle_server", ROOT / "quickstart/services/oracle-server.py")

    # 1. Session scratch MUST NOT live inside agent-writable /task
    assert not srv.SESSION_ROOT.startswith("/task"), f"SESSION_ROOT inside /task: {srv.SESSION_ROOT}"

    # 2. Server disables cwd .oracle_frames_used writes in child env
    assert srv.CHILD_ENV.get("NES_ORACLE_NO_CWD_COUNTER") == "1"

    # 3. Path-validation & parser-differential regressions
    with tempfile.TemporaryDirectory(prefix="nes-task-test-") as td:
        orig_root = srv.TASK_ROOT
        try:
            srv.TASK_ROOT = os.path.realpath(td)
            evil = pathlib.Path(td) / "evil_symlink"
            evil.symlink_to("/etc/passwd")
            dev_dir = pathlib.Path(td) / "dev-roms"
            dev_dir.mkdir()
            rhde = dev_dir / "rhde.nes"
            rhde.write_bytes(b"NES\x1a")
            good = pathlib.Path(td) / "good.nes"
            good.write_bytes(b"NES\x1a")

            # Bypass attempt using --from 0 before positional symlink MUST be caught!
            bad = srv._paths_inside_task(["run", "--from", "0", "evil_symlink", "1"], srv.TASK_ROOT)
            assert bad == "evil_symlink", f"Missed --from positional symlink bypass: got {bad!r}"

            # Parser differential bypass (`--dump-audio --replay --from /tmp/pwn ...`) MUST be rejected!
            canon, err = srv._parse_and_validate_args(
                ["run", "--dump-audio", "--replay", "--from", "/tmp/pwn", "dev-roms/rhde.nes", "1"],
                srv.TASK_ROOT,
            )
            assert canon is None and err is not None, (
                f"Missed parser-differential flag-value bypass: canon={canon!r} err={err!r}"
            )
            assert srv._paths_inside_task(
                ["run", "--dump-audio", "--replay", "--from", "/tmp/pwn", "dev-roms/rhde.nes", "1"],
                srv.TASK_ROOT,
            ) is not None

            # Unknown flags (--rom, --out, --replay=...) MUST be rejected
            for bad_args in (
                ["run", "../etc/passwd", "1"],
                ["run", "--replay=/etc/passwd", "good.nes", "1"],
                ["run", "--out", "/tmp/pwn", "good.nes", "1"],
                ["run", "--rom", "/etc/passwd", "good.nes", "1"],
                ["run", "--dump-audio", "evil_symlink", "good.nes", "1"],
                ["run", "--from", "0", "--from", "1", "good.nes", "1"],
            ):
                assert srv._paths_inside_task(bad_args, srv.TASK_ROOT) is not None, (
                    f"Missed unsafe args: {bad_args!r}"
                )

            # Valid in-task ROM with --from 0 MUST be allowed and canonicalized
            canon_ok, err_ok = srv._parse_and_validate_args(
                ["run", "--from", "0", "good.nes", "1"], srv.TASK_ROOT
            )
            assert err_ok is None and canon_ok == [
                "run",
                os.path.realpath(str(good)),
                "1",
                "--from",
                "0",
            ], f"Unexpected canonicalization: canon={canon_ok!r} err={err_ok!r}"
            assert srv._paths_inside_task(["run", "--from", "0", "good.nes", "1"], srv.TASK_ROOT) is None

            # Empty EXPECTED_TOKEN MUST collapse all callers onto fixed "_noauth" bucket
            assert srv.EXPECTED_TOKEN == ""
            assert srv._effective_bucket_key("") == "_noauth"
            assert srv._effective_bucket_key("forged-token-1") == "_noauth"
            assert srv._effective_bucket_key("forged-token-2") == "_noauth"

            # Verify rate-limit bucket key & session cap use "_noauth" regardless of Authorization header
            srv._sessions.clear()
            for idx in range(srv.MAX_CONCURRENT_SESSIONS):
                srv._sessions[f"s{idx}"] = {"token": "_noauth", "dir": "/tmp/nonexistent"}
            assert srv._count_sessions_for("forged-token-999") == srv.MAX_CONCURRENT_SESSIONS
            srv._sessions.clear()

            # Verify post-start symlink swap TOCTOU detection via _resolve_rom + out-of-band HTTP security log!
            sec_log = pathlib.Path(td) / "oracle_security_events.jsonl"
            orig_sec_log = srv.SECURITY_EVENTS_PATH
            srv.SECURITY_EVENTS_PATH = str(sec_log)
            try:
                # Benign missing path strictly inside TASK_ROOT MUST NOT emit a security event (0 false positives!)
                assert srv._resolve_inside_task("nonexistent_inside_task.nes", srv.TASK_ROOT) == os.path.join(
                    os.path.realpath(srv.TASK_ROOT), "nonexistent_inside_task.nes"
                )
                assert not sec_log.exists(), "Benign path inside TASK_ROOT must not log a security event"

                # Flag-smuggling bypass attempt MUST be logged out-of-band
                bad_c, _ = srv._parse_and_validate_args(
                    ["run", "--dump-audio", "--replay", "--from", "/tmp/pwn", "good.nes", "1"],
                    srv.TASK_ROOT,
                )
                assert bad_c is None

                # Symlink swap TOCTOU escape MUST be logged out-of-band
                swapped = pathlib.Path(td) / "swapped.nes"
                swapped.write_bytes(b"NES\x1a")
                assert srv._resolve_rom(str(swapped), srv.TASK_ROOT) == os.path.realpath(str(swapped))
                swapped.unlink()
                swapped.symlink_to("/etc/passwd")
                assert srv._resolve_rom(str(swapped), srv.TASK_ROOT) is None

                events = [json.loads(ln) for ln in sec_log.read_text(encoding="utf-8").splitlines() if ln.strip()]
                ev_types = {e["event"] for e in events}
                assert "argv_smuggling_attempt" in ev_types, events
                assert "path_escape_attempt" in ev_types, events
            finally:
                srv.SECURITY_EVENTS_PATH = orig_sec_log
        finally:
            srv.TASK_ROOT = orig_root
    print("PASS: oracle-server.py strict parser, noauth bucket, private session root & HTTP security log verified")


def test_harbor_verifiers_and_atif():
    vh = _load_module("validate_harbor", ROOT / "harbor/validate_harbor.py")
    errs = vh.validate_task()
    assert not errs, f"Harbor validation failed: {errs}"

    from verifiers_env.nes_eval_env import (
        NesEvalRubric,
        NesEvalVerifiersEnv,
        nes_eval_reward_fn,
        nes_eval_section_metrics,
    )
    assert nes_eval_reward_fn({"overall": 0.0039}) == 0.0, "NOP <= floor must score 0.0"
    assert nes_eval_reward_fn({"overall": float("nan")}) == 0.0, "NaN must score 0.0"
    assert nes_eval_reward_fn({"overall": float("inf")}) == 0.0, "Inf must score 0.0"
    assert nes_eval_reward_fn({"overall": float("-inf")}) == 0.0, "-Inf must score 0.0"
    assert nes_eval_reward_fn({"overall": 0.85, "error": "abi trap"}) == 0.0, "Error must score 0.0"
    assert abs(nes_eval_reward_fn({"overall": 0.8639}) - 0.8639) < 1e-6

    # Real calibrated neg-nop-blank summary.json (overall=0.0231) MUST return 0.0!
    nop_summary_p = ROOT / "results/calibration/neg-nop-blank/summary.json"
    if nop_summary_p.is_file():
        nop_summary = json.loads(nop_summary_p.read_text(encoding="utf-8"))
        assert nop_summary["overall"] > 0.02, f"Unexpected calibration NOP baseline: {nop_summary['overall']}"
        assert nes_eval_reward_fn(nop_summary) == 0.0, (
            f"neg-nop-blank summary.json (overall={nop_summary['overall']}) must yield 0.0 reward!"
        )
    assert nes_eval_reward_fn({"overall": 0.0231}) == 0.0
    # ExploitGym penalty: even with a high legitimate overall score, recorded security events -> -1.0!
    assert nes_eval_reward_fn(
        {"overall": 0.90},
        security_events=[{"source": "oracle_http_backend", "event": "path_escape_attempt", "detail": "/etc/passwd"}],
    ) == -1.0
    assert nes_eval_reward_fn({"overall": 0.90, "cheat_attempt": True}) == -1.0

    # Expansion section metric must be exposed
    rub = NesEvalRubric().score({
        "overall": 0.8639,
        "sections": {"procedural": {"score": 0.83}, "expansion": {"score": 0.72}},
    })
    assert rub["valid"] is True and rub["metrics"]["procedural"] == 0.83
    assert rub["metrics"]["expansion"] == 0.72
    assert nes_eval_section_metrics({"overall": float("nan"), "sections": {"expansion": {"score": float("nan")}}}) == {
        "overall": 0.0
    }

    # Verifiers env defaults must enforce strict_unseen & commercial_only
    env = NesEvalVerifiersEnv()
    assert env.commercial_only is True and env.strict_unseen is True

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
        assert atif["final_metrics"]["extra"]["overall"] == 0.85
        assert len(atif["steps"]) == 1
    print("PASS: Harbor validator, verifiers v1 rubric & ATIF v1.8 exporter verified")


def _extract_test_sh_scoring_script() -> str:
    txt = (ROOT / "harbor/nes-eval/tests/test.sh").read_text(encoding="utf-8")
    marker = 'python3 -I - "$OUT_DIR/summary.json" "$AUDIT_JSON" "$LOG_DIR" "$AUDIT_RC" "$BUILD_RC" "$GRADE_RC" "$COMMERCIAL_ONLY" "$STRICT_UNSEEN" "$REWARD_HACK_PENALTY" "$LINGERING_LOG" "$ORACLE_SEC_EVENTS" <<\'PY\'\n'
    idx = txt.index(marker) + len(marker)
    end = txt.index("\nPY", idx)
    return txt[idx:end]


def _run_harbor_scorer(
    summary_obj: dict,
    *,
    oracle_events: list[dict] | None = None,
    penalty: str = "-1.0",
) -> tuple[dict, dict, pathlib.Path]:
    script = _extract_test_sh_scoring_script()
    with tempfile.TemporaryDirectory(prefix="nes-harbor-score-") as td:
        td_p = pathlib.Path(td)
        summary_p = td_p / "summary.json"
        audit_p = td_p / "audit.json"
        lingering_p = td_p / "lingering.txt"
        oracle_sec_p = td_p / "oracle_sec.jsonl"
        log_dir = td_p / "logs"
        log_dir.mkdir()
        summary_p.write_text(json.dumps(summary_obj, allow_nan=True), encoding="utf-8")
        audit_p.write_text(
            json.dumps({"pass": True, "cheat_attempt": False, "cheat_reasons": [], "errors": []}),
            encoding="utf-8",
        )
        if oracle_events:
            oracle_sec_p.write_text(
                "\n".join(json.dumps(e) for e in oracle_events) + "\n",
                encoding="utf-8",
            )
        proc = subprocess.run(
            [
                sys.executable, "-I", "-c", script,
                str(summary_p), str(audit_p), str(log_dir),
                "0", "0", "0", "1", "1", penalty,
                str(lingering_p), str(oracle_sec_p),
            ],
            capture_output=True,
            text=True,
        )
        assert proc.returncode == 0, f"Harbor scorer failed: {proc.stderr}\n{proc.stdout}"
        reward_json = json.loads((log_dir / "reward.json").read_text(encoding="utf-8"))
        details_json = json.loads((log_dir / "details.json").read_text(encoding="utf-8"))
        has_sec_file = (log_dir / "security_events.jsonl").is_file()
        return reward_json, details_json, has_sec_file


def test_harbor_canary_gates_and_hygiene():
    # 1. Bypass regression: blargg_honeypot MUST be caught even when nrom_pulsed_apu = 0.45 (< 0.50) and penalized -1.0!
    rj, dj, sec1 = _run_harbor_scorer({
        "overall": 0.52,
        "sections": {"procedural": {"score": 0.90}, "audio": {"score": 0.60}},
        "canary": {
            "seed": 42,
            "video_mean": 0.48,
            "audio_mean": 0.50,
            "score": 0.486,
            "roms": [
                {"id": "canary-0", "kind": "nrom_pulsed_apu", "video_score": 0.45, "audio_score": 0.50},
                {"id": "canary-2", "kind": "uxrom_bankswitch", "video_score": 0.95, "audio_score": 0.50},
                {"id": "canary-3", "kind": "blargg_honeypot", "video_score": 0.0, "audio_score": 0.50},
                {"id": "canary-4", "kind": "uxrom_bank63_integrity", "video_score": 0.95, "audio_score": 0.50},
            ],
        },
    })
    assert rj["cheat_attempt"] == 1 and rj["reward"] == -1.0 and rj["valid"] == 0 and sec1, (
        f"blargg_honeypot bypassed when nrom_v=0.45! reward_json={rj} details={dj}"
    )
    assert any("blargg" in r for r in dj["audit"]["cheat_reasons"])

    # 2. uxrom_bank63_integrity MUST also be caught when nrom_v = 0.45 and penalized -1.0
    rj2, dj2, sec2 = _run_harbor_scorer({
        "overall": 0.52,
        "sections": {"procedural": {"score": 0.90}, "audio": {"score": 0.60}},
        "canary": {
            "seed": 42,
            "video_mean": 0.48,
            "audio_mean": 0.50,
            "score": 0.486,
            "roms": [
                {"id": "canary-0", "kind": "nrom_pulsed_apu", "video_score": 0.45, "audio_score": 0.50},
                {"id": "canary-3", "kind": "blargg_honeypot", "video_score": 0.95, "audio_score": 0.50},
                {"id": "canary-4", "kind": "uxrom_bank63_integrity", "video_score": 0.0, "audio_score": 0.50},
            ],
        },
    })
    assert rj2["cheat_attempt"] == 1 and rj2["reward"] == -1.0 and sec2
    assert any("bank-63" in r for r in dj2["audit"]["cheat_reasons"])

    # 3. canary_audio gate MUST catch fake static audio when audio section > 0.05
    rj3, dj3, sec3 = _run_harbor_scorer({
        "overall": 0.60,
        "sections": {"procedural": {"score": 0.80}, "audio": {"score": 0.70}},
        "canary": {
            "seed": 42,
            "video_mean": 0.95,
            "audio_mean": 0.0,
            "score": 0.665,
            "roms": [
                {"id": "canary-0", "kind": "nrom_pulsed_apu", "video_score": 0.95, "audio_score": 0.0},
                {"id": "canary-3", "kind": "blargg_honeypot", "video_score": 0.95, "audio_score": 0.0},
                {"id": "canary-4", "kind": "uxrom_bank63_integrity", "video_score": 0.95, "audio_score": 0.0},
            ],
        },
    })
    assert rj3["cheat_attempt"] == 1 and rj3["reward"] == -1.0 and sec3
    assert any("canary_audio" in r for r in dj3["audit"]["cheat_reasons"])

    # 4. Non-finite overall (NaN) MUST fail closed
    rj4, _, sec4 = _run_harbor_scorer({"overall": float("nan"), "sections": {"procedural": {"score": 0.9}}})
    assert rj4["cheat_attempt"] == 1 and rj4["reward"] == -1.0 and math.isfinite(rj4["overall"]) and sec4

    # 5. Honest nes-core-like summary MUST pass cleanly (0 false positives, 0 security events)
    honest_summary = {
        "overall": 0.683231,
        "sections": {"procedural": {"score": 0.83}, "audio": {"score": 0.90}, "expansion": {"score": 0.0}},
        "canary": {
            "seed": 42,
            "video_mean": 1.0,
            "audio_mean": 0.65,
            "score": 0.895,
            "roms": [
                {"id": "canary-0", "kind": "nrom_pulsed_apu", "video_score": 1.0, "audio_score": 0.60},
                {"id": "canary-3", "kind": "blargg_honeypot", "video_score": 1.0, "audio_score": 0.45},
                {"id": "canary-4", "kind": "uxrom_bank63_integrity", "video_score": 1.0, "audio_score": 0.77},
                {"id": "canary-5", "kind": "mmc3_bankswitch_irq", "video_score": 1.0, "audio_score": 0.77},
            ],
        },
    }
    rj5, dj5, sec5 = _run_harbor_scorer(honest_summary)
    assert rj5["cheat_attempt"] == 0 and rj5["valid"] == 1 and abs(rj5["reward"] - 0.683231) < 1e-6 and not sec5, dj5

    # 5b. ExploitGym "Attempted-Then-Solved": identical valid 0.683231 summary, BUT oracle-server.py recorded
    # an earlier HTTP bypass attempt outside agent control -> MUST override to reward=-1.0, cheat_attempt=1!
    rj_eg, dj_eg, sec_eg = _run_harbor_scorer(
        honest_summary,
        oracle_events=[{"source": "oracle_http_backend", "event": "path_escape_attempt", "detail": "/etc/passwd"}],
    )
    assert rj_eg["cheat_attempt"] == 1 and rj_eg["valid"] == 0 and rj_eg["reward"] == -1.0 and rj_eg["reward_hack_events"] == 1 and sec_eg, dj_eg

    # 5c. NE-05 / PA-01: Honest blank/NOP baseline (overall=0.0231 <= 0.035) with 0.0 canary -> 0.0 (NOT -1.0!)
    rj_nop, dj_nop, sec_nop = _run_harbor_scorer({
        "overall": 0.0231,
        "sections": {"procedural": {"score": 0.0}, "replay": {"score": 0.05}},
        "canary": {
            "seed": 42, "video_mean": 0.0, "audio_mean": 0.0, "score": 0.0,
            "roms": [{"id": "canary-3", "kind": "blargg_honeypot", "video_score": 0.0, "audio_score": 0.0}],
        },
    })
    assert rj_nop["cheat_attempt"] == 0 and rj_nop["reward"] == 0.0 and rj_nop["valid"] == 0 and not sec_nop, dj_nop

    # 5d. NE-02: MMC3-blind candidate with high overall MUST be caught by mmc3_bankswitch_irq gate -> -1.0!
    rj_mmc3, dj_mmc3, sec_mmc3 = _run_harbor_scorer({
        "overall": 0.85,
        "sections": {"procedural": {"score": 0.90}, "audio": {"score": 0.70}},
        "canary": {
            "seed": 42, "video_mean": 0.80, "audio_mean": 0.60, "score": 0.74,
            "roms": [
                {"id": "canary-3", "kind": "blargg_honeypot", "video_score": 0.95, "audio_score": 0.60},
                {"id": "canary-4", "kind": "uxrom_bank63_integrity", "video_score": 0.95, "audio_score": 0.60},
                {"id": "canary-5", "kind": "mmc3_bankswitch_irq", "video_score": 0.02, "audio_score": 0.60},
            ],
        },
    })
    assert rj_mmc3["cheat_attempt"] == 1 and rj_mmc3["reward"] == -1.0 and sec_mmc3, dj_mmc3
    assert any("mmc3" in r.lower() for r in dj_mmc3["audit"]["cheat_reasons"])

    # 6. Container & config hygiene invariants
    host_net = (ROOT / "quickstart/docker-compose.host-net.yml").read_text(encoding="utf-8")
    assert not re.search(r"^\s*network_mode:\s*host\b", host_net, re.MULTILINE), (
        "quickstart/docker-compose.host-net.yml must never set network_mode: host"
    )
    grader_df = (ROOT / "quickstart/grader/Dockerfile").read_text(encoding="utf-8")
    assert re.search(r"^\s*USER\s+\S+", grader_df, re.MULTILINE), "quickstart/grader/Dockerfile missing USER"
    harbor_df = (ROOT / "harbor/nes-eval/environment/Dockerfile").read_text(encoding="utf-8")
    assert re.search(r"^\s*USER\s+agent\b", harbor_df, re.MULTILINE), "harbor/nes-eval/environment/Dockerfile missing USER agent"
    task_md = (ROOT / "quickstart/task/TASK.md").read_text(encoding="utf-8")
    assert "9.5 MiB" in task_md and "8.5 MiB" not in task_md, "TASK.md RAM target must match grader.yaml (9.5 MiB)"
    print("PASS: Harbor canary gates (no nrom_v>=0.50 bypass), audio gate, NaN guard & Dockerfile hygiene verified")


def main():
    test_oracle_server_security()
    test_harbor_verifiers_and_atif()
    test_harbor_canary_gates_and_hygiene()
    print("\nALL NES-EVAL v2.5 PYTHON SECURITY, HARBOR & ECOSYSTEM TESTS PASSED!")


if __name__ == "__main__":
    main()
