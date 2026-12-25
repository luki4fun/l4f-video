//! H.264 encoder for Android through the NDK's MediaCodec: the phone's own, in hardware where it
//! has one. It takes I420 pictures at limited range in the BT.601 matrix, as the desktop's
//! encoders do, and says so in the stream. Every keyframe carries its parameter sets, which tell a
//! viewer's decoder to hold no picture back (`reorder.rs`).

use std::borrow::Cow;
use std::ffi::CStr;
use std::ptr;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Result};
use tracing::{info, warn};

use crate::android_ffi as ffi;
use crate::input_layout::InputLayout;
use crate::reorder::without_reordering;
use crate::{Codec, EncodedFrame};

/// Both sides of a picture are a multiple of this: older phones' encoders refuse others, or
/// send them with a green edge.
pub const SIDE_MULTIPLE: u32 = 16;

/// How long one call waits for the codec to take a picture.
const INPUT_WAIT_US: i64 = 10_000;
/// Pictures in a row an encoder may refuse before it counts as broken.
const MAX_REFUSED: u32 = 60;
/// Pictures a keyframe that was asked for may take to come before it is asked for again: an
/// encoder may drop the request, and says nothing.
const KEY_PATIENCE: u64 = 15;
/// Android's encoders in software, for when the phone's own is refused (its codecs all in use):
/// Codec2's, and the one before it.
const SOFTWARE: [&CStr; 2] = [c"c2.android.avc.encoder", c"OMX.google.h264.encoder"];

/// MediaFormat's words for limited range, the BT.601 matrix (NTSC's) and SDR.
const RANGE_LIMITED: i32 = 2;
const STANDARD_BT601_NTSC: i32 = 4;
const TRANSFER_SDR: i32 = 3;
const BITRATE_MODE_CBR: i32 = 2;

/// An H.264 encoder.
pub struct Encoder {
    codec: *mut ffi::AMediaCodec,
    width: u32,
    height: u32,
    layout: InputLayout,
    /// How long a call waits for its own picture to come out: most of a frame's time.
    output_wait: Duration,
    /// The stream's parameter sets, which the codec hands out once, before its first frame.
    parameter_sets: Vec<u8>,
    /// Pictures queued so far.
    queued: u64,
    /// The time of the newest one, in microseconds: each is later than the one before.
    newest: i64,
    /// How many were queued when a keyframe was asked for that has not come out yet.
    key_asked: Option<u64>,
    refused: u32,
}

// SAFETY: a codec may be used from any thread, one at a time, as `&mut self` keeps it.
unsafe impl Send for Encoder {}

/// A MediaFormat of ours, deleted with it.
struct Format(*mut ffi::AMediaFormat);

impl Format {
    fn new() -> Result<Self> {
        // SAFETY: a constructor without arguments
        let format = unsafe { ffi::AMediaFormat_new() };
        ensure!(!format.is_null(), "AMediaFormat_new returned null");
        Ok(Format(format))
    }

    fn set(&self, key: &CStr, value: i32) {
        // SAFETY: a live format and a C string, copied by the call
        unsafe { ffi::AMediaFormat_setInt32(self.0, key.as_ptr(), value) }
    }

    fn get(&self, key: &CStr) -> Option<i32> {
        let mut value = 0;
        // SAFETY: as above; `value` outlives the call
        unsafe { ffi::AMediaFormat_getInt32(self.0, key.as_ptr(), &mut value) }.then_some(value)
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: ours, once
        unsafe {
            ffi::AMediaFormat_delete(self.0);
        }
    }
}

impl Encoder {
    /// Opens the phone's H.264 encoder. `width` and `height` are multiples of
    /// [`SIDE_MULTIPLE`]. `_forced` names an encoder on the desktop only.
    pub fn new(
        codec: Codec,
        width: u32,
        height: u32,
        bitrate_kbps: u32,
        fps: u32,
        _forced: Option<&str>,
    ) -> Result<Self> {
        if codec != Codec::H264 {
            bail!("{codec:?}: no encoder for it on Android");
        }
        ensure!(
            width > 0
                && height > 0
                && width.is_multiple_of(SIDE_MULTIPLE)
                && height.is_multiple_of(SIDE_MULTIPLE),
            "H264 encoder: {width}x{height} is no multiple of {SIDE_MULTIPLE}"
        );
        let fps = fps.max(1);
        let mut first = None;
        for name in std::iter::once(None).chain(SOFTWARE.map(Some)) {
            // The interleaved input is what hardware takes; a constant rate keeps a face's
            // keyframes small, and some encoders do not know it
            for color in [
                ffi::COLOR_FormatYUV420SemiPlanar,
                ffi::COLOR_FormatYUV420Planar,
            ] {
                for constant_rate in [true, false] {
                    match Self::open(name, width, height, bitrate_kbps, fps, color, constant_rate) {
                        Ok(encoder) => {
                            info!(
                                ?name,
                                width,
                                height,
                                color,
                                constant_rate,
                                layout = ?encoder.layout,
                                "AMediaCodec: H264 encoder open"
                            );
                            return Ok(encoder);
                        }
                        // The phone's own choice says why best
                        Err(e) => first = first.or(Some(e)),
                    }
                }
            }
        }
        Err(first.unwrap_or_else(|| anyhow!("AMediaCodec: no H264 encoder")))
    }

    /// Opens the encoder called `name`, or the phone's own choice.
    fn open(
        name: Option<&CStr>,
        width: u32,
        height: u32,
        kbps: u32,
        fps: u32,
        color: i32,
        constant_rate: bool,
    ) -> Result<Self> {
        let mime = c"video/avc";
        // SAFETY: a C string; null when the phone has none
        let codec = unsafe {
            match name {
                Some(name) => ffi::AMediaCodec_createCodecByName(name.as_ptr()),
                None => ffi::AMediaCodec_createEncoderByType(mime.as_ptr()),
            }
        };
        ensure!(
            !codec.is_null(),
            "AMediaCodec: this phone has no H264 encoder"
        );
        // Owned from here: dropping it deletes the codec, whatever fails below
        let mut encoder = Encoder {
            codec,
            width,
            height,
            layout: InputLayout::new(width, height, 0, 0, color),
            output_wait: Duration::from_millis(u64::from(700 / fps)),
            parameter_sets: Vec::new(),
            queued: 0,
            newest: -1,
            key_asked: None,
            refused: 0,
        };
        let format = Format::new()?;
        // SAFETY: C strings, copied by the call
        unsafe { ffi::AMediaFormat_setString(format.0, c"mime".as_ptr(), mime.as_ptr()) };
        for (key, value) in [
            (c"width", width as i32),
            (c"height", height as i32),
            (c"color-format", color),
            (c"bitrate", (kbps * 1000) as i32),
            (c"frame-rate", fps as i32),
            // Keyframes come when the caller asks; the codec's own only as a net
            (
                c"i-frame-interval",
                2 * crate::KEYFRAME_INTERVAL_SECS as i32,
            ),
            (c"max-bframes", 0),
            (c"priority", 0),
            (c"color-range", RANGE_LIMITED),
            (c"color-standard", STANDARD_BT601_NTSC),
            (c"color-transfer", TRANSFER_SDR),
        ] {
            format.set(key, value);
        }
        if constant_rate {
            format.set(c"bitrate-mode", BITRATE_MODE_CBR);
        }
        // SAFETY: a live codec and format, no surface and no crypto
        let status = unsafe {
            ffi::AMediaCodec_configure(
                codec,
                format.0,
                ptr::null_mut(),
                ptr::null_mut(),
                ffi::AMEDIACODEC_CONFIGURE_FLAG_ENCODE,
            )
        };
        ensure!(
            status == ffi::AMEDIA_OK,
            "AMediaCodec: H264 encoder refused {width}x{height} (color {color}): {status}"
        );
        // SAFETY: configured just now
        let status = unsafe { ffi::AMediaCodec_start(codec) };
        ensure!(
            status == ffi::AMEDIA_OK,
            "AMediaCodec: H264 encoder did not start: {status}"
        );
        // SAFETY: started just now; null where the phone cannot say
        let input = unsafe { ffi::input_format(codec) };
        if !input.is_null() {
            let input = Format(input);
            encoder.layout = InputLayout::new(
                width,
                height,
                input.get(c"stride").unwrap_or(0),
                input.get(c"slice-height").unwrap_or(0),
                input.get(c"color-format").unwrap_or(color),
            );
        }
        Ok(encoder)
    }

    /// Encodes one tight I420 picture taken at `pts`, in microseconds: the frames that came out,
    /// usually its own, each with the time of its own picture. None while the codec is too busy to
    /// take it: nothing then refers to the picture left out.
    pub fn encode(
        &mut self,
        i420: &[u8],
        pts: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        let due = |asked| self.queued - asked >= KEY_PATIENCE;
        if force_keyframe && self.key_asked.is_none_or(due) {
            self.ask_key()?;
        }
        let mut frames = Vec::new();
        if !self.queue(i420, pts)? {
            // It takes no picture while what it made waits to be fetched
            self.fetch(&mut frames, Duration::ZERO)?;
            if !self.queue(i420, pts)? {
                self.refused += 1;
                ensure!(
                    self.refused < MAX_REFUSED,
                    "AMediaCodec: the encoder took no picture {MAX_REFUSED} times in a row"
                );
                return Ok(frames);
            }
        }
        self.refused = 0;
        self.fetch(&mut frames, self.output_wait)?;
        Ok(frames)
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    fn ask_key(&mut self) -> Result<()> {
        let params = Format::new()?;
        params.set(c"request-sync", 0);
        // SAFETY: a live codec and format
        let status = unsafe { ffi::AMediaCodec_setParameters(self.codec, params.0) };
        if status == ffi::AMEDIA_OK {
            self.key_asked = Some(self.queued);
        } else {
            warn!("AMediaCodec: a keyframe was refused: {status}");
        }
        Ok(())
    }

    /// Hands the picture to the codec; false while it takes none.
    fn queue(&mut self, i420: &[u8], pts: i64) -> Result<bool> {
        let at = pts.max(self.newest + 1);
        // SAFETY: a started codec; the buffer is ours between dequeue and queue, and `size` long
        unsafe {
            let idx = ffi::AMediaCodec_dequeueInputBuffer(self.codec, INPUT_WAIT_US);
            if idx == ffi::AMEDIACODEC_INFO_TRY_AGAIN_LATER {
                return Ok(false);
            }
            ensure!(idx >= 0, "AMediaCodec: dequeueInputBuffer failed: {idx}");
            let idx = idx as usize;
            let mut size = 0usize;
            let buf = ffi::AMediaCodec_getInputBuffer(self.codec, idx, &mut size);
            let laid = !buf.is_null()
                && self
                    .layout
                    .fill(i420, std::slice::from_raw_parts_mut(buf, size));
            if !laid {
                ffi::AMediaCodec_queueInputBuffer(self.codec, idx, 0, 0, 0, 0);
                bail!(
                    "AMediaCodec: a picture of {} bytes does not fit its buffer of {size} ({:?})",
                    i420.len(),
                    self.layout
                );
            }
            let used = self.layout.padded_len().min(size);
            let status =
                ffi::AMediaCodec_queueInputBuffer(self.codec, idx, 0, used as u32, at as u64, 0);
            ensure!(
                status == ffi::AMEDIA_OK,
                "AMediaCodec: queueInputBuffer failed: {status}"
            );
        }
        self.queued += 1;
        self.newest = at;
        Ok(true)
    }

    /// Fetches what came out onto `frames`, up to `wait` for the newest picture's own frame.
    fn fetch(&mut self, frames: &mut Vec<EncodedFrame>, wait: Duration) -> Result<()> {
        let deadline = Instant::now() + wait;
        let mut waiting = true;
        loop {
            let left = if waiting {
                deadline.saturating_duration_since(Instant::now())
            } else {
                Duration::ZERO
            };
            let mut info = ffi::AMediaCodecBufferInfo::default();
            // SAFETY: a started codec; `info` outlives the call
            let idx = unsafe {
                ffi::AMediaCodec_dequeueOutputBuffer(self.codec, &mut info, left.as_micros() as i64)
            };
            match idx {
                ffi::AMEDIACODEC_INFO_TRY_AGAIN_LATER => return Ok(()),
                ffi::AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED
                | ffi::AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED => continue,
                idx if idx < 0 => bail!("AMediaCodec: dequeueOutputBuffer failed: {idx}"),
                _ => {}
            }
            let data = self.take_output(idx as usize, &info);
            if info.flags & ffi::AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG != 0 {
                self.parameter_sets = without_reordering(&data).into_owned();
                info!(sets = ?data, told = self.parameter_sets != data, "AMediaCodec: H264 parameter sets");
                continue;
            }
            if info.presentation_time_us >= self.newest {
                waiting = false;
            }
            if data.is_empty() {
                continue;
            }
            let is_keyframe = info.flags & ffi::AMEDIACODEC_BUFFER_FLAG_KEY_FRAME != 0;
            if is_keyframe {
                self.key_asked = None;
            }
            frames.push(EncodedFrame {
                data: if is_keyframe {
                    self.with_parameter_sets(data)
                } else {
                    data
                },
                is_keyframe,
                pts: info.presentation_time_us,
            });
        }
    }

    /// A copy of output buffer `idx`, given back to the codec.
    fn take_output(&self, idx: usize, info: &ffi::AMediaCodecBufferInfo) -> Vec<u8> {
        // SAFETY: the buffer is ours until its release, and what `info` says is checked against
        // its size
        unsafe {
            let mut size = 0usize;
            let buf = ffi::AMediaCodec_getOutputBuffer(self.codec, idx, &mut size);
            let (at, len) = (
                usize::try_from(info.offset).unwrap_or(usize::MAX),
                usize::try_from(info.size).unwrap_or(usize::MAX),
            );
            let data = if !buf.is_null() && at.checked_add(len).is_some_and(|end| end <= size) {
                std::slice::from_raw_parts(buf.add(at), len).to_vec()
            } else {
                Vec::new()
            };
            ffi::AMediaCodec_releaseOutputBuffer(self.codec, idx, false);
            data
        }
    }

    /// A keyframe with its parameter sets before it: a viewer that joins starts on one.
    fn with_parameter_sets(&self, frame: Vec<u8>) -> Vec<u8> {
        if crate::frame_size::keyframe_size(Codec::H264, &frame).is_some() {
            return match without_reordering(&frame) {
                Cow::Owned(told) => told,
                Cow::Borrowed(_) => frame,
            };
        }
        let mut whole = self.parameter_sets.clone();
        whole.extend_from_slice(&frame);
        whole
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: ours, once; stopping a codec that never started is an error it answers with
        unsafe {
            ffi::AMediaCodec_stop(self.codec);
            ffi::AMediaCodec_delete(self.codec);
        }
    }
}
