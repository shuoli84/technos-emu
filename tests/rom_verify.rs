//! Native ROM regression verification harness (ignored by default; requires `rom-loader` + `TECHNOS_TEST_ROM`).
//!
//! Run with:
//! `TECHNOS_TEST_ROM=/path/to/shadfrce.zip cargo test --release --features rom-loader --test rom_verify -- --ignored --nocapture`

#![cfg(feature = "rom-loader")]

use std::fs::File;
use std::time::Instant;
use technos_emu::rom::{PreparedTechnosCartridge, prepare_from_reader};
use technos_emu::{ArcadeInput, TechnosCore, inp};

#[test]
#[ignore]
fn verify_shadfrce_boot_gameplay_and_audio() {
    let rom_path = std::env::var("TECHNOS_TEST_ROM")
        .expect("请设置 TECHNOS_TEST_ROM 指向本地合法的 Shadow Force ROM ZIP 路径");

    let t0 = Instant::now();
    let file = File::open(&rom_path).expect("无法打开 ROM ZIP");
    let cart = prepare_from_reader(file, "shadfrce.zip").expect("解析 Shadow Force ROM 失败");
    println!(
        "Loaded ROM in {:?}: id={}, name={}, six_btn={}, hash={:#018x}",
        t0.elapsed(),
        cart.default_id,
        cart.default_name,
        cart.config.six_button,
        cart.rom_hash
    );

    let encoded = cart.encode();
    let decoded = PreparedTechnosCartridge::decode(&encoded).expect("TSF1 解码失败");
    assert_eq!(decoded.rom_hash, cart.rom_hash);

    let mut core = TechnosCore::new(decoded);
    let t_boot = Instant::now();
    for _ in 1..=2000 {
        core.set_input(ArcadeInput::default());
        core.step_frame(false);
        core.clear_audio();
    }
    println!(
        "2000 attract frames in {:?} ({:.1} fps, {:.0} us/f)",
        t_boot.elapsed(),
        2000.0 / t_boot.elapsed().as_secs_f64(),
        t_boot.elapsed().as_micros() as f64 / 2000.0
    );

    let mut audio_peak = 0i32;
    let mut audio_active = 0usize;
    let t_game = Instant::now();
    let mut max_us = 0u128;
    for f in 2001..=3100 {
        let mut input = ArcadeInput::default();
        if (2010..2022).contains(&f) || (2040..2052).contains(&f) {
            input.system |= inp::SYS_COIN1;
        }
        if (2080..2092).contains(&f) {
            input.p1 |= inp::START;
        }
        if (2160..2172).contains(&f) || (2220..2232).contains(&f) {
            input.p1 |= inp::BTN1;
        }
        if f >= 2350 {
            if (f / 40) % 3 != 2 {
                input.p1 |= inp::RIGHT;
            }
            if (f / 8) % 2 == 0 {
                input.p1 |= inp::BTN1;
            }
            if (f % 75) < 6 {
                input.p1 |= inp::BTN2;
            }
            if (f % 110) < 6 {
                input.p1 |= inp::BTN3;
            }
        }
        core.set_input(input);
        let tf = Instant::now();
        core.step_frame(true);
        let us = tf.elapsed().as_micros();
        if us > max_us {
            max_us = us;
        }
        let peak = core
            .audio_samples()
            .iter()
            .map(|&s| i32::from(s).abs())
            .max()
            .unwrap_or(0);
        if peak > 32 {
            audio_active += 1;
        }
        if peak > audio_peak {
            audio_peak = peak;
        }
        core.clear_audio();
    }

    let game_el = t_game.elapsed();
    println!(
        "1100 gameplay frames: avg={:.0}us max={}us ({:.1} fps) | audio peak={}, active={}/1100 | {}",
        game_el.as_micros() as f64 / 1100.0,
        max_us,
        1100.0 / game_el.as_secs_f64(),
        audio_peak,
        audio_active,
        core.debug_summary()
    );
    assert!(core.video_enabled(), "游戏期应开启视频输出");
    assert!(audio_peak > 1000, "游戏期应输出有效 YM2151/OKI 音频");
    assert!(audio_active > 300, "游戏期应持续输出音频");
}
