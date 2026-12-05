//! The encoders' own GOP is a safety net behind the app's forced keyframes: twice
//! `KEYFRAME_INTERVAL_SECS`, so a share whose app forces none (a viewer asks only on
//! loss) carries no keyframe the encoder made on its own in between.

#![cfg(not(target_os = "android"))]

use l4f_video::encoder::Encoder;
use l4f_video::{Codec, KEYFRAME_INTERVAL_SECS};

/// 33 s of moving 30 fps video through libx264 (every runner has it), no key forced
/// after the first: the only keyframe is the first (with the 4 s interval it was, the
/// encoder made one every 8 s).
#[test]
fn the_encoder_makes_no_keyframe_of_its_own_within_the_interval() {
    const FPS: u32 = 30;
    let (w, h) = (160usize, 96usize);
    let mut encoder = Encoder::new(Codec::H264, w as u32, h as u32, 300, FPS, Some("libx264"))
        .expect("libx264 opens");
    let frames = 33 * FPS as usize;
    assert!(frames < (2 * KEYFRAME_INTERVAL_SECS * FPS) as usize);
    let mut keys = Vec::new();
    let mut i420 = vec![128u8; w * h * 3 / 2];
    for n in 0..frames {
        // A bar that moves: every frame differs from the one before
        for (i, px) in i420[..w * h].iter_mut().enumerate() {
            *px = if (i % w + n) % 40 < 8 { 235 } else { 16 };
        }
        for frame in encoder.encode(&i420, n as i64, n == 0).expect("encodes") {
            if frame.is_keyframe {
                keys.push(n);
            }
        }
    }
    assert_eq!(keys, [0], "keyframes at {keys:?}");
}
