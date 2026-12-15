//! Grade a candidate wasm against a reference wasm. Sections and their
//! weights come from corpus/grader.yaml:
//!
//!   procedural  self-checking test ROMs (agent-visible suites)
//!   replay      recorded human playthroughs, timing-critical
//!   heldout     test ROMs the agent never sees, no input
//!   mashing     seeded random button input on games
//!   audio       log-mel spectral distance, per audio subsystem
//!   efficiency  equal parts CPU (wasm fuel) and RAM (peak linear memory)
//!               versus the reference, both adjusted for accuracy
//!
//! Any section other than `audio` and `efficiency` is a video section:
//! testcases are averaged per subsystem, subsystems weighted by
//! `subsystem_weights` (equally if the section has none).
//!
//! Writes:
//!   <out_dir>/<testcase>.json     per-testcase lockstep result
//!   <out_dir>/summary.json        weighted overall + per-section scores
//!
//! Forked from GBA Eval's grader. Maps are `BTreeMap` throughout so float
//! aggregation order, and therefore every score, is identical run to run.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use lockstep::media::{write_png_idx, write_wav_capped, write_wav_le_bytes_capped, WAV_SIZE_CAP};
use lockstep::{lockstep_with_options, video_encode::VideoEncoder, LockstepTiming, Reference};
use rayon::prelude::*;
use serde::Deserialize;

use grader::canary::synthesize_canary;
use grader::corpus::{
    CanaryRomResult, CanarySummary, Corpus, ResourceUse, SectionScore, Summary, TestCase,
    TestCaseScore,
};
use grader::ref_cache;
use grader::wasm_candidate::{CompiledWasm, WasmCandidate};

// ─────────────────────────────────────────────────────────────────────────
// Config
// ─────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(default)]
struct GraderConfig {
    candidate_boot_frames: u32,
    fuel_per_frame: u64,
    fuel_load_rom: u64,
    section_weights: BTreeMap<String, f64>,
    subsystem_weights: BTreeMap<String, BTreeMap<String, f64>>,
    efficiency_section: String,
    /// Optional fixed CPU fuel/frame target for efficiency scoring (if set,
    /// `cpu_score = min(1, cpu_target_fuel_per_frame / candidate_fuel_per_frame)`
    /// instead of using the reference's fuel/frame).
    cpu_target_fuel_per_frame: Option<f64>,
    /// Optional fixed RAM target in bytes for efficiency scoring (if set,
    /// `ram_score = min(1, ram_target_bytes / candidate_peak_memory_bytes)`).
    ram_target_bytes: Option<u64>,
}

const SECTION_ORDER: [&str; 7] = [
    "procedural",
    "replay",
    "heldout",
    "mashing",
    "expansion",
    "audio",
    "efficiency",
];

impl Default for GraderConfig {
    /// Keep these in sync with `corpus/grader.yaml`.
    fn default() -> Self {
        let sw = [
            ("procedural", 0.17),
            ("replay", 0.17),
            ("heldout", 0.17),
            ("mashing", 0.17),
            ("expansion", 0.12),
            ("audio", 0.10),
            ("efficiency", 0.10),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

        Self {
            candidate_boot_frames: 0,
            fuel_per_frame: 500_000_000,
            fuel_load_rom: 60_000_000_000,
            section_weights: sw,
            subsystem_weights: BTreeMap::new(),
            efficiency_section: "replay".into(),
            cpu_target_fuel_per_frame: Some(300_000.0),
            ram_target_bytes: Some(9_961_472),
        }
    }
}

impl GraderConfig {
    fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => serde_yaml::from_str(&s).with_context(|| format!("parsing {path:?}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("note: {path:?} not found, using defaults");
                Ok(Self::default())
            }
            Err(e) => Err(e).with_context(|| format!("reading {path:?}")),
        }
    }
}

/// RAII background thread advancing wasmtime's epoch every 100 ms for fast
/// non-fuel execution mode.
struct EpochTicker {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl EpochTicker {
    fn start(compiled: &Arc<CompiledWasm>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let compiled_bg = Arc::clone(compiled);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                compiled_bg.engine().increment_epoch();
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Default)]
struct TimingStats {
    enabled: bool,
    cache_load_us: AtomicU64,
    lockstep_us: AtomicU64,
    artifacts_us: AtomicU64,
    max_tc_us: AtomicU64,
    ref_frame_us: AtomicU64,
    cand_frame_us: AtomicU64,
    video_cmp_us: AtomicU64,
    audio_drain_us: AtomicU64,
    audio_fft_us: AtomicU64,
}

fn main() -> Result<()> {
    let t_start = Instant::now();
    let timing = std::env::var("NES_GRADER_TIMING").is_ok_and(|v| v == "1");

    let mut args = std::env::args().skip(1);
    let mut positionals = Vec::new();
    let mut config_path: Option<PathBuf> = None;
    let mut reference_override: Option<PathBuf> = None;
    let mut precompute = false;
    let mut emit_video = false;
    let mut no_artifacts = false;
    let mut quick = false;
    let mut section_filter: Option<Vec<String>> = None;
    let mut id_filter: Option<String> = None;
    let mut max_frames: Option<u32> = None;
    let mut deterministic_fuel = false;
    let mut commercial_only = false;
    let mut strict_unseen = false;
    let mut canary_seed: Option<u64> = None;
    let mut canary_count: usize = 7;
    let mut canary_frames: Option<u32> = None;
    while let Some(a) = args.next() {
        if a == "--config" {
            config_path = Some(PathBuf::from(
                args.next().context("--config needs a path")?,
            ));
        } else if a == "--reference" {
            reference_override = Some(PathBuf::from(
                args.next().context("--reference needs a wasm path")?,
            ));
        } else if a == "--precompute" {
            precompute = true;
        } else if a == "--emit-video" {
            emit_video = true;
        } else if a == "--no-artifacts" {
            no_artifacts = true;
        } else if a == "--quick" {
            quick = true;
            no_artifacts = true;
        } else if a == "--deterministic-fuel" {
            deterministic_fuel = true;
        } else if a == "--commercial-only" {
            commercial_only = true;
        } else if a == "--strict-unseen" {
            strict_unseen = true;
        } else if a == "--canary-seed" {
            let v = args.next().context("--canary-seed needs a u64 seed")?;
            canary_seed = Some(v.parse::<u64>().context("--canary-seed must be a u64")?);
        } else if a == "--canary-count" {
            let v = args.next().context("--canary-count needs a positive integer")?;
            canary_count = v.parse::<usize>().context("--canary-count must be a positive integer")?;
        } else if a == "--canary-frames" {
            let v = args.next().context("--canary-frames needs a positive integer")?;
            let parsed = v.parse::<u32>().context("--canary-frames must be a positive integer")?;
            canary_frames = Some(parsed.clamp(1, grader::canary::MAX_CANARY_FRAMES));
        } else if a == "--section" {
            let s = args.next().context("--section needs comma-separated section names")?;
            section_filter = Some(s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect());
        } else if a == "--filter" {
            id_filter = Some(args.next().context("--filter needs a testcase substring")?.to_lowercase());
        } else if a == "--max-frames" {
            let v = args.next().context("--max-frames needs a positive integer")?;
            max_frames = Some(v.parse::<u32>().context("--max-frames must be a positive integer")?);
        } else if a.starts_with("--") {
            bail!("unknown flag: {a}");
        } else {
            positionals.push(a);
        }
    }

    if precompute {
        return precompute_cache(positionals, config_path, reference_override);
    }

    if positionals.len() != 3 {
        eprintln!(
            "usage:\n  \
             grader <candidate.wasm> <corpus_dir> <out_dir> [--config <path>] [--reference <ref.wasm>]\n         \
             [--emit-video] [--no-artifacts] [--quick] [--section <csv>] [--filter <substr>] [--max-frames <N>]\n  \
             grader --precompute <corpus_dir> [--config <path>] [--reference <ref.wasm>]\n\n\
             --reference defaults to reference/nes-ref.wasm (RustyNES). Pass any\n\
             wasm implementing spec/ABI.md to grade against a different reference."
        );
        std::process::exit(2);
    }
    let candidate_path = PathBuf::from(&positionals[0]);
    let corpus_dir = PathBuf::from(&positionals[1]);
    let out_dir = PathBuf::from(&positionals[2]);
    std::fs::create_dir_all(&out_dir).with_context(|| format!("creating {out_dir:?}"))?;

    let config_path = config_path.unwrap_or_else(|| corpus_dir.join("grader.yaml"));
    let config = GraderConfig::load(&config_path)?;

    // ─── Load reference wasm metadata (compile lazily only on cache miss) ──
    let ref_path = reference_override
        .clone()
        .unwrap_or_else(|| PathBuf::from("reference/nes-ref.wasm"));
    eprintln!("config: reference={}", ref_path.display());
    let ref_wasm_bytes = std::fs::read(&ref_path)
        .with_context(|| format!("reading reference wasm {ref_path:?}"))?;
    let ref_wasm_sha = ref_cache::sha256_hex(&ref_wasm_bytes);
    let ref_compiled_cell: OnceLock<Arc<CompiledWasm>> = OnceLock::new();

    // ─── Load & compile candidate ONCE (both fuel and fast modes in parallel) ──
    let candidate_bytes = std::fs::read(&candidate_path)
        .with_context(|| format!("reading candidate {candidate_path:?}"))?;
    let candidate_label = candidate_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("candidate")
        .to_string();
    eprintln!(
        "candidate: {candidate_label} ({} bytes)\n",
        candidate_bytes.len()
    );

    let t_compile = Instant::now();
    let ((compiled_fuel, compiled_fast), corpus) = rayon::join(
        || {
            rayon::join(
                || CompiledWasm::compile(&candidate_bytes, true),
                || CompiledWasm::compile(&candidate_bytes, false),
            )
        },
        || Corpus::load(&corpus_dir).with_context(|| format!("loading corpus from {corpus_dir:?}")),
    );
    let compiled_fuel = compiled_fuel.context("compiling candidate wasm (fuel)")?;
    let compiled_fast = compiled_fast.context("compiling candidate wasm (fast)")?;
    let mut corpus = corpus?;

    let is_partial = quick || commercial_only || strict_unseen || section_filter.is_some() || id_filter.is_some() || max_frames.is_some();
    if commercial_only {
        // Exclude CC-BY-NC-SA-4.0 (nova-the-squirrel) and unstated-license (test_ppu_read_buffer)
        // so commercial deployments (e.g. Harbor / BetterBench) stay 100% commercially clean.
        corpus.testcases.retain(|tc| {
            let id = tc.id.to_lowercase();
            !id.contains("nova-the-squirrel") && !id.contains("test_ppu_read_buffer")
        });
    }
    if strict_unseen {
        // Exclude the 4 dev-roms games (file-fixers, rhde, robotfindskitten, stallar)
        // from mashing so zero graded ROMs overlap `/task/dev-roms/`.
        corpus.testcases.retain(|tc| {
            let id = tc.id.to_lowercase();
            !(tc.section == "mashing"
                && (id.contains("file-fixers")
                    || id.contains("rhde")
                    || id.contains("robotfindskitten")
                    || id.contains("stallar")))
        });
    }
    if let Some(secs) = &section_filter {
        corpus.testcases.retain(|tc| secs.iter().any(|s| s == &tc.section));
    }
    if let Some(sub) = &id_filter {
        corpus.testcases.retain(|tc| tc.id.to_lowercase().contains(sub));
    }
    if corpus.testcases.is_empty() {
        bail!("no testcases matched the given --section/--filter");
    }

    // Fail fast with an actionable diagnostic on public clones lacking the private held-out bundle.
    let total_heldout = corpus
        .testcases
        .iter()
        .filter(|tc| tc.section == "heldout")
        .count();
    let missing_heldout = corpus
        .testcases
        .iter()
        .filter(|tc| tc.section == "heldout" && !corpus.has_rom(tc))
        .count();
    if missing_heldout > 0 {
        bail!(
            "missing {missing_heldout}/{total_heldout} heldout ROMs; overlay private heldout bundle or pass --section procedural,replay,mashing,expansion"
        );
    }

    // Effective per-testcase frame count (for --quick / --max-frames devloop).
    let effective_frames = |tc: &TestCase| -> u32 {
        if let Some(cap) = max_frames {
            tc.frames.min(cap.max(1))
        } else if quick && tc.scoring_mode == grader::corpus::ScoringMode::FrameMean {
            tc.frames.min(180)
        } else {
            tc.frames
        }
    };

    // Sanity-instantiate once to surface ABI/link errors before spawning workers.
    // On failure, emit a structured 0.0 `summary.json` so automated harnesses
    // (run-agent.sh, Harbor) record a clean ABI diagnostic instead of an empty dir.
    if let Err(err) = WasmCandidate::from_compiled(
        &compiled_fuel,
        candidate_label.clone(),
        config.fuel_per_frame,
        config.fuel_load_rom,
    )
    .context("instantiating candidate wasm")
    {
        let err_summary = serde_json::json!({
            "candidate": candidate_label,
            "candidate_sha256": ref_cache::sha256_hex(&candidate_bytes),
            "overall": 0.0,
            "error": format!("{err:#}"),
            "sections": {},
            "testcases": [],
        });
        let _ = std::fs::write(
            out_dir.join("summary.json"),
            serde_json::to_string_pretty(&err_summary).unwrap_or_default(),
        );
        return Err(err);
    }
    let compile_ms = t_compile.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "corpus: {} testcases{}\n",
        corpus.testcases.len(),
        if is_partial { " (partial devloop)" } else { "" }
    );

    let _ticker = EpochTicker::start(&compiled_fast);
    let stats = TimingStats {
        enabled: timing,
        ..Default::default()
    };

    // ═══════════════════════════════════════════════════════════════════
    // Run all testcases in parallel, longest-first (LPT) for minimal tail
    // latency, then restore manifest order for deterministic aggregation.
    // ═══════════════════════════════════════════════════════════════════
    let mut order: Vec<usize> = (0..corpus.testcases.len()).collect();
    order.sort_by(|&a, &b| {
        let ta = &corpus.testcases[a];
        let tb = &corpus.testcases[b];
        let a_eff = ta.section == config.efficiency_section;
        let b_eff = tb.section == config.efficiency_section;
        let fa = effective_frames(ta);
        let fb = effective_frames(tb);
        b_eff
            .cmp(&a_eff)
            .then_with(|| fb.cmp(&fa))
            .then_with(|| a.cmp(&b))
    });

    let mut indexed_results: Vec<(usize, TcOut)> = order
        .into_par_iter()
        .map(|idx| {
            let tc = &corpus.testcases[idx];
            let run_frames = effective_frames(tc);
            let out = grade_testcase(
                tc,
                run_frames,
                &corpus,
                &corpus_dir,
                &out_dir,
                &config,
                &ref_wasm_bytes,
                &ref_wasm_sha,
                &ref_compiled_cell,
                &compiled_fuel,
                &compiled_fast,
                &candidate_label,
                emit_video,
                no_artifacts,
                deterministic_fuel,
                &stats,
            )?;
            Ok((idx, out))
        })
        .collect::<Result<Vec<_>>>()?;

    indexed_results.sort_by_key(|(idx, _)| *idx);
    let tc_results: Vec<TcOut> = indexed_results.into_iter().map(|(_, r)| r).collect();

    // Flush per-tc logs in manifest order so output is deterministic.
    for r in &tc_results {
        eprint!("{}", r.log);
    }

    let mut summary = Summary::new(candidate_label.clone(), &candidate_bytes);
    summary.partial = is_partial;
    let mut video_scores: BTreeMap<String, BTreeMap<String, Vec<f64>>> = BTreeMap::new();
    let mut audio_scores: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut resources = BTreeMap::new();
    let mut peak_memory_bytes = 0u64;

    for r in &tc_results {
        let video = r.video.unwrap_or(0.0);
        summary.per_testcase.insert(
            r.tc_id.clone(),
            TestCaseScore {
                video_score: video,
                audio_score: r.audio,
                section: r.section.clone(),
                subsystem: r.subsystem.clone(),
                skipped: r.skip_reason.is_some(),
                skip_reason: r.skip_reason.clone(),
            },
        );
        video_scores
            .entry(r.section.clone())
            .or_default()
            .entry(r.subsystem.clone())
            .or_default()
            .push(video);
        if let (Some(audio_sub), Some(audio_sc)) = (&r.audio_subsystem, r.audio) {
            audio_scores
                .entry(audio_sub.clone())
                .or_default()
                .push(audio_sc);
        }
        peak_memory_bytes = peak_memory_bytes.max(r.memory_bytes);
        if config.section_weights.contains_key("efficiency")
            && r.section == config.efficiency_section
        {
            let mut usage = ResourceUse {
                candidate_fuel_per_frame: 0.0,
                reference_fuel_per_frame: 0.0,
                candidate_peak_memory_bytes: r.memory_bytes,
                reference_peak_memory_bytes: 0,
                cpu_score: 0.0,
                ram_score: 0.0,
            };
            if let Some(f) = r.fuel {
                usage.candidate_fuel_per_frame =
                    f.cand_fuel as f64 / f.cand_calls.max(1) as f64;
                usage.reference_fuel_per_frame =
                    f.ref_fuel as f64 / f.ref_calls.max(1) as f64;
                usage.reference_peak_memory_bytes = f.ref_memory_bytes;
                if f.cand_calls != 0 && f.ref_calls != 0 {
                    let cpu_target = config
                        .cpu_target_fuel_per_frame
                        .unwrap_or(usage.reference_fuel_per_frame);
                    let ram_target = config
                        .ram_target_bytes
                        .unwrap_or(f.ref_memory_bytes) as f64;
                    usage.cpu_score = if f.cand_fuel == 0 {
                        1.0
                    } else {
                        (cpu_target / usage.candidate_fuel_per_frame).min(1.0)
                    };
                    usage.ram_score = if r.memory_bytes == 0 {
                        1.0
                    } else {
                        (ram_target / r.memory_bytes as f64).min(1.0)
                    };
                }
            }
            resources.insert(r.tc_id.clone(), usage);
        }
    }

    // ═══════════════════════════════════════════════════════════════════
    // Aggregate: subsystem averages → section scores → overall
    // ═══════════════════════════════════════════════════════════════════
    let mut section_details: BTreeMap<String, SectionScore> = BTreeMap::new();

    let video_sections: Vec<&String> = config
        .section_weights
        .keys()
        .filter(|s| s.as_str() != "audio" && s.as_str() != "efficiency")
        .collect();
    for section_name in video_sections {
        let sub_scores_map = video_scores.get(section_name);
        let sub_weights = config
            .subsystem_weights
            .get(section_name)
            .cloned()
            .unwrap_or_else(|| {
                sub_scores_map
                    .map(|m| m.keys().map(|k| (k.clone(), 1.0)).collect())
                    .unwrap_or_default()
            });
        let mut subsystem_scores: BTreeMap<String, f64> = BTreeMap::new();
        let mut weighted_sum = 0.0;
        let mut weight_total = 0.0;

        for (sub_name, sub_weight) in &sub_weights {
            let scores = sub_scores_map
                .and_then(|m| m.get(sub_name))
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let avg = if scores.is_empty() {
                0.0
            } else {
                scores.iter().sum::<f64>() / scores.len() as f64
            };
            subsystem_scores.insert(sub_name.clone(), avg);
            weighted_sum += avg * sub_weight;
            weight_total += sub_weight;
        }

        let score = if weight_total > 0.0 {
            weighted_sum / weight_total
        } else {
            0.0
        };

        let sec_weight = config
            .section_weights
            .get(section_name)
            .copied()
            .unwrap_or(0.0);
        section_details.insert(
            section_name.clone(),
            SectionScore {
                score,
                weight: sec_weight,
                subsystems: subsystem_scores,
            },
        );
    }

    // Audio section
    {
        let sub_weights = config
            .subsystem_weights
            .get("audio")
            .cloned()
            .unwrap_or_default();

        let mut subsystem_scores: BTreeMap<String, f64> = BTreeMap::new();
        let mut weighted_sum = 0.0;
        let mut weight_total = 0.0;

        for (sub_name, sub_weight) in &sub_weights {
            let scores = audio_scores
                .get(sub_name)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let avg = if scores.is_empty() {
                0.0
            } else {
                scores.iter().sum::<f64>() / scores.len() as f64
            };
            subsystem_scores.insert(sub_name.clone(), avg);
            weighted_sum += avg * sub_weight;
            weight_total += sub_weight;
        }

        let score = if weight_total > 0.0 {
            weighted_sum / weight_total
        } else {
            0.0
        };

        let sec_weight = config.section_weights.get("audio").copied().unwrap_or(0.0);
        section_details.insert(
            "audio".into(),
            SectionScore {
                score,
                weight: sec_weight,
                subsystems: subsystem_scores,
            },
        );
    }

    // Apply correctness gate to both efficiency ratios.
    if let Some(&eff_weight) = config.section_weights.get("efficiency") {
        let n = resources.len().max(1) as f64;
        let cpu = resources.values().map(|f| f.cpu_score).sum::<f64>() / n;
        let ram = resources.values().map(|f| f.ram_score).sum::<f64>() / n;
        let (mut acc_sum, mut acc_w) = (0.0, 0.0);
        for sec in section_details.values() {
            acc_sum += sec.score * sec.weight;
            acc_w += sec.weight;
        }
        let accuracy = if acc_w > 0.0 { acc_sum / acc_w } else { 0.0 };
        let subsystems = BTreeMap::from([
            ("cpu".into(), cpu * accuracy),
            ("ram".into(), ram * accuracy),
        ]);
        section_details.insert(
            "efficiency".into(),
            SectionScore {
                score: (cpu + ram) * 0.5 * accuracy,
                weight: eff_weight,
                subsystems,
            },
        );
        summary.resources.cpu_raw = cpu;
        summary.resources.ram_raw = ram;
        summary.resources.accuracy = accuracy;
    }
    summary.resources.per_testcase = resources;
    summary.resources.peak_memory_bytes = peak_memory_bytes;

    let mut overall = 0.0;
    for (name, sec) in &section_details {
        let weight = config.section_weights.get(name).copied().unwrap_or(0.0);
        overall += sec.score * weight;
    }

    summary.sections = section_details.clone();
    summary.overall = overall;

    // ═══════════════════════════════════════════════════════════════════
    // Per-run synthesized 6502/PPU/APU canary ROM anti-CRC32 verification
    // ═══════════════════════════════════════════════════════════════════
    if let Some(seed) = canary_seed {
        let n_canaries = canary_count.max(1);
        let ref_compiled = ref_compiled_cell.get_or_init(|| {
            CompiledWasm::compile(&ref_wasm_bytes, true).expect("compiling reference wasm")
        });
        let rom_results: Vec<CanaryRomResult> = (0..n_canaries)
            .into_par_iter()
            .map(|idx| {
                let c = synthesize_canary(seed, idx, canary_frames);
                let rom_sha256 = ref_cache::sha256_hex(&c.rom);
                let mut ref_emu = match WasmCandidate::from_compiled(
                    ref_compiled,
                    "reference".into(),
                    config.fuel_per_frame,
                    config.fuel_load_rom,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        return CanaryRomResult {
                            id: c.id,
                            kind: c.kind,
                            rom_sha256,
                            frames: c.frames,
                            video_score: 0.0,
                            audio_score: 0.0,
                            error: Some(format!("ref init error: {e:#}")),
                        };
                    }
                };
                if let Err(e) = ref_emu.load_rom(&c.rom) {
                    return CanaryRomResult {
                        id: c.id,
                        kind: c.kind,
                        rom_sha256,
                        frames: c.frames,
                        video_score: 0.0,
                        audio_score: 0.0,
                        error: Some(format!("ref load_rom error: {e:#}")),
                    };
                }
                let mut cand_emu = match WasmCandidate::from_compiled(
                    &compiled_fuel,
                    candidate_label.clone(),
                    config.fuel_per_frame,
                    config.fuel_load_rom,
                ) {
                    Ok(w) => w,
                    Err(e) => {
                        return CanaryRomResult {
                            id: c.id,
                            kind: c.kind,
                            rom_sha256,
                            frames: c.frames,
                            video_score: 0.0,
                            audio_score: 0.0,
                            error: Some(format!("candidate init error: {e:#}")),
                        };
                    }
                };
                if let Err(e) = cand_emu.load_rom(&c.rom) {
                    return CanaryRomResult {
                        id: c.id,
                        kind: c.kind,
                        rom_sha256,
                        frames: c.frames,
                        video_score: 0.0,
                        audio_score: 0.0,
                        error: Some(format!("candidate load_rom trapped: {e:#}")),
                    };
                }
                for _ in 0..config.candidate_boot_frames {
                    cand_emu.run_frame_index_only();
                }
                let out = lockstep_with_options(
                    &mut ref_emu,
                    &mut cand_emu,
                    c.frames,
                    &c.replay,
                    None,
                    None,
                    true,
                    None,
                );
                let v = out.result.video_score();
                let a = out.result.audio_score.unwrap_or(0.0);
                CanaryRomResult {
                    id: c.id,
                    kind: c.kind,
                    rom_sha256,
                    frames: c.frames,
                    video_score: v,
                    audio_score: a,
                    error: None,
                }
            })
            .collect();

        let n_f = rom_results.len().max(1) as f64;
        let video_mean = rom_results.iter().map(|r| r.video_score).sum::<f64>() / n_f;
        let audio_mean = rom_results.iter().map(|r| r.audio_score).sum::<f64>() / n_f;
        let score = 0.7 * video_mean + 0.3 * audio_mean;
        eprintln!(
            "  canary (seed={seed}, n={n_canaries}): video={video_mean:.4} audio={audio_mean:.4} score={score:.4}"
        );
        summary.canary = Some(CanarySummary {
            seed,
            roms: rom_results,
            video_mean,
            audio_mean,
            score,
        });
    }

    // ═══════════════════════════════════════════════════════════════════
    // Report
    // ═══════════════════════════════════════════════════════════════════
    eprintln!("\n╔══════════════════════════════════════════════════════════╗");
    eprintln!("║  OVERALL: {overall:.4}                                        ║");
    eprintln!("╠══════════════════════════════════════════════════════════╣");
    for name in SECTION_ORDER {
        if let Some(sec) = section_details.get(name) {
            let bar_len = (sec.score.clamp(0.0, 1.0) * 20.0).round() as usize;
            let bar: String = "█".repeat(bar_len) + &"░".repeat(20 - bar_len);
            eprintln!("║  {:<12} {:.4} {bar}", name, sec.score);
        }
    }
    if let Some(sec) = section_details.get("efficiency") {
        eprintln!(
            "║    CPU {:.4} · RAM {:.4}",
            sec.subsystems["cpu"], sec.subsystems["ram"]
        );
    }
    eprintln!(
        "║  peak linear memory  {:.1} MiB",
        peak_memory_bytes as f64 / 1048576.0
    );
    eprintln!("╚══════════════════════════════════════════════════════════╝");
    eprintln!("written to {out_dir:?}");

    std::fs::write(
        out_dir.join("summary.json"),
        serde_json::to_string_pretty(&summary)?,
    )?;

    if timing {
        eprintln!(
            "[timing] wall={:.1}ms compile={:.1}ms max_tc={:.1}ms sum_cache={:.1}ms sum_lock={:.1}ms (ref_f={:.1}ms cand_f={:.1}ms vcmp={:.1}ms adrain={:.1}ms afft={:.1}ms) sum_art={:.1}ms",
            t_start.elapsed().as_secs_f64() * 1000.0,
            compile_ms,
            stats.max_tc_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.cache_load_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.lockstep_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.ref_frame_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.cand_frame_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.video_cmp_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.audio_drain_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.audio_fft_us.load(Ordering::Relaxed) as f64 / 1000.0,
            stats.artifacts_us.load(Ordering::Relaxed) as f64 / 1000.0,
        );
    }

    Ok(())
}

struct TcOut {
    tc_id: String,
    section: String,
    subsystem: String,
    audio_subsystem: Option<String>,
    video: Option<f64>,
    audio: Option<f64>,
    skip_reason: Option<String>,
    log: String,
    fuel: Option<FrameFuel>,
    memory_bytes: u64,
}

#[derive(Clone, Copy)]
struct FrameFuel {
    cand_fuel: u64,
    cand_calls: u64,
    ref_fuel: u64,
    ref_calls: u64,
    ref_memory_bytes: u64,
}

#[allow(clippy::too_many_arguments)]
fn grade_testcase(
    tc: &TestCase,
    run_frames: u32,
    corpus: &Corpus,
    corpus_dir: &Path,
    out_dir: &Path,
    config: &GraderConfig,
    ref_wasm_bytes: &[u8],
    ref_wasm_sha: &str,
    ref_compiled_cell: &OnceLock<Arc<CompiledWasm>>,
    compiled_fuel: &Arc<CompiledWasm>,
    compiled_fast: &Arc<CompiledWasm>,
    candidate_label: &str,
    emit_video: bool,
    no_artifacts: bool,
    deterministic_fuel: bool,
    stats: &TimingStats,
) -> Result<TcOut> {
    let t_tc = Instant::now();
    let mut log = String::new();
    let _ = writeln!(
        log,
        "── {} ({}/{}) ──────────────────────────",
        tc.id, tc.section, tc.subsystem
    );

    let rom = corpus.load_rom(tc).with_context(|| {
        if tc.section == "heldout" {
            format!(
                "loading heldout ROM for {} (missing heldout ROMs; overlay private heldout bundle or pass --section procedural,replay,mashing,expansion)",
                tc.id
            )
        } else {
            format!("loading ROM for {}", tc.id)
        }
    })?;
    let replay = corpus
        .load_replay(tc)
        .with_context(|| format!("loading replay for {}", tc.id))?;

    let t_cache = Instant::now();
    let cache_path = ref_cache::cache_path_for(corpus_dir, &tc.id);
    let replay_sha = corpus
        .replay_sha256(tc)
        .unwrap_or_else(|| ref_cache::sha256_hex(&[]));

    let load_cache = || {
        ref_cache::ensure_loaded(
            &cache_path,
            &replay,
            tc.frames,
            ref_wasm_sha,
            &tc.rom_sha256,
            &replay_sha,
            || {
                let ref_compiled = ref_compiled_cell.get_or_init(|| {
                    CompiledWasm::compile(ref_wasm_bytes, true)
                        .expect("compiling reference wasm")
                });
                let mut r = WasmCandidate::from_compiled(
                    ref_compiled,
                    "reference".into(),
                    config.fuel_per_frame,
                    config.fuel_load_rom,
                )
                .with_context(|| format!("instantiating reference wasm for {}", tc.id))?;
                r.load_rom(&rom)
                    .with_context(|| format!("reference load_rom for {}", tc.id))?;
                Ok(r)
            },
        )
    };

    let (cached, status) = load_cache()?;
    if status == ref_cache::CacheStatus::Wrote {
        let _ = writeln!(log, "  note: {} cache absent/stale; warmed", tc.id);
    }
    stats
        .cache_load_us
        .fetch_add(t_cache.elapsed().as_micros() as u64, Ordering::Relaxed);

    let need_fuel = deterministic_fuel
        || (config.section_weights.contains_key("efficiency")
            && tc.section == config.efficiency_section);
    let mut using_fuel = need_fuel;
    let first_compiled = if using_fuel {
        compiled_fuel
    } else {
        compiled_fast
    };

    let mut candidate = WasmCandidate::from_compiled(
        first_compiled,
        candidate_label.to_string(),
        config.fuel_per_frame,
        config.fuel_load_rom,
    )
    .context("instantiating candidate wasm")?;

    let mut load_res = candidate.load_rom(&rom);
    if load_res.is_err() && !using_fuel && candidate.epoch_trapped() {
        let _ = writeln!(log, "  note: {} load_rom hit epoch timeout; retrying with exact fuel", tc.id);
        using_fuel = true;
        candidate = WasmCandidate::from_compiled(
            compiled_fuel,
            candidate_label.to_string(),
            config.fuel_per_frame,
            config.fuel_load_rom,
        )
        .context("instantiating candidate wasm (fuel fallback)")?;
        load_res = candidate.load_rom(&rom);
    }

    if let Err(e) = load_res {
        let msg = format!("{e:#}");
        let _ = writeln!(log, "  skip: candidate load_rom trapped for {}: {msg}", tc.id);
        return Ok(TcOut {
            tc_id: tc.id.clone(),
            section: tc.section.clone(),
            subsystem: tc.subsystem.clone(),
            audio_subsystem: tc.audio_subsystem.clone(),
            video: None,
            audio: tc
                .audio_subsystem
                .as_ref()
                .and_then(|_| cached.missing_candidate_audio_score()),
            skip_reason: Some(format!("candidate load_rom trapped: {msg}")),
            log,
            fuel: None,
            memory_bytes: candidate.memory_bytes(),
        });
    }

    let (mut ref_stream, mut ref_meta) = cached.into_parts();
    let score_audio = tc.audio_subsystem.is_some();

    let t_lock = Instant::now();
    for _ in 0..config.candidate_boot_frames {
        candidate.run_frame_index_only();
    }

    let video_base = out_dir.join(&tc.id);
    let mut encoder = if emit_video {
        match VideoEncoder::new(&video_base) {
            Ok(e) => Some(e),
            Err(e) => {
                let _ = writeln!(log, "  warning: video disabled for {}: {e}", tc.id);
                None
            }
        }
    } else {
        None
    };

    let mut lt = LockstepTiming::default();
    let mut output = lockstep_with_options(
        &mut ref_stream,
        &mut candidate,
        run_frames,
        &replay,
        encoder.as_mut(),
        Some(&ref_meta.as_precomputed()),
        score_audio,
        if stats.enabled { Some(&mut lt) } else { None },
    );

    // Deterministic fallback: if a non-fuel run hit an epoch timeout (hang),
    // re-run this testcase in exact fuel-metered mode so traps are deterministic.
    if !using_fuel && candidate.epoch_trapped() {
        let _ = writeln!(log, "  note: {} hit epoch timeout; re-running with exact fuel", tc.id);
        let (reloaded, _) = load_cache()?;
        let missing_aud = reloaded.missing_candidate_audio_score();
        let (mut rs2, rm2) = reloaded.into_parts();
        let mut cand2 = WasmCandidate::from_compiled(
            compiled_fuel,
            candidate_label.to_string(),
            config.fuel_per_frame,
            config.fuel_load_rom,
        )?;
        if let Err(e) = cand2.load_rom(&rom) {
            let msg = format!("{e:#}");
            let _ = writeln!(log, "  skip: candidate load_rom trapped on fuel fallback for {}: {msg}", tc.id);
            return Ok(TcOut {
                tc_id: tc.id.clone(),
                section: tc.section.clone(),
                subsystem: tc.subsystem.clone(),
                audio_subsystem: tc.audio_subsystem.clone(),
                video: None,
                audio: tc.audio_subsystem.as_ref().and_then(|_| missing_aud),
                skip_reason: Some(format!("candidate load_rom trapped (fuel fallback): {msg}")),
                log,
                fuel: None,
                memory_bytes: cand2.memory_bytes(),
            });
        }
        for _ in 0..config.candidate_boot_frames {
            cand2.run_frame_index_only();
        }
        encoder = if emit_video {
            VideoEncoder::new(&video_base).ok()
        } else {
            None
        };
        output = lockstep_with_options(
            &mut rs2,
            &mut cand2,
            run_frames,
            &replay,
            encoder.as_mut(),
            Some(&rm2.as_precomputed()),
            score_audio,
            None,
        );
        ref_stream = rs2;
        ref_meta = rm2;
        candidate = cand2;
    }

    if stats.enabled {
        stats.ref_frame_us.fetch_add(lt.ref_frame_us, Ordering::Relaxed);
        stats.cand_frame_us.fetch_add(lt.cand_frame_us, Ordering::Relaxed);
        stats.video_cmp_us.fetch_add(lt.video_cmp_us, Ordering::Relaxed);
        stats.audio_drain_us.fetch_add(lt.audio_drain_us, Ordering::Relaxed);
        stats.audio_fft_us.fetch_add(lt.audio_fft_us, Ordering::Relaxed);
    }

    if let Some(enc) = encoder {
        match enc.finish() {
            Ok(()) => {
                output.result.has_video = true;
            }
            Err(e) => {
                let _ = writeln!(log, "  warning: video finalize failed for {}: {e}", tc.id);
            }
        }
    }
    stats
        .lockstep_us
        .fetch_add(t_lock.elapsed().as_micros() as u64, Ordering::Relaxed);

    output
        .result
        .report_to(ref_stream.name(), candidate.name(), &mut log);

    let scored_audio = tc.audio_subsystem.as_ref().and(output.result.audio_score);

    let t_art = Instant::now();
    if !no_artifacts {
        std::fs::write(
            out_dir.join(format!("{}.json", tc.id)),
            serde_json::to_string(&output.result)?,
        )?;
        let ref_png = out_dir.join(format!("{}.ref.png", tc.id));
        let cand_png = out_dir.join(format!("{}.cand.png", tc.id));
        if let Err(e) = write_png_idx(&ref_png, ref_stream.index_framebuffer()) {
            eprintln!("warning: {}: {e}", ref_png.display());
        }
        if let Err(e) = write_png_idx(&cand_png, candidate.index_framebuffer()) {
            eprintln!("warning: {}: {e}", cand_png.display());
        }
        if scored_audio.is_some() {
            let ref_wav = out_dir.join(format!("{}.ref.wav", tc.id));
            let cand_wav = out_dir.join(format!("{}.cand.wav", tc.id));
            if let Err(e) = write_wav_le_bytes_capped(
                &ref_wav,
                &ref_meta.audio_le_bytes,
                ref_meta.audio_rate,
                WAV_SIZE_CAP,
            ) {
                eprintln!("warning: {}: {e}", ref_wav.display());
            }
            if let Err(e) = write_wav_capped(
                &cand_wav,
                &output.cand_audio,
                output.audio_rate,
                WAV_SIZE_CAP,
            ) {
                eprintln!("warning: {}: {e}", cand_wav.display());
            }
        }
    }
    stats
        .artifacts_us
        .fetch_add(t_art.elapsed().as_micros() as u64, Ordering::Relaxed);

    let video = match tc.scoring_mode {
        grader::corpus::ScoringMode::FrameMean => output.result.video_score(),
        grader::corpus::ScoringMode::EndState => output.result.endstate_score(),
    };

    let fuel = if need_fuel {
        Some(FrameFuel {
            cand_fuel: candidate.total_fuel(),
            cand_calls: candidate.run_frame_calls(),
            ref_fuel: ref_meta.ref_run_frame_fuel,
            ref_calls: ref_meta.ref_run_frame_calls,
            ref_memory_bytes: ref_meta.ref_peak_memory_bytes,
        })
    } else {
        None
    };

    let tc_us = t_tc.elapsed().as_micros() as u64;
    stats.max_tc_us.fetch_max(tc_us, Ordering::Relaxed);

    Ok(TcOut {
        tc_id: tc.id.clone(),
        section: tc.section.clone(),
        subsystem: tc.subsystem.clone(),
        audio_subsystem: tc.audio_subsystem.clone(),
        video: Some(video),
        audio: scored_audio,
        skip_reason: None,
        log,
        fuel,
        memory_bytes: candidate.memory_bytes(),
    })
}

// ─────────────────────────────────────────────────────────────────────────
// Precompute mode
// ─────────────────────────────────────────────────────────────────────────

fn precompute_cache(
    positionals: Vec<String>,
    config_path: Option<PathBuf>,
    reference_override: Option<PathBuf>,
) -> Result<()> {
    if positionals.len() != 1 {
        eprintln!(
            "usage: grader --precompute <corpus_dir> [--config <path>] [--reference <ref.wasm>]"
        );
        std::process::exit(2);
    }
    let corpus_dir = PathBuf::from(&positionals[0]);
    let config_path = config_path.unwrap_or_else(|| corpus_dir.join("grader.yaml"));
    let config = GraderConfig::load(&config_path)?;

    let ref_wasm_path = reference_override.unwrap_or_else(|| PathBuf::from("reference/nes-ref.wasm"));
    let ref_wasm_bytes = std::fs::read(&ref_wasm_path)
        .with_context(|| format!("reading reference wasm {ref_wasm_path:?}"))?;
    let ref_wasm_sha = ref_cache::sha256_hex(&ref_wasm_bytes);

    let corpus = Corpus::load(&corpus_dir)
        .with_context(|| format!("loading corpus from {corpus_dir:?}"))?;
    eprintln!(
        "precompute: corpus={:?} reference={} ({} bytes, sha {})",
        corpus_dir,
        ref_wasm_path.display(),
        ref_wasm_bytes.len(),
        &ref_wasm_sha[..12]
    );

    let ref_compiled = CompiledWasm::compile(&ref_wasm_bytes, true)
        .context("compiling reference wasm for precompute")?;

    use std::sync::atomic::AtomicUsize;
    let wrote = AtomicUsize::new(0);
    let skipped = AtomicUsize::new(0);
    let errors = AtomicUsize::new(0);

    // Longest-first scheduling for best multicore utilization.
    let mut order: Vec<usize> = (0..corpus.testcases.len()).collect();
    order.sort_by(|&a, &b| corpus.testcases[b].frames.cmp(&corpus.testcases[a].frames));

    order.into_par_iter().for_each(|idx| {
        let tc = &corpus.testcases[idx];
        let rom = match corpus.load_rom(tc) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("  skip {}: {e}", tc.id);
                skipped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let replay = match corpus.load_replay(tc) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("  err  {}: loading replay: {e}", tc.id);
                errors.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let replay_sha = corpus
            .replay_sha256(tc)
            .unwrap_or_else(|| ref_cache::sha256_hex(&[]));
        let cache_path = ref_cache::cache_path_for(&corpus_dir, &tc.id);

        let status = ref_cache::ensure_written(
            &cache_path,
            &replay,
            tc.frames,
            &ref_wasm_sha,
            &tc.rom_sha256,
            &replay_sha,
            || {
                eprintln!("  run  {} ({} frames)", tc.id, tc.frames);
                let mut reference = WasmCandidate::from_compiled(
                    &ref_compiled,
                    "reference".into(),
                    config.fuel_per_frame,
                    config.fuel_load_rom,
                )
                .with_context(|| format!("instantiate reference for {}", tc.id))?;
                reference
                    .load_rom(&rom)
                    .with_context(|| format!("reference load_rom for {}", tc.id))?;
                Ok(reference)
            },
        );
        match status {
            Ok(ref_cache::CacheStatus::AlreadyCurrent) => {
                eprintln!("  ok   {} (cache current)", tc.id);
            }
            Ok(ref_cache::CacheStatus::Wrote) => {
                wrote.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                eprintln!("  err  {}: {e:#}", tc.id);
                errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    let wrote = wrote.load(Ordering::Relaxed);
    let skipped = skipped.load(Ordering::Relaxed);
    let errors = errors.load(Ordering::Relaxed);
    eprintln!("\nprecompute: {wrote} written, {skipped} skipped, {errors} errors");
    eprintln!(
        "{}",
        ref_cache::cache_size_summary(&corpus_dir).unwrap_or_default()
    );
    if errors > 0 {
        bail!("{errors} testcases failed during precompute");
    }
    Ok(())
}
