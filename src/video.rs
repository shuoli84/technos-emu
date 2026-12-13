//! Technos Shadow Force Video Renderer (TJ-002 / TJ-004 / TJ-005).
//!
//! Hardware geometry (per MAME `technos/shadfrce.cpp`):
//! - Raw display: `448 × 272` @ `7.0 MHz` (`57.4446 Hz`), visible area `X = 0..320`, `Y = 8..248` (`320 × 240`)
//! - 3 tilemap layers + buffered 512-slot sprite hardware:
//!   - `BG1`: 32×32 tiles of 16×16 (6bpp, opaque, palette `0x3000..0x33FF`, priority 0)
//!   - `BG0`: 32×32 tiles of 16×16 (6bpp, transparent pen 0, palette `0x2000..0x2BFF`, priority 1)
//!   - `Sprites`: 512 slots × 8 words (16×16 5bpp, vertical multi-tile height 1..8, palette `0x1000..0x1BDF`,
//!     priority behind/in-front of BG0 + front-to-back `prio = 31` occlusion)
//!   - `FG`: 64×32 tiles of 8×8 (4bpp, transparent pen 0, palette `0x0000..0x03FF`, always on top)
//! - Palette: `0x4000` (16,384) entries of `xBGR_555`, modulated by 8-bit `screen_brt` fade register.
//! - Performance design:
//!   - Lazy per-tile planar->8bpp cache so frame-1 startup costs < 0.2 ms (safe under Wasmtime fuel)
//!   - Precomputed per-tile 16-bit non-zero row masks for instant empty-row skip
//!   - Y-bucketed sprite lists rebuilt once per VBlank on `latch_sprites()`
//!   - Precomputed normal + CRT-dim `u32` RGBA palettes (zero second-pass scanline dimming).

use std::sync::Arc;

pub const SCREEN_W: usize = 320;
pub const SCREEN_H: usize = 240;
pub const TOTAL_LINES: usize = 272;
pub const VIS_MIN_Y: usize = 8;
pub const VIS_MAX_Y: usize = 247; // 8..=247 = 240 visible scanlines

const PALETTE_ENTRIES: usize = 0x4000;
const FG_TILES: usize = 4096; // 128 KiB / 32 B
const BG_TILES: usize = 16384; // 3 MiB / 192 B
const SP_TILES: usize = 65536; // 10 MiB / 160 B

#[derive(Clone, Copy, Default)]
struct ParsedSprite {
    tile: u16,
    pal_base: u16,
    xpos: i16,
    ypos: i16,
    height: u8,
    flags: u8, // bit0 = flipx, bit1 = flipy, bit2 = behind_bg0
}

pub struct TechnosVideo {
    // Raw planar ROM slices
    chars_rom: Arc<[u8]>,
    tiles_rom: Arc<[u8]>,
    sprites_rom: Arc<[u8]>,

    // Lazy per-tile 1-byte-per-pixel decoded caches + non-zero row bitmasks
    fg_cache: Vec<u8>,       // 4096 * 64 = 256 KiB
    fg_ready: Vec<u8>,       // 4096 B
    fg_row_mask: Vec<u8>,    // bit y = row y has non-zero pixel
    bg_cache: Vec<u8>,       // 16384 * 256 = 4 MiB
    bg_ready: Vec<u8>,       // 16384 B
    bg_row_mask: Vec<u16>,   // bit y = row y has non-zero pixel
    sp_cache: Vec<u8>,       // 65536 * 256 = 16 MiB
    sp_ready: Vec<u8>,       // 65536 B
    sp_row_mask: Vec<u16>,   // bit y = row y has non-zero pixel

    // Video RAMs (16-bit big-endian host-native u16 words)
    pub bg0_ram: Vec<u16>,     // 0x100000..=0x100FFF (2048 words)
    pub bg1_ram: Vec<u16>,     // 0x102000..=0x1027FF (1024 words)
    pub fg_ram: Vec<u16>,      // 0x140000..=0x141FFF (4096 words)
    pub sp_ram: Vec<u16>,      // 0x142000..=0x143FFF (4096 words)
    sp_ram_buf: Vec<u16>,      // VBlank-latched buffered sprite RAM (4096 words)
    pub palette_ram: Vec<u16>, // 0x180000..=0x187FFF (16384 words)

    // Scroll & control registers
    pub bg_scrollx: [u16; 2],
    pub bg_scrolly: [u16; 2],
    pub flip_screen: bool,
    pub video_enable: bool,
    pub screen_brt: u8,
    brt_dirty: bool,

    // Precomputed packed RGBA32 palettes (normal & 75%-bright CRT scanline row)
    palette_u32: Vec<u32>,
    palette_u32_dim: Vec<u32>,

    // Y-bucketed sprite cache rebuilt on VBlank latch
    parsed_sprites: Vec<ParsedSprite>,
    line_sprites: Vec<Vec<u16>>,
    sprites_dirty: bool,

    // Scratch scanline buffers + final 320×240 RGBA8 framebuffer
    line_rgba: [u32; SCREEN_W],
    line_prio: [u8; SCREEN_W],
    pub framebuffer: Vec<u8>,
}

impl TechnosVideo {
    pub fn new(chars_rom: Arc<[u8]>, tiles_rom: Arc<[u8]>, sprites_rom: Arc<[u8]>) -> Self {
        let mut line_sprites = Vec::with_capacity(SCREEN_H);
        for _ in 0..SCREEN_H {
            line_sprites.push(Vec::with_capacity(64));
        }
        Self {
            chars_rom,
            tiles_rom,
            sprites_rom,
            fg_cache: vec![0u8; FG_TILES * 64],
            fg_ready: vec![0u8; FG_TILES],
            fg_row_mask: vec![0u8; FG_TILES],
            bg_cache: vec![0u8; BG_TILES * 256],
            bg_ready: vec![0u8; BG_TILES],
            bg_row_mask: vec![0u16; BG_TILES],
            sp_cache: vec![0u8; SP_TILES * 256],
            sp_ready: vec![0u8; SP_TILES],
            sp_row_mask: vec![0u16; SP_TILES],
            bg0_ram: vec![0u16; 0x800],
            bg1_ram: vec![0u16; 0x400],
            fg_ram: vec![0u16; 0x1000],
            sp_ram: vec![0u16; 0x1000],
            sp_ram_buf: vec![0u16; 0x1000],
            palette_ram: vec![0u16; PALETTE_ENTRIES],
            bg_scrollx: [0; 2],
            bg_scrolly: [0; 2],
            flip_screen: false,
            video_enable: false,
            screen_brt: 0xFF,
            brt_dirty: false,
            palette_u32: vec![0xFF00_0000; PALETTE_ENTRIES],
            palette_u32_dim: vec![0xFF00_0000; PALETTE_ENTRIES],
            parsed_sprites: Vec::with_capacity(256),
            line_sprites,
            sprites_dirty: true,
            line_rgba: [0xFF00_0000; SCREEN_W],
            line_prio: [0u8; SCREEN_W],
            framebuffer: vec![0u8; SCREEN_W * SCREEN_H * 4],
        }
    }

    #[inline(always)]
    fn pack_xbgr555(raw: u16, brt: u8) -> (u32, u32) {
        let r5 = (raw & 0x1F) as u32;
        let g5 = ((raw >> 5) & 0x1F) as u32;
        let b5 = ((raw >> 10) & 0x1F) as u32;
        let mut r = (r5 << 3) | (r5 >> 2);
        let mut g = (g5 << 3) | (g5 >> 2);
        let mut b = (b5 << 3) | (b5 >> 2);
        if brt != 0xFF {
            let m = u32::from(brt);
            r = (r * m + 127) / 255;
            g = (g * m + 127) / 255;
            b = (b * m + 127) / 255;
        }
        let full = r | (g << 8) | (b << 16) | 0xFF00_0000;
        let rd = (r * 3) >> 2;
        let gd = (g * 3) >> 2;
        let bd = (b * 3) >> 2;
        let dim = rd | (gd << 8) | (bd << 16) | 0xFF00_0000;
        (full, dim)
    }

    #[inline(always)]
    pub fn write_palette_word(&mut self, idx: usize, val: u16) {
        let idx = idx & (PALETTE_ENTRIES - 1);
        if self.palette_ram[idx] != val {
            self.palette_ram[idx] = val;
            if !self.brt_dirty {
                let (full, dim) = Self::pack_xbgr555(val, self.screen_brt);
                self.palette_u32[idx] = full;
                self.palette_u32_dim[idx] = dim;
            }
        }
    }

    #[inline]
    pub fn set_screen_brt(&mut self, brt: u8) {
        if self.screen_brt != brt {
            self.screen_brt = brt;
            self.brt_dirty = true;
        }
    }

    fn flush_brightness(&mut self) {
        self.brt_dirty = false;
        let brt = self.screen_brt;
        for i in 0..PALETTE_ENTRIES {
            let raw = self.palette_ram[i];
            if raw == 0 {
                self.palette_u32[i] = 0xFF00_0000;
                self.palette_u32_dim[i] = 0xFF00_0000;
            } else {
                let (full, dim) = Self::pack_xbgr555(raw, brt);
                self.palette_u32[i] = full;
                self.palette_u32_dim[i] = dim;
            }
        }
    }

    /// Copies live `sp_ram` into the VBlank-latched display buffer (MAME `vblank_copy_rising`).
    pub fn latch_sprites(&mut self) {
        self.sp_ram_buf.copy_from_slice(&self.sp_ram);
        self.sprites_dirty = true;
    }

    // ---- Lazy planar -> 1-byte/pixel decoders ----

    #[inline(never)]
    fn decode_fg_tile_raw(
        rom: &[u8],
        fg_cache: &mut [u8],
        fg_ready: &mut [u8],
        fg_row_mask: &mut [u8],
        tile: usize,
    ) {
        // fg8x8x4_layout:
        // planes = {0, 2, 4, 6}, xoffset = {1, 0, 65, 64, 129, 128, 193, 192},
        // yoffset = {0, 8, 16, 24, 32, 40, 48, 56}, charincrement = 32 bytes.
        let src_base = tile * 32;
        let dst_base = tile * 64;
        let mut mask = 0u8;
        if src_base + 32 <= rom.len() {
            for y in 0..8usize {
                let mut row_nz = 0u8;
                let row_dst = dst_base + y * 8;
                for pair in 0..4usize {
                    let b = rom[src_base + pair * 8 + y];
                    // Even pixel (xoffset odd -> bit offsets 1,3,5,7 -> bits 6,4,2,0)
                    let p_even = (((b >> 6) & 1) << 3)
                        | (((b >> 4) & 1) << 2)
                        | (((b >> 2) & 1) << 1)
                        | (b & 1);
                    // Odd pixel (xoffset even -> bit offsets 0,2,4,6 -> bits 7,5,3,1)
                    let p_odd = (((b >> 7) & 1) << 3)
                        | (((b >> 5) & 1) << 2)
                        | (((b >> 3) & 1) << 1)
                        | ((b >> 1) & 1);
                    fg_cache[row_dst + pair * 2] = p_even;
                    fg_cache[row_dst + pair * 2 + 1] = p_odd;
                    row_nz |= p_even | p_odd;
                }
                if row_nz != 0 {
                    mask |= 1u8 << y;
                }
            }
        }
        fg_row_mask[tile] = mask;
        fg_ready[tile] = 1;
    }

    #[inline(never)]
    fn decode_bg_tile_raw(
        rom: &[u8],
        bg_cache: &mut [u8],
        bg_ready: &mut [u8],
        bg_row_mask: &mut [u16],
        tile: usize,
    ) {
        // bg16x16x6_layout:
        // 3 slices of 1 MiB (`0x10_0000`), 64 bytes/tile/slice.
        // planes = { s0+1, s0, s1+1, s1, s2+1, s2 } (MSB to LSB).
        // xoffset = { 0..7, 256..263 } (left 8px bytes 0..31, right 8px bytes 32..63),
        // yoffset = { 0, 16, ..., 240 } (2 bytes per row).
        let slice_len = rom.len() / 3;
        let base = tile * 64;
        let dst_base = tile * 256;
        let mut mask = 0u16;
        if slice_len >= base + 64 {
            let s0 = &rom[0..slice_len];
            let s1 = &rom[slice_len..slice_len * 2];
            let s2 = &rom[slice_len * 2..slice_len * 3];
            for y in 0..16usize {
                let mut row_nz = 0u8;
                let row_dst = dst_base + y * 16;
                for half in 0..2usize {
                    let off = base + half * 32 + y * 2;
                    let r0e = s0[off];
                    let r0o = s0[off + 1];
                    let r1e = s1[off];
                    let r1o = s1[off + 1];
                    let r2e = s2[off];
                    let r2o = s2[off + 1];
                    let out = &mut bg_cache[row_dst + half * 8..row_dst + half * 8 + 8];
                    for bx in 0..8usize {
                        let sh = 7 - bx;
                        let pen = (((r0o >> sh) & 1) << 5)
                            | (((r0e >> sh) & 1) << 4)
                            | (((r1o >> sh) & 1) << 3)
                            | (((r1e >> sh) & 1) << 2)
                            | (((r2o >> sh) & 1) << 1)
                            | ((r2e >> sh) & 1);
                        out[bx] = pen;
                        row_nz |= pen;
                    }
                }
                if row_nz != 0 {
                    mask |= 1u16 << y;
                }
            }
        }
        bg_row_mask[tile] = mask;
        bg_ready[tile] = 1;
    }

    #[inline(never)]
    fn decode_sp_tile_raw(
        rom: &[u8],
        sp_cache: &mut [u8],
        sp_ready: &mut [u8],
        sp_row_mask: &mut [u16],
        tile: usize,
    ) {
        // sp16x16x5_layout:
        // 5 slices of 2 MiB (`0x20_0000`), 32 bytes/sprite/plane.
        // planes = { s4, s3, s2, s1, s0 } (MSB to LSB).
        // left 8px = bytes 0..15, right 8px = bytes 16..31.
        let plane_len = rom.len() / 5;
        let base = tile * 32;
        let dst_base = tile * 256;
        let mut mask = 0u16;
        if plane_len >= base + 32 {
            let p0 = &rom[0..plane_len];
            let p1 = &rom[plane_len..plane_len * 2];
            let p2 = &rom[plane_len * 2..plane_len * 3];
            let p3 = &rom[plane_len * 3..plane_len * 4];
            let p4 = &rom[plane_len * 4..plane_len * 5];
            for y in 0..16usize {
                let mut row_nz = 0u8;
                let row_dst = dst_base + y * 16;
                for half in 0..2usize {
                    let off = base + half * 16 + y;
                    let b0 = p0[off];
                    let b1 = p1[off];
                    let b2 = p2[off];
                    let b3 = p3[off];
                    let b4 = p4[off];
                    let out = &mut sp_cache[row_dst + half * 8..row_dst + half * 8 + 8];
                    if (b0 | b1 | b2 | b3 | b4) == 0 {
                        out.fill(0);
                        continue;
                    }
                    for bx in 0..8usize {
                        let sh = 7 - bx;
                        let pen = (((b4 >> sh) & 1) << 4)
                            | (((b3 >> sh) & 1) << 3)
                            | (((b2 >> sh) & 1) << 2)
                            | (((b1 >> sh) & 1) << 1)
                            | ((b0 >> sh) & 1);
                        out[bx] = pen;
                        row_nz |= pen;
                    }
                }
                if row_nz != 0 {
                    mask |= 1u16 << y;
                }
            }
        }
        sp_row_mask[tile] = mask;
        sp_ready[tile] = 1;
    }

    // ---- Sprite Y-bucket builder ----

    fn rebuild_sprite_buckets(&mut self) {
        self.sprites_dirty = false;
        self.parsed_sprites.clear();
        for bucket in &mut self.line_sprites {
            bucket.clear();
        }

        // Iterate slots 511 down to 0 (matching MAME `source = finish + 0x2000/2 - 8; source -= 8`).
        let mut slot = 512usize;
        while slot > 0 {
            slot -= 1;
            let base = slot * 8;
            let w0 = self.sp_ram_buf[base];
            if (w0 & 0x0004) == 0 {
                continue; // disabled
            }
            let w1 = self.sp_ram_buf[base + 1];
            let w2 = self.sp_ram_buf[base + 2];
            let w3 = self.sp_ram_buf[base + 3];
            let w4 = self.sp_ram_buf[base + 4];
            let w5 = self.sp_ram_buf[base + 5];

            let ypos = 0x100i32 - (i32::from(w0 & 0x0003) << 8 | i32::from(w1 & 0x00FF));
            let xpos = ((i32::from(w4 & 0x0001) << 8) | i32::from(w5 & 0x00FF)) + 1;
            let tile = ((w2 & 0x00FF) << 8) | (w3 & 0x00FF);
            let height = (((w0 & 0x00E0) >> 5) + 1) as u8;
            let flipx = (w0 & 0x0010) != 0;
            let flipy = (w0 & 0x0008) != 0;
            let mut pal = (w4 & 0x003E) as usize;
            if (pal & 0x20) != 0 {
                pal ^= 0x60; // skip hole
            }
            let pal_base = (0x1000 + pal * 32) as u16;
            let behind_bg0 = (w4 & 0x0040) != 0;

            let flags = u8::from(flipx) | (u8::from(flipy) << 1) | (u8::from(behind_bg0) << 2);
            let idx = self.parsed_sprites.len() as u16;

            // Check both non-wrapped Y and wrapped `Y + 0x200` spans against visible `8..=247`.
            let h_i = i32::from(height);
            let mut added = false;
            for y_off in [0i32, 0x200i32] {
                let top_sy = ypos + y_off - h_i * 16;
                let bot_sy = ypos + y_off - 1;
                if bot_sy < (VIS_MIN_Y as i32) || top_sy > (VIS_MAX_Y as i32) {
                    continue;
                }
                if !added {
                    self.parsed_sprites.push(ParsedSprite {
                        tile,
                        pal_base,
                        xpos: xpos as i16,
                        ypos: ypos as i16,
                        height,
                        flags,
                    });
                    added = true;
                }
                let py0 = (top_sy - (VIS_MIN_Y as i32)).max(0) as usize;
                let py1 = (bot_sy - (VIS_MIN_Y as i32)).min((SCREEN_H - 1) as i32) as usize;
                for py in py0..=py1 {
                    self.line_sprites[py].push(idx);
                }
            }
        }
    }

    // ---- Per-scanline renderer ----

    pub fn render_scanline(&mut self, sy: usize, scanlines: bool) {
        if !(VIS_MIN_Y..=VIS_MAX_Y).contains(&sy) {
            return;
        }
        let py = sy - VIS_MIN_Y;
        let out_py = if self.flip_screen { SCREEN_H - 1 - py } else { py };

        if !self.video_enable {
            let row_out = &mut self.framebuffer[out_py * SCREEN_W * 4..(out_py + 1) * SCREEN_W * 4];
            for px in row_out.chunks_exact_mut(4) {
                px.copy_from_slice(&[0, 0, 0, 255]);
            }
            return;
        }

        if self.brt_dirty {
            self.flush_brightness();
        }
        if self.sprites_dirty {
            self.rebuild_sprite_buckets();
        }

        let pal: &[u32] = if scanlines && (out_py & 1) == 1 {
            &self.palette_u32_dim
        } else {
            &self.palette_u32
        };

        self.line_prio.fill(0);

        // ---- 1. BG1 (opaque, 32×32 tiles of 16×16 = 512×512 wrap, priority 0) ----
        {
            let ty = (sy + usize::from(self.bg_scrolly[1])) & 511;
            let tile_row = (ty >> 4) * 32;
            let fine_y = ty & 15;
            let tx_start = usize::from(self.bg_scrollx[1]) & 511;
            let mut px = 0usize;
            while px < SCREEN_W {
                let tx = (tx_start + px) & 511;
                let tile_col = tx >> 4;
                let fine_x0 = tx & 15;
                let run_len = (16 - fine_x0).min(SCREEN_W - px);

                let word = self.bg1_ram[tile_row + tile_col];
                let tileno = usize::from(word & 0x0FFF);
                let colour = usize::from((word & 0xF000) >> 12) + 64;
                let pal_base = 0x2000 + colour * 64;

                if self.bg_ready[tileno] == 0 {
                    Self::decode_bg_tile_raw(
                        &self.tiles_rom,
                        &mut self.bg_cache,
                        &mut self.bg_ready,
                        &mut self.bg_row_mask,
                        tileno,
                    );
                }
                let pal_slice = &pal[pal_base..pal_base + 64];
                if (self.bg_row_mask[tileno] & (1u16 << fine_y)) == 0 {
                    self.line_rgba[px..px + run_len].fill(pal_slice[0]);
                } else {
                    let row = &self.bg_cache[tileno * 256 + fine_y * 16 + fine_x0
                        ..tileno * 256 + fine_y * 16 + fine_x0 + run_len];
                    let out = &mut self.line_rgba[px..px + run_len];
                    for i in 0..run_len {
                        out[i] = pal_slice[usize::from(row[i])];
                    }
                }
                px += run_len;
            }
        }

        // ---- 2. BG0 (transparent pen 0, 32×32 tiles of 16×16 = 512×512 wrap, priority 1) ----
        {
            let ty = (sy + usize::from(self.bg_scrolly[0])) & 511;
            let tile_row = (ty >> 4) * 32;
            let fine_y = ty & 15;
            let tx_start = usize::from(self.bg_scrollx[0]) & 511;
            let mut px = 0usize;
            while px < SCREEN_W {
                let tx = (tx_start + px) & 511;
                let tile_col = tx >> 4;
                let fine_x0 = tx & 15;
                let run_len = (16 - fine_x0).min(SCREEN_W - px);

                let idx = (tile_row + tile_col) * 2;
                let attr = self.bg0_ram[idx];
                let tileno = usize::from(self.bg0_ram[idx + 1] & 0x3FFF);
                if self.bg_ready[tileno] == 0 {
                    Self::decode_bg_tile_raw(
                        &self.tiles_rom,
                        &mut self.bg_cache,
                        &mut self.bg_ready,
                        &mut self.bg_row_mask,
                        tileno,
                    );
                }

                // TILE_FLIPYX(fyx): bit 0 (0x40) = flipy, bit 1 (0x80) = flipx
                let flipy = (attr & 0x0040) != 0;
                let flipx = (attr & 0x0080) != 0;
                let src_y = if flipy { 15 - fine_y } else { fine_y };

                if (self.bg_row_mask[tileno] & (1u16 << src_y)) != 0 {
                    let mut colour = usize::from(attr & 0x001F);
                    if (colour & 0x10) != 0 {
                        colour ^= 0x30; // skip hole
                    }
                    let pal_base = 0x2000 + colour * 64;
                    let pal_slice = &pal[pal_base..pal_base + 64];
                    let row = &self.bg_cache[tileno * 256 + src_y * 16..tileno * 256 + src_y * 16 + 16];
                    let out = &mut self.line_rgba[px..px + run_len];
                    let prio = &mut self.line_prio[px..px + run_len];
                    if !flipx {
                        for i in 0..run_len {
                            let pen = usize::from(row[fine_x0 + i]);
                            if pen != 0 {
                                out[i] = pal_slice[pen];
                                prio[i] = 1;
                            }
                        }
                    } else {
                        for i in 0..run_len {
                            let pen = usize::from(row[15 - (fine_x0 + i)]);
                            if pen != 0 {
                                out[i] = pal_slice[pen];
                                prio[i] = 1;
                            }
                        }
                    }
                }
                px += run_len;
            }
        }

        // ---- 3. Sprites (Y-bucket, 16×16 5bpp, priority + front-to-back occlusion) ----
        let bucket_len = self.line_sprites[py].len();
        if bucket_len > 0 {
            let sy_i = sy as i32;
            for bi in 0..bucket_len {
                let sp_idx = self.line_sprites[py][bi] as usize;
                let sp = self.parsed_sprites[sp_idx];
                let h_i = i32::from(sp.height);
                let flipx = (sp.flags & 1) != 0;
                let flipy = (sp.flags & 2) != 0;
                let behind_bg0 = (sp.flags & 4) != 0;
                let pal_base = usize::from(sp.pal_base);
                let xpos = i32::from(sp.xpos);
                let ypos = i32::from(sp.ypos);

                for y_off in [0i32, 0x200i32] {
                    let rel_from_bot = (ypos + y_off - 1) - sy_i;
                    if rel_from_bot < 0 || rel_from_bot >= h_i * 16 {
                        continue;
                    }
                    let hcount = (rel_from_bot >> 4) as u16;
                    let tile_top = ypos + y_off - (i32::from(hcount) + 1) * 16;
                    let tile_y = (sy_i - tile_top) as usize;
                    let src_y = if flipy { 15 - tile_y } else { tile_y };
                    let tileno = usize::from(sp.tile.wrapping_add(hcount));

                    if self.sp_ready[tileno] == 0 {
                        Self::decode_sp_tile_raw(
                            &self.sprites_rom,
                            &mut self.sp_cache,
                            &mut self.sp_ready,
                            &mut self.sp_row_mask,
                            tileno,
                        );
                    }
                    if (self.sp_row_mask[tileno] & (1u16 << src_y)) == 0 {
                        continue;
                    }

                    let pal_slice = &pal[pal_base..pal_base + 32];
                    let row = &self.sp_cache[tileno * 256 + src_y * 16..tileno * 256 + src_y * 16 + 16];

                    for draw_x in [xpos, xpos - 0x200] {
                        if draw_x >= (SCREEN_W as i32) || draw_x + 16 <= 0 {
                            continue;
                        }
                        let x0 = (-draw_x).max(0) as usize;
                        let x1 = ((SCREEN_W as i32) - draw_x).min(16) as usize;
                        if !flipx {
                            for lx in x0..x1 {
                                let pen = usize::from(row[lx]);
                                if pen == 0 {
                                    continue;
                                }
                                let dst_x = (draw_x + lx as i32) as usize;
                                let p = self.line_prio[dst_x];
                                if p != 31 && !(behind_bg0 && p == 1) {
                                    self.line_rgba[dst_x] = pal_slice[pen];
                                }
                                self.line_prio[dst_x] = 31;
                            }
                        } else {
                            for lx in x0..x1 {
                                let pen = usize::from(row[15 - lx]);
                                if pen == 0 {
                                    continue;
                                }
                                let dst_x = (draw_x + lx as i32) as usize;
                                let p = self.line_prio[dst_x];
                                if p != 31 && !(behind_bg0 && p == 1) {
                                    self.line_rgba[dst_x] = pal_slice[pen];
                                }
                                self.line_prio[dst_x] = 31;
                            }
                        }
                    }
                }
            }
        }

        // ---- 4. FG (64×32 tiles of 8×8, 4bpp, transparent pen 0, scroll 0, always on top) ----
        {
            let tile_row = ((sy >> 3) & 31) * 64;
            let fine_y = sy & 7;
            for col in 0..(SCREEN_W / 8) {
                let idx = (tile_row + col) * 2;
                let w0 = self.fg_ram[idx];
                let w1 = self.fg_ram[idx + 1];
                let tileno = usize::from((w0 & 0x00FF) | ((w1 & 0x000F) << 8));
                if self.fg_ready[tileno] == 0 {
                    Self::decode_fg_tile_raw(
                        &self.chars_rom,
                        &mut self.fg_cache,
                        &mut self.fg_ready,
                        &mut self.fg_row_mask,
                        tileno,
                    );
                }
                if (self.fg_row_mask[tileno] & (1u8 << fine_y)) == 0 {
                    continue;
                }
                let colour = usize::from((w1 & 0x00F0) >> 4);
                let pal_base = colour * 64; // (colour * 4) * 16
                let pal_slice = &pal[pal_base..pal_base + 16];
                let row = &self.fg_cache[tileno * 64 + fine_y * 8..tileno * 64 + fine_y * 8 + 8];
                let out = &mut self.line_rgba[col * 8..col * 8 + 8];
                for i in 0..8usize {
                    let pen = usize::from(row[i]);
                    if pen != 0 {
                        out[i] = pal_slice[pen];
                    }
                }
            }
        }

        // Write scanline into RGBA8 framebuffer (honoring flip_screen horizontally if set).
        let row_out = &mut self.framebuffer[out_py * SCREEN_W * 4..(out_py + 1) * SCREEN_W * 4];
        if !self.flip_screen {
            for (chunk, &px) in row_out.chunks_exact_mut(4).zip(self.line_rgba.iter()) {
                chunk.copy_from_slice(&px.to_le_bytes());
            }
        } else {
            for (chunk, &px) in row_out.chunks_exact_mut(4).zip(self.line_rgba.iter().rev()) {
                chunk.copy_from_slice(&px.to_le_bytes());
            }
        }
    }
}
