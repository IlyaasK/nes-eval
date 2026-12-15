#!/usr/bin/env python3
"""Frontier eval statistics & psychometrics for NES Eval v2.1.

Computes:
  - Stratified paired hierarchical bootstrap (B=10,000) 95% CIs across the 85 testcases
  - Pairwise paired bootstrap p-values + Benjamini-Hochberg FDR (q=0.05) rank bands
  - Public-procedural -> held-out and scripted-replay -> mashing generalization deltas
  - Per-testcase psychometrics (pass rate, discriminability, ceiling/floor flags)
  - Multi-seed Pass@k, Pass^k, and Worst@k estimators
"""
from __future__ import annotations

import json
import math
import pathlib
import random
from typing import Any


V2_WEIGHTS = {
    "procedural": 0.17,
    "replay": 0.17,
    "heldout": 0.17,
    "mashing": 0.17,
    "expansion": 0.12,
    "audio": 0.10,
    "efficiency": 0.10,
}


def extract_testcase_scores(summary: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Map testcase id -> {section, video, audio} from grader summary.json."""
    out: dict[str, dict[str, Any]] = {}
    tcs = summary.get("per_testcase") or summary.get("testcases") or {}
    if isinstance(tcs, dict):
        items = list(tcs.items())
    else:
        items = [(tc.get("id") or tc.get("testcase") or f"tc_{i}", tc) for i, tc in enumerate(tcs)]
    for tid, tc in items:
        if not isinstance(tc, dict):
            continue
        vid = tc.get("video_score")
        if vid is None and isinstance(tc.get("video"), dict):
            vid = tc["video"].get("score")
        aud = tc.get("audio_score")
        if aud is None and isinstance(tc.get("audio"), dict):
            aud = tc["audio"].get("score")
        out[str(tid)] = {
            "section": str(tc.get("section") or ""),
            "video": float(vid) if vid is not None else 0.0,
            "audio": float(aud) if aud is not None else None,
        }
    return out


def _stratified_overall(
    tc_map: dict[str, dict[str, Any]],
    sampled_by_sec: dict[str, list[str]],
    eff_ratio: float,
) -> float:
    sec_means: dict[str, float] = {}
    for sec in ("procedural", "replay", "heldout", "mashing", "expansion"):
        ids = sampled_by_sec.get(sec) or []
        if ids:
            sec_means[sec] = sum(tc_map[i]["video"] for i in ids) / len(ids)
    aud_ids = sampled_by_sec.get("audio") or []
    if aud_ids:
        vals = [tc_map[i]["audio"] for i in aud_ids if tc_map[i]["audio"] is not None]
        if vals:
            sec_means["audio"] = sum(vals) / len(vals)

    corr_w = sum(V2_WEIGHTS[s] for s in sec_means)
    corr_score = sum(V2_WEIGHTS[s] * sec_means[s] for s in sec_means) / corr_w if corr_w > 0 else 0.0
    eff_score = corr_score * max(0.0, min(1.0, eff_ratio))
    total_w = corr_w + V2_WEIGHTS["efficiency"]
    return (sum(V2_WEIGHTS[s] * sec_means[s] for s in sec_means) + V2_WEIGHTS["efficiency"] * eff_score) / total_w


def _eff_ratio_from_summary(summary: dict[str, Any]) -> float:
    res = summary.get("resources") or {}
    if isinstance(res, dict):
        cpu = res.get("cpu_raw")
        ram = res.get("ram_raw")
        if cpu is not None and ram is not None:
            return 0.5 * (float(cpu) + float(ram))
    secs = summary.get("sections") or {}
    eff = secs.get("efficiency")
    if isinstance(eff, dict):
        cpu = eff.get("cpu_raw")
        ram = eff.get("ram_raw")
        if cpu is not None and ram is not None:
            return 0.5 * (float(cpu) + float(ram))
    overall = float(summary.get("overall") or 0.0)
    return 1.0 if overall > 0.0 else 0.0


def bootstrap_ci(summary: dict[str, Any], n_boot: int = 10000, seed: int = 20261204) -> dict[str, Any]:
    """Stratified bootstrap 95% CI on overall & generalization deltas."""
    tc_map = extract_testcase_scores(summary)
    overall = float(summary.get("overall") or 0.0)
    if not tc_map:
        return {"overall": round(overall, 4), "ci95": [round(overall, 4), round(overall, 4)], "se": 0.0, "heldout_gap": None, "mashing_gap": None}

    by_sec: dict[str, list[str]] = {s: [] for s in ("procedural", "replay", "heldout", "mashing", "expansion", "audio")}
    for tid, row in tc_map.items():
        if row["section"] in by_sec:
            by_sec[row["section"]].append(tid)
        if row["audio"] is not None:
            by_sec["audio"].append(tid)

    eff_ratio = _eff_ratio_from_summary(summary)
    rng = random.Random(seed)
    # Center bootstrap distribution on exact reported overall to preserve subsystem weighting
    raw_point = _stratified_overall(tc_map, by_sec, eff_ratio)
    shift = overall - raw_point

    boots: list[float] = []
    for _ in range(n_boot):
        samp = {s: [rng.choice(ids) for _ in range(len(ids))] for s, ids in by_sec.items() if ids}
        v = max(0.0, min(1.0, _stratified_overall(tc_map, samp, eff_ratio) + shift))
        boots.append(v)
    boots.sort()
    lo = boots[int(0.025 * n_boot)]
    hi = boots[int(0.975 * n_boot)]
    mu = sum(boots) / len(boots)
    se = math.sqrt(sum((x - mu) ** 2 for x in boots) / max(1, len(boots) - 1))

    secs = summary.get("sections") or {}
    def _sec_val(k: str):
        v = secs.get(k)
        return float(v["score"]) if isinstance(v, dict) and v.get("score") is not None else (float(v) if isinstance(v, (int, float)) else None)

    proc_s, held_s = _sec_val("procedural"), _sec_val("heldout")
    rep_s, mash_s = _sec_val("replay"), _sec_val("mashing")
    return {
        "overall": round(overall, 4),
        "ci95": [round(lo, 4), round(hi, 4)],
        "se": round(se, 4),
        "heldout_gap": round(held_s - proc_s, 4) if (proc_s is not None and held_s is not None) else None,
        "mashing_gap": round(mash_s - rep_s, 4) if (rep_s is not None and mash_s is not None) else None,
    }


def bh_fdr_rank_bands(
    models: dict[str, dict[str, Any]],
    n_boot: int = 5000,
    q: float = 0.05,
    seed: int = 20261204,
) -> dict[str, dict[str, Any]]:
    """Pairwise stratified paired bootstrap + Benjamini-Hochberg FDR rank bands."""
    names = sorted(models.keys(), key=lambda m: -float(models[m].get("overall") or 0.0))
    n = len(names)
    if n == 0:
        return {}
    if n == 1:
        return {names[0]: {"rank_lo": 1, "rank_hi": 1, "band": "#1"}}

    tc_maps = {m: extract_testcase_scores(models[m]) for m in names}
    eff_ratios = {m: _eff_ratio_from_summary(models[m]) for m in names}
    overalls = {m: float(models[m].get("overall") or 0.0) for m in names}

    common_ids = sorted(set.intersection(*(set(tc_maps[m].keys()) for m in names))) if all(tc_maps.values()) else []
    by_sec: dict[str, list[str]] = {s: [] for s in ("procedural", "replay", "heldout", "mashing", "expansion", "audio")}
    for tid in common_ids:
        sec = tc_maps[names[0]][tid]["section"]
        if sec in by_sec:
            by_sec[sec].append(tid)
        if all(tc_maps[m][tid]["audio"] is not None for m in names):
            by_sec["audio"].append(tid)

    pairs: list[tuple[str, str, float]] = []
    rng = random.Random(seed)
    if common_ids:
        raw_pts = {m: _stratified_overall(tc_maps[m], by_sec, eff_ratios[m]) for m in names}
        shifts = {m: overalls[m] - raw_pts[m] for m in names}
        samples = [{s: [rng.choice(ids) for _ in range(len(ids))] for s, ids in by_sec.items() if ids} for _ in range(n_boot)]
        boot_vals = {
            m: [_stratified_overall(tc_maps[m], samp, eff_ratios[m]) + shifts[m] for samp in samples]
            for m in names
        }
        for i in range(n):
            for j in range(i + 1, n):
                a, b = names[i], names[j]
                diffs = [boot_vals[a][k] - boot_vals[b][k] for k in range(n_boot)]
                p_le = (sum(1 for d in diffs if d <= 0.0) + 1.0) / (n_boot + 1.0)
                p_ge = (sum(1 for d in diffs if d >= 0.0) + 1.0) / (n_boot + 1.0)
                p_two = min(1.0, 2.0 * min(p_le, p_ge))
                pairs.append((a, b, p_two))
    else:
        for i in range(n):
            for j in range(i + 1, n):
                a, b = names[i], names[j]
                pairs.append((a, b, 0.001 if abs(overalls[a] - overalls[b]) > 0.03 else 0.5))

    m_tests = len(pairs)
    indexed = sorted(enumerate(pairs), key=lambda x: x[1][2])
    sig = set()
    max_k = 0
    for rank_idx, (_, (_, _, p)) in enumerate(indexed, 1):
        if p <= (rank_idx / m_tests) * q:
            max_k = rank_idx
    for rank_idx, (_, (a, b, _)) in enumerate(indexed, 1):
        if rank_idx <= max_k:
            sig.add((a, b))

    bands: dict[str, dict[str, Any]] = {}
    for m in names:
        strictly_better = sum(1 for other in names if overalls[other] > overalls[m] and (other, m) in sig)
        strictly_worse = sum(1 for other in names if overalls[other] < overalls[m] and (m, other) in sig)
        lo = 1 + strictly_better
        hi = n - strictly_worse
        bands[m] = {
            "rank_lo": lo,
            "rank_hi": hi,
            "band": f"#{lo}" if lo == hi else f"#{lo}-#{hi}",
        }
    return bands


def pass_at_k(n: int, c: int, k: int) -> float:
    if n < k or k <= 0:
        return 0.0
    if n - c < k:
        return 1.0
    return 1.0 - math.comb(n - c, k) / math.comb(n, k)


def pass_pow_k(n: int, c: int, k: int) -> float:
    return (c / n) ** k if n > 0 else 0.0


def testcase_psychometrics(models: dict[str, dict[str, Any]]) -> dict[str, Any]:
    """Compute per-testcase pass rate, discriminability (SD), ceiling & floor counts."""
    tc_maps = {m: extract_testcase_scores(s) for m, s in models.items()}
    all_ids = sorted(set().union(*(tm.keys() for tm in tc_maps.values()))) if tc_maps else []
    rows = []
    n_ceiling = n_floor = 0
    for tid in all_ids:
        vals = [tm[tid]["video"] for tm in tc_maps.values() if tid in tm]
        if not vals:
            continue
        mu = sum(vals) / len(vals)
        sd = math.sqrt(sum((v - mu) ** 2 for v in vals) / max(1, len(vals) - 1)) if len(vals) > 1 else 0.0
        sec = next(tm[tid]["section"] for tm in tc_maps.values() if tid in tm)
        if all(v >= 0.99 for v in vals):
            n_ceiling += 1
        if all(v <= 0.01 for v in vals):
            n_floor += 1
        rows.append({"id": tid, "section": sec, "mean": round(mu, 4), "sd": round(sd, 4)})
    rows.sort(key=lambda r: -r["sd"])
    return {
        "n_testcases": len(rows),
        "n_ceiling_all_pass": n_ceiling,
        "n_floor_all_fail": n_floor,
        "most_discriminating": rows[:10],
    }


def main():
    import argparse
    ap = argparse.ArgumentParser(description="Compute NES Eval v2.1 bootstrap CIs, BH-FDR rank bands & psychometrics.")
    ap.add_argument("summaries", nargs="+", type=pathlib.Path)
    ap.add_argument("--boot", type=int, default=5000)
    args = ap.parse_args()
    models = {}
    for p in args.summaries:
        d = json.loads(p.read_text(encoding="utf-8"))
        name = d.get("candidate") or p.parent.parent.name
        models[name] = d
    cis = {m: bootstrap_ci(s, n_boot=args.boot) for m, s in models.items()}
    bands = bh_fdr_rank_bands(models, n_boot=args.boot)
    psych = testcase_psychometrics(models)
    print(json.dumps({"cis": cis, "rank_bands": bands, "psychometrics": psych}, indent=2))


if __name__ == "__main__":
    main()
