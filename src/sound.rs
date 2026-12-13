//! Technos Shadow Force Audio Subsystem: Z80 + YM2151 + OKI MSM6295.
//!
//! Hardware specs (MAME `technos/shadfrce.cpp`):
//! - Z80 @ `3,579,545 Hz`
//!   - `0x0000..=0xBFFF`: Sound ROM (`32j10-0.42`, 48 KiB window)
//!   - `0xC000..=0xC7FF`: Sound RAM 0 (2 KiB)
//!   - `0xC800..=0xC801`: YM2151 (read = status, write 0 = addr, write 1 = data)
//!   - `0xD800`: OKI M6295 (read = status, write = command)
//!   - `0xE000`: Soundlatch read (clears pending NMI)
//!   - `0xE800`: OKI M6295 ROM bank (`data & 1`)
//!   - `0xF000..=0xFFFF`: Sound RAM 1 (4 KiB)
//! - Soundlatch write from 68000 (`0x1D000C`) triggers Z80 NMI
//! - YM2151 IRQ wired to Z80 INT (`IM 1`)
//! - Mix: YM2151 (50% stereo) + OKI M6295 (50% mono) -> 44,100 Hz stereo PCM.

use super::oki6295::OkiM6295;
use super::ym2151::{YM2151_NATIVE_RATE, Ym2151};
use core::num::NonZeroU16;
use std::sync::Arc;
use z80emu::host::TsCounter;
use z80emu::{Cpu, Io, Memory, Z80NMOS};

pub const SAMPLE_RATE: u32 = 44_100;
const Z80_CLOCK_HZ: u64 = 3_579_545;
/// Exact scanline rate: `7,000,000 / 448 = 15,625 Hz`.
const SCANLINE_HZ: u64 = 15_625;

struct Z80Bus<'a> {
    rom: &'a [u8],
    ram0: &'a mut [u8; 0x800],
    ram1: &'a mut [u8; 0x1000],
    ym2151: &'a mut Ym2151,
    oki: &'a mut OkiM6295,
    soundlatch: u8,
    ym_writes: &'a mut u32,
}

impl Memory for Z80Bus<'_> {
    type Timestamp = u32;

    #[inline(always)]
    fn read_opcode(&mut self, pc: u16, _ir: u16, _ts: Self::Timestamp) -> u8 {
        self.read_debug(pc)
    }

    #[inline(always)]
    fn read_mem(&self, address: u16, _ts: Self::Timestamp) -> u8 {
        self.read_debug(address)
    }

    #[inline(always)]
    fn read_debug(&self, address: u16) -> u8 {
        let a = usize::from(address);
        match a {
            0x0000..=0xBFFF => self.rom.get(a).copied().unwrap_or(0xFF),
            0xC000..=0xC7FF => self.ram0[a - 0xC000],
            0xC800..=0xC801 => self.ym2151.read_status(),
            0xD800 => self.oki.read_status(),
            0xE000 => self.soundlatch,
            0xF000..=0xFFFF => self.ram1[a - 0xF000],
            _ => 0xFF,
        }
    }

    #[inline(always)]
    fn read_mem16(&self, address: u16, ts: Self::Timestamp) -> u16 {
        let lo = self.read_mem(address, ts);
        let hi = self.read_mem(address.wrapping_add(1), ts);
        u16::from_le_bytes([lo, hi])
    }

    #[inline(always)]
    fn write_mem(&mut self, address: u16, value: u8, _ts: Self::Timestamp) {
        let a = usize::from(address);
        match a {
            0xC000..=0xC7FF => self.ram0[a - 0xC000] = value,
            0xC800 => {
                *self.ym_writes = self.ym_writes.wrapping_add(1);
                self.ym2151.write_address(value);
            }
            0xC801 => {
                *self.ym_writes = self.ym_writes.wrapping_add(1);
                self.ym2151.write_data(value);
            }
            0xD800 => self.oki.write_command(value),
            0xE800 => self.oki.set_rom_bank(usize::from(value & 1)),
            0xF000..=0xFFFF => self.ram1[a - 0xF000] = value,
            _ => {}
        }
    }
}

impl Io for Z80Bus<'_> {
    type Timestamp = u32;
    type WrIoBreak = ();
    type RetiBreak = ();

    #[inline(always)]
    fn is_irq(&mut self, _ts: Self::Timestamp) -> bool {
        self.ym2151.irq_asserted()
    }

    #[inline(always)]
    fn irq_data(&mut self, _pc: u16, _ts: Self::Timestamp) -> (u8, Option<NonZeroU16>) {
        (0xFF, None) // IM 1 -> RST 38h
    }
}

pub struct TechnosSound {
    cpu: Z80NMOS,
    rom: Arc<[u8]>,
    ram0: Box<[u8; 0x800]>,
    ram1: Box<[u8; 0x1000]>,
    pub ym2151: Ym2151,
    pub oki: OkiM6295,
    soundlatch: u8,
    nmi_edge: bool,
    pub latch_writes: u32,
    pub ym_writes: u32,

    // Exact per-scanline Bresenham accumulators
    z80_rem: u64,
    ym_rem: u64,
    out_rem: u64,
    ym_last: [i16; 2],
    pub audio_buf: Vec<i16>,
}

impl TechnosSound {
    pub fn new(sound_rom: Arc<[u8]>, oki_rom: Arc<[u8]>) -> Self {
        let mut cpu = Z80NMOS::default();
        cpu.reset();
        Self {
            cpu,
            rom: sound_rom,
            ram0: Box::new([0u8; 0x800]),
            ram1: Box::new([0u8; 0x1000]),
            ym2151: Ym2151::new(),
            oki: OkiM6295::new(oki_rom),
            soundlatch: 0,
            nmi_edge: false,
            latch_writes: 0,
            ym_writes: 0,
            z80_rem: 0,
            ym_rem: 0,
            out_rem: 0,
            ym_last: [0, 0],
            audio_buf: Vec::with_capacity(2048),
        }
    }

    #[inline]
    pub fn write_soundlatch(&mut self, data: u8) {
        self.soundlatch = data;
        self.nmi_edge = true;
        self.latch_writes = self.latch_writes.wrapping_add(1);
    }

    fn run_z80(&mut self, tstates: u32) {
        if tstates == 0 {
            return;
        }
        let mut clock = TsCounter::<u32>::default();
        let mut bus = Z80Bus {
            rom: &self.rom,
            ram0: &mut self.ram0,
            ram1: &mut self.ram1,
            ym2151: &mut self.ym2151,
            oki: &mut self.oki,
            soundlatch: self.soundlatch,
            ym_writes: &mut self.ym_writes,
        };
        if self.nmi_edge {
            self.nmi_edge = false;
            let _ = self.cpu.nmi(&mut bus, &mut clock);
        }
        let _ = self.cpu.execute_with_limit(&mut bus, &mut clock, tstates);
    }

    /// Advances Z80 + YM2151 + OKI M6295 by exactly 1 scanline (`1 / 15,625 s`).
    pub fn step_scanline(&mut self, render_audio: bool, run_cpu: bool) {
        if run_cpu {
            self.z80_rem += Z80_CLOCK_HZ;
            let total_ts = (self.z80_rem / SCANLINE_HZ) as u32;
            self.z80_rem %= SCANLINE_HZ;

            self.ym_rem += u64::from(YM2151_NATIVE_RATE);
            let ym_steps = (self.ym_rem / SCANLINE_HZ) as usize;
            self.ym_rem %= SCANLINE_HZ;

            let sub_steps = ym_steps.max(1);
            let base_ts = total_ts / (sub_steps as u32);
            let extra_ts = total_ts % (sub_steps as u32);

            let mut prev_irq = self.ym2151.irq_asserted();
            let mut acc_ts = 0u32;

            for s in 0..sub_steps {
                if s < ym_steps {
                    if render_audio {
                        self.ym_last = self.ym2151.step_sample();
                    } else {
                        self.ym2151.step_timers_only();
                    }
                }
                let irq = self.ym2151.irq_asserted();
                let ts = base_ts + if (s as u32) < extra_ts { 1 } else { 0 };
                if ((irq && !prev_irq) || self.nmi_edge) && acc_ts > 0 {
                    self.run_z80(acc_ts);
                    acc_ts = 0;
                }
                acc_ts += ts;
                prev_irq = irq;
            }
            if acc_ts > 0 {
                self.run_z80(acc_ts);
            }
        }

        if render_audio {
            self.out_rem += u64::from(SAMPLE_RATE);
            let out_samples = (self.out_rem / SCANLINE_HZ) as usize;
            self.out_rem %= SCANLINE_HZ;
            for _ in 0..out_samples {
                let oki_s = (i32::from(self.oki.step_host_sample(SAMPLE_RATE)) * 5) >> 3;
                let ym_l = (i32::from(self.ym_last[0]) * 5) >> 3;
                let ym_r = (i32::from(self.ym_last[1]) * 5) >> 3;
                let mix_l = (ym_l + oki_s).clamp(-32768, 32767) as i16;
                let mix_r = (ym_r + oki_s).clamp(-32768, 32767) as i16;
                self.audio_buf.push(mix_l);
                self.audio_buf.push(mix_r);
            }
        } else if run_cpu {
            self.out_rem += u64::from(SAMPLE_RATE);
            let out_samples = (self.out_rem / SCANLINE_HZ) as usize;
            self.out_rem %= SCANLINE_HZ;
            for _ in 0..out_samples {
                self.oki.advance_silent(SAMPLE_RATE);
            }
        }
    }

    pub fn debug_summary(&self) -> String {
        format!(
            "latch_w={} latch={:#04x} ym_w={} ym_irq={} oki_w={} oki_st={:#04x}",
            self.latch_writes,
            self.soundlatch,
            self.ym_writes,
            self.ym2151.irq_asserted(),
            self.oki.writes,
            self.oki.read_status(),
        )
    }
}
