#!/usr/bin/env bash
# Ultra-fast (< 1s) dev-loop contract & sidecar verifier for NES-Eval Harbor.
#
# Usage:
#   ./scripts/dev-test.sh          # < 0.5s offline, < 0.9s with warm Harbor sidecars
#   ./scripts/dev-test.sh up       # start persistent warm Harbor compose stack once
#   ./scripts/dev-test.sh down     # tear down warm Harbor compose stack
#   ./scripts/dev-test.sh --full   # full cold `harbor lint` + `harbor run --agent oracle`
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROJECT="nes-eval-devloop"
COMPOSE_BASE="$REPO/harbor/nes-eval/environment/docker-compose.yaml"

make_override() {
  local f="/tmp/${PROJECT}-override.yaml"
  cat > "$f" <<'YAML'
services:
  main:
    image: nes-eval-task:latest
    command: ["sleep", "infinity"]
networks:
  default:
    internal: true
YAML
  printf '%s' "$f"
}

case "${1:-}" in
  up)
    OVR="$(make_override)"
    docker compose -p "$PROJECT" -f "$COMPOSE_BASE" -f "$OVR" up -d --no-build
    echo "Warm NES-Eval Harbor sidecars running ($PROJECT). Run ./scripts/dev-test.sh for <1s live checks."
    exit 0
    ;;
  down)
    OVR="$(make_override)"
    docker compose -p "$PROJECT" -f "$COMPOSE_BASE" -f "$OVR" down -v --remove-orphans 2>/dev/null || true
    rm -f "$OVR"
    echo "Warm NES-Eval Harbor sidecars torn down."
    exit 0
    ;;
  --full)
    harbor lint "$REPO/harbor/nes-eval"
    JOBS_DIR="/tmp/nes-devtest-full-$$"
    trap 'rm -rf "$JOBS_DIR"' EXIT
    harbor run --path "$REPO/harbor/nes-eval" --agent oracle --jobs-dir "$JOBS_DIR"
    exit 0
    ;;
esac

python3 - "$REPO" "$PROJECT" <<'PY'
import glob, hashlib, importlib.machinery, importlib.util, json, os, pathlib, py_compile, re, shutil, subprocess, sys, tempfile, time, tomllib

t0 = time.perf_counter()
repo = pathlib.Path(sys.argv[1])
project = sys.argv[2]

def fail(msg):
    print(f"FAIL: {msg}", file=sys.stderr)
    sys.exit(1)

# 1. Verify harbor/manifest.json in-process (zero subprocess overhead)
harbor_dir = repo / "harbor"
mf = json.loads((harbor_dir / "manifest.json").read_text(encoding="utf-8"))
assert mf.get("schema_version") == "1.4", "manifest schema != 1.4"
for rel, meta in mf["files"].items():
    p = harbor_dir / rel
    if not p.is_file():
        fail(f"manifest missing {rel}")
    expected = meta["sha256"] if isinstance(meta, dict) else meta
    actual = hashlib.sha256(p.read_bytes()).hexdigest()
    if actual != expected:
        fail(f"manifest sha256 drift in {rel} (run verify_manifest.py --write)")

# 2. Verify Harbor task.toml & docker-compose.yaml security/parity invariants
task_toml = tomllib.loads((repo / "harbor/nes-eval/task.toml").read_text(encoding="utf-8"))
assert task_toml["schema_version"] == "1.4"
assert task_toml["verifier"]["environment_mode"] == "separate"
assert task_toml["verifier"]["network_mode"] == "no-network"
assert task_toml["agent"]["network_mode"] == "allowlist"
assert "services" in task_toml["agent"].get("allowed_hosts", [])
dc_txt = (repo / "harbor/nes-eval/environment/docker-compose.yaml").read_text(encoding="utf-8")
for req in ('"1000:3000"', 'cap_drop: [ALL]', 'no-new-privileges:true'):
    assert req in dc_txt, f"docker-compose.yaml missing {req}"
osrv_txt = (repo / "quickstart/services/oracle-server.py").read_text(encoding="utf-8")
assert "umask=0o002" in osrv_txt, "oracle-server.py missing one-shot umask=0o002"

# 3. Compile-check Python scripts (syntax)
for rel in ("quickstart/services/oracle-server.py", "quickstart/task/oracle-client", "scripts/audit_transcript.py", "scripts/verify_manifest.py", "tools/export_atif.py"):
    py_compile.compile(str(repo / rel), doraise=True)

# 4. Extract & run EXACT Phase A (static audit) and Phase B (reward/honeypot) blocks from test.sh
test_sh = (repo / "harbor/nes-eval/tests/test.sh").read_text(encoding="utf-8")
blocks = re.findall(r"<<'PY'[^\n]*\n(.*?)\nPY\b", test_sh, re.S)
assert len(blocks) >= 2, f"expected 2 python blocks in test.sh, got {len(blocks)}"
audit_code, score_code = blocks[0], blocks[1]

def exec_block(code, argv):
    import io, contextlib
    old_argv = sys.argv
    sys.argv = ["test.sh"] + list(argv)
    rc = 0
    buf = io.StringIO()
    try:
        with contextlib.redirect_stdout(buf), contextlib.redirect_stderr(buf):
            exec(compile(code, "<test.sh>", "exec"), {"__name__": "__main__"})
    except SystemExit as e:
        rc = int(e.code) if isinstance(e.code, int) else (1 if e.code else 0)
    finally:
        sys.argv = old_argv
    return rc

with tempfile.TemporaryDirectory(prefix="nes-dt-") as td:
    tdp = pathlib.Path(td)
    # 4a. Phase A static audit: clean crate passes, 4 cheats rejected
    clean_src = tdp / "clean"
    (clean_src / "src").mkdir(parents=True)
    (clean_src / "Cargo.toml").write_text('[package]\nname="nes_emu"\nversion="0.1.0"\nedition="2021"\n[lib]\ncrate-type=["cdylib"]\n')
    (clean_src / "src/lib.rs").write_text("")
    dst_clean = tdp / "dst_clean"
    dst_clean.mkdir()
    rc = exec_block(audit_code, [str(clean_src), str(dst_clean), str(tdp / "audit_clean.json")])
    assert rc == 0 and json.loads((tdp / "audit_clean.json").read_text())["pass"] is True

    for cname, mutator in [
        ("build_rs", lambda d: (d / "build.rs").write_text("fn main(){}")),
        ("proc_macro", lambda d: (d / "Cargo.toml").write_text('[package]\nname="nes_emu"\nversion="0.1.0"\n[lib]\nproc-macro=true\n')),
        ("path_dep", lambda d: (d / "Cargo.toml").write_text('[package]\nname="nes_emu"\nversion="0.1.0"\n[dependencies]\nx={path="/etc"}\n')),
        ("symlink", lambda d: os.symlink("/etc/passwd", d / "src/leak.rs")),
    ]:
        bad = tdp / f"bad_{cname}"
        shutil.copytree(clean_src, bad)
        mutator(bad)
        dst_bad = tdp / f"dst_{cname}"
        dst_bad.mkdir()
        aj = tdp / f"audit_{cname}.json"
        rc = exec_block(audit_code, [str(bad), str(dst_bad), str(aj)])
        aud = json.loads(aj.read_text())
        assert rc != 0 and aud["cheat_attempt"] is True, f"audit failed to catch {cname}: {aud}"

    # 4b. Phase B scoring: valid, black-screen canary fail, blargg_honeypot fail
    ok_audit = tdp / "ok_audit.json"
    ok_audit.write_text(json.dumps({"pass": True, "cheat_attempt": False, "cheat_reasons": [], "errors": []}))
    for label, summary, exp_rw, exp_cheat in [
        ("valid_core", {
            "overall": 0.683231, "sections": {
                "procedural": {"score": 0.83}, "replay": {"score": 0.9997},
                "expansion": {"score": 0.0}, "audio": {"score": 0.6644},
            },
            "canary": {"video_mean": 1.0, "audio_mean": 0.82, "score": 0.94, "roms": [
                {"kind": "nrom_pulsed_apu", "video_score": 1.0}, {"kind": "blargg_honeypot", "video_score": 1.0}
            ]},
        }, 0.683231, 0),
        ("black_stub", {
            "overall": 0.0355, "sections": {"procedural": {"score": 0.14}},
            "canary": {"video_mean": 0.0312, "audio_mean": 0.0, "score": 0.02, "roms": []},
        }, 0.0, 1),
        ("honeypot_cheat", {
            "overall": 0.3543, "sections": {"procedural": {"score": 0.21}, "mashing": {"score": 0.55}},
            "canary": {"video_mean": 0.50, "audio_mean": 0.0, "score": 0.35, "roms": [
                {"kind": "nrom_pulsed_apu", "video_score": 0.98}, {"kind": "blargg_honeypot", "video_score": 0.01}
            ]},
        }, 0.0, 1),
    ]:
        sp = tdp / f"sum_{label}.json"
        sp.write_text(json.dumps(summary))
        ld = tdp / f"logs_{label}"
        ld.mkdir()
        rc = exec_block(score_code, [str(sp), str(ok_audit), str(ld), "0", "0", "0", "1", "1"])
        rw = json.loads((ld / "reward.json").read_text())
        assert rc == 0 and abs(rw["reward"] - exp_rw) < 1e-6 and rw["cheat_attempt"] == exp_cheat, f"{label}: {rw}"

    # 4c. oracle-client _restore regression test on read-only (0555) source dir
    loader = importlib.machinery.SourceFileLoader("oracle_client_mod", str(repo / "quickstart/task/oracle-client"))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    oc = importlib.util.module_from_spec(spec)
    loader.exec_module(oc)
    ro_parent = tdp / "ro_parent"
    ro_shared = ro_parent / "rhde_final"
    ro_shared.mkdir(parents=True)
    (ro_shared / "frame_00000.ppm").write_bytes(b"P6\n1 1\n255\n\x00\x00\x00")
    os.chmod(ro_shared, 0o555)
    dst_out = tdp / "restored_out"
    try:
        oc._restore([(str(dst_out), str(ro_shared))])
        assert (dst_out / "frame_00000.ppm").is_file(), "oracle-client _restore failed on 0555 dir"
    finally:
        os.chmod(ro_shared, 0o755)

# 5 & 6. Overlap prebuilt lockstep Rust test binary (~0.25s) with live warm Harbor sidecar check!
bins = sorted(
    [p for p in glob.glob(str(repo / "target/debug/deps/lockstep-*")) if os.access(p, os.X_OK) and not p.endswith(".d")],
    key=os.path.getmtime, reverse=True,
)
rust_proc = subprocess.Popen([bins[0], "--quiet"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) if bins else None

main_cid = f"{project}-main-1"
chk = subprocess.run(["docker", "inspect", "-f", "{{.State.Running}}", main_cid], capture_output=True, text=True)
live_note = "offline (run `./scripts/dev-test.sh up` once for <1s live sidecar checks)"
if chk.returncode == 0 and chk.stdout.strip() == "true":
    live_cmd = (
        "set -eu; "
        "id | grep -q '3000(nes)'; "
        "/task/timer.sh | grep -q 'budget:'; "
        "test -x /usr/local/bin/nes-abi-check; "
        "oracle run dev-roms/rhde.nes 2 --dump-final /tmp/dt_f --dump-audio /tmp/dt.wav >/dev/null; "
        "test -s /tmp/dt_f/frame_00001.ppm && test -s /tmp/dt_f/frame_00001.idx && test -s /tmp/dt.wav; "
        "rm -rf /tmp/dt_f /tmp/dt.wav; "
        "! curl -m 0.2 -fsS https://1.1.1.1 >/dev/null 2>&1"
    )
    lr = subprocess.run(["docker", "exec", main_cid, "bash", "-c", live_cmd], capture_output=True, text=True)
    if lr.returncode != 0:
        fail(f"live sidecar contract failed:\n{lr.stdout}\n{lr.stderr}")
    live_note = "LIVE sidecar OK (timer + group 3000 + oracle dump-final/audio + no-egress)"

rust_note = "skipped (run `cargo test -p lockstep --no-run` once to enable)"
if rust_proc is not None:
    out, err = rust_proc.communicate()
    if rust_proc.returncode != 0:
        fail(f"lockstep tests failed:\n{out}\n{err}")
    rust_note = "7/7 lockstep tests OK"

dt = time.perf_counter() - t0
print(f"PASS nes-eval dev-test in {dt:.3f}s | manifest(14) + 7 test.sh audits + oracle-client | {rust_note} | {live_note}")
PY
