#!/usr/bin/env python3
"""Pure-Python WebAssembly debug/name custom-section stripper (zero external deps).

Parses WASM binary sections (LEB128 section id + payload length), strips custom
sections (`id == 0`) named `"name"`, `"producers"`, or `"sourceMappingURL"`
(keeping functional custom sections like `"target_features"` and all standard
sections 1..12 verbatim), and structurally validates the output module (magic,
version, monotonic section ordering, exact EOF, and valid export section).

Usage:
  python3 scripts/strip_wasm_names.py <in.wasm> <out.wasm>
  python3 scripts/strip_wasm_names.py --in-place <file.wasm>
  python3 scripts/strip_wasm_names.py --check <file.wasm>
"""
from __future__ import annotations

import argparse
import os
import pathlib
import sys
from typing import Iterable

WASM_MAGIC_VERSION = b"\x00asm\x01\x00\x00\x00"
DEFAULT_STRIP_NAMES = frozenset({"name", "producers", "sourceMappingURL"})
# WebAssembly core spec section ordering (section 12 = DataCount precedes section 10 = Code).
_STD_SECTION_ORDER = {
    1: 1,   # Type
    2: 2,   # Import
    3: 3,   # Function
    4: 4,   # Table
    5: 5,   # Memory
    6: 6,   # Global
    7: 7,   # Export
    8: 8,   # Start
    9: 9,   # Element
    12: 10, # DataCount
    10: 11, # Code
    11: 12, # Data
}


class WasmFormatError(ValueError):
    """Raised when a WebAssembly binary fails structural validation."""


def _read_u32_leb128(data: bytes, pos: int) -> tuple[int, int]:
    """Decode an unsigned 32-bit LEB128 integer starting at `pos`."""
    result = 0
    shift = 0
    n = len(data)
    for _ in range(5):
        if pos >= n:
            raise WasmFormatError(f"truncated ULEB128 at offset {pos}")
        byte = data[pos]
        pos += 1
        if shift == 28 and (byte & 0xF0) != 0:
            raise WasmFormatError(f"ULEB128 overflow at offset {pos - 1}")
        result |= (byte & 0x7F) << shift
        if (byte & 0x80) == 0:
            return result, pos
        shift += 7
    raise WasmFormatError(f"ULEB128 exceeded 5 bytes at offset {pos}")


def _parse_custom_section_name(payload: bytes) -> str:
    name_len, p = _read_u32_leb128(payload, 0)
    if p + name_len > len(payload):
        raise WasmFormatError(
            f"custom section name length {name_len} exceeds payload size {len(payload)}"
        )
    try:
        return payload[p : p + name_len].decode("utf-8")
    except UnicodeDecodeError as exc:
        raise WasmFormatError(f"invalid UTF-8 in custom section name: {exc}") from exc


def _parse_export_names(payload: bytes) -> list[str]:
    count, p = _read_u32_leb128(payload, 0)
    names: list[str] = []
    for _ in range(count):
        name_len, p = _read_u32_leb128(payload, p)
        if p + name_len > len(payload):
            raise WasmFormatError("truncated export name in export section")
        try:
            name = payload[p : p + name_len].decode("utf-8")
        except UnicodeDecodeError as exc:
            raise WasmFormatError(f"invalid UTF-8 in export name: {exc}") from exc
        p += name_len
        if p >= len(payload):
            raise WasmFormatError("truncated export descriptor kind")
        kind = payload[p]
        p += 1
        if kind not in (0x00, 0x01, 0x02, 0x03):
            raise WasmFormatError(f"invalid export descriptor kind 0x{kind:02x}")
        _idx, p = _read_u32_leb128(payload, p)
        names.append(name)
    if p != len(payload):
        raise WasmFormatError(f"trailing bytes in export section ({len(payload) - p} extra)")
    return names


def inspect_wasm_bytes(data: bytes) -> dict:
    """Parse and structurally validate a WebAssembly binary module."""
    if len(data) < 8 or data[:8] != WASM_MAGIC_VERSION:
        raise WasmFormatError("invalid WebAssembly magic/version header")
    pos = 8
    n = len(data)
    sections: list[dict] = []
    custom_sections: list[tuple[str, int]] = []
    exports: list[str] = []
    last_order = 0

    while pos < n:
        sec_start = pos
        sec_id = data[pos]
        pos += 1
        sec_size, payload_start = _read_u32_leb128(data, pos)
        payload_end = payload_start + sec_size
        if payload_end > n:
            raise WasmFormatError(
                f"section id={sec_id} at offset {sec_start} declares size {sec_size} past EOF ({n})"
            )
        payload = data[payload_start:payload_end]
        if sec_id == 0:
            cname = _parse_custom_section_name(payload)
            custom_sections.append((cname, sec_size))
            sections.append({
                "id": 0,
                "name": cname,
                "start": sec_start,
                "end": payload_end,
                "payload_bytes": sec_size,
            })
        else:
            order = _STD_SECTION_ORDER.get(sec_id)
            if order is None:
                raise WasmFormatError(f"unknown WebAssembly section id {sec_id} at offset {sec_start}")
            if order <= last_order:
                raise WasmFormatError(
                    f"out-of-order or duplicate standard section id {sec_id} at offset {sec_start}"
                )
            last_order = order
            if sec_id == 7:
                exports = _parse_export_names(payload)
            sections.append({
                "id": sec_id,
                "name": None,
                "start": sec_start,
                "end": payload_end,
                "payload_bytes": sec_size,
            })
        pos = payload_end

    if pos != n:
        raise WasmFormatError(f"parser ended at offset {pos} != EOF {n}")

    return {
        "total_bytes": n,
        "sections": sections,
        "custom_sections": custom_sections,
        "exports": exports,
    }


def strip_wasm_bytes(
    data: bytes,
    *,
    strip_names: Iterable[str] = DEFAULT_STRIP_NAMES,
) -> tuple[bytes, dict]:
    """Strip selected custom sections from `data` and verify the output module cleanly."""
    strip_set = set(strip_names)
    before = inspect_wasm_bytes(data)

    out = bytearray(WASM_MAGIC_VERSION)
    stripped: list[tuple[str, int]] = []
    for sec in before["sections"]:
        if sec["id"] == 0 and sec["name"] in strip_set:
            stripped.append((sec["name"], sec["payload_bytes"]))
            continue
        out.extend(data[sec["start"] : sec["end"]])

    result = bytes(out)
    after = inspect_wasm_bytes(result)

    remaining_forbidden = [name for name, _ in after["custom_sections"] if name in strip_set]
    if remaining_forbidden:
        raise WasmFormatError(f"forbidden custom sections remained after strip: {remaining_forbidden}")
    if before["exports"] != after["exports"]:
        raise WasmFormatError("export section changed after stripping custom sections")

    return result, {
        "input_bytes": len(data),
        "output_bytes": len(result),
        "bytes_removed": len(data) - len(result),
        "stripped_sections": stripped,
        "remaining_custom_sections": after["custom_sections"],
        "exports": after["exports"],
    }


def strip_wasm_file(
    src_path: pathlib.Path,
    dst_path: pathlib.Path,
    *,
    strip_names: Iterable[str] = DEFAULT_STRIP_NAMES,
) -> dict:
    raw = src_path.read_bytes()
    stripped_bytes, stats = strip_wasm_bytes(raw, strip_names=strip_names)
    dst_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = dst_path.with_name(f".{dst_path.name}.strip.{os.getpid()}.tmp")
    try:
        tmp_path.write_bytes(stripped_bytes)
        if src_path.exists():
            try:
                os.chmod(tmp_path, os.stat(src_path).st_mode & 0o777)
            except OSError:
                pass
        os.replace(tmp_path, dst_path)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    return stats


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("input", type=pathlib.Path, help="Input .wasm file")
    ap.add_argument("output", nargs="?", type=pathlib.Path, help="Output .wasm file")
    ap.add_argument(
        "-i", "--in-place", action="store_true", help="Strip the input .wasm file in place"
    )
    ap.add_argument(
        "--check",
        action="store_true",
        help="Verify that the .wasm file is valid and has 0 stripped custom sections",
    )
    ap.add_argument(
        "--strip-section",
        action="append",
        dest="strip_sections",
        help="Custom section name to strip (repeatable; defaults to name, producers, sourceMappingURL)",
    )
    args = ap.parse_args()

    strip_names = frozenset(args.strip_sections) if args.strip_sections else DEFAULT_STRIP_NAMES

    if args.check:
        info = inspect_wasm_bytes(args.input.read_bytes())
        found = [(n, sz) for n, sz in info["custom_sections"] if n in strip_names]
        if found:
            print(
                f"FAIL: {args.input} still contains stripped custom section(s): {found}",
                file=sys.stderr,
            )
            return 1
        print(
            f"OK: {args.input} valid WASM ({info['total_bytes']} B, "
            f"{len(info['exports'])} exports, 0 forbidden custom sections)"
        )
        return 0

    if args.in_place:
        if args.output is not None:
            ap.error("--in-place cannot be combined with an explicit output path")
        dst = args.input
    elif args.output is not None:
        dst = args.output
    else:
        ap.error("provide an output path, --in-place, or --check")

    stats = strip_wasm_file(args.input, dst, strip_names=strip_names)
    print(
        f"stripped {args.input} -> {dst}: {stats['input_bytes']} B -> {stats['output_bytes']} B "
        f"(removed {stats['bytes_removed']} B across {len(stats['stripped_sections'])} section(s): "
        f"{stats['stripped_sections']})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
