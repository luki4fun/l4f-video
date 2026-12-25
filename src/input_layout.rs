//! How an Android encoder's input buffer holds a picture: its rows `stride` apart, its chroma
//! after `slice_height` rows of luma, planar (I420) or interleaved (NV12).

/// MediaCodec's planar 4:2:0 (`COLOR_FormatYUV420Planar`); the encoder is asked for this one or
/// for the interleaved one, and names one of the two (or a vendor's own interleaved one) back.
pub const PLANAR: i32 = 19;

/// The layout of one codec's input buffers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputLayout {
    width: usize,
    height: usize,
    stride: usize,
    slice_height: usize,
    planar: bool,
}

impl InputLayout {
    /// Of a `width` x `height` picture, both even, as the codec said it: a stride or slice
    /// height it left out, or gave too small (0 on some phones), is the picture's own.
    pub fn new(width: u32, height: u32, stride: i32, slice_height: i32, color: i32) -> Self {
        let (width, height) = (width as usize, height as usize);
        InputLayout {
            width,
            height,
            stride: usize::try_from(stride).unwrap_or(0).max(width),
            slice_height: usize::try_from(slice_height).unwrap_or(0).max(height),
            planar: color == PLANAR,
        }
    }

    /// The bytes of a buffer the picture takes.
    pub fn len(&self) -> usize {
        let luma = self.stride * self.slice_height;
        let rows = self.height / 2 - 1;
        if self.planar {
            luma + self.chroma_stride() * (self.slice_height / 2 + rows) + self.width / 2
        } else {
            luma + self.stride * rows + self.width
        }
    }

    /// The bytes of a buffer whose last rows are padded as the others are: what a codec expects
    /// to be handed, where it is that long.
    pub fn padded_len(&self) -> usize {
        self.stride * self.slice_height * 3 / 2
    }

    fn chroma_stride(&self) -> usize {
        self.stride.div_ceil(2)
    }

    /// Lays the tight I420 picture `i420` into `out`; false when either is too short for it.
    pub fn fill(&self, i420: &[u8], out: &mut [u8]) -> bool {
        let (w, h) = (self.width, self.height);
        let (cw, ch) = (w / 2, h / 2);
        if i420.len() < w * h + 2 * cw * ch || out.len() < self.len() {
            return false;
        }
        let (y, chroma) = i420.split_at(w * h);
        let (u, v) = chroma.split_at(cw * ch);
        for (row, line) in y.chunks_exact(w).enumerate() {
            out[row * self.stride..][..w].copy_from_slice(line);
        }
        let at = self.stride * self.slice_height;
        if self.planar {
            let stride = self.chroma_stride();
            let second = at + stride * (self.slice_height / 2);
            for (start, plane) in [(at, u), (second, v)] {
                for (row, line) in plane[..cw * ch].chunks_exact(cw).enumerate() {
                    out[start + row * stride..][..cw].copy_from_slice(line);
                }
            }
        } else {
            for row in 0..ch {
                let line = &mut out[at + row * self.stride..][..w];
                let (us, vs) = (&u[row * cw..][..cw], &v[row * cw..][..cw]);
                for (i, (&u, &v)) in us.iter().zip(vs).enumerate() {
                    line[2 * i] = u;
                    line[2 * i + 1] = v;
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4x4: luma 1..=16, U 21..=24, V 31..=34.
    fn picture() -> Vec<u8> {
        (1..=16).chain(21..=24).chain(31..=34).collect()
    }

    #[test]
    fn an_interleaved_buffer_with_padding_gets_its_rows_and_its_chroma_where_the_codec_looks() {
        let l = InputLayout::new(4, 4, 6, 5, 21);
        let mut out = vec![0; l.len()];
        assert!(l.fill(&picture(), &mut out));
        assert_eq!(&out[..4], [1, 2, 3, 4]);
        assert_eq!(&out[6..10], [5, 6, 7, 8]);
        assert_eq!(&out[18..22], [13, 14, 15, 16]);
        // After 5 rows of 6: U and V in turn
        assert_eq!(&out[30..34], [21, 31, 22, 32]);
        assert_eq!(&out[36..40], [23, 33, 24, 34]);
        assert_eq!(out.len(), 40, "the last row needs no padding after it");
    }

    #[test]
    fn a_planar_buffer_with_padding_gets_two_chroma_planes() {
        let l = InputLayout::new(4, 4, 8, 6, PLANAR);
        let mut out = vec![0; l.len()];
        assert!(l.fill(&picture(), &mut out));
        assert_eq!(&out[8..12], [5, 6, 7, 8]);
        assert_eq!((&out[48..50], &out[52..54]), (&[21, 22][..], &[23, 24][..]));
        assert_eq!((&out[60..62], &out[64..66]), (&[31, 32][..], &[33, 34][..]));
        assert_eq!(out.len(), 66);
    }

    #[test]
    fn a_codec_that_names_no_stride_takes_the_picture_tight() {
        for (stride, slice) in [(0, 0), (-1, -1), (2, 1)] {
            let l = InputLayout::new(4, 4, stride, slice, 21);
            assert_eq!(l, InputLayout::new(4, 4, 4, 4, 21));
            assert_eq!(l.len(), 24);
        }
    }

    #[test]
    fn a_buffer_or_a_picture_too_short_is_refused() {
        let l = InputLayout::new(4, 4, 6, 5, 21);
        assert!(!l.fill(&picture(), &mut vec![0; l.len() - 1]));
        assert!(!l.fill(&picture()[1..], &mut vec![0; l.len()]));
    }
}
