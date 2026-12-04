#!/usr/bin/env bun
/**
 * Regenerate the v2 held-out ROMs, mashing replays and testcase manifest.
 *
 *     bun scripts/gen-v2-corpus.js [--dry-run]
 *
 * The held-out inventory pins ROM bytes, frame counts and independently
 * reviewed pass screens. A nonblank screen is not evidence of passing.
 * Run the grader's --precompute after regeneration.
 */

import { createHash } from "node:crypto";
import { mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

// ── Tunables ────────────────────────────────────────────────────────────

const REPO = resolve(dirname(import.meta.dir), ".");
const TESTS_ROMS = join(REPO, "third_party/RustyNES/tests/roms");
const REF_WASM = join(REPO, "reference/nes-ref.wasm");
const CORPUS = join(REPO, "corpus");
const HELDOUT_DIR = join(CORPUS, "roms/heldout");
const MASHING_DIR = join(CORPUS, "replays/mashing");
const TESTCASES = join(CORPUS, "testcases.json");

const PIXELS = 61440;
const ALLOWED_MAPPERS = new Set([0, 1, 2, 3, 4]);

const PASS_INVENTORY = join(import.meta.dir, "heldout-pass-screens.json");
const SETTLE_FRAMES = 120;

const GAMES = [
  { slug: "falling", rom: "homebrew/falling.nes", title: "Falling" },
  { slug: "thwaite", rom: "homebrew/thwaite.nes", title: "Thwaite" },
  { slug: "double-action-blaster-guys", rom: "homebrew/double-action-blaster-guys.nes", title: "Double Action Blaster Guys" },
  { slug: "minekart-madness", rom: "homebrew/minekart-madness.nes", title: "Minekart Madness" },
  { slug: "nova-the-squirrel", rom: "homebrew/nova-the-squirrel.nes", title: "Nova the Squirrel" },
  { slug: "concentration-room", rom: "homebrew/concentration-room.nes", title: "Concentration Room" },
  { slug: "file-fixers", rom: "dev/file-fixers.nes", title: "File Fixers" },
  { slug: "rhde", rom: "dev/rhde.nes", title: "RHDE: Furniture Fight" },
  { slug: "robotfindskitten", rom: "dev/robotfindskitten.nes", title: "robotfindskitten" },
  { slug: "stallar", rom: "dev/stallar.nes", title: "Stallar" },
];
const MASHING_SEEDS = [101, 202, 303];
const MASHING_FRAMES = 3600;

// ── Subsystem classification ────────────────────────────────────────────
// Ordered rules over the path relative to third_party/RustyNES/tests/roms/.
// The contract allows only cpu, ppu, apu, mapper.

const SUBSYSTEM_RULES = [
  [/^blargg\/mmc3_irq_tests\/|^holy_mapperel\//, "mapper"],
  [/^blargg\/sprite_|^nes-test-roms\/ppu_read_buffer\//, "ppu"],
  [/^extra\/apu\//, "apu"],
  [/^assorted\/branch_timing_|^blargg\/(cpu_|dmc_dma_)|^nes-test-roms\/(cpu_exec_space|sprdma_and_dmc_dma)\//, "cpu"],
];

// ── Description blurbs, keyed by the same relative path ─────────────────

const BLURB_RULES = [
  [/^assorted\/branch_timing/, "blargg branch-timing ROM; screen/beep result"],
  [/^blargg\/cpu_dummy_reads\//, "blargg CPU dummy-read test"],
  [/^blargg\/cpu_dummy_writes\//, "bisqwit CPU dummy-write test"],
  [/^blargg\/cpu_interrupts_v2\//, "blargg cpu_interrupts_v2 sub-ROM; $6000 verdict plus on-screen PASS/FAIL"],
  [/^blargg\/dmc_dma_during_read4\//, "blargg DMC-DMA-during-$2007-read test; $6000 verdict"],
  [/^blargg\/mmc3_irq_tests\//, "blargg MMC3 IRQ-counter test (older visual suite); on-screen result"],
  [/^blargg\/sprite_hit_tests\//, "blargg sprite-0 hit test; screen/beep result"],
  [/^blargg\/sprite_overflow_tests\//, "blargg sprite-overflow flag test; screen/beep result"],
  [/^extra\/apu\/apu_test_/, "x0000 test_apu_2 ROM (frame counter / APU behaviours); on-screen TEST PASSED/FAILED"],
  [/^holy_mapperel\//, "Holy Mapperel (tepples) cartridge-PCB test; mapper detection + bank reachability"],
  [/^nes-test-roms\/cpu_exec_space\//, "bisqwit cpu_exec_space ROM; executing code from I/O space"],
  [/^nes-test-roms\/ppu_read_buffer\//, "bisqwit ppu_read_buffer; $2007 read buffer and PPU/CPU memory behaviour"],
  [/^nes-test-roms\/sprdma_and_dmc_dma\//, "blargg sprdma_and_dmc_dma; DMC DMA cycle stealing during sprite DMA"],
];

// ── Provenance: author + licence, keyed by relative path ────────────────
// Sources, in order of authority:
//   - third_party/RustyNES/tests/roms/LICENSES.md and README.md
//   - suite readme/Info/LICENSE files shipped beside the ROMs
//   - the NESdev wiki "Emulator tests" table (authors only)
// Anything not covered is marked as not stated rather than guessed.

const PROVENANCE_RULES = [
  [/^assorted\//, { author: "blargg (Shay Green)", licence: "Public domain", note: "LICENSES.md (assorted/ also holds a kevtris nestest copy, not part of this set)" }],
  [/^blargg\/cpu_dummy_reads\//, { author: "blargg (Shay Green)", licence: "Public domain", note: "LICENSES.md" }],
  [/^blargg\/cpu_dummy_writes\//, { author: "bisqwit (Joel Yliluoma)", licence: "Public domain (per nes-test-roms aggregator)", note: "author per NESdev wiki; LICENSES.md groups this suite under the aggregator's public-domain terms" }],
  [/^blargg\/cpu_interrupts_v2\//, { author: "blargg (Shay Green)", licence: "Public domain", note: "LICENSES.md" }],
  [/^blargg\/dmc_dma_during_read4\//, { author: "blargg (Shay Green)", licence: "Public domain", note: "LICENSES.md" }],
  [/^blargg\/mmc3_irq_tests\//, { author: "blargg (Shay Green) / kevtris", licence: "Public domain", note: "LICENSES.md" }],
  [/^blargg\/sprite_hit_tests\//, { author: "blargg (Shay Green)", licence: "Public domain", note: "LICENSES.md" }],
  [/^blargg\/sprite_overflow_tests\//, { author: "blargg (Shay Green)", licence: "Public domain", note: "LICENSES.md" }],
  [/^extra\/apu\/apu_test_/, { author: "x0000", licence: "Public domain (per nes-test-roms aggregator)", note: "identified by on-screen \"TEST PASSED/FAILED\" and the NESdev wiki's test_apu_2 (1-10) entry; LICENSES.md groups extra/ under the aggregator's terms" }],
  [/^holy_mapperel\//, { author: "Damian Yerrick (tepples)", licence: "zlib", note: "LICENSES.md" }],
  [/^nes-test-roms\/cpu_exec_space\//, { author: "bisqwit (Joel Yliluoma)", licence: "Public domain (per nes-test-roms aggregator)", note: "author per NESdev wiki" }],
  [/^nes-test-roms\/ppu_read_buffer\//, { author: "bisqwit (Joel Yliluoma)", licence: "not individually stated; distributed via the public-domain/permissive nes-test-roms aggregator", note: "source readme names the author and credits blargg's public-domain framework" }],
  [/^nes-test-roms\/sprdma_and_dmc_dma\//, { author: "blargg (Shay Green)", licence: "Public domain (per nes-test-roms aggregator)", note: "author per NESdev wiki" }],
];

// ── Small helpers ───────────────────────────────────────────────────────

const sha256 = (buf) => createHash("sha256").update(buf).digest("hex");

function walk(dir) {
  const out = [];
  let entries;
  try {
    entries = readdirSync(dir).sort();
  } catch {
    return out;
  }
  for (const name of entries) {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) out.push(...walk(p));
    else out.push(p);
  }
  return out;
}

/** iNES / NES 2.0 mapper number, or null if the header does not parse. */
function mapperOf(buf) {
  if (buf.length < 16) return null;
  if (buf[0] !== 0x4e || buf[1] !== 0x45 || buf[2] !== 0x53 || buf[3] !== 0x1a) return null;
  const b6 = buf[6];
  const b7 = buf[7];
  let mapper = ((b6 >> 4) & 0x0f) | (b7 & 0xf0);
  if ((b7 & 0x0c) === 0x08) mapper |= (buf[8] & 0x0f) << 8; // NES 2.0
  return mapper;
}

function firstMatch(rules, key) {
  for (const [re, value] of rules) if (re.test(key)) return value;
  return null;
}

function subsystemOf(rel) {
  const subsystem = firstMatch(SUBSYSTEM_RULES, rel);
  if (!subsystem) throw new Error(`missing subsystem classification: ${rel}`);
  return subsystem;
}

function blurbOf(rel) {
  return firstMatch(BLURB_RULES, rel) ?? "test ROM";
}

function provenanceOf(rel) {
  return firstMatch(PROVENANCE_RULES, rel) ?? {
    author: "not stated in vendored docs",
    licence: "not stated in vendored docs",
    note: "no matching attribution rule",
  };
}

/** `corpus/roms/test/`-style held-out file name: path components joined by `__`. */
function heldoutFileName(rel) {
  return rel.replace(/\.nes$/, "").replace(/\//g, "__") + ".nes";
}

// ── 1. Verify the curated held-out set ──────────────────────────────────

function verifyHeldout() {
  const { reference, roms } = JSON.parse(readFileSync(PASS_INVENTORY, "utf8"));
  const wasm = readFileSync(REF_WASM);
  if (sha256(wasm) !== reference) throw new Error("reference changed; review held-out pass screens again");
  const module = new WebAssembly.Module(wasm);
  const seen = new Set();
  for (const sub of ["test", "dev", "homebrew"]) {
    for (const p of walk(join(CORPUS, "roms", sub))) {
      if (p.endsWith(".nes")) seen.add(sha256(readFileSync(p)));
    }
  }
  return roms.map(([rel, framesWanted, hash, screen]) => {
    const abs = join(TESTS_ROMS, rel);
    const bytes = readFileSync(abs);
    if (sha256(bytes) !== hash || seen.has(hash) || !ALLOWED_MAPPERS.has(mapperOf(bytes))) {
      throw new Error(`changed, duplicate or incompatible held-out ROM: ${rel}`);
    }
    seen.add(hash);
    const e = new WebAssembly.Instance(module, {}).exports;
    if (!e.emu_init()) throw new Error("reference emu_init() returned 0");
    new Uint8Array(e.memory.buffer, e.emu_rom_buffer(), bytes.length).set(bytes);
    if (!e.emu_load_rom(bytes.length)) throw new Error(`reference cannot load ${rel}`);
    const end = framesWanted + (e.emu_boot_frames?.() ?? 0);
    for (let i = 1; i <= end + SETTLE_FRAMES; i++) {
      e.emu_run_frame();
      e.emu_audio_samples();
      if (i >= end && sha256(Buffer.from(e.memory.buffer, e.emu_framebuffer(), PIXELS * 2)) !== screen) {
        throw new Error(`reference pass screen changed or is not stable: ${rel} (frame ${i})`);
      }
    }
    return { abs, rel, hash, framesWanted, heldoutName: heldoutFileName(rel), subsystem: subsystemOf(rel), provenance: provenanceOf(rel) };
  });
}

// ── 2. Mashing replay model ─────────────────────────────────────────────

/**
 * Input model (frozen; matches the v2 prototype in probe_fuzz.js):
 * LCG rng = (rng * 1103515245 + 12345) mod 2^32, rand() = rng / 2^32, seeded
 * with `seed`. Whenever the hold counter runs out: keys = 0 with probability
 * 0.15, otherwise a random byte with Start (0x08) / Select (0x04) masked off
 * with probability 0.9; new state held for 4 + floor(rand() * 40) frames.
 */
function mashingEvents(seed, frames) {
  let rng = seed >>> 0;
  const rand = () => (rng = (Math.imul(rng, 1103515245) + 12345) >>> 0) / 4294967296;
  const events = [];
  let keys = 0;
  let hold = 0;
  let prev = -1;
  for (let f = 0; f < frames; f++) {
    if (--hold <= 0) {
      keys = rand() < 0.15 ? 0 : Math.floor(rand() * 256) & ~(rand() < 0.9 ? 0x0c : 0);
      hold = 4 + Math.floor(rand() * 40);
    }
    if (keys !== prev) {
      events.push([f, keys]);
      prev = keys;
    }
  }
  return events;
}

function mashingReplayText(seed, events) {
  const lines = [
    `# Recording: seeded random button mashing (seed ${seed})`,
    "# Generated by scripts/gen-v2-corpus.js — do not hand-edit.",
    "# Model: LCG rng = (rng * 1103515245 + 12345) mod 2^32, rand() = rng / 2^32,",
    "# seeded with the seed below. Every time the hold counter runs out: keys = 0",
    "# with probability 0.15, otherwise a random byte with Start (0x08) / Select",
    "# (0x04) masked off with probability 0.9; held for 4 + floor(rand() * 40) frames.",
    `# Frames: ${MASHING_FRAMES}`,
    "# Format: <frame> <keys_hex> (keys persist until the next line)",
  ];
  for (const [f, k] of events) lines.push(`${f} ${k.toString(16).padStart(2, "0")}`);
  return lines.join("\n") + "\n";
}

// ── 3. Writers ──────────────────────────────────────────────────────────

function writeHeldoutRoms(kept) {
  mkdirSync(HELDOUT_DIR, { recursive: true });
  const wanted = new Set(kept.map((r) => r.heldoutName));
  for (const name of readdirSync(HELDOUT_DIR)) {
    if (name.endsWith(".nes") && !wanted.has(name)) rmSync(join(HELDOUT_DIR, name));
  }
  for (const r of kept) writeFileSync(join(HELDOUT_DIR, r.heldoutName), readFileSync(r.abs));
}

function writeProvenance(kept) {
  const bySubsystem = {};
  for (const r of kept) bySubsystem[r.subsystem] = (bySubsystem[r.subsystem] ?? 0) + 1;
  const lines = [];
  lines.push("# Held-out test ROM provenance and licensing");
  lines.push("");
  lines.push("These v2 self-checking ROMs are not shipped in the task image. The generator");
  lines.push("copies them unchanged from `third_party/RustyNES/tests/roms/`. The reviewed");
  lines.push("pass framebuffer, ROM SHA-256, reference SHA-256 and frame budget are pinned");
  lines.push("in `scripts/heldout-pass-screens.json`. Each screen must remain unchanged for");
  lines.push(`${SETTLE_FRAMES} additional no-input frames. Only the final framebuffer is scored.`);
  lines.push("");
  lines.push("Every ROM listed below is public-domain, permissively licensed, or distributed");
  lines.push("through `christopherpow/nes-test-roms`, the public-domain/permissive aggregator");
  lines.push("that RustyNES vendors. Attribution sources, in order of authority:");
  lines.push("");
  lines.push("1. `third_party/RustyNES/tests/roms/LICENSES.md` and `.../README.md`;");
  lines.push("2. the suite readme / `Info.txt` / `LICENSE` file shipped beside the ROM;");
  lines.push("3. the NESdev wiki `Emulator tests` table, for the `nes-test-roms` suites whose");
  lines.push("   vendored readme does not name an author.");
  lines.push("");
  lines.push("Where a licence is not individually stated by any of the three, the entry says");
  lines.push("so explicitly instead of guessing.");
  lines.push("");
  lines.push(`## Summary`);
  lines.push("");
  lines.push(`- ROMs: **${kept.length}**`);
  lines.push(`- Subsystems: ${Object.entries(bySubsystem).sort().map(([k, v]) => `${k} ${v}`).join(", ")}`);
  lines.push("- This is an allowlist, not an exhaustive census. Excluded: unverified verdicts,");
  lines.push("  unsupported hardware or input, time-varying demos and overlapping test families.");
  lines.push("");
  lines.push("## Held-out ROMs");
  lines.push("");
  lines.push("| Held-out file | Source under `third_party/RustyNES/tests/roms/` | sha256 | Author | Licence |");
  lines.push("|---|---|---|---|---|");
  for (const r of kept) {
    const p = r.provenance;
    lines.push(`| \`${r.heldoutName}\` | \`${r.rel}\` | \`${r.hash}\` | ${p.author} | ${p.licence} |`);
  }
  lines.push("");
  lines.push("### Attribution notes");
  lines.push("");
  lines.push("Grouped by the attribution rule that applies; the table above carries the");
  lines.push("per-ROM author and licence. Source paths are relative to");
  lines.push("`third_party/RustyNES/tests/roms/`.");
  lines.push("");
  const noteGroups = new Map();
  for (const r of kept) {
    const p = r.provenance;
    const key = `**${p.author}** — ${p.licence} — ${p.note}`;
    if (!noteGroups.has(key)) noteGroups.set(key, []);
    noteGroups.get(key).push(r.rel);
  }
  for (const [key, files] of noteGroups) {
    const head = files.slice(0, 3).map((f) => `\`${f}\``).join(", ");
    lines.push(`- ${key}`);
    lines.push(`  — ${files.length} ROM(s): ${head}${files.length > 3 ? ", …" : ""}`);
  }
  lines.push("");
  lines.push("The vendored `nes-test-roms/PaddleTest3/PaddleTest.nes` is not redistributed:");
  lines.push("its `Info.txt` asks readers to contact the author before reuse.");
  lines.push("");
  lines.push("The two Holy Mapperel variants selected here cover MMC1 CHR-ROM banking and");
  lines.push("MMC3 TSROM banking beyond the original CHR-RAM board tests; their reviewed");
  lines.push("screens report `DETAILED TEST RESULT: 0000`. Other selected ROMs report `Passed`.");
  writeFileSync(join(HELDOUT_DIR, "PROVENANCE.md"), lines.join("\n") + "\n");
}

function writeMashingReplays() {
  mkdirSync(MASHING_DIR, { recursive: true });
  const wanted = new Set();
  for (const game of GAMES) {
    for (const seed of MASHING_SEEDS) {
      const name = `${game.slug}-s${seed}.txt`;
      wanted.add(name);
      writeFileSync(join(MASHING_DIR, name), mashingReplayText(seed, mashingEvents(seed, MASHING_FRAMES)));
    }
  }
  for (const name of readdirSync(MASHING_DIR)) {
    if (/^.+-s\d+\.txt$/.test(name) && !wanted.has(name)) rmSync(join(MASHING_DIR, name));
  }
}

function prepareTestcases(kept) {
  const raw = readFileSync(TESTCASES, "utf8");
  const doc = JSON.parse(raw);
  if (!Array.isArray(doc.testcases)) throw new Error("corpus/testcases.json: no testcases array");
  const existing = doc.testcases.filter((tc) => !tc.id.startsWith("heldout-") && !tc.id.startsWith("mashing-"));
  if (existing.length !== 29) {
    throw new Error(`expected the 29 pre-existing testcases, found ${existing.length}`);
  }

  const heldout = kept.map((r) => ({
    id: `heldout-${r.heldoutName.replace(/\.nes$/, "")}`,
    section: "heldout",
    subsystem: r.subsystem,
    rom_sha256: r.hash,
    rom_name: `heldout/${r.heldoutName}`,
    replay: "",
    frames: r.framesWanted,
    description: `${r.rel}: ${blurbOf(r.rel)}. No input; scored on the final frame.`,
    scoring_mode: "endstate",
  }));

  const mashing = [];
  for (const game of GAMES) {
    const romAbs = join(CORPUS, "roms", game.rom);
    const hash = sha256(readFileSync(romAbs));
    for (const seed of MASHING_SEEDS) {
      mashing.push({
        id: `mashing-${game.slug}-s${seed}`,
        section: "mashing",
        subsystem: "gameplay",
        ...(game.slug !== "robotfindskitten" && { audio_subsystem: "mashing" }),
        rom_sha256: hash,
        rom_name: game.rom,
        replay: `mashing/${game.slug}-s${seed}.txt`,
        frames: MASHING_FRAMES,
        description: `${game.title} with seeded random button mashing (LCG seed ${seed}), ${MASHING_FRAMES} frames; scored as the per-frame mean.`,
        scoring_mode: "frame_mean",
      });
    }
  }

  const out = JSON.stringify({ testcases: [...existing, ...heldout, ...mashing] }, null, 2);
  // Verify just the original serialized prefix, before writing any output.
  const prefix = JSON.stringify({ testcases: existing }, null, 2).slice(0, -"\n  ]\n}".length);
  if (!raw.startsWith(prefix) || !out.startsWith(prefix)) {
    throw new Error("rewriting corpus/testcases.json would alter the existing entries");
  }
  return { out, heldout, mashing };
}

// ── main ────────────────────────────────────────────────────────────────

const args = process.argv.slice(2);
if (args.length && (args.length !== 1 || args[0] !== "--dry-run")) {
  throw new Error("usage: bun scripts/gen-v2-corpus.js [--dry-run]");
}
const dryRun = args[0] === "--dry-run";
const kept = verifyHeldout();
const names = new Set(kept.map((r) => r.heldoutName));
if (names.size !== kept.length) throw new Error("held-out testcase name collision");
const tc = prepareTestcases(kept);

if (!dryRun) {
  writeHeldoutRoms(kept);
  writeProvenance(kept);
  writeMashingReplays();
  writeFileSync(TESTCASES, tc.out);
}
console.log(`${dryRun ? "verified" : "wrote"} ${tc.heldout.length} held-out and ${tc.mashing.length} mashing testcases`);
