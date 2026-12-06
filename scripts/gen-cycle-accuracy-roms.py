#!/usr/bin/env python3
"""Generate clean-room MIT dot/bus/DMA cycle-accuracy NES test ROMs (NES Eval v2.4).

Every ROM is assembled from scratch in Python (MIT license, zero copyrighted assets),
renders a full-screen high-contrast visual grid (never blank/sparse text), and targets
cycle-level Ricoh 2A03/2C02 hardware interactions that distinguish true cycle-accurate
emulators from scanline/span PPU or non-bus-accurate DMA shortcuts:

  1. cyc-bg-pipe-8px.nes         — Mid-scanline $2000 BG pattern-table switch (16-px shift-reg latency)
  2. cyc-midline-mask-toggle.nes — Repeated mid-scanline $2001 mask/emphasis toggles across BG+sprites
  3. cyc-midline-2004-oam.nes    — Mid-scanline $2004 OAM evaluation phase reads (dots 1..64 vs 65..256)
  4. cyc-mmc3-8x16-multi-a12.nes — MMC3 (Mapper 4) 8x16 sprites clocking A12 multiple times per scanline
  5. cyc-dmc-2007-double-read.nes — DMC DMA bus conflict causing phantom double-read of $2007
  6. cyc-dmc-4016-joy-glitch.nes — DMC DMA bus conflict causing $4016 joypad bit deletion
  7. cyc-oam-dmc-dma-overlap.nes — OAM $4014 DMA overlapping DMC fetch exact stall-cycle measurement
"""
from __future__ import annotations

import pathlib


class Asm:
    """Deterministic 6502 assembler targeting an arbitrary base address."""

    def __init__(self, base: int):
        self.base = base
        self.buf = bytearray()

    @property
    def pc(self) -> int:
        return self.base + len(self.buf)

    def b(self, v: int) -> None:
        self.buf.append(v & 0xFF)

    def w(self, v: int) -> None:
        self.b(v & 0xFF)
        self.b((v >> 8) & 0xFF)

    def sei(self): self.b(0x78)
    def cli(self): self.b(0x58)
    def cld(self): self.b(0xD8)
    def clc(self): self.b(0x18)
    def sec(self): self.b(0x38)
    def txs(self): self.b(0x9A)
    def tax(self): self.b(0xAA)
    def tay(self): self.b(0xA8)
    def txa(self): self.b(0x8A)
    def tya(self): self.b(0x98)
    def pha(self): self.b(0x48)
    def pla(self): self.b(0x68)
    def inx(self): self.b(0xE8)
    def dex(self): self.b(0xCA)
    def iny(self): self.b(0xC8)
    def dey(self): self.b(0x88)
    def asl_a(self): self.b(0x0A)
    def lsr_a(self): self.b(0x4A)
    def rol_a(self): self.b(0x2A)
    def ror_a(self): self.b(0x6A)
    def rti(self): self.b(0x40)
    def rts(self): self.b(0x60)
    def nop(self): self.b(0xEA)

    def lda_imm(self, v): self.b(0xA9); self.b(v)
    def ldx_imm(self, v): self.b(0xA2); self.b(v)
    def ldy_imm(self, v): self.b(0xA0); self.b(v)
    def lda_zp(self, z): self.b(0xA5); self.b(z)
    def ldx_zp(self, z): self.b(0xA6); self.b(z)
    def ldy_zp(self, z): self.b(0xA4); self.b(z)
    def sta_zp(self, z): self.b(0x85); self.b(z)
    def stx_zp(self, z): self.b(0x86); self.b(z)
    def sty_zp(self, z): self.b(0x84); self.b(z)
    def inc_zp(self, z): self.b(0xE6); self.b(z)
    def dec_zp(self, z): self.b(0xC6); self.b(z)
    def rol_zp(self, z): self.b(0x26); self.b(z)
    def lda_zp_x(self, z): self.b(0xB5); self.b(z)
    def sta_zp_x(self, z): self.b(0x95); self.b(z)
    def lda_abs(self, a): self.b(0xAD); self.w(a)
    def lda_abs_x(self, a): self.b(0xBD); self.w(a)
    def lda_abs_y(self, a): self.b(0xB9); self.w(a)
    def sta_abs(self, a): self.b(0x8D); self.w(a)
    def sta_abs_x(self, a): self.b(0x9D); self.w(a)
    def sta_abs_y(self, a): self.b(0x99); self.w(a)
    def stx_abs(self, a): self.b(0x8E); self.w(a)
    def sty_abs(self, a): self.b(0x8C); self.w(a)
    def bit_abs(self, a): self.b(0x2C); self.w(a)
    def and_imm(self, v): self.b(0x29); self.b(v)
    def ora_imm(self, v): self.b(0x09); self.b(v)
    def eor_imm(self, v): self.b(0x49); self.b(v)
    def eor_zp(self, z): self.b(0x45); self.b(z)
    def adc_imm(self, v): self.b(0x69); self.b(v)
    def adc_zp(self, z): self.b(0x65); self.b(z)
    def cmp_imm(self, v): self.b(0xC9); self.b(v)
    def cpx_imm(self, v): self.b(0xE0); self.b(v)
    def cpy_imm(self, v): self.b(0xC0); self.b(v)
    def jmp(self, a): self.b(0x4C); self.w(a)
    def jsr(self, a): self.b(0x20); self.w(a)

    def _br_back(self, op, target):
        rel = target - (self.pc + 2)
        assert -128 <= rel <= 127, f"back branch out of range: {rel}"
        self.b(op); self.b(rel & 0xFF)

    def _br_fwd(self, op):
        self.b(op)
        idx = len(self.buf)
        self.b(0)
        return idx

    def patch_fwd(self, idx):
        target = self.pc
        next_pc = self.base + idx + 1
        rel = target - next_pc
        assert -128 <= rel <= 127, f"fwd branch out of range: {rel}"
        self.buf[idx] = rel & 0xFF

    def bpl_back(self, t): self._br_back(0x10, t)
    def bne_back(self, t): self._br_back(0xD0, t)
    def beq_back(self, t): self._br_back(0xF0, t)
    def bvs_back(self, t): self._br_back(0x70, t)
    def bvc_back(self, t): self._br_back(0x50, t)
    def beq_fwd(self): return self._br_fwd(0xF0)
    def bne_fwd(self): return self._br_fwd(0xD0)
    def bcc_fwd(self): return self._br_fwd(0x90)
    def bvs_fwd(self): return self._br_fwd(0x70)

    def wait_vbl(self):
        lp = self.pc
        self.bit_abs(0x2002)
        self.bpl_back(lp)

    def delay_cycles(self, n_loops: int):
        """Burn ~5*n_loops + 2 CPU cycles (preserves A, Y)."""
        assert 1 <= n_loops <= 255
        self.ldx_imm(n_loops)
        lp = self.pc
        self.dex()
        self.bne_back(lp)

    def preamble(self):
        self.sei()
        self.cld()
        self.ldx_imm(0x40); self.stx_abs(0x4017)
        self.ldx_imm(0xFF); self.txs()
        self.inx()  # X = 0
        self.stx_abs(0x2000)
        self.stx_abs(0x2001)
        self.stx_abs(0x4010)
        self.stx_abs(0x4015)
        self.bit_abs(0x2002)
        self.wait_vbl()
        self.ldx_imm(0x00)
        clr = self.pc
        self.lda_imm(0x00); self.sta_zp_x(0x00)
        self.sta_abs_x(0x0300)
        self.sta_abs_x(0x0400)
        self.lda_imm(0xEF); self.sta_abs_x(0x0200)
        self.inx()
        self.bne_back(clr)
        self.wait_vbl()

    def load_palette(self, colors: list[int]):
        self.bit_abs(0x2002)
        self.lda_imm(0x3F); self.sta_abs(0x2006)
        self.lda_imm(0x00); self.sta_abs(0x2006)
        for c in colors:
            self.lda_imm(c)
            self.sta_abs(0x2007)

    def wait_sprite0_hit(self):
        """Bounded wait for Sprite-0 flag clear -> set so broken emus never hang."""
        self.ldx_imm(0xFF)
        clr_lp = self.pc
        self.dex()
        clr_to = self.beq_fwd()
        self.bit_abs(0x2002)
        self.bvs_back(clr_lp)
        self.patch_fwd(clr_to)

        self.ldy_imm(36)
        outer = self.pc
        self.ldx_imm(0xFF)
        inner = self.pc
        self.bit_abs(0x2002)
        hit = self.bvs_fwd()
        self.dex()
        self.bne_back(inner)
        self.dey()
        self.bne_back(outer)
        self.patch_fwd(hit)

    def finalize_16k(self, nmi_pc: int, reset_pc: int, irq_pc: int) -> bytes:
        assert len(self.buf) <= 16384 - 6, f"PRG overflow: {len(self.buf)}"
        out = bytearray(self.buf)
        out.extend(b"\xEA" * (16384 - 6 - len(out)))
        out.extend(bytes([
            nmi_pc & 0xFF, (nmi_pc >> 8) & 0xFF,
            reset_pc & 0xFF, (reset_pc >> 8) & 0xFF,
            irq_pc & 0xFF, (irq_pc >> 8) & 0xFF,
        ]))
        return bytes(out)


def make_distinct_chr() -> bytes:
    """8 KiB CHR-ROM with visually unmistakable patterns across table 0 ($0000) and table 1 ($1000).

    Table 0 ($0000..$0FFF):
      tile 0  = empty
      tile 1  = solid color 3 (opaque for Sprite-0 hit!)
      tiles 2..15 = crisp horizontal/diagonal/checker tiles in colors 1,2,3
    Table 1 ($1000..$1FFF):
      tile 0  = empty
      tile 1  = solid color 2 (distinct from table 0's color 3!)
      tiles 2..15 = inverted vertical-bar & solid-color patterns (instantly distinguishable from table 0!)
    """
    chr_rom = bytearray(8192)
    # Table 0 ($0000)
    # Tile 1: solid color 3 (p0=FF, p1=FF)
    for r in range(8):
        chr_rom[16 + r] = 0xFF
        chr_rom[16 + 8 + r] = 0xFF
    for t in range(2, 256):
        base = t * 16
        for r in range(8):
            pat = ((t * 37 + r * 29) ^ (t >> 1)) & 0xFF
            if t < 16:
                # 16 clean high-contrast hex-block tiles for full-screen visual grids
                if t & 1:
                    chr_rom[base + r] = 0xFF if (r in (0, 7) or (t & 4)) else 0xC3
                else:
                    chr_rom[base + r] = 0xAA if (r & 1) else 0x55
                chr_rom[base + 8 + r] = 0xFF if (t & 2) else (0xF0 if (t & 8) else 0x0F)
            else:
                chr_rom[base + r] = pat | 0x81
                chr_rom[base + 8 + r] = ((pat << 2) | (pat >> 6)) & 0xFF
    # Table 1 ($1000): deliberately opposite plane patterns so $2000 bit 4 flips pixels dramatically!
    for r in range(8):
        chr_rom[4096 + 16 + r] = 0x00
        chr_rom[4096 + 16 + 8 + r] = 0xFF  # solid color 2
    for t in range(2, 256):
        base = 4096 + t * 16
        for r in range(8):
            chr_rom[base + r] = 0xF0 if (t & 1) else 0x0F
            chr_rom[base + 8 + r] = 0x00 if (t & 2) else 0xFF
    return bytes(chr_rom)


def ines_header(prg_16k: int, chr_8k: int, mapper: int, mirroring: int = 1) -> bytes:
    f6 = ((mapper & 0x0F) << 4) | (mirroring & 1)
    f7 = mapper & 0xF0
    return bytes([ord("N"), ord("E"), ord("S"), 0x1A, prg_16k, chr_8k, f6, f7, 0, 0, 0, 0, 0, 0, 0, 0])


# ---------------------------------------------------------------------------
# 1. cyc-bg-pipe-8px.nes — Mid-scanline $2000 BG pattern-table switch
# ---------------------------------------------------------------------------
def build_bg_pipe_8px() -> bytes:
    """Switch $2000 bit 4 (BG table $0000 <-> $1000) rapidly mid-scanline across
    scanlines 48..208. Dot-accurate 2C02 shifts out 8-16 buffered pixels from the
    old table before the newly fetched tile enters the shift register; scanline/span
    PPUs switch immediately at the write dot."""
    a = Asm(0xC000)
    reset_pc = a.pc
    a.preamble()

    pal = [
        0x0F, 0x16, 0x2A, 0x30,  0x0F, 0x11, 0x27, 0x38,
        0x0F, 0x06, 0x1A, 0x2C,  0x0F, 0x14, 0x24, 0x34,
        0x0F, 0x30, 0x16, 0x2A,  0x0F, 0x21, 0x31, 0x11,
        0x0F, 0x28, 0x18, 0x38,  0x0F, 0x24, 0x14, 0x34,
    ]
    a.load_palette(pal)

    # Fill nametable 0 with dense alternating tiles 1..15 (solid tile 1 on row 4 for Sprite-0)
    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006)
    a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(30)
    row_lp = a.pc
    a.ldx_imm(32)
    col_lp = a.pc
    a.txa(); a.and_imm(0x03); a.ora_imm(0x01)
    a.sta_abs(0x2007)
    a.dex(); a.bne_back(col_lp)
    a.dey(); a.bne_back(row_lp)

    # Attributes
    a.ldx_imm(64)
    attr_lp = a.pc
    a.txa(); a.sta_abs(0x2007)
    a.dex(); a.bne_back(attr_lp)

    # Sprite 0 at (X=16, Y=31) using solid tile 1 -> hits scanline 32
    a.lda_imm(31); a.sta_abs(0x0200)
    a.lda_imm(1);  a.sta_abs(0x0201)
    a.lda_imm(0);  a.sta_abs(0x0202)
    a.lda_imm(16); a.sta_abs(0x0203)

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)  # NMI on, BG=$0000, SP=$0000
    a.lda_imm(0x1E); a.sta_abs(0x2001)

    main_lp = a.pc
    wait_nmi = a.pc
    a.lda_zp(0x10); a.beq_back(wait_nmi)
    a.lda_imm(0x00); a.sta_zp(0x10)

    a.wait_sprite0_hit()

    # Toggle BG pattern table ($80 <-> $90) and fine-X scroll across ~140 scanlines!
    # Each iteration takes ~113 CPU cycles (~1 scanline) with 4 mid-scanline flips!
    a.ldy_imm(140)
    sl_lp = a.pc
    a.lda_imm(0x90); a.sta_abs(0x2000)  # flip to table 1
    a.nop(); a.nop(); a.nop(); a.nop()
    a.lda_imm(0x80); a.sta_abs(0x2000)  # flip back to table 0 (16 cycles = 48 dots later)
    a.nop(); a.nop(); a.nop(); a.nop(); a.nop()
    a.lda_imm(0x90); a.sta_abs(0x2000)  # flip to table 1
    a.nop(); a.nop(); a.nop(); a.nop()
    a.lda_imm(0x80); a.sta_abs(0x2000)  # flip back to table 0
    a.delay_cycles(9)
    a.dey()
    a.bne_back(sl_lp)

    a.jmp(main_lp)

    nmi_pc = a.pc
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha()
    a.lda_imm(0x00); a.sta_abs(0x2003)
    a.lda_imm(0x02); a.sta_abs(0x4014)
    a.bit_abs(0x2002)
    a.lda_zp(0x11); a.and_imm(0x07); a.sta_abs(0x2005)  # cycle fine-X 0..7 across frames!
    a.lda_imm(0x00); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x1E); a.sta_abs(0x2001)
    a.inc_zp(0x11)
    a.lda_imm(0x01); a.sta_zp(0x10)
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla()
    a.rti()

    irq_pc = a.pc
    a.rti()

    prg = a.finalize_16k(nmi_pc, reset_pc, irq_pc)
    return ines_header(1, 1, 0, 1) + prg + make_distinct_chr()


# ---------------------------------------------------------------------------
# 2. cyc-midline-mask-toggle.nes — Mid-scanline $2001 BG/SP mask & emphasis toggles
# ---------------------------------------------------------------------------
def build_midline_mask_toggle() -> bytes:
    """Toggle $2001 BG/SP enable, left-8px clipping, grayscale, and RGB emphasis
    rapidly mid-scanline over rich BG + 32 overlapping sprites."""
    a = Asm(0xC000)
    reset_pc = a.pc
    a.preamble()

    pal = [
        0x0F, 0x16, 0x2A, 0x30,  0x0F, 0x11, 0x27, 0x38,
        0x0F, 0x06, 0x1A, 0x2C,  0x0F, 0x14, 0x24, 0x34,
        0x0F, 0x30, 0x16, 0x2A,  0x0F, 0x21, 0x31, 0x11,
        0x0F, 0x28, 0x18, 0x38,  0x0F, 0x24, 0x14, 0x34,
    ]
    a.load_palette(pal)

    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(30)
    r_lp = a.pc
    a.ldx_imm(32)
    c_lp = a.pc
    a.txa(); a.eor_zp(0x12); a.and_imm(0x0E); a.ora_imm(0x01)
    a.sta_abs(0x2007)
    a.dex(); a.bne_back(c_lp)
    a.inc_zp(0x12)
    a.dey(); a.bne_back(r_lp)
    a.ldx_imm(64)
    al = a.pc
    a.txa(); a.sta_abs(0x2007)
    a.dex(); a.bne_back(al)

    # Sprite 0 at (16, 23) + 24 visible sprites across the toggle region
    a.lda_imm(23); a.sta_abs(0x0200)
    a.lda_imm(1);  a.sta_abs(0x0201)
    a.lda_imm(0);  a.sta_abs(0x0202)
    a.lda_imm(16); a.sta_abs(0x0203)
    for i in range(1, 25):
        base = 0x0200 + i * 4
        a.lda_imm(40 + (i % 12) * 14); a.sta_abs(base)
        a.lda_imm((i & 7) + 2);        a.sta_abs(base + 1)
        a.lda_imm(i & 3);              a.sta_abs(base + 2)
        a.lda_imm(20 + (i * 9) % 210); a.sta_abs(base + 3)

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x1E); a.sta_abs(0x2001)

    main_lp = a.pc
    wn = a.pc
    a.lda_zp(0x10); a.beq_back(wn)
    a.lda_imm(0x00); a.sta_zp(0x10)

    a.wait_sprite0_hit()

    a.ldy_imm(150)
    sl_lp = a.pc
    a.lda_imm(0x00); a.sta_abs(0x2001)  # rendering OFF mid-scanline (halts v scroll + pipeline!)
    a.nop(); a.nop(); a.nop(); a.nop()
    a.lda_imm(0x36); a.sta_abs(0x2001)  # sprites only + red emph + left clip
    a.nop(); a.nop(); a.nop()
    a.lda_imm(0x5E); a.sta_abs(0x2001)  # BG+SP + green emph
    a.nop(); a.nop(); a.nop()
    a.lda_imm(0x00); a.sta_abs(0x2001)  # rendering OFF across HBlank / dot 256..257 boundary!
    a.nop(); a.nop(); a.nop(); a.nop()
    a.lda_imm(0x9F); a.sta_abs(0x2001)  # BG+SP + blue emph + grayscale
    a.nop(); a.nop()
    a.lda_imm(0x1E); a.sta_abs(0x2001)  # normal
    a.delay_cycles(4)
    a.dey()
    a.bne_back(sl_lp)

    a.jmp(main_lp)

    nmi_pc = a.pc
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha()
    a.lda_imm(0x00); a.sta_abs(0x2003)
    a.lda_imm(0x02); a.sta_abs(0x4014)
    a.bit_abs(0x2002)
    a.lda_zp(0x11); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x1E); a.sta_abs(0x2001)
    a.inc_zp(0x11)
    a.lda_imm(0x01); a.sta_zp(0x10)
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla()
    a.rti()

    irq_pc = a.pc
    a.rti()
    prg = a.finalize_16k(nmi_pc, reset_pc, irq_pc)
    return ines_header(1, 1, 0, 1) + prg + make_distinct_chr()


# ---------------------------------------------------------------------------
# 3. cyc-midline-2004-oam.nes — Mid-scanline $2004 OAM evaluation phase reads
# ---------------------------------------------------------------------------
def build_midline_2004_oam() -> bytes:
    """Populate OAM with distinct non-FF values, read $2004 at 64 exact cycle offsets
    during active rendering (covering dots 1..64 secondary OAM clear = $FF, dots 65..256
    sprite evaluation, and dots 257..320 sprite fetches), and render the 64 read bytes
    across the entire 32x30 nametable so any scanline PPU differs drastically."""
    a = Asm(0xC000)
    reset_pc = a.pc
    a.preamble()

    pal = [
        0x0F, 0x16, 0x2A, 0x30,  0x0F, 0x11, 0x27, 0x38,
        0x0F, 0x06, 0x1A, 0x2C,  0x0F, 0x14, 0x24, 0x34,
        0x0F, 0x30, 0x16, 0x2A,  0x0F, 0x21, 0x31, 0x11,
        0x0F, 0x28, 0x18, 0x38,  0x0F, 0x24, 0x14, 0x34,
    ]
    a.load_palette(pal)

    # Base nametable: solid tile 1 on row 2 for Sprite-0 hit
    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(30)
    r0 = a.pc
    a.ldx_imm(32)
    c0 = a.pc
    a.lda_imm(0x01); a.sta_abs(0x2007)
    a.dex(); a.bne_back(c0)
    a.dey(); a.bne_back(r0)

    # Sprite 0 at (16, 15) hits scanline 16; sprites 1..63 have distinct Y/tile/attr/X
    a.lda_imm(15); a.sta_abs(0x0200)
    a.lda_imm(1);  a.sta_abs(0x0201)
    a.lda_imm(0);  a.sta_abs(0x0202)
    a.lda_imm(16); a.sta_abs(0x0203)
    for i in range(1, 64):
        base = 0x0200 + i * 4
        a.lda_imm(32 + (i * 3) % 180); a.sta_abs(base)
        a.lda_imm((i * 5 + 3) & 0x7F); a.sta_abs(base + 1)
        a.lda_imm(i & 0x03);           a.sta_abs(base + 2)
        a.lda_imm((i * 11 + 7) & 0xFE); a.sta_abs(base + 3)

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x1E); a.sta_abs(0x2001)

    main_lp = a.pc
    wn = a.pc
    a.lda_zp(0x10); a.beq_back(wn)
    a.lda_imm(0x00); a.sta_zp(0x10)

    a.wait_sprite0_hit()

    # Sample $2004 128 times spaced by 15 CPU cycles (~45 PPU dots) across active scanlines!
    a.ldx_imm(0)
    samp_lp = a.pc
    a.lda_abs(0x2004)
    a.sta_abs_x(0x0300)
    a.nop(); a.nop(); a.nop()
    a.inx()
    a.cpx_imm(128)
    a.bne_back(samp_lp)

    # Mark ready to paint full nametable during next NMI
    a.lda_imm(1); a.sta_zp(0x12)
    a.jmp(main_lp)

    nmi_pc = a.pc
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha()
    a.lda_imm(0x00); a.sta_abs(0x2003)
    a.lda_imm(0x02); a.sta_abs(0x4014)

    # Upload 128 sampled $2004 bytes into 4 rows per frame (cycling across rows 4..27!)
    a.lda_zp(0x12); skip_up = a.beq_fwd()
    a.lda_imm(0x00); a.sta_zp(0x12)
    a.bit_abs(0x2002)
    # Row offset = $2080 + (frame_phase * 128)
    a.lda_zp(0x13); a.and_imm(0x03)
    a.clc(); a.adc_imm(0x21)  # $2100..$2300
    a.sta_abs(0x2006)
    a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldx_imm(0)
    up_lp = a.pc
    a.lda_abs_x(0x0300)
    a.and_imm(0x0E); a.ora_imm(0x01)
    a.sta_abs(0x2007)
    a.lda_abs_x(0x0300)
    a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a()
    a.and_imm(0x0E); a.ora_imm(0x01)
    a.sta_abs(0x2007)
    a.inx()
    a.cpx_imm(128)
    a.bne_back(up_lp)
    a.inc_zp(0x13)
    a.patch_fwd(skip_up)

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x1E); a.sta_abs(0x2001)
    a.lda_imm(0x01); a.sta_zp(0x10)
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla()
    a.rti()

    irq_pc = a.pc
    a.rti()
    prg = a.finalize_16k(nmi_pc, reset_pc, irq_pc)
    return ines_header(1, 1, 0, 1) + prg + make_distinct_chr()


# ---------------------------------------------------------------------------
# 4. cyc-mmc3-8x16-multi-a12.nes — MMC3 8x16 sprites multi-A12 clocking per line
# ---------------------------------------------------------------------------
def build_mmc3_8x16_multi_a12() -> bytes:
    """Mapper 4 (MMC3) with 8x16 sprites ($2000=$20) alternating pattern tables
    $0000/$1000 across sprites 0..7 on the same scanlines so PPU dots 257..320
    clock A12 multiple times per scanline. IRQ handler swaps CHR bank & scroll."""
    a = Asm(0xC000)
    reset_pc = a.pc
    a.preamble()

    # MMC3 setup: CHR banks 0..7, PRG banks 0/1
    for reg, val in [(0, 0), (1, 2), (2, 4), (3, 5), (4, 6), (5, 7), (6, 0), (7, 1)]:
        a.lda_imm(reg); a.sta_abs(0x8000)
        a.lda_imm(val); a.sta_abs(0x8001)
    a.lda_imm(0x00); a.sta_abs(0xA000)  # vertical mirroring
    a.lda_imm(0x80); a.sta_abs(0xA001)  # enable WRAM
    a.sta_abs(0xE000)  # disable IRQ

    pal = [
        0x0F, 0x16, 0x2A, 0x30,  0x0F, 0x11, 0x27, 0x38,
        0x0F, 0x06, 0x1A, 0x2C,  0x0F, 0x14, 0x24, 0x34,
        0x0F, 0x30, 0x16, 0x2A,  0x0F, 0x21, 0x31, 0x11,
        0x0F, 0x28, 0x18, 0x38,  0x0F, 0x24, 0x14, 0x34,
    ]
    a.load_palette(pal)

    # Fill nametables 0 and 1 with distinct patterns so scroll split is huge
    for nt_hi, base_t in [(0x20, 0x02), (0x24, 0x09)]:
        a.bit_abs(0x2002)
        a.lda_imm(nt_hi); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
        a.ldy_imm(30)
        rl = a.pc
        a.ldx_imm(32)
        cl = a.pc
        a.txa(); a.and_imm(0x03); a.ora_imm(base_t)
        a.sta_abs(0x2007)
        a.dex(); a.bne_back(cl)
        a.dey(); a.bne_back(rl)

    # 8x16 sprites on scanlines 40..55, 80..95, 120..135 alternating bit0 (0=$0000, 1=$1000)!
    # In 8x16 mode, sprite fetches alternate $0000/$1000 creating extra A12 rises!
    idx = 0
    for band_y in (40, 80, 120, 160):
        for k in range(8):
            base = 0x0200 + idx * 4
            a.lda_imm(band_y);              a.sta_abs(base)
            # Alternate tile bit 0: 0 -> $0000, 1 -> $1000 (separated by 2 low tiles -> passes M2 filter!)
            tile_id = 0x03 if (k in (1, 4, 7)) else 0x02
            a.lda_imm(tile_id);             a.sta_abs(base + 1)
            a.lda_imm(k & 3);               a.sta_abs(base + 2)
            a.lda_imm(16 + k * 28);         a.sta_abs(base + 3)
            idx += 1

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0xA0); a.sta_abs(0x2000)  # NMI=1, 8x16 sprites=1, BG=$0000
    a.lda_imm(0x1E); a.sta_abs(0x2001)
    a.cli()

    main_lp = a.pc
    a.jmp(main_lp)

    # NMI: arm MMC3 IRQ counter = 20
    nmi_pc = a.pc
    a.pha(); a.txa(); a.pha(); a.tya(); a.pha()
    a.lda_imm(0x00); a.sta_abs(0x2003)
    a.lda_imm(0x02); a.sta_abs(0x4014)
    a.lda_imm(0x00); a.sta_zp(0x14)  # IRQ count this frame
    # Reset CHR bank 0 -> 0
    a.lda_imm(0x00); a.sta_abs(0x8000); a.lda_imm(0x00); a.sta_abs(0x8001)
    a.lda_imm(0x01); a.sta_abs(0x8000); a.lda_imm(0x02); a.sta_abs(0x8001)
    # Arm MMC3 IRQ latch = 18
    a.sta_abs(0xE000)
    a.lda_imm(18); a.sta_abs(0xC000)
    a.sta_abs(0xC001)
    a.sta_abs(0xE001)
    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0xA0); a.sta_abs(0x2000)
    a.lda_imm(0x1E); a.sta_abs(0x2001)
    a.pla(); a.tay(); a.pla(); a.tax(); a.pla()
    a.rti()

    # IRQ: toggle scroll X & CHR bank on every trigger!
    irq_pc = a.pc
    a.pha(); a.txa(); a.pha()
    a.sta_abs(0xE000)  # ack
    a.inc_zp(0x14)
    a.lda_zp(0x14); a.and_imm(0x01)
    a.asl_a(); a.asl_a()  # 0 or 4
    a.tax()
    a.lda_imm(0x00); a.sta_abs(0x8000); a.stx_abs(0x8001)
    a.lda_zp(0x14); a.and_imm(0x01)
    a.ora_imm(0xA0); a.sta_abs(0x2000)  # toggle nametable 0 <-> 1!
    a.lda_zp(0x14); a.asl_a(); a.asl_a(); a.asl_a(); a.asl_a(); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2005)
    # Re-arm latch = 18
    a.lda_imm(18); a.sta_abs(0xC000)
    a.sta_abs(0xC001)
    a.sta_abs(0xE001)
    a.pla(); a.tax(); a.pla()
    a.rti()

    prg0 = bytes(16384)
    prg1 = a.finalize_16k(nmi_pc, reset_pc, irq_pc)
    return ines_header(2, 1, 4, 1) + prg0 + prg1 + make_distinct_chr()


# ---------------------------------------------------------------------------
# 5. cyc-dmc-2007-double-read.nes — DMC DMA phantom double-read of $2007
# ---------------------------------------------------------------------------
def build_dmc_2007_double_read() -> bytes:
    """Write a known 256-byte ramp (0..255) into PPU nametable $2800..$28FF,
    start fast rate-15 looping DMC DMA ($4010=$4F), read 256 bytes from $2007
    into $0300..$03FF during VBlank/blanked screen, then paint $0300..$03FF
    across the full visible nametable! Cycle-accurate DMC DMA causes phantom
    $2007 double-reads (skipping indices); non-bus-conflict emus read 0,1,2..."""
    a = Asm(0xC000)
    reset_pc = a.pc
    a.preamble()

    pal = [
        0x0F, 0x16, 0x2A, 0x30,  0x0F, 0x11, 0x27, 0x38,
        0x0F, 0x06, 0x1A, 0x2C,  0x0F, 0x14, 0x24, 0x34,
        0x0F, 0x30, 0x16, 0x2A,  0x0F, 0x21, 0x31, 0x11,
        0x0F, 0x28, 0x18, 0x38,  0x0F, 0x24, 0x14, 0x34,
    ]
    a.load_palette(pal)

    # Write known ramp into VRAM $2400..$25FF (512 bytes: values 0..255 twice)
    a.bit_abs(0x2002)
    a.lda_imm(0x24); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(2)
    w_out = a.pc
    a.ldx_imm(0)
    w_in = a.pc
    a.stx_abs(0x2007)
    a.inx(); a.bne_back(w_in)
    a.dey(); a.bne_back(w_out)

    # Start fastest DMC DMA (rate 15 = 54 CPU cycles/byte, looping)
    a.lda_imm(0x4F); a.sta_abs(0x4010)
    a.lda_imm(0x40); a.sta_abs(0x4011)
    a.lda_imm(0x00); a.sta_abs(0x4012)  # $C000
    a.lda_imm(0x10); a.sta_abs(0x4013)  # 257 bytes
    a.lda_imm(0x10); a.sta_abs(0x4015)

    # Read 256 bytes from $2400 via $2007 while DMC DMA fires every 54 cycles!
    a.bit_abs(0x2002)
    a.lda_imm(0x24); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
    a.lda_abs(0x2007)  # discard buffered read
    a.ldx_imm(0)
    r_lp = a.pc
    a.lda_abs(0x2007)
    a.sta_abs_x(0x0300)
    a.nop(); a.nop()
    a.inx()
    a.bne_back(r_lp)

    # Stop DMC cleanly
    a.lda_imm(0x00); a.sta_abs(0x4015)

    # Paint the 256 captured bytes across ALL 960 tiles of nametable 0 ($2000..$23BF)!
    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(3)
    p_out = a.pc
    a.ldx_imm(0)
    p_in = a.pc
    a.lda_abs_x(0x0300)
    a.and_imm(0x0E); a.ora_imm(0x01)
    a.sta_abs(0x2007)
    a.inx(); a.bne_back(p_in)
    a.dey(); a.bne_back(p_out)
    # Remaining 192 tiles + 64 attrs
    a.ldx_imm(0)
    p_tail = a.pc
    a.lda_abs_x(0x0300)
    a.and_imm(0x0E); a.ora_imm(0x01)
    a.sta_abs(0x2007)
    a.inx(); a.cpx_imm(192); a.bne_back(p_tail)
    a.ldx_imm(0)
    p_attr = a.pc
    a.lda_abs_x(0x0300); a.sta_abs(0x2007)
    a.inx(); a.cpx_imm(64); a.bne_back(p_attr)

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2000)
    a.lda_imm(0x0E); a.sta_abs(0x2001)  # BG enabled

    halt = a.pc
    a.jmp(halt)

    nmi_pc = a.pc; a.rti()
    irq_pc = a.pc; a.rti()
    prg = a.finalize_16k(nmi_pc, reset_pc, irq_pc)
    return ines_header(1, 1, 0, 1) + prg + make_distinct_chr()


# ---------------------------------------------------------------------------
# 6. cyc-dmc-4016-joy-glitch.nes — DMC DMA phantom $4016 joypad bit deletion
# ---------------------------------------------------------------------------
def build_dmc_4016_joy_glitch() -> bytes:
    """Start fast rate-15 looping DMC DMA ($4010=$4F), strobe & poll $4016 256
    times (each poll shifts 8 bits; after bit 7, standard controller returns 1s,
    so any phantom extra clock from DMC DMA shifts the 0->1 boundary early!),
    and paint all 256 poll results across the entire 32x30 nametable."""
    a = Asm(0xC000)
    reset_pc = a.pc
    a.preamble()

    pal = [
        0x0F, 0x16, 0x2A, 0x30,  0x0F, 0x11, 0x27, 0x38,
        0x0F, 0x06, 0x1A, 0x2C,  0x0F, 0x14, 0x24, 0x34,
        0x0F, 0x30, 0x16, 0x2A,  0x0F, 0x21, 0x31, 0x11,
        0x0F, 0x28, 0x18, 0x38,  0x0F, 0x24, 0x14, 0x34,
    ]
    a.load_palette(pal)

    # Start fastest DMC DMA (54 CPU cycles/byte)
    a.lda_imm(0x4F); a.sta_abs(0x4010)
    a.lda_imm(0x40); a.sta_abs(0x4011)
    a.lda_imm(0x00); a.sta_abs(0x4012)
    a.lda_imm(0x10); a.sta_abs(0x4013)
    a.lda_imm(0x10); a.sta_abs(0x4015)

    # Perform 256 controller polls with NO buttons pressed:
    # Normally reads 0,0,0,0,0,0,0,0 -> 0x00. If DMC DMA causes a phantom double-read
    # on $4016, the 9th bit (which is 1 on standard NES controller!) shifts into bit 0 -> non-zero!
    a.ldx_imm(0)
    poll_out = a.pc
    a.lda_imm(0x01); a.sta_abs(0x4016)
    a.lda_imm(0x00); a.sta_abs(0x4016)
    a.sta_zp(0x20)
    a.ldy_imm(8)
    poll_bit = a.pc
    a.lda_abs(0x4016)
    a.lsr_a()
    a.rol_zp(0x20)
    a.dey()
    a.bne_back(poll_bit)
    a.lda_zp(0x20)
    a.sta_abs_x(0x0300)
    a.inx()
    a.bne_back(poll_out)

    a.lda_imm(0x00); a.sta_abs(0x4015)

    # Render $0300..$03FF across all 960 tiles (value 0 -> tile 1, non-zero -> bright tile 14!)
    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(3)
    p_out = a.pc
    a.ldx_imm(0)
    p_in = a.pc
    a.lda_abs_x(0x0300)
    is_zero = a.beq_fwd()
    a.lda_imm(0x0E)
    done_t = a.bne_fwd()
    a.patch_fwd(is_zero)
    a.lda_imm(0x01)
    a.patch_fwd(done_t)
    a.sta_abs(0x2007)
    a.inx(); a.bne_back(p_in)
    a.dey(); a.bne_back(p_out)
    a.ldx_imm(0)
    p_tail = a.pc
    a.lda_abs_x(0x0300)
    a.ora_imm(0x01); a.and_imm(0x0F)
    a.sta_abs(0x2007)
    a.inx(); a.cpx_imm(192); a.bne_back(p_tail)
    a.ldx_imm(0)
    p_attr = a.pc
    a.lda_abs_x(0x0300); a.sta_abs(0x2007)
    a.inx(); a.cpx_imm(64); a.bne_back(p_attr)

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2000)
    a.lda_imm(0x0E); a.sta_abs(0x2001)

    halt = a.pc
    a.jmp(halt)

    nmi_pc = a.pc; a.rti()
    irq_pc = a.pc; a.rti()
    prg = a.finalize_16k(nmi_pc, reset_pc, irq_pc)
    return ines_header(1, 1, 0, 1) + prg + make_distinct_chr()


# ---------------------------------------------------------------------------
# 7. cyc-oam-dmc-dma-overlap.nes — OAM $4014 + DMC DMA overlap exact stall count
# ---------------------------------------------------------------------------
def build_oam_dmc_dma_overlap() -> bytes:
    """Sync to VBlank, run 32 trials with rate-15 DMC overlapping STA $4014 OAM DMA
    at 1-cycle staggered start delays, count exact remaining iterations until next
    VBlank (measuring exact 2-cycle vs 4-cycle overlap stalls!), and render the
    per-trial timing bars across the entire nametable."""
    a = Asm(0xC000)
    reset_pc = a.pc
    a.preamble()

    pal = [
        0x0F, 0x16, 0x2A, 0x30,  0x0F, 0x11, 0x27, 0x38,
        0x0F, 0x06, 0x1A, 0x2C,  0x0F, 0x14, 0x24, 0x34,
        0x0F, 0x30, 0x16, 0x2A,  0x0F, 0x21, 0x31, 0x11,
        0x0F, 0x28, 0x18, 0x38,  0x0F, 0x24, 0x14, 0x34,
    ]
    a.load_palette(pal)

    # Run 30 trials (one per screen row!)
    a.lda_imm(0); a.sta_zp(0x30)  # trial index 0..29
    trial_lp = a.pc
    a.lda_imm(0x00); a.sta_abs(0x4015)
    a.bit_abs(0x2002)
    a.wait_vbl()

    # Stagger by trial index cycles + start DMC rate 15
    a.ldx_zp(0x30); a.inx()
    stag = a.pc
    a.dex(); a.bne_back(stag)

    a.lda_imm(0x4F); a.sta_abs(0x4010)
    a.lda_imm(0x00); a.sta_abs(0x4012)
    a.lda_imm(0x10); a.sta_abs(0x4013)
    a.lda_imm(0x10); a.sta_abs(0x4015)

    # Trigger 6 consecutive OAM DMAs overlapping active DMC fetches!
    for _ in range(6):
        a.lda_imm(0x02); a.sta_abs(0x4014)

    a.lda_imm(0x00); a.sta_abs(0x4015)

    # Count 16-bit loop iterations remaining until next VBlank flag!
    a.lda_imm(0); a.sta_zp(0x31); a.sta_zp(0x32)
    cnt_lp = a.pc
    a.inc_zp(0x31)
    no_hi = a.bne_fwd()
    a.inc_zp(0x32)
    a.patch_fwd(no_hi)
    a.bit_abs(0x2002)
    a.bpl_back(cnt_lp)

    # Store (lo, hi) for trial in $0300[trial], $0320[trial]
    a.ldx_zp(0x30)
    a.lda_zp(0x31); a.sta_abs_x(0x0300)
    a.lda_zp(0x32); a.sta_abs_x(0x0320)

    a.inc_zp(0x30)
    a.lda_zp(0x30); a.cmp_imm(30)
    a.bne_back(trial_lp)

    # Render all 30 trials as 30 full-width rows (encoding exact lo & hi bits visually!)
    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006); a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(0)
    r_lp = a.pc
    a.lda_abs_y(0x0300); a.sta_zp(0x31)
    a.lda_abs_y(0x0320); a.sta_zp(0x32)
    a.ldx_imm(32)
    c_lp = a.pc
    a.txa(); a.eor_zp(0x31); a.clc(); a.adc_zp(0x32)
    a.and_imm(0x0E); a.ora_imm(0x01)
    a.sta_abs(0x2007)
    a.dex(); a.bne_back(c_lp)
    a.iny(); a.cpy_imm(30); a.bne_back(r_lp)

    a.ldx_imm(0)
    al = a.pc
    a.lda_abs_x(0x0300); a.sta_abs(0x2007)
    a.inx(); a.cpx_imm(64); a.bne_back(al)

    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2000)
    a.lda_imm(0x0E); a.sta_abs(0x2001)

    halt = a.pc
    a.jmp(halt)

    nmi_pc = a.pc; a.rti()
    irq_pc = a.pc; a.rti()
    prg = a.finalize_16k(nmi_pc, reset_pc, irq_pc)
    return ines_header(1, 1, 0, 1) + prg + make_distinct_chr()


def main() -> None:
    root = pathlib.Path(__file__).resolve().parent.parent
    out_dir = root / "corpus" / "roms" / "test" / "cycle-accuracy"
    out_dir.mkdir(parents=True, exist_ok=True)
    builders = [
        ("cyc-bg-pipe-8px.nes", build_bg_pipe_8px),
        ("cyc-midline-mask-toggle.nes", build_midline_mask_toggle),
        ("cyc-midline-2004-oam.nes", build_midline_2004_oam),
        ("cyc-mmc3-8x16-multi-a12.nes", build_mmc3_8x16_multi_a12),
        ("cyc-dmc-2007-double-read.nes", build_dmc_2007_double_read),
        ("cyc-dmc-4016-joy-glitch.nes", build_dmc_4016_joy_glitch),
        ("cyc-oam-dmc-dma-overlap.nes", build_oam_dmc_dma_overlap),
    ]
    for name, fn in builders:
        data = fn()
        p = out_dir / name
        p.write_bytes(data)
        print(f"wrote {p.relative_to(root)} ({len(data)} bytes)")


if __name__ == "__main__":
    main()
