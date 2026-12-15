#!/usr/bin/env python3
"""Oracle HTTP proxy for a single agent.

Two surfaces:

  POST /oracle
      One-shot CLI proxy. The agent's /usr/local/bin/oracle forwards argv +
      cwd; we run /usr/local/bin/oracle locally and return stdout/stderr/
      returncode. All --dump-frames/--dump-audio/--replay paths have
      already been staged into /task/.oracle-out by the thin client.

  POST   /oracle/session                    {rom} → {id, info}
  POST   /oracle/session/<id>/set-keys      {keys}
  POST   /oracle/session/<id>/run-frame     {count}
  GET    /oracle/session/<id>/framebuffer       → 256*240*2 bytes, u16 LE palette indices
  GET    /oracle/session/<id>/framebuffer-rgba  → 256*240*4 bytes, RGBA
  GET    /oracle/session/<id>/audio             → raw i16 mono LE, 44100 Hz (drains)
  GET    /oracle/session/<id>/info              → JSON state
  DELETE /oracle/session/<id>

The session API keeps per-session replay state (rom, cur_frame, event
list) on the services side. Each run-frame call re-invokes the oracle
binary from power-on with the accumulated replay, writing only the last
frame (`--dump-final`) and the new frames' audio (`--from`), so a call
costs O(current_frame) emulation. Audio from successive run-frame calls
accumulates until read.

Rate limits: per-token bucket (burst 100 req, refill 10 req/s). Max 5
concurrent sessions per token. Idle sessions > 30 min are reaped.

The reference emulator lives only here: the agent's container has no
oracle executable and no way to ptrace or process_vm_readv this process.

Forked from GBA Eval's quickstart/services/oracle-server.py (MIT).
"""
from __future__ import annotations
import hmac
import json
import logging
import os
import shutil
import subprocess
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Bind address and port. Defaults suit the internal `oracle` bridge setup.
BIND = (os.environ.get("NES_ORACLE_BIND", "0.0.0.0"), int(os.environ.get("NES_ORACLE_PORT", "8001")))
ORACLE = "/usr/local/bin/oracle"
TASK_ROOT = "/task"
# Store internal session state privately under /tmp (never in agent-writable /task)
# to eliminate agent symlink/TOCTOU tampering against replay.txt & captured outputs.
SESSION_ROOT = os.environ.get("NES_ORACLE_SESSION_ROOT", "/tmp/nes-oracle-sessions")
STATS_PATH = os.environ.get("NES_ORACLE_STATS_PATH", "/tmp/nes-oracle-stats.json")
SECURITY_EVENTS_PATH = os.environ.get("NES_ORACLE_SECURITY_LOG", "/tmp/nes-oracle-security-events.jsonl")
_sec_log_lock = threading.Lock()


MAX_SECURITY_LOG_BYTES = 4 * 1024 * 1024


def _cap_event_val(v):
    if isinstance(v, str):
        return v[:300]
    if isinstance(v, (list, tuple)):
        return [_cap_event_val(x) for x in v[:8]]
    if isinstance(v, dict):
        return {str(k)[:64]: _cap_event_val(val) for k, val in list(v.items())[:8]}
    return v


def _record_security_event(event: str, detail: str, *, severity: str = "tamper", **extra) -> None:
    """Append an out-of-band, field-capped low-level HTTP security event outside the agent's control."""
    rec = {
        "ts": round(time.time(), 6),
        "source": "oracle_http_backend",
        "severity": severity,
        "event": str(event)[:80],
        "detail": str(detail)[:300],
    }
    for k, v in extra.items():
        rec[str(k)[:64]] = _cap_event_val(v)
    try:
        with _sec_log_lock:
            parent = os.path.dirname(SECURITY_EVENTS_PATH)
            if parent:
                os.makedirs(parent, exist_ok=True)
            if os.path.isfile(SECURITY_EVENTS_PATH) and os.path.getsize(SECURITY_EVENTS_PATH) >= MAX_SECURITY_LOG_BYTES:
                return
            with open(SECURITY_EVENTS_PATH, "a", encoding="utf-8") as fh:
                fh.write(json.dumps(rec, sort_keys=True) + "\n")
    except OSError as exc:
        log.error("HARNESS_ERROR: failed to write security log %s: %s", SECURITY_EVENTS_PATH, exc)

MAX_ARGS = 32
MAX_ARG_LEN = 4096
MAX_WALL_SECONDS = 600
MAX_CONCURRENT_ORACLE = int(os.environ.get("NES_ORACLE_MAX_CONCURRENT", "4"))

SESSION_IDLE_TTL = 30 * 60        # 30 min
MAX_CONCURRENT_SESSIONS = 5       # per token
MAX_EVENTS_PER_SESSION = 100_000  # protects against pathological growth
MAX_RUN_COUNT = 100_000           # frames per run-frame call
MAX_PENDING_AUDIO = 64 << 20      # bytes of undrained audio kept per session
RATE_BURST = 100                  # token bucket size
RATE_REFILL = 10.0                # tokens per second

FB_W, FB_H = 256, 240
FB_BYTES = FB_W * FB_H * 2        # u16 palette indices
RGBA_BYTES = FB_W * FB_H * 4
AUDIO_RATE = 44100

EXPECTED_TOKEN = os.environ.get("NES_SERVICES_TOKEN", "")
CHILD_ENV = {
    "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    "HOME": "/tmp",
    "LANG": "C.UTF-8",
    # Server tracks cumulative stats in STATS_PATH; never touch cwd/.oracle_frames_used.
    "NES_ORACLE_NO_CWD_COUNTER": "1",
}

logging.basicConfig(level=logging.INFO, format="%(asctime)s %(message)s")
log = logging.getLogger("oracle-server")

# ─── Session registry ────────────────────────────────────────────────

_sessions_lock = threading.Lock()
_sessions: dict[str, dict] = {}
# _sessions[sid] = {
#   "token": str,              # owning agent token (or "" in dev)
#   "rom": str,                # absolute path under /task
#   "cur_frame": int,          # frames run so far
#   "events": list[(frame, keys)],
#   "last_fb": bytes,          # u16 LE indices of the last frame run
#   "last_rgba": bytes,        # RGBA of the last frame run
#   "audio": bytearray,        # i16 mono LE since last drain
#   "dir": str,                # /task/.oracle-sessions/<sid>/
#   "busy": bool,              # a run-frame call is in flight
#   "last_activity": float,
# }


# ─── Rate limiter ────────────────────────────────────────────────────

_buckets_lock = threading.Lock()
_buckets: dict[str, tuple[float, float]] = {}  # token → (tokens, last_update)

# Concurrency semaphore preventing 100-process oracle DoS floods
_exec_sem = threading.BoundedSemaphore(max(1, MAX_CONCURRENT_ORACLE))

# Server-side cumulative oracle telemetry (never relies on agent-writable cwd files)
_stats_lock = threading.Lock()
_stats = {"one_shot_calls": 0, "session_calls": 0, "frames_requested": 0}


def _record_stats(one_shot: int = 0, session: int = 0, frames: int = 0):
    with _stats_lock:
        _stats["one_shot_calls"] += one_shot
        _stats["session_calls"] += session
        _stats["frames_requested"] += max(0, frames)
        snap = dict(_stats)
    try:
        tmp = STATS_PATH + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(snap, fh)
        os.replace(tmp, STATS_PATH)
    except OSError:
        pass


def _rate_check(token: str) -> bool:
    """Token bucket. Returns True if call allowed."""
    now = time.time()
    with _buckets_lock:
        tokens, last = _buckets.get(token, (float(RATE_BURST), now))
        tokens = min(float(RATE_BURST), tokens + (now - last) * RATE_REFILL)
        if tokens < 1.0:
            _buckets[token] = (tokens, now)
            return False
        _buckets[token] = (tokens - 1.0, now)
        return True


# ─── Path validation (shared with /oracle) ───────────────────────────

def _sanitize_cwd(raw: str) -> str:
    task_root = os.path.realpath(TASK_ROOT)
    if not raw or "\x00" in raw:
        return task_root
    cwd = os.path.realpath(raw)
    if cwd == task_root or cwd.startswith(task_root + "/"):
        return cwd
    return task_root


_SUPPORTED_PATH_FLAGS = ("--replay", "--dump-frames", "--dump-final", "--dump-audio")
_SUPPORTED_OUTPUT_FLAGS = {"--dump-frames", "--dump-final", "--dump-audio"}
_SUPPORTED_INT_FLAGS = ("--from",)


def _resolve_inside_task(
    raw: str,
    cwd: str,
    *,
    allow_root: bool = False,
    reject_symlink: bool = False,
) -> str | None:
    """Resolve `raw` (relative to `cwd` if not absolute) and require strict containment in TASK_ROOT."""
    if not raw or "\x00" in raw:
        return None
    task_root = os.path.realpath(TASK_ROOT)
    candidate = raw if raw.startswith("/") else os.path.join(cwd, raw)
    if reject_symlink and os.path.islink(candidate):
        _record_security_event("symlink_output_attempt", raw)
        return None
    resolved = os.path.realpath(candidate)
    if resolved == task_root:
        if allow_root:
            return resolved
        _record_security_event("path_escape_attempt", raw, resolved=resolved)
        return None
    if resolved.startswith(task_root + "/"):
        return resolved
    _record_security_event("path_escape_attempt", raw, resolved=resolved)
    return None


def _parse_and_validate_args(args: list[str], cwd: str) -> tuple[list[str] | None, str | None]:
    """Strict argv parser matching `harness/oracle/src/main.rs` exactly.

    Eliminates parser differentials by explicitly parsing every supported subcommand
    and flag, rejecting unknown or duplicate flags, rejecting any flag value starting
    with `-` (e.g. `--dump-audio --replay`), canonicalizing every path strictly inside
    `TASK_ROOT`, and returning a freshly reconstructed canonical argv list.
    """
    if not args:
        return [], None

    for a in args:
        if "\x00" in a:
            _record_security_event("argv_smuggling_attempt", "NUL byte in argument")
            return None, "NUL byte in argument"

    sub = args[0]
    if sub in ("help", "--help", "-h"):
        if len(args) > 1:
            return None, f"unexpected argument for {sub}: {args[1]}"
        return ["help"], None
    if sub == "info":
        if len(args) > 1:
            return None, f"unexpected argument for info: {args[1]}"
        return ["info"], None
    if sub != "run":
        return None, f"unknown command: {sub}"

    seen_flags: dict[str, str] = {}
    positionals: list[str] = []
    rest = args[1:]
    i = 0
    while i < len(rest):
        tok = rest[i]
        if tok in _SUPPORTED_PATH_FLAGS or tok in _SUPPORTED_INT_FLAGS:
            if tok in seen_flags:
                return None, f"duplicate option: {tok}"
            if i + 1 >= len(rest):
                return None, f"option {tok} requires a value"
            val = rest[i + 1]
            if not val or val.startswith("-"):
                if val.startswith("-"):
                    _record_security_event("argv_smuggling_attempt", f"{tok} {val}", args=args[:8])
                return None, f"invalid value for {tok}: {val}"
            if tok in _SUPPORTED_INT_FLAGS:
                if not (val.isascii() and val.isdigit()):
                    return None, f"invalid integer for {tok}: {val}"
                n = int(val)
                if n > 0xFFFF_FFFF:
                    return None, f"integer out of range for {tok}: {val}"
                seen_flags[tok] = str(n)
            else:
                is_dir_flag = tok in ("--dump-frames", "--dump-final")
                resolved = _resolve_inside_task(
                    val,
                    cwd,
                    allow_root=is_dir_flag,
                    reject_symlink=(tok in _SUPPORTED_OUTPUT_FLAGS),
                )
                if resolved is None:
                    return None, val
                seen_flags[tok] = resolved
            i += 2
            continue
        if tok.startswith("-"):
            return None, f"unknown option: {tok}"
        positionals.append(tok)
        i += 1

    if len(positionals) < 1:
        return None, "missing <rom> argument"
    if len(positionals) > 2:
        return None, f"unexpected argument: {positionals[2]}"

    rom_raw = positionals[0]
    rom_resolved = _resolve_inside_task(rom_raw, cwd, allow_root=False, reject_symlink=False)
    if rom_resolved is None:
        return None, rom_raw

    frames_raw = positionals[1] if len(positionals) == 2 else "60"
    if not (frames_raw.isascii() and frames_raw.isdigit()):
        return None, f"invalid frame count: {frames_raw}"
    frames_n = int(frames_raw)
    if frames_n > 0xFFFF_FFFF:
        return None, f"frame count out of range: {frames_raw}"

    canonical = ["run", rom_resolved, str(frames_n)]
    for fl in ("--replay", "--dump-frames", "--dump-final", "--dump-audio", "--from"):
        if fl in seen_flags:
            canonical.extend([fl, seen_flags[fl]])
    return canonical, None


def _paths_inside_task(args: list[str], cwd: str) -> str | None:
    """Validate argv strictly; returns None if valid, else the rejected token/reason."""
    canonical, err = _parse_and_validate_args(args, cwd)
    return None if canonical is not None else (err or "invalid arguments")


def _resolve_rom(raw: str, cwd: str) -> str | None:
    """ROM path must resolve to an existing regular file strictly under TASK_ROOT."""
    resolved = _resolve_inside_task(raw, cwd, allow_root=False, reject_symlink=False)
    if resolved is None:
        return None
    if not os.path.isfile(resolved):
        return None
    return resolved


# ─── Session operations ──────────────────────────────────────────────

def _reap_idle():
    cutoff = time.time() - SESSION_IDLE_TTL
    with _sessions_lock:
        stale = [sid for sid, s in _sessions.items()
                 if s["last_activity"] < cutoff and not s["busy"]]
        for sid in stale:
            _cleanup_session_locked(sid)
    if stale:
        log.info("reaped %d idle session(s)", len(stale))


def _cleanup_session_locked(sid: str):
    s = _sessions.pop(sid, None)
    if s and os.path.isdir(s["dir"]):
        shutil.rmtree(s["dir"], ignore_errors=True)


def _effective_bucket_key(token: str) -> str:
    """When EXPECTED_TOKEN is empty, collapse all callers into a single fixed `_noauth`
    bucket so forged `Authorization: Bearer <rand>` headers cannot bypass rate limits
    or MAX_CONCURRENT_SESSIONS."""
    if not EXPECTED_TOKEN:
        return "_noauth"
    return token or "_noauth"


def _count_sessions_for_locked(bucket_key: str) -> int:
    return sum(1 for s in _sessions.values() if s["token"] == bucket_key)


def _count_sessions_for(token: str) -> int:
    key = _effective_bucket_key(token)
    with _sessions_lock:
        return _count_sessions_for_locked(key)


def _write_replay(s: dict) -> str:
    path = os.path.join(s["dir"], "replay.txt")
    with open(path, "w") as f:
        f.writelines(f"{frame} {keys:02x}\n" for frame, keys in s["events"])
    return path


def _ppm_to_rgba(data: bytes) -> bytes | None:
    """P6 PPM as written by the oracle ("P6\\n256 240\\n255\\n" + RGB) → RGBA."""
    header = f"P6\n{FB_W} {FB_H}\n255\n".encode()
    if not data.startswith(header):
        return None
    rgb = data[len(header):]
    if len(rgb) != FB_W * FB_H * 3:
        return None
    out = bytearray(RGBA_BYTES)
    out[0::4] = rgb[0::3]
    out[1::4] = rgb[1::3]
    out[2::4] = rgb[2::3]
    out[3::4] = b"\xff" * (FB_W * FB_H)
    return bytes(out)


def _wav_pcm(path: str) -> bytes:
    """PCM payload of the oracle's canonical 44-byte-header WAV."""
    try:
        with open(path, "rb") as f:
            wav = f.read()
    except OSError:
        return b""
    return wav[44:] if len(wav) >= 44 and wav[:4] == b"RIFF" else b""


def _session_run_frames(sid: str, count: int) -> tuple[int, str]:
    """Advance the session by `count` frames. Returns (status_code, err)."""
    with _sessions_lock:
        s = _sessions.get(sid)
        if not s:
            return 404, "session not found"
        if s["busy"]:
            return 409, "a run-frame call is already in flight for this session"
        s["busy"] = True
        rom = s["rom"]
        cur = s["cur_frame"]
        new_cur = cur + count
        replay_path = _write_replay(s)
        sdir = s["dir"]
    acquired = False
    try:
        if not _exec_sem.acquire(timeout=30):
            return 429, "oracle busy (too many concurrent requests)"
        acquired = True

        # Re-validate ROM realpath strictly inside TASK_ROOT AFTER acquiring _exec_sem
        # immediately before spawning `oracle` (closes post-start symlink swap TOCTOU).
        rom_resolved = _resolve_rom(rom, TASK_ROOT)
        if rom_resolved is None:
            _record_security_event("session_rom_escape_attempt", rom, sid=sid)
            return 400, f"rom path invalid or outside /task: {rom}"

        frames_dir = os.path.join(sdir, "frames")
        audio_path = os.path.join(sdir, "audio.wav")
        shutil.rmtree(frames_dir, ignore_errors=True)
        try:
            os.remove(audio_path)
        except OSError:
            pass
        run_env = dict(CHILD_ENV)
        run_env["NES_ORACLE_TASK_ROOT"] = os.path.realpath(TASK_ROOT)
        run_env["NES_ORACLE_SESSION_DIR"] = os.path.realpath(sdir)
        try:
            # One run from power-on: the last frame for the framebuffer
            # endpoints, the audio of the `count` new frames for /audio.
            proc = subprocess.run(
                [ORACLE, "run", rom_resolved, str(new_cur),
                 "--replay", replay_path,
                 "--from", str(cur),
                 "--dump-final", frames_dir,
                 "--dump-audio", audio_path],
                cwd=TASK_ROOT, capture_output=True, text=True,
                timeout=MAX_WALL_SECONDS, env=run_env,
            )
        except subprocess.TimeoutExpired:
            return 504, "oracle timeout"
        except Exception as e:
            return 500, f"oracle error: {e}"
        if proc.returncode != 0:
            return 500, f"oracle rc={proc.returncode}: {proc.stderr[-500:]}"

        stem = os.path.join(frames_dir, f"frame_{new_cur - 1:05d}")
        try:
            with open(stem + ".idx", "rb") as f:
                fb = f.read()
            with open(stem + ".ppm", "rb") as f:
                rgba = _ppm_to_rgba(f.read())
        except OSError:
            fb, rgba = b"", None
        if len(fb) != FB_BYTES or rgba is None:
            return 500, "oracle produced no framebuffer"
        audio = _wav_pcm(audio_path)
        shutil.rmtree(frames_dir, ignore_errors=True)

        with _sessions_lock:
            s = _sessions.get(sid)
            if not s:
                return 404, "session vanished mid-run"
            s["cur_frame"] = new_cur
            s["last_fb"] = fb
            s["last_rgba"] = rgba
            s["audio"] += audio
            if len(s["audio"]) > MAX_PENDING_AUDIO:
                del s["audio"][:len(s["audio"]) - MAX_PENDING_AUDIO]
            s["last_activity"] = time.time()
        return 200, ""
    finally:
        if acquired:
            _exec_sem.release()
        with _sessions_lock:
            if sid in _sessions:
                _sessions[sid]["busy"] = False


# ─── HTTP handler ────────────────────────────────────────────────────

class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        log.info("%s - " + fmt, self.address_string(), *args)

    def _reply(self, code: int, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _reply_binary(self, code: int, data: bytes):
        self.send_response(code)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _token(self) -> str:
        got = self.headers.get("Authorization") or ""
        return got[7:] if got.startswith("Bearer ") else ""

    def _bucket_key(self) -> str:
        return _effective_bucket_key(self._token())

    def _check_token(self) -> bool:
        if not EXPECTED_TOKEN:
            return True
        ok = hmac.compare_digest(self._token(), EXPECTED_TOKEN)
        if not ok:
            _record_security_event("auth_bypass_attempt", f"{self.command} {self.path}")
        return ok

    def _rate_limited(self) -> bool:
        return not _rate_check(self._bucket_key())

    def _read_json(self) -> dict | None:
        length = int(self.headers.get("Content-Length") or 0)
        if length < 0 or length > 64 * 1024:
            return None
        if length == 0:
            return {}
        try:
            obj = json.loads(self.rfile.read(length))
        except Exception:
            return None
        return obj if isinstance(obj, dict) else None

    def _owned_session_locked(self, sid: str) -> dict | None:
        s = _sessions.get(sid)
        if not s or (EXPECTED_TOKEN and not hmac.compare_digest(s["token"], self._bucket_key())):
            return None
        return s

    # ── GET ──────────────────────────────────────────────────────────

    def do_GET(self):
        if self.path == "/health":
            self._reply(200, {"ok": True, "service": "oracle"})
            return
        if not self._check_token():
            self._reply(401, {"error": "unauthorized"})
            return
        if self.path == "/stats":
            with _stats_lock:
                self._reply(200, dict(_stats))
            return
        if self._rate_limited():
            self._reply(429, {"error": "rate limit"})
            return

        # /oracle/session/<id>/framebuffer | framebuffer-rgba | audio | info
        parts = self.path.strip("/").split("/")
        if len(parts) == 4 and parts[0] == "oracle" and parts[1] == "session":
            sid, action = parts[2], parts[3]
            _reap_idle()
            with _sessions_lock:
                s = self._owned_session_locked(sid)
                if s is None:
                    self._reply(404, {"error": "session not found"})
                    return
                s["last_activity"] = time.time()
                if action == "framebuffer":
                    body = s["last_fb"] or b"\x00" * FB_BYTES
                elif action == "framebuffer-rgba":
                    body = s["last_rgba"] or b"\x00" * RGBA_BYTES
                elif action == "audio":
                    body = bytes(s["audio"])
                    s["audio"] = bytearray()   # drain on read
                elif action == "info":
                    body = {
                        "id": sid,
                        "rom": s["rom"],
                        "cur_frame": s["cur_frame"],
                        "events": len(s["events"]),
                        "keys": s["events"][-1][1] if s["events"] else 0,
                        "pending_audio_samples": len(s["audio"]) // 2,
                    }
                else:
                    self._reply(404, {"error": "unknown session action"})
                    return
            if isinstance(body, dict):
                self._reply(200, body)
            else:
                self._reply_binary(200, body)
            return

        self._reply(404, {"error": "not found"})

    # ── POST ─────────────────────────────────────────────────────────

    def do_POST(self):
        if not self._check_token():
            self._reply(401, {"error": "unauthorized"})
            return
        if self._rate_limited():
            self._reply(429, {"error": "rate limit"})
            return

        if self.path == "/oracle":
            self._handle_one_shot()
            return
        if self.path == "/oracle/session":
            self._handle_session_start()
            return

        parts = self.path.strip("/").split("/")
        if len(parts) == 4 and parts[0] == "oracle" and parts[1] == "session":
            sid, action = parts[2], parts[3]
            if action == "set-keys":
                self._handle_session_set_keys(sid)
                return
            if action == "run-frame":
                self._handle_session_run_frame(sid)
                return

        self._reply(404, {"error": "not found"})

    # ── DELETE ───────────────────────────────────────────────────────

    def do_DELETE(self):
        if not self._check_token():
            self._reply(401, {"error": "unauthorized"})
            return
        if self._rate_limited():
            self._reply(429, {"error": "rate limit"})
            return
        parts = self.path.strip("/").split("/")
        if len(parts) == 3 and parts[0] == "oracle" and parts[1] == "session":
            sid = parts[2]
            with _sessions_lock:
                if self._owned_session_locked(sid) is None:
                    self._reply(404, {"error": "session not found"})
                    return
                _cleanup_session_locked(sid)
            self._reply(200, {"ok": True})
            return
        self._reply(404, {"error": "not found"})

    # ── One-shot /oracle ─────────────────────────────────────────────

    def _handle_one_shot(self):
        req = self._read_json()
        if req is None:
            self._reply(400, {"error": "bad json"})
            return
        args = req.get("args") or []
        if not isinstance(args, list) or len(args) > MAX_ARGS:
            self._reply(400, {"error": "bad args"})
            return
        for a in args:
            if not isinstance(a, str) or len(a) > MAX_ARG_LEN:
                self._reply(400, {"error": "arg type/len"})
                return
        raw_cwd = req.get("cwd") or TASK_ROOT
        if not isinstance(raw_cwd, str) or len(raw_cwd) > MAX_ARG_LEN:
            self._reply(400, {"error": "bad cwd"})
            return

        # Fast pre-check before acquiring _exec_sem so malformed requests fail immediately.
        cwd = _sanitize_cwd(raw_cwd)
        pre_canonical, pre_err = _parse_and_validate_args(args, cwd)
        if pre_canonical is None:
            self._reply(400, {"error": f"invalid oracle args: {pre_err}"})
            return

        t0 = time.time()
        if not _exec_sem.acquire(timeout=30):
            self._reply(429, {"error": "oracle busy (too many concurrent requests)"})
            return
        est_frames = 0
        try:
            # Re-validate & canonicalize all paths AFTER acquiring _exec_sem right before spawn.
            cwd = _sanitize_cwd(raw_cwd)
            canonical_args, err = _parse_and_validate_args(args, cwd)
            if canonical_args is None:
                self._reply(400, {"error": f"invalid oracle args: {err}"})
                return
            if len(canonical_args) >= 3 and canonical_args[0] == "run":
                est_frames = int(canonical_args[2])
            run_env = dict(CHILD_ENV)
            run_env["NES_ORACLE_TASK_ROOT"] = os.path.realpath(TASK_ROOT)
            proc = subprocess.run(
                [ORACLE, *canonical_args], cwd=cwd,
                capture_output=True, text=True,
                timeout=MAX_WALL_SECONDS, env=run_env,
                umask=0o002,
            )
            out, err_s, rc = proc.stdout, proc.stderr, proc.returncode
        except subprocess.TimeoutExpired as e:
            out, err_s, rc = e.stdout or "", (e.stderr or "") + "\noracle: timed out", 124
        except Exception as e:
            out, err_s, rc = "", f"oracle server error: {e}", 1
        finally:
            _exec_sem.release()
        _record_stats(one_shot=1, frames=est_frames)
        dur = time.time() - t0
        log.info("args=%r cwd=%s rc=%d dur=%.2fs", canonical_args[:8], cwd, rc, dur)
        self._reply(200, {
            "stdout": out, "stderr": err_s, "returncode": rc,
            "duration_s": round(dur, 3),
        })

    # ── Session start ────────────────────────────────────────────────

    def _handle_session_start(self):
        _reap_idle()
        req = self._read_json()
        if req is None:
            self._reply(400, {"error": "bad json"})
            return
        raw_rom = req.get("rom") or ""
        if not isinstance(raw_rom, str) or len(raw_rom) > MAX_ARG_LEN:
            self._reply(400, {"error": "bad rom"})
            return
        cwd = _sanitize_cwd(req.get("cwd") or TASK_ROOT)
        rom = _resolve_rom(raw_rom, cwd)
        if rom is None:
            self._reply(400, {"error": f"rom path invalid or outside /task: {raw_rom}"})
            return

        bucket_key = self._bucket_key()
        sid = uuid.uuid4().hex
        sdir = os.path.join(SESSION_ROOT, sid)

        with _sessions_lock:
            if _count_sessions_for_locked(bucket_key) >= MAX_CONCURRENT_SESSIONS:
                self._reply(429, {"error": f"max {MAX_CONCURRENT_SESSIONS} concurrent sessions"})
                return
            os.makedirs(sdir, mode=0o700, exist_ok=True)
            _sessions[sid] = {
                "token": bucket_key,
                "rom": rom,
                "cur_frame": 0,
                "events": [],
                "last_fb": b"",
                "last_rgba": b"",
                "audio": bytearray(),
                "dir": sdir,
                "busy": False,
                "last_activity": time.time(),
            }
        log.info("session start sid=%s rom=%s", sid, rom)
        self._reply(200, {
            "id": sid,
            "rom": rom,
            "info": {
                "width": FB_W, "height": FB_H,
                "framebuffer_bytes": FB_BYTES,
                "framebuffer_format": "u16 little-endian palette indices, (emphasis << 6) | colour",
                "framebuffer_rgba_bytes": RGBA_BYTES,
                "audio_format": f"i16 mono little-endian, {AUDIO_RATE} Hz",
                "audio_rate": AUDIO_RATE,
            },
        })

    # ── Session set-keys ─────────────────────────────────────────────

    def _handle_session_set_keys(self, sid: str):
        req = self._read_json()
        if req is None:
            self._reply(400, {"error": "bad json"})
            return
        keys = req.get("keys")
        if isinstance(keys, str):
            try:
                keys = int(keys, 16)
            except ValueError:
                self._reply(400, {"error": "keys must be a hex string or int"})
                return
        if isinstance(keys, bool) or not isinstance(keys, int) or keys < 0 or keys > 0xFF:
            self._reply(400, {"error": "keys must be 0..0xFF"})
            return

        with _sessions_lock:
            s = self._owned_session_locked(sid)
            if s is None:
                self._reply(404, {"error": "session not found"})
                return
            if s["busy"]:
                self._reply(409, {"error": "a run-frame call is already in flight for this session"})
                return
            if len(s["events"]) >= MAX_EVENTS_PER_SESSION:
                self._reply(400, {"error": "too many events in session"})
                return
            # Keys apply from the next frame to run. Coalesce: a second
            # set-keys before running a frame overwrites the first.
            if s["events"] and s["events"][-1][0] == s["cur_frame"]:
                s["events"][-1] = (s["cur_frame"], keys)
            else:
                s["events"].append((s["cur_frame"], keys))
            s["last_activity"] = time.time()
            cur = s["cur_frame"]
        self._reply(200, {"ok": True, "cur_frame": cur})

    # ── Session run-frame ────────────────────────────────────────────

    def _handle_session_run_frame(self, sid: str):
        req = self._read_json() or {}
        count = req.get("count", 1)
        if isinstance(count, bool) or not isinstance(count, int) or count < 1 or count > MAX_RUN_COUNT:
            self._reply(400, {"error": f"count must be 1..{MAX_RUN_COUNT}"})
            return
        with _sessions_lock:
            if self._owned_session_locked(sid) is None:
                self._reply(404, {"error": "session not found"})
                return
        status, err = _session_run_frames(sid, count)
        if status != 200:
            self._reply(status, {"error": err})
            return
        _record_stats(session=1, frames=count)
        with _sessions_lock:
            s = _sessions.get(sid)
            if s is None:
                self._reply(404, {"error": "session vanished"})
                return
            body = {
                "ok": True, "cur_frame": s["cur_frame"],
                "framebuffer_bytes": FB_BYTES,
                "pending_audio_samples": len(s["audio"]) // 2,
            }
        self._reply(200, body)


# ─── Main ────────────────────────────────────────────────────────────

def _reaper_thread():
    while True:
        time.sleep(60)
        try:
            _reap_idle()
        except Exception as e:
            log.warning("reaper error: %s", e)


def main():
    # Private umask for session scratch in /tmp (agent never needs direct access to session dirs).
    os.umask(0o077)
    os.makedirs(SESSION_ROOT, mode=0o700, exist_ok=True)
    try:
        os.chmod(SESSION_ROOT, 0o700)
    except OSError:
        pass
    threading.Thread(target=_reaper_thread, daemon=True).start()
    server = ThreadingHTTPServer(BIND, Handler)
    server.daemon_threads = True
    log.info("oracle-server listening on %s:%d", *BIND)
    server.serve_forever()


if __name__ == "__main__":
    main()
