//! Pure-Rust OKI MSM6295 4-Channel 4-Bit ADPCM Synthesizer.
//!
//! Hardware reference:
//! - Clock on Shadow Force PCB: `13.4952 MHz / 8 = 1,686,900 Hz`, Pin 7 HIGH (divider = `132`)
//!   -> Native sample rate = `1,686,900 / 132 = 12,779.545 Hz`
//! - 4 independent ADPCM channels reading from a 256 KiB banked ROM window (`bank << 18`)
//! - 12-bit signed Dialogic/OKI ADPCM decoder with 49-step index table and 9-level attenuation.

use std::sync::Arc;

/// OKI MSM6295 native sample rate on Shadow Force (`13_495_200 / 8 / 132 = 12,779.545 Hz`).
pub const OKI_CLOCK_HZ: u32 = 1_686_900;
pub const OKI_PIN7_HIGH_DIV: u32 = 132;
pub const OKI_NATIVE_RATE: u32 = OKI_CLOCK_HZ / OKI_PIN7_HIGH_DIV; // 12_779 Hz

/// 49-entry OKI MSM6295 ADPCM step-size table (matching MAME `okiadpcm_state`).
const STEP_SIZE: [i32; 49] = [
    16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130,
    143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796,
    876, 963, 1060, 1166, 1282, 1411, 1552,
];

/// Step index delta indexed by 3-bit nibble magnitude (`nibble & 7`).
const INDEX_SHIFT: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

/// 9-step OKI volume attenuation table (fixed-point `/ 32`, indices `0..=8`).
const VOLUME_TABLE: [i32; 16] = [
    0x20, 0x16, 0x10, 0x0B, 0x08, 0x06, 0x04, 0x03, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[derive(Clone, Copy, Default)]
struct OkiVoice {
    playing: bool,
    base_offset: usize,
    sample_nibble: usize,
    total_nibbles: usize,
    volume: i32,
    signal: i32,
    step_idx: i32,
}

impl OkiVoice {
    fn reset(&mut self) {
        self.playing = false;
        self.signal = -2;
        self.step_idx = 0;
    }

    #[inline]
    fn decode_nibble(&mut self, nibble: u8) -> i32 {
        let step = STEP_SIZE[self.step_idx as usize];
        let mut diff = step >> 3;
        if (nibble & 1) != 0 {
            diff += step >> 2;
        }
        if (nibble & 2) != 0 {
            diff += step >> 1;
        }
        if (nibble & 4) != 0 {
            diff += step;
        }
        if (nibble & 8) != 0 {
            self.signal -= diff;
        } else {
            self.signal += diff;
        }
        self.signal = self.signal.clamp(-2048, 2047);
        self.step_idx = (self.step_idx + INDEX_SHIFT[(nibble & 7) as usize]).clamp(0, 48);
        self.signal
    }
}

pub struct OkiM6295 {
    rom: Arc<[u8]>,
    rom_bank: usize,
    command: i32,
    voices: [OkiVoice; 4],
    last_sample: i16,
    frac_accum: u64,
    pub writes: u32,
}

impl OkiM6295 {
    pub fn new(rom: Arc<[u8]>) -> Self {
        let mut oki = Self {
            rom,
            rom_bank: 0,
            command: -1,
            voices: [OkiVoice::default(); 4],
            last_sample: 0,
            frac_accum: 0,
            writes: 0,
        };
        oki.reset();
        oki
    }

    pub fn reset(&mut self) {
        self.command = -1;
        self.last_sample = 0;
        self.frac_accum = 0;
        for v in &mut self.voices {
            v.reset();
        }
    }

    #[inline]
    pub fn set_rom_bank(&mut self, bank: usize) {
        let max_banks = (self.rom.len() / 0x4_0000).max(1);
        self.rom_bank = bank % max_banks;
    }

    #[inline]
    fn read_rom(&self, addr_18bit: usize) -> u8 {
        if self.rom.is_empty() {
            return 0;
        }
        let bank_off = (self.rom_bank << 18) + (addr_18bit & 0x3_FFFF);
        self.rom[bank_off % self.rom.len()]
    }

    #[inline]
    pub fn read_status(&self) -> u8 {
        let mut status = 0xF0u8;
        for (i, v) in self.voices.iter().enumerate() {
            if v.playing {
                status |= 1 << i;
            }
        }
        status
    }

    pub fn write_command(&mut self, data: u8) {
        self.writes = self.writes.wrapping_add(1);
        if self.command != -1 {
            // Second byte: channel bitmask in bits 4..7, volume in bits 0..3.
            let phrase = self.command as usize;
            self.command = -1;
            let vol = VOLUME_TABLE[(data & 0x0F) as usize];
            let chan_mask = data >> 4;

            // Read 8-byte phrase header from current 256 KiB bank.
            let hdr = phrase * 8;
            let start = (usize::from(self.read_rom(hdr)) << 16)
                | (usize::from(self.read_rom(hdr + 1)) << 8)
                | usize::from(self.read_rom(hdr + 2));
            let stop = (usize::from(self.read_rom(hdr + 3)) << 16)
                | (usize::from(self.read_rom(hdr + 4)) << 8)
                | usize::from(self.read_rom(hdr + 5));
            let start = start & 0x3_FFFF;
            let stop = stop & 0x3_FFFF;

            if start < stop {
                let total_nibbles = (stop - start + 1) * 2;
                for i in 0..4 {
                    if (chan_mask & (1 << i)) != 0 {
                        let v = &mut self.voices[i];
                        v.playing = true;
                        v.base_offset = start;
                        v.sample_nibble = 0;
                        v.total_nibbles = total_nibbles;
                        v.volume = vol;
                        v.signal = -2;
                        v.step_idx = 0;
                    }
                }
            } else {
                for i in 0..4 {
                    if (chan_mask & (1 << i)) != 0 {
                        self.voices[i].playing = false;
                    }
                }
            }
        } else if (data & 0x80) != 0 {
            // First byte of a phrase start command (phrase 0..=127).
            self.command = i32::from(data & 0x7F);
        } else {
            // Stop channels indicated in bits 3..6.
            let stop_mask = (data >> 3) & 0x0F;
            for i in 0..4 {
                if (stop_mask & (1 << i)) != 0 {
                    self.voices[i].playing = false;
                }
            }
        }
    }

    #[inline]
    fn step_native_sample(&mut self) -> i16 {
        let mut sum = 0i32;
        for i in 0..4 {
            if !self.voices[i].playing {
                continue;
            }
            let nibble_idx = self.voices[i].sample_nibble;
            if nibble_idx >= self.voices[i].total_nibbles {
                self.voices[i].playing = false;
                continue;
            }
            let byte_addr = self.voices[i].base_offset + (nibble_idx >> 1);
            let b = self.read_rom(byte_addr);
            // OKI M6295 plays high nibble first, then low nibble.
            let nibble = if (nibble_idx & 1) == 0 {
                (b >> 4) & 0x0F
            } else {
                b & 0x0F
            };
            self.voices[i].sample_nibble += 1;
            let s = self.voices[i].decode_nibble(nibble);
            // Scale 12-bit signed (-2048..2047) * volume (0..32) -> 16-bit PCM.
            sum += (s * self.voices[i].volume) >> 2;
        }
        sum.clamp(-32768, 32767) as i16
    }

    /// Generates one sample at `host_rate` Hz via exact integer phase accumulation.
    #[inline]
    pub fn step_host_sample(&mut self, host_rate: u32) -> i16 {
        let prev = self.last_sample;
        self.frac_accum += u64::from(OKI_NATIVE_RATE);
        while self.frac_accum >= u64::from(host_rate) {
            self.frac_accum -= u64::from(host_rate);
            self.last_sample = self.step_native_sample();
        }
        // Simple linear interpolation toward the newest sample reduces aliasing gently.
        let alpha = ((self.frac_accum << 8) / u64::from(host_rate.max(1))) as i32;
        ((i32::from(prev) * (256 - alpha) + i32::from(self.last_sample) * alpha) >> 8) as i16
    }

    #[inline]
    pub fn advance_silent(&mut self, host_rate: u32) {
        self.frac_accum += u64::from(OKI_NATIVE_RATE);
        while self.frac_accum >= u64::from(host_rate) {
            self.frac_accum -= u64::from(host_rate);
            for v in &mut self.voices {
                if v.playing {
                    v.sample_nibble += 1;
                    if v.sample_nibble >= v.total_nibbles {
                        v.playing = false;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oki6295_plays_phrase_and_stops_cleanly() {
        let mut rom = vec![0u8; 0x4_0000];
        // Phrase 1 header at offset 8: start = 0x000100, stop = 0x000120
        rom[8..14].copy_from_slice(&[0x00, 0x01, 0x00, 0x00, 0x01, 0x20]);
        for b in &mut rom[0x100..=0x120] {
            *b = 0x7F; // alternating positive/negative ADPCM steps
        }
        let mut oki = OkiM6295::new(Arc::from(rom));
        assert_eq!(oki.read_status() & 0x0F, 0);
        oki.write_command(0x81); // phrase 1
        oki.write_command(0x10); // channel 0, max volume (0)
        assert_eq!(oki.read_status() & 0x0F, 0x01);

        let mut peak = 0i32;
        for _ in 0..400 {
            let s = i32::from(oki.step_host_sample(44_100)).abs();
            if s > peak {
                peak = s;
            }
        }
        assert!(peak > 500, "expected audible OKI ADPCM output, got {peak}");
        assert_eq!(oki.read_status() & 0x0F, 0, "phrase should finish and clear active bit");
    }
}
