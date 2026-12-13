//! Pure-Rust Technos Japan 68000 Arcade Emulator Core (`Shadow Force`).
//!
//! Hardware architecture (per MAME `technos/shadfrce.cpp`):
//! - Main CPU: Motorola 68000 @ `14.0 MHz` (`r68k`, `896` cycles/scanline × `272` scanlines = `57.4446 Hz`)
//! - Sound CPU: Zilog Z80 @ `3.579545 MHz` (`z80emu`) + soundlatch NMI
//! - Sound Chips: Yamaha YM2151 (OPM) @ `3.579545 MHz` + OKI MSM6295 @ `1.6869 MHz` (Pin 7 HIGH)
//! - Video: Technos TJ-002/004/005 (`320 × 240`, BG1 + BG0 + 512 buffered sprites + FG + 16,384 xBGR555 palette).

pub mod manifest;
pub mod oki6295;
pub mod rom;
pub mod sound;
pub mod video;
pub mod ym2151;

pub use rom::{PreparedTechnosCartridge, PreviewHint, TechnosBoardConfig};
pub use sound::SAMPLE_RATE;
pub use video::{SCREEN_H, SCREEN_W};

use r68k::cpu::ConfiguredCore;
use r68k::interrupts::InterruptController;
use r68k::ram::{ADDRBUS_MASK, AddressBus, AddressSpace};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use video::{TOTAL_LINES, TechnosVideo};

/// 68000 cycles per scanline at authentic 14.0 MHz (`14,000,000 / 15,625 = 896` exact!).
const M68K_CYCLES_PER_LINE: i32 = 896;

/// Standardized active-high arcade inputs translated to Shadow Force's active-low ports.
pub mod inp {
    // P1 / P2 low byte (`0x1D0020` / `0x1D0022`)
    pub const RIGHT: u8 = 1 << 0;
    pub const LEFT: u8 = 1 << 1;
    pub const UP: u8 = 1 << 2;
    pub const DOWN: u8 = 1 << 3;
    pub const BTN1: u8 = 1 << 4;
    pub const BTN2: u8 = 1 << 5;
    pub const BTN3: u8 = 1 << 6;
    pub const START: u8 = 1 << 7;

    // Extra 6-button US inputs (`0x1D0024`, low byte)
    pub const P1_BTN4: u8 = 1 << 0;
    pub const P1_BTN5: u8 = 1 << 1;
    pub const P1_BTN6: u8 = 1 << 2;
    pub const P2_BTN4: u8 = 1 << 3;
    pub const P2_BTN5: u8 = 1 << 4;
    pub const P2_BTN6: u8 = 1 << 5;

    // System inputs (`0x1D0020`, bits 8..10)
    pub const SYS_COIN1: u8 = 1 << 0;
    pub const SYS_COIN2: u8 = 1 << 1;
    pub const SYS_SERVICE1: u8 = 1 << 2;
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ArcadeInput {
    pub p1: u8,
    pub p2: u8,
    pub extra: u8,
    pub system: u8,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum CpuMode {
    #[default]
    Natural,
    HighPerformance,
}

/// Custom 68000 autovectored IRQ controller with shared atomic mask so `irq_ack_w` on the bus
/// can clear IRQ levels 1/2/3 explicitly in addition to autovector acknowledgement.
pub struct ShadfrceIrqController {
    pending: Arc<AtomicU8>,
}

impl ShadfrceIrqController {
    fn new(pending: Arc<AtomicU8>) -> Self {
        Self { pending }
    }

    #[inline(always)]
    pub fn assert_irq(&self, level: u8) {
        if (1..=7).contains(&level) {
            self.pending.fetch_or(1u8 << (level - 1), Ordering::Relaxed);
        }
    }

    #[inline(always)]
    pub fn clear_irq(&self, level: u8) {
        if (1..=7).contains(&level) {
            self.pending
                .fetch_and(!(1u8 << (level - 1)), Ordering::Relaxed);
        }
    }
}

impl InterruptController for ShadfrceIrqController {
    fn reset_external_devices(&mut self) {
        self.pending.store(0, Ordering::Relaxed);
    }

    #[inline(always)]
    fn highest_priority(&self) -> u8 {
        let mask = self.pending.load(Ordering::Relaxed);
        if mask == 0 {
            0
        } else {
            (8 - mask.leading_zeros()) as u8
        }
    }

    #[inline(always)]
    fn acknowledge_interrupt(&mut self, priority: u8) -> Option<u8> {
        if (1..=7).contains(&priority) {
            self.pending
                .fetch_and(!(1u8 << (priority - 1)), Ordering::Relaxed);
            Some(0x18 + priority)
        } else {
            None
        }
    }
}

pub struct ShadfrceBus {
    pub config: TechnosBoardConfig,
    main_rom: Arc<[u8]>,
    main_rom_mask: usize,
    pub work_ram: Box<[u8; 0x1_0000]>,  // 0x1F0000..=0x1FFFFF (64 KiB)
    extra_ram0: Box<[u8; 0x1000]>,      // 0x101000..=0x101FFF (4 KiB)
    extra_ram1: Box<[u8; 0x1800]>,      // 0x102800..=0x103FFF (6 KiB)
    pub video: TechnosVideo,
    pub sound: sound::TechnosSound,
    irq_pending: Arc<AtomicU8>,

    // IRQ & raster state
    pub irqs_enable: bool,
    pub raster_irq_enable: bool,
    pub raster_scanline: u16,
    pub vblank_flag: u8, // 0 or 4 (shifted << 8 into 0x1D0026 bit 10)
    prev_irq_w: u16,

    // Inputs & DIP switches
    pub input: ArcadeInput,
    pub dsw1: u8,
    pub dsw2: u8,
    pub sound_activity_frames: u16,
}

impl ShadfrceBus {
    fn new(cart: &PreparedTechnosCartridge, irq_pending: Arc<AtomicU8>) -> Self {
        let main_rom_mask = if cart.main_rom.len().is_power_of_two() {
            cart.main_rom.len() - 1
        } else {
            0
        };
        Self {
            config: cart.config,
            main_rom: Arc::clone(&cart.main_rom),
            main_rom_mask,
            work_ram: Box::new([0u8; 0x1_0000]),
            extra_ram0: Box::new([0u8; 0x1000]),
            extra_ram1: Box::new([0u8; 0x1800]),
            video: TechnosVideo::new(
                Arc::clone(&cart.chars_rom),
                Arc::clone(&cart.tiles_rom),
                Arc::clone(&cart.sprites_rom),
            ),
            sound: sound::TechnosSound::new(
                Arc::clone(&cart.sound_rom),
                Arc::clone(&cart.oki_rom),
            ),
            irq_pending,
            irqs_enable: false,
            raster_irq_enable: false,
            raster_scanline: 0,
            vblank_flag: 0,
            prev_irq_w: 0,
            input: ArcadeInput::default(),
            dsw1: cart.config.default_dsw1,
            dsw2: cart.config.default_dsw2,
            sound_activity_frames: 24,
        }
    }

    #[inline(always)]
    fn read_rom_u8(&self, addr: usize) -> u8 {
        if self.main_rom_mask != 0 {
            self.main_rom[addr & self.main_rom_mask]
        } else if !self.main_rom.is_empty() {
            self.main_rom[addr % self.main_rom.len()]
        } else {
            0xFF
        }
    }

    #[inline(always)]
    fn read_rom_u16(&self, addr: usize) -> u16 {
        if self.main_rom_mask != 0 {
            let i0 = addr & self.main_rom_mask;
            let i1 = (addr + 1) & self.main_rom_mask;
            u16::from_be_bytes([self.main_rom[i0], self.main_rom[i1]])
        } else {
            u16::from_be_bytes([self.read_rom_u8(addr), self.read_rom_u8(addr + 1)])
        }
    }

    #[inline]
    fn read_input_port(&self, offset: usize) -> u16 {
        let p1_raw = !self.input.p1;
        let p2_raw = !self.input.p2;
        let extra_raw = if self.config.six_button {
            !self.input.extra
        } else {
            0xFF
        };
        let sys_raw = !self.input.system;
        match offset & 3 {
            0 => {
                u16::from(p1_raw)
                    | (u16::from(self.dsw2 & 0xC0) << 6)
                    | (u16::from(sys_raw & 0x0F) << 8)
            }
            1 => u16::from(p2_raw) | (u16::from(self.dsw2 & 0x3F) << 8),
            2 => u16::from(extra_raw) | (u16::from(self.dsw1 & 0x3F) << 8),
            _ => {
                // MISC bits 3..5 (`0x38`) active-low = HIGH (`0x38`), bit 10 = vblank_flag (0 or 4) << 8
                0x00FF
                    | (u16::from(self.dsw1 & 0xC0) << 2)
                    | (0x0038u16 << 8)
                    | (u16::from(self.vblank_flag) << 8)
            }
        }
    }

    #[inline]
    fn write_irq_ack(&mut self, word_off: usize) {
        let level = (word_off ^ 3) as u8;
        if (1..=7).contains(&level) {
            self.irq_pending
                .fetch_and(!(1u8 << (level - 1)), Ordering::Relaxed);
        }
    }

    #[inline]
    fn write_irq_ctrl(&mut self, data: u16) {
        self.irqs_enable = (data & 1) != 0;
        self.video.video_enable = (data & 8) != 0;
        if (self.prev_irq_w & 4) == 0 && (data & 4) != 0 {
            self.raster_irq_enable = true;
        }
        if (self.prev_irq_w & 4) != 0 && (data & 4) == 0 {
            self.raster_irq_enable = false;
        }
        self.prev_irq_w = data;
    }
}

impl AddressBus for ShadfrceBus {
    #[inline(always)]
    fn copy_from(&mut self, other: &Self) {
        self.work_ram.copy_from_slice(&*other.work_ram);
    }

    #[inline(always)]
    fn read_byte(&self, _space: AddressSpace, address: u32) -> u32 {
        let addr = (address & ADDRBUS_MASK) as usize;
        let b = match addr {
            0x00_0000..=0x0F_FFFF => self.read_rom_u8(addr),
            0x1F_0000..=0x1F_FFFF => self.work_ram[addr - 0x1F_0000],
            0x10_0000..=0x10_0FFF => {
                let w = self.video.bg0_ram[(addr - 0x10_0000) >> 1];
                if (addr & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            0x10_1000..=0x10_1FFF => self.extra_ram0[addr - 0x10_1000],
            0x10_2000..=0x10_27FF => {
                let w = self.video.bg1_ram[(addr - 0x10_2000) >> 1];
                if (addr & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            0x10_2800..=0x10_3FFF => self.extra_ram1[addr - 0x10_2800],
            0x14_0000..=0x14_1FFF => {
                let w = self.video.fg_ram[(addr - 0x14_0000) >> 1];
                if (addr & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            0x14_2000..=0x14_3FFF => {
                let w = self.video.sp_ram[(addr - 0x14_2000) >> 1];
                if (addr & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            0x18_0000..=0x18_7FFF => {
                let w = self.video.palette_ram[(addr - 0x18_0000) >> 1];
                if (addr & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            0x1D_0020..=0x1D_0027 => {
                let w = self.read_input_port((addr - 0x1D_0020) >> 1);
                if (addr & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            _ => 0xFF,
        };
        u32::from(b)
    }

    #[inline(always)]
    fn read_word(&self, _space: AddressSpace, address: u32) -> u32 {
        let addr = (address & ADDRBUS_MASK) as usize;
        let w = match addr {
            0x00_0000..=0x0F_FFFF => self.read_rom_u16(addr),
            0x1F_0000..=0x1F_FFFF => {
                let o = addr - 0x1F_0000;
                u16::from_be_bytes([self.work_ram[o], self.work_ram[(o + 1) & 0xFFFF]])
            }
            0x10_0000..=0x10_0FFF => self.video.bg0_ram[(addr - 0x10_0000) >> 1],
            0x10_1000..=0x10_1FFE => {
                let o = addr - 0x10_1000;
                u16::from_be_bytes([self.extra_ram0[o], self.extra_ram0[o + 1]])
            }
            0x10_2000..=0x10_27FF => self.video.bg1_ram[(addr - 0x10_2000) >> 1],
            0x10_2800..=0x10_3FFE => {
                let o = addr - 0x10_2800;
                u16::from_be_bytes([self.extra_ram1[o], self.extra_ram1[o + 1]])
            }
            0x14_0000..=0x14_1FFF => self.video.fg_ram[(addr - 0x14_0000) >> 1],
            0x14_2000..=0x14_3FFF => self.video.sp_ram[(addr - 0x14_2000) >> 1],
            0x18_0000..=0x18_7FFF => self.video.palette_ram[(addr - 0x18_0000) >> 1],
            0x1D_0020..=0x1D_0027 => self.read_input_port((addr - 0x1D_0020) >> 1),
            0x1C_000A..=0x1C_000B | 0x1D_000C..=0x1D_000D => 0x0000,
            _ => 0xFFFF,
        };
        u32::from(w)
    }

    #[inline(always)]
    fn read_long(&self, space: AddressSpace, address: u32) -> u32 {
        (self.read_word(space, address) << 16) | self.read_word(space, address.wrapping_add(2))
    }

    #[inline(always)]
    fn write_byte(&mut self, _space: AddressSpace, address: u32, value: u32) {
        let addr = (address & ADDRBUS_MASK) as usize;
        let b = value as u8;
        match addr {
            0x1F_0000..=0x1F_FFFF => self.work_ram[addr - 0x1F_0000] = b,
            0x10_0000..=0x10_0FFF => {
                let slot = &mut self.video.bg0_ram[(addr - 0x10_0000) >> 1];
                if (addr & 1) == 0 {
                    *slot = (*slot & 0x00FF) | (u16::from(b) << 8);
                } else {
                    *slot = (*slot & 0xFF00) | u16::from(b);
                }
            }
            0x10_1000..=0x10_1FFF => self.extra_ram0[addr - 0x10_1000] = b,
            0x10_2000..=0x10_27FF => {
                let slot = &mut self.video.bg1_ram[(addr - 0x10_2000) >> 1];
                if (addr & 1) == 0 {
                    *slot = (*slot & 0x00FF) | (u16::from(b) << 8);
                } else {
                    *slot = (*slot & 0xFF00) | u16::from(b);
                }
            }
            0x10_2800..=0x10_3FFF => self.extra_ram1[addr - 0x10_2800] = b,
            0x14_0000..=0x14_1FFF => {
                let slot = &mut self.video.fg_ram[(addr - 0x14_0000) >> 1];
                if (addr & 1) == 0 {
                    *slot = (*slot & 0x00FF) | (u16::from(b) << 8);
                } else {
                    *slot = (*slot & 0xFF00) | u16::from(b);
                }
            }
            0x14_2000..=0x14_3FFF => {
                let slot = &mut self.video.sp_ram[(addr - 0x14_2000) >> 1];
                if (addr & 1) == 0 {
                    *slot = (*slot & 0x00FF) | (u16::from(b) << 8);
                } else {
                    *slot = (*slot & 0xFF00) | u16::from(b);
                }
            }
            0x18_0000..=0x18_7FFF => {
                let idx = (addr - 0x18_0000) >> 1;
                let cur = self.video.palette_ram[idx];
                let next = if (addr & 1) == 0 {
                    (cur & 0x00FF) | (u16::from(b) << 8)
                } else {
                    (cur & 0xFF00) | u16::from(b)
                };
                self.video.write_palette_word(idx, next);
            }
            0x1C_000B => self.video.flip_screen = (b & 1) != 0,
            0x1D_0000..=0x1D_0005 => self.write_irq_ack((addr - 0x1D_0000) >> 1),
            0x1D_0007 => self.write_irq_ctrl(u16::from(b)),
            0x1D_0009 => self.raster_scanline = u16::from(b),
            0x1D_000C => {
                self.sound.write_soundlatch(b);
                self.sound_activity_frames = 8;
            }
            0x1D_000D => self.video.set_screen_brt(b),
            _ => {}
        }
    }

    #[inline(always)]
    fn write_word(&mut self, _space: AddressSpace, address: u32, value: u32) {
        let addr = (address & ADDRBUS_MASK) as usize;
        let w = value as u16;
        match addr {
            0x1F_0000..=0x1F_FFFF => {
                let o = addr - 0x1F_0000;
                let [hi, lo] = w.to_be_bytes();
                self.work_ram[o] = hi;
                self.work_ram[(o + 1) & 0xFFFF] = lo;
            }
            0x10_0000..=0x10_0FFF => self.video.bg0_ram[(addr - 0x10_0000) >> 1] = w,
            0x10_1000..=0x10_1FFE => {
                let o = addr - 0x10_1000;
                let [hi, lo] = w.to_be_bytes();
                self.extra_ram0[o] = hi;
                self.extra_ram0[o + 1] = lo;
            }
            0x10_2000..=0x10_27FF => self.video.bg1_ram[(addr - 0x10_2000) >> 1] = w,
            0x10_2800..=0x10_3FFE => {
                let o = addr - 0x10_2800;
                let [hi, lo] = w.to_be_bytes();
                self.extra_ram1[o] = hi;
                self.extra_ram1[o + 1] = lo;
            }
            0x14_0000..=0x14_1FFF => self.video.fg_ram[(addr - 0x14_0000) >> 1] = w,
            0x14_2000..=0x14_3FFF => self.video.sp_ram[(addr - 0x14_2000) >> 1] = w,
            0x18_0000..=0x18_7FFF => self.video.write_palette_word((addr - 0x18_0000) >> 1, w),
            0x1C_0000..=0x1C_0001 => self.video.bg_scrollx[0] = w & 0x1FF,
            0x1C_0002..=0x1C_0003 => self.video.bg_scrolly[0] = w & 0x1FF,
            0x1C_0004..=0x1C_0005 => self.video.bg_scrollx[1] = w & 0x1FF,
            0x1C_0006..=0x1C_0007 => self.video.bg_scrolly[1] = w & 0x1FF,
            0x1C_000A..=0x1C_000B => self.video.flip_screen = (w & 1) != 0,
            0x1D_0000..=0x1D_0005 => self.write_irq_ack((addr - 0x1D_0000) >> 1),
            0x1D_0006..=0x1D_0007 => self.write_irq_ctrl(w),
            0x1D_0008..=0x1D_0009 => self.raster_scanline = w,
            0x1D_000C..=0x1D_000D => {
                self.sound.write_soundlatch((w >> 8) as u8);
                self.sound_activity_frames = 8;
                self.video.set_screen_brt((w & 0xFF) as u8);
            }
            _ => {}
        }
    }

    #[inline(always)]
    fn write_long(&mut self, space: AddressSpace, address: u32, value: u32) {
        self.write_word(space, address, value >> 16);
        self.write_word(space, address.wrapping_add(2), value);
    }
}

impl PreparedTechnosCartridge {
    pub fn into_core(self) -> TechnosCore {
        TechnosCore::new(self)
    }
}

pub struct TechnosCore {
    m68k: ConfiguredCore<ShadfrceIrqController, ShadfrceBus>,
    cpu_mode: CpuMode,
    frame_count: u64,
}

impl TechnosCore {
    pub fn new(cart: PreparedTechnosCartridge) -> Self {
        let irq_pending = Arc::new(AtomicU8::new(0));
        let ctrl = ShadfrceIrqController::new(Arc::clone(&irq_pending));
        let bus = ShadfrceBus::new(&cart, irq_pending);
        let mut m68k = ConfiguredCore::new_with(0, ctrl, bus);
        m68k.reset();
        Self {
            m68k,
            cpu_mode: CpuMode::Natural,
            frame_count: 0,
        }
    }

    #[inline]
    pub fn set_input(&mut self, input: ArcadeInput) {
        self.m68k.mem.input = input;
    }

    #[inline]
    pub fn set_cpu_mode(&mut self, mode: CpuMode) {
        self.cpu_mode = mode;
    }

    #[inline]
    pub fn framebuffer_rgba(&self) -> &[u8] {
        &self.m68k.mem.video.framebuffer
    }

    #[inline]
    pub fn audio_samples(&self) -> &[i16] {
        &self.m68k.mem.sound.audio_buf
    }

    #[inline]
    pub fn clear_audio(&mut self) {
        self.m68k.mem.sound.audio_buf.clear();
    }

    #[inline]
    pub fn video_enabled(&self) -> bool {
        self.m68k.mem.video.video_enable
    }

    #[inline]
    pub fn screen_brt(&self) -> u8 {
        self.m68k.mem.video.screen_brt
    }

    pub fn load_save(&mut self, _data: &[u8]) {}

    pub fn take_dirty_save(&mut self) -> Option<&[u8]> {
        None
    }

    pub fn ram_crc16(&self) -> u16 {
        let mut crc: u16 = 0xFFFF;
        for &b in self.m68k.mem.work_ram.iter().step_by(4) {
            crc ^= u16::from(b) << 8;
            for _ in 0..8 {
                if (crc & 0x8000) != 0 {
                    crc = (crc << 1) ^ 0x1021;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    pub fn debug_summary(&self) -> String {
        format!(
            "pc={:#08x} sr={:#06x} vid={} brt={} irqs={} rast={}({}) | {}",
            self.m68k.pc,
            self.m68k.status_register(),
            self.m68k.mem.video.video_enable,
            self.m68k.mem.video.screen_brt,
            self.m68k.mem.irqs_enable,
            self.m68k.mem.raster_irq_enable,
            self.m68k.mem.raster_scanline,
            self.m68k.mem.sound.debug_summary(),
        )
    }

    pub fn step_frame(&mut self, scanlines: bool) {
        let cyc_line = match self.cpu_mode {
            CpuMode::Natural => M68K_CYCLES_PER_LINE,
            CpuMode::HighPerformance => (M68K_CYCLES_PER_LINE * 3) / 2,
        };
        self.step_frame_inner(scanlines, true, true, true, cyc_line);
    }

    pub fn step_frame_skip_video(&mut self) {
        let cyc_line = match self.cpu_mode {
            CpuMode::Natural => M68K_CYCLES_PER_LINE,
            CpuMode::HighPerformance => (M68K_CYCLES_PER_LINE * 3) / 2,
        };
        self.step_frame_inner(false, false, true, true, cyc_line);
    }

    pub fn step_frame_boot_skip(&mut self) {
        self.step_frame_inner(false, false, false, true, M68K_CYCLES_PER_LINE);
    }

    pub fn step_frame_preview(&mut self, render_video: bool) {
        let run_sound = self.m68k.mem.sound_activity_frames > 0;
        if self.m68k.mem.sound_activity_frames > 0 {
            self.m68k.mem.sound_activity_frames -= 1;
        }
        self.step_frame_inner(false, render_video, false, run_sound, M68K_CYCLES_PER_LINE);
    }

    fn step_frame_inner(
        &mut self,
        scanlines: bool,
        render_video: bool,
        render_audio: bool,
        run_sound: bool,
        m68k_cyc_per_line: i32,
    ) {
        for sy in 0..TOTAL_LINES {
            // 1. Render current visible scanline BEFORE scanline IRQs modify scroll/palette.
            if render_video {
                self.m68k.mem.video.render_scanline(sy, scanlines);
            }

            // 2. Scanline events (exact MAME `shadfrce_state::scanline` timing):
            if sy == 0 {
                self.m68k.mem.vblank_flag = 0;
            } else if sy == 247 {
                // -1 scanline hack per MAME to prevent VBlank poll deadlocks
                self.m68k.mem.vblank_flag = 4;
            }

            // Raster interrupt (Level 1)
            if self.m68k.mem.raster_irq_enable && (sy as u16) == self.m68k.mem.raster_scanline {
                self.m68k.mem.raster_scanline = (self.m68k.mem.raster_scanline + 1) % 240;
                self.m68k.int_ctrl.assert_irq(1);
            }

            // 16-scanline periodic input interrupt (Level 2)
            if self.m68k.mem.irqs_enable && (sy % 16) == 0 {
                self.m68k.int_ctrl.assert_irq(2);
            }

            // VBlank start (scanline 248): copy buffered sprite RAM + Level 3 IRQ
            if sy == 248 {
                self.m68k.mem.video.latch_sprites();
                if self.m68k.mem.irqs_enable {
                    self.m68k.int_ctrl.assert_irq(3);
                }
            }

            // 3. Advance 68000 for 1 scanline
            self.m68k.execute(m68k_cyc_per_line);

            // 4. Advance Z80 + YM2151 + OKI M6295 for 1 scanline
            self.m68k.mem.sound.step_scanline(render_audio, run_sound);
        }

        self.frame_count = self.frame_count.wrapping_add(1);
    }
}
