//! Uncompressed video: planar, semi-planar and packed YUV announced by a FourCC (AVI, QuickTime, Matroska
//! `V_MS/VFW/FOURCC` and `V_UNCOMPRESSED`), and `BI_RGB` bitmaps.
//!
//! Every layout is converted without loss to a pixel format of the engine: packed 4:2:2 is split into planes,
//! `YV12`/`NV21` get their chroma planes in the usual order, and bitmaps (stored bottom-up and padded to 32-bit
//! rows) are turned upside down and their channels put in RGB order. A packet that is too short for its picture
//! is refused, never padded.

use crate::container::StreamDesc;
use crate::frame::{Pixel, RawVideoFrame};

/// How the samples of a picture are laid out in a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// Y plane, then the two 4:2:0 chroma planes (`v_first`: V before U, as in YV12).
    Planar420 {
        v_first: bool,
    },
    /// Y plane, then interleaved chroma (`v_first`: VU, as in NV21); handed out as planar 4:2:0.
    SemiPlanar420 {
        v_first: bool,
    },
    /// Packed 4:2:2 macropixels of four bytes: the positions of the first luma, U and V sample (the second luma
    /// sample is the remaining one).
    Packed422 {
        y0: usize,
        u: usize,
        v: usize,
    },
    Gray,
    /// `BI_RGB` bitmap of this many bits per pixel (15/16: RGB 5-5-5), BGR order.
    Bitmap {
        bits: u16,
    },
}

/// The layout of the raw video called `codec` (a lower-case FourCC, or `bi_rgb`), if it is one.
pub(crate) fn layout(codec: &str, bits_per_sample: u16) -> Option<Layout> {
    Some(match codec {
        "i420" | "iyuv" | "yuv420p" => Layout::Planar420 { v_first: false },
        "yv12" => Layout::Planar420 { v_first: true },
        "nv12" => Layout::SemiPlanar420 { v_first: false },
        "nv21" => Layout::SemiPlanar420 { v_first: true },
        "yuy2" | "yuyv" | "yuvs" | "yunv" | "v422" => Layout::Packed422 { y0: 0, u: 1, v: 3 },
        "uyvy" | "2vuy" | "uynv" | "hdyc" | "y422" | "uyvu" => Layout::Packed422 { y0: 1, u: 0, v: 2 },
        "yvyu" => Layout::Packed422 { y0: 0, u: 3, v: 1 },
        "y800" | "y8" | "grey" | "gray" => Layout::Gray,
        "bi_rgb" if matches!(bits_per_sample, 15 | 16 | 24 | 32) => Layout::Bitmap { bits: bits_per_sample },
        _ => return None,
    })
}

/// Bytes of one picture of `w`x`h` in this layout (without the padding of bitmaps' rows).
fn picture_len(l: Layout, w: usize, h: usize) -> Option<usize> {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    match l {
        Layout::Planar420 { .. } | Layout::SemiPlanar420 { .. } => w.checked_mul(h)?.checked_add(cw.checked_mul(ch)?.checked_mul(2)?),
        Layout::Packed422 { .. } => w.checked_add(1).map(|v| v & !1)?.checked_mul(2)?.checked_mul(h),
        Layout::Gray => w.checked_mul(h),
        Layout::Bitmap { bits } => bitmap_stride(w, bits)?.checked_mul(h),
    }
}

/// Bytes of one bitmap row: padded to 32 bits.
fn bitmap_stride(w: usize, bits: u16) -> Option<usize> {
    let bpp = usize::from(bits.div_ceil(8) * 8).max(8);
    w.checked_mul(bpp)?.checked_add(31).map(|v| (v / 32) * 4)
}

/// Decodes one picture. `bottom_up`: a bitmap whose first row is the lowest one.
pub(crate) fn decode(stream: &StreamDesc, data: &[u8], pts: Option<i64>) -> Option<RawVideoFrame> {
    const MAX_RAW_DIM: usize = 16_384;
    const MAX_RAW_PIXELS: usize = 134_217_728;
    let l = layout(&stream.codec, stream.bits_per_sample)?;
    let (w, h) = (stream.width as usize, stream.height as usize);
    if w == 0 || h == 0 || w > MAX_RAW_DIM || h > MAX_RAW_DIM || w.checked_mul(h).is_none_or(|px| px > MAX_RAW_PIXELS) {
        return None;
    }
    if data.len() < picture_len(l, w, h)? {
        return None;
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut frame;
    match l {
        Layout::Planar420 { v_first } => {
            frame = RawVideoFrame::new(Pixel::YUV420P, stream.width, stream.height);
            copy_plane(&mut frame, 0, &data[..w * h], w, h);
            let (a, b) = (&data[w * h..w * h + cw * ch], &data[w * h + cw * ch..w * h + 2 * cw * ch]);
            let (u, v) = if v_first { (b, a) } else { (a, b) };
            copy_plane(&mut frame, 1, u, cw, ch);
            copy_plane(&mut frame, 2, v, cw, ch);
        }
        Layout::SemiPlanar420 { v_first } => {
            frame = RawVideoFrame::new(Pixel::YUV420P, stream.width, stream.height);
            copy_plane(&mut frame, 0, &data[..w * h], w, h);
            let chroma = &data[w * h..w * h + 2 * cw * ch];
            let (first, second): (Vec<u8>, Vec<u8>) = chroma.as_chunks::<2>().0.iter().map(|p| (p[0], p[1])).unzip();
            let (u, v) = if v_first { (second, first) } else { (first, second) };
            copy_plane(&mut frame, 1, &u, cw, ch);
            copy_plane(&mut frame, 2, &v, cw, ch);
        }
        Layout::Packed422 { y0, u, v } => {
            frame = RawVideoFrame::new(Pixel::YUV422P, stream.width, stream.height);
            let row_bytes = 2 * cw * 2;
            let y1 = 6 - y0 - u - v; // the remaining position of {0, 1, 2, 3}
            let (ys, us, vs) = (frame.stride(0), frame.stride(1), frame.stride(2));
            for row in 0..h {
                let src = &data[row * row_bytes..(row + 1) * row_bytes];
                for (i, px) in src.as_chunks::<4>().0.iter().enumerate() {
                    let x = 2 * i;
                    frame.data_mut(0)[row * ys + x] = px[y0];
                    if x + 1 < w {
                        frame.data_mut(0)[row * ys + x + 1] = px[y1];
                    }
                    frame.data_mut(1)[row * us + i] = px[u];
                    frame.data_mut(2)[row * vs + i] = px[v];
                }
            }
        }
        Layout::Gray => {
            frame = RawVideoFrame::new(Pixel::GRAY8, stream.width, stream.height);
            copy_plane(&mut frame, 0, &data[..w * h], w, h);
        }
        Layout::Bitmap { bits } => {
            let stride = bitmap_stride(w, bits)?;
            let alpha = bits == 32;
            frame = RawVideoFrame::new(if alpha { Pixel::RGBA } else { Pixel::RGB24 }, stream.width, stream.height);
            let fs = frame.stride(0);
            let bpp_out = if alpha { 4 } else { 3 };
            for row in 0..h {
                let src_row = if stream.bottom_up { h - 1 - row } else { row };
                let src = &data[src_row * stride..];
                let dst = &mut frame.data_mut(0)[row * fs..row * fs + w * bpp_out];
                for x in 0..w {
                    let (r, g, b) = match bits {
                        24 | 32 => {
                            let o = x * usize::from(bits / 8);
                            (src[o + 2], src[o + 1], src[o])
                        }
                        _ => {
                            let v = u16::from_le_bytes([src[2 * x], src[2 * x + 1]]);
                            let ex = |c: u16| ((c << 3) | (c >> 2)) as u8;
                            (ex((v >> 10) & 31), ex((v >> 5) & 31), ex(v & 31))
                        }
                    };
                    let o = x * bpp_out;
                    dst[o] = r;
                    dst[o + 1] = g;
                    dst[o + 2] = b;
                    if alpha {
                        dst[o + 3] = 255;
                    }
                }
            }
        }
    }
    frame.set_pts(pts);
    frame.set_aspect_ratio(stream.sar);
    frame.set_interlaced(stream.interlaced, true);
    Some(frame)
}

fn copy_plane(frame: &mut RawVideoFrame, plane: usize, src: &[u8], w: usize, h: usize) {
    let stride = frame.stride(plane);
    let dst = frame.data_mut(plane);
    for row in 0..h {
        dst[row * stride..row * stride + w].copy_from_slice(&src[row * w..(row + 1) * w]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(codec: &str, w: u32, h: u32, bits: u16) -> StreamDesc {
        StreamDesc { codec: codec.into(), width: w, height: h, bits_per_sample: bits, ..Default::default() }
    }

    #[test]
    fn planar_420_in_both_chroma_orders() {
        let data: Vec<u8> = (0..4 * 2 + (2 * 2)).map(|i| i as u8).collect(); // 4x2: Y=8, U=2, V=2
        let f = decode(&stream("i420", 4, 2, 12), &data, Some(7)).expect("i420");
        assert_eq!((f.data(1)[0], f.data(2)[0]), (8, 10));
        let f = decode(&stream("yv12", 4, 2, 12), &data, None).expect("yv12");
        assert_eq!((f.data(1)[0], f.data(2)[0]), (10, 8));
    }

    #[test]
    fn semi_planar_420_is_split_into_planes() {
        // 2x2: Y=4, then one chroma pair.
        let data = [1u8, 2, 3, 4, 50, 60];
        let f = decode(&stream("nv12", 2, 2, 12), &data, None).expect("nv12");
        assert_eq!((f.data(1)[0], f.data(2)[0]), (50, 60));
        let f = decode(&stream("nv21", 2, 2, 12), &data, None).expect("nv21");
        assert_eq!((f.data(1)[0], f.data(2)[0]), (60, 50));
    }

    #[test]
    fn packed_422_orders() {
        // 2x1: one macropixel.
        let yuyv = [10u8, 20, 11, 30];
        let f = decode(&stream("yuy2", 2, 1, 16), &yuyv, None).expect("yuy2");
        assert_eq!((f.data(0)[0], f.data(0)[1], f.data(1)[0], f.data(2)[0]), (10, 11, 20, 30));
        let uyvy = [20u8, 10, 30, 11];
        let f = decode(&stream("uyvy", 2, 1, 16), &uyvy, None).expect("uyvy");
        assert_eq!((f.data(0)[0], f.data(0)[1], f.data(1)[0], f.data(2)[0]), (10, 11, 20, 30));
        let yvyu = [10u8, 30, 11, 20];
        let f = decode(&stream("yvyu", 2, 1, 16), &yvyu, None).expect("yvyu");
        assert_eq!((f.data(0)[0], f.data(0)[1], f.data(1)[0], f.data(2)[0]), (10, 11, 20, 30));
    }

    #[test]
    fn bitmaps_are_flipped_and_reordered() {
        // 1x2, 24 bits, rows padded to 4 bytes, bottom row first: BGR (1,2,3) then BGR (4,5,6).
        let data = [1u8, 2, 3, 0, 4, 5, 6, 0];
        let mut s = stream("bi_rgb", 1, 2, 24);
        s.bottom_up = true;
        let f = decode(&s, &data, None).expect("bitmap");
        assert_eq!(&f.data(0)[..3], &[6, 5, 4]); // top row = the second stored row
        let fs = f.stride(0);
        assert_eq!(&f.data(0)[fs..fs + 3], &[3, 2, 1]);
    }

    #[test]
    fn short_or_unknown_packets_are_refused() {
        assert!(decode(&stream("i420", 4, 2, 12), &[0; 11], None).is_none());
        assert!(decode(&stream("avc1", 4, 2, 12), &[0; 64], None).is_none());
        assert!(decode(&stream("i420", 65_535, 65_535, 12), &[0; 64], None).is_none());
        assert_eq!(layout("y800", 8), Some(Layout::Gray));
        assert_eq!(layout("bi_rgb", 8), None);
    }
}
