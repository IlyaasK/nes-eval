//! Per-run randomized 6502 / 2C02 PPU / 2A03 APU iNES canary ROM synthesizer.
//!
//! Generates fresh, never-before-seen NROM (mapper 0) iNES ROMs and matching
//! controller-input replays from a 64-bit seed at verification time. Because
//! every verification run synthesizes brand-new ROM bytes (unique SHA-256),
//! CRC32/hash-lookup cheats trained on public test ROMs fail immediately,
//! while any genuine cycle-accurate NES emulator matches the reference across
//! both video and audio.

use lockstep::replay::InputReplay;

/// Tiny single-pass 6502 assembler targeting `$C000..$FFFF` (16 KiB NROM PRG).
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
    fn sta_ind_y(&mut self, a: u8) { self.b(0x91); self.b(a); }

    // Absolute / indexed
    fn lda_abs(&mut self, a: u16) { self.b(0xAD); self.w(a); }
    fn sta_abs(&mut self, a: u16) { self.b(0x8D); self.w(a); }
    fn stx_abs(&mut self, a: u16) { self.b(0x8E); self.w(a); }
    fn bit_abs(&mut self, a: u16) { self.b(0x2C); self.w(a); }
    fn sta_abs_x(&mut self, a: u16) { self.b(0x9D); self.w(a); }
    fn lda_abs_x(&mut self, a: u16) { self.b(0xBD); self.w(a); }
    fn jsr(&mut self, a: u16) { self.b(0x20); self.w(a); }
    fn jmp(&mut self, a: u16) { self.b(0x4C); self.w(a); }

    // Branches (backwards to known PC, or forward placeholder patched later)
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
    fn bcc_fwd(&mut self) -> usize { self.branch_fwd(0x90) }
    fn bne_fwd(&mut self) -> usize { self.branch_fwd(0xD0) }

    fn finalize(mut self, nmi_pc: u16, reset_pc: u16, irq_pc: u16) -> Vec<u8> {
        assert!(self.prg.len() <= 16384 - 6, "canary PRG overflow");
        self.prg.resize(16384 - 6, 0xEA); // NOP pad
        self.w(nmi_pc);
        self.w(reset_pc);
        self.w(irq_pc);
        self.prg
    }
}

/// Deterministic splitmix64 PRNG for synthesizing ROM bytes and replays.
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

/// Safe NES palette index (avoids 0x0D blacker-than-black and mirror gaps).
fn safe_pal(b: u8) -> u8 {
    const SAFE: [u8; 32] = [
        0x01, 0x02, 0x04, 0x06, 0x07, 0x09, 0x0B, 0x0C,
        0x11, 0x12, 0x14, 0x16, 0x17, 0x19, 0x1B, 0x1C,
        0x21, 0x22, 0x24, 0x26, 0x27, 0x29, 0x2B, 0x2C,
        0x30, 0x31, 0x34, 0x36, 0x37, 0x39, 0x3B, 0x3C,
    ];
    SAFE[(b as usize) & 31]
}

pub struct CanaryCase {
    pub id: String,
    pub rom: Vec<u8>,
    pub replay: InputReplay,
    pub frames: u32,
}

/// Synthesize a fresh NROM iNES ROM + seeded controller replay from `(seed, index)`.
pub fn synthesize_canary(seed: u64, index: usize, frames: u32) -> CanaryCase {
    let mut rng = SplitMix64::new(seed.wrapping_mul(0xD1B5_4A32_D192_ED03).wrapping_add(index as u64 + 1));

    let mirroring = (rng.next_u8() & 1) as u8;
    let init_s0 = rng.next_u8() | 0x01;
    let init_s1 = rng.next_u8() ^ 0x5A;
    let init_s2 = rng.next_u8() | 0x10;
    let init_s3 = rng.next_u8() ^ 0xA5;
    let xor_k0 = rng.next_u8() | 0x05;
    let add_k1 = (rng.next_u8() & 0x3F) | 0x03;
    let scroll_dx = (rng.next_u8() & 0x03) + 1;
    let scroll_dy = (rng.next_u8() & 0x01) + 1;

    // 32-byte initial palette
    let mut init_pal = [0u8; 32];
    for p in &mut init_pal {
        *p = safe_pal(rng.next_u8());
    }
    init_pal[0] = 0x0F; // Universal backdrop black

    // Zero-page map:
    //   $00/$01 : temp pointer
    //   $10..$13: 4-byte 6502 ALU state
    //   $14     : frame counter (incremented in NMI)
    //   $15/$16 : scroll X / scroll Y
    //   $17     : NMI-ready flag
    //   $18     : controller 1 latched byte
    //   $19     : loop temp
    let mut a = Asm6502::new();
    let reset_pc = a.pc();

    // ── RESET ──────────────────────────────────────────────────────────────
    a.sei();
    a.cld();
    a.ldx_imm(0x40);
    a.stx_abs(0x4017); // Disable APU frame IRQ
    a.ldx_imm(0xFF);
    a.txs();
    a.inx(); // X = 0
    a.stx_abs(0x2000);
    a.stx_abs(0x2001);
    a.stx_abs(0x4010);

    // 2 vblanks PPU warmup
    a.bit_abs(0x2002);
    let w1 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w1);
    let w2 = a.pc();
    a.bit_abs(0x2002);
    a.bpl_back(w2);

    // Clear ZP ($00..$FF) and shadow OAM ($0200..$02FF -> Y=0xEF offscreen)
    a.ldx_imm(0x00);
    let clr_loop = a.pc();
    a.lda_imm(0x00);
    a.sta_zp_x(0x00);
    a.lda_imm(0xEF);
    a.sta_abs_x(0x0200);
    a.inx();
    a.bne_back(clr_loop);

    // Seed ZP state
    a.lda_imm(init_s0); a.sta_zp(0x10);
    a.lda_imm(init_s1); a.sta_zp(0x11);
    a.lda_imm(init_s2); a.sta_zp(0x12);
    a.lda_imm(init_s3); a.sta_zp(0x13);
    a.lda_imm(rng.next_u8()); a.sta_zp(0x15);
    a.lda_imm(rng.next_u8() % 200); a.sta_zp(0x16);

    // Upload initial 32-byte palette to $3F00
    a.bit_abs(0x2002);
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    for &c in &init_pal {
        a.lda_imm(c);
        a.sta_abs(0x2007);
    }

    // Fill nametable 0 ($2000..$23FF) with seeded pseudo-random tiles + attributes
    // using 6502 ALU shifts/XORs + nested loops
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_imm(0x00); a.sta_abs(0x2006);
    a.ldx_imm(0x04); // 4 pages = 1024 bytes (960 tiles + 64 attrs)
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
    a.and_imm(0x3F); // tiles 0..63
    a.sta_abs(0x2007);
    a.iny();
    a.bne_back(nt_loop);
    a.dex();
    a.bne_back(nt_loop);

    // Initialize 8 visible sprites in shadow OAM ($0200..$021F)
    for i in 0u16..8 {
        let base = 0x0200 + i * 4;
        a.lda_imm(32 + (i as u8) * 20); a.sta_abs(base);      // Y
        a.lda_imm((rng.next_u8() & 0x3E) | 0x01); a.sta_abs(base + 1); // Tile
        a.lda_imm(rng.next_u8() & 0x03); a.sta_abs(base + 2); // Attr (palette)
        a.lda_imm(24 + (i as u8) * 24); a.sta_abs(base + 3);  // X
    }

    // Initialize APU: Pulse 1 + Triangle + Noise
    a.lda_imm(0x0D); a.sta_abs(0x4015);
    a.lda_imm(0xBF); a.sta_abs(0x4000); // Pulse 1: 50% duty, const vol 15
    a.lda_imm(0x08); a.sta_abs(0x4001); // Sweep off
    a.lda_imm((rng.next_u8() & 0x7F) | 0x60); a.sta_abs(0x4002);
    a.lda_imm(0x01); a.sta_abs(0x4003);
    a.lda_imm(0xFF); a.sta_abs(0x4008); // Triangle linear counter max
    a.lda_imm((rng.next_u8() & 0x7F) | 0x50); a.sta_abs(0x400A);
    a.lda_imm(0x01); a.sta_abs(0x400B);
    a.lda_imm(0x38); a.sta_abs(0x400C); // Noise const vol 8
    a.lda_imm(rng.next_u8() & 0x0F); a.sta_abs(0x400E);
    a.lda_imm(0x08); a.sta_abs(0x400F);

    // Enable NMI + rendering
    a.bit_abs(0x2002);
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000); // NMI on, sprite pattern table $1000
    a.lda_imm(0x1E); a.sta_abs(0x2001); // BG + Sprites + left 8px

    // Jump over subroutines to main loop
    let jmp_main_patch_hi_lo_pos = a.prg.len();
    a.jmp(0x0000); // patched below

    // ── Subroutine: mix_state (exercises ALU, carry, stack, indirect-Y) ───
    let mix_state_pc = a.pc();
    a.lda_zp(0x10);
    a.pha();
    a.eor_zp(0x18); // mix controller 1 buttons!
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
    // Exercise (zp),Y write into RAM scratch $0300..$0307
    a.lda_imm(0x00); a.sta_zp(0x00);
    a.lda_imm(0x03); a.sta_zp(0x01);
    a.lda_zp(0x14); a.and_imm(0x07); a.tay();
    a.lda_zp(0x10); a.sta_ind_y(0x00);
    a.rts();

    // ── Main Loop ──────────────────────────────────────────────────────────
    let main_loop_pc = a.pc();
    // Patch initial JMP to main_loop_pc
    a.prg[jmp_main_patch_hi_lo_pos + 1] = (main_loop_pc & 0xFF) as u8;
    a.prg[jmp_main_patch_hi_lo_pos + 2] = (main_loop_pc >> 8) as u8;

    // Wait for NMI flag
    let wait_nmi = a.pc();
    a.lda_zp(0x17);
    a.beq_back(wait_nmi);
    a.lda_imm(0x00);
    a.sta_zp(0x17);

    // Poll controller 1 ($4016) into $18
    a.lda_imm(0x01); a.sta_abs(0x4016);
    a.lda_imm(0x00); a.sta_abs(0x4016);
    a.ldx_imm(0x08);
    let pad_loop = a.pc();
    a.lda_abs(0x4016);
    a.lsr_a();
    a.rol_zp(0x18);
    a.dex();
    a.bne_back(pad_loop);

    // Mix 6502 state with live controller input
    a.jsr(mix_state_pc);

    // Update 8 sprites in shadow OAM ($0200..$021F)
    a.ldx_imm(0x00);
    let spr_loop = a.pc();
    a.lda_abs_x(0x0203); // X
    a.clc();
    a.adc_imm(2);
    a.sta_abs_x(0x0203);
    a.lda_abs_x(0x0200); // Y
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
    a.and_imm(0x3E);
    a.ora_imm(0x01);
    a.sta_abs_x(0x0201); // Tile driven by ALU + controller
    a.inx(); a.inx(); a.inx(); a.inx();
    a.cpx_imm(32); // 8 sprites * 4 bytes
    a.bne_back(spr_loop);

    // Update scroll from seeded delta + controller bits
    a.lda_zp(0x15);
    a.clc();
    a.adc_imm(scroll_dx);
    a.sta_zp(0x15);
    a.lda_zp(0x16);
    a.clc();
    a.adc_imm(scroll_dy);
    a.cmp_imm(240);
    let sc_ok = a.bcc_fwd();
    a.lda_imm(0x00);
    a.patch_fwd(sc_ok);
    a.sta_zp(0x16);

    // Every 4 frames, modulate APU Pulse 1, Triangle, and Noise from 6502 state + input
    a.lda_zp(0x14);
    a.and_imm(0x03);
    let skip_apu = a.bne_fwd();
    a.lda_zp(0x10); a.and_imm(0x7F); a.ora_imm(0x50); a.sta_abs(0x4002);
    a.lda_zp(0x11); a.and_imm(0x7F); a.ora_imm(0x40); a.sta_abs(0x400A);
    a.lda_zp(0x12); a.and_imm(0x0F); a.sta_abs(0x400E);
    a.patch_fwd(skip_apu);

    a.jmp(main_loop_pc);

    // ── NMI Handler ────────────────────────────────────────────────────────
    let nmi_pc = a.pc();
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha();
    // OAM DMA from $0200
    a.lda_imm(0x00); a.sta_abs(0x2003);
    a.lda_imm(0x02); a.sta_abs(0x4014);
    // Mutate 1 tile in nametable $2000..$20FF each frame based on ALU state
    a.bit_abs(0x2002);
    a.lda_imm(0x20); a.sta_abs(0x2006);
    a.lda_zp(0x14); a.sta_abs(0x2006);
    a.lda_zp(0x10); a.and_imm(0x3F); a.sta_abs(0x2007);
    // Update 2 palette entries safely (0x11..0x2C range, avoiding 0x0D)
    a.lda_imm(0x3F); a.sta_abs(0x2006);
    a.lda_imm(0x01); a.sta_abs(0x2006);
    a.lda_zp(0x11); a.and_imm(0x0B); a.ora_imm(0x21); a.sta_abs(0x2007);
    a.lda_zp(0x12); a.and_imm(0x0B); a.ora_imm(0x11); a.sta_abs(0x2007);
    // Restore scroll & PPUCTRL
    a.bit_abs(0x2002);
    a.lda_zp(0x15); a.sta_abs(0x2005);
    a.lda_zp(0x16); a.sta_abs(0x2005);
    a.lda_imm(0x88); a.sta_abs(0x2000);
    // Advance frame counter & wake main loop
    a.inc_zp(0x14);
    a.lda_imm(0x01); a.sta_zp(0x17);
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla();
    a.rti();

    // ── IRQ Handler ────────────────────────────────────────────────────────
    let irq_pc = a.pc();
    a.rti();

    let prg = a.finalize(nmi_pc, reset_pc, irq_pc);

    // 8 KiB CHR-ROM: tile 0 blank, tiles 1..511 seeded distinct 2bpp patterns
    let mut chr = vec![0u8; 8192];
    for tile in 1..512usize {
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

    // Assemble iNES 1.0 ROM: 16B header + 16KB PRG + 8KB CHR = 24592 bytes
    let mut rom = Vec::with_capacity(16 + prg.len() + chr.len());
    rom.extend_from_slice(&[
        b'N', b'E', b'S', 0x1A,
        1,          // 1 x 16 KiB PRG-ROM
        1,          // 1 x 8 KiB CHR-ROM
        mirroring,  // Mapper 0 + mirroring
        0,          // Flags 7
        0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    rom.extend_from_slice(&prg);
    rom.extend_from_slice(&chr);

    // Generate matching seeded controller-1 input replay
    let mut replay = InputReplay::new();
    let mut f = 0u32;
    while f < frames {
        let dur = ((rng.next_u8() & 0x07) as u32) + 2;
        let mask = rng.next_u8() as u16;
        replay = replay.at(f, mask);
        f = f.saturating_add(dur);
    }

    CanaryCase {
        id: format!("canary-{index}"),
        rom,
        replay,
        frames,
    }
}
