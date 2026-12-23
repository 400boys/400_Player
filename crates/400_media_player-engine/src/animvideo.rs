//! Two old lossless/near-lossless delta codecs of the AVI and QuickTime era, which draw each picture on what the
//! previous one left: QuickTime Animation (`rle `, 16/24/32 bits) and Microsoft Video 1 (`MSVC`/`CRAM`/`WHAM`,
//! 15 bits). Both are decoded to RGBA. 8-bit palette variants are refused: a palette that comes from outside the
//! packets is not available here, and a guessed one would show wrong colours.

use crate::container::StreamDesc;
use crate::frame::{Pixel, RawVideoFrame};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// QuickTime Animation at this many bits per pixel.
    Qtrle(u16),
    /// Microsoft Video 1, 15/16-bit blocks.
    Msvc,
}

pub(crate) struct AnimDecoder {
    kind: Kind,
    w: usize,
    h: usize,
    /// The picture as left by the last packet, RGBA.
    canvas: Vec<u8>,
}

/// `5` bits to `8`, bit replication.
fn ex5(c: u16) -> u8 {
    ((c << 3) | (c >> 2)) as u8
}

impl AnimDecoder {
    pub(crate) fn supports(codec: &str) -> bool {
        matches!(codec, "qtrle" | "msvc" | "cram" | "wham" | "msvideo1")
    }

    pub(crate) fn open(stream: &StreamDesc) -> Result<Self, String> {
        const MAX_ANIM_DIM: usize = 8192;
        const MAX_ANIM_PIXELS: usize = 32_000_000;
        let (w, h) = (stream.width as usize, stream.height as usize);
        if w == 0 || h == 0 || w > MAX_ANIM_DIM || h > MAX_ANIM_DIM || w.checked_mul(h).is_none_or(|px| px > MAX_ANIM_PIXELS) {
            return Err(format!("animation picture dimensions {w}x{h} are out of range"));
        }
        let kind = match stream.codec.as_str() {
            "qtrle" => match stream.bits_per_sample {
                16 | 24 | 32 => Kind::Qtrle(stream.bits_per_sample),
                other => return Err(format!("QuickTime Animation at {other} bits per pixel is not supported")),
            },
            _ => {
                if stream.bits_per_sample == 8 {
                    return Err("8-bit Microsoft Video 1 (palette) is not supported".into());
                }
                if w % 4 != 0 || h % 4 != 0 {
                    return Err(format!("Microsoft Video 1 pictures must be a multiple of 4 in size, got {w}x{h}"));
                }
                Kind::Msvc
            }
        };
        let mut d = Self { kind, w, h, canvas: Vec::new() };
        d.reset();
        Ok(d)
    }

    pub(crate) fn reset(&mut self) {
        let alpha = if self.kind == Kind::Qtrle(32) { 0 } else { 255 };
        self.canvas = [0, 0, 0, alpha].repeat(self.w * self.h);
    }

    pub(crate) fn decode(&mut self, data: &[u8], pts: Option<i64>, sar: (i32, i32)) -> Result<RawVideoFrame, String> {
        match self.kind {
            Kind::Qtrle(bits) => self.decode_qtrle(bits, data)?,
            Kind::Msvc => self.decode_msvc(data)?,
        }
        let mut frame = RawVideoFrame::new(Pixel::RGBA, self.w as u32, self.h as u32);
        let stride = frame.stride(0);
        let dst = frame.data_mut(0);
        for row in 0..self.h {
            dst[row * stride..row * stride + self.w * 4].copy_from_slice(&self.canvas[row * self.w * 4..(row + 1) * self.w * 4]);
        }
        frame.set_pts(pts);
        frame.set_aspect_ratio(sar);
        Ok(frame)
    }

    fn decode_qtrle(&mut self, bits: u16, d: &[u8]) -> Result<(), String> {
        // Too small to change anything: the picture stays.
        if d.len() < 8 {
            return Ok(());
        }
        let header = u16::from_be_bytes([d[4], d[5]]);
        let mut p = 6usize;
        let (start_line, lines) = if header & 0x0008 != 0 {
            if d.len() < 14 {
                return Ok(());
            }
            let s = usize::from(u16::from_be_bytes([d[6], d[7]]));
            let l = usize::from(u16::from_be_bytes([d[10], d[11]]));
            p = 14;
            if l > self.h.saturating_sub(s) {
                return Ok(());
            }
            (s, l)
        } else {
            (0, self.h)
        };
        let bytes_px = usize::from(bits / 8);
        let err = || "truncated QuickTime Animation packet".to_owned();
        for row in (start_line..).take(lines) {
            let skip = *d.get(p).ok_or_else(err)?;
            p += 1;
            // Position in pixels; the first byte counts from 1.
            let mut x = i64::from(skip) - 1;
            loop {
                let code = *d.get(p).ok_or_else(err)? as i8;
                p += 1;
                if code == -1 {
                    break;
                }
                if code == 0 {
                    x += i64::from(*d.get(p).ok_or_else(err)?) - 1;
                    p += 1;
                } else if code < 0 {
                    let n = usize::from(code.unsigned_abs());
                    let px = d.get(p..p + bytes_px).ok_or_else(err)?;
                    p += bytes_px;
                    let rgba = qtrle_pixel(bits, px);
                    for _ in 0..n {
                        self.put(row, x, rgba);
                        x += 1;
                    }
                } else {
                    for _ in 0..code {
                        let px = d.get(p..p + bytes_px).ok_or_else(err)?;
                        p += bytes_px;
                        self.put(row, x, qtrle_pixel(bits, px));
                        x += 1;
                    }
                }
            }
        }
        Ok(())
    }

    /// Writes one pixel; positions outside the picture are dropped (a damaged packet must not write elsewhere).
    fn put(&mut self, row: usize, x: i64, rgba: [u8; 4]) {
        if row < self.h && x >= 0 && (x as usize) < self.w {
            let o = (row * self.w + x as usize) * 4;
            self.canvas[o..o + 4].copy_from_slice(&rgba);
        }
    }

    fn decode_msvc(&mut self, d: &[u8]) -> Result<(), String> {
        let err = || "truncated Microsoft Video 1 packet".to_owned();
        let (bw, bh) = (self.w / 4, self.h / 4);
        let mut total = bw * bh;
        let mut p = 0usize;
        let mut skip = 0usize;
        let rd = |p: &mut usize| -> Result<u16, String> {
            let v = d.get(*p..*p + 2).ok_or_else(err)?;
            *p += 2;
            Ok(u16::from_le_bytes([v[0], v[1]]))
        };
        // The stream starts at the bottom block row: the bitmap is stored upside down.
        for block_y in (0..bh).rev() {
            for block_x in 0..bw {
                if skip > 0 {
                    skip -= 1;
                    total -= 1;
                    continue;
                }
                let ab = d.get(p..p + 2).ok_or_else(err)?;
                let (byte_a, byte_b) = (ab[0], ab[1]);
                p += 2;
                if byte_a == 0 && byte_b == 0 && total == 0 {
                    return Ok(());
                }
                let mut pixels = [None::<u16>; 16];
                if byte_b & 0xFC == 0x84 {
                    // Skip: this block and the next `skip` ones keep what they had.
                    skip = (usize::from(byte_b - 0x84) << 8) + usize::from(byte_a);
                    skip = skip.saturating_sub(1);
                    total -= 1;
                    continue;
                } else if byte_b < 0x80 {
                    let mut flags = (u32::from(byte_b) << 8) | u32::from(byte_a);
                    let mut colors = [0u16; 8];
                    colors[0] = rd(&mut p)?;
                    colors[1] = rd(&mut p)?;
                    let eight = colors[0] & 0x8000 != 0;
                    if eight {
                        for c in colors.iter_mut().skip(2) {
                            *c = rd(&mut p)?;
                        }
                    }
                    for py in 0..4 {
                        for px in 0..4 {
                            let bit = (flags & 1) ^ 1;
                            flags >>= 1;
                            let idx = if eight { ((py & 2) << 1) + (px & 2) + bit as usize } else { bit as usize };
                            pixels[py * 4 + px] = Some(colors[idx]);
                        }
                    }
                } else {
                    let c = (u16::from(byte_b) << 8) | u16::from(byte_a);
                    pixels = [Some(c); 16];
                }
                for (i, c) in pixels.iter().enumerate() {
                    if let Some(c) = c {
                        // The pixels of a block are listed from its bottom row up.
                        let (px, py) = (i % 4, i / 4);
                        let y = block_y * 4 + 3 - py;
                        let (r, g, b) = (ex5((c >> 10) & 31), ex5((c >> 5) & 31), ex5(c & 31));
                        let o = (y * self.w + block_x * 4 + px) * 4;
                        self.canvas[o..o + 4].copy_from_slice(&[r, g, b, 255]);
                    }
                }
                total -= 1;
            }
        }
        Ok(())
    }
}

/// One QuickTime Animation pixel: RGB 5-5-5 (big-endian), RGB, or ARGB.
fn qtrle_pixel(bits: u16, px: &[u8]) -> [u8; 4] {
    match bits {
        16 => {
            let v = u16::from_be_bytes([px[0], px[1]]);
            [ex5((v >> 10) & 31), ex5((v >> 5) & 31), ex5(v & 31), 255]
        }
        24 => [px[0], px[1], px[2], 255],
        _ => [px[1], px[2], px[3], px[0]],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(codec: &str, w: u32, h: u32, bits: u16) -> StreamDesc {
        StreamDesc { codec: codec.into(), width: w, height: h, bits_per_sample: bits, ..Default::default() }
    }

    #[test]
    fn qtrle_24_runs_copies_skips_and_delta_frames() {
        let mut d = AnimDecoder::open(&stream("qtrle", 4, 2, 24)).expect("open");
        // Whole picture. Line 0: skip byte 1, run of 4 red; line 1: skip 1, copy 2 pixels, run of 2 blue.
        let mut pkt = vec![0, 0, 0, 0, 0, 0];
        pkt.extend([1, 0xFC, 255, 0, 0, 0xFF]);
        pkt.extend([1, 2, 1, 2, 3, 4, 5, 6, 0xFE, 0, 0, 255, 0xFF]);
        let f = d.decode(&pkt, Some(0), (1, 1)).expect("frame 0");
        assert_eq!(&f.data(0)[..4], &[255, 0, 0, 255]);
        let s = f.stride(0);
        assert_eq!(&f.data(0)[s..s + 4], &[1, 2, 3, 255]);
        assert_eq!(&f.data(0)[s + 12..s + 16], &[0, 0, 255, 255]);
        // A delta frame touching line 1 only (header bit 3: start line 1, one line); pixel 2 gets (9, 9, 9).
        let pkt = [0, 0, 0, 0, 0, 8, 0, 1, 0, 0, 0, 1, 0, 0, 3, 1, 9, 9, 9, 0xFF];
        let f = d.decode(&pkt, Some(1), (1, 1)).expect("frame 1");
        assert_eq!(&f.data(0)[..4], &[255, 0, 0, 255], "line 0 is kept");
        assert_eq!(&f.data(0)[s + 8..s + 12], &[9, 9, 9, 255]);
        // A packet too small to change anything repeats the picture.
        let f = d.decode(&[0, 0, 0, 4], Some(2), (1, 1)).expect("frame 2");
        assert_eq!(&f.data(0)[s + 8..s + 12], &[9, 9, 9, 255]);
        assert!(d.decode(&[0, 0, 0, 0, 0, 0, 1, 5], None, (1, 1)).is_err());
    }

    #[test]
    fn msvc_one_color_and_two_color_blocks_are_drawn_upside_down() {
        let mut d = AnimDecoder::open(&stream("msvc", 8, 4, 16)).expect("open");
        // Two blocks on one block row. Block 0: one colour 0xFC00 (high bit set: 1-colour code); block 1: two
        // colours, flags 0x0001 (pixel 0 uses colour index (1 ^ 1) = 0, the others colour 1).
        let mut pkt = vec![0x00, 0xFC];
        pkt.extend([0x01, 0x00, 0x1F, 0x00, 0xE0, 0x03]); // flags, colours 0x001F (blue) and 0x03E0 (green)
        pkt.extend([0, 0]); // end
        let f = d.decode(&pkt, None, (1, 1)).expect("frame");
        let s = f.stride(0);
        // 1-colour block: 0xFC00 = r 31 (bits 10..14) -> red.
        assert_eq!(&f.data(0)[..4], &[255, 0, 0, 255]);
        // Block 1: the first pixel of the stream is the bottom-left one of the block: blue; the rest green.
        let bottom = 3 * s + 16;
        assert_eq!(&f.data(0)[bottom..bottom + 4], &[0, 0, 255, 255]);
        assert_eq!(&f.data(0)[bottom + 4..bottom + 8], &[0, 255, 0, 255]);
    }

    #[test]
    fn msvc_skip_codes_keep_the_previous_blocks() {
        let mut d = AnimDecoder::open(&stream("msvc", 8, 4, 16)).expect("open");
        let first = [0x00u8, 0xFC, 0x00, 0xFC, 0, 0]; // both blocks red
        d.decode(&first, None, (1, 1)).expect("first");
        // Skip code: byte_b 0x84, byte_a 2 = skip both blocks.
        let f = d.decode(&[2, 0x84, 0, 0], None, (1, 1)).expect("second");
        assert_eq!(&f.data(0)[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn unsupported_variants_are_refused() {
        assert!(AnimDecoder::open(&stream("qtrle", 4, 4, 8)).is_err());
        assert!(AnimDecoder::open(&stream("msvc", 4, 4, 8)).is_err());
        assert!(AnimDecoder::open(&stream("msvc", 6, 4, 16)).is_err());
        assert!(AnimDecoder::open(&stream("qtrle", 0, 4, 24)).is_err());
        assert!(AnimDecoder::open(&stream("qtrle", 65_535, 65_535, 24)).is_err());
        assert!(AnimDecoder::open(&stream("msvc", 16_384, 16_384, 16)).is_err());
    }
}
