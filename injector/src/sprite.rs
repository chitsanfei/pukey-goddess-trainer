//! Embedded 24-frame RLE sprite used by the GUI animation.
// Generated from the user-supplied GIF. RLE frames: (u16 count, u32 0xAARRGGBB).
pub const W: i32 = 200;
pub const H: i32 = 179;
pub const FRAMES: usize = 24;
pub static DELAYS: [u16; FRAMES] = [
    40, 40, 50, 40, 40, 40, 40, 40, 50, 40, 40, 40, 40, 40, 50, 40, 40, 40, 40, 40, 50, 40, 40, 40,
];
pub static DATA: [&[u8]; FRAMES] = [
    include_bytes!("sprite/frame_00.bin"),
    include_bytes!("sprite/frame_01.bin"),
    include_bytes!("sprite/frame_02.bin"),
    include_bytes!("sprite/frame_03.bin"),
    include_bytes!("sprite/frame_04.bin"),
    include_bytes!("sprite/frame_05.bin"),
    include_bytes!("sprite/frame_06.bin"),
    include_bytes!("sprite/frame_07.bin"),
    include_bytes!("sprite/frame_08.bin"),
    include_bytes!("sprite/frame_09.bin"),
    include_bytes!("sprite/frame_10.bin"),
    include_bytes!("sprite/frame_11.bin"),
    include_bytes!("sprite/frame_12.bin"),
    include_bytes!("sprite/frame_13.bin"),
    include_bytes!("sprite/frame_14.bin"),
    include_bytes!("sprite/frame_15.bin"),
    include_bytes!("sprite/frame_16.bin"),
    include_bytes!("sprite/frame_17.bin"),
    include_bytes!("sprite/frame_18.bin"),
    include_bytes!("sprite/frame_19.bin"),
    include_bytes!("sprite/frame_20.bin"),
    include_bytes!("sprite/frame_21.bin"),
    include_bytes!("sprite/frame_22.bin"),
    include_bytes!("sprite/frame_23.bin"),
];
