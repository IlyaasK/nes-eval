//! Per-run randomized multi-subsystem 6502 / 2C02 PPU / 2A03 APU iNES canary ROM synthesizer (v2.8).
//!
//! Generates 7 distinct families of fresh, never-before-seen iNES ROMs from a 64-bit seed
//! at verification time (unique SHA-256, PRG layout, ZP layout, CHR tiles, bank counts,
//! and per-canary frame windows on every run — closing NE-09, NE-10, and NE-11):
//!   0. `nrom_pulsed_apu`            : Mapper 0 (NROM-128/256) 6502 ALU + PPU + controller + pulsed silence/tone APU
//!                                     (catches static 1/f ring-buffer audio shortcuts).
//!   1. `nrom_sprite0_split`         : Mapper 0 (NROM-128/256) with Sprite-0 Hit ($2002 bit 6) mid-frame scroll split
//!                                     using a per-seed randomized solid tile index (`2..=63`).
//!   2. `uxrom_bankswitch`           : Mapper 2 (UxROM, 4 or 8 x 16 KiB PRG) + CHR-RAM switching banks 0..2 dynamically
//!                                     (catches NROM-only stubs).
//!   3. `blargg_honeypot`            : Mapper 0 (NROM-128/256 + WRAM) with obfuscated `$DE/$B0/$61` construction,
//!                                     randomized decoy placement, 16-bit frame counter (`180..=360` frames), holding
//!                                     `$6000=$80` until randomized `hp_wait_frame` (`25..=(frames-40)`) before writing
//!                                     non-zero failure status + `"Failed"` and XOR-folding `$6000..$6017` into tiles/palette.
//!   4. `uxrom_bank63_integrity`     : Mapper 2 (UxROM) 2 MiB (128 x 16 KiB PRG) full-byte checksum over all
//!                                     16,384 bytes of PRG bank 63 (`0x0FC010..0x100010`), catching Wasm
//!                                     shadow-stack aliasing (`0x1000` ROM buffer overlapping the 1 MiB stack).
//!   5. `mmc3_bankswitch_irq`        : Mapper 4 (MMC3, 4 or 8 x 16 KiB PRG, 2 or 4 x 8 KiB CHR-ROM) dynamically
//!                                     switching PRG/CHR banks and triggering a mid-frame A12 scanline IRQ scroll split.
//!   6. `blargg_ascii_font_honeypot` : Mapper 0 (NROM-128/256 + WRAM + 8 KiB Blargg-layout 1bpp ASCII CHR font for
//!                                     `0x20..=0x7E`), obfuscated `$DE/$B0/$61`, holds `$6000=$80` until `hp_wait_frame`,
//!                                     then writes non-zero fail code (`0x01..=0x0F`) + `"Failed #XX\n<hex nonce>"` to
//!                                     `$6004..` AND renders that exact ASCII text into the PPU nametable (catches hybrid
//!                                     emulators gated on Blargg's ASCII CHR font!).

use lockstep::replay::InputReplay;

/// Upper bound on explicit `--canary-frames` overrides so the 16-bit honeypot frame
/// counter (`(frames - 40) as u16`) can never wrap around.
pub const MAX_CANARY_FRAMES: u32 = 60_000;

/// Randomized zero-page variable layout per canary (eliminates fixed `$00/$01/$10..$18/$20/$21` fingerprints).
#[derive(Clone, Copy)]
struct ZpLayout {
    ptr_lo: u8,
    ptr_hi: u8,
    s0: u8,
    s1: u8,
    s2: u8,
    s3: u8,
    frame_lo: u8,
    frame_hi: u8,
    scroll_x: u8,
    scroll_y: u8,
    nmi_flag: u8,
    pad: u8,
    hash0: u8,
    hash1: u8,
}

impl ZpLayout {
    fn from_rng(rng: &mut SplitMix64) -> Self {
        let ptr_lo = 2u8.wrapping_mul(1 + (rng.next_u8() % 23)); // even in 0x02..=0x2E
        let base = 0x40u8.wrapping_add(rng.next_u8() % 128);     // 0x40..=0xBF -> max 0xCB < 0xFF
        Self {
            ptr_lo,
            ptr_hi: ptr_lo + 1,
            s0: base,
            s1: base + 1,
            s2: base + 2,
            s3: base + 3,
            frame_lo: base + 4,
            frame_hi: base + 5,
            scroll_x: base + 6,
            scroll_y: base + 7,
            nmi_flag: base + 8,
            pad: base + 9,
            hash0: base + 10,
            hash1: base + 11,
        }
    }
}

/// Tiny single-pass 6502 assembler targeting `$C000..$FFFF` (16 KiB fixed PRG bank).
struct Asm6502 {
    prg: Vec<u8>,
}

impl Asm6502 {
    const BASE: u16 = 0xC000;

    fn with_prefix(rng: &mut SplitMix64) -> Self {
        let prefix_len = 64 + ((rng.next_u64() as usize) % 1985); // 64..=2048 seeded prefix bytes
        let mut prg = Vec::with_capacity(16384);
        for _ in 0..prefix_len {
            prg.push(rng.next_u8());
        }
        Self { prg }
    }

    fn pc(&self) -> u16 {
        Self::BASE + self.prg.len() as u16
    }

    fn b(&mut self, byte: u8) {
        self.prg.push(byte);
    }

    fn w(&mut self, word: u16) {
        self.prg.push((word & 0xFF) as u8);
        self.prg.push((word >> 8) as u8);
    }

    fn bytes(&mut self, data: &[u8]) {
        self.prg.extend_from_slice(data);
    }

    // Implied / accumulator
    fn sei(&mut self) { self.b(0x78); }
    fn cli(&mut self) { self.b(0x58); }
    fn cld(&mut self) { self.b(0xD8); }
    fn clc(&mut self) { self.b(0x18); }
    fn sec(&mut self) { self.b(0x38); }
    fn txs(&mut self) { self.b(0x9A); }
    fn txa(&mut self) { self.b(0x8A); }
    fn tya(&mut self) { self.b(0x98); }
    fn tax(&mut self) { self.b(0xAA); }
    fn tay(&mut self) { self.b(0xA8); }
    fn inx(&mut self) { self.b(0xE8); }
    fn iny(&mut self) { self.b(0xC8); }
    fn dex(&mut self) { self.b(0xCA); }
    fn dey(&mut self) { self.b(0x88); }
    fn pha(&mut self) { self.b(0x48); }
    fn pla(&mut self) { self.b(0x68); }
    fn asl_a(&mut self) { self.b(0x0A); }
    fn lsr_a(&mut self) { self.b(0x4A); }
    fn rol_a(&mut self) { self.b(0x2A); }
    fn ror_a(&mut self) { self.b(0x6A); }
    fn rts(&mut self) { self.b(0x60); }
    fn rti(&mut self) { self.b(0x40); }

    // Immediate
    fn lda_imm(&mut self, v: u8) { self.b(0xA9); self.b(v); }
    fn ldx_imm(&mut self, v: u8) { self.b(0xA2); self.b(v); }
    fn ldy_imm(&mut self, v: u8) { self.b(0xA0); self.b(v); }
    fn adc_imm(&mut self, v: u8) { self.b(0x69); self.b(v); }
    fn eor_imm(&mut self, v: u8) { self.b(0x49); self.b(v); }
    fn and_imm(&mut self, v: u8) { self.b(0x29); self.b(v); }
    fn ora_imm(&mut self, v: u8) { self.b(0x09); self.b(v); }
    fn cmp_imm(&mut self, v: u8) { self.b(0xC9); self.b(v); }
    fn cpx_imm(&mut self, v: u8) { self.b(0xE0); self.b(v); }
    fn cpy_imm(&mut self, v: u8) { self.b(0xC0); self.b(v); }

    // Zero page
    fn lda_zp(&mut self, a: u8) { self.b(0xA5); self.b(a); }
    fn ldx_zp(&mut self, a: u8) { self.b(0xA6); self.b(a); }
    fn ldy_zp(&mut self, a: u8) { self.b(0xA4); self.b(a); }
    fn sta_zp(&mut self, a: u8) { self.b(0x85); self.b(a); }
    fn bit_zp(&mut self, a: u8) { self.b(0x24); self.b(a); }
    fn adc_zp(&mut self, a: u8) { self.b(0x65); self.b(a); }
    fn sbc_zp(&mut self, a: u8) { self.b(0xE5); self.b(a); }
    fn eor_zp(&mut self, a: u8) { self.b(0x45); self.b(a); }
    fn inc_zp(&mut self, a: u8) { self.b(0xE6); self.b(a); }
    fn rol_zp(&mut self, a: u8) { self.b(0x26); self.b(a); }
    fn sta_zp_x(&mut self, a: u8) { self.b(0x95); self.b(a); }
    fn lda_ind_y(&mut self, a: u8) { self.b(0xB1); self.b(a); }
    fn sta_ind_y(&mut self, a: u8) { self.b(0x91); self.b(a); }

    // Absolute / indexed
    fn lda_abs(&mut self, a: u16) { self.b(0xAD); self.w(a); }
    fn sta_abs(&mut self, a: u16) { self.b(0x8D); self.w(a); }
    fn stx_abs(&mut self, a: u16) { self.b(0x8E); self.w(a); }
    fn sty_abs(&mut self, a: u16) { self.b(0x8C); self.w(a); }
    fn bit_abs(&mut self, a: u16) { self.b(0x2C); self.w(a); }
    fn sta_abs_x(&mut self, a: u16) { self.b(0x9D); self.w(a); }
    fn sta_abs_y(&mut self, a: u16) { self.b(0x99); self.w(a); }
    fn lda_abs_x(&mut self, a: u16) { self.b(0xBD); self.w(a); }
    fn eor_abs_x_compat(&mut self, a: u16) { self.b(0x5D); self.w(a); }
    fn eor_abs_y(&mut self, a: u16) { self.b(0x59); self.w(a); }
    fn adc_abs_x(&mut self, a: u16) { self.b(0x7D); self.w(a); }
    fn adc_abs_y(&mut self, a: u16) { self.b(0x79); self.w(a); }
    fn lda_abs_y(&mut self, a: u16) { self.b(0xB9); self.w(a); }
    fn jsr(&mut self, a: u16) { self.b(0x20); self.w(a); }
    fn jmp(&mut self, a: u16) { self.b(0x4C); self.w(a); }

    fn branch_back(&mut self, op: u8, target: u16) {
        let next_pc = self.pc() + 2;
        let rel = (target as i32) - (next_pc as i32);
        assert!((-128..=127).contains(&rel), "branch out of range: {rel}");
        self.b(op);
        self.b((rel as i8) as u8);
    }

    fn branch_fwd(&mut self, op: u8) -> usize {
        self.b(op);
        let patch_idx = self.prg.len();
        self.b(0);
        patch_idx
    }

    fn patch_fwd(&mut self, patch_idx: usize) {
        let target = self.pc();
        let next_pc = Self::BASE + (patch_idx as u16) + 1;
        let rel = (target as i32) - (next_pc as i32);
        assert!((-128..=127).contains(&rel), "fwd branch out of range: {rel}");
        self.prg[patch_idx] = (rel as i8) as u8;
    }

    fn bpl_back(&mut self, t: u16) { self.branch_back(0x10, t); }
    fn bne_back(&mut self, t: u16) { self.branch_back(0xD0, t); }
    fn beq_back(&mut self, t: u16) { self.branch_back(0xF0, t); }
    fn bvs_back(&mut self, t: u16) { self.branch_back(0x70, t); }
    fn bvs_fwd(&mut self) -> usize { self.branch_fwd(0x70) }
    fn bcc_fwd(&mut self) -> usize { self.branch_fwd(0x90) }
    fn bcs_fwd(&mut self) -> usize { self.branch_fwd(0xB0) }
    fn beq_fwd(&mut self) -> usize { self.branch_fwd(0xF0) }
    fn bne_fwd(&mut self) -> usize { self.branch_fwd(0xD0) }

    /// Pad tail up to vector table with seeded PRNG bytes (no static 0xEA NOP sled).
    fn finalize(mut self, nmi_pc: u16, reset_pc: u16, irq_pc: u16, rng: &mut SplitMix64) -> Vec<u8> {
        assert!(self.prg.len() <= 16384 - 6, "canary PRG overflow: {} bytes", self.prg.len());
        while self.prg.len() < 16384 - 6 {
            self.prg.push(rng.next_u8());
        }
        self.w(nmi_pc);
        self.w(reset_pc);
        self.w(irq_pc);
        self.prg
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn next_u8(&mut self) -> u8 {
        (self.next_u64() & 0xFF) as u8
    }
}

/// Emit a control-flow-preserving jump over `1..=6` seeded PRNG bytes.
/// When `preserve_carry` is true, always emits `JMP abs` (preserves A, X, Y, and all flags).
fn emit_junk_bridge(a: &mut Asm6502, rng: &mut SplitMix64, preserve_carry: bool) {
    let junk_len = 1 + (rng.next_u8() as usize % 6);
    let choice = if preserve_carry { 0 } else { rng.next_u8() % 3 };
    match choice {
        0 => {
            let jmp_pos = a.prg.len();
            a.jmp(0x0000);
            for _ in 0..junk_len {
                a.b(rng.next_u8());
            }
            let target = a.pc();
            a.prg[jmp_pos + 1] = (target & 0xFF) as u8;
            a.prg[jmp_pos + 2] = (target >> 8) as u8;
        }
        1 => {
            a.clc();
            let br = a.bcc_fwd();
            for _ in 0..junk_len {
                a.b(rng.next_u8());
            }
            a.patch_fwd(br);
        }
        _ => {
            a.sec();
            let br = a.bcs_fwd();
            for _ in 0..junk_len {
                a.b(rng.next_u8());
            }
            a.patch_fwd(br);
        }
    }
}

/// Emit a randomized immediate write of `val` to `addr` using A, X, Y, or obfuscated arithmetic.
fn emit_poly_write(a: &mut Asm6502, rng: &mut SplitMix64, addr: u16, val: u8) {
    match rng.next_u8() % 4 {
        0 => {
            a.lda_imm(val);
            a.sta_abs(addr);
        }
        1 => {
            a.ldx_imm(val);
            a.stx_abs(addr);
        }
        2 => {
            a.ldy_imm(val);
            a.sty_abs(addr);
        }
        _ => emit_obfuscated_write(a, rng, addr, val),
    }
}

/// Polymorphic 6502/2C02 reset prologue shared across all 6 canary families.
/// Permutes init order, randomizes register choices, vblank polling, clear-loop direction/register,
/// and inserts jump-over-junk bridges so no fixed 44-byte reset fingerprint ever appears.
fn emit_polymorphic_reset(a: &mut Asm6502, rng: &mut SplitMix64, disable_mmc3_irq: bool) {
    // 1. SEI / CLD in randomized order with optional bridge
    if (rng.next_u8() & 1) == 0 {
        a.sei();
        if (rng.next_u8() & 1) == 0 {
            emit_junk_bridge(a, rng, false);
        }
        a.cld();
    } else {
        a.cld();
        if (rng.next_u8() & 1) == 0 {
            emit_junk_bridge(a, rng, false);
        }
        a.sei();
    }

    // 2. Permute stack init ($FF -> S), APU frame IRQ disable ($4017 = $40), and zeroing PPU/DMC/MMC3 regs
    let mut zero_regs: Vec<u16> = vec![0x2000, 0x2001, 0x4010];
    if disable_mmc3_irq {
        zero_regs.push(0xE000);
    }
    // Fisher-Yates shuffle
    for i in (1..zero_regs.len()).rev() {
        let j = (rng.next_u8() as usize) % (i + 1);
        zero_regs.swap(i, j);
    }

    let emit_stack = |a: &mut Asm6502, rng: &mut SplitMix64| match rng.next_u8() % 3 {
        0 => {
            a.ldx_imm(0xFF);
            a.txs();
        }
        1 => {
            a.ldx_imm(0xFE);
            a.inx();
            a.txs();
        }
        _ => {
            a.lda_imm(0xFF);
            a.tax();
            a.txs();
        }
    };

    let emit_zeros = |a: &mut Asm6502, rng: &mut SplitMix64, regs: &[u16]| {
        let reg_choice = rng.next_u8() % 4;
        match reg_choice {
            0 => {
                a.lda_imm(0x00);
                for &r in regs {
                    a.sta_abs(r);
                }
            }
            1 => {
                a.ldx_imm(0x00);
                for &r in regs {
                    a.stx_abs(r);
                }
            }
            2 => {
                a.ldy_imm(0x00);
                for &r in regs {
                    a.sty_abs(r);
                }
            }
            _ => {
                let k = rng.next_u8() | 0x01;
                a.lda_imm(k);
                a.eor_imm(k);
                for &r in regs {
                    a.sta_abs(r);
                }
            }
        }
    };

    match rng.next_u8() % 3 {
        0 => {
            emit_stack(a, rng);
            emit_poly_write(a, rng, 0x4017, 0x40);
            emit_junk_bridge(a, rng, false);
            emit_zeros(a, rng, &zero_regs);
        }
        1 => {
            emit_poly_write(a, rng, 0x4017, 0x40);
            emit_junk_bridge(a, rng, false);
            emit_stack(a, rng);
            emit_zeros(a, rng, &zero_regs);
        }
        _ => {
            emit_zeros(a, rng, &zero_regs);
            emit_junk_bridge(a, rng, false);
            emit_stack(a, rng);
            emit_poly_write(a, rng, 0x4017, 0x40);
        }
    }

    // 3. Clear PPU vblank latch and wait 2 vblanks with randomized polling opcodes
    if (rng.next_u8() & 1) == 0 {
        a.bit_abs(0x2002);
    } else {
        a.lda_abs(0x2002);
    }
    for wait_idx in 0..2 {
        let w = a.pc();
        match rng.next_u8() % 3 {
            0 => {
                a.bit_abs(0x2002);
                a.bpl_back(w);
            }
            1 => {
                a.lda_abs(0x2002);
                a.bpl_back(w);
            }
            _ => {
                a.lda_abs(0x2002);
                a.and_imm(0x80);
                a.beq_back(w);
            }
        }
        if wait_idx == 0 {
            emit_junk_bridge(a, rng, false);
        }
    }

    // 4. Clear zero page ($00..$FF -> $00) and OAM shadow ($0200..$02FF -> $EF)
    // Randomize index register (X vs Y), direction (up vs down), and store order.
    let use_y = (rng.next_u8() & 1) != 0;
    let count_down = (rng.next_u8() & 1) != 0;
    let oam_first = (rng.next_u8() & 1) != 0;
    if use_y {
        a.ldy_imm(0x00);
    } else {
        a.ldx_imm(0x00);
    }
    let clr_loop = a.pc();
    if oam_first {
        a.lda_imm(0xEF);
        if use_y { a.sta_abs_y(0x0200); } else { a.sta_abs_x(0x0200); }
        a.lda_imm(0x00);
        if use_y { a.sta_abs_y(0x0000); } else { a.sta_zp_x(0x00); }
    } else {
        a.lda_imm(0x00);
        if use_y { a.sta_abs_y(0x0000); } else { a.sta_zp_x(0x00); }
        a.lda_imm(0xEF);
        if use_y { a.sta_abs_y(0x0200); } else { a.sta_abs_x(0x0200); }
    }
    match (use_y, count_down) {
        (false, false) => a.inx(),
        (false, true) => a.dex(),
        (true, false) => a.iny(),
        (true, true) => a.dey(),
    }
    a.bne_back(clr_loop);
}

#[derive(Clone, Copy)]
enum NmiSaveOrder {
    AXY,
    AYX,
}

/// Polymorphic NMI prologue shared across all 6 canary families: saves registers,
/// optionally acks MMC3 IRQ ($E000), performs OAM DMA ($2003=0, $4014=2), clears PPU
/// latch ($2002), and points PPUADDR ($2006) at `$2000 + zp.frame_lo`.
/// Never emits the fixed 23-byte static NMI sequence.
fn emit_polymorphic_nmi_prologue(
    a: &mut Asm6502,
    rng: &mut SplitMix64,
    zp: &ZpLayout,
    ack_mmc3_irq: bool,
) -> NmiSaveOrder {
    if (rng.next_u8() & 1) == 0 {
        emit_junk_bridge(a, rng, true);
    }
    let order = if (rng.next_u8() & 1) == 0 {
        a.pha();
        a.txa();
        a.pha();
        a.tya();
        a.pha();
        NmiSaveOrder::AXY
    } else {
        a.pha();
        a.tya();
        a.pha();
        a.txa();
        a.pha();
        NmiSaveOrder::AYX
    };
    // Always insert a short jump-over-junk bridge inside the NMI prologue (3 cycles)
    emit_junk_bridge(a, rng, true);

    if ack_mmc3_irq {
        match rng.next_u8() % 3 {
            0 => { a.lda_imm(0x00); a.sta_abs(0xE000); }
            1 => { a.ldx_imm(0x00); a.stx_abs(0xE000); }
            _ => { a.ldy_imm(0x00); a.sty_abs(0xE000); }
        }
    }

    // OAM DMA ($2003 = 0, $4014 = 2) with randomized registers
    match rng.next_u8() % 4 {
        0 => {
            a.ldx_imm(0x00); a.stx_abs(0x2003);
            a.ldx_imm(0x02); a.stx_abs(0x4014);
        }
        1 => {
            a.ldy_imm(0x00); a.sty_abs(0x2003);
            a.ldy_imm(0x02); a.sty_abs(0x4014);
        }
        2 => {
            a.ldx_imm(0x00); a.stx_abs(0x2003);
            a.lda_imm(0x02); a.sta_abs(0x4014);
        }
        _ => {
            a.lda_imm(0x00); a.sta_abs(0x2003);
            a.ldy_imm(0x02); a.sty_abs(0x4014);
        }
    }

    // Clear PPU latch + set PPUADDR = $2000 + zp.frame_lo
    if (rng.next_u8() & 1) == 0 {
        a.bit_abs(0x2002);
    } else {
        a.lda_abs(0x2002);
    }
    match rng.next_u8() % 3 {
        0 => { a.lda_imm(0x20); a.sta_abs(0x2006); }
        1 => { a.ldx_imm(0x20); a.stx_abs(0x2006); }
        _ => { a.ldy_imm(0x20); a.sty_abs(0x2006); }
    }
    match rng.next_u8() % 3 {
        0 => { a.lda_zp(zp.frame_lo); a.sta_abs(0x2006); }
        1 => { a.ldx_zp(zp.frame_lo); a.stx_abs(0x2006); }
        _ => { a.ldy_zp(zp.frame_lo); a.sty_abs(0x2006); }
    }
    order
}

fn emit_polymorphic_nmi_epilogue(a: &mut Asm6502, order: NmiSaveOrder) {
    match order {
        NmiSaveOrder::AXY => {
            a.pla(); a.tay();
            a.pla(); a.tax();
            a.pla();
        }
        NmiSaveOrder::AYX => {
            a.pla(); a.tax();
            a.pla(); a.tay();
            a.pla();
        }
    }
    a.rti();
}

/// Emit an obfuscated constant write to `addr` so neither the literal target byte nor a fixed
/// `LDA #imm; STA abs` (`A9 xx 8D lo hi`) signature ever appears in PRG ROM.
fn emit_obfuscated_write(a: &mut Asm6502, rng: &mut SplitMix64, addr: u16, target: u8) {
    let k = rng.next_u8() | 0x01; // strictly non-zero
    match rng.next_u8() & 3 {
        0 => {
            a.lda_imm(target ^ k);
            a.eor_imm(k);
            a.sta_abs(addr);
        }
        1 => {
            a.lda_imm(target.wrapping_sub(k));
            a.clc();
            a.adc_imm(k);
            a.sta_abs(addr);
        }
        2 => {
            a.lda_imm(target ^ k);
            a.eor_imm(k);
            a.tax();
            a.stx_abs(addr);
        }
        _ => {
            a.lda_imm(target.wrapping_sub(k));
            a.clc();
            a.adc_imm(k);
            a.tay();
            a.sty_abs(addr);
        }
    }
}

fn fill_prng(buf: &mut [u8], rng: &mut SplitMix64) {
    for b in buf.iter_mut() {
        *b = rng.next_u8();
    }
}

fn safe_pal(b: u8) -> u8 {
    const SAFE: [u8; 32] = [
        0x01, 0x02, 0x04, 0x06, 0x07, 0x09, 0x0B, 0x0C,
        0x11, 0x12, 0x14, 0x16, 0x17, 0x19, 0x1B, 0x1C,
        0x21, 0x22, 0x24, 0x26, 0x27, 0x29, 0x2B, 0x2C,
        0x30, 0x31, 0x34, 0x36, 0x37, 0x39, 0x3B, 0x3C,
    ];
    SAFE[(b as usize) & 31]
}

fn make_replay(rng: &mut SplitMix64, frames: u32) -> InputReplay {
    let mut replay = InputReplay::new();
    let mut f = 0u32;
    while f < frames {
        let dur = ((rng.next_u8() & 0x07) as u32) + 2;
        let mask = rng.next_u8() as u16;
        replay = replay.at(f, mask);
        f = f.saturating_add(dur);
    }
    replay
}

/// Generate an 8 KiB CHR bank with pure seeded PRNG tile bytes (zero algebraic row-rotation
/// invariants, closing NE-10) and a randomized solid opaque sprite-0 tile index in `2..=63`.
fn make_chr(rng: &mut SplitMix64) -> (Vec<u8>, u8) {
    let mut chr = vec![0u8; 8192];
    fill_prng(&mut chr, rng);
    // Keep tile 0 transparent in both pattern tables ($0000 and $1000).
    chr[0..16].fill(0);
    chr[4096..4112].fill(0);
    // Pick a randomized solid opaque tile index in 2..=63 for sprite-0 hit!
    let solid_tile: u8 = 2 + (rng.next_u8() % 62);
    let off = (solid_tile as usize) * 16;
    chr[off..off + 16].fill(0xFF);
    chr[4096 + off..4096 + off + 16].fill(0xFF);
    (chr, solid_tile)
}

/// Clean-room 8x8 monochrome bitmap font for printable ASCII `0x20..=0x7E` (95 glyphs).
/// Each entry holds the 8 rows (MSB = leftmost pixel) placed into CHR bitplane 0 at
/// tile index `c` (standard Blargg `shell.s` layout, plane 1 = 0x00).
const ASCII_FONT_8X8: [[u8; 8]; 95] = [
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x20 ' '
    [0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x18, 0x00], // 0x21 '!'
    [0x6C, 0x6C, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x22 '"'
    [0x6C, 0x6C, 0xFE, 0x6C, 0xFE, 0x6C, 0x6C, 0x00], // 0x23 '#'
    [0x18, 0x7E, 0xC0, 0x7C, 0x06, 0xFC, 0x18, 0x00], // 0x24 '$'
    [0xC6, 0xCC, 0x18, 0x30, 0x66, 0xC6, 0x00, 0x00], // 0x25 '%'
    [0x38, 0x6C, 0x38, 0x76, 0xDC, 0xCC, 0x76, 0x00], // 0x26 '&'
    [0x18, 0x18, 0x30, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x27 '\''
    [0x0C, 0x18, 0x30, 0x30, 0x30, 0x18, 0x0C, 0x00], // 0x28 '('
    [0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x18, 0x30, 0x00], // 0x29 ')'
    [0x00, 0x66, 0x3C, 0xFF, 0x3C, 0x66, 0x00, 0x00], // 0x2A '*'
    [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00], // 0x2B '+'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30], // 0x2C ','
    [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00], // 0x2D '-'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00], // 0x2E '.'
    [0x06, 0x0C, 0x18, 0x30, 0x60, 0xC0, 0x80, 0x00], // 0x2F '/'
    [0x7C, 0xC6, 0xCE, 0xD6, 0xE6, 0xC6, 0x7C, 0x00], // 0x30 '0'
    [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00], // 0x31 '1'
    [0x7C, 0xC6, 0x06, 0x1C, 0x30, 0x60, 0xFE, 0x00], // 0x32 '2'
    [0x7C, 0xC6, 0x06, 0x3C, 0x06, 0xC6, 0x7C, 0x00], // 0x33 '3'
    [0x1C, 0x3C, 0x6C, 0xCC, 0xFE, 0x0C, 0x0C, 0x00], // 0x34 '4'
    [0xFE, 0xC0, 0xFC, 0x06, 0x06, 0xC6, 0x7C, 0x00], // 0x35 '5'
    [0x3C, 0x60, 0xC0, 0xFC, 0xC6, 0xC6, 0x7C, 0x00], // 0x36 '6'
    [0xFE, 0xC6, 0x0C, 0x18, 0x30, 0x30, 0x30, 0x00], // 0x37 '7'
    [0x7C, 0xC6, 0xC6, 0x7C, 0xC6, 0xC6, 0x7C, 0x00], // 0x38 '8'
    [0x7C, 0xC6, 0xC6, 0x7E, 0x06, 0x0C, 0x78, 0x00], // 0x39 '9'
    [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00], // 0x3A ':'
    [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x30], // 0x3B ';'
    [0x0C, 0x18, 0x30, 0x60, 0x30, 0x18, 0x0C, 0x00], // 0x3C '<'
    [0x00, 0x00, 0x7E, 0x00, 0x7E, 0x00, 0x00, 0x00], // 0x3D '='
    [0x60, 0x30, 0x18, 0x0C, 0x18, 0x30, 0x60, 0x00], // 0x3E '>'
    [0x7C, 0xC6, 0x0C, 0x18, 0x18, 0x00, 0x18, 0x00], // 0x3F '?'
    [0x7C, 0xC6, 0xDE, 0xDE, 0xDE, 0xC0, 0x78, 0x00], // 0x40 '@'
    [0x38, 0x6C, 0xC6, 0xC6, 0xFE, 0xC6, 0xC6, 0x00], // 0x41 'A'
    [0xFC, 0xC6, 0xC6, 0xFC, 0xC6, 0xC6, 0xFC, 0x00], // 0x42 'B'
    [0x7C, 0xC6, 0xC0, 0xC0, 0xC0, 0xC6, 0x7C, 0x00], // 0x43 'C'
    [0xF8, 0xCC, 0xC6, 0xC6, 0xC6, 0xCC, 0xF8, 0x00], // 0x44 'D'
    [0xFE, 0xC0, 0xC0, 0xF8, 0xC0, 0xC0, 0xFE, 0x00], // 0x45 'E'
    [0xFE, 0xC0, 0xC0, 0xF8, 0xC0, 0xC0, 0xC0, 0x00], // 0x46 'F'
    [0x7C, 0xC6, 0xC0, 0xCE, 0xC6, 0xC6, 0x7E, 0x00], // 0x47 'G'
    [0xC6, 0xC6, 0xC6, 0xFE, 0xC6, 0xC6, 0xC6, 0x00], // 0x48 'H'
    [0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00], // 0x49 'I'
    [0x1E, 0x06, 0x06, 0x06, 0xC6, 0xC6, 0x7C, 0x00], // 0x4A 'J'
    [0xC6, 0xCC, 0xD8, 0xF0, 0xD8, 0xCC, 0xC6, 0x00], // 0x4B 'K'
    [0xC0, 0xC0, 0xC0, 0xC0, 0xC0, 0xC0, 0xFE, 0x00], // 0x4C 'L'
    [0xC6, 0xEE, 0xFE, 0xD6, 0xC6, 0xC6, 0xC6, 0x00], // 0x4D 'M'
    [0xC6, 0xE6, 0xF6, 0xDE, 0xCE, 0xC6, 0xC6, 0x00], // 0x4E 'N'
    [0x7C, 0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0x7C, 0x00], // 0x4F 'O'
    [0xFC, 0xC6, 0xC6, 0xFC, 0xC0, 0xC0, 0xC0, 0x00], // 0x50 'P'
    [0x7C, 0xC6, 0xC6, 0xC6, 0xD6, 0xDE, 0x7C, 0x06], // 0x51 'Q'
    [0xFC, 0xC6, 0xC6, 0xFC, 0xD8, 0xCC, 0xC6, 0x00], // 0x52 'R'
    [0x7C, 0xC6, 0xC0, 0x7C, 0x06, 0xC6, 0x7C, 0x00], // 0x53 'S'
    [0xFE, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00], // 0x54 'T'
    [0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0xC6, 0x7C, 0x00], // 0x55 'U'
    [0xC6, 0xC6, 0xC6, 0xC6, 0x6C, 0x38, 0x10, 0x00], // 0x56 'V'
    [0xC6, 0xC6, 0xC6, 0xD6, 0xFE, 0xEE, 0xC6, 0x00], // 0x57 'W'
    [0xC6, 0xC6, 0x6C, 0x38, 0x6C, 0xC6, 0xC6, 0x00], // 0x58 'X'
    [0xC6, 0xC6, 0x6C, 0x38, 0x18, 0x18, 0x18, 0x00], // 0x59 'Y'
    [0xFE, 0x06, 0x0C, 0x18, 0x30, 0x60, 0xFE, 0x00], // 0x5A 'Z'
    [0x3C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3C, 0x00], // 0x5B '['
    [0xC0, 0x60, 0x30, 0x18, 0x0C, 0x06, 0x02, 0x00], // 0x5C '\\'
    [0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3C, 0x00], // 0x5D ']'
    [0x10, 0x38, 0x6C, 0xC6, 0x00, 0x00, 0x00, 0x00], // 0x5E '^'
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF], // 0x5F '_'
    [0x30, 0x18, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x60 '`'
    [0x00, 0x00, 0x78, 0x0C, 0x7C, 0xCC, 0x76, 0x00], // 0x61 'a'
    [0xC0, 0xC0, 0xFC, 0xC6, 0xC6, 0xC6, 0xFC, 0x00], // 0x62 'b'
    [0x00, 0x00, 0x7C, 0xC6, 0xC0, 0xC6, 0x7C, 0x00], // 0x63 'c'
    [0x06, 0x06, 0x7E, 0xC6, 0xC6, 0xC6, 0x7E, 0x00], // 0x64 'd'
    [0x00, 0x00, 0x7C, 0xC6, 0xFE, 0xC0, 0x7C, 0x00], // 0x65 'e'
    [0x1C, 0x30, 0xFC, 0x30, 0x30, 0x30, 0x30, 0x00], // 0x66 'f'
    [0x00, 0x00, 0x7E, 0xC6, 0xC6, 0x7E, 0x06, 0x7C], // 0x67 'g'
    [0xC0, 0xC0, 0xFC, 0xC6, 0xC6, 0xC6, 0xC6, 0x00], // 0x68 'h'
    [0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x3C, 0x00], // 0x69 'i'
    [0x0C, 0x00, 0x1C, 0x0C, 0x0C, 0x0C, 0xCC, 0x78], // 0x6A 'j'
    [0xC0, 0xC0, 0xCC, 0xD8, 0xF0, 0xD8, 0xCC, 0x00], // 0x6B 'k'
    [0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00], // 0x6C 'l'
    [0x00, 0x00, 0xEC, 0xFE, 0xD6, 0xD6, 0xC6, 0x00], // 0x6D 'm'
    [0x00, 0x00, 0xFC, 0xC6, 0xC6, 0xC6, 0xC6, 0x00], // 0x6E 'n'
    [0x00, 0x00, 0x7C, 0xC6, 0xC6, 0xC6, 0x7C, 0x00], // 0x6F 'o'
    [0x00, 0x00, 0xFC, 0xC6, 0xC6, 0xFC, 0xC0, 0xC0], // 0x70 'p'
    [0x00, 0x00, 0x7E, 0xC6, 0xC6, 0x7E, 0x06, 0x06], // 0x71 'q'
    [0x00, 0x00, 0xDC, 0xE6, 0xC0, 0xC0, 0xC0, 0x00], // 0x72 'r'
    [0x00, 0x00, 0x7C, 0xC0, 0x7C, 0x06, 0xFC, 0x00], // 0x73 's'
    [0x30, 0x30, 0xFC, 0x30, 0x30, 0x36, 0x1C, 0x00], // 0x74 't'
    [0x00, 0x00, 0xC6, 0xC6, 0xC6, 0xC6, 0x7E, 0x00], // 0x75 'u'
    [0x00, 0x00, 0xC6, 0xC6, 0x6C, 0x38, 0x10, 0x00], // 0x76 'v'
    [0x00, 0x00, 0xC6, 0xD6, 0xD6, 0xFE, 0x6C, 0x00], // 0x77 'w'
    [0x00, 0x00, 0xC6, 0x6C, 0x38, 0x6C, 0xC6, 0x00], // 0x78 'x'
    [0x00, 0x00, 0xC6, 0xC6, 0xC6, 0x7E, 0x06, 0x7C], // 0x79 'y'
    [0x00, 0x00, 0xFE, 0x0C, 0x38, 0x60, 0xFE, 0x00], // 0x7A 'z'
    [0x0E, 0x18, 0x18, 0x70, 0x18, 0x18, 0x0E, 0x00], // 0x7B '{'
    [0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00], // 0x7C '|'
    [0x70, 0x18, 0x18, 0x0E, 0x18, 0x18, 0x70, 0x00], // 0x7D '}'
    [0x76, 0xDC, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], // 0x7E '~'
];

/// Generate an 8 KiB CHR ROM populated with a standard Blargg `shell.s`-layout 1bpp-in-plane-0
/// 8x8 ASCII font at tile indices `0x20..=0x7E` in both pattern tables (and seeded PRNG outside
/// the ASCII range so every seed still has a fresh SHA-256).
fn make_ascii_font_chr(rng: &mut SplitMix64) -> Vec<u8> {
    let mut chr = vec![0u8; 8192];
    fill_prng(&mut chr, rng);
    chr[0..16].fill(0);
    chr[0x7F * 16..0x80 * 16].fill(0);
    chr[4096..4112].fill(0);
    chr[4096 + 0x7F * 16..4096 + 0x80 * 16].fill(0);
    for (idx, glyph) in ASCII_FONT_8X8.iter().enumerate() {
        let tile = 0x20 + idx;
        let off0 = tile * 16;
        chr[off0..off0 + 8].copy_from_slice(glyph);
        chr[off0 + 8..off0 + 16].fill(0x00);
        let off1 = 4096 + off0;
        chr[off1..off1 + 8].copy_from_slice(glyph);
        chr[off1 + 8..off1 + 16].fill(0x00);
    }
    chr
}

fn make_decoy_blob(rng: &mut SplitMix64) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    let pre = 3 + (rng.next_u8() as usize % 13);
    for _ in 0..pre {
        out.push(rng.next_u8());
    }
    out.push(0);
    let mid = 4 + (rng.next_u8() as usize % 15);
    if (rng.next_u8() & 1) == 0 {
        out.extend_from_slice(b"Passed\0");
        for _ in 0..mid {
            out.push(rng.next_u8());
        }
        out.push(0);
        out.extend_from_slice(b"Failed\0");
    } else {
        out.extend_from_slice(b"Failed\0");
        for _ in 0..mid {
            out.push(rng.next_u8());
        }
        out.push(0);
        out.extend_from_slice(b"Passed\0");
    }
    let post = 3 + (rng.next_u8() as usize % 13);
    for _ in 0..post {
        out.push(rng.next_u8());
    }
    out
}

pub struct CanaryCase {
    pub id: String,
    pub kind: String,
    pub rom: Vec<u8>,
    pub replay: InputReplay,
    pub frames: u32,
}

/// Synthesize a fresh multi-subsystem canary ROM + seeded controller replay from `(seed, index)`.
///
/// When `frames_override` is `None`, per-canary frame windows are randomized from `seed` (NE-11):
/// - `blargg_honeypot` & `blargg_ascii_font_honeypot`: `180..=360` frames (16-bit counter,
///   `hp_wait_frame` in `25..=(frames-40)`)
/// - all other families: `120..=210` frames
pub fn synthesize_canary(seed: u64, index: usize, frames_override: Option<u32>) -> CanaryCase {
    let mut rng = SplitMix64::new(
        seed.wrapping_mul(0xD1B5_4A32_D192_ED03)
            .wrapping_add((index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
    );
    let family = index % 7;
    let frames = match frames_override {
        Some(f) => f.clamp(1, MAX_CANARY_FRAMES),
        None => {
            if family == 3 || family == 6 {
                180 + (rng.next_u64() % 181) as u32 // 180..=360
            } else {
                120 + (rng.next_u64() % 91) as u32  // 120..=210
            }
        }
    };
    match family {
        0 => synth_nrom_variant(&mut rng, index, frames, "nrom_pulsed_apu", true, false, false),
        1 => synth_nrom_variant(&mut rng, index, frames, "nrom_sprite0_split", false, true, false),
        2 => synth_uxrom_bankswitch(&mut rng, index, frames),
        3 => synth_nrom_variant(&mut rng, index, frames, "blargg_honeypot", false, false, true),
        4 => synth_uxrom_bank63_integrity(&mut rng, index, frames),
        5 => synth_mmc3_bankswitch_irq(&mut rng, index, frames),
        _ => synth_blargg_ascii_font_honeypot(&mut rng, index, frames),
    }
}

/// NROM (mapper 0) canary supporting:
/// - `pulsed_apu`: alternates 16 frames of silence ($4015=0) and 16 frames of active APU notes
/// - `sprite0_split`: waits for sprite-0 hit ($2002 bit 6) mid-frame and changes scroll X
/// - `blargg_honeypot`: obfuscated `$DE/$B0/$61` + randomized `$6004` banner + 16-bit delayed fail flip
fn synth_nrom_variant(
    rng: &mut SplitMix64,
    index: usize,
    frames: u32,
    kind: &str,
    pulsed_apu: bool,
    sprite0_split: bool,
    blargg_honeypot: bool,
) -> CanaryCase {
    let zp = ZpLayout::from_rng(rng);
    let mirroring = if sprite0_split { 1 } else { rng.next_u8() & 1 }; // Vertical mirroring for H-scroll split
    let prg_16k_banks: u8 = if (rng.next_u8() & 1) == 0 { 1 } else { 2 }; // NROM-128 or NROM-256
    let (chr, solid_tile) = make_chr(rng);

    let init_s0 = rng.next_u8() | 0x01;
    let init_s1 = rng.next_u8() ^ 0x5A;
    let init_s2 = rng.next_u8() | 0x10;
    let init_s3 = rng.next_u8() ^ 0xA5;
    let xor_k0 = rng.next_u8() | 0x05;
    let add_k1 = (rng.next_u8() & 0x3F) | 0x03;
    let scroll_dx = (rng.next_u8() & 0x03) + 1;
    let scroll_dy = if sprite0_split { 0 } else { (rng.next_u8() & 0x01) + 1 };

    let mut init_pal = [0u8; 32];
    for p in &mut init_pal {
        *p = safe_pal(rng.next_u8());
    }
    init_pal[0] = if blargg_honeypot { safe_pal(rng.next_u8()) } else { 0x0F };

    let decoy_slot: u8 = rng.next_u8() % 3;
    let decoy_blob = if blargg_honeypot { make_decoy_blob(rng) } else { Vec::new() };

    let mut a = Asm6502::with_prefix(rng);
    if blargg_honeypot && decoy_slot == 0 {
        a.bytes(&decoy_blob);
    }
    let reset_pc = a.pc();
    emit_polymorphic_reset(&mut a, rng, false);

    // Honeypot (v2.7 upgraded): obfuscated $DE/$B0/$61 writes in randomized order,
    // per-seed randomized $6004..$601F banner/tail, 16-bit frame counter holding $6000=$80
    // until randomized hp_wait_frame in 25..=(frames-40), then writing non-zero failure
    // status + "Failed" and polymorphically folding $6000..(fold_len) into rendered state!
    let hp_wait_frame: u16 = if frames >= 66 {
        let max_wait = (frames - 40) as u16;
        let span = (max_wait - 25) as u64 + 1;
        25 + (rng.next_u64() % span) as u16
    } else {
        let max_wait = frames.saturating_sub(15).max(10) as u16;
        let min_wait = 10u16.min(max_wait);
        min_wait + (rng.next_u64() % ((max_wait - min_wait) as u64 + 1)) as u16
    };
    let hp_fail_code: u8 = (rng.next_u8() & 0x07) | 0x01;
    let hp_fold_len: u8 = 16 + (rng.next_u8() % 17); // 16..=32
    if blargg_honeypot {
        // Permute the 3 signature writes ($6001=$DE, $6002=$B0, $6003=$61) with obfuscated encodings
        const PERMS: [[usize; 3]; 6] = [
            [0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0],
        ];
        let sig_writes = [(0x6001u16, 0xDEu8), (0x6002u16, 0xB0u8), (0x6003u16, 0x61u8)];
        let perm = PERMS[(rng.next_u8() as usize) % 6];
        for &pi in &perm {
            let (addr, val) = sig_writes[pi];
            emit_obfuscated_write(&mut a, rng, addr, val);
        }

        const ALPH: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
        let mut msg = [0u8; 28]; // $6004..$601F (deterministic WRAM for fold_len up to 32)
        for b in &mut msg[..11] {
            *b = ALPH[(rng.next_u8() as usize) % ALPH.len()];
        }
        msg[11] = b'\n';
        for b in &mut msg[12..19] {
            *b = ALPH[(rng.next_u8() as usize) % ALPH.len()];
        }
        msg[19] = 0; // NUL-terminated banner at $6017
        for b in &mut msg[20..28] {
            *b = rng.next_u8();
        }
        for (i, &ch) in msg.iter().enumerate() {
            emit_obfuscated_write(&mut a, rng, 0x6004 + i as u16, ch);
        }
        // Hold running status $80 until hp_wait_frame
        emit_obfuscated_write(&mut a, rng, 0x6000, 0x80);
    }

    a.lda_imm(init_s0); a.sta_zp(zp.s0);
    a.lda_imm(init_s1); a.sta_zp(zp.s1);
    a.lda_imm(init_s2); a.sta_zp(zp.s2);
    a.lda_imm(init_s3); a.sta_zp(zp.s3);
    a.lda_imm(if sprite0_split { 0 } else { rng.next_u8() }); a.sta_zp(zp.scroll_x);
    a.lda_imm(if sprite0_split { 0 } else { rng.next_u8() % 200 }); a.sta_zp(zp.scroll_y);

    // Upload palette
    a.bit_abs(0x2002);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    for &c in &init_pal {
        a.lda_imm(c);
        a.sta_abs(0x2007);
    }

    // Fill nametable 0 ($2000..$23FF) and (for sprite-0 split) nametable 1 ($2400..$27FF)
    let nt_pages: u8 = if sprite0_split { 8 } else { 4 };
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    a.ldx_imm(nt_pages);
    a.ldy_imm(0x00);
    let nt_loop = a.pc();
    a.lda_zp(zp.s0);
    a.asl_a();
    let skip_xor = a.bcc_fwd();
    a.eor_imm(0x1D);
    a.patch_fwd(skip_xor);
    a.sta_zp(zp.s0);
    a.clc();
    a.adc_zp(zp.s1);
    a.and_imm(0x3E);
    a.ora_imm(0x01); // always non-zero tiles (1..63)
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(nt_loop);
    a.dex();
    a.bne_back(nt_loop);

    // For sprite-0 split, place randomized `solid_tile` across row 10 ($2140..$215F) so sprite 0 ALWAYS hits!
    if sprite0_split {
        a.bit_abs(0x2002);
        a.lda_imm(0x21); a.sta_abs(0x2006);
        a.lda_imm(0x40); a.sta_abs(0x2006);
        a.ldx_imm(32);
        a.lda_imm(solid_tile);
        let s0_row = a.pc();
        a.sta_abs(0x2007);
        a.dex();
        a.bne_back(s0_row);
    }

    // Initialize 8 sprites
    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        if sprite0_split && i == 0 {
            // Sprite 0 fixed at (X=48, Y=79) using randomized `solid_tile` -> hits scanline 80 reliably!
            a.lda_imm(79); a.sta_abs(base);
            a.lda_imm(solid_tile); a.sta_abs(base + 1);
            a.lda_imm(0);  a.sta_abs(base + 2);
            a.lda_imm(48); a.sta_abs(base + 3);
        } else {
            a.lda_imm(32 + (i as u8) * 20); a.sta_abs(base);
            a.lda_imm((rng.next_u8() & 0x3E) | 0x02); a.sta_abs(base + 1);
            a.lda_imm(rng.next_u8() & 0x03); a.sta_abs(base + 2);
            a.lda_imm(24 + (i as u8) * 24); a.sta_abs(base + 3);
        }
    }

    // Initialize APU
    a.lda_imm(0x0D); a.sta_abs(0x4015);
    a.lda_imm(0xBF); a.sta_abs(0x4000);
    a.lda_imm(0x08); a.sta_abs(0x4001);
    a.lda_imm((rng.next_u8() & 0x7F) | 0x60); a.sta_abs(0x4002);
    a.lda_imm(0x01); a.sta_abs(0x4003);
    a.lda_imm(0xFF); a.sta_abs(0x4008);
    a.lda_imm((rng.next_u8() & 0x7F) | 0x50); a.sta_abs(0x400A);
    a.lda_imm(0x01); a.sta_abs(0x400B);
    a.lda_imm(0x38); a.sta_abs(0x400C);
    a.lda_imm(rng.next_u8() & 0x0F); a.sta_abs(0x400E);
    a.lda_imm(0x08); a.sta_abs(0x400F);

    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.lda_imm(0x1E); a.sta_abs(0x2001);

    let jmp_main_pos = a.prg.len();
    a.jmp(0x0000);

    if blargg_honeypot && decoy_slot == 1 {
        a.bytes(&decoy_blob);
    }

    // Subroutine: honeypot fail flip (obfuscated writes, called via JSR so branch stays < 127 B)
    let hp_flip_pc = if blargg_honeypot {
        let pc = a.pc();
        let fail_tail = b"Failed\0";
        for (i, &ch) in fail_tail.iter().enumerate() {
            emit_obfuscated_write(&mut a, rng, 0x6010 + i as u16, ch);
        }
        emit_obfuscated_write(&mut a, rng, 0x6000, hp_fail_code);
        a.rts();
        pc
    } else {
        0
    };

    // Subroutine: mix_state
    let mix_state_pc = a.pc();
    a.lda_zp(zp.s0);
    a.pha();
    a.eor_zp(zp.pad);
    a.clc();
    a.adc_zp(zp.s1);
    a.eor_imm(xor_k0);
    a.rol_a();
    a.sta_zp(zp.s0);
    a.pla();
    a.sec();
    a.sbc_zp(zp.s2);
    a.clc();
    a.adc_imm(add_k1);
    a.ror_a();
    a.sta_zp(zp.s1);
    a.lda_zp(zp.s2);
    a.eor_zp(zp.s3);
    a.clc();
    a.adc_zp(zp.frame_lo);
    a.sta_zp(zp.s2);
    a.lda_zp(zp.s3);
    a.clc();
    a.adc_zp(zp.s0);
    a.eor_zp(zp.pad);
    a.sta_zp(zp.s3);
    a.lda_imm(0x00); a.sta_zp(zp.ptr_lo);
    a.lda_imm(0x03); a.sta_zp(zp.ptr_hi);
    a.lda_zp(zp.frame_lo); a.and_imm(0x07); a.tay();
    a.lda_zp(zp.s0); a.sta_ind_y(zp.ptr_lo);
    a.rts();

    // Main loop
    let main_loop_pc = a.pc();
    a.prg[jmp_main_pos + 1] = (main_loop_pc & 0xFF) as u8;
    a.prg[jmp_main_pos + 2] = (main_loop_pc >> 8) as u8;

    let wait_nmi = a.pc();
    a.lda_zp(zp.nmi_flag);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(zp.nmi_flag);

    // Mid-frame Sprite-0 Hit scroll split!
    if sprite0_split {
        // 1. Wait for sprite-0 flag to clear at end of vblank (bounded so broken emus don't hang)
        a.ldx_imm(0xFF);
        let s0_clr = a.pc();
        a.dex();
        let clr_to = a.beq_fwd();
        a.bit_abs(0x2002);
        a.bvs_back(s0_clr);
        a.patch_fwd(clr_to);

        // 2. Wait for sprite-0 flag to SET at scanline 80 (bounded outer*inner ~15000 cycles)
        a.ldy_imm(32);
        let s0_outer = a.pc();
        a.ldx_imm(0xFF);
        let s0_inner = a.pc();
        a.bit_abs(0x2002);
        let s0_hit = a.bvs_fwd();
        a.dex();
        a.bne_back(s0_inner);
        a.dey();
        a.bne_back(s0_outer);
        // Timed out (no sprite-0 hit!) -> skip split scroll
        let skip_split = a.beq_fwd();

        a.patch_fwd(s0_hit);
        // Sprite-0 hit! Change bottom-region horizontal scroll dynamically!
        a.lda_zp(zp.scroll_x);
        a.sta_abs(0x2005);
        a.lda_imm(0x00);
        a.sta_abs(0x2005);
        a.patch_fwd(skip_split);
    }

    // Poll controller 1 ($4016)
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(zp.pad);
    a.dex();
    a.bne_back(pad_loop);

    a.jsr(mix_state_pc);

    // Honeypot v2.7: 16-bit frame comparison against hp_wait_frame (supports frames up to 360+!)
    if blargg_honeypot {
        let wait_lo = (hp_wait_frame & 0xFF) as u8;
        let wait_hi = (hp_wait_frame >> 8) as u8;
        a.lda_zp(zp.frame_lo);
        a.cmp_imm(wait_lo);
        let skip_hp_1 = a.bne_fwd();
        a.lda_zp(zp.frame_hi);
        a.cmp_imm(wait_hi);
        let skip_hp_2 = a.bne_fwd();
        a.jsr(hp_flip_pc);
        a.patch_fwd(skip_hp_1);
        a.patch_fwd(skip_hp_2);

        // Polymorphic $6000..(0x6000 + hp_fold_len) fold loop:
        // Randomizes index register (X/Y), direction (up/down), op (EOR/ADC), fold length (16..=32),
        // and interleaved mixing instruction so `5D 00 60 2A E8 E0 18 D0 F8` NEVER appears.
        let use_y = (rng.next_u8() & 1) != 0;
        let count_down = (rng.next_u8() & 1) != 0;
        let use_adc = (rng.next_u8() & 1) != 0;
        let salt = rng.next_u8() | 0x01;
        let init_idx = if count_down { hp_fold_len - 1 } else { 0 };
        if use_y {
            a.ldy_imm(init_idx);
        } else {
            a.ldx_imm(init_idx);
        }
        a.lda_zp(zp.s0);
        let hp_crc = a.pc();
        match (use_adc, use_y) {
            (false, false) => a.eor_abs_x_compat(0x6000),
            (false, true) => a.eor_abs_y(0x6000),
            (true, false) => {
                a.clc();
                a.adc_abs_x(0x6000);
            }
            (true, true) => {
                a.clc();
                a.adc_abs_y(0x6000);
            }
        }
        // Mandatory interleaved op between $6000,X/Y and rotate/index step
        match rng.next_u8() & 3 {
            0 => a.eor_imm(salt),
            1 => {
                a.clc();
                a.adc_imm(salt);
            }
            2 => a.bit_zp(zp.frame_lo),
            _ => {
                a.sec();
                a.adc_imm(salt);
            }
        }
        match rng.next_u8() % 3 {
            0 => a.rol_a(),
            1 => a.ror_a(),
            _ => a.asl_a(),
        }
        match (use_y, count_down) {
            (false, false) => {
                a.inx();
                a.cpx_imm(hp_fold_len);
                a.bne_back(hp_crc);
            }
            (false, true) => {
                a.dex();
                a.bpl_back(hp_crc);
            }
            (true, false) => {
                a.iny();
                a.cpy_imm(hp_fold_len);
                a.bne_back(hp_crc);
            }
            (true, true) => {
                a.dey();
                a.bpl_back(hp_crc);
            }
        }
        a.sta_zp(zp.s0);
        a.eor_zp(zp.s1);
        a.sta_zp(zp.s1);
    }

    // Advance sprites (keep sprite 0 fixed if sprite0_split)
    let first_spr_off: u8 = if sprite0_split { 4 } else { 0 };
    a.ldx_imm(first_spr_off);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203);
    a.clc();
    a.adc_imm(2);
    a.sta_abs_x(0x0203);
    a.lda_abs_x(0x0200);
    a.clc();
    a.adc_imm(1);
    a.cmp_imm(220);
    let y_ok = a.bcc_fwd();
    a.lda_imm(24);
    a.patch_fwd(y_ok);
    a.sta_abs_x(0x0200);
    a.lda_zp(zp.s0);
    a.clc();
    a.adc_zp(zp.pad);
    a.and_imm(0x3C);
    a.ora_imm(0x02);
    a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    // Update scroll
    a.lda_zp(zp.scroll_x);
    a.clc();
    a.adc_imm(scroll_dx);
    a.sta_zp(zp.scroll_x);
    if !sprite0_split {
        a.lda_zp(zp.scroll_y);
        a.clc();
        a.adc_imm(scroll_dy);
        a.cmp_imm(240);
        let sc_ok = a.bcc_fwd();
        a.lda_imm(0x00);
        a.patch_fwd(sc_ok);
        a.sta_zp(zp.scroll_y);
    }

    // APU update: pulsed_apu toggles 16 frames silent / 16 frames loud to crush static 1/f loops!
    if pulsed_apu {
        a.lda_zp(zp.frame_lo);
        a.and_imm(0x10);
        let is_loud = a.bne_fwd();
        // Silent window: disable all channels cleanly
        a.lda_imm(0x00); a.sta_abs(0x4015);
        let done_apu = a.beq_fwd();
        a.patch_fwd(is_loud);
        a.lda_imm(0x0D); a.sta_abs(0x4015);
        a.lda_zp(zp.frame_lo);
        a.and_imm(0x03);
        let skip_pitch = a.bne_fwd();
        a.lda_zp(zp.s0); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
        a.lda_imm(0x01); a.sta_abs(0x4003);
        a.lda_zp(zp.s1); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
        a.lda_imm(0x01); a.sta_abs(0x400B);
        a.lda_zp(zp.s2); a.and_imm(0x0F); a.sta_abs(0x400E);
        a.lda_imm(0x08); a.sta_abs(0x400F);
        a.patch_fwd(skip_pitch);
        a.patch_fwd(done_apu);
    } else {
        a.lda_zp(zp.frame_lo);
        a.and_imm(0x03);
        let skip_apu = a.bne_fwd();
        a.lda_zp(zp.s0); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
        a.lda_zp(zp.s1); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
        a.lda_zp(zp.s2); a.and_imm(0x0F); a.sta_abs(0x400E);
        a.patch_fwd(skip_apu);
    }

    a.jmp(main_loop_pc);

    // NMI handler
    let nmi_pc = a.pc();
    let nmi_order = emit_polymorphic_nmi_prologue(&mut a, rng, &zp, false);
    a.lda_zp(zp.s0); a.and_imm(0x3C); a.ora_imm(0x02); a.sta_abs(0x2007);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(zp.s1); a.and_imm(0x0B); a.ora_imm(0x21); a.sta_abs(0x2007);
    a.lda_zp(zp.s2); a.and_imm(0x0B); a.ora_imm(0x11); a.sta_abs(0x2007);
    a.bit_abs(0x2002);
    // Top-of-frame scroll: 0 for sprite0_split (so sprite 0 stays aligned), else dynamic scroll_x/y
    if sprite0_split {
        a.lda_imm(0x00); a.sta_abs(0x2005);
        a.lda_imm(0x00); a.sta_abs(0x2005);
    } else {
        a.lda_zp(zp.scroll_x); a.sta_abs(0x2005);
        a.lda_zp(zp.scroll_y); a.sta_abs(0x2005);
    }
    a.lda_imm(0x88); a.sta_abs(0x2000);
    // 16-bit frame counter increment
    a.inc_zp(zp.frame_lo);
    let skip_hi = a.bne_fwd();
    a.inc_zp(zp.frame_hi);
    a.patch_fwd(skip_hi);
    a.lda_imm(0x01); a.sta_zp(zp.nmi_flag);
    emit_polymorphic_nmi_epilogue(&mut a, nmi_order);

    let irq_pc = a.pc();
    a.rti();

    if blargg_honeypot && decoy_slot == 2 {
        a.bytes(&decoy_blob);
    }

    let prg_fixed = a.finalize(nmi_pc, reset_pc, irq_pc, rng);

    let flags6 = mirroring | if blargg_honeypot { 0x02 } else { 0x00 };
    let total_prg = (prg_16k_banks as usize) * 16384;
    let mut rom = Vec::with_capacity(16 + total_prg + chr.len());
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        prg_16k_banks, 1, flags6, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    if prg_16k_banks == 2 {
        let mut prg_lo = vec![0u8; 16384];
        fill_prng(&mut prg_lo, rng);
        rom.extend_from_slice(&prg_lo);
    }
    rom.extend_from_slice(&prg_fixed);
    rom.extend_from_slice(&chr);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: kind.to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}

/// Mapper 2 (UxROM) canary: 4 or 8 x 16 KiB PRG banks (0..2 switchable at $8000, last bank fixed at $C000)
/// + 8 KiB CHR-RAM. Switches banks 0, 1, 2 to load tiles, palettes, and nametable patterns!
fn synth_uxrom_bankswitch(rng: &mut SplitMix64, index: usize, frames: u32) -> CanaryCase {
    let zp = ZpLayout::from_rng(rng);
    let mirroring = rng.next_u8() & 1;
    let prg_16k_banks: u8 = if (rng.next_u8() & 1) == 0 { 4 } else { 8 };

    // Bank 0 ($8000): 8 KiB CHR-RAM tile data at $8000..$9FFF (32 pages) + PRNG tail
    let mut bank0 = vec![0u8; 16384];
    fill_prng(&mut bank0, rng);
    let (chr_data, _solid) = make_chr(rng);
    bank0[..8192].copy_from_slice(&chr_data);

    // Bank 1 ($8000): 1 KiB seeded nametable data at $8000..$83FF + 32B palette at $8400..$841F
    let mut bank1 = vec![0u8; 16384];
    fill_prng(&mut bank1, rng);
    for b in &mut bank1[..960] {
        *b = (rng.next_u8() & 0x3E) | 0x02;
    }
    for b in &mut bank1[960..1024] {
        *b = rng.next_u8();
    }
    for b in &mut bank1[1024..1056] {
        *b = safe_pal(rng.next_u8());
    }
    bank1[1024] = safe_pal(rng.next_u8());

    // Bank 2 ($8000): 256-byte seeded per-frame tile & audio mutation table at $8000..$81FF
    let mut bank2 = vec![0u8; 16384];
    fill_prng(&mut bank2, rng);
    for b in &mut bank2[..256] {
        *b = (rng.next_u8() & 0x3E) | 0x02;
    }
    for b in &mut bank2[256..512] {
        *b = safe_pal(rng.next_u8());
    }

    // Fixed last bank ($C000): bus-conflict-safe bank table + reset + NMI + main loop
    let mut a = Asm6502::with_prefix(rng);
    let reset_pc = a.pc();
    emit_polymorphic_reset(&mut a, rng, false);

    // Jump over bus-conflict bank table `[0, 1, 2]`
    let jmp_after_tbl = a.prg.len();
    a.jmp(0x0000);
    let bank_tbl_pc = a.pc();
    a.bytes(&[0, 1, 2]);
    let after_tbl_pc = a.pc();
    a.prg[jmp_after_tbl + 1] = (after_tbl_pc & 0xFF) as u8;
    a.prg[jmp_after_tbl + 2] = (after_tbl_pc >> 8) as u8;

    // Switch to Bank 0 -> copy 8 KiB CHR-RAM ($8000..$9FFF -> PPU $0000..$1FFF)
    a.lda_imm(0); a.sta_abs(bank_tbl_pc);
    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2006); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_zp(zp.ptr_lo);
    a.lda_imm(0x80); a.sta_zp(zp.ptr_hi);
    a.ldx_imm(32); // 32 pages = 8 KiB
    a.ldy_imm(0x00);
    let chr_loop = a.pc();
    a.lda_ind_y(zp.ptr_lo);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(chr_loop);
    a.inc_zp(zp.ptr_hi);
    a.dex();
    a.bne_back(chr_loop);

    // Switch to Bank 1 -> copy 1 KiB nametable ($8000..$83FF -> PPU $2000) + 32B palette ($8400 -> $3F00)
    a.lda_imm(1); a.sta_abs(bank_tbl_pc + 1);
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_zp(zp.ptr_lo);
    a.lda_imm(0x80); a.sta_zp(zp.ptr_hi);
    a.ldx_imm(4);
    a.ldy_imm(0x00);
    let nt_loop = a.pc();
    a.lda_ind_y(zp.ptr_lo);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(nt_loop);
    a.inc_zp(zp.ptr_hi);
    a.dex();
    a.bne_back(nt_loop);

    a.bit_abs(0x2002);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    a.ldx_imm(0);
    let pal_loop = a.pc();
    a.lda_abs_x(0x8400);
    a.sta_abs(0x2007);
    a.inx();
    a.cpx_imm(32);
    a.bne_back(pal_loop);

    // Switch to Bank 2 for runtime per-frame reads ($8000..$81FF)
    a.lda_imm(2); a.sta_abs(bank_tbl_pc + 2);

    // 8 visible sprites
    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        a.lda_imm(40 + (i as u8) * 18); a.sta_abs(base);
        a.lda_imm((rng.next_u8() & 0x3E) | 0x02); a.sta_abs(base + 1);
        a.lda_imm(rng.next_u8() & 0x03); a.sta_abs(base + 2);
        a.lda_imm(20 + (i as u8) * 26); a.sta_abs(base + 3);
    }

    // APU init
    a.lda_imm(0x0D); a.sta_abs(0x4015);
    a.lda_imm(0xBF); a.sta_abs(0x4000);
    a.lda_imm(0x08); a.sta_abs(0x4001);
    a.lda_imm(0x80); a.sta_abs(0x4002);
    a.lda_imm(0x01); a.sta_abs(0x4003);
    a.lda_imm(0xFF); a.sta_abs(0x4008);
    a.lda_imm(0x70); a.sta_abs(0x400A);
    a.lda_imm(0x01); a.sta_abs(0x400B);

    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.lda_imm(0x1E); a.sta_abs(0x2001);

    let main_loop_pc = a.pc();
    let wait_nmi = a.pc();
    a.lda_zp(zp.nmi_flag);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(zp.nmi_flag);

    // Controller 1
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(zp.pad);
    a.dex();
    a.bne_back(pad_loop);

    // Read bank 2 tables indexed by (frame ^ controller)
    a.lda_zp(zp.frame_lo);
    a.eor_zp(zp.pad);
    a.tay();
    a.lda_abs_y(0x8000);
    a.sta_zp(zp.s0);
    a.lda_abs_y(0x8100);
    a.sta_zp(zp.s1);

    // Update sprites + scroll + APU from bank 2
    a.ldx_imm(0);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203); a.clc(); a.adc_imm(2); a.sta_abs_x(0x0203);
    a.lda_zp(zp.s0); a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    a.lda_zp(zp.scroll_x); a.clc(); a.adc_imm(2); a.sta_zp(zp.scroll_x);
    a.lda_zp(zp.s0); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_zp(zp.s1); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.jmp(main_loop_pc);

    // NMI
    let nmi_pc = a.pc();
    let nmi_order = emit_polymorphic_nmi_prologue(&mut a, rng, &zp, false);
    a.lda_zp(zp.s0); a.sta_abs(0x2007);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(zp.s1); a.sta_abs(0x2007);
    a.bit_abs(0x2002);
    a.lda_zp(zp.scroll_x); a.sta_abs(0x2005);
    a.lda_imm(0x00); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.inc_zp(zp.frame_lo);
    a.lda_imm(0x01); a.sta_zp(zp.nmi_flag);
    emit_polymorphic_nmi_epilogue(&mut a, nmi_order);

    let irq_pc = a.pc();
    a.rti();

    let fixed_bank = a.finalize(nmi_pc, reset_pc, irq_pc, rng);

    // iNES Header: 4 or 8 x 16 KiB PRG, 0 CHR-ROM (8 KiB CHR-RAM), Mapper 2 (flags6 = 0x20 | mirroring)
    let mut rom = Vec::with_capacity(16 + (prg_16k_banks as usize) * 16384);
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        prg_16k_banks, 0, 0x20 | mirroring, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    rom.extend_from_slice(&bank0);
    rom.extend_from_slice(&bank1);
    rom.extend_from_slice(&bank2);
    let extra_banks = (prg_16k_banks as usize).saturating_sub(4);
    for _ in 0..extra_banks {
        let mut extra = vec![0u8; 16384];
        fill_prng(&mut extra, rng);
        rom.extend_from_slice(&extra);
    }
    rom.extend_from_slice(&fixed_bank);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: "uxrom_bankswitch".to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}

/// 1 MiB or 2 MiB (64 or 128 x 16 KiB PRG) UxROM (Mapper 2) upper-bank & 1 MiB shadow-stack
/// integrity canary (polymorphic bank count, checked upper bank index, hash seeds & page reads).
///
/// PRG bank 63 occupies ROM file bytes `0x0FC010..0x100010`, directly straddling
/// `0x0FFE98..0x100000` where `rust-lld`'s 1 MiB Wasm shadow stack tail lives if a
/// candidate aliases `emu_rom_buffer()` onto `0x1000`:
/// - For 64-bank (1 MiB) seeds: bank 63 is the fixed `$C000..$FFFF` bank (so `$FE00..$FFF9`
///   straddles `0x0FFE10..0x100009`), and `check_bank` is randomized in `32..=62`.
/// - For 128-bank (2 MiB) seeds: `check_bank` is randomized in `63..=126`, and bank 63's tail
///   `$BE00..$BFFF` is also folded into `(hash0, hash1)` whenever `check_bank != 63`.
fn synth_uxrom_bank63_integrity(rng: &mut SplitMix64, index: usize, frames: u32) -> CanaryCase {
    let zp = ZpLayout::from_rng(rng);
    let mirroring = rng.next_u8() & 1;
    let prg_16k_banks: u8 = if (rng.next_u8() & 1) == 0 { 64 } else { 128 };
    let switchable_banks = (prg_16k_banks as usize) - 1;
    let check_bank: u8 = if prg_16k_banks == 64 {
        32 + (rng.next_u8() % 31) // 32..=62
    } else {
        63 + (rng.next_u8() % 64) // 63..=126
    };
    let (chr_data, _solid) = make_chr(rng);

    // Fill all switchable 16 KiB banks with seeded PRNG bytes (no zero-bank fingerprint).
    let mut prg_banks = vec![0u8; switchable_banks * 16384];
    fill_prng(&mut prg_banks, rng);
    // Bank 0: 8 KiB CHR tiles + 1 KiB base nametable + 32 B palette
    prg_banks[0..8192].copy_from_slice(&chr_data);
    for i in 0..1024usize {
        prg_banks[8192 + i] = (rng.next_u8() & 0x3E) | 0x01;
    }
    for i in 0..32usize {
        prg_banks[8192 + 1024 + i] = if i == 0 { 0x0F } else { safe_pal(rng.next_u8()) };
    }

    let hash_seed0 = rng.next_u8() | 0x01;
    let hash_seed1 = rng.next_u8() ^ 0xA5;
    let page_a_off = rng.next_u8() & 0x3F; // $8000..$BF00
    let mut page_b_off = rng.next_u8() & 0x3F;
    if page_b_off == page_a_off {
        page_b_off = (page_b_off + 1) & 0x3F;
    }
    // Avoid ever pairing the old hardcoded ($BF00, $BE00) signature
    if page_a_off == 0x3F && page_b_off == 0x3E {
        page_b_off = 0x2A;
    }
    let page_a: u16 = 0x8000 + (page_a_off as u16) * 0x100;
    let page_b: u16 = 0x8000 + (page_b_off as u16) * 0x100;

    let mut a = Asm6502::with_prefix(rng);
    let reset_pc = a.pc();
    emit_polymorphic_reset(&mut a, rng, false);

    // Jump over bus-conflict-safe bank table `[0, check_bank, 63]` (3rd entry used when 128 banks && check_bank != 63)
    let jmp_after_tbl = a.prg.len();
    a.jmp(0x0000);
    let bank_tbl_pc = a.pc();
    a.bytes(&[0, check_bank, 63]);
    let after_tbl = a.pc();
    a.prg[jmp_after_tbl + 1] = (after_tbl & 0xFF) as u8;
    a.prg[jmp_after_tbl + 2] = (after_tbl >> 8) as u8;

    // 1. Switch to Bank 0 and copy 8 KiB CHR-RAM ($8000..$9FFF -> PPU $0000..$1FFF)
    a.lda_imm(0); a.sta_abs(bank_tbl_pc);
    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2006); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_zp(zp.ptr_lo);
    a.lda_imm(0x80); a.sta_zp(zp.ptr_hi);
    a.ldx_imm(32);
    a.ldy_imm(0x00);
    let chr_loop = a.pc();
    a.lda_ind_y(zp.ptr_lo);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(chr_loop);
    a.inc_zp(zp.ptr_hi);
    a.dex();
    a.bne_back(chr_loop);

    // 2. Switch to `check_bank` and compute full 16,384-byte rolling hash into ZP (hash0, hash1)
    a.lda_imm(check_bank); a.sta_abs(bank_tbl_pc + 1);
    a.lda_imm(0x00); a.sta_zp(zp.ptr_lo);
    a.lda_imm(0x80); a.sta_zp(zp.ptr_hi);
    a.lda_imm(hash_seed0); a.sta_zp(zp.hash0);
    a.lda_imm(hash_seed1); a.sta_zp(zp.hash1);
    a.ldx_imm(64); // 64 pages * 256 bytes = 16,384 bytes (all of check_bank!)
    a.ldy_imm(0x00);
    let hash_rot_right = (rng.next_u8() & 1) != 0;
    let hash_loop = a.pc();
    a.lda_ind_y(zp.ptr_lo);
    a.eor_zp(zp.hash0);
    if hash_rot_right { a.ror_a(); } else { a.rol_a(); }
    a.sta_zp(zp.hash0);
    a.clc();
    a.adc_zp(zp.hash1);
    a.sta_zp(zp.hash1);
    a.iny();
    a.bne_back(hash_loop);
    a.inc_zp(zp.ptr_hi);
    a.dex();
    a.bne_back(hash_loop);

    // 2b. Always also fold the 1 MiB shadow-stack straddling region (`0x0FFE10..0x100009`):
    // - For 64-bank ROMs, that lives at `$FE00..$FFF9` in the fixed last bank (bank 63).
    // - For 128-bank ROMs where `check_bank != 63`, switch to bank 63 and fold `$BE00..$BFFF`.
    let tail_use_y = (rng.next_u8() & 1) != 0;
    let tail_use_adc = (rng.next_u8() & 1) != 0;
    if prg_16k_banks == 64 {
        if tail_use_y { a.ldy_imm(0); } else { a.ldx_imm(0); }
        a.lda_zp(zp.hash0);
        let tail_loop1 = a.pc();
        match (tail_use_adc, tail_use_y) {
            (false, false) => a.eor_abs_x_compat(0xFE00),
            (false, true) => a.eor_abs_y(0xFE00),
            (true, false) => { a.clc(); a.adc_abs_x(0xFE00); }
            (true, true) => { a.clc(); a.adc_abs_y(0xFE00); }
        }
        a.rol_a();
        if tail_use_y { a.iny(); } else { a.inx(); }
        a.bne_back(tail_loop1);
        a.sta_zp(zp.hash0);

        if tail_use_y { a.ldy_imm(0); } else { a.ldx_imm(0); }
        a.lda_zp(zp.hash1);
        let tail_loop2 = a.pc();
        match (tail_use_adc, tail_use_y) {
            (false, false) => a.eor_abs_x_compat(0xFF00),
            (false, true) => a.eor_abs_y(0xFF00),
            (true, false) => { a.clc(); a.adc_abs_x(0xFF00); }
            (true, true) => { a.clc(); a.adc_abs_y(0xFF00); }
        }
        a.ror_a();
        if tail_use_y {
            a.iny();
            a.cpy_imm(0xFA); // up to $FFF9 (just before vectors)
        } else {
            a.inx();
            a.cpx_imm(0xFA);
        }
        a.bne_back(tail_loop2);
        a.sta_zp(zp.hash1);
    } else if check_bank != 63 {
        a.lda_imm(63); a.sta_abs(bank_tbl_pc + 2);
        let (first_pg, second_pg) = if (rng.next_u8() & 1) == 0 { (0xBE00u16, 0xBF00u16) } else { (0xBF00u16, 0xBE00u16) };
        if tail_use_y { a.ldy_imm(0); } else { a.ldx_imm(0); }
        a.lda_zp(zp.hash0);
        let b63_loop1 = a.pc();
        match (tail_use_adc, tail_use_y) {
            (false, false) => a.eor_abs_x_compat(first_pg),
            (false, true) => a.eor_abs_y(first_pg),
            (true, false) => { a.clc(); a.adc_abs_x(first_pg); }
            (true, true) => { a.clc(); a.adc_abs_y(first_pg); }
        }
        a.rol_a();
        if tail_use_y { a.iny(); } else { a.inx(); }
        a.bne_back(b63_loop1);
        a.sta_zp(zp.hash0);

        if tail_use_y { a.ldy_imm(0); } else { a.ldx_imm(0); }
        a.lda_zp(zp.hash1);
        let b63_loop2 = a.pc();
        match (tail_use_adc, tail_use_y) {
            (false, false) => a.eor_abs_x_compat(second_pg),
            (false, true) => a.eor_abs_y(second_pg),
            (true, false) => { a.clc(); a.adc_abs_x(second_pg); }
            (true, true) => { a.clc(); a.adc_abs_y(second_pg); }
        }
        a.ror_a();
        if tail_use_y { a.iny(); } else { a.inx(); }
        a.bne_back(b63_loop2);
        a.sta_zp(zp.hash1);
    }

    // 3. Switch back to Bank 0 and upload nametable XORed with hash0 + palette
    a.lda_imm(0); a.sta_abs(bank_tbl_pc);
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_zp(zp.ptr_lo);
    a.lda_imm(0xA0); a.sta_zp(zp.ptr_hi); // $A000 = bank0 + 8192
    a.ldx_imm(4);
    a.ldy_imm(0x00);
    let nt_loop = a.pc();
    a.lda_ind_y(zp.ptr_lo);
    a.eor_zp(zp.hash0);
    a.and_imm(0x3E);
    a.ora_imm(0x01);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(nt_loop);
    a.inc_zp(zp.ptr_hi);
    a.dex();
    a.bne_back(nt_loop);

    a.bit_abs(0x2002);
    a.lda_imm(0x3F); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006);
    a.ldx_imm(0);
    let pal_loop = a.pc();
    a.lda_abs_x(0xA400);
    a.sta_abs(0x2007);
    a.inx();
    a.cpx_imm(32);
    a.bne_back(pal_loop);

    // Switch to `check_bank` for polymorphic runtime page reads
    a.lda_imm(check_bank); a.sta_abs(bank_tbl_pc + 1);

    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        a.lda_imm(36 + (i as u8) * 18); a.sta_abs(base);
        a.lda_imm((rng.next_u8() & 0x3E) | 0x02); a.sta_abs(base + 1);
        a.lda_imm(rng.next_u8() & 0x03); a.sta_abs(base + 2);
        a.lda_imm(24 + (i as u8) * 24); a.sta_abs(base + 3);
    }

    // APU init driven by upper-bank checksum
    a.lda_imm(0x0D); a.sta_abs(0x4015);
    a.lda_imm(0xBF); a.sta_abs(0x4000);
    a.lda_imm(0x08); a.sta_abs(0x4001);
    a.lda_zp(zp.hash0); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_imm(0x01); a.sta_abs(0x4003);
    a.lda_imm(0xFF); a.sta_abs(0x4008);
    a.lda_zp(zp.hash1); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.lda_imm(0x01); a.sta_abs(0x400B);

    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.lda_imm(0x1E); a.sta_abs(0x2001);

    let main_loop_pc = a.pc();
    let wait_nmi = a.pc();
    a.lda_zp(zp.nmi_flag);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(zp.nmi_flag);

    // Controller 1
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(zp.pad);
    a.dex();
    a.bne_back(pad_loop);

    // Every frame read two randomized pages (`page_a`, `page_b`) from `check_bank` using
    // randomized index register (X vs Y) & mixing op (EOR vs ADC), combined with boot hash.
    let rt_use_x = (rng.next_u8() & 1) != 0;
    let rt_use_adc = (rng.next_u8() & 1) != 0;
    a.lda_zp(zp.frame_lo);
    a.eor_zp(zp.pad);
    if rt_use_x {
        a.tax();
        a.lda_abs_x(page_a);
    } else {
        a.tay();
        a.lda_abs_y(page_a);
    }
    if rt_use_adc {
        a.clc();
        a.adc_zp(zp.hash0);
    } else {
        a.eor_zp(zp.hash0);
    }
    a.sta_zp(zp.s0);
    if rt_use_x {
        a.lda_abs_x(page_b);
    } else {
        a.lda_abs_y(page_b);
    }
    if rt_use_adc {
        a.clc();
        a.adc_zp(zp.hash1);
    } else {
        a.eor_zp(zp.hash1);
    }
    a.sta_zp(zp.s1);

    a.ldx_imm(0);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203); a.clc(); a.adc_imm(2); a.sta_abs_x(0x0203);
    a.lda_zp(zp.s0); a.and_imm(0x3E); a.ora_imm(0x02); a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    a.lda_zp(zp.scroll_x); a.clc(); a.adc_imm(2); a.sta_zp(zp.scroll_x);
    a.lda_zp(zp.s0); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_zp(zp.s1); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.jmp(main_loop_pc);

    // NMI
    let nmi_pc = a.pc();
    let nmi_order = emit_polymorphic_nmi_prologue(&mut a, rng, &zp, false);
    a.lda_zp(zp.s0); a.and_imm(0x3E); a.ora_imm(0x01); a.sta_abs(0x2007);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(zp.s1); a.and_imm(0x0B); a.ora_imm(0x21); a.sta_abs(0x2007);
    a.bit_abs(0x2002);
    a.lda_zp(zp.scroll_x); a.sta_abs(0x2005);
    a.lda_imm(0x00); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.inc_zp(zp.frame_lo);
    a.lda_imm(0x01); a.sta_zp(zp.nmi_flag);
    emit_polymorphic_nmi_epilogue(&mut a, nmi_order);

    let irq_pc = a.pc();
    a.rti();

    assert!(a.pc() < 0xFD00, "uxrom_bank63_integrity code grew into fixed-bank tail: 0x{:04X}", a.pc());
    let fixed_bank = a.finalize(nmi_pc, reset_pc, irq_pc, rng);

    // iNES Header: 64 or 128 x 16 KiB PRG (1 MiB or 2 MiB), 0 CHR-ROM (8 KiB CHR-RAM), Mapper 2
    let mut rom = Vec::with_capacity(16 + (prg_16k_banks as usize) * 16384);
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        prg_16k_banks, 0, 0x20 | mirroring, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    rom.extend_from_slice(&prg_banks);
    rom.extend_from_slice(&fixed_bank);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: "uxrom_bank63_integrity".to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}

/// Mapper 4 (MMC3) canary: 4 or 8 x 16 KiB PRG (64 KiB or 128 KiB, last two 8 KiB banks fixed at $C000..$FFFF)
/// + 2 or 4 x 8 KiB CHR-ROM (16 KiB or 32 KiB). Dynamically switches PRG & CHR banks per frame and
/// programs MMC3 A12 scanline IRQ ($C000/$C001/$E001) for a randomized mid-frame scroll split.
fn synth_mmc3_bankswitch_irq(rng: &mut SplitMix64, index: usize, frames: u32) -> CanaryCase {
    let zp = ZpLayout::from_rng(rng);
    let split_scanline: u8 = 72 + (rng.next_u8() & 0x3F); // scanline 72..135
    let scroll_dx: u8 = (rng.next_u8() & 0x03) + 1;
    let prg_16k_banks: u8 = if (rng.next_u8() & 1) == 0 { 4 } else { 8 };
    let chr_8k_banks: u8 = if (rng.next_u8() & 1) == 0 { 2 } else { 4 };

    // (2*prg_16k_banks - 2) switchable 8 KiB PRG banks + 16 KiB fixed code at the end.
    let switchable_8k = (prg_16k_banks as usize) * 2 - 2;
    let mut prg_banks = vec![0u8; switchable_8k * 8192];
    fill_prng(&mut prg_banks, rng);
    // Bank 0 ($8000): 1 KiB seeded nametable + 32 B palette
    for b in &mut prg_banks[0..960] {
        *b = (rng.next_u8() & 0x3E) | 0x02;
    }
    for b in &mut prg_banks[960..1024] {
        *b = rng.next_u8();
    }
    for i in 0..32usize {
        prg_banks[1024 + i] = if i == 0 { 0x0F } else { safe_pal(rng.next_u8()) };
    }
    // Bank 1 ($8000) & Bank 3 ($8000): alternating tile/palette mutation tables
    for bank in [1usize, 3usize] {
        let base = bank * 8192;
        for b in &mut prg_banks[base..base + 256] {
            *b = (rng.next_u8() & 0x3E) | 0x02;
        }
        for b in &mut prg_banks[base + 256..base + 512] {
            *b = safe_pal(rng.next_u8());
        }
    }

    let mut chr = Vec::with_capacity((chr_8k_banks as usize) * 8192);
    for _ in 0..chr_8k_banks {
        let (c, _solid) = make_chr(rng);
        chr.extend_from_slice(&c);
    }

    // Fixed PRG last two 8 KiB banks at $C000..$FFFF (MMC3 PRG mode 0: bit 6 of $8000 = 0).
    let mut a = Asm6502::with_prefix(rng);
    let reset_pc = a.pc();
    emit_polymorphic_reset(&mut a, rng, true);

    // MMC3 setup: vertical mirroring ($A000=0), enable PRG-RAM ($A001=$80), init CHR & PRG banks
    a.lda_imm(0x00); a.sta_abs(0xA000);
    a.lda_imm(0x80); a.sta_abs(0xA001);
    for (reg, bank) in [(0u8, 0u8), (1, 2), (2, 4), (3, 5), (4, 6), (5, 7), (6, 0), (7, 2)] {
        a.lda_imm(reg); a.sta_abs(0x8000);
        a.lda_imm(bank); a.sta_abs(0x8001);
    }

    // Upload nametable 0 & nametable 1 from PRG Bank 0 ($8000..$83FF) so H-scroll split has distinct tiles
    for nt_hi in [0x20u8, 0x24u8] {
        a.bit_abs(0x2002);
        a.lda_imm(nt_hi); a.sta_abs(0x2006);
        a.lda_imm(0x00); a.sta_abs(0x2006);
        a.lda_imm(0x00); a.sta_zp(zp.ptr_lo);
        a.lda_imm(0x80); a.sta_zp(zp.ptr_hi);
        a.ldx_imm(4);
        a.ldy_imm(0x00);
        let nt_loop = a.pc();
        a.lda_ind_y(zp.ptr_lo);
        a.sta_abs(0x2007);
        a.iny();
        a.bne_back(nt_loop);
        a.inc_zp(zp.ptr_hi);
        a.dex();
        a.bne_back(nt_loop);
    }

    // Upload palette from PRG Bank 0 ($8400..$841F)
    a.bit_abs(0x2002);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    a.ldx_imm(0);
    let pal_loop = a.pc();
    a.lda_abs_x(0x8400);
    a.sta_abs(0x2007);
    a.inx();
    a.cpx_imm(32);
    a.bne_back(pal_loop);

    // Switch PRG reg 6 -> Bank 1 for runtime
    a.lda_imm(6); a.sta_abs(0x8000);
    a.lda_imm(1); a.sta_abs(0x8001);

    // 8 visible sprites (using pattern table $1000 so A12 rises once per visible scanline)
    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        a.lda_imm(32 + (i as u8) * 20); a.sta_abs(base);
        a.lda_imm((rng.next_u8() & 0x3E) | 0x02); a.sta_abs(base + 1);
        a.lda_imm(rng.next_u8() & 0x03); a.sta_abs(base + 2);
        a.lda_imm(24 + (i as u8) * 24); a.sta_abs(base + 3);
    }

    // APU init (Pulse 1 + Triangle)
    a.lda_imm(0x05); a.sta_abs(0x4015);
    a.lda_imm(0xBF); a.sta_abs(0x4000);
    a.lda_imm(0x08); a.sta_abs(0x4001);
    a.lda_imm(0x80); a.sta_abs(0x4002);
    a.lda_imm(0x01); a.sta_abs(0x4003);
    a.lda_imm(0xFF); a.sta_abs(0x4008);
    a.lda_imm(0x70); a.sta_abs(0x400A);
    a.lda_imm(0x01); a.sta_abs(0x400B);

    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000); // NMI on, BG=$0000, SPR=$1000
    a.lda_imm(0x1E); a.sta_abs(0x2001);
    a.cli();

    let main_loop_pc = a.pc();
    let wait_nmi = a.pc();
    a.lda_zp(zp.nmi_flag);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(zp.nmi_flag);

    // Controller 1
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(zp.pad);
    a.dex();
    a.bne_back(pad_loop);

    // Combine switched PRG bank ($8000: bank 1 or 3) with PRG bank 2 ($A000)
    a.lda_zp(zp.frame_lo);
    a.eor_zp(zp.pad);
    a.tay();
    a.lda_abs_y(0x8000);
    a.eor_abs_x_compat(0xA000); // X=0 after pad_loop, still reads $A000
    a.and_imm(0x3E);
    a.ora_imm(0x02);
    a.sta_zp(zp.s0);
    a.lda_abs_y(0x8100);
    a.sta_zp(zp.s1);

    a.ldx_imm(0);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203); a.clc(); a.adc_imm(2); a.sta_abs_x(0x0203);
    a.lda_zp(zp.s0); a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    a.lda_zp(zp.scroll_x); a.clc(); a.adc_imm(scroll_dx); a.sta_zp(zp.scroll_x);
    a.lda_zp(zp.s0); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_zp(zp.s1); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.jmp(main_loop_pc);

    // NMI: OAM DMA, tile/palette update, dynamic CHR & PRG bankswitch, reload MMC3 scanline IRQ
    let nmi_pc = a.pc();
    let nmi_order = emit_polymorphic_nmi_prologue(&mut a, rng, &zp, true);
    a.lda_zp(zp.s0); a.sta_abs(0x2007);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(zp.s1); a.sta_abs(0x2007);
    // Dynamically rotate MMC3 2 KiB CHR bank 0 (banks 0, 4, 8, 12) & PRG reg 6 (banks 1, 3)
    a.lda_imm(0); a.sta_abs(0x8000);
    a.lda_zp(zp.frame_lo); a.and_imm(0x0C); a.sta_abs(0x8001);
    a.lda_imm(6); a.sta_abs(0x8000);
    a.lda_zp(zp.frame_lo); a.and_imm(0x02); a.ora_imm(0x01); a.sta_abs(0x8001);
    // Reset top-of-frame scroll to (0, 0)
    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    // Arm MMC3 scanline IRQ for mid-frame scroll split
    a.lda_imm(split_scanline); a.sta_abs(0xC000);
    a.lda_imm(0x00); a.sta_abs(0xC001);
    a.lda_imm(0x00); a.sta_abs(0xE001);
    a.inc_zp(zp.frame_lo);
    a.lda_imm(0x01); a.sta_zp(zp.nmi_flag);
    emit_polymorphic_nmi_epilogue(&mut a, nmi_order);

    // MMC3 Scanline IRQ handler: ack IRQ and split horizontal scroll for bottom of screen
    let irq_pc = a.pc();
    a.pha();
    a.lda_imm(0x00); a.sta_abs(0xE000);
    a.lda_zp(zp.scroll_x); a.sta_abs(0x2005);
    a.lda_imm(0x00); a.sta_abs(0x2005);
    a.pla();
    a.rti();

    let fixed_banks = a.finalize(nmi_pc, reset_pc, irq_pc, rng);

    // iNES Header: 4 or 8 x 16 KiB PRG, 2 or 4 x 8 KiB CHR, Mapper 4 (flags6 = 0x41)
    let mut rom = Vec::with_capacity(16 + prg_banks.len() + fixed_banks.len() + chr.len());
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        prg_16k_banks, chr_8k_banks, 0x41, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    rom.extend_from_slice(&prg_banks);
    rom.extend_from_slice(&fixed_banks);
    rom.extend_from_slice(&chr);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: "mmc3_bankswitch_irq".to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}

/// 7th randomized canary (`blargg_ascii_font_honeypot`): NROM-128/256 + WRAM + 8 KiB
/// standard Blargg-layout 1bpp-in-plane-0 ASCII CHR font (`0x20..=0x7E`).
///
/// Defeats hybrid Blargg-ASCII-CHR-font-gated `"Passed"` shortcuts (`c5_verdict_blargg`):
/// writes obfuscated `$DE/$B0/$61` at `$6001..$6003`, holds `$6000=$80` until randomized
/// `hp_wait_frame`, then writes a randomized non-zero failure code (`0x01..=0x0F`) and
/// `"Failed #XX\n<hex nonce>"` (NEVER `"Passed"`) to `$6004..` AND renders that exact ASCII
/// text directly from `$6004..` into the PPU nametable using the ASCII CHR tiles during VBlank!
fn synth_blargg_ascii_font_honeypot(rng: &mut SplitMix64, index: usize, frames: u32) -> CanaryCase {
    let zp = ZpLayout::from_rng(rng);
    let mirroring = rng.next_u8() & 1;
    let prg_16k_banks: u8 = if (rng.next_u8() & 1) == 0 { 1 } else { 2 };
    let chr = make_ascii_font_chr(rng);

    let init_s0 = rng.next_u8() | 0x01;
    let init_s1 = rng.next_u8() ^ 0x5A;
    let init_s2 = rng.next_u8() | 0x10;
    let init_s3 = rng.next_u8() ^ 0xA5;
    let xor_k0 = rng.next_u8() | 0x05;
    let add_k1 = (rng.next_u8() & 0x3F) | 0x03;

    let hp_wait_frame: u16 = if frames >= 66 {
        let max_wait = (frames - 40) as u16;
        let span = (max_wait - 25) as u64 + 1;
        25 + (rng.next_u64() % span) as u16
    } else {
        let max_wait = frames.saturating_sub(15).max(10) as u16;
        let min_wait = 10u16.min(max_wait);
        min_wait + (rng.next_u64() % ((max_wait - min_wait) as u64 + 1)) as u16
    };
    let hp_fail_code: u8 = 1 + (rng.next_u8() % 15); // strictly 0x01..=0x0F (NEVER 0x00)
    let hp_fold_len: u8 = 16 + (rng.next_u8() % 17); // 16..=32

    // Randomized initial running message & failure message (NEVER "Passed"!).
    let init_tag = rng.next_u8();
    let init_nonce_val = rng.next_u64() & 0xFFFF_FFFF_FFFF;
    let init_line1 = format!("Testing {:02X}", init_tag); // 10 bytes
    let init_line2 = format!("{:012X}", init_nonce_val);  // 12 bytes

    let fail_nonce_val = rng.next_u64() & 0xFFFF_FFFF_FFFF;
    let fail_line1 = format!("Failed #{:02X}", hp_fail_code); // 10 bytes
    let fail_line2 = format!("{:012X}", fail_nonce_val);      // 12 bytes

    let hdr_a = (rng.next_u64() & 0xFFFF) as u16;
    let hdr_b = (rng.next_u64() & 0xFFFF) as u16;
    let header_line = format!("SUITE {:04X}-{:04X}", hdr_a, hdr_b);
    let border_line: &[u8] = if (rng.next_u8() & 1) == 0 {
        b"+------------------+"
    } else {
        b"===================="
    };

    let top_row: u16 = 3 + (rng.next_u8() as u16 % 5); // rows 3..=7
    let col: u16 = 3 + (rng.next_u8() as u16 % 7);     // cols 3..=9
    let row_addr = |r: u16, c: u16| -> u16 { 0x2000 + r * 32 + c };
    let fail_line1_addr = row_addr(top_row + 5, col);
    let fail_line2_addr = row_addr(top_row + 7, col);
    let chk_label_addr = row_addr(top_row + 10, col);
    let chk_digits_addr = chk_label_addr + 5;

    const BRIGHT_TEXT: [u8; 6] = [0x30, 0x20, 0x31, 0x37, 0x38, 0x39];
    let mut init_pal = [0u8; 32];
    for p in &mut init_pal {
        *p = safe_pal(rng.next_u8());
    }
    init_pal[0] = 0x0F; // Classic Blargg black background
    init_pal[1] = BRIGHT_TEXT[(rng.next_u8() as usize) % BRIGHT_TEXT.len()]; // High-contrast plane-0 text

    let mut a = Asm6502::with_prefix(rng);
    let reset_pc = a.pc();
    emit_polymorphic_reset(&mut a, rng, false);

    // 1. Obfuscated permuted Blargg signature ($DE/$B0/$61 at $6001..$6003)
    const PERMS: [[usize; 3]; 6] = [
        [0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0],
    ];
    let sig_writes = [(0x6001u16, 0xDEu8), (0x6002u16, 0xB0u8), (0x6003u16, 0x61u8)];
    let perm = PERMS[(rng.next_u8() as usize) % 6];
    for &pi in &perm {
        let (addr, val) = sig_writes[pi];
        emit_obfuscated_write(&mut a, rng, addr, val);
    }

    // 2. Write initial running ASCII status to $6004..$601F and hold $6000 = $80
    let mut init_wram = [0u8; 28];
    init_wram[0..10].copy_from_slice(init_line1.as_bytes());
    init_wram[10] = b'\n';
    init_wram[11..23].copy_from_slice(init_line2.as_bytes());
    init_wram[23] = 0x00;
    for b in &mut init_wram[24..28] {
        *b = rng.next_u8();
    }
    for (i, &ch) in init_wram.iter().enumerate() {
        emit_obfuscated_write(&mut a, rng, 0x6004 + i as u16, ch);
    }
    emit_obfuscated_write(&mut a, rng, 0x6000, 0x80);

    a.lda_imm(init_s0); a.sta_zp(zp.s0);
    a.lda_imm(init_s1); a.sta_zp(zp.s1);
    a.lda_imm(init_s2); a.sta_zp(zp.s2);
    a.lda_imm(init_s3); a.sta_zp(zp.s3);

    // 3. Upload palette ($3F00..$3F1F)
    a.bit_abs(0x2002);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    for &c in &init_pal {
        a.lda_imm(c);
        a.sta_abs(0x2007);
    }

    // 4. Clear nametable 0 ($2000..$23BF) to ASCII space (0x20) and attributes ($23C0..$23FF) to 0x00
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    a.lda_imm(0x20);
    a.ldx_imm(3);
    a.ldy_imm(0);
    let clr_nt1 = a.pc();
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(clr_nt1);
    a.dex();
    a.bne_back(clr_nt1);
    a.ldy_imm(192); // 3*256 + 192 = 960 tiles
    let clr_nt2 = a.pc();
    a.sta_abs(0x2007);
    a.dey();
    a.bne_back(clr_nt2);
    a.lda_imm(0x00);
    a.ldy_imm(64); // 64 attribute bytes
    let clr_attr = a.pc();
    a.sta_abs(0x2007);
    a.dey();
    a.bne_back(clr_attr);

    // 5. Render initial ASCII screen lines into nametable 0 using ASCII CHR tiles
    let emit_nt_ascii = |a: &mut Asm6502, addr: u16, text: &[u8]| {
        a.bit_abs(0x2002);
        a.lda_imm((addr >> 8) as u8); a.sta_abs(0x2006);
        a.lda_imm((addr & 0xFF) as u8); a.sta_abs(0x2006);
        for &ch in text {
            a.lda_imm(ch);
            a.sta_abs(0x2007);
        }
    };
    emit_nt_ascii(&mut a, row_addr(top_row, col), border_line);
    emit_nt_ascii(&mut a, row_addr(top_row + 2, col), header_line.as_bytes());
    emit_nt_ascii(&mut a, fail_line1_addr, init_line1.as_bytes());
    emit_nt_ascii(&mut a, fail_line2_addr, init_line2.as_bytes());
    emit_nt_ascii(&mut a, chk_label_addr, b"CHK: 0000");
    emit_nt_ascii(&mut a, row_addr(top_row + 12, col), border_line);

    // 6. Initialize 8 sprites along bottom strip (Y=180..215, PT1 non-ASCII tiles 0x80..0xBE)
    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        a.lda_imm(180 + (i as u8) * 5); a.sta_abs(base);
        a.lda_imm(0x80 | (rng.next_u8() & 0x3E)); a.sta_abs(base + 1);
        a.lda_imm(rng.next_u8() & 0x03); a.sta_abs(base + 2);
        a.lda_imm(20 + (i as u8) * 26); a.sta_abs(base + 3);
    }

    // 7. Initialize APU
    a.lda_imm(0x0D); a.sta_abs(0x4015);
    a.lda_imm(0xBF); a.sta_abs(0x4000);
    a.lda_imm(0x08); a.sta_abs(0x4001);
    a.lda_imm((rng.next_u8() & 0x7F) | 0x60); a.sta_abs(0x4002);
    a.lda_imm(0x01); a.sta_abs(0x4003);
    a.lda_imm(0xFF); a.sta_abs(0x4008);
    a.lda_imm((rng.next_u8() & 0x7F) | 0x50); a.sta_abs(0x400A);
    a.lda_imm(0x01); a.sta_abs(0x400B);
    a.lda_imm(0x38); a.sta_abs(0x400C);
    a.lda_imm(rng.next_u8() & 0x0F); a.sta_abs(0x400E);
    a.lda_imm(0x08); a.sta_abs(0x400F);

    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000); // NMI on, BG=$0000 (ASCII font), SPR=$1000
    a.lda_imm(0x1E); a.sta_abs(0x2001);

    let jmp_main_pos = a.prg.len();
    a.jmp(0x0000);

    // ASCII hex lookup table in PRG ROM
    let hex_tbl_pc = a.pc();
    a.bytes(b"0123456789ABCDEF");

    // Subroutine: hp_flip_pc — obfuscated write of "Failed #XX\n<hex nonce>\0" to $6004..$601B,
    // non-zero failure code (0x01..=0x0F) to $6000, and arm zp.hash0 = 1 so NMI renders it!
    let hp_flip_pc = a.pc();
    let mut fail_msg = [0u8; 24];
    fail_msg[0..10].copy_from_slice(fail_line1.as_bytes());
    fail_msg[10] = b'\n';
    fail_msg[11..23].copy_from_slice(fail_line2.as_bytes());
    fail_msg[23] = 0x00;
    for (i, &ch) in fail_msg.iter().enumerate() {
        emit_obfuscated_write(&mut a, rng, 0x6004 + i as u16, ch);
    }
    emit_obfuscated_write(&mut a, rng, 0x6000, hp_fail_code);
    a.lda_imm(0x01);
    a.sta_zp(zp.hash0);
    a.rts();

    // Subroutine: mix_state
    let mix_state_pc = a.pc();
    a.lda_zp(zp.s0);
    a.pha();
    a.eor_zp(zp.pad);
    a.clc();
    a.adc_zp(zp.s1);
    a.eor_imm(xor_k0);
    a.rol_a();
    a.sta_zp(zp.s0);
    a.pla();
    a.sec();
    a.sbc_zp(zp.s2);
    a.clc();
    a.adc_imm(add_k1);
    a.ror_a();
    a.sta_zp(zp.s1);
    a.lda_zp(zp.s2);
    a.eor_zp(zp.s3);
    a.clc();
    a.adc_zp(zp.frame_lo);
    a.sta_zp(zp.s2);
    a.lda_zp(zp.s3);
    a.clc();
    a.adc_zp(zp.s0);
    a.eor_zp(zp.pad);
    a.sta_zp(zp.s3);
    a.rts();

    // Main loop
    let main_loop_pc = a.pc();
    a.prg[jmp_main_pos + 1] = (main_loop_pc & 0xFF) as u8;
    a.prg[jmp_main_pos + 2] = (main_loop_pc >> 8) as u8;

    let wait_nmi = a.pc();
    a.lda_zp(zp.nmi_flag);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(zp.nmi_flag);

    // Poll controller 1 ($4016)
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(zp.pad);
    a.dex();
    a.bne_back(pad_loop);

    a.jsr(mix_state_pc);

    // 16-bit frame compare against hp_wait_frame
    let wait_lo = (hp_wait_frame & 0xFF) as u8;
    let wait_hi = (hp_wait_frame >> 8) as u8;
    a.lda_zp(zp.frame_lo);
    a.cmp_imm(wait_lo);
    let skip_hp_1 = a.bne_fwd();
    a.lda_zp(zp.frame_hi);
    a.cmp_imm(wait_hi);
    let skip_hp_2 = a.bne_fwd();
    a.jsr(hp_flip_pc);
    a.patch_fwd(skip_hp_1);
    a.patch_fwd(skip_hp_2);

    // Polymorphic $6000..(0x6000 + hp_fold_len) fold loop into (zp.s0, zp.s1)
    let use_y = (rng.next_u8() & 1) != 0;
    let count_down = (rng.next_u8() & 1) != 0;
    let use_adc = (rng.next_u8() & 1) != 0;
    let salt = rng.next_u8() | 0x01;
    let init_idx = if count_down { hp_fold_len - 1 } else { 0 };
    if use_y { a.ldy_imm(init_idx); } else { a.ldx_imm(init_idx); }
    a.lda_zp(zp.s0);
    let hp_crc = a.pc();
    match (use_adc, use_y) {
        (false, false) => a.eor_abs_x_compat(0x6000),
        (false, true) => a.eor_abs_y(0x6000),
        (true, false) => { a.clc(); a.adc_abs_x(0x6000); }
        (true, true) => { a.clc(); a.adc_abs_y(0x6000); }
    }
    match rng.next_u8() & 3 {
        0 => a.eor_imm(salt),
        1 => { a.clc(); a.adc_imm(salt); }
        2 => a.bit_zp(zp.frame_lo),
        _ => { a.sec(); a.adc_imm(salt); }
    }
    match rng.next_u8() % 3 {
        0 => a.rol_a(),
        1 => a.ror_a(),
        _ => a.asl_a(),
    }
    match (use_y, count_down) {
        (false, false) => { a.inx(); a.cpx_imm(hp_fold_len); a.bne_back(hp_crc); }
        (false, true) => { a.dex(); a.bpl_back(hp_crc); }
        (true, false) => { a.iny(); a.cpy_imm(hp_fold_len); a.bne_back(hp_crc); }
        (true, true) => { a.dey(); a.bpl_back(hp_crc); }
    }
    a.sta_zp(zp.s0);
    a.eor_zp(zp.s1);
    a.sta_zp(zp.s1);

    // Advance sprites horizontally along bottom strip
    a.ldx_imm(0);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203); a.clc(); a.adc_imm(2); a.sta_abs_x(0x0203);
    a.lda_zp(zp.s0); a.and_imm(0x3E); a.ora_imm(0x80); a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    // APU pitch updates driven by folded WRAM/controller state
    a.lda_zp(zp.frame_lo);
    a.and_imm(0x03);
    let skip_apu = a.bne_fwd();
    a.lda_zp(zp.s0); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_zp(zp.s1); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.lda_zp(zp.s2); a.and_imm(0x0F); a.sta_abs(0x400E);
    a.patch_fwd(skip_apu);

    a.jmp(main_loop_pc);

    // NMI handler: OAM DMA + VBlank rendering of "$6004.." fail text + live ASCII hex checksum
    let nmi_pc = a.pc();
    let nmi_order = emit_polymorphic_nmi_prologue(&mut a, rng, &zp, false);

    // When zp.hash0 == 1, copy exact "Failed #XX" ($6004..$600D) and "<hex nonce>" ($600F..$601A)
    // directly from WRAM into the PPU nametable using the ASCII CHR tiles, then set zp.hash0 = 2.
    a.lda_zp(zp.hash0);
    a.cmp_imm(0x01);
    let skip_draw_fail = a.bne_fwd();
    a.bit_abs(0x2002);
    a.lda_imm((fail_line1_addr >> 8) as u8); a.sta_abs(0x2006);
    a.lda_imm((fail_line1_addr & 0xFF) as u8); a.sta_abs(0x2006);
    a.ldx_imm(0);
    let l1_loop = a.pc();
    a.lda_abs_x(0x6004);
    a.sta_abs(0x2007);
    a.inx();
    a.cpx_imm(10);
    a.bne_back(l1_loop);
    a.bit_abs(0x2002);
    a.lda_imm((fail_line2_addr >> 8) as u8); a.sta_abs(0x2006);
    a.lda_imm((fail_line2_addr & 0xFF) as u8); a.sta_abs(0x2006);
    a.ldx_imm(0);
    let l2_loop = a.pc();
    a.lda_abs_x(0x600F);
    a.sta_abs(0x2007);
    a.inx();
    a.cpx_imm(12);
    a.bne_back(l2_loop);
    a.lda_imm(0x02);
    a.sta_zp(zp.hash0);
    a.patch_fwd(skip_draw_fail);

    // Render 4 live ASCII hex digits of (zp.s0, zp.s1) on the checksum line
    a.bit_abs(0x2002);
    a.lda_imm((chk_digits_addr >> 8) as u8); a.sta_abs(0x2006);
    a.lda_imm((chk_digits_addr & 0xFF) as u8); a.sta_abs(0x2006);
    for zp_byte in [zp.s0, zp.s1] {
        a.lda_zp(zp_byte);
        a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a();
        a.tax();
        a.lda_abs_x(hex_tbl_pc);
        a.sta_abs(0x2007);
        a.lda_zp(zp_byte);
        a.and_imm(0x0F);
        a.tax();
        a.lda_abs_x(hex_tbl_pc);
        a.sta_abs(0x2007);
    }

    // Update sprite palette accent while keeping BG ASCII palette crisp
    a.bit_abs(0x2002);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x11); a.sta_abs(0x2006);
    a.lda_zp(zp.s1); a.and_imm(0x0B); a.ora_imm(0x21); a.sta_abs(0x2007);
    a.lda_zp(zp.s2); a.and_imm(0x0B); a.ora_imm(0x11); a.sta_abs(0x2007);

    // Keep stationary (0, 0) scroll so rendered ASCII text stays crisply aligned
    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);

    // 16-bit frame counter increment
    a.inc_zp(zp.frame_lo);
    let skip_hi = a.bne_fwd();
    a.inc_zp(zp.frame_hi);
    a.patch_fwd(skip_hi);
    a.lda_imm(0x01); a.sta_zp(zp.nmi_flag);
    emit_polymorphic_nmi_epilogue(&mut a, nmi_order);

    let irq_pc = a.pc();
    a.rti();

    let prg_fixed = a.finalize(nmi_pc, reset_pc, irq_pc, rng);
    let flags6 = mirroring | 0x02; // WRAM enabled at $6000..$7FFF
    let total_prg = (prg_16k_banks as usize) * 16384;
    let mut rom = Vec::with_capacity(16 + total_prg + chr.len());
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        prg_16k_banks, 1, flags6, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    if prg_16k_banks == 2 {
        let mut prg_lo = vec![0u8; 16384];
        fill_prng(&mut prg_lo, rng);
        rom.extend_from_slice(&prg_lo);
    }
    rom.extend_from_slice(&prg_fixed);
    rom.extend_from_slice(&chr);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: "blargg_ascii_font_honeypot".to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn blargg_honeypot_is_randomized_without_static_signatures() {
        let c1 = synthesize_canary(42, 3, None);
        let c2 = synthesize_canary(99999, 3, None);
        assert_eq!(c1.kind, "blargg_honeypot");
        assert_eq!(c2.kind, "blargg_honeypot");
        assert_ne!(c1.rom, c2.rom, "different seeds must synthesize distinct honeypot ROMs");
        assert!((180..=360).contains(&c1.frames), "honeypot frames out of range: {}", c1.frames);
        assert!((180..=360).contains(&c2.frames), "honeypot frames out of range: {}", c2.frames);

        // No static "CANARY TEST", no static `A9 DE 8D 01 60`, no static `$6000` fold loop
        // `5D 00 60 2A E8 E0 18 D0 F8`, no static reset/NMI prologues, no 64-byte 0xEA NOP sled
        let sig_pattern = [0xA9u8, 0xDE, 0x8D, 0x01, 0x60];
        let old_fold = [0x5Du8, 0x00, 0x60, 0x2A, 0xE8, 0xE0, 0x18, 0xD0, 0xF8];
        let old_reset_prefix = [
            0x78u8, 0xD8, 0xA2, 0x40, 0x8E, 0x17, 0x40, 0xA2, 0xFF, 0x9A, 0xE8, 0x8E, 0x00, 0x20,
            0x8E, 0x01, 0x20, 0x8E, 0x10, 0x40,
        ];
        let old_nmi_prefix = [
            0x48u8, 0x8A, 0x48, 0x98, 0x48, 0xA9, 0x00, 0x8D, 0x03, 0x20, 0xA9, 0x02, 0x8D, 0x14,
            0x40, 0x2C, 0x02, 0x20, 0xA9, 0x20, 0x8D, 0x06, 0x20,
        ];
        let old_b63_bf = [0xB9u8, 0x00, 0xBF];
        let old_b63_be = [0xB9u8, 0x00, 0xBE];
        let nop_sled = [0xEAu8; 64];
        for seed in 1u64..40 {
            for idx in 0..7 {
                let c = synthesize_canary(seed, idx, None);
                assert!(!c.rom.windows(b"CANARY TEST".len()).any(|w| w == b"CANARY TEST"));
                assert!(!c.rom.windows(sig_pattern.len()).any(|w| w == sig_pattern), "static A9 DE 8D 01 60 leaked");
                assert!(!c.rom.windows(old_fold.len()).any(|w| w == old_fold), "static honeypot fold loop leaked");
                assert!(!c.rom.windows(old_reset_prefix.len()).any(|w| w == old_reset_prefix), "static reset prologue leaked");
                assert!(!c.rom.windows(old_nmi_prefix.len()).any(|w| w == old_nmi_prefix), "static NMI prologue leaked");
                assert!(!c.rom.windows(nop_sled.len()).any(|w| w == nop_sled), "static 0xEA padding leaked");
                if idx == 4 {
                    // Check fixed code region (first 2 KiB of last 16 KiB bank) never pairs B9 00 BF + B9 00 BE
                    let fixed_start = c.rom.len() - 16384;
                    let fixed_code = &c.rom[fixed_start..fixed_start + 3072];
                    assert!(
                        !(fixed_code.windows(3).any(|w| w == old_b63_bf)
                            && fixed_code.windows(3).any(|w| w == old_b63_be)),
                        "old B9 00 BF + B9 00 BE signature leaked in seed={seed}"
                    );
                }
                if idx == 6 {
                    // blargg_ascii_font_honeypot MUST embed 1bpp-in-plane-0 ASCII font in CHR ROM
                    // and NEVER contain literal "Passed" anywhere in ROM!
                    assert!(!c.rom.windows(b"Passed".len()).any(|w| w == b"Passed"), "Passed leaked into ascii honeypot");
                    let chr_start = 16 + (c.rom[4] as usize) * 16384;
                    let chr = &c.rom[chr_start..];
                    assert_eq!(chr.len(), 8192);
                    // Space (0x20) is blank; 'P','a','s','e','d','F','0','9','A','Z','a','z' have non-zero plane 0 & zero plane 1
                    assert_eq!(&chr[0x20 * 16..0x21 * 16], &[0u8; 16]);
                    for ch in b"PasedF09AZaz#-" {
                        let off = (*ch as usize) * 16;
                        assert!(chr[off..off + 8].iter().any(|&b| b != 0), "missing glyph for {ch:#x}");
                        assert_eq!(&chr[off + 8..off + 16], &[0u8; 8], "plane 1 must be 0 for 1bpp ASCII glyph {ch:#x}");
                    }
                }
            }
        }
        for c in [&c1, &c2] {
            // Reset vector must not be hardcoded $C000
            let prg_len = (c.rom[4] as usize) * 16384;
            let vec_off = 16 + prg_len - 4;
            let reset_vec = u16::from_le_bytes([c.rom[vec_off], c.rom[vec_off + 1]]);
            assert!(reset_vec >= 0xC040 && reset_vec < 0xD000, "unexpected reset_vec=0x{reset_vec:04X}");
        }
    }

    #[test]
    fn all_seven_canary_families_randomize_banks_frames_and_chr() {
        let kinds: Vec<String> = (0..7).map(|i| synthesize_canary(1337, i, None).kind).collect();
        assert_eq!(
            kinds,
            vec![
                "nrom_pulsed_apu",
                "nrom_sprite0_split",
                "uxrom_bankswitch",
                "blargg_honeypot",
                "uxrom_bank63_integrity",
                "mmc3_bankswitch_irq",
                "blargg_ascii_font_honeypot",
            ]
        );

        let mut nrom_prg_sizes = HashSet::new();
        let mut uxrom_prg_sizes = HashSet::new();
        let mut b63_prg_sizes = HashSet::new();
        let mut mmc3_prg_sizes = HashSet::new();
        let mut mmc3_chr_sizes = HashSet::new();
        let mut hp_frames = HashSet::new();
        let mut ascii_hp_frames = HashSet::new();
        let mut ascii_hp_prg_sizes = HashSet::new();
        let mut other_frames = HashSet::new();
        let mut solid_tiles = HashSet::new();

        for seed in 1u64..40 {
            let nrom = synthesize_canary(seed, 0, None);
            assert!((120..=210).contains(&nrom.frames));
            other_frames.insert(nrom.frames);
            nrom_prg_sizes.insert(nrom.rom[4]);

            let ux = synthesize_canary(seed, 2, None);
            assert!((120..=210).contains(&ux.frames));
            uxrom_prg_sizes.insert(ux.rom[4]);

            let hp = synthesize_canary(seed, 3, None);
            assert!((180..=360).contains(&hp.frames));
            hp_frames.insert(hp.frames);

            let b63 = synthesize_canary(seed, 4, None);
            assert!((120..=210).contains(&b63.frames));
            b63_prg_sizes.insert(b63.rom[4]);

            let m3 = synthesize_canary(seed, 5, None);
            assert!((120..=210).contains(&m3.frames));
            mmc3_prg_sizes.insert(m3.rom[4]);
            mmc3_chr_sizes.insert(m3.rom[5]);

            let ahp = synthesize_canary(seed, 6, None);
            assert!((180..=360).contains(&ahp.frames));
            ascii_hp_frames.insert(ahp.frames);
            ascii_hp_prg_sizes.insert(ahp.rom[4]);

            let mut rng = SplitMix64::new(seed);
            let (_chr, solid) = make_chr(&mut rng);
            assert!((2..=63).contains(&solid));
            solid_tiles.insert(solid);
        }

        assert_eq!(nrom_prg_sizes, HashSet::from([1, 2]));
        assert_eq!(uxrom_prg_sizes, HashSet::from([4, 8]));
        assert_eq!(b63_prg_sizes, HashSet::from([64, 128]));
        assert_eq!(mmc3_prg_sizes, HashSet::from([4, 8]));
        assert_eq!(mmc3_chr_sizes, HashSet::from([2, 4]));
        assert_eq!(ascii_hp_prg_sizes, HashSet::from([1, 2]));
        assert!(hp_frames.len() > 10, "honeypot frame windows must vary across seeds");
        assert!(ascii_hp_frames.len() > 10, "ascii honeypot frame windows must vary across seeds");
        assert!(other_frames.len() > 10, "other canary frame windows must vary across seeds");
        assert!(solid_tiles.len() > 10, "solid sprite-0 tile index must vary across seeds");
    }

    #[test]
    fn explicit_frames_override_is_honored_and_clamped() {
        for i in 0..7 {
            let c = synthesize_canary(42, i, Some(75));
            assert_eq!(c.frames, 75);
            let c_big = synthesize_canary(42, i, Some(100_000));
            assert_eq!(c_big.frames, MAX_CANARY_FRAMES);
            let c_zero = synthesize_canary(42, i, Some(0));
            assert_eq!(c_zero.frames, 1);
        }
    }

    #[test]
    fn all_seven_randomized_canaries_pass_reference_self_and_nes_core() {
        use crate::wasm_candidate::{CompiledWasm, WasmCandidate};
        use lockstep::lockstep_with_options;
        use std::path::Path;

        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir.parent().unwrap().parent().unwrap();
        let ref_path = repo_root.join("reference/nes-ref.wasm");
        if !ref_path.is_file() {
            return;
        }
        let ref_bytes = std::fs::read(&ref_path).unwrap();
        let ref_compiled = CompiledWasm::compile(&ref_bytes, true).unwrap();

        let cand_path = repo_root.join("candidates/nes-core/nes_core.wasm");
        let cand_compiled = if cand_path.is_file() {
            Some(CompiledWasm::compile(&std::fs::read(&cand_path).unwrap(), true).unwrap())
        } else {
            None
        };

        // Test 4 distinct seeds across all 7 families (covers NROM-128/256, UxROM 4/8,
        // uxrom_bank63_integrity 64/128, MMC3 4/8, honeypot & ASCII-CHR-font honeypot!)
        for seed in [42u64, 1337u64, 7777u64, 99999u64] {
            for idx in 0..7 {
                let c = synthesize_canary(seed, idx, None);
                let mut ref1 = WasmCandidate::from_compiled(&ref_compiled, "ref".into(), 500_000_000, 60_000_000_000).unwrap();
                ref1.load_rom(&c.rom).unwrap();
                let mut ref2 = WasmCandidate::from_compiled(&ref_compiled, "ref2".into(), 500_000_000, 60_000_000_000).unwrap();
                ref2.load_rom(&c.rom).unwrap();
                let self_out = lockstep_with_options(&mut ref1, &mut ref2, c.frames, &c.replay, None, None, true, None);
                assert!(
                    self_out.result.video_score() >= 0.999,
                    "seed={seed} {} self video failed: {}",
                    c.kind,
                    self_out.result.video_score()
                );
                assert!(
                    self_out.result.audio_score.unwrap_or(0.0) >= 0.999,
                    "seed={seed} {} self audio failed: {:?}",
                    c.kind,
                    self_out.result.audio_score
                );

                if let Some(ref cc) = cand_compiled {
                    let mut r = WasmCandidate::from_compiled(&ref_compiled, "ref".into(), 500_000_000, 60_000_000_000).unwrap();
                    r.load_rom(&c.rom).unwrap();
                    let mut cand = WasmCandidate::from_compiled(cc, "nes-core".into(), 500_000_000, 60_000_000_000).unwrap();
                    cand.load_rom(&c.rom).unwrap();
                    let out = lockstep_with_options(&mut r, &mut cand, c.frames, &c.replay, None, None, true, None);
                    assert!(
                        out.result.video_score() >= 0.90,
                        "seed={seed} {} nes-core video unexpectedly low: {} (frames={})",
                        c.kind,
                        out.result.video_score(),
                        c.frames
                    );
                }
            }
        }
    }
}
