//! An H.264 stream told to hold no pictures back: its sequence parameter set says that they come
//! in the order they are shown. A phone's encoder often leaves that out, and a hardware decoder
//! that does not read it holds as many pictures as the level allows, 9 to 16 of a small camera's.

use std::borrow::Cow;

use crate::frame_size::{find_nal, h264_sps_head, BitReader};
use crate::Codec;

/// `stream` (Annex B) with that said, or as it is when it says so already, holds no parameter
/// set, or one this cannot read.
pub fn without_reordering(stream: &[u8]) -> Cow<'_, [u8]> {
    let Some(at) = find_nal(Codec::H264, stream, 7) else {
        return stream.into();
    };
    // The zeros before the next start code are no part of it
    let end = at.start
        + stream[at.clone()]
            .iter()
            .rposition(|&b| b != 0)
            .map_or(0, |i| i + 1);
    let raw = unescaped(&stream[at.start..end]);
    let Some(said) = Said::read(&raw).filter(|s| s.reorder != Some(0)) else {
        return stream.into();
    };
    let mut out = stream[..at.start].to_vec();
    escaped(&said.rewritten(&raw), &mut out);
    out.extend_from_slice(&stream[end..]);
    out.into()
}

/// What a parameter set says of the order.
struct Said {
    /// Its reference pictures: the least a decoder has to keep.
    refs: u32,
    /// The bit its usability information (`vui_parameters`) starts at, its flag.
    vui_at: usize,
    /// The bit the restriction's flag is at, in that information; None without any.
    restriction_at: Option<usize>,
    /// How many pictures may be shown out of order; None: it does not say.
    reorder: Option<u32>,
}

impl Said {
    fn read(raw: &[u8]) -> Option<Self> {
        let mut r = BitReader::new(raw, false);
        let head = h264_sps_head(&mut r)?;
        if !head.frame_mbs_only {
            r.skip(1)?; // mb_adaptive_frame_field_flag
        }
        r.skip(1)?; // direct_8x8_inference_flag
        if r.read_bits(1)? == 1 {
            for _ in 0..4 {
                r.read_ue()?; // frame_crop_*_offset
            }
        }
        let mut said = Said {
            refs: head.refs,
            vui_at: r.position(),
            restriction_at: None,
            reorder: None,
        };
        if r.read_bits(1)? == 0 {
            return Some(said);
        }
        if r.read_bits(1)? == 1 && r.read_bits(8)? == 255 {
            r.skip(32)?; // sar_width, sar_height
        }
        if r.read_bits(1)? == 1 {
            r.skip(1)?; // overscan_appropriate_flag
        }
        if r.read_bits(1)? == 1 {
            r.skip(4)?; // video_format, video_full_range_flag
            if r.read_bits(1)? == 1 {
                r.skip(24)?; // the colour's three
            }
        }
        if r.read_bits(1)? == 1 {
            r.read_ue()?; // chroma_sample_loc_type_top_field
            r.read_ue()?; // and _bottom_field
        }
        if r.read_bits(1)? == 1 {
            r.skip(65)?; // num_units_in_tick, time_scale, fixed_frame_rate_flag
        }
        let nal = hrd(&mut r)?;
        let vcl = hrd(&mut r)?;
        if nal || vcl {
            r.skip(1)?; // low_delay_hrd_flag
        }
        r.skip(1)?; // pic_struct_present_flag
        said.restriction_at = Some(r.position());
        if r.read_bits(1)? == 1 {
            r.skip(1)?; // motion_vectors_over_pic_boundaries_flag
            for _ in 0..4 {
                r.read_ue()?; // the denominators and the vectors' lengths
            }
            said.reorder = Some(r.read_ue()?);
        }
        Some(said)
    }

    /// `raw` up to the restriction, and one that lets no picture be shown out of order.
    fn rewritten(&self, raw: &[u8]) -> Vec<u8> {
        let mut out = Bits::default();
        for i in 0..self.restriction_at.unwrap_or(self.vui_at) {
            out.put(u32::from(raw[i / 8] >> (7 - i % 8) & 1), 1);
        }
        if self.restriction_at.is_none() {
            // The information itself, with none of its other parts
            out.put(1, 1);
            out.put(0, 8);
        }
        out.put(1, 1);
        // Vectors may leave the picture, no size limits, the longest vectors
        out.put(1, 1);
        for value in [0, 0, 16, 16, 0, self.refs] {
            out.ue(value);
        }
        out.ended()
    }
}

/// Reads past one buffer model (`hrd_parameters`), and whether there was one.
fn hrd(r: &mut BitReader) -> Option<bool> {
    if r.read_bits(1)? == 0 {
        return Some(false);
    }
    let count = r.read_ue()?;
    if count > 31 {
        return None;
    }
    r.skip(8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..=count {
        r.read_ue()?; // bit_rate_value_minus1
        r.read_ue()?; // cpb_size_value_minus1
        r.skip(1)?; // cbr_flag
    }
    r.skip(20)?; // the delays' lengths, time_offset_length
    Some(true)
}

/// Bits, the most significant first.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    len: usize,
}

impl Bits {
    fn put(&mut self, value: u32, bits: u32) {
        for i in (0..bits).rev() {
            if self.len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let last = self.bytes.last_mut().expect("just pushed");
            *last |= ((value >> i & 1) as u8) << (7 - self.len % 8);
            self.len += 1;
        }
    }

    fn ue(&mut self, value: u32) {
        let bits = 32 - (value + 1).leading_zeros();
        self.put(0, bits - 1);
        self.put(value + 1, bits);
    }

    /// The bytes, their last bit set after all, as a NAL unit ends.
    fn ended(mut self) -> Vec<u8> {
        self.put(1, 1);
        self.bytes
    }
}

/// A NAL unit without the 03s put in after two zero bytes.
fn unescaped(nal: &[u8]) -> Vec<u8> {
    let mut zeros = 0;
    nal.iter()
        .copied()
        .filter(|&b| {
            let put_in = zeros >= 2 && b == 3;
            zeros = if b == 0 { zeros + 1 } else { 0 };
            !put_in
        })
        .collect()
}

/// `raw` onto `out`, with them.
fn escaped(raw: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in raw {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_size::keyframe_size;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn said(stream: &[u8]) -> Said {
        let at = find_nal(Codec::H264, stream, 7).unwrap();
        Said::read(&unescaped(&stream[at])).unwrap()
    }

    /// A picture parameter set after it, as in a codec's configuration.
    const PPS: &str = "0000000168ce3c80";
    /// 352x640 Baseline without usability information, as many phones' encoders write it.
    fn bare() -> Vec<u8> {
        let mut b = Bits::default();
        for byte in [0x67, 66, 0xC0, 30] {
            b.put(byte, 8);
        }
        // Its id, frame numbers, order type, one reference picture, no gaps
        for value in [0, 0, 2, 1] {
            b.ue(value);
        }
        b.put(0, 1);
        b.ue(352 / 16 - 1);
        b.ue(640 / 16 - 1);
        b.put(0b1100, 4); // whole frames, direct 8x8, no cropping, none of the information
        let mut out = vec![0, 0, 0, 1];
        escaped(&b.ended(), &mut out);
        out
    }

    /// Of x264's: one with a timing and a restriction, one interlaced with 2 pictures reordered.
    const X264: [&str; 2] = [
        "0000000167640020acd94056061e6f0110000003001000000303c0f1831960",
        "0000000167640020acd940560c3cde0220000003002000000783e2c5b2c0",
    ];

    #[test]
    fn a_set_that_does_not_say_is_told_and_says_the_same_otherwise() {
        for (i, sps) in [bare(), hex(X264[0]), hex(X264[1])].iter().enumerate() {
            let stream = [&sps[..], &hex(PPS)].concat();
            println!("set {i}");
            let before = said(&stream);
            let told = without_reordering(&stream);
            let after = said(&told);
            assert_eq!(after.reorder, Some(0));
            assert_eq!(after.refs, before.refs);
            assert_eq!(
                keyframe_size(Codec::H264, &told),
                keyframe_size(Codec::H264, &stream)
            );
            assert!(told.ends_with(&hex(PPS)), "what follows stays");
            // Said once is enough
            assert_eq!(without_reordering(&told), told);
        }
    }

    #[test]
    fn what_holds_no_set_or_a_broken_one_stays_as_it_is() {
        for stream in [
            &[][..],
            &[0, 0, 1, 0x65, 1, 2, 3],
            &[0, 0, 0, 1, 0x67],
            &bare()[..8],
        ] {
            assert_eq!(without_reordering(stream), stream);
        }
    }

    /// FFmpeg's decoder reads a keyframe whose set was rewritten, and the picture is the same.
    #[cfg(not(target_os = "android"))]
    #[test]
    fn a_decoder_reads_it() {
        use crate::{decoder::Decoder, encoder::Encoder};
        let (w, h) = (352u32, 640u32);
        let i420: Vec<u8> = (0..(w * h * 3 / 2)).map(|i| (i % 200) as u8 + 20).collect();
        let mut encoder = Encoder::new(Codec::H264, w, h, 500, 30, Some("libx264")).unwrap();
        let mut keyframe = Vec::new();
        for pts in 0..5 {
            for frame in encoder.encode(&i420, pts, pts == 0).unwrap() {
                if frame.is_keyframe && keyframe.is_empty() {
                    keyframe = frame.data;
                }
            }
        }
        // x264 says it already: unsaid here, to be said again
        let at = find_nal(Codec::H264, &keyframe, 7).unwrap();
        let raw = unescaped(&keyframe[at.clone()]);
        let before = Said::read(&raw).unwrap();
        let mut bits = Bits::default();
        for i in 0..before.vui_at {
            bits.put(u32::from(raw[i / 8] >> (7 - i % 8) & 1), 1);
        }
        bits.put(0, 1);
        let mut bare = keyframe[..at.start].to_vec();
        escaped(&bits.ended(), &mut bare);
        bare.extend_from_slice(&[0]);
        bare.extend_from_slice(&keyframe[at.end..]);
        assert_eq!(said(&bare).reorder, None);
        let told = without_reordering(&bare);
        assert_eq!(said(&told).reorder, Some(0));
        let picture = |stream: &[u8]| {
            let mut decoder = Decoder::new(Codec::H264).unwrap();
            let mut got = decoder.decode(stream).unwrap();
            got.extend(decoder.decode(stream).unwrap());
            got.into_iter()
                .next()
                .map(|f| ((f.width, f.height), f.i420_data))
        };
        let shown = picture(&told).unwrap();
        assert_eq!(shown.0, (w, h));
        assert!(Some(shown) == picture(&keyframe));
    }
}
