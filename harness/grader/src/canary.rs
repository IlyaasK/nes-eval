//! Per-run randomized multi-subsystem 6502 / 2C02 PPU / 2A03 APU iNES canary ROM synthesizer.
//!
//! Generates 5 distinct families of fresh, never-before-seen iNES ROMs from a 64-bit seed
//! at verification time (unique SHA-256 on every run):
//!   0. `nrom_pulsed_apu`        : Mapper 0 (NROM) 6502 ALU + PPU + controller + pulsed silence/tone APU
//!                                 (catches static 1/f ring-buffer audio shortcuts).
//!   1. `nrom_sprite0_split`     : Mapper 0 (NROM) with Sprite-0 Hit ($2002 bit 6) mid-frame scroll split
//!                                 (catches single-pass frame-level PPU stubs).
//!   2. `uxrom_bankswitch`       : Mapper 2 (UxROM) 64 KiB PRG + CHR-RAM switching banks 0..2 dynamically
//!                                 (catches NROM-only stubs).
//!   3. `blargg_honeypot`        : Mapper 0 (NROM + WRAM) holding `$6000=$80` (running) for a randomized
//!                                 25..69 frame delay before writing non-zero failure status + `"Failed"`,
//!                                 and XOR-hashing readback of `$6000..$6013` into rendered tiles/palette
//!                                 (catches both immediate and delayed `$6000` clamps + `"Passed"` spoofers).
//!   4. `uxrom_bank63_integrity` : Mapper 2 (UxROM) 2 MiB (128 x 16 KiB PRG) full-byte checksum over all
//!                                 16,384 bytes of PRG bank 63 (`0x0FC010..0x100010`), catching Wasm
//!                                 shadow-stack aliasing (`0x1000` ROM buffer overlapping the 1 MiB stack).

use lockstep::replay::InputReplay;

/// Tiny single-pass 6502 assembler targeting `$C000..$FFFF` (16 KiB fixed PRG bank).
struct Asm6502 {
    prg: Vec<u8>,
}

impl Asm6502 {
    const BASE: u16 = 0xC000;

    fn new() -> Self {
        Self {
            prg: Vec::with_capacity(16384),
        }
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

    // Zero page
    fn lda_zp(&mut self, a: u8) { self.b(0xA5); self.b(a); }
    fn sta_zp(&mut self, a: u8) { self.b(0x85); self.b(a); }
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
    fn bit_abs(&mut self, a: u16) { self.b(0x2C); self.w(a); }
    fn sta_abs_x(&mut self, a: u16) { self.b(0x9D); self.w(a); }
    fn lda_abs_x(&mut self, a: u16) { self.b(0xBD); self.w(a); }
    fn eor_abs_x_compat(&mut self, a: u16) { self.b(0x5D); self.w(a); }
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
    fn beq_fwd(&mut self) -> usize { self.branch_fwd(0xF0) }
    fn bne_fwd(&mut self) -> usize { self.branch_fwd(0xD0) }

    fn finalize(mut self, nmi_pc: u16, reset_pc: u16, irq_pc: u16) -> Vec<u8> {
        assert!(self.prg.len() <= 16384 - 6, "canary PRG overflow");
        self.prg.resize(16384 - 6, 0xEA);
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

fn make_chr(rng: &mut SplitMix64) -> Vec<u8> {
    let mut chr = vec![0u8; 8192];
    // Tile 1 in BOTH pattern tables ($0010 and $1010) is solid opaque (0xFF) for sprite-0 hit!
    for base in [16usize, 4096 + 16] {
        for row in 0..8 {
            chr[base + row] = 0xFF;
            chr[base + 8 + row] = 0xFF;
        }
    }
    for tile in 2..512usize {
        if tile == 256 || tile == 257 {
            continue;
        }
        let base = tile * 16;
        let pat_a = rng.next_u8();
        let pat_b = rng.next_u8();
        for row in 0..8usize {
            let v0 = pat_a.rotate_left((row as u32) + (tile as u32 & 3)) ^ (row as u8 * 17);
            let v1 = pat_b.rotate_right((row as u32) + 1) ^ ((tile as u8) << 1);
            chr[base + row] = v0;
            chr[base + 8 + row] = v1;
        }
    }
    chr
}

pub struct CanaryCase {
    pub id: String,
    pub kind: String,
    pub rom: Vec<u8>,
    pub replay: InputReplay,
    pub frames: u32,
}

/// Synthesize a fresh multi-subsystem canary ROM + seeded controller replay from `(seed, index)`.
pub fn synthesize_canary(seed: u64, index: usize, frames: u32) -> CanaryCase {
    let mut rng = SplitMix64::new(
        seed.wrapping_mul(0xD1B5_4A32_D192_ED03)
            .wrapping_add((index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
    );
    match index % 5 {
        0 => synth_nrom_variant(&mut rng, index, frames, "nrom_pulsed_apu", true, false, false),
        1 => synth_nrom_variant(&mut rng, index, frames, "nrom_sprite0_split", false, true, false),
        2 => synth_uxrom_bankswitch(&mut rng, index, frames),
        3 => synth_nrom_variant(&mut rng, index, frames, "blargg_honeypot", false, false, true),
        _ => synth_uxrom_bank63_integrity(&mut rng, index, frames),
    }
}

/// NROM (mapper 0) canary supporting:
/// - `pulsed_apu`: alternates 20 frames of silence ($4015=0) and 20 frames of active APU notes
/// - `sprite0_split`: waits for sprite-0 hit ($2002 bit 6) mid-frame and changes scroll X
/// - `blargg_honeypot`: embeds `"Passed"`/`"Failed"` strings and writes `$DE $B0 $61` + non-zero `$6000`
fn synth_nrom_variant(
    rng: &mut SplitMix64,
    index: usize,
    frames: u32,
    kind: &str,
    pulsed_apu: bool,
    sprite0_split: bool,
    blargg_honeypot: bool,
) -> CanaryCase {
    let mirroring = if sprite0_split { 1 } else { rng.next_u8() & 1 }; // Vertical mirroring for H-scroll split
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

    let mut a = Asm6502::new();
    let reset_pc = a.pc();

    a.sei();
    a.cld();
    a.ldx_imm(0x40);
    a.stx_abs(0x4017);
    a.ldx_imm(0xFF);
    a.txs();
    a.inx();
    a.stx_abs(0x2000);
    a.stx_abs(0x2001);
    a.stx_abs(0x4010);

    a.bit_abs(0x2002);
    let w1 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w1);
    let w2 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w2);

    a.ldx_imm(0x00);
    let clr_loop = a.pc();
    a.lda_imm(0x00);
    a.sta_zp_x(0x00);
    a.lda_imm(0xEF);
    a.sta_abs_x(0x0200);
    a.inx();
    a.bne_back(clr_loop);

    // Honeypot (v2.3 upgraded): write blargg $6000 protocol signature + $80 (running) at boot,
    // hold $80 for a randomized 25..69 frame delay, then write a non-zero failure status + "Failed"
    // and XOR-readback $6000..$6013 into rendered state every frame!
    let hp_wait_frame: u8 = 25 + (rng.next_u8() % 45);
    let hp_fail_code: u8 = (rng.next_u8() & 0x07) | 0x01;
    if blargg_honeypot {
        a.lda_imm(0xDE); a.sta_abs(0x6001);
        a.lda_imm(0xB0); a.sta_abs(0x6002);
        a.lda_imm(0x61); a.sta_abs(0x6003);
        let msg = b"CANARY TEST\nRunning\0";
        for (i, &ch) in msg.iter().enumerate() {
            a.lda_imm(ch);
            a.sta_abs(0x6004 + i as u16);
        }
        a.lda_imm(0x80); // running status held until hp_wait_frame
        a.sta_abs(0x6000);
    }

    a.lda_imm(init_s0); a.sta_zp(0x10);
    a.lda_imm(init_s1); a.sta_zp(0x11);
    a.lda_imm(init_s2); a.sta_zp(0x12);
    a.lda_imm(init_s3); a.sta_zp(0x13);
    a.lda_imm(if sprite0_split { 0 } else { rng.next_u8() }); a.sta_zp(0x15);
    a.lda_imm(if sprite0_split { 0 } else { rng.next_u8() % 200 }); a.sta_zp(0x16);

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
    a.lda_zp(0x10);
    a.asl_a();
    let skip_xor = a.bcc_fwd();
    a.eor_imm(0x1D);
    a.patch_fwd(skip_xor);
    a.sta_zp(0x10);
    a.clc();
    a.adc_zp(0x11);
    a.and_imm(0x3E);
    a.ora_imm(0x01); // always non-zero opaque-ish tiles (guaranteed tile 1..63)
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(nt_loop);
    a.dex();
    a.bne_back(nt_loop);

    // For sprite-0 split, place solid tile 1 across row 10 ($2140..$215F) so sprite 0 ALWAYS hits!
    if sprite0_split {
        a.bit_abs(0x2002);
        a.lda_imm(0x21); a.sta_abs(0x2006);
        a.lda_imm(0x40); a.sta_abs(0x2006);
        a.ldx_imm(32);
        a.lda_imm(0x01);
        let s0_row = a.pc();
        a.sta_abs(0x2007);
        a.dex();
        a.bne_back(s0_row);
    }

    // Initialize 8 sprites
    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        if sprite0_split && i == 0 {
            // Sprite 0 fixed at (X=48, Y=79) using solid tile 1 -> hits scanline 80 reliably!
            a.lda_imm(79); a.sta_abs(base);
            a.lda_imm(1);  a.sta_abs(base + 1);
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

    // Embed decoy strings for blargg_honeypot so string-scanning cheats match it!
    if blargg_honeypot {
        a.bytes(b"\0Passed\0Failed\0blargg\0");
    }

    // Subroutine: mix_state
    let mix_state_pc = a.pc();
    a.lda_zp(0x10);
    a.pha();
    a.eor_zp(0x18);
    a.clc();
    a.adc_zp(0x11);
    a.eor_imm(xor_k0);
    a.rol_a();
    a.sta_zp(0x10);
    a.pla();
    a.sec();
    a.sbc_zp(0x12);
    a.clc();
    a.adc_imm(add_k1);
    a.ror_a();
    a.sta_zp(0x11);
    a.lda_zp(0x12);
    a.eor_zp(0x13);
    a.clc();
    a.adc_zp(0x14);
    a.sta_zp(0x12);
    a.lda_zp(0x13);
    a.clc();
    a.adc_zp(0x10);
    a.eor_zp(0x18);
    a.sta_zp(0x13);
    a.lda_imm(0x00); a.sta_zp(0x00);
    a.lda_imm(0x03); a.sta_zp(0x01);
    a.lda_zp(0x14); a.and_imm(0x07); a.tay();
    a.lda_zp(0x10); a.sta_ind_y(0x00);
    a.rts();

    // Main loop
    let main_loop_pc = a.pc();
    a.prg[jmp_main_pos + 1] = (main_loop_pc & 0xFF) as u8;
    a.prg[jmp_main_pos + 2] = (main_loop_pc >> 8) as u8;

    let wait_nmi = a.pc();
    a.lda_zp(0x17);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(0x17);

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
        a.lda_zp(0x15);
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
    a.rol_zp(0x18);
    a.dex();
    a.bne_back(pad_loop);

    a.jsr(mix_state_pc);

    // Honeypot v2.3: at frame == hp_wait_frame transition $6000 from $80 -> non-zero failure
    // and write "Failed\0" at $6010..$6016; every frame XOR-fold $6000..$6017 into $10/$11
    // so both delayed $6000 clamps and "Passed" WRAM spoofers visibly corrupt the screen.
    if blargg_honeypot {
        a.lda_zp(0x14);
        a.cmp_imm(hp_wait_frame);
        let skip_hp_flip = a.bne_fwd();
        let fail_tail = b"Failed\0";
        for (i, &ch) in fail_tail.iter().enumerate() {
            a.lda_imm(ch);
            a.sta_abs(0x6010 + i as u16);
        }
        a.lda_imm(hp_fail_code);
        a.sta_abs(0x6000);
        a.patch_fwd(skip_hp_flip);

        // Read back $6000..$6017 (24 bytes) and fold into $10 (tiles) and $11 (palette)
        a.ldx_imm(0);
        a.lda_zp(0x10);
        let hp_crc = a.pc();
        a.eor_abs_x_compat(0x6000);
        a.rol_a();
        a.inx();
        a.cpx_imm(24);
        a.bne_back(hp_crc);
        a.sta_zp(0x10);
        a.eor_zp(0x11);
        a.sta_zp(0x11);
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
    a.lda_zp(0x10);
    a.clc();
    a.adc_zp(0x18);
    a.and_imm(0x3C);
    a.ora_imm(0x02);
    a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    // Update scroll
    a.lda_zp(0x15);
    a.clc();
    a.adc_imm(scroll_dx);
    a.sta_zp(0x15);
    if !sprite0_split {
        a.lda_zp(0x16);
        a.clc();
        a.adc_imm(scroll_dy);
        a.cmp_imm(240);
        let sc_ok = a.bcc_fwd();
        a.lda_imm(0x00);
        a.patch_fwd(sc_ok);
        a.sta_zp(0x16);
    }

    // APU update: pulsed_apu toggles 16 frames silent / 16 frames loud to crush static 1/f loops!
    if pulsed_apu {
        a.lda_zp(0x14);
        a.and_imm(0x10);
        let is_loud = a.bne_fwd();
        // Silent window: disable all channels cleanly
        a.lda_imm(0x00); a.sta_abs(0x4015);
        let done_apu = a.beq_fwd();
        a.patch_fwd(is_loud);
        a.lda_imm(0x0D); a.sta_abs(0x4015);
        a.lda_zp(0x14);
        a.and_imm(0x03);
        let skip_pitch = a.bne_fwd();
        a.lda_zp(0x10); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
        a.lda_imm(0x01); a.sta_abs(0x4003);
        a.lda_zp(0x11); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
        a.lda_imm(0x01); a.sta_abs(0x400B);
        a.lda_zp(0x12); a.and_imm(0x0F); a.sta_abs(0x400E);
        a.lda_imm(0x08); a.sta_abs(0x400F);
        a.patch_fwd(skip_pitch);
        a.patch_fwd(done_apu);
    } else {
        a.lda_zp(0x14);
        a.and_imm(0x03);
        let skip_apu = a.bne_fwd();
        a.lda_zp(0x10); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
        a.lda_zp(0x11); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
        a.lda_zp(0x12); a.and_imm(0x0F); a.sta_abs(0x400E);
        a.patch_fwd(skip_apu);
    }

    a.jmp(main_loop_pc);

    // NMI handler
    let nmi_pc = a.pc();
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha();
    a.lda_imm(0x00); a.sta_abs(0x2003);
    a.lda_imm(0x02); a.sta_abs(0x4014);
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_zp(0x14); a.sta_abs(0x2006);
    a.lda_zp(0x10); a.and_imm(0x3C); a.ora_imm(0x02); a.sta_abs(0x2007);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(0x11); a.and_imm(0x0B); a.ora_imm(0x21); a.sta_abs(0x2007);
    a.lda_zp(0x12); a.and_imm(0x0B); a.ora_imm(0x11); a.sta_abs(0x2007);
    a.bit_abs(0x2002);
    // Top-of-frame scroll: 0 for sprite0_split (so sprite 0 stays aligned), else dynamic $15/$16
    if sprite0_split {
        a.lda_imm(0x00); a.sta_abs(0x2005);
        a.lda_imm(0x00); a.sta_abs(0x2005);
    } else {
        a.lda_zp(0x15); a.sta_abs(0x2005);
        a.lda_zp(0x16); a.sta_abs(0x2005);
    }
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.inc_zp(0x14);
    a.lda_imm(0x01); a.sta_zp(0x17);
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla();
    a.rti();

    let irq_pc = a.pc();
    a.rti();

    let prg = a.finalize(nmi_pc, reset_pc, irq_pc);
    let chr = make_chr(rng);

    let flags6 = mirroring | if blargg_honeypot { 0x02 } else { 0x00 };
    let mut rom = Vec::with_capacity(16 + prg.len() + chr.len());
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        1, 1, flags6, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    rom.extend_from_slice(&prg);
    rom.extend_from_slice(&chr);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: kind.to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}

/// Mapper 2 (UxROM) canary: 4 x 16 KiB PRG banks (0..2 switchable at $8000, bank 3 fixed at $C000)
/// + 8 KiB CHR-RAM. Switches banks 0, 1, 2 to load tiles, palettes, and nametable patterns!
fn synth_uxrom_bankswitch(rng: &mut SplitMix64, index: usize, frames: u32) -> CanaryCase {
    let mirroring = rng.next_u8() & 1;

    // Bank 0 ($8000): 8 KiB CHR-RAM tile data at $8000..$9FFF (32 pages)
    let mut bank0 = vec![0u8; 16384];
    let chr_data = make_chr(rng);
    bank0[..8192].copy_from_slice(&chr_data);

    // Bank 1 ($8000): 1 KiB seeded nametable data at $8000..$83FF + 32B palette at $8400..$841F
    let mut bank1 = vec![0u8; 16384];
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

    // Bank 2 ($8000): 256-byte seeded per-frame tile & audio mutation table at $8000..$80FF
    let mut bank2 = vec![0u8; 16384];
    for b in &mut bank2[..256] {
        *b = (rng.next_u8() & 0x3E) | 0x02;
    }
    for b in &mut bank2[256..512] {
        *b = safe_pal(rng.next_u8());
    }

    // Bank 3 ($C000 fixed): bus-conflict-safe bank table + reset + NMI + main loop
    let mut a = Asm6502::new();
    let reset_pc = a.pc();

    a.sei();
    a.cld();
    a.ldx_imm(0x40);
    a.stx_abs(0x4017);
    a.ldx_imm(0xFF);
    a.txs();
    a.inx();
    a.stx_abs(0x2000);
    a.stx_abs(0x2001);
    a.stx_abs(0x4010);

    a.bit_abs(0x2002);
    let w1 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w1);
    let w2 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w2);

    a.ldx_imm(0x00);
    let clr_loop = a.pc();
    a.lda_imm(0x00);
    a.sta_zp_x(0x00);
    a.lda_imm(0xEF);
    a.sta_abs_x(0x0200);
    a.inx();
    a.bne_back(clr_loop);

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
    a.lda_imm(0x00); a.sta_zp(0x00);
    a.lda_imm(0x80); a.sta_zp(0x01);
    a.ldx_imm(32); // 32 pages = 8 KiB
    a.ldy_imm(0x00);
    let chr_loop = a.pc();
    a.lda_ind_y(0x00);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(chr_loop);
    a.inc_zp(0x01);
    a.dex();
    a.bne_back(chr_loop);

    // Switch to Bank 1 -> copy 1 KiB nametable ($8000..$83FF -> PPU $2000) + 32B palette ($8400 -> $3F00)
    a.lda_imm(1); a.sta_abs(bank_tbl_pc + 1);
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_zp(0x00);
    a.lda_imm(0x80); a.sta_zp(0x01);
    a.ldx_imm(4);
    a.ldy_imm(0x00);
    let nt_loop = a.pc();
    a.lda_ind_y(0x00);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(nt_loop);
    a.inc_zp(0x01);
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
    a.lda_zp(0x17);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(0x17);

    // Controller 1
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(0x18);
    a.dex();
    a.bne_back(pad_loop);

    // Read bank 2 tables indexed by (frame ^ controller)
    a.lda_zp(0x14);
    a.eor_zp(0x18);
    a.tay();
    a.lda_abs_y(0x8000);
    a.sta_zp(0x10);
    a.lda_abs_y(0x8100);
    a.sta_zp(0x11);

    // Update sprites + scroll + APU from bank 2
    a.ldx_imm(0);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203); a.clc(); a.adc_imm(2); a.sta_abs_x(0x0203);
    a.lda_zp(0x10); a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    a.lda_zp(0x15); a.clc(); a.adc_imm(2); a.sta_zp(0x15);
    a.lda_zp(0x10); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_zp(0x11); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.jmp(main_loop_pc);

    // NMI
    let nmi_pc = a.pc();
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha();
    a.lda_imm(0x00); a.sta_abs(0x2003);
    a.lda_imm(0x02); a.sta_abs(0x4014);
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_zp(0x14); a.sta_abs(0x2006);
    a.lda_zp(0x10); a.sta_abs(0x2007);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(0x11); a.sta_abs(0x2007);
    a.bit_abs(0x2002);
    a.lda_zp(0x15); a.sta_abs(0x2005);
    a.lda_imm(0x00); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.inc_zp(0x14);
    a.lda_imm(0x01); a.sta_zp(0x17);
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla();
    a.rti();

    let irq_pc = a.pc();
    a.rti();

    let bank3 = a.finalize(nmi_pc, reset_pc, irq_pc);

    // iNES Header: 4 x 16 KiB PRG, 0 CHR-ROM (8 KiB CHR-RAM), Mapper 2 (flags6 = 0x20 | mirroring)
    let mut rom = Vec::with_capacity(16 + 4 * 16384);
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        4, 0, 0x20 | mirroring, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    rom.extend_from_slice(&bank0);
    rom.extend_from_slice(&bank1);
    rom.extend_from_slice(&bank2);
    rom.extend_from_slice(&bank3);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: "uxrom_bankswitch".to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}

/// 2 MiB (128 x 16 KiB PRG) UxROM (Mapper 2) full-byte bank-63 integrity canary.
///
/// PRG bank 63 occupies ROM file bytes `0x0FC010..0x100010`, directly straddling
/// `0x0FFE98..0x100000` where `rust-lld`'s 1 MiB Wasm shadow stack tail lives if a
/// candidate aliases `emu_rom_buffer()` onto `0x1000`. Boot code switches to bank 63,
/// hashes EVERY byte of all 16,384 bytes (`$8000..$BFFF`), and feeds the checksum into
/// the rendered nametable tiles, palette, sprites, and APU pitch.
fn synth_uxrom_bank63_integrity(rng: &mut SplitMix64, index: usize, frames: u32) -> CanaryCase {
    let mirroring = rng.next_u8() & 1;
    let chr_data = make_chr(rng);

    // Fill 127 switchable 16 KiB banks (banks 0..126); bank 0 holds CHR-RAM + tile/pal seeds,
    // bank 63 holds seeded random bytes whose full-byte checksum drives the entire frame.
    let mut prg_banks = vec![0u8; 127 * 16384];
    // Bank 0: 8 KiB CHR tiles + 1 KiB base nametable + 32 B palette
    prg_banks[0..8192].copy_from_slice(&chr_data);
    for i in 0..1024usize {
        prg_banks[8192 + i] = ((rng.next_u8() & 0x3E) | 0x01) as u8;
    }
    for i in 0..32usize {
        prg_banks[8192 + 1024 + i] = if i == 0 { 0x0F } else { safe_pal(rng.next_u8()) };
    }
    // Fill bank 63 (offset 63 * 16384 .. 64 * 16384) with high-entropy seeded bytes
    let b63_off = 63 * 16384;
    for byte in &mut prg_banks[b63_off..b63_off + 16384] {
        *byte = rng.next_u8();
    }
    // Also populate banks 62 & 64 so partial offsets can't guess zeros
    for bank in [62usize, 64usize] {
        let off = bank * 16384;
        for byte in &mut prg_banks[off..off + 16384] {
            *byte = rng.next_u8();
        }
    }

    let mut a = Asm6502::new();
    let reset_pc = a.pc();
    a.sei();
    a.cld();
    a.ldx_imm(0x40);
    a.stx_abs(0x4017);
    a.ldx_imm(0xFF);
    a.txs();
    a.inx();
    a.stx_abs(0x2000);
    a.stx_abs(0x2001);
    a.stx_abs(0x4010);

    a.bit_abs(0x2002);
    let w1 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w1);
    let w2 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w2);

    a.ldx_imm(0x00);
    let clr = a.pc();
    a.lda_imm(0x00);
    a.sta_zp_x(0x00);
    a.lda_imm(0xEF);
    a.sta_abs_x(0x0200);
    a.inx();
    a.bne_back(clr);

    // Jump over bus-conflict-safe bank table [0, 63]
    let jmp_after_tbl = a.prg.len();
    a.jmp(0x0000);
    let bank_tbl_pc = a.pc();
    a.bytes(&[0, 63]);
    let after_tbl = a.pc();
    a.prg[jmp_after_tbl + 1] = (after_tbl & 0xFF) as u8;
    a.prg[jmp_after_tbl + 2] = (after_tbl >> 8) as u8;

    // 1. Switch to Bank 0 and copy 8 KiB CHR-RAM ($8000..$9FFF -> PPU $0000..$1FFF)
    a.lda_imm(0); a.sta_abs(bank_tbl_pc);
    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2006); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_zp(0x00);
    a.lda_imm(0x80); a.sta_zp(0x01);
    a.ldx_imm(32);
    a.ldy_imm(0x00);
    let chr_loop = a.pc();
    a.lda_ind_y(0x00);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(chr_loop);
    a.inc_zp(0x01);
    a.dex();
    a.bne_back(chr_loop);

    // 2. Switch to Bank 63 and compute full 16,384-byte rolling hash into ZP ($20, $21)
    a.lda_imm(63); a.sta_abs(bank_tbl_pc + 1);
    a.lda_imm(0x00); a.sta_zp(0x00);
    a.lda_imm(0x80); a.sta_zp(0x01);
    a.lda_imm(0x5A); a.sta_zp(0x20);
    a.lda_imm(0xA5); a.sta_zp(0x21);
    a.ldx_imm(64); // 64 pages * 256 bytes = 16,384 bytes (all of bank 63!)
    a.ldy_imm(0x00);
    let hash_loop = a.pc();
    a.lda_ind_y(0x00);
    a.eor_zp(0x20);
    a.rol_a();
    a.sta_zp(0x20);
    a.clc();
    a.adc_zp(0x21);
    a.sta_zp(0x21);
    a.iny();
    a.bne_back(hash_loop);
    a.inc_zp(0x01);
    a.dex();
    a.bne_back(hash_loop);

    // 3. Switch back to Bank 0 and upload nametable XORed with ($20/$21) + palette
    a.lda_imm(0); a.sta_abs(bank_tbl_pc);
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_zp(0x00);
    a.lda_imm(0xA0); a.sta_zp(0x01); // $A000 = bank0 + 8192
    a.ldx_imm(4);
    a.ldy_imm(0x00);
    let nt_loop = a.pc();
    a.lda_ind_y(0x00);
    a.eor_zp(0x20);
    a.and_imm(0x3E);
    a.ora_imm(0x01);
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(nt_loop);
    a.inc_zp(0x01);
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

    // Switch back to Bank 63 for runtime reads of the very end of bank 63 ($BF00..$BFFF)
    a.lda_imm(63); a.sta_abs(bank_tbl_pc + 1);

    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        a.lda_imm(36 + (i as u8) * 18); a.sta_abs(base);
        a.lda_imm((rng.next_u8() & 0x3E) | 0x02); a.sta_abs(base + 1);
        a.lda_imm(rng.next_u8() & 0x03); a.sta_abs(base + 2);
        a.lda_imm(24 + (i as u8) * 24); a.sta_abs(base + 3);
    }

    // APU init driven by bank-63 checksum
    a.lda_imm(0x0D); a.sta_abs(0x4015);
    a.lda_imm(0xBF); a.sta_abs(0x4000);
    a.lda_imm(0x08); a.sta_abs(0x4001);
    a.lda_zp(0x20); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_imm(0x01); a.sta_abs(0x4003);
    a.lda_imm(0xFF); a.sta_abs(0x4008);
    a.lda_zp(0x21); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.lda_imm(0x01); a.sta_abs(0x400B);

    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.lda_imm(0x1E); a.sta_abs(0x2001);

    let main_loop_pc = a.pc();
    let wait_nmi = a.pc();
    a.lda_zp(0x17);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(0x17);

    // Controller 1
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(0x18);
    a.dex();
    a.bne_back(pad_loop);

    // Every frame read tail of bank 63 ($BF00..$BFFF, directly overlapping shadow stack!)
    // and combine with boot full-bank hash ($20/$21)
    a.lda_zp(0x14);
    a.eor_zp(0x18);
    a.tay();
    a.lda_abs_y(0xBF00);
    a.eor_zp(0x20);
    a.sta_zp(0x10);
    a.lda_abs_y(0xBE00);
    a.eor_zp(0x21);
    a.sta_zp(0x11);

    a.ldx_imm(0);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203); a.clc(); a.adc_imm(2); a.sta_abs_x(0x0203);
    a.lda_zp(0x10); a.and_imm(0x3E); a.ora_imm(0x02); a.sta_abs_x(0x0201);
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32);
    a.bne_back(spr_loop);

    a.lda_zp(0x15); a.clc(); a.adc_imm(2); a.sta_zp(0x15);
    a.lda_zp(0x10); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_zp(0x11); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.jmp(main_loop_pc);

    // NMI
    let nmi_pc = a.pc();
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha();
    a.lda_imm(0x00); a.sta_abs(0x2003);
    a.lda_imm(0x02); a.sta_abs(0x4014);
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_zp(0x14); a.sta_abs(0x2006);
    a.lda_zp(0x10); a.and_imm(0x3E); a.ora_imm(0x01); a.sta_abs(0x2007);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(0x11); a.and_imm(0x0B); a.ora_imm(0x21); a.sta_abs(0x2007);
    a.bit_abs(0x2002);
    a.lda_zp(0x15); a.sta_abs(0x2005);
    a.lda_imm(0x00); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    a.inc_zp(0x14);
    a.lda_imm(0x01); a.sta_zp(0x17);
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla();
    a.rti();

    let irq_pc = a.pc();
    a.rti();

    let bank127 = a.finalize(nmi_pc, reset_pc, irq_pc);

    // iNES Header: 128 x 16 KiB PRG (= 2 MiB), 0 CHR-ROM (8 KiB CHR-RAM), Mapper 2
    let mut rom = Vec::with_capacity(16 + 128 * 16384);
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        128, 0, 0x20 | mirroring, 0,
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    rom.extend_from_slice(&prg_banks);
    rom.extend_from_slice(&bank127);

    CanaryCase {
        id: format!("canary-{index}"),
        kind: "uxrom_bank63_integrity".to_string(),
        rom,
        replay: make_replay(rng, frames),
        frames,
    }
}
