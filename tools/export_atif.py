#!/usr/bin/env python3
"""Streaming-safe ATIF v1.8 trajectory exporter for NES Eval runs.

Safely handles huge logs (including 21+ GiB runaway logs) in O(1) memory by
streaming line-by-line with a per-line cap and step limit.
"""
from __future__ import annotations

import argparse
import json
import pathlib
import sys
from typing import Any


SCHEMA_VERSION = "ATIF-v1.8"
MAX_LINE_BYTES = 1_048_576  # 1 MiB per JSONL event cap (prevents OOM on runaway traces)


def _iter_jsonl_safe(path: pathlib.Path, max_events: int = 5000):
    count = 0
    with path.open("rb") as fh:
        while count < max_events:
            raw = fh.readline(MAX_LINE_BYTES)
            if not raw:
                break
            if len(raw) >= MAX_LINE_BYTES and not raw.endswith(b"\n"):
                # Discard remainder of oversized line safely
                while True:
                    chunk = fh.readline(MAX_LINE_BYTES)
                    if not chunk or chunk.endswith(b"\n"):
                        break
                continue
            s = raw.decode("utf-8", errors="replace").strip()
            if not s or not s.startswith("{"):
                continue
            try:
                obj = json.loads(s)
            except Exception:
                continue
            if isinstance(obj, dict):
                yield obj
                count += 1


def export_run_to_atif(run_dir: pathlib.Path, max_steps: int = 2000) -> dict[str, Any]:
    run_dir = pathlib.Path(run_dir)
    manifest = {}
    mp = run_dir / "run_manifest.json"
    if mp.is_file():
        try:
            manifest = json.loads(mp.read_text(encoding="utf-8"))
        except Exception:
            manifest = {}

    run_meta = {}
    rp = run_dir / "run.json"
    if rp.is_file():
        try:
            run_meta = json.loads(rp.read_text(encoding="utf-8"))
        except Exception:
            run_meta = {}

    final_summary = {}
    fsp = run_dir / "final" / "summary.json"
    if fsp.is_file():
        try:
            final_summary = json.loads(fsp.read_text(encoding="utf-8"))
        except Exception:
            final_summary = {}

    steps: list[dict[str, Any]] = []
    step_id = 0
    for log_p in sorted(run_dir.glob("agent-*.log")):
        if step_id >= max_steps:
            break
        for ev in _iter_jsonl_safe(log_p, max_events=max_steps - step_id):
            ev_type = ev.get("type") or ""
            msg = ev.get("message") if isinstance(ev.get("message"), dict) else {}
            role = msg.get("role") or ev.get("role")
            if role in ("assistant", "user", "toolResult") or ev_type in ("item.completed", "turn.completed"):
                step_id += 1
                source = "agent" if role == "assistant" else ("system" if ev_type == "turn.completed" else "user")
                text = ""
                tool_calls = []
                content = msg.get("content")
                if isinstance(content, list):
                    for part in content:
                        if not isinstance(part, dict):
                            continue
                        pt = part.get("type")
                        if pt == "text" and not text:
                            text = str(part.get("text") or "")[:600]
                        elif pt in ("toolCall", "tool_use"):
                            raw_args = part.get("arguments") or part.get("input")
                            args_dict = raw_args if isinstance(raw_args, dict) else ({"raw": str(raw_args)[:600]} if raw_args is not None else {})
                            tool_calls.append({
                                "tool_call_id": str(part.get("id") or f"tc_{step_id}"),
                                "function_name": str(part.get("name") or "unknown"),
                                "arguments": args_dict,
                            })
                elif isinstance(content, str):
                    text = content[:600]
                step_obj: dict[str, Any] = {
                    "step_id": step_id,
                    "source": source,
                    "message": text,
                }
                if tool_calls:
                    step_obj["tool_calls"] = tool_calls
                usage = msg.get("usage") or ev.get("usage")
                if isinstance(usage, dict):
                    step_obj["metrics"] = {
                        "prompt_tokens": int(usage.get("input") or usage.get("input_tokens") or 0),
                        "completion_tokens": int(usage.get("output") or usage.get("output_tokens") or 0),
                    }
                steps.append(step_obj)
                if step_id >= max_steps:
                    break

    if not steps:
        steps.append({
            "step_id": 1,
            "source": "system",
            "message": "No structured tool events parsed from agent logs.",
        })

    return {
        "schema_version": SCHEMA_VERSION,
        "session_id": run_dir.name,
        "trajectory_id": f"nes-eval:{run_dir.name}",
        "agent": {
            "name": str(manifest.get("agent_cmd") or "unknown"),
            "version": "nes-eval-v2.1",
        },
        "steps": steps,
        "final_metrics": {
            "total_steps": len(steps),
            "extra": {
                "overall": final_summary.get("overall"),
                "sections": final_summary.get("sections") or {},
                "status": run_meta.get("status"),
                "commits": run_meta.get("commits"),
                "agent_invocations": run_meta.get("agent_invocations"),
                "stall_restarts": run_meta.get("stall_restarts"),
            },
        },
    }


def main():
    ap = argparse.ArgumentParser(description="Export a NES Eval run directory to ATIF v1.8 JSON.")
    ap.add_argument("run_dir", type=pathlib.Path)
    ap.add_argument("--out", type=pathlib.Path, default=None)
    ap.add_argument("--max-steps", type=int, default=2000)
    args = ap.parse_args()
    atif = export_run_to_atif(args.run_dir, max_steps=args.max_steps)
    txt = json.dumps(atif, indent=2) + "\n"
    if args.out:
        args.out.write_text(txt, encoding="utf-8")
        print(f"wrote {args.out} ({atif['final_metrics']['total_steps']} steps)")
    else:
        sys.stdout.write(txt)


if __name__ == "__main__":
    main()
