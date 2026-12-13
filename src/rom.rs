//! Technos Shadow Force ROM Loader (`.zip`), Prepared Cache (`TSF1`), and Open-Source Demo Board.
//!
//! Supports all three MAME Shadow Force sets with zero embedded commercial data:
//! - `shadfrceu` — Shadow Force (US, Version 2, 6-button)
//! - `shadfrce`  — Shadow Force (World, Version 3, 3-button)
//! - `shadfrcej` — Shadow Force - Henshin Ninja (Japan, Version 2, 3-button)

#[cfg(feature = "rom-loader")]
use crate::manifest::{ManifestRegion, TechnosManifest};
#[cfg(feature = "rom-loader")]
use std::collections::HashMap;
#[cfg(feature = "rom-loader")]
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

pub const ENGINE_THEME_ID: &str = "technos-arcade";
const CACHE_MAGIC: &[u8; 8] = b"TSF1\0\0\0\0";
const CACHE_VERSION_V1: u32 = 1;
const CACHE_VERSION_V2: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TechnosBoardConfig {
    pub six_button: bool,
    pub default_dsw1: u8,
    pub default_dsw2: u8,
}

impl Default for TechnosBoardConfig {
    fn default() -> Self {
        Self {
            six_button: true,
            default_dsw1: 0xFE,
            default_dsw2: 0xFB,
        }
    }
}

/// Data-driven title-screen thumbnail capture schedule (used by host frontends at mount time).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewHint {
    /// Optional frame at which to pulse `SYS_COIN1` for 8 frames.
    pub coin_frame: Option<u32>,
    /// Frame at which to begin richness sampling.
    pub sample_start: u32,
    /// Maximum preview frames to execute.
    pub max_frames: u32,
    /// Sampling interval in frames.
    pub sample_step: u32,
}

impl PreviewHint {
    pub const DEFAULT: Self = Self {
        coin_frame: None,
        sample_start: 1900,
        max_frames: 1980,
        sample_step: 20,
    };
}

impl Default for PreviewHint {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone)]
pub struct PreparedTechnosCartridge {
    pub config: TechnosBoardConfig,
    pub preview_hint: PreviewHint,
    pub rom_hash: u64,
    pub default_id: String,
    pub default_name: String,
    pub default_label: String,
    pub default_desc: String,
    /// 68000 big-endian program ROM (`0x10_0000` = 1 MiB)
    pub main_rom: Arc<[u8]>,
    /// Z80 sound program ROM (`0x1_0000` = 64 KiB)
    pub sound_rom: Arc<[u8]>,
    /// FG 8×8 4bpp planar chars ROM (`0x2_0000` = 128 KiB)
    pub chars_rom: Arc<[u8]>,
    /// Sprites 16×16 5bpp planar ROM (`0xA0_0000` = 10 MiB = 5 × 2 MiB planes)
    pub sprites_rom: Arc<[u8]>,
    /// BG 16×16 6bpp planar tiles ROM (`0x30_0000` = 3 MiB = 3 × 1 MiB slices)
    pub tiles_rom: Arc<[u8]>,
    /// OKI M6295 ADPCM ROM (`0x8_0000` = 512 KiB = 2 × 256 KiB banks)
    pub oki_rom: Arc<[u8]>,
}

impl PreparedTechnosCartridge {
    pub fn config_flags_byte(&self) -> u8 {
        u8::from(self.config.six_button)
    }

    pub fn encode_v2_trailer(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        let coin_raw = self.preview_hint.coin_frame.unwrap_or(u32::MAX);
        out.extend_from_slice(&coin_raw.to_le_bytes());
        out.extend_from_slice(&self.preview_hint.sample_start.to_le_bytes());
        out.extend_from_slice(&self.preview_hint.max_frames.to_le_bytes());
        out.extend_from_slice(&self.preview_hint.sample_step.to_le_bytes());
        out
    }

    pub fn encode(&self) -> Vec<u8> {
        let total = 96
            + self.default_id.len()
            + self.default_name.len()
            + self.default_label.len()
            + self.default_desc.len()
            + self.main_rom.len()
            + self.sound_rom.len()
            + self.chars_rom.len()
            + self.sprites_rom.len()
            + self.tiles_rom.len()
            + self.oki_rom.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(CACHE_MAGIC);
        out.extend_from_slice(&CACHE_VERSION_V2.to_le_bytes());
        out.push(self.config_flags_byte());
        out.push(self.config.default_dsw1);
        out.push(self.config.default_dsw2);
        out.push(0); // reserved
        out.extend_from_slice(&self.rom_hash.to_le_bytes());
        for s in [
            self.default_id.as_str(),
            self.default_name.as_str(),
            self.default_label.as_str(),
            self.default_desc.as_str(),
        ] {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        for sec in [
            &*self.main_rom,
            &*self.sound_rom,
            &*self.chars_rom,
            &*self.sprites_rom,
            &*self.tiles_rom,
            &*self.oki_rom,
        ] {
            out.extend_from_slice(&(sec.len() as u32).to_le_bytes());
            out.extend_from_slice(sec);
        }
        out.extend_from_slice(&self.encode_v2_trailer());
        out
    }

    pub fn decode(data: &[u8]) -> Result<Self, String> {
        if data.len() < 24 || &data[0..8] != CACHE_MAGIC {
            return Err("无效的 TSF1 缓存头".into());
        }
        let ver = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        if ver != CACHE_VERSION_V1 && ver != CACHE_VERSION_V2 {
            return Err(format!("不支持的 TSF1 缓存版本：{ver}"));
        }
        let flags = data[12];
        let default_dsw1 = data[13];
        let default_dsw2 = data[14];
        let rom_hash = u64::from_le_bytes(data[16..24].try_into().unwrap());
        let mut pos = 24usize;

        let read_str = |p: &mut usize| -> Result<String, String> {
            if *p + 4 > data.len() {
                return Err("TSF1 字符串长度越界".into());
            }
            let len = u32::from_le_bytes(data[*p..*p + 4].try_into().unwrap()) as usize;
            *p += 4;
            if *p + len > data.len() {
                return Err("TSF1 字符串内容截断".into());
            }
            let s = String::from_utf8(data[*p..*p + len].to_vec())
                .map_err(|_| "TSF1 UTF-8 编码错误".to_owned())?;
            *p += len;
            Ok(s)
        };
        let read_blob = |p: &mut usize| -> Result<Arc<[u8]>, String> {
            if *p + 4 > data.len() {
                return Err("TSF1 数据段长度越界".into());
            }
            let len = u32::from_le_bytes(data[*p..*p + 4].try_into().unwrap()) as usize;
            *p += 4;
            if *p + len > data.len() {
                return Err("TSF1 数据段内容截断".into());
            }
            let b: Arc<[u8]> = Arc::from(&data[*p..*p + len]);
            *p += len;
            Ok(b)
        };

        let default_id = read_str(&mut pos)?;
        let default_name = read_str(&mut pos)?;
        let default_label = read_str(&mut pos)?;
        let default_desc = read_str(&mut pos)?;
        let main_rom = read_blob(&mut pos)?;
        let sound_rom = read_blob(&mut pos)?;
        let chars_rom = read_blob(&mut pos)?;
        let sprites_rom = read_blob(&mut pos)?;
        let tiles_rom = read_blob(&mut pos)?;
        let oki_rom = read_blob(&mut pos)?;

        let mut preview_hint = PreviewHint::DEFAULT;
        if ver >= CACHE_VERSION_V2 && pos + 16 <= data.len() {
            let coin_raw = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
            let sample_start = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
            let max_frames = u32::from_le_bytes(data[pos + 8..pos + 12].try_into().unwrap());
            let sample_step = u32::from_le_bytes(data[pos + 12..pos + 16].try_into().unwrap());
            preview_hint = PreviewHint {
                coin_frame: (coin_raw != u32::MAX).then_some(coin_raw),
                sample_start,
                max_frames: max_frames.max(30),
                sample_step: sample_step.max(1),
            };
        }

        Ok(Self {
            config: TechnosBoardConfig {
                six_button: (flags & 1) != 0,
                default_dsw1,
                default_dsw2,
            },
            preview_hint,
            rom_hash,
            default_id,
            default_name,
            default_label,
            default_desc,
            main_rom,
            sound_rom,
            chars_rom,
            sprites_rom,
            tiles_rom,
            oki_rom,
        })
    }
}

#[cfg(feature = "rom-loader")]
struct ZipFileEntry {
    crc: u32,
    bytes: Vec<u8>,
}

#[cfg(feature = "rom-loader")]
fn find_entry<'a>(
    by_name: &'a HashMap<String, ZipFileEntry>,
    names: &[&str],
    crcs: &[u32],
) -> Option<&'a [u8]> {
    for &crc in crcs {
        for entry in by_name.values() {
            if entry.crc == crc {
                return Some(&entry.bytes);
            }
        }
    }
    for &name in names {
        let lower = name.to_ascii_lowercase();
        if let Some(e) = by_name.get(&lower) {
            return Some(&e.bytes);
        }
    }
    None
}

#[cfg(feature = "rom-loader")]
fn interleave_16be(dst: &mut [u8], even_msb: &[u8], odd_lsb: &[u8]) {
    let pairs = (dst.len() / 2).min(even_msb.len()).min(odd_lsb.len());
    for i in 0..pairs {
        dst[i * 2] = even_msb[i];
        dst[i * 2 + 1] = odd_lsb[i];
    }
}

fn fnv1a_64(slices: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for s in slices {
        for &b in *s {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// Parses a Technos `.zip` ROM or self-describing `.tsf` (`TSF1`) cartridge.
#[cfg(feature = "rom-loader")]
pub fn prepare_from_reader<R: Read + Seek>(
    reader: R,
    filename: &str,
) -> Result<PreparedTechnosCartridge, String> {
    prepare_from_reader_with_manifest(reader, filename, None)
}

/// Parses a Technos `.zip` ROM or `.tsf` (`TSF1`) cartridge with an optional external
/// `technos-manifest/v1` JSON string so new games, regional variants, translations, or hacks
/// can be shipped purely as data without modifying the emulator binary.
#[cfg(feature = "rom-loader")]
pub fn prepare_from_reader_with_manifest<R: Read + Seek>(
    mut reader: R,
    filename: &str,
    external_manifest_json: Option<&str>,
) -> Result<PreparedTechnosCartridge, String> {
    // Layer 1: Direct self-describing `TSF1` binary cartridge (`.tsf`).
    let mut magic = [0u8; 8];
    let head_ok = reader.read_exact(&mut magic).is_ok();
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("无法重置文件流位置：{e}"))?;
    if head_ok && &magic == CACHE_MAGIC {
        let mut all = Vec::new();
        reader
            .read_to_end(&mut all)
            .map_err(|e| format!("读取 TSF1 卡带文件失败：{e}"))?;
        return PreparedTechnosCartridge::decode(&all);
    }

    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|e| format!("无法解析 ZIP / TSF1 文件 `{filename}`：{e}"))?;

    let mut by_name: HashMap<String, ZipFileEntry> = HashMap::new();
    let mut embedded_manifest: Option<String> = None;
    let mut embedded_tsf: Option<Vec<u8>> = None;

    for i in 0..archive.len() {
        let mut f = archive
            .by_index(i)
            .map_err(|e| format!("读取 ZIP 条目失败：{e}"))?;
        if f.is_dir() {
            continue;
        }
        let raw_name = f.name().to_owned();
        let base = raw_name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&raw_name)
            .to_ascii_lowercase();
        let mut bytes = Vec::with_capacity(f.size().min(24 * 1024 * 1024) as usize);
        f.read_to_end(&mut bytes)
            .map_err(|e| format!("解压 `{raw_name}` 失败：{e}"))?;

        if (base.ends_with(".tsf") || base.ends_with(".tsf1")) && bytes.starts_with(CACHE_MAGIC) {
            embedded_tsf = Some(bytes);
            continue;
        }
        if matches!(base.as_str(), "technos-manifest.json" | "manifest.json") {
            if let Ok(text) = String::from_utf8(bytes) {
                embedded_manifest = Some(text);
            }
            continue;
        }

        let crc = crc32fast::hash(&bytes);
        by_name.insert(base, ZipFileEntry { crc, bytes });
    }

    // Layer 1b: Embedded `.tsf` (`TSF1`) inside ZIP.
    if let Some(raw_tsf) = embedded_tsf {
        return PreparedTechnosCartridge::decode(&raw_tsf);
    }

    // Layer 2: External or embedded declarative `technos-manifest/v1` JSON.
    if let Some(json) = external_manifest_json.or(embedded_manifest.as_deref()) {
        let manifest = TechnosManifest::parse(json, filename)?;
        return assemble_from_manifest(&manifest, &by_name);
    }

    // Layer 3: Built-in Shadow Force catalog (US v2 / World v3 / Japan v2).
    // Locate the 4 interleaved 68000 program ROMs (US v2, World v3, or Japan v2).
    let (p0_even, p0_odd, p1_even, p1_odd, region_label, config) = if let (
        Some(e0),
        Some(o0),
        Some(e1),
        Some(o1),
    ) = (
        find_entry(&by_name, &["32a13-01.26"], &[0xb8f8a05c]),
        find_entry(&by_name, &["32a12-01.34"], &[0x04501198]),
        find_entry(&by_name, &["32a15-0.14"], &[0xbfcadfea]),
        find_entry(&by_name, &["32a14-0.33"], &[0x08279be9]),
    ) {
        (
            e0,
            o0,
            e1,
            o1,
            "美版 6 键 (US v2)",
            TechnosBoardConfig {
                six_button: true,
                default_dsw1: 0xFE,
                default_dsw2: 0xFB,
            },
        )
    } else if let (Some(e0), Some(o0), Some(e1), Some(o1)) = (
        find_entry(&by_name, &["32a13-010.26"], &[0x00985361]),
        find_entry(&by_name, &["32a12-011.34"], &[0x0c041e08]),
        find_entry(&by_name, &["32j15-01.14"], &[0x3dc3a84a]),
        find_entry(&by_name, &["32a14-010.33"], &[0xea03ca25]),
    ) {
        (
            e0,
            o0,
            e1,
            o1,
            "世界版 3 键 (World v3)",
            TechnosBoardConfig {
                six_button: false,
                default_dsw1: 0xFE,
                default_dsw2: 0xFF,
            },
        )
    } else if let (Some(e0), Some(o0), Some(e1), Some(o1)) = (
        find_entry(&by_name, &["32j13-01.26"], &[0x6e1df6f1]),
        find_entry(&by_name, &["32j12-01.34"], &[0x38fdbe1d]),
        find_entry(&by_name, &["32j15-01.14"], &[0x3dc3a84a]),
        find_entry(&by_name, &["32j14-01.33"], &[0x89e3fb60]),
    ) {
        (
            e0,
            o0,
            e1,
            o1,
            "日版 3 键 (Japan v2)",
            TechnosBoardConfig {
                six_button: false,
                default_dsw1: 0xFE,
                default_dsw2: 0xFF,
            },
        )
    } else {
        return Err(
            "未识别为 Technos《变身忍者 / Shadow Force》ROM 包（缺少 32a12/32a13/32a14/32a15 等 68000 主程序 ROM）"
                .into(),
        );
    };

    let mut main_rom = vec![0u8; 0x10_0000];
    interleave_16be(&mut main_rom[0x00_0000..0x08_0000], p0_even, p0_odd);
    interleave_16be(&mut main_rom[0x08_0000..0x10_0000], p1_even, p1_odd);

    let snd_slice = find_entry(&by_name, &["32j10-0.42", "32j10.42"], &[0x65daf475])
        .ok_or_else(|| "缺少声音 CPU ROM (32j10-0.42)".to_owned())?;
    let mut sound_rom = vec![0u8; 0x1_0000];
    let n = snd_slice.len().min(sound_rom.len());
    sound_rom[..n].copy_from_slice(&snd_slice[..n]);

    let chars_slice = find_entry(
        &by_name,
        &["32a11-0.55", "32j11-0.55"],
        &[0xcfaf5e77, 0x7252d993],
    )
    .ok_or_else(|| "缺少前景字符 ROM (32a11-0.55 / 32j11-0.55)".to_owned())?;
    let mut chars_rom = vec![0u8; 0x2_0000];
    let n = chars_slice.len().min(chars_rom.len());
    chars_rom[..n].copy_from_slice(&chars_slice[..n]);

    // Sprites: 5 × 2 MiB planes = 10 MiB (`32j4..32j8`)
    let sp_specs: [(&[&str], &[u32]); 5] = [
        (&["32j4-0.12"], &[0x1ebea5b6]),
        (&["32j5-0.13"], &[0x600026b5]),
        (&["32j6-0.24"], &[0x6cde8ebe]),
        (&["32j7-0.25"], &[0xbcb37922]),
        (&["32j8-0.32"], &[0x201bebf6]),
    ];
    let mut sprites_rom = vec![0u8; 0xA0_0000];
    for (idx, (names, crcs)) in sp_specs.iter().enumerate() {
        let s = find_entry(&by_name, names, crcs)
            .ok_or_else(|| format!("缺少精灵 ROM ({})", names[0]))?;
        let dst = &mut sprites_rom[idx * 0x20_0000..(idx + 1) * 0x20_0000];
        let n = s.len().min(dst.len());
        dst[..n].copy_from_slice(&s[..n]);
    }

    // Background tiles: 3 × 1 MiB slices = 3 MiB (`32j1..32j3`)
    let bg_specs: [(&[&str], &[u32]); 3] = [
        (&["32j1-0.4"], &[0xf1cca740]),
        (&["32j2-0.5"], &[0x5fac3e01]),
        (&["32j3-0.6"], &[0xd297925e]),
    ];
    let mut tiles_rom = vec![0u8; 0x30_0000];
    for (idx, (names, crcs)) in bg_specs.iter().enumerate() {
        let s = find_entry(&by_name, names, crcs)
            .ok_or_else(|| format!("缺少背景瓦片 ROM ({})", names[0]))?;
        let dst = &mut tiles_rom[idx * 0x10_0000..(idx + 1) * 0x10_0000];
        let n = s.len().min(dst.len());
        dst[..n].copy_from_slice(&s[..n]);
    }

    let oki_slice = find_entry(&by_name, &["32j9-0.76"], &[0x16001e81])
        .ok_or_else(|| "缺少 OKI ADPCM 语音 ROM (32j9-0.76)".to_owned())?;
    let mut oki_rom = vec![0u8; 0x8_0000];
    let n = oki_slice.len().min(oki_rom.len());
    oki_rom[..n].copy_from_slice(&oki_slice[..n]);

    let rom_hash = fnv1a_64(&[&main_rom, &sound_rom, &chars_rom, &oki_rom]);

    Ok(PreparedTechnosCartridge {
        config,
        preview_hint: PreviewHint::DEFAULT,
        rom_hash,
        default_id: "technos-shadfrce".into(),
        default_name: "街机 · 变身忍者".into(),
        default_label: "SHADOW FORCE".into(),
        default_desc: format!(
            "1993 Technos Japan 经典赛博忍者横版清版街机（《变身忍者 / Shadow Force》{region_label}，支持凭依变身与必杀连招）"
        ),
        main_rom: Arc::from(main_rom),
        sound_rom: Arc::from(sound_rom),
        chars_rom: Arc::from(chars_rom),
        sprites_rom: Arc::from(sprites_rom),
        tiles_rom: Arc::from(tiles_rom),
        oki_rom: Arc::from(oki_rom),
    })
}

#[cfg(feature = "rom-loader")]
fn assemble_from_manifest(
    manifest: &TechnosManifest,
    by_name: &HashMap<String, ZipFileEntry>,
) -> Result<PreparedTechnosCartridge, String> {
    let load_reg = |reg: &ManifestRegion, label: &str| -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; reg.size];
        for chunk in &reg.chunks {
            let found = chunk
                .crc
                .and_then(|crc| by_name.values().find(|e| e.crc == crc).map(|e| e.bytes.as_slice()))
                .or_else(|| {
                    chunk
                        .names
                        .iter()
                        .find_map(|n| by_name.get(n).map(|e| e.bytes.as_slice()))
                });
            let Some(bytes) = found else {
                return Err(format!(
                    "manifest 缺少 Technos {label} ROM 分片 ({})",
                    chunk.names.first().map(String::as_str).unwrap_or("crc-only")
                ));
            };
            if chunk.src_offset >= bytes.len() {
                continue;
            }
            let slice = match chunk.length {
                Some(len) => &bytes[chunk.src_offset..(chunk.src_offset + len).min(bytes.len())],
                None => &bytes[chunk.src_offset..],
            };
            match chunk.interleave_odd {
                None => {
                    if chunk.offset < buf.len() {
                        let end = (chunk.offset + slice.len()).min(buf.len());
                        buf[chunk.offset..end].copy_from_slice(&slice[..end - chunk.offset]);
                    }
                }
                Some(is_odd) => {
                    let base = (chunk.offset & !1) + usize::from(is_odd);
                    for (i, &b) in slice.iter().enumerate() {
                        let pos = base + i * 2;
                        if pos < buf.len() {
                            buf[pos] = b;
                        }
                    }
                }
            }
        }
        Ok(buf)
    };

    let main_rom = load_reg(&manifest.main, "main")?;
    let sound_rom = load_reg(&manifest.sound, "sound")?;
    let chars_rom = load_reg(&manifest.chars, "chars")?;
    let sprites_rom = load_reg(&manifest.sprites, "sprites")?;
    let tiles_rom = load_reg(&manifest.tiles, "tiles")?;
    let oki_rom = load_reg(&manifest.oki, "oki")?;
    let rom_hash = fnv1a_64(&[&main_rom, &sound_rom, &chars_rom, &oki_rom]);

    Ok(PreparedTechnosCartridge {
        config: manifest.config,
        preview_hint: manifest.preview_hint,
        rom_hash,
        default_id: manifest.id.clone(),
        default_name: manifest.name.clone(),
        default_label: manifest.label.clone(),
        default_desc: manifest.description.clone(),
        main_rom: Arc::from(main_rom),
        sound_rom: Arc::from(sound_rom),
        chars_rom: Arc::from(chars_rom),
        sprites_rom: Arc::from(sprites_rom),
        tiles_rom: Arc::from(tiles_rom),
        oki_rom: Arc::from(oki_rom),
    })
}

/// Builds a clean-room open-source Technos demo board (ZERO commercial data) so the standalone
/// `technos-arcade` engine passes validation and displays an animated hardware test screen.
pub fn build_demo_cartridge() -> PreparedTechnosCartridge {
    let mut main_rom = vec![0u8; 0x10_0000];

    // 68000 Exception Vector Table (big-endian):
    // Initial SSP = 0x001FFFF0, Initial PC = 0x00000400
    // Level 1/2/3/4/5/6/7 IRQs -> 0x00000500 (VBlank scrolls BG1 & bounces sprite)
    let write_be32 = |buf: &mut [u8], off: usize, v: u32| {
        buf[off..off + 4].copy_from_slice(&v.to_be_bytes());
    };
    write_be32(&mut main_rom, 0x0000, 0x001F_FFF0);
    write_be32(&mut main_rom, 0x0004, 0x0000_0400);
    for vec in 25..=31usize {
        write_be32(&mut main_rom, vec * 4, if vec == 27 { 0x0000_0500 } else { 0x0000_0540 });
    }

    // Minimal valid 68000 machine code at 0x0400:
    // - Fill palette entries at 0x186000.. (BG1 palette 64 = 0x3000 * 2 = 0x186000) and sprite palette 0 (0x182000)
    // - Fill BG1 tilemap at 0x102000 (1024 words) with checkerboard tiles 0 and 1
    // - Enable video + IRQs (`MOVE.W #$0009, $1D0006`, brightness `$FF` to `$1D000D`)
    // - Enable interrupts (`MOVE #$2000, SR`), then loop (`STOP #$2000; BRA -4`)
    let emit_slice = |buf: &mut [u8], base: usize, words: &[u16]| {
        for (i, &w) in words.iter().enumerate() {
            buf[base + i * 2..base + i * 2 + 2].copy_from_slice(&w.to_be_bytes());
        }
    };
    emit_slice(
        &mut main_rom,
        0x0400,
        &[
            // Fill BG1 palette (0x186000..0x18607E = 64 colors): rich Technos cyan/indigo/gold ramp
            0x41F9, 0x0018, 0x6000, // LEA $00186000, A0
            0x303C, 0x003F, // MOVE.W #63, D0
            0x323C, 0x0421, // MOVE.W #$0421, D1
            0x30C1, // MOVE.W D1, (A0)+
            0xD27C, 0x0463, // ADD.W #$0463, D1
            0x51C8, 0xFFF8, // DBRA D0, -8
            // Fill Sprite palette 0 (0x182000..0x18203E = 32 colors)
            0x41F9, 0x0018, 0x2000,
            0x303C, 0x001F,
            0x323C, 0x03FF,
            0x30C1,
            0xD27C, 0x03E0,
            0x51C8, 0xFFF8,
            // Fill BG1 tilemap at 0x102000 (1024 words) with alternating tile 1 / 2 (tile 0 stays transparent for BG0)
            0x41F9, 0x0010, 0x2000,
            0x303C, 0x03FF,
            0x3200, // MOVE.W D0, D1
            0x0241, 0x0001, // ANDI.W #1, D1
            0x5241, // ADDQ.W #1, D1 (tile 1 or 2)
            0x30C1, // MOVE.W D1, (A0)+
            0x51C8, 0xFFF4, // DBRA D0, -12
            // Set screen brightness = 0xFF (`MOVE.B #$FF, $001D000D`)
            0x13FC, 0x00FF, 0x001D, 0x000D,
            // Enable video + IRQs (`MOVE.W #$0009, $001D0006`)
            0x33FC, 0x0009, 0x001D, 0x0006,
            // Clear frame counter at $1F0000
            0x4279, 0x001F, 0x0000,
            // Enable interrupts (`MOVE #$2000, SR`)
            0x46FC, 0x2000,
            // Idle loop: STOP #$2000 ; BRA.S -6
            0x4E72, 0x2000,
            0x60FA,
        ],
    );
    // Level-3 VBlank ISR at 0x0500: ack IRQ3, increment counter, scroll BG1 X/Y, place 1 sprite
    emit_slice(
        &mut main_rom,
        0x0500,
        &[
            0x4279, 0x001D, 0x0000, // ack level 3
            0x5279, 0x001F, 0x0000, // ADDQ.W #1, $1F0000
            0x3039, 0x001F, 0x0000, // MOVE.W $1F0000, D0
            0x33C0, 0x001C, 0x0004, // BG1 scroll X
            0x33C0, 0x001C, 0x0006, // BG1 scroll Y
            0x33FC, 0x0004, 0x0014, 0x3FF0,
            0x33FC, 0x0080, 0x0014, 0x3FF2,
            0x33FC, 0x0000, 0x0014, 0x3FF4,
            0x33FC, 0x0001, 0x0014, 0x3FF6,
            0x33FC, 0x0000, 0x0014, 0x3FF8,
            0x33C0, 0x0014, 0x3FFA,
            0x4E73, // RTE
        ],
    );
    // Level 1/2/4..7 stub at 0x0540
    emit_slice(
        &mut main_rom,
        0x0540,
        &[
            0x4279, 0x001D, 0x0002,
            0x4279, 0x001D, 0x0004,
            0x4E73,
        ],
    );

    // Z80 sound ROM: DI ; HALT ; JR -3
    let mut sound_rom = vec![0u8; 0x1_0000];
    sound_rom[0] = 0xF3;
    sound_rom[1] = 0x76;
    sound_rom[2] = 0x18;
    sound_rom[3] = 0xFD;

    // Tiny demo graphics (tile 0 = transparent for BG0; tiles 1 & 2 = colorful BG1 checkerboard)
    let chars_rom = vec![0u8; 0x2_0000];
    let mut tiles_rom = vec![0u8; 0x30_0000];
    for y in 0..16usize {
        // Tile 1: striped gradient pattern
        tiles_rom[64 + y * 2] = 0xAA;
        tiles_rom[64 + y * 2 + 1] = 0x55;
        tiles_rom[64 + 32 + y * 2] = 0x55;
        tiles_rom[64 + 32 + y * 2 + 1] = 0xAA;
        // Tile 2: bold diagonal block across slices 0/1/2
        tiles_rom[128 + y * 2] = 0xF0;
        tiles_rom[128 + 32 + y * 2 + 1] = 0x0F;
        tiles_rom[0x10_0000 + 128 + y * 2] = 0xCC;
        tiles_rom[0x20_0000 + 128 + y * 2 + 1] = 0xFF;
    }
    let mut sprites_rom = vec![0u8; 0xA0_0000];
    // Sprite tile 1: bright diamond
    for y in 0..16usize {
        sprites_rom[32 + y] = 0x3C;
        sprites_rom[32 + 16 + y] = 0x3C;
        sprites_rom[0x20_0000 + 32 + y] = 0x7E;
        sprites_rom[0x40_0000 + 32 + 16 + y] = 0xFF;
    }
    let oki_rom = vec![0u8; 0x8_0000];
    let rom_hash = fnv1a_64(&[b"technos-demo-board"]);

    PreparedTechnosCartridge {
        config: TechnosBoardConfig::default(),
        preview_hint: PreviewHint::DEFAULT,
        rom_hash,
        default_id: ENGINE_THEME_ID.into(),
        default_name: "街机 · Technos 模拟器".into(),
        default_label: "TECHNOS DEMO".into(),
        default_desc: "Technos Japan 68000 纯 Rust 街机模拟器演示板".into(),
        main_rom: Arc::from(main_rom),
        sound_rom: Arc::from(sound_rom),
        chars_rom: Arc::from(chars_rom),
        sprites_rom: Arc::from(sprites_rom),
        tiles_rom: Arc::from(tiles_rom),
        oki_rom: Arc::from(oki_rom),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tsf1_v2_roundtrips_preview_hint() {
        let mut demo = build_demo_cartridge();
        demo.preview_hint = PreviewHint {
            coin_frame: Some(120),
            sample_start: 500,
            max_frames: 700,
            sample_step: 15,
        };
        let enc = demo.encode();
        let dec = PreparedTechnosCartridge::decode(&enc).unwrap();
        assert_eq!(dec.preview_hint, demo.preview_hint);
        assert_eq!(dec.default_id, demo.default_id);
        assert_eq!(dec.main_rom, demo.main_rom);
    }

    #[cfg(feature = "rom-loader")]
    #[test]
    fn prepares_direct_tsf_and_embedded_manifest_zip() {
        use std::io::{Cursor, Write};

        let mut demo = build_demo_cartridge();
        demo.default_id = "technos-direct-pkg".into();
        let tsf_bytes = demo.encode();
        let loaded = prepare_from_reader(Cursor::new(tsf_bytes), "custom.tsf").unwrap();
        assert_eq!(loaded.default_id, "technos-direct-pkg");

        // Unlisted ZIP with embedded technos-manifest.json
        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zip_buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            let manifest = r#"{
              "schema": "technos-manifest/v1",
              "id": "technos-homebrew",
              "name": "街机 · Technos 自制测试",
              "label": "HOMEBREW",
              "board": { "six_button": true, "default_dsw1": "0xFE", "default_dsw2": "0xFB" },
              "preview": { "sample_start": 10, "max_frames": 30, "sample_step": 10 },
              "regions": {
                "main": { "size": "0x100000", "chunks": [
                  { "file": "m68k_e.bin", "offset": "0x00000", "interleave": "even" },
                  { "file": "m68k_o.bin", "offset": "0x00001", "interleave": "odd" }
                ]},
                "sound": { "size": "0x10000", "chunks": [{ "file": "z80.bin", "offset": 0 }] }
              }
            }"#;
            zw.start_file("technos-manifest.json", opts).unwrap();
            zw.write_all(manifest.as_bytes()).unwrap();
            let even: Vec<u8> = demo.main_rom.iter().step_by(2).copied().collect();
            let odd: Vec<u8> = demo.main_rom.iter().skip(1).step_by(2).copied().collect();
            zw.start_file("m68k_e.bin", opts).unwrap();
            zw.write_all(&even).unwrap();
            zw.start_file("m68k_o.bin", opts).unwrap();
            zw.write_all(&odd).unwrap();
            zw.start_file("z80.bin", opts).unwrap();
            zw.write_all(&demo.sound_rom).unwrap();
            zw.finish().unwrap();
        }
        zip_buf.set_position(0);
        let cart = prepare_from_reader(zip_buf, "homebrew.zip").unwrap();
        assert_eq!(cart.default_id, "technos-homebrew");
        assert_eq!(cart.preview_hint.max_frames, 30);
        assert_eq!(cart.main_rom, demo.main_rom);
    }
}
