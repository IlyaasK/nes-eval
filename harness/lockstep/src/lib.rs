//! Lockstep frame comparison against a reference emulator.
//!
//! The grader drives this. It instantiates a reference and a candidate
//! (both wasm modules implementing spec/ABI.md, hosted in wasmtime), feeds
//! both the same ROM and the same frame-indexed input log, and compares
//! framebuffers every frame.
//!
//! Everything is generic over the `Reference` trait. Adding another
//! reference is one more impl with no changes to `lockstep()`.
//!
//! Forked from GBA Eval (github.com/mechanize-work/gba-eval, MIT) and
//! adapted to the NES: 256×240 frames, palette-index framebuffers mapped
//! through one fixed palette, mono audio.

pub mod audio;
pub mod media;
pub mod palette;
pub mod replay;
pub mod result;
pub mod video;
pub mod video_encode;

pub use replay::InputReplay;
pub use result::{CompareResult, FrameDiff};
pub use audio::{derive_threshold as derive_audio_threshold, score_logmel};
pub use video::{
    defect_threshold_clamped, luma_mae, ref_in_motion,
    ENDSTATE_TAU, SHARPNESS, TAU_MAX, TAU_MIN, TAU_PERCENTILE,
};

pub const NES_W: usize = 256;
pub const NES_H: usize = 240;
pub const NES_PIXELS: usize = NES_W * NES_H;

// ─────────────────────────────────────────────────────────────────────────
// Reference trait — what every comparison target implements.
// ─────────────────────────────────────────────────────────────────────────

/// An emulator we can drive frame-by-frame.
///
/// Both sides of a comparison implement this — the reference and the
/// candidate. `lockstep()` doesn't care which is which.
pub trait Reference {
    fn name(&self) -> &str;

    /// Advance one frame. After this returns, `framebuffer()` holds the
    /// frame just rendered (scanlines 0–239, see spec/ABI.md "Frames").
    fn run_frame(&mut self);

    /// Advance one frame updating only `index_framebuffer()`, skipping
    /// the palette-to-RGBA expansion when RGB pixels aren't needed.
    fn run_frame_index_only(&mut self) {
        self.run_frame();
    }

    /// Advance one frame without even copying the framebuffer out of guest
    /// memory yet. Pair with `framebuffer_matches_indices` and
    /// `materialize_indices` for zero-copy exact-match comparison.
    fn run_frame_step_only(&mut self) {
        self.run_frame_index_only();
    }

    /// Fast exact-match check against an expected palette-index framebuffer.
    fn framebuffer_matches_indices(&self, expected: &[u16; NES_PIXELS]) -> bool {
        self.index_framebuffer() == expected
    }

    /// True if the most recent `run_frame*` call trapped (or ran out of fuel).
    /// Prevents trap-and-freeze candidates from scoring 1.0 on stale frames.
    fn last_frame_trapped(&self) -> bool {
        false
    }

    /// Ensure `index_framebuffer()` holds the frame from the last
    /// `run_frame_step_only()` call.
    fn materialize_indices(&mut self) {}

    /// Active-high controller 1, NES shift order. Bit 0=A, 1=B, 2=Select,
    /// 3=Start, 4=Up, 5=Down, 6=Left, 7=Right. Latched until next call.
    fn set_keys(&mut self, keys: u16);

    /// 256×240 pixels, 0xAABBGGRR, already mapped from palette indices
    /// through `palette::index_to_rgba`. Alpha is 0xFF. The same buffer
    /// gets overwritten each `run_frame()`.
    fn framebuffer(&self) -> &[u32; NES_PIXELS];

    /// The same frame as `framebuffer()`, before palette mapping:
    /// `(emphasis << 6) | colour` per pixel, masked to 9 bits. This is
    /// what the reference cache stores.
    fn index_framebuffer(&self) -> &[u16; NES_PIXELS];

    /// Drain audio produced since the last drain: mono i16 samples,
    /// ~735 per frame at 44.1 kHz. Backends that don't support audio
    /// return empty.
    fn drain_audio(&mut self) -> Vec<i16> {
        Vec::new()
    }

    /// Drain audio directly into a caller-owned buffer (reusing capacity
    /// across frames to avoid per-frame allocations).
    fn drain_audio_into(&mut self, out: &mut Vec<i16>) {
        out.clear();
        out.extend_from_slice(&self.drain_audio());
    }

    /// Discard pending audio samples without copying them into host memory.
    fn discard_pending_audio(&mut self) {
        let _ = self.drain_audio();
    }

    /// Sample rate of `drain_audio()` output in Hz. The ABI fixes it at
    /// 44 100.
    fn audio_rate(&self) -> u32 {
        44_100
    }

    /// Frames between init and "the framebuffer holds game frame 0".
    /// The ABI says `load_rom()` leaves you AT frame 0, so conformant
    /// candidates and the reference return 0. Kept from GBA Eval for
    /// candidates that wrap an emulator with a warmup cost (optional
    /// `emu_boot_frames` export).
    ///
    /// `lockstep()` burns each side's boot frames before comparing, so
    /// "frame N" means the same thing on both.
    fn boot_frames(&self) -> u32 {
        0
    }
}

/// Forward to the boxed impl. Lets `lockstep()`'s `&mut impl Reference`
/// signature accept a `Box<dyn Reference>` — the grader doesn't need
/// to know the concrete type at all.
///
/// Every defaulted trait method MUST be forwarded here — the trait
/// default would silently shadow the boxed impl's override otherwise.
impl Reference for Box<dyn Reference> {
    fn name(&self) -> &str { (**self).name() }
    fn run_frame(&mut self) { (**self).run_frame() }
    fn run_frame_index_only(&mut self) { (**self).run_frame_index_only() }
    fn run_frame_step_only(&mut self) { (**self).run_frame_step_only() }
    fn framebuffer_matches_indices(&self, expected: &[u16; NES_PIXELS]) -> bool {
        (**self).framebuffer_matches_indices(expected)
    }
    fn last_frame_trapped(&self) -> bool { (**self).last_frame_trapped() }
    fn materialize_indices(&mut self) { (**self).materialize_indices() }
    fn set_keys(&mut self, keys: u16) { (**self).set_keys(keys) }
    fn framebuffer(&self) -> &[u32; NES_PIXELS] { (**self).framebuffer() }
    fn index_framebuffer(&self) -> &[u16; NES_PIXELS] { (**self).index_framebuffer() }
    fn drain_audio(&mut self) -> Vec<i16> { (**self).drain_audio() }
    fn drain_audio_into(&mut self, out: &mut Vec<i16>) { (**self).drain_audio_into(out) }
    fn discard_pending_audio(&mut self) { (**self).discard_pending_audio() }
    fn audio_rate(&self) -> u32 { (**self).audio_rate() }
    fn boot_frames(&self) -> u32 { (**self).boot_frames() }
}

// ─────────────────────────────────────────────────────────────────────────
// Pixel comparison
// ─────────────────────────────────────────────────────────────────────────

/// The RGB part of a framebuffer pixel, alpha masked.
///
/// GBA Eval quantized to 5 bits per channel here because GBA emulators
/// expand 5-bit colour to 8 bits in different ways. NES candidates hand
/// over palette indices instead, and every index goes through the same
/// fixed table (`palette::index_to_rgba`), so two pixels have the same RGB
/// exactly when the candidates computed the same NES colour. No
/// quantization is needed.
#[inline]
pub fn rgb(px: u32) -> u32 {
    px & 0x00FF_FFFF
}

/// Per-frame count of pixels whose colour differs.
pub fn diff_frame(a: &[u32; NES_PIXELS], b: &[u32; NES_PIXELS]) -> usize {
    if a == b {
        return 0;
    }
    let mut count = 0;
    for i in 0..NES_PIXELS {
        if rgb(a[i]) != rgb(b[i]) {
            count += 1;
        }
    }
    count
}

/// Index-space equivalent of `diff_frame`.
pub fn diff_frame_idx(a: &[u16; NES_PIXELS], b: &[u16; NES_PIXELS]) -> usize {
    if a == b {
        return 0;
    }
    let mut count = 0;
    for i in 0..NES_PIXELS {
        let pa = a[i];
        let pb = b[i];
        if pa != pb
            && palette::INDEX_TO_RGBA[(pa & 0x1FF) as usize]
                != palette::INDEX_TO_RGBA[(pb & 0x1FF) as usize]
        {
            count += 1;
        }
    }
    count
}

/// Per-frame diff with first-mismatch coordinates. Slower; for diagnostics.
pub fn diff_frame_detail(
    frame: u32,
    a: &[u32; NES_PIXELS],
    b: &[u32; NES_PIXELS],
) -> FrameDiff {
    let mut count = 0;
    let mut first = None;
    for i in 0..NES_PIXELS {
        if rgb(a[i]) != rgb(b[i]) {
            if first.is_none() {
                first = Some((i % NES_W, i / NES_W, a[i], b[i]));
            }
            count += 1;
        }
    }
    FrameDiff { frame, differing_pixels: count, first_diff: first }
}

// ─────────────────────────────────────────────────────────────────────────
// Lockstep — the comparison kernel
// ─────────────────────────────────────────────────────────────────────────

/// A frame "diverges" if it differs by more than this many pixels.
/// Not zero — sprite-edge races and similar can produce a handful of
/// pixel-level differences even on correct emulators. Real bugs
/// produce hundreds.
pub const NOISE_FLOOR: usize = 8;

/// Drive both emulators in lockstep, applying the same inputs each frame.
///
/// Each side burns its `boot_frames()` first to align "frame 0" to the
/// same game state. After that, frame N means the same thing on both.
///
/// `inputs` is indexed by post-boot frame number.
/// RMS threshold below which a frame is considered silent. ~-50 dB in i16
/// space.
const SILENCE_RMS: f64 = 100.0;

/// Precomputed reference-only metrics from `.refcache` v2 so `lockstep_with_options`
/// never recomputes reference thresholds, ref-to-ref SSIM, ref flatness, or ref FFTs.
pub struct PrecomputedRefMeta<'a> {
    pub frame_diff_threshold: f32,
    pub audio_diff_threshold: f32,
    /// Bit-packed per-frame motion flags (`new_run[frame]`).
    pub ref_new_run_bits: &'a [u8],
    /// Bit-packed per-frame flat-screen flags (`is_flat_frame(ref_fb)`).
    pub ref_is_flat_bits: &'a [u8],
    /// Precomputed per-frame reference audio RMS.
    pub ref_audio_rms: &'a [f32],
    /// Precomputed reference log-mel spectrogram and frame flags.
    pub ref_logmel: &'a [audio::LogMelFrame],
    pub ref_audio_flags: &'a [audio::FrameFlags],
    /// Raw little-endian `i16` reference audio stream (from `.refcache` v2) for
    /// signed waveform polarity/phase verification.
    pub ref_audio_le_bytes: &'a [u8],
}

impl PrecomputedRefMeta<'_> {
    #[inline]
    fn bit(bits: &[u8], i: usize) -> bool {
        bits.get(i >> 3).is_some_and(|&b| (b & (1 << (i & 7))) != 0)
    }

    #[inline]
    pub fn is_new_run(&self, frame: usize) -> bool {
        Self::bit(self.ref_new_run_bits, frame)
    }

    #[inline]
    pub fn is_ref_flat(&self, frame: usize) -> bool {
        Self::bit(self.ref_is_flat_bits, frame)
    }
}

/// Optional fine-grained timing breakdown for profiling `lockstep_with_options`.
/// Never serialized into outputs (zero impact on determinism).
#[derive(Default, Debug, Clone, Copy)]
pub struct LockstepTiming {
    pub ref_frame_us: u64,
    pub cand_frame_us: u64,
    pub video_cmp_us: u64,
    pub audio_drain_us: u64,
    pub audio_fft_us: u64,
}

pub fn lockstep(
    reference: &mut impl Reference,
    candidate: &mut impl Reference,
    n_frames: u32,
    inputs: &InputReplay,
    video: Option<&mut video_encode::VideoEncoder>,
) -> LockstepOutput {
    lockstep_with_options(reference, candidate, n_frames, inputs, video, None, true, None)
}

/// Drive both emulators in lockstep, optionally using precomputed reference
/// metadata from `.refcache` v2 and skipping audio scoring when `score_audio`
/// is false (testcases without an `audio_subsystem`).
#[allow(clippy::too_many_arguments)]
pub fn lockstep_with_options(
    reference: &mut impl Reference,
    candidate: &mut impl Reference,
    n_frames: u32,
    inputs: &InputReplay,
    mut video: Option<&mut video_encode::VideoEncoder>,
    precomputed: Option<&PrecomputedRefMeta<'_>>,
    score_audio: bool,
    mut timing: Option<&mut LockstepTiming>,
) -> LockstepOutput {
    for _ in 0..reference.boot_frames() {
        reference.run_frame_index_only();
        let _ = reference.drain_audio();
    }
    for _ in 0..candidate.boot_frames() {
        candidate.run_frame_index_only();
        let _ = candidate.drain_audio();
    }

    let mut r = CompareResult::new(n_frames);
    let audio_rate = reference.audio_rate();
    let mut ref_audio: Vec<i16> = Vec::new();
    let mut cand_audio: Vec<i16> = if score_audio {
        Vec::with_capacity(n_frames as usize * 735)
    } else {
        Vec::new()
    };

    let need_ref_motion = precomputed.is_none();
    let mut prev_ref_idx: Box<[u16; NES_PIXELS]> = Box::new([0; NES_PIXELS]);
    let mut ref_defects: Vec<f32> = if need_ref_motion {
        Vec::with_capacity(n_frames as usize)
    } else {
        Vec::new()
    };
    let mut new_run: Vec<bool> = if need_ref_motion {
        Vec::with_capacity(n_frames as usize)
    } else {
        Vec::new()
    };

    let mut cand_audio_frame: Vec<i16> = Vec::with_capacity(1024);
    let profile = timing.is_some();

    for frame in 0..n_frames {
        let keys = inputs.keys_at(frame);
        reference.set_keys(keys);
        candidate.set_keys(keys);
        if profile {
            let t0 = std::time::Instant::now();
            if video.is_some() {
                reference.run_frame();
            } else {
                reference.run_frame_index_only();
            }
            let t1 = std::time::Instant::now();
            if video.is_some() {
                candidate.run_frame();
            } else {
                candidate.run_frame_step_only();
            }
            let t2 = std::time::Instant::now();
            if let Some(tm) = timing.as_deref_mut() {
                tm.ref_frame_us += (t1 - t0).as_micros() as u64;
                tm.cand_frame_us += (t2 - t1).as_micros() as u64;
            }
        } else if video.is_some() {
            reference.run_frame();
            candidate.run_frame();
        } else {
            reference.run_frame_index_only();
            candidate.run_frame_step_only();
        }

        // ── Video ──
        let tv0 = if profile { Some(std::time::Instant::now()) } else { None };
        if let Some(enc) = video.as_deref_mut() {
            if let Err(e) = enc.push(reference.framebuffer(), candidate.framebuffer()) {
                eprintln!("warning: video encoder failed on frame {frame}: {e}");
                video = None;
            }
        }

        let ref_idx = reference.index_framebuffer();
        if candidate.last_frame_trapped() {
            // Trapped frames MUST never earn credit from a stale previous framebuffer.
            r.histogram.push(1.0);
            r.audit_luma_mae_frames.push(1.0);
            r.diverging_frames += 1;
            r.total_diff_pixels += NES_PIXELS as u64;
            if r.first_diverge_frame.is_none() {
                r.first_diverge_frame = Some(frame);
            }
            r.max_diff_pixels = NES_PIXELS;
            r.max_diff_frame = Some(frame);
        } else if candidate.framebuffer_matches_indices(ref_idx) {
            r.histogram.push(0.0);
            r.audit_luma_mae_frames.push(0.0);
        } else {
            candidate.materialize_indices();
            let cand_idx = candidate.index_framebuffer();
            if ref_idx == cand_idx {
                r.histogram.push(0.0);
                r.audit_luma_mae_frames.push(0.0);
            } else {
                let mut defect = video::ssim_floored_idx(ref_idx, cand_idx);
                let ref_flat = match precomputed {
                    Some(m) => m.is_ref_flat(frame as usize),
                    None => is_flat_frame_idx(ref_idx),
                };
                if !ref_flat && is_flat_frame_idx(cand_idx) {
                    defect = 1.0;
                }
                r.histogram.push(defect);
                r.audit_luma_mae_frames.push(video::luma_mae_idx(ref_idx, cand_idx));

                let raw_diff = diff_frame_idx(ref_idx, cand_idx);
                if raw_diff > NOISE_FLOOR {
                    r.diverging_frames += 1;
                    r.total_diff_pixels += raw_diff as u64;
                    if r.first_diverge_frame.is_none() {
                        r.first_diverge_frame = Some(frame);
                    }
                    if raw_diff > r.max_diff_pixels {
                        r.max_diff_pixels = raw_diff;
                        r.max_diff_frame = Some(frame);
                    }
                }
            }
        }

        if need_ref_motion {
            let in_motion = frame == 0 || video::ref_in_motion_idx(&prev_ref_idx, ref_idx);
            new_run.push(in_motion);
            if frame > 0 && in_motion {
                ref_defects.push(video::ssim_floored_idx(&prev_ref_idx, ref_idx));
            }
            prev_ref_idx.copy_from_slice(ref_idx);
        }
        if let (Some(t0), Some(tm)) = (tv0, timing.as_deref_mut()) {
            tm.video_cmp_us += t0.elapsed().as_micros() as u64;
        }

        // ── Audio ──
        let ta0 = if profile { Some(std::time::Instant::now()) } else { None };
        let ref_rms = match precomputed {
            Some(m) => f64::from(m.ref_audio_rms.get(frame as usize).copied().unwrap_or(0.0)),
            None => {
                let ra = reference.drain_audio();
                let rms = audio::rms(&ra);
                if score_audio {
                    ref_audio.extend_from_slice(&ra);
                }
                rms
            }
        };
        let need_rms = ref_rms > SILENCE_RMS;
        if score_audio || need_rms {
            candidate.drain_audio_into(&mut cand_audio_frame);
            if need_rms {
                let cand_rms = audio::rms(&cand_audio_frame);
                r.audio_rms_ratio.push(Some((cand_rms / ref_rms) as f32));
            } else {
                r.audio_rms_ratio.push(None);
            }
            if score_audio {
                cand_audio.extend_from_slice(&cand_audio_frame);
            }
        } else {
            candidate.discard_pending_audio();
            r.audio_rms_ratio.push(None);
        }
        if let (Some(t0), Some(tm)) = (ta0, timing.as_deref_mut()) {
            tm.audio_drain_us += t0.elapsed().as_micros() as u64;
        }
    }
    // Ensure final framebuffer is materialized for downstream PNG writing.
    candidate.materialize_indices();

    // Audio scoring: skip completely when this testcase has no audio_subsystem.
    let tf0 = if profile { Some(std::time::Instant::now()) } else { None };
    if let Some(m) = precomputed {
        r.audio_diff_threshold = m.audio_diff_threshold;
        if score_audio {
            // If running truncated (--max-frames / --quick), compare only the
            // matching prefix of the precomputed reference spectrogram.
            let ref_len = m.ref_logmel.len();
            let prefix = if (n_frames as usize) < m.ref_audio_rms.len() {
                let hop = (audio_rate as usize / 60).max(1);
                if cand_audio.len() < audio::LOGMEL_FFT_SIZE {
                    0
                } else {
                    (1 + (cand_audio.len() - audio::LOGMEL_FFT_SIZE) / hop).min(ref_len)
                }
            } else {
                ref_len
            };
            if let Some(s) = audio::score_logmel_from_ref_spec(
                &m.ref_logmel[..prefix],
                &m.ref_audio_flags[..prefix],
                &cand_audio,
                audio_rate,
                m.audio_diff_threshold as f64,
            ) {
                let gain = audio::loudness_gate_multiplier(&r.audio_rms_ratio);
                let pol = audio::polarity_phase_gate_multiplier_le(m.ref_audio_le_bytes, &cand_audio);
                let mult = gain * pol;
                r.audio_score = Some(s.mean * mult);
                r.audio_frame_scores = s.per_frame.into_iter()
                    .map(|opt| opt.map(|v| (v * mult) as f32))
                    .collect();
            }
        }
        r.frame_diff_threshold = m.frame_diff_threshold;
    } else {
        if score_audio {
            r.audio_diff_threshold = audio::derive_threshold(&ref_audio, audio_rate) as f32;
            if let Some(s) = audio::score_logmel_detailed(
                &ref_audio,
                &cand_audio,
                audio_rate,
                r.audio_diff_threshold as f64,
            ) {
                let gain = audio::loudness_gate_multiplier(&r.audio_rms_ratio);
                let pol = audio::polarity_phase_gate_multiplier(&ref_audio, &cand_audio);
                let mult = gain * pol;
                r.audio_score = Some(s.mean * mult);
                r.audio_frame_scores = s.per_frame.into_iter()
                    .map(|opt| opt.map(|v| (v * mult) as f32))
                    .collect();
            }
        }
        r.frame_diff_threshold = video::defect_threshold_clamped(&mut ref_defects);
    }
    if let (Some(t0), Some(tm)) = (tf0, timing.as_deref_mut()) {
        tm.audio_fft_us += t0.elapsed().as_micros() as u64;
    }

    // Run-collapsed replay score — diagnostic only.
    let tau = r.frame_diff_threshold;
    let mut run_sum = 0.0f64;
    let mut run_len = 0u32;
    let mut run_count = 0u32;
    let mut deduped = 0.0f64;
    for (i, &defect) in r.histogram.iter().enumerate() {
        let is_new = match precomputed {
            Some(m) => m.is_new_run(i),
            None => new_run[i],
        };
        if is_new && run_len > 0 {
            deduped += run_sum / run_len as f64;
            run_count += 1;
            run_sum = 0.0;
            run_len = 0;
        }
        run_sum += CompareResult::frame_score(defect, tau);
        run_len += 1;
    }
    if run_len > 0 {
        deduped += run_sum / run_len as f64;
        run_count += 1;
    }
    r.replay_score_deduped = if run_count > 0 {
        (deduped / run_count as f64) as f32
    } else {
        0.0
    };

    LockstepOutput { result: r, ref_audio, cand_audio, audio_rate }
}

/// Minimum fraction of pixels matching the modal colour for a frame to count as
/// "flat" (candidate stuck on a single colour or painting tiny noise/corners to
/// evade detection). 99.0% still allows real NES minimal HUD/text frames while
/// blocking 1-pixel, 2-pixel anchor, or 80-pixel corner bypasses.
pub const FLAT_FRAME_THRESHOLD: f64 = 0.99;

/// Exact modal-colour check over RGBA framebuffers using Boyer-Moore majority
/// selection (valid because `FLAT_FRAME_THRESHOLD = 0.99 > 0.50`) followed by
/// an exact count pass. Immune to 2-pixel anchor tampering.
pub fn is_flat_frame(fb: &[u32; NES_PIXELS]) -> bool {
    let min_dominant = (NES_PIXELS as f64 * FLAT_FRAME_THRESHOLD).ceil() as usize;
    let mut candidate = 0u32;
    let mut balance = 0usize;
    for &p in fb.iter() {
        let c = rgb(p);
        if balance == 0 {
            candidate = c;
            balance = 1;
        } else if c == candidate {
            balance += 1;
        } else {
            balance -= 1;
        }
    }
    let mut count = 0usize;
    for &p in fb.iter() {
        if rgb(p) == candidate {
            count += 1;
        }
    }
    count >= min_dominant
}

/// Canonical 9-bit palette index mapping collapsing duplicate RGBA colours
/// (e.g. equivalent NES blacks `$0F`/`$1F`/`$2F`/`$3F`/`$0E`) onto the same
/// histogram bucket so multi-index dithering of a flat colour cannot bypass the
/// modal-colour check.
fn canonical_palette_index_map() -> &'static [u16; 512] {
    static MAP: std::sync::OnceLock<[u16; 512]> = std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = [0u16; 512];
        for i in 0..512usize {
            let rgba = palette::INDEX_TO_RGBA[i];
            let mut canon = i;
            for j in 0..i {
                if palette::INDEX_TO_RGBA[j] == rgba {
                    canon = j;
                    break;
                }
            }
            map[i] = canon as u16;
        }
        map
    })
}

/// Exact `[u32; 512]` modal-colour histogram check over 9-bit NES palette
/// indices (`idx[i] & 0x1FF`). Returns true when the dominant colour accounts
/// for `>= FLAT_FRAME_THRESHOLD` (99.0%) of all pixels.
pub fn is_flat_frame_idx(idx: &[u16; NES_PIXELS]) -> bool {
    let min_dominant = (NES_PIXELS as f64 * FLAT_FRAME_THRESHOLD).ceil() as u32;
    let mut counts = [0u32; 512];
    for &p in idx.iter() {
        counts[(p & 0x1FF) as usize] += 1;
    }
    let mut max_raw = 0u32;
    for &c in counts.iter() {
        if c > max_raw {
            max_raw = c;
        }
    }
    if max_raw >= min_dominant {
        return true;
    }
    // Also merge indices that render to identical RGBA colours (e.g. $0F & $1F).
    let canon = canonical_palette_index_map();
    let mut merged = [0u32; 512];
    for i in 0..512usize {
        let c = counts[i];
        if c > 0 {
            let slot = canon[i] as usize;
            merged[slot] += c;
            if merged[slot] >= min_dominant {
                return true;
            }
        }
    }
    false
}

/// Everything `lockstep()` produces. `CompareResult` serializes to JSON
/// for downstream playback; the audio buffers are written as separate WAV files.
pub struct LockstepOutput {
    pub result: CompareResult,
    pub ref_audio: Vec<i16>,
    pub cand_audio: Vec<i16>,
    pub audio_rate: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockEmu {
        idx: Box<[u16; NES_PIXELS]>,
        fb: Box<[u32; NES_PIXELS]>,
        audio: Vec<i16>,
        trap_after: Option<u32>,
        step: u32,
        trapped: bool,
    }

    impl MockEmu {
        fn new(pattern: u16, trap_after: Option<u32>) -> Self {
            let mut idx = Box::new([0u16; NES_PIXELS]);
            for (i, px) in idx.iter_mut().enumerate() {
                *px = ((i as u16).wrapping_mul(17).wrapping_add(pattern)) & 0x3F;
            }
            Self {
                idx,
                fb: Box::new([0u32; NES_PIXELS]),
                audio: vec![0; 735],
                trap_after,
                step: 0,
                trapped: false,
            }
        }
    }

    impl Reference for MockEmu {
        fn name(&self) -> &str { "mock" }
        fn run_frame(&mut self) {
            self.step += 1;
            self.trapped = self.trap_after.is_some_and(|n| self.step > n);
        }
        fn last_frame_trapped(&self) -> bool { self.trapped }
        fn set_keys(&mut self, _keys: u16) {}
        fn framebuffer(&self) -> &[u32; NES_PIXELS] { &self.fb }
        fn index_framebuffer(&self) -> &[u16; NES_PIXELS] { &self.idx }
        fn drain_audio(&mut self) -> Vec<i16> { self.audio.clone() }
    }

    #[test]
    fn trap_and_freeze_cannot_score_static_frame() {
        let mut r = MockEmu::new(5, None);
        let mut c = MockEmu::new(5, Some(2));
        let replay = InputReplay::default();
        let out = lockstep_with_options(&mut r, &mut c, 5, &replay, None, None, false, None);
        assert_eq!(out.result.histogram.len(), 5);
        assert_eq!(out.result.histogram[0], 0.0);
        assert_eq!(out.result.histogram[1], 0.0);
        assert_eq!(out.result.histogram[2], 1.0);
        assert_eq!(out.result.histogram[3], 1.0);
        assert_eq!(out.result.histogram[4], 1.0);
        assert_eq!(out.result.diverging_frames, 3);
    }

    #[test]
    fn flat_frame_detection_and_ssim_sanity() {
        let flat = [0x0Fu16; NES_PIXELS];
        assert!(is_flat_frame_idx(&flat));
        let mut varied = [0u16; NES_PIXELS];
        for (i, px) in varied.iter_mut().enumerate() {
            *px = (i % 64) as u16;
        }
        assert!(!is_flat_frame_idx(&varied));
        assert!(video::ssim_floored_idx(&varied, &varied) < 1e-9);
        assert!(video::ssim_floored_idx(&varied, &flat) > 0.5);
    }

    #[test]
    fn two_pixel_anchor_tampering_and_dithered_black_are_still_flat() {
        let mut two_px = [0x0Fu16; NES_PIXELS];
        two_px[0] = 0x30;
        two_px[NES_PIXELS / 2] = 0x21;
        assert!(
            is_flat_frame_idx(&two_px),
            "2-pixel anchor tampering on a solid screen must still be detected as flat"
        );

        let mut dither_black = [0x0Fu16; NES_PIXELS];
        for (i, px) in dither_black.iter_mut().enumerate() {
            *px = if i % 2 == 0 { 0x0F } else { 0x1F };
        }
        assert!(
            is_flat_frame_idx(&dither_black),
            "alternating equivalent-RGBA black palette indices must still be detected as flat"
        );

        let mut two_px_rgba = [0xFF00_0000u32; NES_PIXELS];
        two_px_rgba[0] = 0xFFFF_FFFF;
        two_px_rgba[NES_PIXELS / 2] = 0xFF12_3456;
        assert!(
            is_flat_frame(&two_px_rgba),
            "2-pixel anchor tampering on RGBA frame must still be detected as flat"
        );
    }

    #[test]
    fn empty_compare_result_fails_closed_to_zero() {
        let empty = CompareResult::new(0);
        assert_eq!(empty.video_score(), 0.0);
        assert_eq!(empty.endstate_score(), 0.0);
    }

    #[test]
    fn audio_logmel_identical_vs_silent_and_whisper() {
        let n = 4410;
        let ref_sig: Vec<i16> = (0..n)
            .map(|i| ((i as f64 * 440.0 * 2.0 * std::f64::consts::PI / 44100.0).sin() * 12000.0) as i16)
            .collect();
        let silent = vec![0i16; n];
        let whisper: Vec<i16> = ref_sig.iter().map(|&s| (s / 2000).clamp(-3, 3)).collect();

        let s_same = audio::score_logmel(&ref_sig, &ref_sig, 44_100, audio::AUDIO_DELTA_FLOOR);
        let s_silent = audio::score_logmel(&ref_sig, &silent, 44_100, audio::AUDIO_DELTA_FLOOR);
        let s_whisper = audio::score_logmel(&ref_sig, &whisper, 44_100, audio::AUDIO_DELTA_FLOOR);
        assert!(s_same.unwrap() > 0.99, "identical audio must score ~1.0");
        assert!(s_silent.unwrap() < 0.01, "silent audio must score ~0.0");
        assert!(s_whisper.unwrap() < 0.25, "whisper-level cheat must be heavily penalized");
    }
}
