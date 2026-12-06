//! Reference cache (v2): run the reference once per (reference, ROM, replay)
//! and reuse its per-frame output, precomputed video/audio metadata, and
//! reference fuel/memory measurements for every candidate grade.
//!
//! # File format (`.refcache`, version 2)
//!
//! One zstd stream (level 3) containing:
//! 1. One bincode-1 `ReferenceCacheHeader` (magic, version=2, hashes, frame
//!    count, audio rate, thresholds, reference fuel/calls/peak memory,
//!    bit-packed per-frame flags, audio PCM bytes, precomputed log-mel
//!    spectrogram and flags).
//! 2. Raw little-endian `u16` frame payloads (`61 440 × 2` bytes each) ONLY
//!    for frames where `frame_same_as_prev_bits[frame] == 0`.
//!
//! At grade time `CachedReference` streams frames directly from a buffered
//! zstd decoder (peak ~5 MiB per worker instead of ~700 MiB) and skips
//! duplicate consecutive frames in O(1).

use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use lockstep::audio::{self, FrameFlags, LogMelFrame, LOGMEL_N_MEL};
use lockstep::palette::index_to_rgba;
use lockstep::{
    defect_threshold_clamped, is_flat_frame_idx, video, PrecomputedRefMeta, Reference, NES_PIXELS,
};

use crate::wasm_candidate::WasmCandidate;

const CACHE_MAGIC: [u8; 8] = *b"NESREFC\0";
/// Bumped when the layout changes; mismatch triggers regenerate.
const CACHE_VERSION: u32 = 2;

const FRAME_BYTES: usize = NES_PIXELS * 2;
const ZSTD_READ_BUF: usize = 256 * 1024;
const ZSTD_WRITE_BUF: usize = 256 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
struct ReferenceCacheHeader {
    magic: [u8; 8],
    version: u32,
    ref_wasm_sha256: String,
    rom_sha256: String,
    replay_sha256: String,
    frame_count: u32,
    audio_rate: u32,
    frame_diff_threshold: f32,
    audio_diff_threshold: f32,
    ref_run_frame_fuel: u64,
    ref_run_frame_calls: u64,
    ref_peak_memory_bytes: u64,
    ref_new_run_bits: Vec<u8>,
    ref_is_flat_bits: Vec<u8>,
    frame_same_as_prev_bits: Vec<u8>,
    audio_samples_per_frame: Vec<u32>,
    ref_audio_rms: Vec<f32>,
    audio_le_bytes: Vec<u8>,
    /// Stored as flat `Vec<f64>` (len = n_analysis_frames * LOGMEL_N_MEL) so
    /// serde doesn't need >32 array derives and bincode stays compact.
    ref_logmel_flat: Vec<f64>,
    /// 1 byte per analysis frame: bit 0 = silent, bit 1 = null.
    ref_audio_flags_packed: Vec<u8>,
}

#[inline]
fn set_bit(bits: &mut [u8], i: usize) {
    bits[i >> 3] |= 1 << (i & 7);
}

#[inline]
fn get_bit(bits: &[u8], i: usize) -> bool {
    bits.get(i >> 3).is_some_and(|&b| (b & (1 << (i & 7))) != 0)
}

/// Compute the sha256 hex digest of the given bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Hash a file's contents. Returns `None` if the file can't be read.
pub fn sha256_file(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| sha256_hex(&b))
}

/// Path where the cache for a given testcase lives inside `corpus/`.
pub fn cache_path_for(corpus_dir: &Path, testcase_id: &str) -> PathBuf {
    corpus_dir
        .join("reference-cache")
        .join(format!("{testcase_id}.refcache"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheStatus {
    AlreadyCurrent,
    Wrote,
}

/// Ensure the cache at `path` is current and return it open for streaming.
/// Never decompresses twice on a cache hit.
pub fn ensure_loaded<F>(
    path: &Path,
    replay: &lockstep::InputReplay,
    frame_count: u32,
    ref_wasm_sha256: &str,
    rom_sha256: &str,
    replay_sha256: &str,
    make_reference: F,
) -> Result<(CachedReference, CacheStatus)>
where
    F: FnOnce() -> Result<WasmCandidate>,
{
    if let Ok(Some(cached)) = load(path, ref_wasm_sha256, rom_sha256, replay_sha256) {
        return Ok((cached, CacheStatus::AlreadyCurrent));
    }
    let mut reference = make_reference()?;
    write_from_wasm(
        path,
        &mut reference,
        replay,
        frame_count,
        ref_wasm_sha256.to_string(),
        rom_sha256.to_string(),
        replay_sha256.to_string(),
    )?;
    let cached = load(path, ref_wasm_sha256, rom_sha256, replay_sha256)?
        .with_context(|| format!("refcache {path:?} missing immediately after write"))?;
    Ok((cached, CacheStatus::Wrote))
}

/// Ensure the cache at `path` is current without returning a reader (for `--precompute`).
pub fn ensure_written<F>(
    path: &Path,
    replay: &lockstep::InputReplay,
    frame_count: u32,
    ref_wasm_sha256: &str,
    rom_sha256: &str,
    replay_sha256: &str,
    make_reference: F,
) -> Result<CacheStatus>
where
    F: FnOnce() -> Result<WasmCandidate>,
{
    if let Ok(Some(_)) = load(path, ref_wasm_sha256, rom_sha256, replay_sha256) {
        return Ok(CacheStatus::AlreadyCurrent);
    }
    let mut reference = make_reference()?;
    write_from_wasm(
        path,
        &mut reference,
        replay,
        frame_count,
        ref_wasm_sha256.to_string(),
        rom_sha256.to_string(),
        replay_sha256.to_string(),
    )?;
    Ok(CacheStatus::Wrote)
}

/// Run the reference wasm through the replay, capture frames/audio/metadata/fuel/RAM,
/// and atomically write a v2 `.refcache` file.
pub fn write_from_wasm(
    path: &Path,
    reference: &mut WasmCandidate,
    replay: &lockstep::InputReplay,
    frame_count: u32,
    ref_wasm_sha256: String,
    rom_sha256: String,
    replay_sha256: String,
) -> Result<()> {
    let n = frame_count as usize;
    let bit_bytes = n.div_ceil(8);
    let mut ref_new_run_bits = vec![0u8; bit_bytes];
    let mut ref_is_flat_bits = vec![0u8; bit_bytes];
    let mut frame_same_as_prev_bits = vec![0u8; bit_bytes];

    let mut unique_frames_le: Vec<u8> = Vec::new();
    let mut audio_samples_per_frame = Vec::with_capacity(n);
    let mut ref_audio_rms = Vec::with_capacity(n);
    let mut audio_i16: Vec<i16> = Vec::with_capacity(n * 735);
    let mut ref_defects: Vec<f32> = Vec::with_capacity(n);
    let mut prev_idx: Box<[u16; NES_PIXELS]> = Box::new([0; NES_PIXELS]);

    for _ in 0..reference.boot_frames() {
        reference.run_frame_index_only();
        let _ = reference.drain_audio();
    }

    for frame in 0..frame_count {
        let fi = frame as usize;
        reference.set_keys(replay.keys_at(frame));
        reference.run_frame_index_only();

        let idx = reference.index_framebuffer();
        let same_as_prev = frame > 0 && idx == &*prev_idx;
        if same_as_prev {
            set_bit(&mut frame_same_as_prev_bits, fi);
            if get_bit(&ref_is_flat_bits, fi - 1) {
                set_bit(&mut ref_is_flat_bits, fi);
            }
        } else {
            append_u16_le(&mut unique_frames_le, idx);
            if is_flat_frame_idx(idx) {
                set_bit(&mut ref_is_flat_bits, fi);
            }
            let in_motion = frame == 0 || video::ref_in_motion_idx(&prev_idx, idx);
            if in_motion {
                set_bit(&mut ref_new_run_bits, fi);
                if frame > 0 {
                    ref_defects.push(video::ssim_floored_idx(&prev_idx, idx));
                }
            }
            prev_idx.copy_from_slice(idx);
        }

        let samples = reference.drain_audio();
        audio_samples_per_frame.push(samples.len() as u32);
        ref_audio_rms.push(audio::rms(&samples) as f32);
        audio_i16.extend_from_slice(&samples);
    }

    let ref_run_frame_fuel = reference.run_frame_fuel();
    let ref_run_frame_calls = reference.run_frame_calls();
    let ref_peak_memory_bytes = reference.memory_bytes();

    let frame_diff_threshold = defect_threshold_clamped(&mut ref_defects);
    let audio_rate = reference.audio_rate();
    let (ref_spec, ref_flags, audio_tau) = audio::precompute_reference_audio(&audio_i16, audio_rate);
    let audio_diff_threshold = audio_tau as f32;

    let mut ref_logmel_flat = Vec::with_capacity(ref_spec.len() * LOGMEL_N_MEL);
    for frame in &ref_spec {
        ref_logmel_flat.extend_from_slice(frame);
    }
    let ref_audio_flags_packed: Vec<u8> = ref_flags
        .iter()
        .map(|f| (u8::from(f.silent)) | (u8::from(f.null) << 1))
        .collect();

    let mut audio_le_bytes = Vec::with_capacity(audio_i16.len() * 2);
    append_i16_le(&mut audio_le_bytes, &audio_i16);

    let header = ReferenceCacheHeader {
        magic: CACHE_MAGIC,
        version: CACHE_VERSION,
        ref_wasm_sha256,
        rom_sha256,
        replay_sha256,
        frame_count,
        audio_rate,
        frame_diff_threshold,
        audio_diff_threshold,
        ref_run_frame_fuel,
        ref_run_frame_calls,
        ref_peak_memory_bytes,
        ref_new_run_bits,
        ref_is_flat_bits,
        frame_same_as_prev_bits,
        audio_samples_per_frame,
        ref_audio_rms,
        audio_le_bytes,
        ref_logmel_flat,
        ref_audio_flags_packed,
    };

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {parent:?}"))?;
    }
    let tmp_id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("refcache.tmp.{}.{tmp_id}", std::process::id()));
    {
        let file = std::fs::File::create(&tmp_path).with_context(|| format!("create {tmp_path:?}"))?;
        let mut zstd_writer = zstd::Encoder::new(BufWriter::with_capacity(ZSTD_WRITE_BUF, file), 3)
            .context("init zstd encoder")?;
        let header_bytes = bincode::serialize(&header).context("bincode serialize header")?;
        zstd_writer
            .write_all(&header_bytes)
            .context("write header to zstd")?;
        zstd_writer
            .write_all(&unique_frames_le)
            .context("write frames to zstd")?;
        zstd_writer.finish().context("zstd finish")?;
    }
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("rename {tmp_path:?} -> {path:?}"))?;
    Ok(())
}

/// Open and validate a v2 cache header, returning a streaming `CachedReference`.
/// Reads ONLY the header (~0.1–2 MiB); frames stay compressed on disk and are
/// streamed on demand in `run_frame`.
pub fn load(
    path: &Path,
    expected_ref_wasm_sha256: &str,
    expected_rom_sha256: &str,
    expected_replay_sha256: &str,
) -> Result<Option<CachedReference>> {
    if !path.exists() {
        return Ok(None);
    }
    let file = std::fs::File::open(path).with_context(|| format!("open {path:?}"))?;
    let zstd_dec = zstd::Decoder::with_buffer(BufReader::with_capacity(ZSTD_READ_BUF, file))
        .context("init zstd decoder")?;
    let mut reader = BufReader::with_capacity(ZSTD_READ_BUF, zstd_dec);

    let Ok(header) = bincode::deserialize_from::<_, ReferenceCacheHeader>(&mut reader) else {
        eprintln!("note: {path:?} is not a v{CACHE_VERSION} NES reference cache; recomputing.");
        return Ok(None);
    };

    if header.magic != CACHE_MAGIC || header.version != CACHE_VERSION {
        eprintln!("note: {path:?} has an old cache format; recomputing.");
        return Ok(None);
    }
    if header.ref_wasm_sha256 != expected_ref_wasm_sha256
        || header.rom_sha256 != expected_rom_sha256
        || header.replay_sha256 != expected_replay_sha256
    {
        return Ok(None);
    }

    let n = header.frame_count as usize;
    if header.audio_samples_per_frame.len() != n {
        bail!(
            "{path:?} corrupt: audio_samples_per_frame has {} entries, expected {n}",
            header.audio_samples_per_frame.len()
        );
    }
    let expected_audio_samples: u64 = header
        .audio_samples_per_frame
        .iter()
        .map(|&s| u64::from(s))
        .sum();
    if header.audio_le_bytes.len() as u64 != expected_audio_samples * 2 {
        bail!(
            "{path:?} corrupt: audio_le_bytes has {} bytes, expected {}",
            header.audio_le_bytes.len(),
            expected_audio_samples * 2
        );
    }
    if header.ref_logmel_flat.len() != header.ref_audio_flags_packed.len() * LOGMEL_N_MEL {
        bail!("{path:?} corrupt: ref_logmel length mismatch");
    }

    Ok(Some(CachedReference::new(header, reader)))
}

/// Streaming reader over a `.refcache` v2 file.
pub struct CachedReference {
    header: ReferenceCacheHeader,
    ref_logmel: Vec<LogMelFrame>,
    ref_audio_flags: Vec<FrameFlags>,
    reader: BufReader<zstd::Decoder<'static, BufReader<std::fs::File>>>,
    frame_cursor: i64,
    #[allow(dead_code)]
    frame_bytes_scratch: Box<[u8; FRAME_BYTES]>,
    index_scratch: Box<[u16; NES_PIXELS]>,
    rgba_scratch: Box<[u32; NES_PIXELS]>,
    audio_offset_samples: usize,
}

/// Owned precomputed metadata split out of `CachedReference` so the frame
/// stream can be mutably borrowed by `lockstep_with_options` simultaneously.
pub struct CachedRefMeta {
    pub frame_diff_threshold: f32,
    pub audio_diff_threshold: f32,
    pub ref_run_frame_fuel: u64,
    pub ref_run_frame_calls: u64,
    pub ref_peak_memory_bytes: u64,
    pub audio_rate: u32,
    pub ref_new_run_bits: Vec<u8>,
    pub ref_is_flat_bits: Vec<u8>,
    pub ref_audio_rms: Vec<f32>,
    pub audio_le_bytes: Vec<u8>,
    pub ref_logmel: Vec<LogMelFrame>,
    pub ref_audio_flags: Vec<FrameFlags>,
}

impl CachedRefMeta {
    pub fn as_precomputed(&self) -> PrecomputedRefMeta<'_> {
        PrecomputedRefMeta {
            frame_diff_threshold: self.frame_diff_threshold,
            audio_diff_threshold: self.audio_diff_threshold,
            ref_new_run_bits: &self.ref_new_run_bits,
            ref_is_flat_bits: &self.ref_is_flat_bits,
            ref_audio_rms: &self.ref_audio_rms,
            ref_logmel: &self.ref_logmel,
            ref_audio_flags: &self.ref_audio_flags,
            ref_audio_le_bytes: &self.audio_le_bytes,
        }
    }
}

/// Frame-streaming half of `CachedReference` implementing `Reference`.
pub struct CachedFrameStream {
    frame_count: u32,
    audio_rate: u32,
    frame_same_as_prev_bits: Vec<u8>,
    reader: BufReader<zstd::Decoder<'static, BufReader<std::fs::File>>>,
    frame_cursor: i64,
    #[allow(dead_code)]
    frame_bytes_scratch: Box<[u8; FRAME_BYTES]>,
    index_scratch: Box<[u16; NES_PIXELS]>,
    rgba_scratch: Box<[u32; NES_PIXELS]>,
}

impl CachedFrameStream {
    fn advance_frame(&mut self, expand_rgba: bool) {
        self.frame_cursor += 1;
        let Ok(idx) = usize::try_from(self.frame_cursor) else {
            return;
        };
        if idx >= self.frame_count as usize {
            return;
        }
        if idx > 0 && get_bit(&self.frame_same_as_prev_bits, idx) {
            return;
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `index_scratch` is `[u16; NES_PIXELS]` (`FRAME_BYTES` writable bytes, LE).
            let dst = unsafe {
                std::slice::from_raw_parts_mut(
                    self.index_scratch.as_mut_ptr().cast::<u8>(),
                    FRAME_BYTES,
                )
            };
            if self.reader.read_exact(dst).is_err() {
                return;
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            if self.reader.read_exact(&mut self.frame_bytes_scratch[..]).is_err() {
                return;
            }
            for (i, c) in self.frame_bytes_scratch.chunks_exact(2).enumerate() {
                self.index_scratch[i] = u16::from_le_bytes([c[0], c[1]]);
            }
        }
        if expand_rgba {
            for (dst, &px) in self.rgba_scratch.iter_mut().zip(self.index_scratch.iter()) {
                *dst = index_to_rgba(px);
            }
        }
    }
}

impl Reference for CachedFrameStream {
    fn name(&self) -> &str {
        "reference (cached)"
    }

    fn run_frame(&mut self) {
        self.advance_frame(true);
    }

    fn run_frame_index_only(&mut self) {
        self.advance_frame(false);
    }

    fn set_keys(&mut self, _keys: u16) {}

    fn framebuffer(&self) -> &[u32; NES_PIXELS] {
        &self.rgba_scratch
    }

    fn index_framebuffer(&self) -> &[u16; NES_PIXELS] {
        &self.index_scratch
    }

    fn audio_rate(&self) -> u32 {
        self.audio_rate
    }
}

impl CachedReference {
    /// Split into `(CachedFrameStream, CachedRefMeta)` so lockstep can drive
    /// the frame stream while borrowing the precomputed metadata.
    pub fn into_parts(self) -> (CachedFrameStream, CachedRefMeta) {
        let stream = CachedFrameStream {
            frame_count: self.header.frame_count,
            audio_rate: self.header.audio_rate,
            frame_same_as_prev_bits: self.header.frame_same_as_prev_bits,
            reader: self.reader,
            frame_cursor: self.frame_cursor,
            frame_bytes_scratch: self.frame_bytes_scratch,
            index_scratch: self.index_scratch,
            rgba_scratch: self.rgba_scratch,
        };
        let meta = CachedRefMeta {
            frame_diff_threshold: self.header.frame_diff_threshold,
            audio_diff_threshold: self.header.audio_diff_threshold,
            ref_run_frame_fuel: self.header.ref_run_frame_fuel,
            ref_run_frame_calls: self.header.ref_run_frame_calls,
            ref_peak_memory_bytes: self.header.ref_peak_memory_bytes,
            audio_rate: self.header.audio_rate,
            ref_new_run_bits: self.header.ref_new_run_bits,
            ref_is_flat_bits: self.header.ref_is_flat_bits,
            ref_audio_rms: self.header.ref_audio_rms,
            audio_le_bytes: self.header.audio_le_bytes,
            ref_logmel: self.ref_logmel,
            ref_audio_flags: self.ref_audio_flags,
        };
        (stream, meta)
    }

    fn new(
        header: ReferenceCacheHeader,
        reader: BufReader<zstd::Decoder<'static, BufReader<std::fs::File>>>,
    ) -> Self {
        let n_mel = header.ref_audio_flags_packed.len();
        let mut ref_logmel = Vec::with_capacity(n_mel);
        for chunk in header.ref_logmel_flat.chunks_exact(LOGMEL_N_MEL) {
            let mut arr = [0.0f64; LOGMEL_N_MEL];
            arr.copy_from_slice(chunk);
            ref_logmel.push(arr);
        }
        let ref_audio_flags = header
            .ref_audio_flags_packed
            .iter()
            .map(|&b| FrameFlags {
                silent: (b & 1) != 0,
                null: (b & 2) != 0,
            })
            .collect();
        Self {
            header,
            ref_logmel,
            ref_audio_flags,
            reader,
            frame_cursor: -1,
            frame_bytes_scratch: Box::new([0u8; FRAME_BYTES]),
            index_scratch: Box::new([0u16; NES_PIXELS]),
            rgba_scratch: Box::new([0u32; NES_PIXELS]),
            audio_offset_samples: 0,
        }
    }

    /// Reference fuel/memory recorded during precompute.
    pub fn ref_resource_use(&self) -> (u64, u64, u64) {
        (
            self.header.ref_run_frame_fuel,
            self.header.ref_run_frame_calls,
            self.header.ref_peak_memory_bytes,
        )
    }

    /// Precomputed reference metadata for `lockstep_with_options`.
    pub fn precomputed_meta(&self) -> PrecomputedRefMeta<'_> {
        PrecomputedRefMeta {
            frame_diff_threshold: self.header.frame_diff_threshold,
            audio_diff_threshold: self.header.audio_diff_threshold,
            ref_new_run_bits: &self.header.ref_new_run_bits,
            ref_is_flat_bits: &self.header.ref_is_flat_bits,
            ref_audio_rms: &self.header.ref_audio_rms,
            ref_logmel: &self.ref_logmel,
            ref_audio_flags: &self.ref_audio_flags,
            ref_audio_le_bytes: &self.header.audio_le_bytes,
        }
    }

    /// Raw little-endian mono i16 PCM bytes for writing `<tc>.ref.wav`.
    pub fn ref_audio_le_bytes(&self) -> &[u8] {
        &self.header.audio_le_bytes
    }

    /// Score a load failure as silence, using precomputed ref spectrogram.
    pub fn missing_candidate_audio_score(&self) -> Option<f64> {
        audio::score_logmel_from_ref_spec(
            &self.ref_logmel,
            &self.ref_audio_flags,
            &[],
            self.header.audio_rate,
            f64::from(self.header.audio_diff_threshold),
        )
        .map(|score| score.mean)
    }

    fn advance_frame(&mut self, expand_rgba: bool) {
        self.frame_cursor += 1;
        let Ok(idx) = usize::try_from(self.frame_cursor) else {
            return;
        };
        if idx >= self.header.frame_count as usize {
            return;
        }
        if idx > 0 && get_bit(&self.header.frame_same_as_prev_bits, idx) {
            return;
        }
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `index_scratch` is `[u16; NES_PIXELS]` (`FRAME_BYTES` writable bytes, LE).
            let dst = unsafe {
                std::slice::from_raw_parts_mut(
                    self.index_scratch.as_mut_ptr().cast::<u8>(),
                    FRAME_BYTES,
                )
            };
            if self.reader.read_exact(dst).is_err() {
                return;
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            if self.reader.read_exact(&mut self.frame_bytes_scratch[..]).is_err() {
                return;
            }
            for (i, c) in self.frame_bytes_scratch.chunks_exact(2).enumerate() {
                self.index_scratch[i] = u16::from_le_bytes([c[0], c[1]]);
            }
        }
        if expand_rgba {
            for (dst, &px) in self.rgba_scratch.iter_mut().zip(self.index_scratch.iter()) {
                *dst = index_to_rgba(px);
            }
        }
    }
}

impl Reference for CachedReference {
    fn name(&self) -> &str {
        "reference (cached)"
    }

    fn run_frame(&mut self) {
        self.advance_frame(true);
    }

    fn run_frame_index_only(&mut self) {
        self.advance_frame(false);
    }

    fn set_keys(&mut self, _keys: u16) {}

    fn framebuffer(&self) -> &[u32; NES_PIXELS] {
        &self.rgba_scratch
    }

    fn index_framebuffer(&self) -> &[u16; NES_PIXELS] {
        &self.index_scratch
    }

    fn drain_audio(&mut self) -> Vec<i16> {
        let Ok(idx) = usize::try_from(self.frame_cursor) else {
            return Vec::new();
        };
        if idx >= self.header.frame_count as usize {
            return Vec::new();
        }
        let n = self.header.audio_samples_per_frame[idx] as usize;
        let byte_start = self.audio_offset_samples * 2;
        let byte_end = byte_start + n * 2;
        self.audio_offset_samples += n;
        let slice = &self.header.audio_le_bytes[byte_start..byte_end];
        #[cfg(target_endian = "little")]
        {
            let mut out = vec![0i16; n];
            // SAFETY: `out` has `n * 2` writable bytes and target is little-endian.
            let dst = unsafe {
                std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), n * 2)
            };
            dst.copy_from_slice(slice);
            out
        }
        #[cfg(not(target_endian = "little"))]
        slice
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    fn audio_rate(&self) -> u32 {
        self.header.audio_rate
    }
}

fn append_u16_le(dst: &mut Vec<u8>, src: &[u16]) {
    #[cfg(target_endian = "little")]
    {
        // SAFETY: `u16` has no padding and target is little-endian.
        let bytes = unsafe {
            std::slice::from_raw_parts(src.as_ptr().cast::<u8>(), std::mem::size_of_val(src))
        };
        dst.extend_from_slice(bytes);
    }
    #[cfg(not(target_endian = "little"))]
    for &v in src {
        dst.extend_from_slice(&v.to_le_bytes());
    }
}

fn append_i16_le(dst: &mut Vec<u8>, src: &[i16]) {
    #[cfg(target_endian = "little")]
    {
        // SAFETY: `i16` has no padding and target is little-endian.
        let bytes = unsafe {
            std::slice::from_raw_parts(src.as_ptr().cast::<u8>(), std::mem::size_of_val(src))
        };
        dst.extend_from_slice(bytes);
    }
    #[cfg(not(target_endian = "little"))]
    for &v in src {
        dst.extend_from_slice(&v.to_le_bytes());
    }
}

/// Quick statistics for logging + CI sanity.
pub fn cache_size_summary(corpus_dir: &Path) -> Result<String> {
    let dir = corpus_dir.join("reference-cache");
    if !dir.exists() {
        return Ok("no cache".into());
    }
    let mut count = 0;
    let mut total_bytes = 0u64;
    for entry in std::fs::read_dir(&dir).with_context(|| format!("readdir {dir:?}"))? {
        let entry = entry?;
        if entry.path().extension().and_then(|s| s.to_str()) == Some("refcache") {
            count += 1;
            total_bytes += entry.metadata()?.len();
        }
    }
    Ok(format!(
        "{count} cache files, {:.1} MB on disk",
        total_bytes as f64 / 1024.0 / 1024.0
    ))
}
