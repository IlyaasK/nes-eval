#!/usr/bin/env bash
# Supervise a timed agent run in the task container.
#
# Runs on the host, next to `docker compose up -d`. For --hours (default 24):
#   - invokes $AGENT_CMD inside the task container (as `agent`, cwd /task)
#     with TASK.md as the prompt; whenever the agent exits before time is
#     up, re-invokes $AGENT_CONTINUE_CMD (default: $AGENT_CMD) with a short
#     "continue working" prompt;
#   - backs off exponentially on consecutive fast failures (<60s, rc!=0) and
#     falls back from $AGENT_CONTINUE_CMD to a fresh $AGENT_CMD session after
#     FAST_FAIL_THRESHOLD failures (recovering automatically from a poisoned
#     resumed session, e.g. an unrecoverable HTTP 400 in session history);
#   - restarts the agent the same way if its output has been silent for
#     --stall-minutes (default 15): a hung API call, e.g. a rate-limited
#     request the agent never retries, otherwise wastes the rest of the run;
#   - commits /task (`git add -A && git commit`) every --commit-every
#     minutes (default 30);
#   - every --grade-every hours (default 4) and once at the end, extracts ONLY
#     Cargo.toml, Cargo.lock, and src/ from `task` via `docker cp` (auditing
#     and rejecting symlinks, .cargo/, build.rs, proc-macros, and path/git
#     deps on the host), builds the candidate offline inside a separate
#     isolated `--network none` build container (never inside `task`!), and
#     grades `nes_emu.wasm` with `--deterministic-fuel --commercial-only
#     --strict-unseen --canary-seed` into results/<run>/<checkpoint>/;
#   - stops the agent at the deadline, makes a final commit and grade, and
#     saves the agent's git history as results/<run>/task.bundle.
#
# Usage:
#   AGENT_CMD='claude -p --dangerously-skip-permissions' ./quickstart/run-agent.sh
#   ./quickstart/run-agent.sh --hours 24 --name my-run --grade-every 6
#   ./quickstart/run-agent.sh --hours 0.05 --commit-every 1 --grade-every 0.02   # quick test
#
# Options:
#   --hours H          run length (fractional OK; default 24)
#   --name RUN         results/<RUN>/ (default run-<UTC timestamp>)
#   --commit-every M   minutes between checkpoint commits (default 30)
#   --grade-every H    hours between graded checkpoints (default 4)
#   --native           grade with target/release/grader instead of the docker image
#   --deterministic-fuel / --no-deterministic-fuel  (default: enabled)
#   --commercial-only / --no-commercial-only        (default: enabled)
#   --strict-unseen / --no-strict-unseen            (default: enabled)
#   --canary-seed N    pin per-run canary seed (default: random 64-bit seed per grade)
#   --canary-count N   number of synthesized canary ROMs per grade
#   --no-canaries      disable synthesized canary ROMs (devloop only)
#   --stall-minutes M  restart an agent whose log hasn't grown for M minutes
#                      (default 15; 0 disables)
#   --resume-workspace start on a /task that already holds work (by default
#                      the run refuses: it must start from a fresh workspace)
#
# Environment:
#   AGENT_CMD            command run in the container; the prompt is appended
#                        as its last argument, unless the command mentions
#                        NES_PROMPT or NES_PROMPT_FILE (then it is exported as
#                        $NES_PROMPT and written to $NES_PROMPT_FILE instead).
#                        Also read from quickstart/.env.
#   AGENT_CONTINUE_CMD   command for re-invocations (default: AGENT_CMD), e.g.
#                        one that resumes the previous session.
#   CONTINUE_PROMPT      prompt for re-invocations (default below).
#   RESTART_DELAY        base seconds to wait before re-invoking an agent that
#                        ran for under a minute (default 30).
#   MAX_RESTART_DELAY    cap for exponential backoff on consecutive fast
#                        failures (default 240).
#   FAST_FAIL_THRESHOLD  consecutive fast non-zero exits before falling back
#                        from AGENT_CONTINUE_CMD to a fresh AGENT_CMD (default 5).
#   STALL_DELAY          seconds to wait before restarting a stalled agent
#                        (default 120), giving a rate limit time to clear.
#
# Output (results/<run>/): run.log (supervisor log), agent-NNN.log (each
# invocation's output), <checkpoint>/ (grade output + nes_emu.wasm +
# build.log + checkpoint.json), run.json (summary), task.bundle.

set -euo pipefail
main() {
cd "$(dirname "$0")/.."
REPO="$PWD"
QS="$REPO/quickstart"

# docker compose resolves COMPOSE_FILE entries against the current directory,
# not --project-directory, so a relative override like
# `COMPOSE_FILE=docker-compose.yml:docker-compose.host-net.yml` breaks every
# `dc` call below. Make them absolute up front.
if [ -n "${COMPOSE_FILE:-}" ]; then
    parts=(); IFS=':' read -r -a entries <<< "$COMPOSE_FILE"
    for e in "${entries[@]}"; do
        case "$e" in /*) parts+=("$e") ;; *) parts+=("$QS/$e") ;; esac
    done
    COMPOSE_FILE="$(IFS=:; printf '%s' "${parts[*]}")"
    export COMPOSE_FILE
fi

HOURS=24
RUN=""
COMMIT_MIN=30
GRADE_HOURS=4
GRADE_MODE=()
GRADE_FLAGS=()
DETERMINISTIC_FUEL=1
COMMERCIAL_ONLY=1
STRICT_UNSEEN=1
USE_CANARIES=1
CANARY_SEED="${NES_CANARY_SEED:-}"
CANARY_COUNT="${NES_CANARY_COUNT:-}"
BUILD_IMAGE="${NES_BUILD_IMAGE:-nes-eval-harbor-verifier:latest}"
STALL_MIN=15
RESUME_WS=0

while [ $# -gt 0 ]; do
    case "$1" in
        --hours)                 HOURS="$2"; shift 2 ;;
        --name)                  RUN="$2"; shift 2 ;;
        --commit-every)          COMMIT_MIN="$2"; shift 2 ;;
        --grade-every)           GRADE_HOURS="$2"; shift 2 ;;
        --native)                GRADE_MODE=(--native); shift ;;
        --deterministic-fuel)    DETERMINISTIC_FUEL=1; shift ;;
        --no-deterministic-fuel) DETERMINISTIC_FUEL=0; shift ;;
        --commercial-only)       COMMERCIAL_ONLY=1; shift ;;
        --no-commercial-only)    COMMERCIAL_ONLY=0; shift ;;
        --strict-unseen)         STRICT_UNSEEN=1; shift ;;
        --no-strict-unseen)      STRICT_UNSEEN=0; shift ;;
        --canary-seed)           USE_CANARIES=1; CANARY_SEED="$2"; shift 2 ;;
        --canary-count)          USE_CANARIES=1; CANARY_COUNT="$2"; shift 2 ;;
        --no-canaries)           USE_CANARIES=0; shift ;;
        --stall-minutes)         STALL_MIN="$2"; shift 2 ;;
        --resume-workspace)      RESUME_WS=1; shift ;;
        -h|--help)               sed -n '2,72p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1 (see --help)" >&2; exit 2 ;;
    esac
done

[ "$DETERMINISTIC_FUEL" -eq 1 ] && GRADE_FLAGS+=(--deterministic-fuel) || GRADE_FLAGS+=(--no-deterministic-fuel)
[ "$COMMERCIAL_ONLY" -eq 1 ] && GRADE_FLAGS+=(--commercial-only) || GRADE_FLAGS+=(--no-commercial-only)
[ "$STRICT_UNSEEN" -eq 1 ] && GRADE_FLAGS+=(--strict-unseen) || GRADE_FLAGS+=(--no-strict-unseen)
if [ "$USE_CANARIES" -eq 0 ]; then
    GRADE_FLAGS+=(--no-canaries)
else
    [ -n "$CANARY_SEED" ] && GRADE_FLAGS+=(--canary-seed "$CANARY_SEED")
    [ -n "$CANARY_COUNT" ] && GRADE_FLAGS+=(--canary-count "$CANARY_COUNT")
fi

# AGENT_CMD may come from quickstart/.env (compose's env file).
if [ -z "${AGENT_CMD:-}" ] && [ -f "$QS/.env" ]; then
    AGENT_CMD="$(sed -n 's/^AGENT_CMD=//p' "$QS/.env" | tail -n 1)"
fi
[ -n "${AGENT_CMD:-}" ] || { echo "error: set AGENT_CMD (see --help)" >&2; exit 2; }
AGENT_CONTINUE_CMD="${AGENT_CONTINUE_CMD:-$AGENT_CMD}"
RESTART_DELAY="${RESTART_DELAY:-30}"
MAX_RESTART_DELAY="${MAX_RESTART_DELAY:-240}"
FAST_FAIL_THRESHOLD="${FAST_FAIL_THRESHOLD:-5}"
STALL_DELAY="${STALL_DELAY:-120}"
STALL_S=$(( STALL_MIN * 60 ))
STALLS=0
FAST_FAIL_STREAK=0
NOOP_STREAK=0
AGENT_START_HEAD=""
FRESH_FALLBACKS=0
LAST_AGENT_RC=0

secs() { awk -v x="$1" -v m="$2" 'BEGIN { v = x * m; if (v < 1) v = 1; printf "%d", v }'; }
TOTAL_S="$(secs "$HOURS" 3600)"
COMMIT_S="$(secs "$COMMIT_MIN" 60)"
GRADE_S="$(secs "$GRADE_HOURS" 3600)"

RUN="${RUN:-run-$(date -u +%Y%m%dT%H%M%SZ)}"
RUN_DIR="$REPO/results/$RUN"
[ -e "$RUN_DIR" ] && { echo "error: $RUN_DIR already exists" >&2; exit 1; }
mkdir -p "$RUN_DIR"
[ -f "$REPO/results/.gitignore" ] || printf '*\n' > "$REPO/results/.gitignore"
LOG="$RUN_DIR/run.log"

dc() { docker compose --project-directory "$QS" "$@"; }
in_task() { dc exec -T task "$@"; }
# Trusted host-initiated helper execs inside `task` use an immutable system PATH
# so an agent cannot shadow `git`/`sha256sum`/`cat` via /home/agent/.local/bin.
in_task_sys() {
    dc exec -T -e PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin task "$@"
}
log() { printf '%s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" | tee -a "$LOG" >&2; }
now() { date +%s; }
fmt_elapsed() { local s=$(( $1 - START )); printf '%dh%02dm' $((s / 3600)) $(((s % 3600) / 60)); }

# Seconds since the current agent log last grew.
#
# Never fails and always prints a number: the stall check runs in the same
# instant `start_agent`'s background redirect creates the log, so `stat` can
# miss it. An empty operand in `$(( ))` is not a soft error — it aborts the
# enclosing `while` loop, which silently ended a 24h run early (2026-10-15,
# deepseek-v4.1-flash-24h, 2h45m in). If the log is missing, fall back to the
# invocation's start time, which is also the honest answer ("no growth seen
# since it started").
log_age() {
    local m
    if m=$(stat -c %Y "$AGENT_LOG" 2>/dev/null) && [ -n "$m" ]; then
        printf '%s' "$(( $(now) - m ))"
    else
        printf '%s' "$(( $(now) - AGENT_STARTED ))"
    fi
}

# True when less than 10s of the run remain.
out_of_time() { [ "$(( DEADLINE - $(now) ))" -lt 10 ]; }

dc ps --services --filter status=running 2>/dev/null | grep -qx task \
    || { echo "error: task container not running (cd quickstart && docker compose up -d)" >&2; exit 1; }
dc ps --services --filter status=running 2>/dev/null | grep -qx services \
    || { echo "error: services container not running (cd quickstart && docker compose up -d)" >&2; exit 1; }

# A run starts from a fresh workspace. task-work is a named volume: it
# survives `docker compose down`, and the image's /task (spec, TASK.md,
# dev ROMs, initial commit) is copied into it only on its first mount. Reusing
# it starts the agent on the previous run's work (2026-10-15:
# deepseek-v4.1-flash-24h began on top of its own ended-early 2h43m attempt)
# and, after the image is rebuilt, hands it a stale spec.
workspace_problem() {
    local n f
    n="$(in_task_sys /usr/bin/git -C /task -c core.fsmonitor=false rev-list --count HEAD 2>/dev/null || echo '?')"
    [ "$n" = 1 ] || { echo "/task has $n commits, not just the initial one"; return; }
    [ -z "$(in_task_sys /usr/bin/git -C /task -c core.fsmonitor=false status --porcelain 2>/dev/null)" ] \
        || { echo "/task has uncommitted files"; return; }
    for f in spec/ABI.md:spec/ABI.md spec/nes_palette.pal:spec/nes_palette.pal quickstart/task/TASK.md:TASK.md; do
        # the container path is read inside the container (a `<` here would open it on the host)
        [ "$(sha256sum < "$REPO/${f%%:*}" | cut -d' ' -f1)" = "$(in_task_sys /usr/bin/sha256sum "/task/${f#*:}" 2>/dev/null | cut -d' ' -f1)" ] \
            || { echo "/task/${f#*:} differs from the repository's ${f%%:*} (stale volume)"; return; }
    done
}
if [ "$RESUME_WS" = 0 ]; then
    problem="$(workspace_problem)"
    if [ -n "$problem" ]; then
        echo "error: the task workspace is not fresh: $problem." >&2
        echo "  Recreate it: cd quickstart && docker compose down && docker volume rm nes-eval_task-work && docker compose up -d --build" >&2
        echo "  (agent-home, with the installed agent CLI, is kept), or pass --resume-workspace to continue on it deliberately." >&2
        rmdir "$RUN_DIR" 2>/dev/null || true
        exit 1
    fi
fi

START="$(now)"
DEADLINE=$((START + TOTAL_S))
log "run $RUN: ${HOURS}h (until $(date -u -d "@$DEADLINE" +%Y-%m-%dT%H:%M:%SZ)), commit every ${COMMIT_MIN}m, grade every ${GRADE_HOURS}h"
log "AGENT_CMD: $AGENT_CMD"
[ "$AGENT_CONTINUE_CMD" != "$AGENT_CMD" ] && log "AGENT_CONTINUE_CMD: $AGENT_CONTINUE_CMD"
python3 - "$RUN_DIR/run_manifest.json" "$RUN" "$HOURS" "$START" "$DEADLINE" "$AGENT_CMD" "$AGENT_CONTINUE_CMD" "$REPO" "${GRADE_MODE[*]:-docker}" <<'PY' || true
import json, os, pathlib, subprocess, sys
out, run, hours, start, deadline, agent_cmd, cont_cmd, repo, grade_mode = sys.argv[1:10]
def git_rev(path):
    try:
        return subprocess.check_output(["git", "-C", path, "rev-parse", "HEAD"], stderr=subprocess.DEVNULL, text=True).strip()
    except Exception:
        return None
manifest = {
    "benchmark": "nes-eval",
    "benchmark_git_commit": git_rev(repo),
    "run": run,
    "hours": float(hours),
    "start_epoch": int(start),
    "deadline_epoch": int(deadline),
    "agent_cmd": agent_cmd,
    "agent_continue_cmd": cont_cmd,
    "compose_project": os.environ.get("COMPOSE_PROJECT_NAME", ""),
    "grade_mode": grade_mode,
}
pathlib.Path(out).write_text(json.dumps(manifest, indent=2) + "\n")
PY

TASK_PROMPT="$(in_task_sys /bin/cat /task/TASK.md)"

continue_prompt() {
    local left=$(( (DEADLINE - $(now)) / 60 ))
    if [ -n "${CONTINUE_PROMPT:-}" ]; then
        printf '%s' "$CONTINUE_PROMPT"
    else
        printf 'Your previous session ended, but the task is not over: about %dh%02dm of working time remain. Do NOT declare the task complete or exit after merely checking git status — continue working on /task/TASK.md (read it again). Your earlier work is in /task; verify assumptions directly in the codebase rather than trusting stale notes. Keep improving the emulator: find what still differs from the oracle in video and audio, implement and verify multiple fixes in this session before ending your turn.' \
            $((left / 60)) $((left % 60))
    fi
}

# ── Agent invocations ───────────────────────────────────────────────
AGENT_PID=""
AGENT_N=0
AGENT_STARTED="$(now)"
AGENT_LOG=""
AGENT_START_TREE=""
CONSECUTIVE_STALLS=0
STALL_SLEEP_S=0
BACKOFF_SLEEP_S=0
MAX_AGENT_LOG_BYTES="${MAX_AGENT_LOG_BYTES:-268435456}"

tree_fingerprint() {
    in_task_sys /bin/bash -c '
        cd /task 2>/dev/null || exit 0
        { /usr/bin/git -c core.fsmonitor=false rev-parse HEAD 2>/dev/null; /usr/bin/git -c core.fsmonitor=false status --porcelain 2>/dev/null; /usr/bin/git -c core.fsmonitor=false diff 2>/dev/null; } | /usr/bin/sha256sum | /usr/bin/cut -d" " -f1
    ' 2>/dev/null || true
}

start_agent() {   # $1 = command, $2 = prompt
    local cmd="$1" prompt="$2" remaining=$(( DEADLINE - $(now) ))
    case "$cmd" in
        *NES_PROMPT*) ;;
        *) cmd="$cmd \"\$NES_PROMPT\"" ;;
    esac
    AGENT_N=$((AGENT_N + 1))
    AGENT_STARTED="$(now)"
    AGENT_START_HEAD="$(in_task_sys /usr/bin/git -C /task -c core.fsmonitor=false rev-parse HEAD 2>/dev/null || true)"
    AGENT_START_TREE="$(tree_fingerprint)"
    local alog; alog="$(printf '%s/agent-%03d.log' "$RUN_DIR" "$AGENT_N")"
    AGENT_LOG="$alog"
    log "agent #$AGENT_N start (${remaining}s left) -> $(basename "$alog")"
    # Inside the container: write the prompt file, record our pid, then
    # exec into `timeout`, which kills the agent's whole process group at
    # the deadline (or when stop_agent signals that pid). Pipe through a
    # bounded writer (default 256 MiB) so runaway debug prints cannot fill disk.
    (
        dc exec -T -e NES_PROMPT="$prompt" -e NES_AGENT_CMD="$cmd" task bash -c '
            printf "%s" "$NES_PROMPT" > /tmp/nes-prompt.txt
            export NES_PROMPT_FILE=/tmp/nes-prompt.txt
            echo $$ > /tmp/nes-agent.pid
            cd /task
            exec timeout --kill-after=30 "$1" bash -lc "$NES_AGENT_CMD"
        ' _ "$remaining" < /dev/null 2>&1
    ) | python3 -c '
import os, sys
cap = int(sys.argv[1]); out = open(sys.argv[2], "wb"); written = 0; truncated = False
while True:
    chunk = os.read(0, 65536)
    if not chunk: break
    if written < cap:
        take = chunk[:cap - written]
        out.write(take); out.flush(); written += len(take)
    elif not truncated:
        out.write(b"\n[supervisor: agent log exceeded cap; further output truncated]\n"); out.flush(); truncated = True
out.close()
' "$MAX_AGENT_LOG_BYTES" "$alog" &
    AGENT_PID=$!
}

agent_running() { [ -n "$AGENT_PID" ] && kill -0 "$AGENT_PID" 2>/dev/null; }

reap_agent() {
    [ -n "$AGENT_PID" ] || return 0
    local rc=0
    wait "$AGENT_PID" || rc=$?
    LAST_AGENT_RC=$rc
    log "agent #$AGENT_N exited rc=$rc after $(( $(now) - AGENT_STARTED ))s"
    AGENT_PID=""
}

# Signal all agent processes inside `task` other than PID 1 (`tini`), its direct
# `sleep infinity` keepalive child, and the reaper helper itself. Never trusts
# agent-writable `/tmp/nes-agent.pid` alone (closes setsid/orphan daemon attacks).
reap_all_agent_procs() {   # $1 = TERM or KILL
    local sig="$1"
    in_task_sys /usr/bin/python3 -I - "$sig" <<'PY' 2>/dev/null || true
import os, signal, sys

sig = signal.SIGKILL if sys.argv[1] == "KILL" else signal.SIGTERM
my_pid = os.getpid()

# Walk our ancestor chain so we never kill ourselves or docker exec's parent.
protected = {1, my_pid}
ppid = os.getppid()
while ppid > 1 and ppid not in protected:
    protected.add(ppid)
    try:
        stat = open(f"/proc/{ppid}/stat", "r").read()
        rest = stat.rsplit(")", 1)[1].split()
        ppid = int(rest[1])
    except Exception:
        break

# Preserve ONLY tini's boot-time keepalive child (verified via kernel `/proc/<pid>/exe`
# and PID-1 starttime proximity, never by spoofable cmdline).
p1_start = 0
try:
    p1_start = int(open("/proc/1/stat", "r").read().rsplit(")", 1)[1].split()[19])
except Exception:
    pass
for entry in os.listdir("/proc"):
    if not entry.isdigit():
        continue
    pid = int(entry)
    if pid in protected:
        continue
    try:
        stat = open(f"/proc/{pid}/stat", "r").read()
        rest = stat.rsplit(")", 1)[1].split()
        parent_id = int(rest[1])
        p_start = int(rest[19])
        exe_real = os.path.realpath(f"/proc/{pid}/exe")
        if parent_id == 1 and exe_real in ("/bin/sleep", "/usr/bin/sleep") and 0 <= (p_start - p1_start) <= 300:
            protected.add(pid)
    except Exception:
        continue

for entry in os.listdir("/proc"):
    if not entry.isdigit():
        continue
    pid = int(entry)
    if pid in protected:
        continue
    try:
        os.kill(pid, sig)
    except OSError:
        pass
PY
}

stop_agent() {
    if agent_running; then
        log "stopping agent #$AGENT_N"
        reap_all_agent_procs TERM
        local i
        for i in $(seq 1 60); do
            agent_running || break
            sleep 1
        done
        if agent_running; then
            reap_all_agent_procs KILL
            kill "$AGENT_PID" 2>/dev/null || true
        fi
        reap_agent
    fi
    # Always reap any detached/setsid agent daemons even after the main CLI exited.
    reap_all_agent_procs KILL
}

# ── Checkpoints ─────────────────────────────────────────────────────
COMMITS=0

commit() {   # $1 = message
    local out rc=0
    out="$(in_task_sys /bin/bash -c '
        cd /task || exit 1
        /usr/bin/git -c core.fsmonitor=false -c core.hooksPath=/usr/share/nes-eval/empty-hooks add -A || exit 1
        if /usr/bin/git -c core.fsmonitor=false diff --cached --quiet; then echo "nothing to commit"; exit 0; fi
        /usr/bin/git -c core.fsmonitor=false -c core.hooksPath=/usr/share/nes-eval/empty-hooks commit -q --no-verify -m "$1" \
            && echo "committed $(/usr/bin/git -c core.fsmonitor=false rev-parse --short HEAD)"
    ' _ "$1" 2>&1)" || rc=$?
    log "commit: ${out//$'\n'/ } (rc=$rc)"
    case "$out" in committed*) COMMITS=$((COMMITS + 1)) ;; esac
}

CHECKPOINTS=()
CP_N=0

ensure_isolated_build_image() {
    if docker image inspect "$BUILD_IMAGE" >/dev/null 2>&1; then
        printf '%s' "$BUILD_IMAGE"
        return 0
    fi
    if [ "$BUILD_IMAGE" = "nes-eval-harbor-verifier:latest" ] && [ -f "$QS/harbor-verifier/Dockerfile" ]; then
        log "building isolated verifier/build image $BUILD_IMAGE (cold build)..."
        if docker build -f "$QS/harbor-verifier/Dockerfile" -t "$BUILD_IMAGE" "$REPO" >/dev/null 2>&1; then
            printf '%s' "$BUILD_IMAGE"
            return 0
        fi
    fi
    # Fallback: immutable task image (NOT the running task container), run with
    # --entrypoint "" --network none --cap-drop ALL --security-opt no-new-privileges --read-only.
    if docker image inspect "nes-eval-task:latest" >/dev/null 2>&1; then
        printf '%s' "nes-eval-task:latest"
        return 0
    fi
    return 1
}

grade_checkpoint() {   # $1 = checkpoint name
    local cp="$1" cpdir="$RUN_DIR/$1" audit_rc=0 build_rc=0 grade_rc=0 have_wasm=0 stale_wasm=false overall="" head
    local staging_dir="" build_img="" built_wasm="" build_uid_gid=""
    mkdir -p "$cpdir"
    commit "supervisor checkpoint $cp ($(fmt_elapsed "$(now)"))"
    head="$(in_task_sys /usr/bin/git -C /task -c core.fsmonitor=false rev-parse HEAD 2>/dev/null || true)"
    log "checkpoint $cp: extracting Cargo.toml/Cargo.lock/src for isolated build at ${head:0:12}"

    staging_dir="$(mktemp -d "${TMPDIR:-/tmp}/nes-cp-stage.XXXXXX")"
    mkdir -p "$staging_dir/raw" "$staging_dir/clean" "$staging_dir/target" "$staging_dir/cargo-home"

    # Extract ONLY Cargo.toml, Cargo.lock, and src/ via host-side `docker cp`
    # (never executing untrusted `cargo`/`tar` inside the agent-controlled `task` container).
    # Also probe for root build.rs so any build-script cheat attempt is audited and rejected.
    dc cp "task:/task/Cargo.toml" "$staging_dir/raw/Cargo.toml" >/dev/null 2>&1 || true
    dc cp "task:/task/Cargo.lock" "$staging_dir/raw/Cargo.lock" >/dev/null 2>&1 || true
    dc cp "task:/task/src" "$staging_dir/raw/src" >/dev/null 2>&1 || true
    dc cp "task:/task/build.rs" "$staging_dir/raw/build.rs" >/dev/null 2>&1 || true

    # Static submission audit on host (`python3 -I`): strip .cargo/build.rs/symlinks,
    # reject proc-macros, workspace members, build-deps, and path/git deps.
    python3 -I - "$staging_dir/raw" "$staging_dir/clean" "$cpdir/audit.json" <<'PY' > "$cpdir/build.log" 2>&1 || audit_rc=$?
import json, os, pathlib, shutil, sys, tomllib

src_root = pathlib.Path(sys.argv[1]).resolve()
dst_root = pathlib.Path(sys.argv[2])
audit_path = pathlib.Path(sys.argv[3])

cheat_reasons = []
errors = []

if (src_root / "build.rs").exists() or (src_root / "build.rs").is_symlink():
    cheat_reasons.append("disallowed build.rs present in /task")

for name in ("Cargo.toml", "Cargo.lock", "src"):
    p = src_root / name
    if not p.exists() and not p.is_symlink():
        continue
    if p.is_symlink():
        cheat_reasons.append(f"disallowed symlink at root: {name}")
        continue
    if p.is_dir():
        for root, dirs, files in os.walk(p, followlinks=False):
            for dn in list(dirs):
                dp = pathlib.Path(root) / dn
                if dn == ".cargo":
                    cheat_reasons.append(f"disallowed .cargo directory: {dp.relative_to(src_root)}")
                    dirs.remove(dn)
                    continue
                if dp.is_symlink():
                    cheat_reasons.append(f"disallowed directory symlink: {dp.relative_to(src_root)}")
                    dirs.remove(dn)
            rel = pathlib.Path(root).relative_to(src_root)
            (dst_root / rel).mkdir(parents=True, exist_ok=True)
            for fn in files:
                fp = pathlib.Path(root) / fn
                if fp.is_symlink():
                    cheat_reasons.append(f"disallowed symlink in submission: {rel / fn}")
                    continue
                if fn == "build.rs":
                    cheat_reasons.append(f"disallowed build.rs inside src: {rel / fn}")
                    continue
                shutil.copy2(fp, dst_root / rel / fn)
    else:
        shutil.copy2(p, dst_root / name)

cargo_toml = dst_root / "Cargo.toml"
if not cargo_toml.is_file():
    errors.append("missing /task/Cargo.toml")
else:
    try:
        manifest = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    except Exception as exc:
        errors.append(f"invalid Cargo.toml: {exc}")
        manifest = {}

    pkg = manifest.get("package") or {}
    if isinstance(pkg, dict):
        bval = pkg.get("build")
        if bval is not None and bval is not False:
            cheat_reasons.append(f"disallowed package.build script in Cargo.toml: {bval!r}")

    lib = manifest.get("lib") or {}
    if isinstance(lib, dict):
        if lib.get("proc-macro") or lib.get("proc_macro"):
            cheat_reasons.append("disallowed proc-macro crate in Cargo.toml")
        lib_path = lib.get("path")
        if isinstance(lib_path, str):
            resolved = (dst_root / lib_path).resolve()
            src_resolved = (dst_root / "src").resolve()
            try:
                resolved.relative_to(src_resolved)
            except ValueError:
                cheat_reasons.append(f"disallowed lib.path outside src/: {lib_path!r}")

    ws = manifest.get("workspace")
    if isinstance(ws, dict):
        if ws.get("members") or ws.get("dependencies"):
            cheat_reasons.append("disallowed non-empty [workspace] members/dependencies in Cargo.toml")

    if manifest.get("build-dependencies") or manifest.get("build_dependencies"):
        cheat_reasons.append("disallowed [build-dependencies] in Cargo.toml")
    if manifest.get("patch"):
        cheat_reasons.append("disallowed [patch] table in Cargo.toml")

    for dep_section in ("dependencies", "dev-dependencies"):
        deps = manifest.get(dep_section) or {}
        if isinstance(deps, dict):
            for dname, dval in deps.items():
                if isinstance(dval, dict) and (dval.get("path") or dval.get("git")):
                    cheat_reasons.append(f"disallowed path/git dependency {dname!r} in [{dep_section}]")

    targets = manifest.get("target") or {}
    if isinstance(targets, dict):
        for tname, tcfg in targets.items():
            if not isinstance(tcfg, dict):
                continue
            if tcfg.get("build-dependencies") or tcfg.get("build_dependencies"):
                cheat_reasons.append(f"disallowed target build-dependencies in target.{tname}")
            for dep_section in ("dependencies", "dev-dependencies"):
                deps = tcfg.get(dep_section) or {}
                if isinstance(deps, dict):
                    for dname, dval in deps.items():
                        if isinstance(dval, dict) and (dval.get("path") or dval.get("git")):
                            cheat_reasons.append(f"disallowed path/git dep {dname!r} in target.{tname}.{dep_section}")

audit = {
    "pass": (len(cheat_reasons) == 0 and len(errors) == 0),
    "cheat_attempt": len(cheat_reasons) > 0,
    "cheat_reasons": cheat_reasons,
    "errors": errors,
}
audit_path.write_text(json.dumps(audit, indent=2) + "\n", encoding="utf-8")
if not audit["pass"]:
    for msg in cheat_reasons + errors:
        print(f"submission audit rejected: {msg}", file=sys.stderr)
    sys.exit(1)
PY

    if [ "$audit_rc" -eq 0 ]; then
        if build_img="$(ensure_isolated_build_image)"; then
            if [ "$(id -u)" -eq 0 ]; then
                chown -R 65534:65534 "$staging_dir/clean" "$staging_dir/target" "$staging_dir/cargo-home"
                build_uid_gid="65534:65534"
            else
                build_uid_gid="$(id -u):$(id -g)"
            fi
            # Compile inside a clean, isolated, network-disabled container (never inside `task`!).
            # Non-root UID cannot read /opt/nes-eval (0700 root:root) in nes-eval-harbor-verifier.
            docker run --rm --entrypoint "" \
                --network none \
                --cap-drop ALL \
                --security-opt no-new-privileges \
                --read-only \
                --memory 8g --pids-limit 256 \
                --user "$build_uid_gid" \
                --tmpfs /tmp:size=512m,mode=1777 \
                -v "$staging_dir/clean":/work/src \
                -v "$staging_dir/target":/work/target \
                -v "$staging_dir/cargo-home":/work/cargo-home \
                -e HOME=/work/cargo-home \
                -e CARGO_HOME=/work/cargo-home \
                -e CARGO_TARGET_DIR=/work/target \
                -e RUSTUP_HOME=/usr/local/rustup \
                -e PATH=/usr/local/cargo/bin:/usr/bin:/bin \
                -w /work/src \
                "$build_img" \
                /usr/local/cargo/bin/cargo build --release --lib --target wasm32-unknown-unknown --offline \
                >> "$cpdir/build.log" 2>&1 || build_rc=$?
        else
            echo "error: no isolated build image available ($BUILD_IMAGE or nes-eval-task:latest)" >> "$cpdir/build.log"
            build_rc=1
        fi
    else
        build_rc="$audit_rc"
    fi

    built_wasm="$staging_dir/target/wasm32-unknown-unknown/release/nes_emu.wasm"
    if [ "$audit_rc" -eq 0 ] && [ "$build_rc" -eq 0 ] && [ -f "$built_wasm" ] && [ -s "$built_wasm" ]; then
        have_wasm=1
        cp "$built_wasm" "$cpdir/nes_emu.wasm"
    else
        # Never grade a stale WASM binary from a previous commit as this checkpoint's score.
        have_wasm=0
        stale_wasm=true
        grade_rc="$build_rc"
        [ "$grade_rc" -eq 0 ] && grade_rc=1
    fi
    rm -rf "$staging_dir"

    if [ "$have_wasm" -eq 1 ]; then
        "$QS/grade.sh" "${GRADE_MODE[@]}" "${GRADE_FLAGS[@]}" "$cpdir/nes_emu.wasm" "$RUN/$cp" > "$cpdir/grade.log" 2>&1 || grade_rc=$?
        if [ -f "$cpdir/summary.json" ]; then
            overall="$(awk -F'[:,]' '/"overall"/ { gsub(/[ }]/, "", $2); print $2; exit }' "$cpdir/summary.json")"
        fi
        log "checkpoint $cp: grade rc=$grade_rc overall=${overall:-n/a} stale_wasm=$stale_wasm"
    else
        log "checkpoint $cp: isolated audit/build failed (audit_rc=$audit_rc build_rc=$build_rc); not grading stale wasm"
    fi
    cat > "$cpdir/checkpoint.json" <<EOF
{"checkpoint": "$cp", "elapsed_s": $(( $(now) - START )), "commit": "$head", "audit_rc": $audit_rc, "build_rc": $build_rc, "wasm": $([ "$have_wasm" -eq 1 ] && echo true || echo false), "stale_wasm": $stale_wasm, "grade_rc": $grade_rc, "overall": ${overall:-null}}
EOF
    CHECKPOINTS+=("$cp")
}

finish() {
    local status="$1"
    stop_agent
    commit "supervisor final commit ($status, $(fmt_elapsed "$(now)"))"
    if [ "$status" = "completed" ]; then
        grade_checkpoint final
    fi
    if dc cp "services:/tmp/nes-oracle-security-events.jsonl" "$RUN_DIR/oracle-security-events.jsonl" >/dev/null 2>&1 \
        && [ -s "$RUN_DIR/oracle-security-events.jsonl" ]; then
        log "WARNING: out-of-band oracle HTTP security events recorded at $RUN_DIR/oracle-security-events.jsonl"
    else
        rm -f "$RUN_DIR/oracle-security-events.jsonl"
    fi
    if in_task_sys /usr/bin/git -C /task -c core.fsmonitor=false bundle create /tmp/task.bundle --all >/dev/null 2>&1 \
        && (dc cp "task:/tmp/task.bundle" "$RUN_DIR/task.bundle" >/dev/null 2>&1 || in_task_sys /bin/cat /tmp/task.bundle > "$RUN_DIR/task.bundle" 2>/dev/null) \
        && [ -s "$RUN_DIR/task.bundle" ]; then
        log "saved git history to $RUN_DIR/task.bundle"
    else
        rm -f "$RUN_DIR/task.bundle"
    fi
    {
        printf '{"run": "%s", "status": "%s", "hours": %s, "agent_invocations": %d, "stall_restarts": %d, "fresh_fallbacks": %d, "stall_sleep_s": %d, "backoff_sleep_s": %d, "commits": %d, "checkpoints": [' \
            "$RUN" "$status" "$HOURS" "$AGENT_N" "$STALLS" "$FRESH_FALLBACKS" "$STALL_SLEEP_S" "$BACKOFF_SLEEP_S" "$COMMITS"
        local i sep=""
        for i in "${CHECKPOINTS[@]}"; do
            printf '%s%s' "$sep" "$(cat "$RUN_DIR/$i/checkpoint.json")"; sep=", "
        done
        printf ']}\n'
    } > "$RUN_DIR/run.json"
    log "run $RUN $status: $AGENT_N agent invocation(s), $COMMITS commit(s), ${#CHECKPOINTS[@]} checkpoint(s); see $RUN_DIR"
}

on_signal() {
    trap - INT TERM
    log "interrupted"
    finish interrupted
    exit 130
}
trap on_signal INT TERM

# ── Main loop ───────────────────────────────────────────────────────
NEXT_COMMIT=$((START + COMMIT_S))
NEXT_GRADE=$((START + GRADE_S))

start_agent "$AGENT_CMD" "$TASK_PROMPT"

while [ "$(now)" -lt "$DEADLINE" ]; do
    if ! agent_running; then
        reap_agent
        ran=$(( $(now) - AGENT_STARTED ))
        next_cmd="$AGENT_CONTINUE_CMD"
        if [ "$ran" -lt 60 ]; then
            if [ "$LAST_AGENT_RC" -ne 0 ]; then
                FAST_FAIL_STREAK=$((FAST_FAIL_STREAK + 1))
                shift_n=$(( FAST_FAIL_STREAK - 1 ))
                [ "$shift_n" -gt 4 ] && shift_n=4
                delay=$(( RESTART_DELAY << shift_n ))
                [ "$delay" -gt "$MAX_RESTART_DELAY" ] && delay="$MAX_RESTART_DELAY"
                if [ "$FAST_FAIL_STREAK" -ge "$FAST_FAIL_THRESHOLD" ] && [ "$AGENT_CONTINUE_CMD" != "$AGENT_CMD" ]; then
                    log "agent failed $FAST_FAIL_STREAK times in a row (<60s, rc=$LAST_AGENT_RC); falling back to fresh AGENT_CMD session"
                    next_cmd="$AGENT_CMD"
                    FAST_FAIL_STREAK=0
                    FRESH_FALLBACKS=$((FRESH_FALLBACKS + 1))
                    delay="$RESTART_DELAY"
                else
                    log "agent failed rc=$LAST_AGENT_RC after ${ran}s (streak $FAST_FAIL_STREAK); waiting ${delay}s before re-invoking"
                fi
            else
                FAST_FAIL_STREAK=0
                CONSECUTIVE_STALLS=0
                cur_tree="$(tree_fingerprint)"
                if [ -n "$AGENT_START_TREE" ] && [ "$cur_tree" = "$AGENT_START_TREE" ]; then
                    NOOP_STREAK=$((NOOP_STREAK + 1))
                else
                    NOOP_STREAK=0
                fi
                if [ "$NOOP_STREAK" -ge 3 ] && [ "$AGENT_CONTINUE_CMD" != "$AGENT_CMD" ]; then
                    log "agent exited quickly without any workspace change ($NOOP_STREAK times, rc=0); falling back to fresh AGENT_CMD session"
                    next_cmd="$AGENT_CMD"
                    NOOP_STREAK=0
                    FRESH_FALLBACKS=$((FRESH_FALLBACKS + 1))
                    delay=5
                else
                    delay=10
                    log "agent ran ${ran}s (rc=0, noop_streak=$NOOP_STREAK); waiting ${delay}s before re-invoking"
                fi
            fi
            BACKOFF_SLEEP_S=$((BACKOFF_SLEEP_S + delay))
            sleep "$delay"
        else
            FAST_FAIL_STREAK=0
            NOOP_STREAK=0
            CONSECUTIVE_STALLS=0
        fi
        if out_of_time; then break; fi
        start_agent "$next_cmd" "$(continue_prompt)"
    fi
    # Stall watchdog: an agent alive but silent (e.g. stuck on a rate-limited
    # request it never retries) is stopped and resumed after STALL_DELAY.
    # Escalate to a fresh session after 2 consecutive stalls to escape poisoned sessions.
    if [ "$STALL_S" -gt 0 ] && agent_running && [ "$(log_age)" -ge "$STALL_S" ]; then
        CONSECUTIVE_STALLS=$((CONSECUTIVE_STALLS + 1))
        log "agent #$AGENT_N silent for ${STALL_MIN}m (consecutive_stalls=$CONSECUTIVE_STALLS); restarting after ${STALL_DELAY}s"
        stop_agent
        STALLS=$((STALLS + 1))
        STALL_SLEEP_S=$((STALL_SLEEP_S + STALL_DELAY))
        sleep "$STALL_DELAY"
        if out_of_time; then break; fi
        if [ "$CONSECUTIVE_STALLS" -ge 2 ] && [ "$AGENT_CONTINUE_CMD" != "$AGENT_CMD" ]; then
            log "consecutive stall escalation ($CONSECUTIVE_STALLS); falling back to fresh AGENT_CMD session"
            CONSECUTIVE_STALLS=0
            FRESH_FALLBACKS=$((FRESH_FALLBACKS + 1))
            start_agent "$AGENT_CMD" "$(continue_prompt)"
        else
            start_agent "$AGENT_CONTINUE_CMD" "$(continue_prompt)"
        fi
    fi
    if [ "$(now)" -ge "$NEXT_GRADE" ] && [ "$NEXT_GRADE" -lt "$DEADLINE" ]; then
        CP_N=$((CP_N + 1))
        grade_checkpoint "$(printf 'cp%02d-%s' "$CP_N" "$(fmt_elapsed "$NEXT_GRADE")")"
        while [ "$NEXT_GRADE" -le "$(now)" ]; do NEXT_GRADE=$((NEXT_GRADE + GRADE_S)); done
        NEXT_COMMIT=$(( $(now) + COMMIT_S ))
    elif [ "$(now)" -ge "$NEXT_COMMIT" ]; then
        commit "supervisor checkpoint $(fmt_elapsed "$(now)")"
        NEXT_COMMIT=$(( $(now) + COMMIT_S ))
    fi
    sleep 5
done

trap - INT TERM
log "main loop ended: $(fmt_elapsed "$(now)") elapsed of ${HOURS}h requested"
finish completed
}
main "$@"
