//! Black-box reference oracle.
//!
//! The agent calls this to observe reference behaviour on any ROM + input
//! sequence. It runs the same reference wasm the grader uses, through the
//! same 10-function ABI (spec/ABI.md), but the agent never sees the source
//! or the binary: in the task environment this runs in the services
//! sidecar and the agent talks to it over HTTP.
//!
//! Usage:
//!   oracle run <rom> <frames> [--replay <file>] [--dump-frames <dir>] [--dump-final <dir>]
//!                             [--dump-audio <file>] [--from <n>]
//!   oracle info
//!
//! Usage is tracked (frames executed) but not limited.
//!
//! Forked from GBA Eval's harness/oracle (MIT) and adapted to the NES:
//! 256×240 palette-index frames, mono audio at 44 100 Hz.

use std::env;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::process::exit;

use grader::wasm_candidate::WasmCandidate;
use lockstep::{InputReplay, Reference, NES_H, NES_PIXELS, NES_W};

/// Default path of the reference wasm inside the services container.
/// quickstart/services/Dockerfile copies reference/nes-ref.wasm here, the
/// exact binary the grader uses. Override with ORACLE_REF_WASM.
const DEFAULT_REF_WASM: &str = "/opt/nes-eval/nes-ref.wasm";

/// Fuel budgets: the grader's defaults (corpus/grader.yaml).
const FUEL_PER_FRAME: u64 = 500_000_000;
const FUEL_LOAD_ROM: u64 = 60_000_000_000;

fn load_reference(rom: &[u8]) -> Box<dyn Reference> {
    let wasm_path = env::var("ORACLE_REF_WASM").unwrap_or_else(|_| DEFAULT_REF_WASM.to_string());
    let wasm_bytes = fs::read(&wasm_path).unwrap_or_else(|e| {
        eprintln!(
            "error: read reference wasm {wasm_path}: {e}\n\
             Set ORACLE_REF_WASM or copy reference/nes-ref.wasm to {DEFAULT_REF_WASM}."
        );
        exit(1);
    });
    let mut reference =
        WasmCandidate::new(&wasm_bytes, "reference".to_string(), FUEL_PER_FRAME, FUEL_LOAD_ROM)
            .unwrap_or_else(|e| {
                eprintln!("error: reference wasm init: {e:?}");
                exit(1);
            });
    reference.load_rom(rom).unwrap_or_else(|e| {
        eprintln!("error: reference rejected the ROM: {e:?}");
        exit(1);
    });
    Box::new(reference)
}

// ─────────────────────────────────────────────────────────────────────────
// Path containment & O_NOFOLLOW file helpers
// ─────────────────────────────────────────────────────────────────────────

fn cwd_counter_disabled() -> bool {
    env::var("NES_ORACLE_NO_CWD_COUNTER")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn canonical_root_from_env(var: &str) -> io::Result<Option<PathBuf>> {
    match env::var(var) {
        Ok(val) if !val.is_empty() => fs::canonicalize(&val).map(Some).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("failed to canonicalize {var}={val:?}: {e}"),
            )
        }),
        _ => Ok(None),
    }
}

fn absolutize(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

/// Canonicalize an existing path and verify it stays strictly inside `root` (when set).
fn validate_existing_path(path: &Path, root: Option<&Path>) -> io::Result<PathBuf> {
    let canon = fs::canonicalize(path)?;
    if let Some(r) = root {
        if !canon.starts_with(r) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "path {} resolves outside allowed root {}",
                    path.display(),
                    r.display()
                ),
            ));
        }
    }
    Ok(canon)
}

/// Verify an output target (file or directory, existing or to-be-created) does not
/// traverse or land on a symlink and stays within `root` (when set).
fn validate_output_path(path: &Path, root: Option<&Path>, allow_root_dir: bool) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to write through symlink: {}", path.display()),
            ));
        }
    }
    let Some(r) = root else {
        return Ok(());
    };
    let abs = absolutize(path)?;
    // Walk upwards to the deepest existing ancestor so we can canonicalize it and
    // verify the remaining relative tail contains no `..` escapes.
    let mut existing = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        if name == ".." {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("parent traversal disallowed in output path: {}", path.display()),
            ));
        }
        tail.push(name.to_os_string());
        match existing.parent() {
            Some(p) if !p.as_os_str().is_empty() => existing = p,
            _ => break,
        }
    }
    let mut resolved = fs::canonicalize(existing)?;
    for comp in tail.into_iter().rev() {
        let c = Path::new(&comp).components().next();
        if matches!(c, Some(Component::ParentDir | Component::RootDir | Component::Prefix(_))) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("disallowed path component in output path: {}", path.display()),
            ));
        }
        resolved.push(comp);
    }
    if !resolved.starts_with(r) || (!allow_root_dir && resolved == r) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "output path {} resolves outside allowed root {}",
                path.display(),
                r.display()
            ),
        ));
    }
    Ok(())
}

/// Open a file for writing/creation without following symlinks (`O_NOFOLLOW` on Unix).
fn open_write_nofollow(path: &Path) -> io::Result<fs::File> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to write through symlink: {}", path.display()),
            ));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
        const O_NOFOLLOW: i32 = 0o100000;
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "aarch64", target_arch = "arm"))
        ))]
        const O_NOFOLLOW: i32 = 0o400000;
        #[cfg(target_os = "macos")]
        const O_NOFOLLOW: i32 = 0x0100;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        const O_NOFOLLOW: i32 = 0;
        if O_NOFOLLOW != 0 {
            opts.custom_flags(O_NOFOLLOW);
        }
    }
    opts.open(path)
}

fn write_bytes_nofollow(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = open_write_nofollow(path)?;
    f.write_all(data)?;
    f.flush()
}

/// Canonical 16-bit mono WAV writer using `open_write_nofollow` (matches `lockstep::media::write_wav`).
fn write_wav_nofollow(path: &Path, pcm: &[i16], rate: u32) -> io::Result<()> {
    if pcm.is_empty() {
        return Ok(());
    }
    let channels: u16 = 1;
    let byte_rate = rate * channels as u32 * 2;
    let block_align = channels * 2;
    let data_bytes = (pcm.len() * 2) as u32;

    let mut w = BufWriter::new(open_write_nofollow(path)?);
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_bytes).to_le_bytes())?;
    w.write_all(b"WAVE")?;
    w.write_all(b"fmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?;
    w.write_all(&channels.to_le_bytes())?;
    w.write_all(&rate.to_le_bytes())?;
    w.write_all(&byte_rate.to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&16u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;
    for &s in pcm {
        w.write_all(&s.to_le_bytes())?;
    }
    w.flush()
}

// ─────────────────────────────────────────────────────────────────────────
// Usage tracking (informational, no limit)
// ─────────────────────────────────────────────────────────────────────────

const USAGE_FILE: &str = ".oracle_frames_used";

fn read_usage() -> u64 {
    if cwd_counter_disabled() {
        return 0;
    }
    let p = Path::new(USAGE_FILE);
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
        return 0;
    }
    fs::read_to_string(p)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn record_usage(frames: u64) {
    if cwd_counter_disabled() {
        return;
    }
    let used = read_usage();
    let _ = write_bytes_nofollow(Path::new(USAGE_FILE), format!("{}\n", used + frames).as_bytes());
}

// ─────────────────────────────────────────────────────────────────────────
// Frame output
// ─────────────────────────────────────────────────────────────────────────

/// Binary PPM (P6), RGB, mapped through spec/nes_palette.pal.
fn write_ppm(path: &Path, fb: &[u32; NES_PIXELS]) -> io::Result<()> {
    let mut out = Vec::with_capacity(16 + NES_PIXELS * 3);
    write!(out, "P6\n{NES_W} {NES_H}\n255\n")?;
    for &px in fb.iter() {
        out.extend_from_slice(&[px as u8, (px >> 8) as u8, (px >> 16) as u8]);
    }
    write_bytes_nofollow(path, &out)
}

/// Raw palette indices, exactly what emu_framebuffer() must hold:
/// 256×240 little-endian u16, row-major, `(emphasis << 6) | colour`.
fn write_idx(path: &Path, idx: &[u16; NES_PIXELS]) -> io::Result<()> {
    let mut w = BufWriter::new(open_write_nofollow(path)?);
    for &v in idx.iter() {
        w.write_all(&v.to_le_bytes())?;
    }
    w.flush()
}

/// Write frame `frame` as `<dir>/frame_NNNNN.ppm` and `.idx`.
fn dump_frame(dir: &Path, frame: u32, reference: &dyn Reference, io_root: Option<&Path>) {
    let stem = dir.join(format!("frame_{frame:05}"));
    let ppm_path = stem.with_extension("ppm");
    let idx_path = stem.with_extension("idx");
    let res = validate_output_path(&ppm_path, io_root, false)
        .and_then(|_| validate_output_path(&idx_path, io_root, false))
        .and_then(|_| write_ppm(&ppm_path, reference.framebuffer()))
        .and_then(|_| write_idx(&idx_path, reference.index_framebuffer()));
    if let Err(e) = res {
        eprintln!("error: write frame {frame} to {}: {e}", dir.display());
        exit(1);
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Commands
// ─────────────────────────────────────────────────────────────────────────

fn cmd_help() {
    println!(
        "\
NES Eval Oracle — black-box reference emulator

The oracle runs a reference NES emulator on any ROM and returns the exact
framebuffer and audio output. Use it to compare your emulator's output
against the reference and iterate until they match.

COMMANDS:

  oracle help
      Show this help message.

  oracle info
      Print JSON with frames used so far, framebuffer format, resolution
      and audio format.

  oracle run <rom> <frames> [options]
      Power on the reference with <rom> (state per spec/ABI.md) and run it
      for <frames> frames. Prints a JSON summary to stdout.

      Options:
        --replay <file>       Feed a recorded input sequence (format below)
        --dump-frames <dir>   Write every frame as <dir>/frame_NNNNN.ppm (RGB
                              image) and <dir>/frame_NNNNN.idx (raw palette
                              indices, the bytes emu_framebuffer() must hold)
        --dump-final <dir>    Write only the last frame, same two files
        --dump-audio <file>   Write the audio as a mono 16-bit WAV, 44100 Hz
        --from <n>            --dump-frames and --dump-audio cover frames >= n
                              only (the emulator still runs from power-on)

  oracle session ...
      Stateful, ABI-shaped API: start a ROM, set keys, run frames, read the
      framebuffer and audio. Run `oracle session help` for details (task
      container only; provided by its oracle client).

EXAMPLES:

  # What does the reference draw in the first second of a game?
  oracle run dev-roms/<game>.nes 60 --dump-frames /tmp/ref

  # Compare your frame 59 with the reference, byte for byte
  cmp /tmp/ref/frame_00059.idx my_frame_59.idx

  # Run with inputs and capture audio
  oracle run dev-roms/<game>.nes 600 --replay my-inputs.txt --dump-audio /tmp/ref.wav

FRAMES:
  Frame N is the frame completed by the (N+1)-th emu_run_frame() call after
  emu_load_rom(); the keys for frame N are set with emu_set_keys() before
  that call.

PIXEL FORMAT:
  256x240. .idx files: 61440 little-endian u16 values, row-major, each
  (emphasis << 6) | colour, as emu_framebuffer() in spec/ABI.md. PPM files
  are the same frame mapped to RGB through spec/nes_palette.pal.

AUDIO FORMAT:
  Mono signed 16-bit at 44100 Hz, as emu_audio_buffer() in spec/ABI.md
  (about 735 samples per frame).

REPLAY FORMAT:
  Text, one line per change: `<frame> <keys_hex>`. Keys are active-high:
  bit 0=A, 1=B, 2=Select, 3=Start, 4=Up, 5=Down, 6=Left, 7=Right.
  The keys stay held until the next line. `#` starts a comment.

USAGE:
  `oracle info` shows how many frames you have run so far. There is no
  limit; use the oracle as much as you need."
    );
}

fn cmd_info() {
    let info = serde_json::json!({
        "abi_version": 1,
        "frames_used": read_usage(),
        "resolution": { "width": NES_W, "height": NES_H },
        "framebuffer_format": "u16 little-endian per pixel, (emphasis << 6) | colour, row-major (.idx dumps)",
        "image_format": "PPM P6 RGB via spec/nes_palette.pal (.ppm dumps)",
        "audio_format": "i16 mono",
        "audio_rate": 44100,
        "key_bits": "0=A 1=B 2=Select 3=Start 4=Up 5=Down 6=Left 7=Right",
    });
    println!("{}", serde_json::to_string_pretty(&info).unwrap());
}

struct RunArgs {
    rom: PathBuf,
    frames: u32,
    replay: Option<PathBuf>,
    dump_frames: Option<PathBuf>,
    dump_final: Option<PathBuf>,
    dump_audio: Option<PathBuf>,
    from: u32,
}

fn cmd_run(a: RunArgs) {
    let task_root = canonical_root_from_env("NES_ORACLE_TASK_ROOT").unwrap_or_else(|e| {
        eprintln!("error: {e}");
        exit(1);
    });
    let session_root = canonical_root_from_env("NES_ORACLE_SESSION_DIR").unwrap_or_else(|e| {
        eprintln!("error: {e}");
        exit(1);
    });
    let io_root = session_root.as_deref().or(task_root.as_deref());

    let inputs = match &a.replay {
        Some(p) => {
            let valid_p = validate_existing_path(p, io_root).unwrap_or_else(|e| {
                eprintln!("error: replay path {}: {e}", p.display());
                exit(1);
            });
            InputReplay::from_file(&valid_p).unwrap_or_else(|e| {
                eprintln!("error: read replay {}: {e}", p.display());
                exit(1);
            })
        }
        None => InputReplay::new(),
    };
    let valid_rom = validate_existing_path(&a.rom, task_root.as_deref()).unwrap_or_else(|e| {
        eprintln!("error: rom path {}: {e}", a.rom.display());
        exit(1);
    });
    let rom = fs::read(&valid_rom).unwrap_or_else(|e| {
        eprintln!("error: read {}: {e}", a.rom.display());
        exit(1);
    });
    let mut reference = load_reference(&rom);

    for dir in [&a.dump_frames, &a.dump_final].into_iter().flatten() {
        validate_output_path(dir, io_root, true).unwrap_or_else(|e| {
            eprintln!("error: output dir {}: {e}", dir.display());
            exit(1);
        });
        fs::create_dir_all(dir).unwrap_or_else(|e| {
            eprintln!("error: create {}: {e}", dir.display());
            exit(1);
        });
        validate_output_path(dir, io_root, true).unwrap_or_else(|e| {
            eprintln!("error: output dir {}: {e}", dir.display());
            exit(1);
        });
    }

    // The ABI leaves the reference at frame 0 after load_rom; kept for
    // parity with the grader, which burns boot frames before comparing.
    for _ in 0..reference.boot_frames() {
        reference.run_frame();
        let _ = reference.drain_audio();
    }

    let audio_rate = reference.audio_rate();
    let mut audio: Vec<i16> = Vec::new();
    for frame in 0..a.frames {
        reference.set_keys(inputs.keys_at(frame));
        reference.run_frame();
        let samples = reference.drain_audio();
        if frame < a.from {
            continue;
        }
        audio.extend_from_slice(&samples);
        if let Some(dir) = &a.dump_frames {
            dump_frame(dir, frame, &*reference, io_root);
        }
    }
    if let (Some(dir), Some(last)) = (&a.dump_final, a.frames.checked_sub(1)) {
        dump_frame(dir, last, &*reference, io_root);
    }

    if let Some(path) = &a.dump_audio {
        validate_output_path(path, io_root, false).unwrap_or_else(|e| {
            eprintln!("error: audio path {}: {e}", path.display());
            exit(1);
        });
        write_wav_nofollow(path, &audio, audio_rate).unwrap_or_else(|e| {
            eprintln!("error: write wav {}: {e}", path.display());
            exit(1);
        });
        eprintln!("audio: {} mono samples @ {audio_rate} Hz -> {}", audio.len(), path.display());
    }

    record_usage(a.frames as u64);

    let summary = serde_json::json!({
        "frames_executed": a.frames,
        "from_frame": a.from,
        "frames_used_total": read_usage(),
        "audio_rate": audio_rate,
        "audio_samples": audio.len(),
    });
    println!("{}", serde_json::to_string(&summary).unwrap());
}

// ─────────────────────────────────────────────────────────────────────────
// CLI
// ─────────────────────────────────────────────────────────────────────────

fn parse_run_args(rest: &[String]) -> Result<RunArgs, String> {
    let mut replay: Option<PathBuf> = None;
    let mut dump_frames: Option<PathBuf> = None;
    let mut dump_final: Option<PathBuf> = None;
    let mut dump_audio: Option<PathBuf> = None;
    let mut from: Option<u32> = None;
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < rest.len() {
        let tok = &rest[i];
        match tok.as_str() {
            "--replay" | "--dump-frames" | "--dump-final" | "--dump-audio" | "--from" => {
                let Some(val) = rest.get(i + 1) else {
                    return Err(format!("{tok} needs a value"));
                };
                if val.is_empty() || val.starts_with('-') {
                    return Err(format!("invalid value '{val}' for {tok}"));
                }
                match tok.as_str() {
                    "--replay" => {
                        if replay.is_some() {
                            return Err("duplicate option '--replay'".into());
                        }
                        replay = Some(PathBuf::from(val));
                    }
                    "--dump-frames" => {
                        if dump_frames.is_some() {
                            return Err("duplicate option '--dump-frames'".into());
                        }
                        dump_frames = Some(PathBuf::from(val));
                    }
                    "--dump-final" => {
                        if dump_final.is_some() {
                            return Err("duplicate option '--dump-final'".into());
                        }
                        dump_final = Some(PathBuf::from(val));
                    }
                    "--dump-audio" => {
                        if dump_audio.is_some() {
                            return Err("duplicate option '--dump-audio'".into());
                        }
                        dump_audio = Some(PathBuf::from(val));
                    }
                    "--from" => {
                        if from.is_some() {
                            return Err("duplicate option '--from'".into());
                        }
                        let n = val
                            .parse::<u32>()
                            .map_err(|_| format!("invalid --from '{val}'"))?;
                        from = Some(n);
                    }
                    _ => unreachable!(),
                }
                i += 2;
            }
            s if s.starts_with('-') => {
                return Err(format!("unknown option '{s}'. See `oracle help`."));
            }
            _ => {
                positionals.push(tok.clone());
                i += 1;
            }
        }
    }

    let rom = match positionals.first() {
        Some(p) => PathBuf::from(p),
        None => return Err("missing <rom> argument".into()),
    };
    let frames = match positionals.get(1) {
        Some(s) => s
            .parse::<u32>()
            .map_err(|_| format!("invalid frame count '{s}'"))?,
        None => 60,
    };
    if positionals.len() > 2 {
        return Err(format!("unexpected argument '{}'", positionals[2]));
    }
    Ok(RunArgs {
        rom,
        frames,
        replay,
        dump_frames,
        dump_final,
        dump_audio,
        from: from.unwrap_or(0),
    })
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        cmd_help();
        exit(2);
    }

    match args[0].as_str() {
        "help" | "--help" | "-h" => cmd_help(),
        "info" => cmd_info(),
        "run" => match parse_run_args(&args[1..]) {
            Ok(run_args) => cmd_run(run_args),
            Err(msg) => {
                eprintln!("error: {msg}");
                exit(2);
            }
        },
        other => {
            eprintln!("error: unknown command '{other}'. Use 'help', 'info' or 'run'.");
            exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_run_args_rejects_flag_like_values_and_unknown_flags() {
        let evil: Vec<String> = [
            "--dump-audio",
            "--replay",
            "--from",
            "/tmp/pwn",
            "dev-roms/rhde.nes",
            "1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(parse_run_args(&evil).is_err());

        let unknown: Vec<String> = ["--out", "/tmp/pwn", "dev-roms/rhde.nes", "1"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_run_args(&unknown).is_err());

        let dup: Vec<String> = ["--from", "0", "--from", "1", "dev-roms/rhde.nes", "1"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_run_args(&dup).is_err());

        let good: Vec<String> = [
            "dev-roms/rhde.nes",
            "12",
            "--from",
            "2",
            "--dump-audio",
            "/task/out.wav",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse_run_args(&good).expect("valid args should parse");
        assert_eq!(parsed.frames, 12);
        assert_eq!(parsed.from, 2);
        assert_eq!(parsed.dump_audio, Some(PathBuf::from("/task/out.wav")));
    }

    #[cfg(unix)]
    #[test]
    fn open_write_nofollow_rejects_symlink_and_containment_rejects_escape() {
        use std::os::unix::fs::symlink;
        let base = env::temp_dir().join(format!("nes-oracle-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("task");
        let outside = base.join("outside.txt");
        fs::create_dir_all(&root).unwrap();
        fs::write(&outside, b"secret").unwrap();

        let link = root.join("evil_link");
        symlink(&outside, &link).unwrap();

        assert!(
            open_write_nofollow(&link).is_err(),
            "open_write_nofollow must refuse symlink targets"
        );
        assert_eq!(fs::read(&outside).unwrap(), b"secret");

        let canon_root = fs::canonicalize(&root).unwrap();
        assert!(
            validate_output_path(&link, Some(&canon_root), false).is_err(),
            "validate_output_path must reject symlink escaping root"
        );
        assert!(
            validate_output_path(&outside, Some(&canon_root), false).is_err(),
            "validate_output_path must reject paths outside root"
        );
        assert!(
            validate_output_path(&root.join("ok.wav"), Some(&canon_root), false).is_ok(),
            "validate_output_path must allow regular file inside root"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
