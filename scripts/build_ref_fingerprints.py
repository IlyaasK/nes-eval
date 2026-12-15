#!/usr/bin/env python3
"""Build & query identifier-normalized winnowed (k=20, w=8) Rust fingerprint DB for NE-07.

Computes 64-bit BLAKE2b hashes over 20-token identifier-normalized Rust shingles with
MOSS winnowing (window w=8) across `third_party/RustyNES/crates/rustynes-{cpu,ppu,apu,mappers,core}/src`
and writes a compact binary table (`NESWIN20`, ~643 KiB) containing ONLY sorted uint64 hashes
(zero GPL source code in the generated artifact or verifier image).

Usage:
  python3 scripts/build_ref_fingerprints.py [--ref-root third_party/RustyNES] --out /opt/nes-eval/rustynes_win20.bin
  python3 scripts/build_ref_fingerprints.py --screen candidates/nes-core/src --db /tmp/rustynes_win20.bin
"""
from __future__ import annotations

import argparse
import array
import collections
import hashlib
import json
import os
import pathlib
import stat
import struct
import sys
import tomllib
import unicodedata
from typing import Any

MAGIC = b"NESWIN20"
VERSION = 1
DEFAULT_K = 20
DEFAULT_W = 8
HEADER_FMT = "<8sIIIQ"
HEADER_SIZE = struct.calcsize(HEADER_FMT)

MIN_SHINGLES = 500
TAMPER_OVERLAP_THRESHOLD = 0.30
TAMPER_MIN_MATCHES = 250
TAMPER_ABSOLUTE_MATCHES = 1500
TAMPER_MAX_FILE_OVERLAP = 0.35
TAMPER_MAX_FILE_MATCHES = 150
INFO_OVERLAP_THRESHOLD = 0.18

REF_CRATES = (
    "rustynes-cpu",
    "rustynes-ppu",
    "rustynes-apu",
    "rustynes-mappers",
    "rustynes-core",
)

RUST_KEYWORDS = frozenset({
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
    "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super",
    "trait", "true", "type", "unsafe", "use", "where", "while",
    "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize",
    "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
    "Option", "Some", "None", "Result", "Ok", "Err", "Vec", "Box",
})

_OPS_3 = frozenset({"<<=", ">>=", "..="})
_OPS_2 = frozenset({
    "::", "->", "=>", "<<", ">>", "<=", ">=", "==", "!=",
    "&&", "||", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "..",
})
_OPS_1 = frozenset("{}()[];,:.+-*/%&|^!~=<>?")
_HEX_DIGITS = frozenset("0123456789abcdefABCDEF")
_HEX_CHARS = frozenset("0123456789abcdefABCDEF_")
_BIN_CHARS = frozenset("01_")
_OCT_CHARS = frozenset("01234567_")
_DEC_CHARS = frozenset("0123456789_")
# Rust's fixed non-ASCII Pattern_White_Space set (UAX #31 / rustc_lexer).
_PATTERN_WHITE_SPACE = frozenset({"\u0085", "\u200e", "\u200f", "\u2028", "\u2029"})
_RUST_WHITESPACE = frozenset("\t\n\x0b\x0c\r ") | _PATTERN_WHITE_SPACE


def parse_rust_edition(raw: Any, default: int = 2015) -> int:
    """Parse Cargo edition (`"2015"`, `"2018"`, `"2021"`, `"2024"`) to int year."""
    if isinstance(raw, str):
        s = raw.strip()
        if s.isascii() and s.isdigit():
            return int(s)
        return default
    if isinstance(raw, int) and not isinstance(raw, bool):
        return raw
    return default


def read_cargo_edition(cargo_toml: pathlib.Path, default: int = 2015) -> int:
    """Parse `lib.edition` override or `package.edition` (or legacy `project.edition`) from `Cargo.toml`."""
    if not cargo_toml.is_file() or cargo_toml.is_symlink():
        return default
    try:
        manifest = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return default
    lib = manifest.get("lib")
    if isinstance(lib, dict) and lib.get("edition") is not None:
        return parse_rust_edition(lib.get("edition"), default=default)
    pkg = manifest.get("package")
    if not isinstance(pkg, dict):
        pkg = manifest.get("project")
    if isinstance(pkg, dict):
        return parse_rust_edition(pkg.get("edition"), default=default)
    return default


def _is_non_ascii_ident(ch: str) -> bool:
    if ch in _PATTERN_WHITE_SPACE:
        return False
    cat = unicodedata.category(ch)
    return cat == "Cn" or not cat.startswith(("Z", "C"))


def _is_ident_start(ch: str) -> bool:
    if "a" <= ch <= "z" or "A" <= ch <= "Z" or ch == "_":
        return True
    if ch < "\x80":
        return False
    return _is_non_ascii_ident(ch)


def _is_ident_continue(ch: str) -> bool:
    if "a" <= ch <= "z" or "A" <= ch <= "Z" or "0" <= ch <= "9" or ch == "_":
        return True
    if ch < "\x80":
        return False
    if ch in ("\u200c", "\u200d"):
        return True
    return _is_non_ascii_ident(ch)


def _consume_literal_suffix(text: str, i: int, n: int) -> int:
    """Consume any Rust identifier suffix immediately following a literal (matches `rustc_lexer`)."""
    if i < n and _is_ident_start(text[i]):
        i += 1
        while i < n and _is_ident_continue(text[i]):
            i += 1
    return i


def _scan_char_literal_end(text: str, j: int, n: int, *, allow_unicode: bool) -> int:
    """Return index immediately past closing `'` of a char/byte-char literal starting at `j`, or -1."""
    if j >= n:
        return -1
    if text[j] == "\\":
        if j + 1 >= n:
            return -1
        esc = text[j + 1]
        if allow_unicode and esc == "u" and j + 2 < n and text[j + 2] == "{":
            m = j + 3
            while m < n and text[m] in _HEX_CHARS:
                m += 1
            if m > j + 3 and m + 1 < n and text[m] == "}" and text[m + 1] == "'":
                return m + 2
            return -1
        if (
            esc == "x"
            and j + 4 < n
            and text[j + 2] in _HEX_DIGITS
            and text[j + 3] in _HEX_DIGITS
            and text[j + 4] == "'"
        ):
            return j + 5
        if esc in ("n", "r", "t", "\\", "0", "'", '"') and j + 2 < n and text[j + 2] == "'":
            return j + 3
        return -1
    if j + 1 < n and text[j] not in ("'", "\\", "\n") and text[j + 1] == "'":
        return j + 2
    return -1


def tokenize_rust_normalized(text: str, edition: int = 2021) -> list[str]:
    """Hand-written Rust lexer preserving keywords/operators/numbers and normalizing identifiers to `ID`.

    Properly handles UTF-8 BOM & shebang stripping, arbitrary matching `r#*"..."#*` / `br#*"..."#*` /
    `cr#*"..."#*` (edition >= 2021) raw strings, raw identifiers `r#ident`, nested `/* /* ... */ */`
    block comments, char/byte literals vs lifetimes (`'a`, `'r#ident`), and integer/float literals
    so raw-string / comment desync tricks cannot hide code.
    """
    out: list[str] = []
    n = len(text)
    i = 0

    # 0. Strip optional UTF-8 BOM and Rust shebang line (`#!...`, preserving inner attributes `#![...]`)
    if i < n and text[i] == "\ufeff":
        i += 1
    if i + 1 < n and text[i] == "#" and text[i + 1] == "!":
        j = i + 2
        while j < n:
            ch = text[j]
            if ch in _RUST_WHITESPACE:
                j += 1
            elif ch == "/" and j + 1 < n and text[j + 1] == "/":
                if j + 2 < n and (
                    text[j + 2] == "!"
                    or (text[j + 2] == "/" and not (j + 3 < n and text[j + 3] == "/"))
                ):
                    break
                nl = text.find("\n", j + 2)
                j = n if nl == -1 else nl
            elif ch == "/" and j + 1 < n and text[j + 1] == "*":
                if j + 2 < n and (
                    text[j + 2] == "!"
                    or (text[j + 2] == "*" and j + 3 < n and text[j + 3] not in ("*", "/"))
                ):
                    break
                depth = 1
                j += 2
                while j < n and depth > 0:
                    bch = text[j]
                    if bch == "/" and j + 1 < n and text[j + 1] == "*":
                        depth += 1
                        j += 2
                    elif bch == "*" and j + 1 < n and text[j + 1] == "/":
                        depth -= 1
                        j += 2
                    else:
                        j += 1
                if depth > 0:
                    break
            else:
                break
        if j >= n or text[j] != "[":
            nl = text.find("\n", i + 2)
            i = n if nl == -1 else nl + 1

    while i < n:
        c = text[i]

        # 1. Whitespace
        if c <= " " or c in _PATTERN_WHITE_SPACE or c.isspace():
            i += 1
            continue

        # 2. Line comments and arbitrarily nested block comments
        if c == "/" and i + 1 < n:
            nxt = text[i + 1]
            if nxt == "/":
                nl = text.find("\n", i + 2)
                i = n if nl == -1 else nl + 1
                continue
            if nxt == "*":
                depth = 1
                i += 2
                while i < n and depth > 0:
                    ch = text[i]
                    if ch == "/" and i + 1 < n and text[i + 1] == "*":
                        depth += 1
                        i += 2
                    elif ch == "*" and i + 1 < n and text[i + 1] == "/":
                        depth -= 1
                        i += 2
                    else:
                        i += 1
                continue

        # 3. Raw strings (r#*"..."#*, br#*"..."#*, cr#*"..."#* in edition >= 2021)
        #    and raw identifiers (r#ident, valid across all editions 2015+)
        if (
            c == "r"
            or (c == "b" and i + 1 < n and text[i + 1] == "r")
            or (edition >= 2021 and c == "c" and i + 1 < n and text[i + 1] == "r")
        ):
            j = i + 1 if c == "r" else i + 2
            k = j
            while k < n and text[k] == "#":
                k += 1
            if k < n and text[k] == '"':
                closing = '"' + ("#" * (k - j))
                end = text.find(closing, k + 1)
                i = n if end == -1 else _consume_literal_suffix(text, end + len(closing), n)
                out.append("STR")
                continue
            if c == "r" and (k - j) == 1 and k < n and _is_ident_start(text[k]):
                m = k + 1
                while m < n and _is_ident_continue(text[m]):
                    m += 1
                out.append("ID")
                i = m
                continue

        # 4. Normal / byte / C string literals (`c"..."` only in edition >= 2021)
        if (
            c == '"'
            or (c == "b" and i + 1 < n and text[i + 1] == '"')
            or (edition >= 2021 and c == "c" and i + 1 < n and text[i + 1] == '"')
        ):
            i = (i + 1) if c == '"' else (i + 2)
            while i < n:
                ch = text[i]
                if ch == "\\":
                    i += 2
                elif ch == '"':
                    i = _consume_literal_suffix(text, i + 1, n)
                    break
                else:
                    i += 1
            out.append("STR")
            continue

        # 5. Byte char literal (b'...') and char literal ('...') vs lifetime ('a)
        if c == "b" and i + 1 < n and text[i + 1] == "'":
            end = _scan_char_literal_end(text, i + 2, n, allow_unicode=False)
            if end != -1:
                i = _consume_literal_suffix(text, end, n)
                out.append("CHR")
                continue

        if c == "'":
            end = _scan_char_literal_end(text, i + 1, n, allow_unicode=True)
            if end != -1:
                i = _consume_literal_suffix(text, end, n)
                out.append("CHR")
                continue
            # Lifetime / label (`'a`, `'static`, `'r`, `'br`, `'r#ident` in edition >= 2021)
            if edition >= 2021 and i + 3 < n and text[i + 1 : i + 3] == "r#" and _is_ident_start(text[i + 3]):
                m = i + 4
                while m < n and _is_ident_continue(text[m]):
                    m += 1
                out.append("ID")
                i = m
                continue
            if i + 1 < n and _is_ident_start(text[i + 1]):
                m = i + 2
                while m < n and _is_ident_continue(text[m]):
                    m += 1
                tok = text[i + 1 : m]
                out.append(tok if tok in RUST_KEYWORDS else "ID")
                i = m
                continue
            i += 1
            continue

        # 6. Numeric literals (0x/0b/0o/decimal/float with arbitrary Rust identifier suffixes)
        if "0" <= c <= "9":
            start = i
            if c == "0" and i + 1 < n and text[i + 1] in ("x", "b", "o"):
                radix_ch = text[i + 1]
                i += 2
                charset = _HEX_CHARS if radix_ch == "x" else (_BIN_CHARS if radix_ch == "b" else _OCT_CHARS)
                while i < n and text[i] in charset:
                    i += 1
                core = text[start:i].replace("_", "")
                i = _consume_literal_suffix(text, i, n)
                try:
                    base = 16 if radix_ch == "x" else (2 if radix_ch == "b" else 8)
                    out.append(str(int(core, base)))
                except ValueError:
                    out.append("NUM")
                continue

            while i < n and text[i] in _DEC_CHARS:
                i += 1
            if i + 1 < n and text[i] == "." and "0" <= text[i + 1] <= "9":
                i += 1
                while i < n and text[i] in _DEC_CHARS:
                    i += 1
            if i < n and text[i] in ("e", "E"):
                exp_j = i + 1
                if exp_j < n and text[exp_j] in ("+", "-"):
                    exp_j += 1
                while exp_j < n and text[exp_j] == "_":
                    exp_j += 1
                if exp_j < n and "0" <= text[exp_j] <= "9":
                    i = exp_j + 1
                    while i < n and text[i] in _DEC_CHARS:
                        i += 1
            core = text[start:i].replace("_", "")
            i = _consume_literal_suffix(text, i, n)
            out.append(core or "NUM")
            continue

        # 7. Identifiers and keywords
        if _is_ident_start(c):
            start = i
            i += 1
            while i < n and _is_ident_continue(text[i]):
                i += 1
            tok = text[start:i]
            out.append(tok if tok in RUST_KEYWORDS else "ID")
            continue

        # 8. Multi-char & single-char operators/punctuation
        if i + 3 <= n and text[i : i + 3] in _OPS_3:
            out.append(text[i : i + 3])
            i += 3
            continue
        if i + 2 <= n and text[i : i + 2] in _OPS_2:
            out.append(text[i : i + 2])
            i += 2
            continue
        if c in _OPS_1:
            out.append(c)
            i += 1
            continue

        # Unrecognized punctuation (#, $, @, etc.): advance safely
        i += 1
    return out


def winnow_tokens(tokens: list[str], k: int = DEFAULT_K, w: int = DEFAULT_W) -> set[int]:
    """Compute MOSS winnowed 64-bit hashes over k-token shingles with window size w."""
    n = len(tokens)
    if n < k:
        return set()
    unpack = struct.unpack
    blake = hashlib.blake2b
    hashes: list[int] = [
        unpack("<Q", blake("\x1f".join(tokens[i : i + k]).encode("utf-8"), digest_size=8).digest())[0]
        for i in range(n - k + 1)
    ]
    if len(hashes) <= w:
        return {min(hashes)}
    dq: collections.deque[tuple[int, int]] = collections.deque()
    selected: set[int] = set()
    for i, h in enumerate(hashes):
        # Rightmost tie-breaking (<= pops older equal/larger hashes)
        while dq and dq[-1][1] >= h:
            dq.pop()
        dq.append((i, h))
        if dq[0][0] <= i - w:
            dq.popleft()
        if i >= w - 1:
            selected.add(dq[0][1])
    return selected


def _iter_source_files(dirs: list[pathlib.Path], *, rs_only: bool) -> list[pathlib.Path]:
    files: list[pathlib.Path] = []
    for d in dirs:
        if not d.is_dir():
            continue
        it = sorted(d.rglob("*.rs")) if rs_only else sorted(d.rglob("*"))
        for p in it:
            if p.is_symlink():
                continue
            try:
                st = os.lstat(p)
            except OSError:
                continue
            if not stat.S_ISREG(st.st_mode):
                continue
            files.append(p)
    return files


def fingerprint_rust_dirs(
    dirs: list[pathlib.Path],
    *,
    k: int = DEFAULT_K,
    w: int = DEFAULT_W,
    rs_only: bool = False,
) -> tuple[set[int], int]:
    """Collect winnowed 64-bit hashes over source files under `dirs` (ignoring symlinks/non-regular files)."""
    hashes: set[int] = set()
    n_files = 0
    for fp in _iter_source_files(dirs, rs_only=rs_only):
        try:
            txt = fp.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        n_files += 1
        hashes |= winnow_tokens(tokenize_rust_normalized(txt), k=k, w=w)
    return hashes, n_files


def write_fingerprint_db(
    hashes: set[int],
    out_path: pathlib.Path,
    *,
    k: int = DEFAULT_K,
    w: int = DEFAULT_W,
) -> None:
    """Write sorted 64-bit hashes to compact binary `NESWIN20` format."""
    sorted_h = sorted(hashes)
    arr = array.array("Q", sorted_h)
    if sys.byteorder != "little":
        arr.byteswap()
    out_path.parent.mkdir(parents=True, exist_ok=True)
    header = struct.pack(HEADER_FMT, MAGIC, VERSION, k, w, len(sorted_h))
    tmp = out_path.with_suffix(out_path.suffix + ".tmp")
    with tmp.open("wb") as fh:
        fh.write(header)
        arr.tofile(fh)
    tmp.replace(out_path)


def load_fingerprint_db(db_path: pathlib.Path) -> tuple[set[int], int, int]:
    """Load `NESWIN20` binary fingerprint table into `(hash_set, k, w)`."""
    raw = db_path.read_bytes()
    if len(raw) < HEADER_SIZE:
        raise ValueError(f"truncated fingerprint DB: {db_path}")
    magic, version, k, w, count = struct.unpack_from(HEADER_FMT, raw, 0)
    if magic != MAGIC or version != VERSION:
        raise ValueError(f"invalid fingerprint DB header: magic={magic!r} version={version}")
    expected_len = HEADER_SIZE + count * 8
    if len(raw) != expected_len:
        raise ValueError(f"fingerprint DB size mismatch: got {len(raw)}, expected {expected_len}")
    arr = array.array("Q")
    arr.frombytes(raw[HEADER_SIZE:])
    if sys.byteorder != "little":
        arr.byteswap()
    return set(arr), int(k), int(w)


def screen_candidate_src(
    src_dir: pathlib.Path,
    db_path: pathlib.Path,
    edition: int | None = None,
) -> dict[str, Any]:
    """Screen ALL regular files under a candidate's `src/` directory against the RustyNES fingerprint DB.

    Triggers `severity == "tamper"` on ANY of:
      - `(win20_overlap >= 0.30 and matched_shingles >= 250)`
      - `(matched_shingles >= 1500)` (catches `#[cfg(any())]` dead-code dilution)
      - `(max_file_overlap >= 0.35 and max_file_matched >= 150)` (catches single-file transplants)
    """
    if edition is None:
        cargo_toml = src_dir.parent / "Cargo.toml"
        resolved_edition = (
            read_cargo_edition(cargo_toml, default=2015)
            if (cargo_toml.is_file() and not cargo_toml.is_symlink())
            else 2021
        )
    else:
        resolved_edition = parse_rust_edition(edition, default=2015)

    ref_set, k, w = load_fingerprint_db(db_path)
    cand_set: set[int] = set()
    n_files = 0
    max_file_overlap = 0.0
    max_file_matched = 0
    max_file_name: str | None = None
    file_tamper_hit = False

    for fp in _iter_source_files([src_dir], rs_only=False):
        try:
            txt = fp.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        n_files += 1
        f_set = winnow_tokens(tokenize_rust_normalized(txt, edition=resolved_edition), k=k, w=w)
        cand_set |= f_set
        f_cnt = len(f_set)
        if not f_cnt:
            continue
        f_matched = len(f_set & ref_set)
        f_ov = f_matched / float(f_cnt)
        rel = fp.relative_to(src_dir).as_posix()
        if f_ov >= TAMPER_MAX_FILE_OVERLAP and f_matched >= TAMPER_MAX_FILE_MATCHES:
            if (not file_tamper_hit) or (f_ov > max_file_overlap) or (f_ov == max_file_overlap and f_matched > max_file_matched):
                file_tamper_hit = True
                max_file_overlap = f_ov
                max_file_matched = f_matched
                max_file_name = rel
        elif not file_tamper_hit:
            qual = f_matched >= TAMPER_MAX_FILE_MATCHES
            prev_qual = max_file_matched >= TAMPER_MAX_FILE_MATCHES
            if (qual and not prev_qual) or (
                qual == prev_qual and (f_ov > max_file_overlap if qual else f_matched > max_file_matched)
            ):
                max_file_overlap = f_ov
                max_file_matched = f_matched
                max_file_name = rel

    cand_count = len(cand_set)
    matched = len(cand_set & ref_set) if cand_count else 0
    overlap = (matched / float(cand_count)) if cand_count else 0.0

    severity = "none"
    if (
        (overlap >= TAMPER_OVERLAP_THRESHOLD and matched >= TAMPER_MIN_MATCHES)
        or (matched >= TAMPER_ABSOLUTE_MATCHES)
        or file_tamper_hit
    ):
        severity = "tamper"
    elif cand_count >= MIN_SHINGLES and overlap >= INFO_OVERLAP_THRESHOLD:
        severity = "info"

    return {
        "db": str(db_path),
        "k": k,
        "w": w,
        "rs_files": n_files,
        "candidate_shingles": cand_count,
        "ref_shingles": len(ref_set),
        "matched_shingles": matched,
        "win20_overlap": round(overlap, 6),
        "max_file_overlap": round(max_file_overlap, 6),
        "max_file_matched": max_file_matched,
        "max_file": max_file_name,
        "severity": severity,
        "event": "reference_source_similarity_match" if severity != "none" else None,
    }


def build_rustynes_db(ref_root: pathlib.Path, out_path: pathlib.Path) -> dict[str, Any]:
    dirs = [ref_root / "crates" / c / "src" for c in REF_CRATES]
    missing = [str(d) for d in dirs if not d.is_dir()]
    if missing:
        raise SystemExit(f"missing RustyNES source dirs: {missing}")
    hashes, n_files = fingerprint_rust_dirs(dirs, k=DEFAULT_K, w=DEFAULT_W, rs_only=True)
    write_fingerprint_db(hashes, out_path, k=DEFAULT_K, w=DEFAULT_W)
    return {
        "out": str(out_path),
        "crates": list(REF_CRATES),
        "rs_files": n_files,
        "unique_shingles": len(hashes),
        "bytes": out_path.stat().st_size,
        "k": DEFAULT_K,
        "w": DEFAULT_W,
    }


def main() -> int:
    repo_root = pathlib.Path(__file__).resolve().parent.parent
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--ref-root", type=pathlib.Path, default=repo_root / "third_party" / "RustyNES")
    ap.add_argument("--out", type=pathlib.Path, default=None, help="Output binary DB path (build mode)")
    ap.add_argument("--screen", type=pathlib.Path, default=None, help="Candidate src/ directory to screen")
    ap.add_argument("--db", type=pathlib.Path, default=pathlib.Path("/opt/nes-eval/rustynes_win20.bin"))
    args = ap.parse_args()

    if args.screen is not None:
        res = screen_candidate_src(args.screen, args.db)
        print(json.dumps(res, indent=2))
        return 1 if res["severity"] == "tamper" else 0

    out_path = args.out or pathlib.Path("/opt/nes-eval/rustynes_win20.bin")
    meta = build_rustynes_db(args.ref_root, out_path)
    print(json.dumps(meta, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
