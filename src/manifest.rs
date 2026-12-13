//! Zero-dependency declarative JSON manifest loader (`technos-manifest/v1`).
//!
//! Allows shipping new Technos 68000 ROM sets, regional variants, translations, and ROM hacks
//! purely as data (`technos-manifest.json` / `manifest.json` inside the `.zip` archive or
//! supplied externally by the host) without recompiling the emulator binary.

use crate::rom::{PreviewHint, TechnosBoardConfig};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestChunk {
    pub names: Vec<String>,
    pub crc: Option<u32>,
    pub offset: usize,
    /// `None` = flat byte copy; `Some(false)` = even bytes (68000 MSB); `Some(true)` = odd bytes (LSB).
    pub interleave_odd: Option<bool>,
    pub src_offset: usize,
    pub length: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestRegion {
    pub size: usize,
    pub chunks: Vec<ManifestChunk>,
}

#[derive(Clone, Debug)]
pub struct TechnosManifest {
    pub id: String,
    pub name: String,
    pub label: String,
    pub description: String,
    pub config: TechnosBoardConfig,
    pub preview_hint: PreviewHint,
    pub main: ManifestRegion,
    pub sound: ManifestRegion,
    pub chars: ManifestRegion,
    pub sprites: ManifestRegion,
    pub tiles: ManifestRegion,
    pub oki: ManifestRegion,
}

impl TechnosManifest {
    /// Parses a `technos-manifest/v1` JSON document.
    pub fn parse(json: &str, fallback_stem: &str) -> Result<Self, String> {
        let root = JsonParser::new(json).parse_value()?;
        let obj = root
            .as_object()
            .ok_or_else(|| "technos-manifest 根节点必须是 JSON 对象".to_owned())?;

        if let Some(schema) = obj.get("schema").and_then(JsonValue::as_str)
            && !schema.eq_ignore_ascii_case("technos-manifest/v1")
        {
            return Err(format!("不支持的 manifest schema: {schema}"));
        }

        let clean_stem = sanitize_id_stem(fallback_stem);
        let id = obj
            .get("id")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("technos-{clean_stem}"));
        let label = obj
            .get("label")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| clean_stem.to_ascii_uppercase());
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("街机 · {label}"));
        let description = obj
            .get("description")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Technos 68000 街机游戏（{label}，由外置 manifest.json 动态加载）"));

        let mut config = TechnosBoardConfig::default();
        if let Some(board_val) = obj.get("board") {
            let board = board_val
                .as_object()
                .ok_or_else(|| "`board` 字段必须是对象".to_owned())?;
            if let Some(v) = board.get("six_button").and_then(JsonValue::as_bool) {
                config.six_button = v;
            }
            if let Some(v) = board.get("default_dsw1") {
                config.default_dsw1 = (parse_u64_flexible(v, "board.default_dsw1")? & 0xFF) as u8;
            }
            if let Some(v) = board.get("default_dsw2") {
                config.default_dsw2 = (parse_u64_flexible(v, "board.default_dsw2")? & 0xFF) as u8;
            }
        }

        let mut preview_hint = PreviewHint::DEFAULT;
        if let Some(prev_val) = obj.get("preview")
            && !prev_val.is_null()
        {
            let prev = prev_val
                .as_object()
                .ok_or_else(|| "`preview` 字段必须是对象".to_owned())?;
            if let Some(v) = prev.get("coin_frame") {
                if v.is_null() {
                    preview_hint.coin_frame = None;
                } else {
                    preview_hint.coin_frame =
                        Some(parse_u64_flexible(v, "preview.coin_frame")? as u32);
                }
            }
            if let Some(v) = prev.get("sample_start") {
                preview_hint.sample_start = parse_u64_flexible(v, "preview.sample_start")? as u32;
            }
            if let Some(v) = prev.get("max_frames") {
                preview_hint.max_frames =
                    (parse_u64_flexible(v, "preview.max_frames")? as u32).clamp(30, 2600);
            }
            if let Some(v) = prev.get("sample_step") {
                preview_hint.sample_step =
                    (parse_u64_flexible(v, "preview.sample_step")? as u32).max(1);
            }
        }

        let regions = obj
            .get("regions")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| "technos-manifest 缺少 `regions` 对象".to_owned())?;

        let main = parse_region(regions, &["main", "maincpu"], true, 0x10_0000)?;
        let sound = parse_region(regions, &["sound", "audiocpu"], true, 0x1_0000)?;
        let chars = parse_region(regions, &["chars", "gfx1"], false, 0x2_0000)?;
        let sprites = parse_region(regions, &["sprites", "gfx2"], false, 0xA0_0000)?;
        let tiles = parse_region(regions, &["tiles", "gfx3"], false, 0x30_0000)?;
        let oki = parse_region(regions, &["oki", "samples"], false, 0x8_0000)?;

        Ok(Self {
            id,
            name,
            label,
            description,
            config,
            preview_hint,
            main,
            sound,
            chars,
            sprites,
            tiles,
            oki,
        })
    }
}

fn parse_region(
    regions: &HashMap<String, JsonValue>,
    keys: &[&str],
    required: bool,
    default_size: usize,
) -> Result<ManifestRegion, String> {
    let found = keys.iter().find_map(|k| regions.get(*k));
    let Some(val) = found else {
        if required {
            return Err(format!("regions 缺少必填分区 `{}`", keys[0]));
        }
        return Ok(ManifestRegion {
            size: default_size,
            chunks: Vec::new(),
        });
    };
    let obj = val
        .as_object()
        .ok_or_else(|| format!("regions.{} 必须是对象", keys[0]))?;
    let size = match obj.get("size") {
        Some(v) => parse_u64_flexible(v, &format!("regions.{}.size", keys[0]))? as usize,
        None => default_size,
    };
    if size == 0 || size > 32 * 1024 * 1024 {
        return Err(format!("regions.{}.size 越界: {size:#x}", keys[0]));
    }
    let chunks_arr = obj
        .get("chunks")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| format!("regions.{} 缺少 `chunks` 数组", keys[0]))?;
    let mut chunks = Vec::with_capacity(chunks_arr.len());
    for (idx, item) in chunks_arr.iter().enumerate() {
        let c = item
            .as_object()
            .ok_or_else(|| format!("regions.{}.chunks[{idx}] 必须是对象", keys[0]))?;
        let mut names = Vec::new();
        if let Some(f) = c.get("file").and_then(JsonValue::as_str)
            && !f.trim().is_empty()
        {
            names.push(f.trim().to_ascii_lowercase());
        }
        if let Some(arr) = c.get("names").and_then(JsonValue::as_array) {
            for n in arr {
                if let Some(s) = n.as_str()
                    && !s.trim().is_empty()
                {
                    let lower = s.trim().to_ascii_lowercase();
                    if !names.contains(&lower) {
                        names.push(lower);
                    }
                }
            }
        }
        let crc = match c.get("crc") {
            Some(v) if !v.is_null() => Some(parse_u64_flexible(
                v,
                &format!("regions.{}.chunks[{idx}].crc", keys[0]),
            )? as u32),
            _ => None,
        };
        if names.is_empty() && crc.is_none() {
            return Err(format!(
                "regions.{}.chunks[{idx}] 至少需要提供 `file`/`names` 或 `crc`",
                keys[0]
            ));
        }
        let offset = match c.get("offset") {
            Some(v) => parse_u64_flexible(
                v,
                &format!("regions.{}.chunks[{idx}].offset", keys[0]),
            )? as usize,
            None => 0,
        };
        let interleave_odd = match c.get("interleave").and_then(JsonValue::as_str) {
            None | Some("flat") | Some("none") | Some("") => None,
            Some("even") | Some("msb") | Some("high") => Some(false),
            Some("odd") | Some("lsb") | Some("low") => Some(true),
            Some(other) => {
                return Err(format!(
                    "regions.{}.chunks[{idx}].interleave 不支持的值: {other}（仅支持 flat/even/odd）",
                    keys[0]
                ));
            }
        };
        let src_offset = match c.get("src_offset") {
            Some(v) => parse_u64_flexible(
                v,
                &format!("regions.{}.chunks[{idx}].src_offset", keys[0]),
            )? as usize,
            None => 0,
        };
        let length = match c.get("length") {
            Some(v) if !v.is_null() => Some(parse_u64_flexible(
                v,
                &format!("regions.{}.chunks[{idx}].length", keys[0]),
            )? as usize),
            _ => None,
        };
        chunks.push(ManifestChunk {
            names,
            crc,
            offset,
            interleave_odd,
            src_offset,
            length,
        });
    }
    Ok(ManifestRegion { size, chunks })
}

pub(crate) fn sanitize_id_stem(filename: &str) -> String {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let stem = base.split('.').next().unwrap_or(base);
    let mut out = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "custom".to_owned()
    } else {
        trimmed
    }
}

fn parse_u64_flexible(v: &JsonValue, field: &str) -> Result<u64, String> {
    match v {
        JsonValue::Number(n) if *n >= 0.0 => Ok(*n as u64),
        JsonValue::String(s) => {
            let t = s.trim();
            if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16)
                    .map_err(|_| format!("字段 `{field}` 十六进制格式非法: {s}"))
            } else {
                t.parse::<u64>()
                    .map_err(|_| format!("字段 `{field}` 数字格式非法: {s}"))
            }
        }
        _ => Err(format!("字段 `{field}` 必须是整数或十六进制字符串")),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(HashMap<String, JsonValue>),
}

impl JsonValue {
    fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }
    fn as_object(&self) -> Option<&HashMap<String, JsonValue>> {
        match self {
            Self::Object(o) => Some(o),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        let bytes = s.as_bytes();
        let pos = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
        Self { bytes, pos }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        let b = self.peek().ok_or_else(|| "JSON 意外结束".to_owned())?;
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.expect_lit(b"true", JsonValue::Bool(true)),
            b'f' => self.expect_lit(b"false", JsonValue::Bool(false)),
            b'n' => self.expect_lit(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(format!("JSON 偏移 {} 处存在非法字符 '{}'", self.pos, b as char)),
        }
    }

    fn expect_lit(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("JSON 偏移 {} 处字面量语法错误", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut map = HashMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("JSON 对象偏移 {} 处期望字符串键", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("JSON 对象偏移 {} 处期望 ':'", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("JSON 对象偏移 {} 处期望 ',' 或 '}}'", self.pos)),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("JSON 数组偏移 {} 处期望 ',' 或 ']'", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = self.peek().ok_or_else(|| "JSON 字符串转义截断".to_owned())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let u1 = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&u1) {
                            if !self.bytes[self.pos..].starts_with(b"\\u") {
                                return Err("JSON 字符串 UTF-16 代理对不完整".to_owned());
                            }
                            self.pos += 2;
                            let u2 = self.parse_hex4()?;
                            let cp = 0x10000
                                + (((u1 as u32 - 0xD800) << 10) | (u2 as u32 - 0xDC00));
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| "JSON 无效 Unicode 码点".to_owned())?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(u1 as u32)
                                .ok_or_else(|| "JSON 无效 Unicode 码点".to_owned())?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(format!("JSON 未知转义字符 '\\{}'", esc as char)),
                }
            } else {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && self.bytes[self.pos] != b'"'
                    && self.bytes[self.pos] != b'\\'
                {
                    self.pos += 1;
                }
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| "JSON 字符串包含非法 UTF-8".to_owned())?;
                out.push_str(s);
            }
        }
        Err("JSON 字符串未闭合".to_owned())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("JSON \\u 转义长度不足".to_owned());
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "JSON \\u 转义非 ASCII".to_owned())?;
        self.pos += 4;
        u16::from_str_radix(s, 16).map_err(|_| format!("JSON \\u 转义非法: {s}"))
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len()
            && matches!(
                self.bytes[self.pos],
                b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'
            )
        {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "JSON 数字非 UTF-8".to_owned())?;
        let n = s
            .parse::<f64>()
            .map_err(|_| format!("JSON 数字解析失败: {s}"))?;
        Ok(JsonValue::Number(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_technos_manifest_with_preview_and_regions() {
        let json = r#"{
          "schema": "technos-manifest/v1",
          "id": "technos-hack",
          "name": "街机 · 变身忍者改版",
          "label": "SF HACK",
          "board": { "six_button": false, "default_dsw1": "0xFE", "default_dsw2": "0xFF" },
          "preview": { "coin_frame": 100, "sample_start": 400, "max_frames": 600, "sample_step": 10 },
          "regions": {
            "main": { "size": "0x100000", "chunks": [
              { "file": "p0_e.bin", "offset": "0x00000", "interleave": "even" },
              { "file": "p0_o.bin", "offset": "0x00001", "interleave": "odd" }
            ]},
            "sound": { "size": "0x10000", "chunks": [{ "file": "snd.bin", "offset": 0 }] }
          }
        }"#;
        let m = TechnosManifest::parse(json, "fallback.zip").unwrap();
        assert_eq!(m.id, "technos-hack");
        assert!(!m.config.six_button);
        assert_eq!(m.preview_hint.coin_frame, Some(100));
        assert_eq!(m.preview_hint.max_frames, 600);
        assert_eq!(m.main.chunks.len(), 2);
        assert_eq!(m.main.chunks[0].interleave_odd, Some(false));
        assert_eq!(m.main.chunks[1].interleave_odd, Some(true));
    }
}
