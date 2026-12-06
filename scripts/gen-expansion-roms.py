#!/usr/bin/env python3
"""Generate 5 clean-room MIT expansion-mapper & expansion-audio NES test ROMs.

Mappers covered (all supported natively by reference/nes-ref.wasm / RustyNES):
  1. ext-axrom-mirroring.nes      — Mapper 7  (AxROM: 32K PRG switch + single-screen A/B)
  2. ext-mmc2-latch.nes           — Mapper 9  (MMC2: PPU $FD/$FE mid-scanline CHR latches + PRG)
  3. ext-mmc5-mult-irq-audio.nes  — Mapper 5  (MMC5: $5205x$5206 mult + scanline IRQ + Pulse 1/2 audio)
  4. ext-vrc6-irq-sawtooth.nes    — Mapper 24 (VRC6: PRG/CHR banking + IRQ split + Pulse/Sawtooth audio)
  5. ext-sunsoft5b-irq-ay.nes     — Mapper 69 (Sunsoft FME-7/5B: banking + CPU IRQ + AY-3-8910 audio)
"""
from __future__ import annotations

import pathlib


class Asm:
    """Minimal deterministic 6502 assembler targeting an arbitrary base address."""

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
    def lda_abs(self, a): self.b(0xAD); self.w(a)
    def lda_abs_x(self, a): self.b(0xBD); self.w(a)
    def lda_abs_y(self, a): self.b(0xB9); self.w(a)
    def sta_abs(self, a): self.b(0x8D); self.w(a)
    def stx_abs(self, a): self.b(0x8E); self.w(a)
    def sty_abs(self, a): self.b(0x8C); self.w(a)
    def bit_abs(self, a): self.b(0x2C); self.w(a)
    def and_imm(self, v): self.b(0x29); self.b(v)
    def ora_imm(self, v): self.b(0x09); self.b(v)
    def ora_zp(self, z): self.b(0x05); self.b(z)
    def eor_imm(self, v): self.b(0x49); self.b(v)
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
    def beq_fwd(self): return self._br_fwd(0xF0)
    def bne_fwd(self): return self._br_fwd(0xD0)
    def bcc_fwd(self): return self._br_fwd(0x90)

    def wait_vbl(self):
        loop = self.pc
        self.bit_abs(0x2002)
        self.bpl_back(loop)

    def silence_2a03(self):
        self.lda_imm(0x00)
        self.sta_abs(0x4015)
        self.lda_imm(0x40)
        self.sta_abs(0x4017)

    def load_palette(self, colors: list[int]):
        self.bit_abs(0x2002)
        self.lda_imm(0x3F); self.sta_abs(0x2006)
        self.lda_imm(0x00); self.sta_abs(0x2006)
        for c in colors:
            self.lda_imm(c)
            self.sta_abs(0x2007)

    def fill_nametable(self, nt_hi: int, base_tile: int, mask: int = 0x0F, step: int = 1):
        """Fill 30x32 nametable at nt_hi<<8 with varied tiles + attributes."""
        self.bit_abs(0x2002)
        self.lda_imm(nt_hi); self.sta_abs(0x2006)
        self.lda_imm(0x00); self.sta_abs(0x2006)
        self.ldy_imm(30)
        self.lda_imm(0x00); self.sta_zp(0x10)
        row_loop = self.pc
        self.ldx_imm(32)
        col_loop = self.pc
        self.txa()
        self.clc(); self.adc_zp(0x10)
        self.and_imm(mask)
        if base_tile:
            self.clc(); self.adc_imm(base_tile)
        self.sta_abs(0x2007)
        self.dex()
        self.bne_back(col_loop)
        self.lda_zp(0x10); self.clc(); self.adc_imm(step); self.sta_zp(0x10)
        self.dey()
        self.bne_back(row_loop)
        # 64 attribute bytes (varied palettes 0..3)
        self.ldx_imm(64)
        attr_loop = self.pc
        self.txa()
        self.and_imm(0x03)
        self.ora_imm(0x50)
        self.sta_abs(0x2007)
        self.dex()
        self.bne_back(attr_loop)


def ines_header(prg_16k: int, chr_8k: int, mapper: int, vertical: bool = True) -> bytes:
    f6 = ((mapper & 0x0F) << 4) | (1 if vertical else 0)
    f7 = mapper & 0xF0
    return bytes([0x4E, 0x45, 0x53, 0x1A, prg_16k, chr_8k, f6, f7, 0, 0, 0, 0, 0, 0, 0, 0])


def make_chr_bank(pattern_seed: int, size: int = 4096) -> bytearray:
    """Create a 4KB/8KB CHR bank with 256 visually distinct geometric 8x8 tiles."""
    chr_data = bytearray(size)
    n_tiles = size // 16
    for t in range(n_tiles):
        for y in range(8):
            if t == 0:
                p0, p1 = 0x00, 0x00
            else:
                v0 = ((t * 17 + y * 29 + pattern_seed * 53) ^ (y << 4) ^ pattern_seed) & 0xFF
                v1 = ((t * 31 + y * 13 + pattern_seed * 97) ^ ((7 - y) << 3)) & 0xFF
                # Keep borders clean so tiles look like crisp geometric patterns
                p0 = v0 | (0x81 if (y in (0, 7)) else 0x00)
                p1 = v1 & (0x7E if (pattern_seed & 1) else 0xFF)
            chr_data[t * 16 + y] = p0
            chr_data[t * 16 + 8 + y] = p1
    return chr_data


def place_vectors(bank: bytearray, nmi: int, reset: int, irq: int) -> None:
    bank[-6] = nmi & 0xFF
    bank[-5] = (nmi >> 8) & 0xFF
    bank[-4] = reset & 0xFF
    bank[-3] = (reset >> 8) & 0xFF
    bank[-2] = irq & 0xFF
    bank[-1] = (irq >> 8) & 0xFF


# ── 1. Mapper 7 (AxROM): 32K PRG switch + single-screen A/B mirroring ──
def build_axrom() -> bytes:
    """2x 32KB PRG banks + 8KB CHR-RAM. Identical code at $8000, distinct data at $F000."""
    banks = []
    for bank_id in (0, 1):
        a = Asm(0x8000)
        reset = a.pc
        a.sei(); a.cld()
        a.ldx_imm(0xFF); a.txs()
        a.lda_imm(0x00); a.sta_abs(0x2000); a.sta_abs(0x2001)
        a.silence_2a03()
        a.wait_vbl(); a.wait_vbl()
        # Select bank 0 + NT A first
        a.lda_imm(0x00); a.sta_abs(0x8000)
        # Upload 32 distinct tiles to CHR-RAM ($0000..$01FF)
        a.bit_abs(0x2002)
        a.lda_imm(0x00); a.sta_abs(0x2006); a.sta_abs(0x2006)
        a.ldx_imm(0)
        chr_loop = a.pc
        a.txa(); a.eor_imm(0x5A); a.sta_abs(0x2007)
        a.txa(); a.asl_a(); a.ora_imm(0x18); a.sta_abs(0x2007)
        a.inx(); a.bne_back(chr_loop)
        # Palette
        a.load_palette([
            0x0F, 0x11, 0x21, 0x31,
            0x0F, 0x16, 0x26, 0x36,
            0x0F, 0x1A, 0x2A, 0x3A,
            0x0F, 0x14, 0x24, 0x34,
        ])
        # Fill NT A ($2000) while mirroring=A (bit4=0)
        a.lda_imm(0x00); a.sta_abs(0x8000)
        a.fill_nametable(0x20, base_tile=1, mask=0x07, step=1)
        # Switch to single-screen NT B (bit4=1) and fill NT B ($2000 maps to NT B!)
        a.lda_imm(0x10); a.sta_abs(0x8000)
        a.fill_nametable(0x20, base_tile=9, mask=0x07, step=3)
        # Init frame counter & start rendering + NMI
        a.lda_imm(0x00); a.sta_zp(0x00); a.sta_abs(0x8000)
        a.lda_imm(0x80); a.sta_abs(0x2000)
        a.lda_imm(0x0A); a.sta_abs(0x2001)
        idle = a.pc
        a.jmp(idle)

        nmi = a.pc
        a.pha(); a.txa(); a.pha()
        a.inc_zp(0x00)
        # Every frame: select bank = (frame >> 4) & 1, NT = ((frame >> 3) & 1) << 4
        a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x01)
        a.asl_a(); a.asl_a(); a.asl_a(); a.asl_a(); a.sta_zp(0x02)  # NT bit (0x00 or 0x10)
        a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x01)
        a.ora_zp(0x02)
        a.sta_abs(0x8000)
        # Read bank-specific color from $F000 (differs between PRG bank 0 and PRG bank 1!)
        a.bit_abs(0x2002)
        a.lda_imm(0x3F); a.sta_abs(0x2006)
        a.lda_imm(0x00); a.sta_abs(0x2006)
        a.lda_abs(0xF000); a.sta_abs(0x2007)
        a.lda_abs(0xF001); a.sta_abs(0x2007)
        # Reset scroll smoothly
        a.bit_abs(0x2002)
        a.lda_zp(0x00); a.asl_a(); a.sta_abs(0x2005)
        a.lda_zp(0x00); a.sta_abs(0x2005)
        a.lda_imm(0x80); a.sta_abs(0x2000)
        a.pla(); a.tax(); a.pla()
        a.rti()

        irq = a.pc
        a.rti()

        bank = bytearray([0xEA] * 32768)
        bank[:len(a.buf)] = a.buf
        # Bank-unique palette signature at $F000 (offset 0x7000)
        if bank_id == 0:
            bank[0x7000] = 0x02  # dark blue bg
            bank[0x7001] = 0x28  # yellow fg
        else:
            bank[0x7000] = 0x06  # dark red bg
            bank[0x7001] = 0x2A  # bright green fg
        place_vectors(bank, nmi, reset, irq)
        banks.append(bytes(bank))

    return ines_header(prg_16k=4, chr_8k=0, mapper=7, vertical=False) + b"".join(banks)


# ── 2. Mapper 9 (MMC2): PPU $FD/$FE mid-scanline CHR latch + PRG banking ──
def build_mmc2() -> bytes:
    """128KB PRG (16x 8KB banks; $A000-$FFFF fixed to last 3 banks) + 16KB CHR (4x 4KB banks)."""
    # Bank 0..12 ($8000 switchable): store unique palette/scroll tables at $8000
    prg_banks = []
    for i in range(13):
        b = bytearray(8192)
        b[0] = (0x11 + i * 3) & 0x3F
        b[1] = (0x21 + i * 5) & 0x3F
        b[2] = (0x31 + i * 7) & 0x3F
        prg_banks.append(bytes(b))

    # Fixed banks 13, 14, 15 occupy $A000-$FFFF (24KB); put code at $E000 (bank 15)
    fixed_13 = bytes(8192)
    fixed_14 = bytes(8192)

    a = Asm(0xE000)
    reset = a.pc
    a.sei(); a.cld()
    a.ldx_imm(0xFF); a.txs()
    a.lda_imm(0x00); a.sta_abs(0x2000); a.sta_abs(0x2001)
    a.silence_2a03()
    a.wait_vbl(); a.wait_vbl()
    # Configure MMC2 CHR latches: $0000 FD->bank0, FE->bank1; $1000 FD->bank2, FE->bank3
    a.lda_imm(0); a.sta_abs(0xA000)  # PRG bank 0
    a.lda_imm(0); a.sta_abs(0xB000)  # CHR lo FD -> bank 0
    a.lda_imm(1); a.sta_abs(0xC000)  # CHR lo FE -> bank 1
    a.lda_imm(2); a.sta_abs(0xD000)  # CHR hi FD -> bank 2
    a.lda_imm(3); a.sta_abs(0xE000)  # CHR hi FE -> bank 3
    a.lda_imm(0); a.sta_abs(0xF000)  # Vertical mirroring
    a.load_palette([
        0x0F, 0x12, 0x22, 0x32,
        0x0F, 0x16, 0x27, 0x38,
        0x0F, 0x1A, 0x2B, 0x3C,
        0x0F, 0x14, 0x25, 0x36,
    ])
    # Fill nametable $2000 with mid-scanline $FD / $FE latch trigger columns!
    # Columns 0..7: tiles 1..8 (current latch), col 8: $FE (flips latch to bank 1!),
    # cols 9..19: tiles 1..11 (rendered from bank 1!), col 20: $FD (flips back to bank 0!),
    # cols 21..31: tiles 1..11 (rendered from bank 0!).
    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006)
    a.lda_imm(0x00); a.sta_abs(0x2006)
    a.ldy_imm(30)
    row_loop = a.pc
    a.ldx_imm(0)
    col_loop = a.pc
    a.cpx_imm(8); b1 = a.bne_fwd()
    a.lda_imm(0xFE); a.sta_abs(0x2007); b1_end = a.bne_fwd()
    a.patch_fwd(b1)
    a.cpx_imm(20); b2 = a.bne_fwd()
    a.lda_imm(0xFD); a.sta_abs(0x2007); b2_end = a.bne_fwd()
    a.patch_fwd(b2)
    a.txa(); a.and_imm(0x0F); a.clc(); a.adc_imm(1); a.sta_abs(0x2007)
    a.patch_fwd(b1_end); a.patch_fwd(b2_end)
    a.inx(); a.cpx_imm(32); a.bne_back(col_loop)
    a.dey(); a.bne_back(row_loop)
    # Attributes
    a.ldx_imm(64)
    al = a.pc
    a.txa(); a.and_imm(0x03); a.ora_imm(0xA4); a.sta_abs(0x2007)
    a.dex(); a.bne_back(al)

    a.lda_imm(0); a.sta_zp(0x00)
    a.lda_imm(0x80); a.sta_abs(0x2000)  # NMI on, BG at $0000
    a.lda_imm(0x0A); a.sta_abs(0x2001)  # BG on
    idle = a.pc
    a.jmp(idle)

    nmi = a.pc
    a.pha(); a.txa(); a.pha()
    a.inc_zp(0x00)
    # Cycle switchable PRG bank at $8000 (0..3) and swap CHR FD/FE banks every 32 frames
    a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x03)
    a.sta_abs(0xA000)
    a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x03)
    a.sta_abs(0xB000)
    a.eor_imm(0x01); a.sta_abs(0xC000)
    # Mirroring toggle
    a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x01)
    a.sta_abs(0xF000)
    # Read palette color from switched PRG bank at $8000
    a.bit_abs(0x2002)
    a.lda_imm(0x3F); a.sta_abs(0x2006)
    a.lda_imm(0x01); a.sta_abs(0x2006)
    a.lda_abs(0x8000); a.sta_abs(0x2007)
    a.lda_abs(0x8001); a.sta_abs(0x2007)
    # Scroll
    a.bit_abs(0x2002)
    a.lda_zp(0x00); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.pla(); a.tax(); a.pla()
    a.rti()

    irq = a.pc
    a.rti()

    fixed_15 = bytearray([0xEA] * 8192)
    fixed_15[:len(a.buf)] = a.buf
    place_vectors(fixed_15, nmi, reset, irq)

    chr_rom = b"".join(bytes(make_chr_bank(k + 1, 4096)) for k in range(4))
    prg_rom = b"".join(prg_banks) + fixed_13 + fixed_14 + bytes(fixed_15)
    return ines_header(prg_16k=8, chr_8k=2, mapper=9, vertical=True) + prg_rom + chr_rom


# ── 3. Mapper 5 (MMC5): Hardware 8x8 Multiplier + Scanline IRQ + Pulse 1/2 Audio ──
def build_mmc5() -> bytes:
    """32KB PRG (MMC5 boots in mode 3 with last 8KB fixed at $E000) + 16KB CHR."""
    a = Asm(0xE000)
    reset = a.pc
    a.sei(); a.cld()
    a.ldx_imm(0xFF); a.txs()
    a.lda_imm(0x00); a.sta_abs(0x2000); a.sta_abs(0x2001)
    a.silence_2a03()  # 2A03 silent -> 100% MMC5 expansion audio!
    a.wait_vbl(); a.wait_vbl()
    # Configure MMC5: PRG mode 3 (8K banks), CHR mode 0 (8K), vertical nametables
    a.lda_imm(0x03); a.sta_abs(0x5100)
    a.lda_imm(0x00); a.sta_abs(0x5101)
    a.lda_imm(0x00); a.sta_abs(0x5104)
    a.lda_imm(0x44); a.sta_abs(0x5105)  # NT0=A, NT1=B, NT2=A, NT3=B (vertical)
    a.lda_imm(0x00); a.sta_abs(0x5127); a.sta_abs(0x512B)
    # Enable MMC5 Pulse 1 + Pulse 2 ($5015 = $03)
    a.lda_imm(0x03); a.sta_abs(0x5015)
    a.load_palette([
        0x0F, 0x15, 0x25, 0x35,
        0x0F, 0x1C, 0x2C, 0x3C,
        0x0F, 0x18, 0x28, 0x38,
        0x0F, 0x12, 0x22, 0x32,
    ])
    a.fill_nametable(0x20, base_tile=1, mask=0x1F, step=2)
    a.fill_nametable(0x24, base_tile=33, mask=0x1F, step=3)
    a.lda_imm(0x00); a.sta_zp(0x00)
    # Arm MMC5 scanline IRQ at scanline 120
    a.lda_imm(120); a.sta_abs(0x5203)
    a.lda_imm(0x80); a.sta_abs(0x5204)
    a.cli()
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x0A); a.sta_abs(0x2001)
    idle = a.pc
    a.jmp(idle)

    nmi = a.pc
    a.pha(); a.txa(); a.pha()
    a.inc_zp(0x00)
    # Hardware 8x8 multiplier: compute (frame * 2 + 7) * (frame + 23) via $5205/$5206
    a.lda_zp(0x00); a.asl_a(); a.clc(); a.adc_imm(7); a.sta_abs(0x5205)
    a.lda_zp(0x00); a.clc(); a.adc_imm(23); a.sta_abs(0x5206)
    a.lda_abs(0x5205); a.sta_zp(0x10)  # low product
    a.lda_abs(0x5206); a.sta_zp(0x11)  # high product
    # Write multiplier result directly into visible nametable row 4!
    a.bit_abs(0x2002)
    a.lda_imm(0x20); a.sta_abs(0x2006)
    a.lda_imm(0x84); a.sta_abs(0x2006)
    a.lda_zp(0x10); a.and_imm(0x3F); a.clc(); a.adc_imm(1); a.sta_abs(0x2007)
    a.lda_zp(0x11); a.and_imm(0x3F); a.clc(); a.adc_imm(1); a.sta_abs(0x2007)
    # Toggle CHR bank every 32 frames
    a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x01)
    a.sta_abs(0x5127); a.sta_abs(0x512B)
    # Dynamic MMC5 Pulse 1 + Pulse 2 expansion audio (16f active / 16f quiet pattern + arpeggio)
    a.lda_zp(0x00); a.and_imm(0x10); b_mute = a.bne_fwd()
    a.lda_imm(0xBF); a.sta_abs(0x5000)  # duty 50%, const vol 15
    a.lda_zp(0x10); a.ora_imm(0x40); a.sta_abs(0x5002)
    a.lda_imm(0x09); a.sta_abs(0x5003)  # timer hi = 1, length reload
    a.lda_imm(0x7C); a.sta_abs(0x5004)  # duty 25%, const vol 12
    a.lda_zp(0x11); a.ora_imm(0x60); a.sta_abs(0x5006)
    a.lda_imm(0x0A); a.sta_abs(0x5007)
    b_done = a.bne_fwd()
    a.patch_fwd(b_mute)
    a.lda_imm(0xB0); a.sta_abs(0x5000); a.sta_abs(0x5004)  # vol = 0 (silent gap)
    a.patch_fwd(b_done)
    # Re-arm MMC5 scanline IRQ at scanline 120 & reset top scroll = 0
    a.bit_abs(0x5204)
    a.lda_imm(120); a.sta_abs(0x5203)
    a.lda_imm(0x80); a.sta_abs(0x5204)
    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.pla(); a.tax(); a.pla()
    a.rti()

    irq = a.pc
    a.pha()
    a.bit_abs(0x5204)  # acknowledge MMC5 scanline IRQ
    a.lda_zp(0x00); a.asl_a(); a.asl_a(); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2005)
    a.pla()
    a.rti()

    prg_lo = bytes(24576)
    prg_hi = bytearray([0xEA] * 8192)
    prg_hi[:len(a.buf)] = a.buf
    place_vectors(prg_hi, nmi, reset, irq)
    chr_rom = bytes(make_chr_bank(11, 8192)) + bytes(make_chr_bank(29, 8192))
    return ines_header(prg_16k=2, chr_8k=2, mapper=5, vertical=True) + prg_lo + bytes(prg_hi) + chr_rom


# ── 4. Mapper 24 (VRC6): PRG/CHR banking + IRQ split + Pulse 1/2 + Sawtooth Audio ──
def build_vrc6() -> bytes:
    """64KB PRG (4x 16KB; last 8KB fixed at $E000) + 16KB CHR (16x 1KB banks)."""
    # First 56KB ($8000-$DFFF switchable banks): unique bank signatures
    prg_body = bytearray()
    for bidx in range(7):
        blk = bytearray(8192)
        blk[0] = (0x12 + bidx * 4) & 0x3F
        blk[1] = (0x24 + bidx * 5) & 0x3F
        prg_body.extend(blk)

    a = Asm(0xE000)
    reset = a.pc
    a.sei(); a.cld()
    a.ldx_imm(0xFF); a.txs()
    a.lda_imm(0x00); a.sta_abs(0x2000); a.sta_abs(0x2001)
    a.silence_2a03()  # 2A03 silent -> 100% VRC6 expansion audio!
    a.wait_vbl(); a.wait_vbl()
    # VRC6 setup: PRG $8000=0, $C000=2, mirroring=vertical ($B003=0x20), CHR 1K banks 0..7
    a.lda_imm(0); a.sta_abs(0x8000)
    a.lda_imm(2); a.sta_abs(0xC000)
    a.lda_imm(0x20); a.sta_abs(0xB003)
    for i, reg in enumerate((0xD000, 0xD001, 0xD002, 0xD003, 0xE000, 0xE001, 0xE002, 0xE003)):
        a.lda_imm(i); a.sta_abs(reg)
    a.lda_imm(0x00); a.sta_abs(0x9003)  # unhalt VRC6 audio
    a.load_palette([
        0x0F, 0x13, 0x23, 0x33,
        0x0F, 0x17, 0x27, 0x37,
        0x0F, 0x1B, 0x2B, 0x3B,
        0x0F, 0x11, 0x21, 0x31,
    ])
    a.fill_nametable(0x20, base_tile=1, mask=0x1F, step=1)
    a.fill_nametable(0x24, base_tile=33, mask=0x1F, step=2)
    a.lda_imm(0x00); a.sta_zp(0x00)
    a.cli()
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x0A); a.sta_abs(0x2001)
    idle = a.pc
    a.jmp(idle)

    nmi = a.pc
    a.pha(); a.txa(); a.pha()
    a.inc_zp(0x00)
    # Switch PRG bank at $8000 (0..2) & CHR bank 0 ($D000: 0 or 8)
    a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x01)
    a.sta_abs(0x8000)
    a.asl_a(); a.asl_a(); a.asl_a()  # 0 or 8
    a.sta_abs(0xD000)
    # Palette color from switched PRG bank
    a.bit_abs(0x2002)
    a.lda_imm(0x3F); a.sta_abs(0x2006)
    a.lda_imm(0x01); a.sta_abs(0x2006)
    a.lda_abs(0x8000); a.sta_abs(0x2007)
    # VRC6 Pulse 1 + Pulse 2 + Sawtooth melody (pulsed active/silent for dynamics)
    a.lda_zp(0x00); a.and_imm(0x10); b_mute = a.bne_fwd()
    # Pulse 1 ($9000-$9002)
    a.lda_imm(0x3F); a.sta_abs(0x9000)  # duty 3, vol 15
    a.lda_zp(0x00); a.asl_a(); a.asl_a(); a.ora_imm(0x60); a.sta_abs(0x9001)
    a.lda_imm(0x81); a.sta_abs(0x9002)  # enable + hi=1
    # Pulse 2 ($A000-$A002)
    a.lda_imm(0x5C); a.sta_abs(0xA000)  # duty 5, vol 12
    a.lda_zp(0x00); a.asl_a(); a.ora_imm(0x90); a.sta_abs(0xA001)
    a.lda_imm(0x81); a.sta_abs(0xA002)
    # Sawtooth ($B000-$B002)
    a.lda_imm(0x24); a.sta_abs(0xB000)  # accum rate 36
    a.lda_zp(0x00); a.asl_a(); a.ora_imm(0x80); a.sta_abs(0xB001)
    a.lda_imm(0x80); a.sta_abs(0xB002)  # enable + hi=0
    b_done = a.bne_fwd()
    a.patch_fwd(b_mute)
    a.lda_imm(0x00)
    a.sta_abs(0x9002); a.sta_abs(0xA002); a.sta_abs(0xB002)
    a.patch_fwd(b_done)
    # Arm VRC6 scanline IRQ (~120 scanlines from VBlank: latch = 256 - 140 = 116)
    a.lda_imm(0x00); a.sta_abs(0xF001)  # disable
    a.lda_imm(116); a.sta_abs(0xF000)   # latch
    a.lda_imm(0x02); a.sta_abs(0xF001)  # enable scanline mode
    # Reset top scroll
    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.pla(); a.tax(); a.pla()
    a.rti()

    irq = a.pc
    a.pha()
    a.lda_imm(0x00); a.sta_abs(0xF002)  # ack VRC6 IRQ
    a.lda_zp(0x00); a.asl_a(); a.asl_a(); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2005)
    a.pla()
    a.rti()

    fixed = bytearray([0xEA] * 8192)
    fixed[:len(a.buf)] = a.buf
    place_vectors(fixed, nmi, reset, irq)

    chr_rom = bytes(make_chr_bank(41, 8192)) + bytes(make_chr_bank(67, 8192))
    return ines_header(prg_16k=4, chr_8k=2, mapper=24, vertical=True) + bytes(prg_body) + bytes(fixed) + chr_rom


# ── 5. Mapper 69 (Sunsoft FME-7 / 5B): Banking + CPU IRQ + AY-3-8910 Audio ──
def build_sunsoft5b() -> bytes:
    """64KB PRG (8x 8KB; last 8KB fixed at $E000) + 16KB CHR (16x 1KB banks)."""
    prg_body = bytearray()
    for bidx in range(7):
        blk = bytearray(8192)
        blk[0] = (0x14 + bidx * 5) & 0x3F
        blk[1] = (0x28 + bidx * 3) & 0x3F
        prg_body.extend(blk)

    a = Asm(0xE000)

    def fme7(cmd: int, val: int):
        a.lda_imm(cmd); a.sta_abs(0x8000)
        a.lda_imm(val); a.sta_abs(0xA000)

    def ay(reg: int, val: int):
        a.lda_imm(reg); a.sta_abs(0xC000)
        a.lda_imm(val); a.sta_abs(0xE000)

    reset = a.pc
    a.sei(); a.cld()
    a.ldx_imm(0xFF); a.txs()
    a.lda_imm(0x00); a.sta_abs(0x2000); a.sta_abs(0x2001)
    a.silence_2a03()  # 2A03 silent -> 100% Sunsoft 5B AY-3-8910 audio!
    a.wait_vbl(); a.wait_vbl()
    # Map CHR 0..7, PRG 9..11, vertical mirroring (cmd 12 = 0), disable IRQ (cmd 13 = 0)
    for i in range(8):
        fme7(i, i)
    fme7(9, 0); fme7(10, 1); fme7(11, 2)
    fme7(12, 0)
    fme7(13, 0)
    # AY-3-8910 mixer: enable tone A, B, C (bits 0..2 = 0 -> 0x38)
    ay(7, 0x38)
    a.load_palette([
        0x0F, 0x16, 0x26, 0x36,
        0x0F, 0x1A, 0x2A, 0x3A,
        0x0F, 0x11, 0x21, 0x31,
        0x0F, 0x19, 0x29, 0x39,
    ])
    a.fill_nametable(0x20, base_tile=1, mask=0x1F, step=3)
    a.fill_nametable(0x24, base_tile=33, mask=0x1F, step=1)
    a.lda_imm(0x00); a.sta_zp(0x00)
    a.cli()
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.lda_imm(0x0A); a.sta_abs(0x2001)
    idle = a.pc
    a.jmp(idle)

    nmi = a.pc
    a.pha(); a.txa(); a.pha()
    a.inc_zp(0x00)
    # Switch PRG bank $8000 (cmd 9: 0..3) & CHR bank 0 (cmd 0: 0 or 8)
    a.lda_imm(9); a.sta_abs(0x8000)
    a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x03); a.sta_abs(0xA000)
    a.lda_imm(0); a.sta_abs(0x8000)
    a.lda_zp(0x00); a.lsr_a(); a.lsr_a(); a.lsr_a(); a.and_imm(0x01)
    a.asl_a(); a.asl_a(); a.asl_a(); a.sta_abs(0xA000)
    # Read color from switched PRG bank at $8000
    a.bit_abs(0x2002)
    a.lda_imm(0x3F); a.sta_abs(0x2006)
    a.lda_imm(0x01); a.sta_abs(0x2006)
    a.lda_abs(0x8000); a.sta_abs(0x2007)
    # AY-3-8910 3-channel dynamic arpeggio (16f active / 16f quiet)
    a.lda_zp(0x00); a.and_imm(0x10); b_mute = a.bne_fwd()
    # Channel A period (regs 0, 1)
    a.lda_imm(0); a.sta_abs(0xC000)
    a.lda_zp(0x00); a.asl_a(); a.asl_a(); a.ora_imm(0x50); a.sta_abs(0xE000)
    ay(1, 0x01)
    # Channel B period (regs 2, 3)
    a.lda_imm(2); a.sta_abs(0xC000)
    a.lda_zp(0x00); a.asl_a(); a.ora_imm(0x80); a.sta_abs(0xE000)
    ay(3, 0x01)
    # Channel C period (regs 4, 5)
    ay(4, 0x40); ay(5, 0x02)
    # Volumes A=15, B=13, C=11
    ay(8, 15); ay(9, 13); ay(10, 11)
    b_done = a.bne_fwd()
    a.patch_fwd(b_mute)
    ay(8, 0); ay(9, 0); ay(10, 0)
    a.patch_fwd(b_done)
    # Arm FME-7 CPU-cycle IRQ (~15,000 CPU cycles = ~132 scanlines = 0x3A98)
    fme7(13, 0x00)
    fme7(14, 0x98)
    fme7(15, 0x3A)
    fme7(13, 0x81)  # enable counter + IRQ
    # Reset top scroll
    a.bit_abs(0x2002)
    a.lda_imm(0x00); a.sta_abs(0x2005); a.sta_abs(0x2005)
    a.lda_imm(0x80); a.sta_abs(0x2000)
    a.pla(); a.tax(); a.pla()
    a.rti()

    irq = a.pc
    a.pha()
    fme7(13, 0x00)  # acknowledge & stop FME-7 IRQ
    a.lda_zp(0x00); a.asl_a(); a.asl_a(); a.sta_abs(0x2005)
    a.lda_imm(0x00); a.sta_abs(0x2005)
    a.pla()
    a.rti()

    fixed = bytearray([0xEA] * 8192)
    fixed[:len(a.buf)] = a.buf
    place_vectors(fixed, nmi, reset, irq)

    chr_rom = bytes(make_chr_bank(73, 8192)) + bytes(make_chr_bank(101, 8192))
    return ines_header(prg_16k=4, chr_8k=2, mapper=69, vertical=True) + bytes(prg_body) + bytes(fixed) + chr_rom


def main() -> None:
    out_dir = pathlib.Path(__file__).resolve().parent.parent / "corpus/roms/test/expansion"
    out_dir.mkdir(parents=True, exist_ok=True)
    roms = {
        "ext-axrom-mirroring.nes": build_axrom(),
        "ext-mmc2-latch.nes": build_mmc2(),
        "ext-mmc5-mult-irq-audio.nes": build_mmc5(),
        "ext-vrc6-irq-sawtooth.nes": build_vrc6(),
        "ext-sunsoft5b-irq-ay.nes": build_sunsoft5b(),
    }
    for name, data in roms.items():
        (out_dir / name).write_bytes(data)
        print(f"wrote {out_dir / name} ({len(data)} bytes)")
    (out_dir / "LICENSE.txt").write_text(
        "MIT License — clean-room expansion-mapper & expansion-audio test ROMs generated by scripts/gen-expansion-roms.py.\n",
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()
