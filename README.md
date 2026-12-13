# technos-emu

纯 Rust 零 C/FFI 编写的 **Technos Japan 68000** 街机模拟器核心库（首发完整支持 1993 年《变身忍者 / Shadow Force》基板），支持原生桌面目标与 `wasm32-unknown-unknown`。

> 本仓库仅包含开源硬件仿真代码与极简 68000 开源演示板，**不包含任何受版权保护的商业街机 ROM 文件**。

## 硬件架构支持

- **主 CPU**：Motorola **68000** @ `14.0 MHz`（`r68k`，精确 `896` 周期/扫描线 × `272` 行 = `57.4446 Hz`，支持 Level 1 光栅中断、Level 2 每 16 行输入中断、Level 3 VBlank 中断及显式 IRQ ACK，内置自然模式与 1.5× 高性能超频模式）
- **音频 CPU**：Zilog **Z80** @ `3.579545 MHz`（`z80emu`，68000 写 `0x1D000C` Sound Latch 触发 NMI，YM2151 定时器 IRQ 接入 INT）
- **音频子系统**：
  - Yamaha **YM2151 (OPM)** 8 声道 4 算子 FM 合成器（含静音通道快跳优化）
  - 纯 Rust **OKI MSM6295** 4 声道 4-bit ADPCM 采样芯片（`1.6869 MHz` / Pin 7 HIGH / 双 256 KB ROM Bank 切换）
  - 混音输出 `44,100 Hz` 立体声 `i16` PCM
- **视频子系统**：Technos **TJ-002 / TJ-004 / TJ-005**（`320 × 240` 逐行光栅渲染）：
  - `BG1`：32×32 个 16×16 6bpp 不透明卷轴背景
  - `BG0`：32×32 个 16×16 6bpp 透明卷轴背景（支持 X/Y 翻转与前景像素优先级）
  - `Sprites`：512 槽 VBlank 双缓冲 16×16 5bpp 精灵（支持 1–8 块纵向拼接、前后层优先级遮挡与按行 Y-bucket 渲染）
  - `FG`：64×32 个 8×8 4bpp 顶层字符/HUD 层
  - 16,384 色 `xBGR555` 调色板 + 8-bit 屏幕亮度渐隐（`0x1D000D`）+ 可选 CRT 扫描线
  - 采用**按块懒解码缓存**与行非零位掩码，兼顾首帧低延迟与 Wasmtime 高帧率
- **缓存与联机**：支持二进制 `TSF1` 预处理缓存编解码（`PreparedTechnosCartridge::encode` / `decode`），并提供确定性 `ram_crc16()` 用于帧同步（Lockstep）双打联机校验

## Cargo Features

| Feature | 附加依赖 | 说明 |
| --- | --- | --- |
| `default`（空） | `r68k`, `z80emu` | 完整模拟器核心、`TSF1` 二进制缓存编解码与开源演示板，适合嵌入 WASM 运行时 |
| `rom-loader` | `crc32fast`, `zip` | 启用流式 MAME `.zip` ROM 解析（CRC32 + 文件名匹配）与 16-bit 大端字节交织拼装 |

目前已内置 ROM 清单映射的游戏（需用户自行提供合法 ROM）：
- `shadfrceu.zip` / `shadfrce.zip` — *Shadow Force (US, Version 2)*（美版 6 键《变身忍者》）
- `shadfrce.zip` — *Shadow Force (World, Version 3)*（世界版 3 键）
- `shadfrcej.zip` — *Shadow Force - Henshin Ninja (Japan, Version 2)*（日版 3 键）

## 快速上手

```rust
use technos_emu::{ArcadeInput, SCREEN_H, SCREEN_W, TechnosCore, rom};

// 运行内置开源演示板（或启用 `rom-loader` 使用 `rom::prepare_from_reader` 加载 `.zip` ROM）
let cart = rom::build_demo_cartridge();
let mut core = TechnosCore::new(cart);

core.set_input(ArcadeInput::default());
core.step_frame(false);

let rgba: &[u8] = core.framebuffer_rgba(); // 320 * 240 * 4 (RGBA8)
let pcm: &[i16] = core.audio_samples();    // 44,100 Hz 立体声交错采样
core.clear_audio();
```

## 构建与测试

```bash
# 1. 默认单元测试与开源演示板集成测试
cargo test

# 2. 启用 rom-loader 特性测试
cargo test --features rom-loader

# 3. 校验 wasm32-unknown-unknown 交叉编译
cargo check --target wasm32-unknown-unknown
cargo check --target wasm32-unknown-unknown --features rom-loader

# 4. 可选：使用本地合法 ROM 进行开机自检、选人、第一关实战与音频回归测试
TECHNOS_TEST_ROM=/path/to/shadfrce.zip cargo test --release --features rom-loader --test rom_verify -- --ignored --nocapture
```

## 开源许可与致谢

本项目采用 **MIT OR Apache-2.0** 双许可协议开源（详见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)）。

硬件寄存器地址映射、图层/精灵格式及中断时序规格参考开源 [MAME](https://github.com/mamedev/mame) 项目（BSD-3-Clause）公开硬件资料独立实现。
