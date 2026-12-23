//! Streaming MPEG-1 / MPEG-2 video decoding on top of `oxideav-mpeg12video`'s [`SequenceDecoder`].
//!
//! The decoder takes the elementary stream in pieces and returns frames in display order, but it knows
//! nothing about time: its frames carry the byte offset of the picture they came from. This adapter keeps
//! the offset of every picture start code it has pushed together with the presentation time of the packet
//! that carried it, so each frame gets the timestamp of its own packet however the pictures were reordered.
//!
//! * A packet that holds several pictures (program streams) stamps the later ones one frame period apart.
//! * After a seek the decoder is rebuilt; the last sequence header seen is replayed in front of the first
//!   bytes if they do not start with one, because a decoder cannot start without it.
//! * Damaged pictures are concealed rather than aborting the stream, and the leading B-pictures of an open
//!   GOP, whose reference was skipped by the seek, are dropped.

use std::collections::VecDeque;

use oxideav_mpeg12video::sequence_extension::ChromaFormat;
use oxideav_mpeg12video::video_sequence::{DecodedFrame, SequenceDecoder};

/// Picture start code `00 00 01 00`.
const PICTURE: [u8; 4] = [0, 0, 1, 0x00];
const SEQUENCE_HEADER: [u8; 4] = [0, 0, 1, 0xB3];

/// One decoded picture in display order.
pub(crate) struct Decoded {
    pub width: usize,
    pub height: usize,
    pub chroma: ChromaFormat,
    pub planes: [Vec<u8>; 3],
    pub pts: Option<i64>,
    pub progressive: bool,
    pub top_field_first: bool,
    /// `aspect_ratio_information` of the sequence header (ISO/IEC 13818-2 table 6-3), if one was seen.
    pub aspect_code: Option<u8>,
    /// The sequence carries a `sequence_extension` (MPEG-2): the aspect code is then a display aspect ratio, not
    /// an MPEG-1 pixel aspect ratio.
    pub mpeg2: bool,
}

pub(crate) struct Mpeg12 {
    dec: SequenceDecoder,
    /// Bytes pushed into `dec` so far (the origin of `stream_offset`).
    pushed: u64,
    /// `(offset of a picture start code, presentation time)` in push order.
    pictures: VecDeque<(u64, Option<i64>)>,
    /// Last bytes pushed, to find start codes that straddle two packets.
    tail: Vec<u8>,
    /// Nominal duration of one picture in the packet time base (0 if unknown).
    frame_ticks: i64,
    /// Last sequence header with its extensions, replayed after a reset.
    sequence_header: Vec<u8>,
    aspect_code: Option<u8>,
    needs_header: bool,
}

impl Mpeg12 {
    /// `frame_ticks`: duration of a picture in the time base of the packets; `extra_data`: the container's
    /// codec private data (an MPEG-2 sequence header in Matroska and MP4), possibly empty.
    pub(crate) fn new(frame_ticks: i64, extra_data: &[u8]) -> Self {
        let mut s = Self {
            dec: SequenceDecoder::with_concealment(),
            pushed: 0,
            pictures: VecDeque::new(),
            tail: Vec::new(),
            frame_ticks,
            sequence_header: Vec::new(),
            aspect_code: None,
            needs_header: false,
        };
        if extra_data.starts_with(&SEQUENCE_HEADER) {
            s.remember_header(extra_data, true);
        }
        s
    }

    /// Starts over (after a seek): nothing of the old stream may reach the new one.
    pub(crate) fn reset(&mut self) {
        self.dec = SequenceDecoder::with_concealment();
        self.pushed = 0;
        self.pictures.clear();
        self.tail.clear();
        self.needs_header = true;
    }

    /// Keeps the sequence header (with its extension and user data, up to the first GOP or picture) found in `data`.
    /// A header that runs to the end of `data` may be cut short by the packet boundary, so it is kept only when
    /// `open_end` says that `data` is the whole header (codec private data).
    fn remember_header(&mut self, data: &[u8], open_end: bool) {
        let Some(at) = data.windows(4).position(|w| w == SEQUENCE_HEADER) else { return };
        let mut end = data.len();
        let mut i = at + 4;
        while i + 4 <= data.len() {
            if data[i..i + 3] == [0, 0, 1] && matches!(data[i + 3], 0xB8 | 0x00) {
                end = i;
                break;
            }
            i += 1;
        }
        if (end < data.len() || open_end) && end - at >= 12 {
            self.sequence_header = data[at..end].to_vec();
            if let Some(&b) = data.get(at + 7) {
                self.aspect_code = Some(b >> 4);
            }
        }
    }

    /// Adds one packet. `pts` is its presentation time, `duration` its length (both in the packet time base).
    pub(crate) fn push(&mut self, data: &[u8], pts: Option<i64>, duration: i64) {
        if data.is_empty() {
            return;
        }
        self.remember_header(data, false);
        if self.needs_header {
            self.needs_header = false;
            let first_picture = data.windows(4).position(|w| w == PICTURE);
            let first_sequence = data.windows(4).position(|w| w == SEQUENCE_HEADER);
            let has_header = matches!((first_sequence, first_picture), (Some(s), Some(p)) if s < p) || first_picture.is_none() && first_sequence.is_some();
            if !has_header && !self.sequence_header.is_empty() {
                let header = self.sequence_header.clone();
                self.dec.push(&header);
                self.pushed += header.len() as u64;
                self.tail.clear();
            }
        }
        let step = if self.frame_ticks > 0 { self.frame_ticks } else { duration.max(0) };
        // Picture start codes, including one that begins in the previous packet.
        let mut scan = std::mem::take(&mut self.tail);
        let carried = scan.len();
        scan.extend_from_slice(data);
        let base = self.pushed - carried as u64;
        let mut k = 0i64;
        for i in 0..scan.len().saturating_sub(3) {
            if scan[i..i + 4] == PICTURE {
                self.pictures.push_back((base + i as u64, pts.map(|p| p.saturating_add(k.saturating_mul(step)))));
                if self.pictures.len() > 4096 {
                    self.pictures.pop_front();
                }
                k += 1;
            }
        }
        self.tail = scan[scan.len().saturating_sub(3)..].to_vec();
        self.dec.push(data);
        self.pushed += data.len() as u64;
    }

    /// Declares the end of the stream: the last pictures can now be released.
    pub(crate) fn finish(&mut self) {
        self.dec.finish();
    }

    /// The next frame in display order, `Ok(None)` when more data is needed.
    pub(crate) fn next_frame(&mut self) -> Result<Option<Decoded>, String> {
        match self.dec.next_frame() {
            Ok(None) => Ok(None),
            Ok(Some(df)) => Ok(Some(self.convert(df))),
            Err(e) => Err(e.to_string()),
        }
    }

    fn convert(&mut self, df: DecodedFrame) -> Decoded {
        let pts = df.stream_offset.and_then(|off| {
            let idx = self.pictures.binary_search_by_key(&off, |&(o, _)| o).ok()?;
            let pts = self.pictures[idx].1;
            // Frames come out in display order, whose offsets are only locally out of order.
            for _ in 0..idx.saturating_sub(16) {
                self.pictures.pop_front();
            }
            pts
        });
        let vf = oxideav_mpeg12video::decoder::frame_buffer_to_video_frame(&df.frame);
        let mut planes = [Vec::new(), Vec::new(), Vec::new()];
        for (dst, src) in planes.iter_mut().zip(vf.planes) {
            *dst = src.data;
        }
        Decoded {
            width: df.frame.width,
            height: df.frame.height,
            chroma: df.frame.chroma_format,
            planes,
            pts,
            progressive: df.progressive_frame,
            top_field_first: df.top_field_first,
            aspect_code: self.aspect_code,
            mpeg2: self.sequence_header.windows(5).any(|w| w[..4] == [0, 0, 1, 0xB5] && w[4] >> 4 == 1),
        }
    }
}

/// Sample aspect ratio from `aspect_ratio_information`: a display aspect ratio in MPEG-2 (ISO/IEC 13818-2
/// table 6-3) which is turned into a sample one with the picture size, a pixel aspect ratio in MPEG-1 (ISO/IEC
/// 11172-2 table). `None` for square pixels or an unknown code.
pub(crate) fn sample_aspect(code: u8, width: usize, height: usize, mpeg2: bool) -> Option<(i32, i32)> {
    if !mpeg2 {
        // FFmpeg's table of pixel aspect ratios (height / width), inverted into a sample aspect with at most
        // 255 on either side.
        const PIXEL_ASPECT: [f64; 16] = [0.0, 1.0, 0.6735, 0.7031, 0.7615, 0.8055, 0.8437, 0.8935, 0.9157, 0.9815, 1.0255, 1.0695, 1.0950, 1.1575, 1.2015, 0.0];
        let r = *PIXEL_ASPECT.get(usize::from(code))?;
        if r <= 0.0 {
            return None;
        }
        let (n, d) = d2q(1.0 / r, 255);
        return (n != d).then_some((n as i32, d as i32));
    }
    if width == 0 || height == 0 {
        return None;
    }
    let (dar_w, dar_h) = match code {
        2 => (4, 3),
        3 => (16, 9),
        4 => (221, 100),
        _ => return None,
    };
    let (num, den) = (dar_w * height as i64, dar_h * width as i64);
    let g = gcd(num.unsigned_abs(), den.unsigned_abs()).max(1) as i64;
    ((num / g) as i32 != (den / g) as i32).then_some(((num / g) as i32, (den / g) as i32))
}

/// The closest fraction to `d` whose numerator and denominator do not exceed `max` (continued fractions, the
/// way libavutil's `av_d2q`/`av_reduce` do it, so that the same input gives the same answer).
fn d2q(d: f64, max: i64) -> (i64, i64) {
    let exponent = ((d.abs() + 1e-20).log2() as i32).max(0);
    let den = 1i64 << (61 - exponent);
    let (mut num, mut den) = (((d * den as f64) + 0.5) as i64, den);
    let g = gcd(num.unsigned_abs(), den.unsigned_abs()).max(1) as i64;
    (num, den) = (num / g, den / g);
    let (mut a0, mut a1) = ((0i64, 1i64), (1i64, 0i64));
    if num <= max && den <= max {
        a1 = (num, den);
        den = 0;
    }
    while den != 0 {
        let x = num / den;
        let next_den = num - den * x;
        let (a2n, a2d) = (x * a1.0 + a0.0, x * a1.1 + a0.1);
        if a2n > max || a2d > max {
            let mut x = x;
            if a1.0 != 0 {
                x = (max - a0.0) / a1.0;
            }
            if a1.1 != 0 {
                x = x.min((max - a0.1) / a1.1);
            }
            if den as i128 * (2 * x as i128 * a1.1 as i128 + a0.1 as i128) > num as i128 * a1.1 as i128 {
                a1 = (x * a1.0 + a0.0, x * a1.1 + a0.1);
            }
            break;
        }
        a0 = a1;
        a1 = (a2n, a2d);
        num = den;
        den = next_den;
    }
    a1
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_aspect_becomes_sample_aspect() {
        assert_eq!(sample_aspect(2, 720, 576, true), Some((16, 15)));
        assert_eq!(sample_aspect(3, 720, 576, true), Some((64, 45)));
        assert_eq!(sample_aspect(3, 1920, 1080, true), None, "square pixels need no correction");
        assert_eq!(sample_aspect(1, 720, 576, true), None);
    }

    #[test]
    fn mpeg1_codes_are_pixel_aspect_ratios_like_ffmpeg_reports_them() {
        // Values printed by ffprobe 6.1 for streams written with -aspect 16:9 and 4:3 at 352x288.
        assert_eq!(sample_aspect(2, 352, 288, false), Some((49, 33)));
        assert_eq!(sample_aspect(8, 352, 288, false), Some((178, 163)));
        assert_eq!(sample_aspect(1, 352, 288, false), None);
        assert_eq!(sample_aspect(0, 352, 288, false), None);
        assert_eq!(sample_aspect(15, 352, 288, false), None);
    }

    #[test]
    fn picture_start_codes_are_found_across_packets_and_stamped() {
        let mut m = Mpeg12::new(3600, &[]);
        // Packet A ends inside the start code of the picture that starts packet B.
        m.push(&[0, 0, 1, 0xB3, 1, 2, 3, 4, 0, 0, 1, 0x00, 9, 9, 0, 0], Some(1000), 3600);
        m.push(&[1, 0x00, 7, 7, 0, 0, 1, 0x00, 5], Some(8000), 3600);
        let offsets: Vec<_> = m.pictures.iter().copied().collect();
        // First picture at byte 8 of A; the second begins at the last two bytes of A (offset 14); the third at
        // byte 4 of B (16 + 4), and is stamped one frame after the first picture found in that push.
        assert_eq!(offsets, vec![(8, Some(1000)), (14, Some(8000)), (20, Some(8000 + 3600))]);
    }

    #[test]
    fn the_sequence_header_is_replayed_after_a_reset() {
        let mut m = Mpeg12::new(3600, &[]);
        let header = [0, 0, 1, 0xB3, 0x2D, 0x02, 0x40, 0x23, 0, 0, 0, 0];
        let mut a = header.to_vec();
        a.extend_from_slice(&[0, 0, 1, 0xB8, 0, 0, 0, 0, 0, 0, 1, 0x00, 1, 2]);
        m.push(&a, Some(0), 3600);
        assert_eq!(m.sequence_header, header.to_vec());
        assert_eq!(m.aspect_code, Some(2));
        m.reset();
        m.push(&[0, 0, 1, 0x00, 5, 5], Some(500), 3600);
        // The replayed header comes first, so the picture is after it.
        assert_eq!(m.pictures.front().map(|p| p.0), Some(header.len() as u64));
        assert_eq!(m.pushed, header.len() as u64 + 6);
    }
}
