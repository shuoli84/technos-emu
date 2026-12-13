use technos_emu::rom::{PreparedTechnosCartridge, build_demo_cartridge};
use technos_emu::{SCREEN_H, SCREEN_W, TechnosCore};

#[test]
fn demo_board_boots_renders_and_roundtrips_cache() {
    let cart = build_demo_cartridge();
    let encoded = cart.encode();
    let decoded = PreparedTechnosCartridge::decode(&encoded).expect("TSF1 roundtrip");
    assert_eq!(decoded.rom_hash, cart.rom_hash);

    let mut core = TechnosCore::new(decoded);
    for _ in 0..16 {
        core.step_frame(true);
        core.clear_audio();
    }
    assert!(core.video_enabled(), "demo board should enable video");
    let fb = core.framebuffer_rgba();
    assert_eq!(fb.len(), SCREEN_W * SCREEN_H * 4);

    let mut non_black = 0usize;
    for px in fb.chunks_exact(4).step_by(17) {
        if (px[0] | px[1] | px[2]) != 0 {
            non_black += 1;
        }
    }
    assert!(non_black > 1000, "demo board should render visible pixels across full screen, got {non_black}");
}
