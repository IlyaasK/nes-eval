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
//! Usage is metered under a generous session budget in the containerized services sidecar.
//!
//! Forked from GBA Eval's harness/oracle (MIT) and adapted to the NES:
//! 256×240 palette-index frames, mono audio at 44 100 Hz.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufWriter, Read, Write};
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

/// Maximum ROM file size accepted by the oracle (8 MiB, matching spec/ABI.md).
const MAX_ROM_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum input replay file size accepted by the oracle (8 MiB).
const MAX_REPLAY_BYTES: u64 = 8 * 1024 * 1024;

fn open_read_regular_capped(path: &Path, max_bytes: u64, label: &str) -> io::Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} path is not a regular file: {}", path.display()),
        ));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{label} exceeds {max_bytes} byte limit ({} bytes)",
                meta.len()
            ),
        ));
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let f = opts.open(path)?;
    let fmeta = f.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} path is not a regular file: {}", path.display()),
        ));
    }
    let mut buf = Vec::with_capacity((fmeta.len() as usize).min(max_bytes as usize));
    f.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} exceeds {max_bytes} byte limit"),
        ));
    }
    Ok(buf)
}

fn read_rom_capped(path: &Path) -> io::Result<Vec<u8>> {
    open_read_regular_capped(path, MAX_ROM_BYTES, "ROM")
}

fn read_replay_capped(path: &Path) -> io::Result<InputReplay> {
    let buf = open_read_regular_capped(path, MAX_REPLAY_BYTES, "replay")?;
    let text = String::from_utf8(buf).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("replay is not valid UTF-8: {e}"),
        )
    })?;
    Ok(InputReplay::from_json(&text).unwrap_or_else(|_| InputReplay::from_text(&text)))
}

const REDACTED_TRAP_MSG: &str = "oracle: reference runtime trapped (backtrace redacted)";

fn has_rs_line_ref(s: &str) -> bool {
    let bytes = s.as_bytes();
    for (i, w) in bytes.windows(4).enumerate() {
        if w[0] == b'.' && w[1] == b'r' && w[2] == b's' && w[3] == b':' {
            if bytes.get(i + 4).is_some_and(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn has_mangled_rust_sym(s: &str) -> bool {
    let bytes = s.as_bytes();
    for (i, w) in bytes.windows(3).enumerate() {
        if w == b"_ZN" && bytes.get(i + 3).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            return true;
        }
    }
    false
}

fn is_backtrace_start(line: &str, lower: &str) -> bool {
    lower.contains("wasm backtrace:")
        || lower.contains("stack backtrace:")
        || lower.contains("panicked at")
        || lower.contains("error while executing at wasm")
        || line.contains("run_frame trap:")
}

fn is_sensitive_line(line: &str, lower: &str) -> bool {
    is_backtrace_start(line, lower)
        || lower.contains("wasm trap:")
        || lower.contains("rustynes")
        || lower.contains("third_party/")
        || lower.contains("/opt/")
        || lower.contains("nes-ref.wasm")
        || lower.contains("nes_ref.wasm")
        || has_mangled_rust_sym(line)
        || has_rs_line_ref(line)
}

fn sanitize_oracle_stderr(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out: Vec<&str> = Vec::new();
    let mut in_backtrace = false;
    let mut in_panic = false;
    for raw_line in text.lines() {
        let lower = raw_line.to_ascii_lowercase();
        let trimmed = raw_line.trim();
        if lower.contains("panicked at") {
            in_panic = true;
            if out.last().copied() != Some(REDACTED_TRAP_MSG) {
                out.push(REDACTED_TRAP_MSG);
            }
            continue;
        }
        if in_panic {
            continue;
        }
        if is_backtrace_start(raw_line, &lower) {
            in_backtrace = true;
            if out.last().copied() != Some(REDACTED_TRAP_MSG) {
                out.push(REDACTED_TRAP_MSG);
            }
            continue;
        }
        if in_backtrace {
            let cont = trimmed.is_empty()
                || raw_line.starts_with(' ')
                || raw_line.starts_with('\t')
                || lower.starts_with("caused by:")
                || lower.starts_with("note:")
                || lower.starts_with("wasm trap:")
                || trimmed
                    .split_once(':')
                    .is_some_and(|(lhs, _)| !lhs.is_empty() && lhs.bytes().all(|b| b.is_ascii_digit()))
                || is_sensitive_line(raw_line, &lower);
            if cont {
                continue;
            }
            in_backtrace = false;
        }
        if is_sensitive_line(raw_line, &lower) {
            if out.last().copied() != Some(REDACTED_TRAP_MSG) {
                out.push(REDACTED_TRAP_MSG);
            }
        } else {
            out.push(raw_line);
        }
    }
    out.join("\n")
}

fn load_reference(rom: &[u8]) -> Box<dyn Reference> {
    let wasm_path = env::var("ORACLE_REF_WASM").unwrap_or_else(|_| DEFAULT_REF_WASM.to_string());
    let wasm_bytes = fs::read(&wasm_path).unwrap_or_else(|e| {
        eprintln!("error: read reference wasm: {e}");
        exit(1);
    });
    let mut reference =
        WasmCandidate::new(&wasm_bytes, "reference".to_string(), FUEL_PER_FRAME, FUEL_LOAD_ROM)
            .unwrap_or_else(|e| {
                eprintln!("{}", sanitize_oracle_stderr(&format!("error: reference wasm init: {e:?}")));
                exit(1);
            });
    reference.load_rom(rom).unwrap_or_else(|e| {
        eprintln!("{}", sanitize_oracle_stderr(&format!("error: reference rejected the ROM: {e:?}")));
        exit(1);
    });
    Box::new(reference)
}

// ─────────────────────────────────────────────────────────────────────────
// Path containment & dirfd-anchored openat(..., O_DIRECTORY | O_NOFOLLOW)
// ─────────────────────────────────────────────────────────────────────────

fn cwd_counter_disabled() -> bool {
    env::var("NES_ORACLE_NO_CWD_COUNTER")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

struct RootAnchor {
    raw: PathBuf,
    canon: PathBuf,
}

fn root_from_env(var: &str) -> io::Result<Option<RootAnchor>> {
    match env::var(var) {
        Ok(val) if !val.is_empty() => {
            let raw = PathBuf::from(&val);
            let canon = fs::canonicalize(&raw).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("failed to canonicalize {var}={val:?}: {e}"),
                )
            })?;
            Ok(Some(RootAnchor { raw, canon }))
        }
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

/// Canonicalize an existing input path and verify it stays strictly inside `root` (when set).
fn validate_existing_path(path: &Path, root: Option<&RootAnchor>) -> io::Result<PathBuf> {
    let canon = fs::canonicalize(path)?;
    if let Some(r) = root {
        if !canon.starts_with(&r.canon) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "path {} resolves outside allowed root {}",
                    path.display(),
                    r.canon.display()
                ),
            ));
        }
    }
    Ok(canon)
}

/// Compute single-segment relative path components under `anchor`, rejecting any escape
/// or `..` traversal over unverified path segments without following symlinks.
fn relative_components_under_root(path: &Path, anchor: &RootAnchor) -> io::Result<Vec<OsString>> {
    if path.is_absolute() {
        let rel = path
            .strip_prefix(&anchor.canon)
            .or_else(|_| path.strip_prefix(&anchor.raw))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "output path {} resolves outside allowed root {}",
                        path.display(),
                        anchor.canon.display()
                    ),
                )
            })?;
        let mut comps = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(c) => comps.push(c.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "parent traversal disallowed in output path: {}",
                            path.display()
                        ),
                    ));
                }
            }
        }
        return Ok(comps);
    }

    let cwd_canon = fs::canonicalize(env::current_dir()?)?;
    let cwd_rel = cwd_canon.strip_prefix(&anchor.canon).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "current directory {} is outside allowed root {}",
                cwd_canon.display(),
                anchor.canon.display()
            ),
        )
    })?;
    let mut comps: Vec<OsString> = cwd_rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();
    let mut canon_depth = comps.len();
    for comp in path.components() {
        match comp {
            Component::Normal(c) => comps.push(c.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if comps.len() <= canon_depth && !comps.is_empty() {
                    comps.pop();
                    canon_depth -= 1;
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "parent traversal disallowed in output path: {}",
                            path.display()
                        ),
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("disallowed component in output path: {}", path.display()),
                ));
            }
        }
    }
    Ok(comps)
}

#[cfg(unix)]
mod dirfd {
    use std::ffi::{CString, OsStr, OsString};
    use std::fs;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// Owned directory file descriptor supporting race-free component-wise
    /// `openat(..., O_DIRECTORY | O_NOFOLLOW)` traversal and `O_NOFOLLOW` file creation.
    pub struct DirFd(OwnedFd);

    fn validate_component(name: &OsStr) -> io::Result<CString> {
        let bytes = name.as_bytes();
        if bytes.is_empty()
            || bytes == b"."
            || bytes == b".."
            || bytes.contains(&b'/')
            || bytes.contains(&0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid path component: {:?}", name),
            ));
        }
        CString::new(bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("NUL byte in path component: {:?}", name),
            )
        })
    }

    impl DirFd {
        pub fn open_root(path: &Path) -> io::Result<Self> {
            let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("NUL byte in root path: {}", path.display()),
                )
            })?;
            let fd = unsafe {
                libc::open(
                    c_path.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        pub fn try_clone(&self) -> io::Result<Self> {
            let fd = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        pub fn open_subdir_nofollow(&self, name: &OsStr, create: bool) -> io::Result<Self> {
            let c_name = validate_component(name)?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let fd = unsafe { libc::openat(self.0.as_raw_fd(), c_name.as_ptr(), flags) };
            if fd >= 0 {
                return Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }));
            }
            let err = io::Error::last_os_error();
            if create && err.kind() == io::ErrorKind::NotFound {
                let mk_rc = unsafe { libc::mkdirat(self.0.as_raw_fd(), c_name.as_ptr(), 0o777) };
                if mk_rc != 0 {
                    let mk_err = io::Error::last_os_error();
                    if mk_err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(mk_err);
                    }
                }
                let fd2 = unsafe { libc::openat(self.0.as_raw_fd(), c_name.as_ptr(), flags) };
                if fd2 >= 0 {
                    return Ok(Self(unsafe { OwnedFd::from_raw_fd(fd2) }));
                }
                return Err(io::Error::last_os_error());
            }
            Err(err)
        }

        pub fn create_dir_all_nofollow(&self, comps: &[OsString]) -> io::Result<Self> {
            let mut cur = self.try_clone()?;
            for comp in comps {
                cur = cur.open_subdir_nofollow(comp.as_os_str(), true)?;
            }
            Ok(cur)
        }

        pub fn open_file_write_nofollow(&self, name: &OsStr) -> io::Result<fs::File> {
            let c_name = validate_component(name)?;
            let flags = libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_TRUNC
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC;
            let fd = unsafe {
                libc::openat(
                    self.0.as_raw_fd(),
                    c_name.as_ptr(),
                    flags,
                    0o666 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = unsafe { fs::File::from_raw_fd(fd) };
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("output target {:?} is not a regular file", name),
                ));
            }
            Ok(file)
        }
    }
}

#[cfg(unix)]
use dirfd::DirFd;

#[cfg(not(unix))]
struct DirFd(PathBuf);

#[cfg(not(unix))]
impl DirFd {
    fn open_root(path: &Path) -> io::Result<Self> {
        Ok(Self(path.to_path_buf()))
    }
    fn create_dir_all_nofollow(&self, comps: &[OsString]) -> io::Result<Self> {
        let mut cur = self.0.clone();
        for c in comps {
            cur.push(c);
            if let Ok(m) = fs::symlink_metadata(&cur) {
                if m.file_type().is_symlink() {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "symlink"));
                }
            }
            fs::create_dir_all(&cur)?;
        }
        Ok(Self(cur))
    }
    fn open_file_write_nofollow(&self, name: &OsStr) -> io::Result<fs::File> {
        let p = self.0.join(name);
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.file_type().is_symlink() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "symlink"));
            }
        }
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(p)
    }
}

/// Open/create an output directory via component-wise `openat(..., O_DIRECTORY | O_NOFOLLOW)`.
/// When `anchored` is `Some((anchor, root_fd))`, every component is traversed directly from
/// the pre-opened `root_fd`, making intermediate-directory symlink TOCTOU impossible.
fn open_output_dir_anchored(
    dir: &Path,
    anchored: Option<(&RootAnchor, &DirFd)>,
) -> io::Result<DirFd> {
    if let Some((anchor, root_fd)) = anchored {
        let comps = relative_components_under_root(dir, anchor)?;
        return root_fd.create_dir_all_nofollow(&comps);
    }
    let abs = absolutize(dir)?;
    if let Ok(meta) = fs::symlink_metadata(&abs) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to write through symlink: {}", dir.display()),
            ));
        }
    }
    let mut existing = abs.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        if name == ".." {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("parent traversal disallowed in output path: {}", dir.display()),
            ));
        }
        tail.push(name.to_os_string());
        match existing.parent() {
            Some(p) if !p.as_os_str().is_empty() => existing = p,
            _ => break,
        }
    }
    tail.reverse();
    let base_canon = fs::canonicalize(existing)?;
    let base_fd = DirFd::open_root(&base_canon)?;
    base_fd.create_dir_all_nofollow(&tail)
}

/// Resolve and open the verified parent `DirFd` + leaf filename for an output file path.
fn open_output_parent_and_name(
    path: &Path,
    anchored: Option<(&RootAnchor, &DirFd)>,
) -> io::Result<(DirFd, OsString)> {
    if let Some((anchor, root_fd)) = anchored {
        let comps = relative_components_under_root(path, anchor)?;
        let Some((file_name, parent_comps)) = comps.split_last() else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "output file {} cannot be allowed root directory {}",
                    path.display(),
                    anchor.canon.display()
                ),
            ));
        };
        let parent_fd = root_fd.create_dir_all_nofollow(parent_comps)?;
        return Ok((parent_fd, file_name.clone()));
    }
    let abs = absolutize(path)?;
    let Some(file_name) = abs.file_name() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid output file path: {}", path.display()),
        ));
    };
    let parent = abs.parent().unwrap_or_else(|| Path::new("/"));
    let parent_fd = open_output_dir_anchored(parent, None)?;
    Ok((parent_fd, file_name.to_os_string()))
}

fn write_bytes_to_file(mut f: fs::File, data: &[u8]) -> io::Result<()> {
    f.write_all(data)?;
    f.flush()
}

/// Canonical 16-bit mono WAV writer into an already-verified `O_NOFOLLOW` file handle.
fn write_wav_to_file(file: fs::File, pcm: &[i16], rate: u32) -> io::Result<()> {
    if pcm.is_empty() {
        return Ok(());
    }
    let channels: u16 = 1;
    let byte_rate = rate * channels as u32 * 2;
    let block_align = channels * 2;
    let data_bytes = (pcm.len() * 2) as u32;

    let mut w = BufWriter::new(file);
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
    if let Ok(cwd_fd) = DirFd::open_root(Path::new(".")) {
        if let Ok(f) = cwd_fd.open_file_write_nofollow(OsStr::new(USAGE_FILE)) {
            let _ = write_bytes_to_file(f, format!("{}\n", used + frames).as_bytes());
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Frame output
// ─────────────────────────────────────────────────────────────────────────

/// Binary PPM (P6), RGB, mapped through spec/nes_palette.pal.
fn write_ppm(file: fs::File, fb: &[u32; NES_PIXELS]) -> io::Result<()> {
    let mut out = Vec::with_capacity(16 + NES_PIXELS * 3);
    write!(out, "P6\n{NES_W} {NES_H}\n255\n")?;
    for &px in fb.iter() {
        out.extend_from_slice(&[px as u8, (px >> 8) as u8, (px >> 16) as u8]);
    }
    write_bytes_to_file(file, &out)
}

/// Raw palette indices, exactly what emu_framebuffer() must hold:
/// 256×240 little-endian u16, row-major, `(emphasis << 6) | colour`.
fn write_idx(file: fs::File, idx: &[u16; NES_PIXELS]) -> io::Result<()> {
    let mut w = BufWriter::new(file);
    for &v in idx.iter() {
        w.write_all(&v.to_le_bytes())?;
    }
    w.flush()
}

/// Write frame `frame` as `<dir>/frame_NNNNN.ppm` and `.idx` via the verified `DirFd`.
fn dump_frame(dir_fd: &DirFd, dir_display: &Path, frame: u32, reference: &dyn Reference) {
    let ppm_name = format!("frame_{frame:05}.ppm");
    let idx_name = format!("frame_{frame:05}.idx");
    let res = dir_fd
        .open_file_write_nofollow(OsStr::new(&ppm_name))
        .and_then(|f| write_ppm(f, reference.framebuffer()))
        .and_then(|_| dir_fd.open_file_write_nofollow(OsStr::new(&idx_name)))
        .and_then(|f| write_idx(f, reference.index_framebuffer()));
    if let Err(e) = res {
        eprintln!("error: write frame {frame} to {}: {e}", dir_display.display());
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
  `oracle info` shows how many frames you have run so far. In the containerized
  environment, oracle queries are metered under a generous session budget
  (default 25,000 calls and 5,000,000 frames; max 100,000 frames per call)."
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
    let task_root = root_from_env("NES_ORACLE_TASK_ROOT").unwrap_or_else(|e| {
        eprintln!("error: {e}");
        exit(1);
    });
    let session_root = root_from_env("NES_ORACLE_SESSION_DIR").unwrap_or_else(|e| {
        eprintln!("error: {e}");
        exit(1);
    });
    let output_root_env = root_from_env("NES_ORACLE_OUTPUT_ROOT").unwrap_or_else(|e| {
        eprintln!("error: {e}");
        exit(1);
    });
    let replay_root = session_root.as_ref().or(task_root.as_ref());
    let output_root = output_root_env
        .as_ref()
        .or(session_root.as_ref())
        .or(task_root.as_ref());
    let output_root_fd = output_root.map(|anchor| {
        DirFd::open_root(&anchor.canon).unwrap_or_else(|e| {
            eprintln!("error: open output root {}: {e}", anchor.canon.display());
            exit(1);
        })
    });
    let anchored_out = output_root.zip(output_root_fd.as_ref());

    let inputs = match &a.replay {
        Some(p) => {
            let valid_p = validate_existing_path(p, replay_root).unwrap_or_else(|e| {
                eprintln!("error: replay path {}: {e}", p.display());
                exit(1);
            });
            read_replay_capped(&valid_p).unwrap_or_else(|e| {
                eprintln!("error: read replay {}: {e}", p.display());
                exit(1);
            })
        }
        None => InputReplay::new(),
    };
    let valid_rom = validate_existing_path(&a.rom, task_root.as_ref()).unwrap_or_else(|e| {
        eprintln!("error: rom path {}: {e}", a.rom.display());
        exit(1);
    });
    let rom = read_rom_capped(&valid_rom).unwrap_or_else(|e| {
        eprintln!("error: read {}: {e}", a.rom.display());
        exit(1);
    });
    let mut reference = load_reference(&rom);

    let dump_frames_fd = a.dump_frames.as_ref().map(|dir| {
        open_output_dir_anchored(dir, anchored_out).unwrap_or_else(|e| {
            eprintln!("error: output dir {}: {e}", dir.display());
            exit(1);
        })
    });
    let dump_final_fd = a.dump_final.as_ref().map(|dir| {
        open_output_dir_anchored(dir, anchored_out).unwrap_or_else(|e| {
            eprintln!("error: output dir {}: {e}", dir.display());
            exit(1);
        })
    });
    let audio_target = a.dump_audio.as_ref().map(|path| {
        open_output_parent_and_name(path, anchored_out).unwrap_or_else(|e| {
            eprintln!("error: audio path {}: {e}", path.display());
            exit(1);
        })
    });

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
        if let (Some(dir), Some(dir_fd)) = (&a.dump_frames, &dump_frames_fd) {
            dump_frame(dir_fd, dir, frame, &*reference);
        }
    }
    if let (Some(dir), Some(dir_fd), Some(last)) =
        (&a.dump_final, &dump_final_fd, a.frames.checked_sub(1))
    {
        dump_frame(dir_fd, dir, last, &*reference);
    }

    if let (Some(path), Some((parent_fd, file_name))) = (&a.dump_audio, &audio_target) {
        if !audio.is_empty() {
            let file = parent_fd
                .open_file_write_nofollow(file_name)
                .unwrap_or_else(|e| {
                    eprintln!("error: open wav {}: {e}", path.display());
                    exit(1);
                });
            write_wav_to_file(file, &audio, audio_rate).unwrap_or_else(|e| {
                eprintln!("error: write wav {}: {e}", path.display());
                exit(1);
            });
        }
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
    std::panic::set_hook(Box::new(|info| {
        let msg = sanitize_oracle_stderr(&info.to_string());
        if msg.is_empty() {
            eprintln!("{REDACTED_TRAP_MSG}");
        } else {
            eprintln!("{msg}");
        }
    }));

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
    fn dirfd_anchored_openat_rejects_leaf_and_intermediate_symlinks() {
        use std::os::unix::fs::symlink;
        let base = env::temp_dir().join(format!("nes-oracle-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("task");
        let outside_dir = base.join("outside_dir");
        let outside_file = outside_dir.join("secret.txt");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(&outside_file, b"secret").unwrap();

        let canon_root = fs::canonicalize(&root).unwrap();
        let anchor = RootAnchor {
            raw: root.clone(),
            canon: canon_root.clone(),
        };
        let root_fd = DirFd::open_root(&anchor.canon).unwrap();
        let anchored = Some((&anchor, &root_fd));

        // 1. Leaf file symlink MUST be refused by O_NOFOLLOW openat
        let link_file = root.join("evil_link");
        symlink(&outside_file, &link_file).unwrap();
        let (p_fd, f_name) = open_output_parent_and_name(&link_file, anchored).unwrap();
        assert!(
            p_fd.open_file_write_nofollow(&f_name).is_err(),
            "openat(O_NOFOLLOW) must refuse leaf symlink targets"
        );
        assert_eq!(fs::read(&outside_file).unwrap(), b"secret");

        // 2. Intermediate directory symlink (pointing outside OR inside root) MUST be refused!
        let link_dir_out = root.join("sub_escape");
        symlink(&outside_dir, &link_dir_out).unwrap();
        assert!(
            open_output_dir_anchored(&link_dir_out.join("nested"), anchored).is_err(),
            "component-wise openat(O_DIRECTORY|O_NOFOLLOW) must refuse intermediate symlink escaping root"
        );
        assert!(
            open_output_parent_and_name(&link_dir_out.join("pwn.wav"), anchored).is_err(),
            "audio parent traversal must refuse intermediate symlink escaping root"
        );

        let real_sub = root.join("real_sub");
        fs::create_dir_all(&real_sub).unwrap();
        let link_dir_in = root.join("sub_internal_link");
        symlink(&real_sub, &link_dir_in).unwrap();
        assert!(
            open_output_dir_anchored(&link_dir_in, anchored).is_err(),
            "component-wise openat(O_DIRECTORY|O_NOFOLLOW) must refuse even internal dir symlinks"
        );

        // 3. Outside path, `..` traversal, and root-as-file MUST be rejected
        assert!(open_output_parent_and_name(&outside_file, anchored).is_err());
        assert!(open_output_parent_and_name(&root.join("a/../b.wav"), anchored).is_err());
        assert!(open_output_parent_and_name(&root, anchored).is_err());

        // 4. Nested regular directory + file strictly inside root succeeds cleanly
        let nested_dir = root.join("frames/run1");
        let dir_fd = open_output_dir_anchored(&nested_dir, anchored).unwrap();
        let f = dir_fd
            .open_file_write_nofollow(OsStr::new("frame_00000.idx"))
            .unwrap();
        write_bytes_to_file(f, b"ok").unwrap();
        assert_eq!(fs::read(nested_dir.join("frame_00000.idx")).unwrap(), b"ok");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn read_rom_and_replay_capped_enforce_8mib_limit() {
        let base = env::temp_dir().join(format!("nes-oracle-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let ok_rom = base.join("small.nes");
        fs::write(&ok_rom, vec![0x42u8; 1024]).unwrap();
        assert_eq!(read_rom_capped(&ok_rom).unwrap().len(), 1024);

        let big_rom = base.join("oversize.nes");
        let f = fs::File::create(&big_rom).unwrap();
        f.set_len(MAX_ROM_BYTES + 1).unwrap();
        drop(f);
        let err = read_rom_capped(&big_rom).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let ok_replay = base.join("ok.txt");
        fs::write(&ok_replay, "10 01\n20 00\n").unwrap();
        let rep = read_replay_capped(&ok_replay).unwrap();
        assert_eq!(rep.keys_at(15), 0x01);
        assert_eq!(rep.keys_at(25), 0x00);

        let big_replay = base.join("oversize.txt");
        let rf = fs::File::create(&big_replay).unwrap();
        rf.set_len(MAX_REPLAY_BYTES + 1).unwrap();
        drop(rf);
        let rerr = read_replay_capped(&big_replay).unwrap_err();
        assert_eq!(rerr.kind(), io::ErrorKind::InvalidData);

        let dir_as_replay = base.join("a_dir");
        fs::create_dir_all(&dir_as_replay).unwrap();
        assert_eq!(
            read_replay_capped(&dir_as_replay).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sanitize_oracle_stderr_redacts_wasm_backtraces_and_rustynes_leaks() {
        let leak = "\
[reference] run_frame trap: error while executing at wasm backtrace:
    0: 0x3b8f4 - nes-ref.wasm!rustynes_mappers::m001_mmc1::Mmc1::write_prg::h9a8b7c6d
    1: 0x1c2a0 - nes-ref.wasm!_ZN15rustynes_mappers10m001_mmc14Mmc19write_prg17h12345678E
    2: 0x0a100 - <unknown>!emu_run_frame
Caused by:
    wasm trap: wasm `unreachable` instruction executed";
        assert_eq!(sanitize_oracle_stderr(leak), REDACTED_TRAP_MSG);

        let panic_path = "thread 'main' panicked at third_party/RustyNES/crates/rustynes-mappers/src/m001_mmc1.rs:142:9:\nindex out of bounds";
        assert_eq!(sanitize_oracle_stderr(panic_path), REDACTED_TRAP_MSG);

        let opt_path = "error: failed loading /opt/nes-eval/nes-ref.wasm";
        assert_eq!(sanitize_oracle_stderr(opt_path), REDACTED_TRAP_MSG);

        let benign = "audio: 735 mono samples @ 44100 Hz -> /task/out.wav";
        assert_eq!(sanitize_oracle_stderr(benign), benign);
    }
}
