//! Animated GIF: demuxer and canvas compositor.
//!
//! A GIF is a logical screen (the *canvas*) and a list of images that are drawn onto it one after the other.
//! Each image may cover only a part of the canvas, may leave some pixels transparent (the canvas shows
//! through), and says what happens to its area before the next image is drawn (kept, cleared, or restored to
//! what it was before). So a frame cannot be decoded on its own, and the stream is described as follows:
//!
//! * the **demuxer** walks the blocks without decompressing anything. A packet is the slice of the file from
//!   the graphic control extension of an image to the end of its data, so nothing is copied or kept in
//!   memory; the stream's extra data is the header (signature, screen descriptor, global palette);
//! * only the first packet is a key frame: whatever is shown depends on the images drawn before it, so a seek
//!   goes back to the start and replays the images (a few milliseconds each);
//! * the **decoder** rebuilds a one-image GIF from the extra data and the packet, decodes it with the `gif`
//!   crate and composites it onto its canvas, honouring the disposal method of the previous image.
//!
//! Timing follows FFmpeg (and so VLC): the delay is in centiseconds, and a delay of 0 is read as 10. (Browsers
//! also read 1 as 10; FFmpeg 6 keeps 1, and a player that must agree with it does too.)

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, StreamDesc};
use crate::error::{EngineError, Result};
use crate::frame::{Pixel, RawVideoFrame};
use crate::util::Window;

/// A delay under this many centiseconds is read as `DEFAULT_DELAY` (FFmpeg's `default_delay`): only 0.
const MIN_DELAY: u32 = 1;
const DEFAULT_DELAY: u32 = 10;
const MAX_GIF_DIM: u32 = 8_192;
const MAX_GIF_PIXELS: u64 = 32_000_000;

pub(crate) fn detect(probe: &[u8]) -> bool {
    probe.starts_with(b"GIF87a") || probe.starts_with(b"GIF89a")
}

/// Skips the data sub-blocks that start at `pos`; returns the position after their terminator.
fn skip_sub_blocks(win: &mut Window, mut pos: u64, len: u64) -> Option<u64> {
    loop {
        let n = *win.get(pos, 1).first()?;
        pos += 1;
        if n == 0 {
            return Some(pos);
        }
        pos += u64::from(n);
        if pos > len {
            return None;
        }
    }
}

struct Layout {
    /// Signature + screen descriptor + global palette.
    preamble: Vec<u8>,
    width: u32,
    height: u32,
    /// (packet start, packet end, delay in centiseconds)
    images: Vec<(u64, u64, u32)>,
}

fn walk(reader: &MediaReader) -> Option<Layout> {
    let len = reader.len();
    let mut win = Window::new(reader);
    let head = win.get(0, 13).to_vec();
    if head.len() < 13 || !detect(&head) {
        return None;
    }
    let width = u32::from(u16::from_le_bytes([head[6], head[7]]));
    let height = u32::from(u16::from_le_bytes([head[8], head[9]]));
    let mut pos = 13u64;
    if head[10] & 0x80 != 0 {
        pos += 3 << ((head[10] & 7) + 1);
    }
    let preamble = win.get(0, pos as usize).to_vec();
    if preamble.len() as u64 != pos {
        return None;
    }

    let mut images = Vec::new();
    let mut gce_at: Option<u64> = None;
    let mut delay = 0u32;
    while pos < len {
        match win.get(pos, 1).first().copied()? {
            0x21 => {
                let label = *win.get(pos + 1, 1).first()?;
                if label == 0xF9 {
                    let g = win.get(pos + 2, 6).to_vec();
                    if g.len() == 6 && g[0] == 4 {
                        delay = u32::from(u16::from_le_bytes([g[2], g[3]]));
                        gce_at = Some(pos);
                    }
                }
                pos = skip_sub_blocks(&mut win, pos + 2, len)?;
            }
            0x2C => {
                let start = gce_at.take().unwrap_or(pos);
                let d = win.get(pos, 10).to_vec();
                if d.len() < 10 {
                    break;
                }
                let mut p = pos + 10;
                if d[9] & 0x80 != 0 {
                    p += 3 << ((d[9] & 7) + 1);
                }
                p += 1; // LZW minimum code size
                let Some(end) = skip_sub_blocks(&mut win, p, len) else { break }; // cut in the middle of an image
                images.push((start, end, delay));
                delay = 0;
                pos = end;
            }
            0x3B => break,
            // Not a block: the file is damaged from here on. What came before is kept.
            _ => break,
        }
    }
    Some(Layout { preamble, width, height, images })
}

pub(crate) fn parse(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let layout = walk(&reader).ok_or_else(|| EngineError::Open { input: src.to_owned(), reason: "not a GIF file".into() })?;
    if layout.images.is_empty() {
        return Err(EngineError::Open { input: src.to_owned(), reason: "GIF file without any image".into() });
    }
    if layout.images.len() == 1 {
        // A still picture: shown like any other image.
        return crate::container::parse_image_media(reader, src);
    }
    let (mut width, mut height) = (layout.width, layout.height);
    if width == 0 || height == 0 {
        // A canvas of 0x0 is legal in the file; the images then say how large the picture is.
        let mut win = Window::new(&reader);
        for &(start, _, _) in &layout.images {
            let mut p = start;
            if win.get(p, 1).first() == Some(&0x21) {
                p += 8;
            }
            let d = win.get(p, 10).to_vec();
            if d.len() == 10 && d[0] == 0x2C {
                width = width.max(u32::from(u16::from_le_bytes([d[1], d[2]])) + u32::from(u16::from_le_bytes([d[5], d[6]])));
                height = height.max(u32::from(u16::from_le_bytes([d[3], d[4]])) + u32::from(u16::from_le_bytes([d[7], d[8]])));
            }
        }
    }

    if width == 0 || height == 0 || width > MAX_GIF_DIM || height > MAX_GIF_DIM || u64::from(width) * u64::from(height) > MAX_GIF_PIXELS {
        return Err(EngineError::Open { input: src.to_owned(), reason: format!("invalid or oversized GIF canvas ({width}×{height})") });
    }

    let mut entries = Vec::with_capacity(layout.images.len());
    let mut t = 0i64;
    let mut delays = Vec::with_capacity(layout.images.len());
    for (i, &(start, end, delay)) in layout.images.iter().enumerate() {
        let d = if delay < MIN_DELAY { DEFAULT_DELAY } else { delay };
        delays.push(d);
        entries.push(PacketEntry::slice(0, Some(t), Some(t), i64::from(d), i == 0, start, (end - start).min(u64::from(u32::MAX)) as u32));
        t += i64::from(d);
    }
    delays.sort_unstable();
    let typical = delays[delays.len() / 2].max(1);
    let stream = StreamDesc {
        index: 0,
        kind: MediaKind::Video,
        codec: "gif".into(),
        time_base: (1, 100),
        width,
        height,
        fps: Some((100, typical)),
        pix_fmt: Pixel::RGBA,
        bit_depth: 8,
        extra_data: layout.preamble,
        ..Default::default()
    };
    let len = reader.len();
    Ok(ContainerInput {
        format_name: "gif".into(),
        duration: Some(t as f64 / 100.0),
        start_time: 0.0,
        bit_rate: None,
        size_bytes: Some(len),
        seekable: true,
        metadata: Vec::new(),
        chapters: Vec::new(),
        streams: vec![stream],
        cover_art_bytes: None,
        program_stream_seek: false,
        reader,
        entries,
        cursor: 0,
        mkv_state: None,
    })
}

// -------------------------------------------------------------------------------------------------
// Decoder
// -------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Dispose {
    Keep,
    Background,
    Previous,
}

/// What must happen to the canvas before the next image is drawn.
struct Pending {
    dispose: Dispose,
    rect: (usize, usize, usize, usize), // left, top, width, height
    /// What "restore to background" paints (see `GifDecoder::background_for`).
    background: [u8; 4],
}

/// The colour of a canvas that nothing was drawn on, as FFmpeg (and so VLC) shows it: transparent white.
const TRANSPARENT: [u8; 4] = [255, 255, 255, 0];

pub(crate) struct GifDecoder {
    preamble: Vec<u8>,
    /// The opaque colour of the background index of the global palette, if there is a global palette.
    background: Option<[u8; 4]>,
    started: bool,
    width: usize,
    height: usize,
    canvas: Vec<u8>,
    /// The canvas as it was before the last image was drawn, kept only when that image asks for it.
    saved: Option<Vec<u8>>,
    pending: Option<Pending>,
}

impl GifDecoder {
    pub(crate) fn new(stream: &StreamDesc) -> Self {
        let (w, h) = if stream.width > 0
            && stream.height > 0
            && stream.width <= MAX_GIF_DIM
            && stream.height <= MAX_GIF_DIM
            && u64::from(stream.width) * u64::from(stream.height) <= MAX_GIF_PIXELS
        {
            (stream.width as usize, stream.height as usize)
        } else {
            (0, 0)
        };
        let p = &stream.extra_data;
        let background = (p.len() >= 13 && p[10] & 0x80 != 0)
            .then(|| {
                let at = 13 + 3 * usize::from(p[11]);
                p.get(at..at + 3).map(|c| [c[0], c[1], c[2], 255])
            })
            .flatten();
        let canvas_len = w.checked_mul(h).and_then(|n| n.checked_mul(4)).unwrap_or(0);
        Self { preamble: p.clone(), background, started: false, width: w, height: h, canvas: vec![0; canvas_len], saved: None, pending: None }
    }

    /// Back to an empty canvas: the next packet must be the first image.
    pub(crate) fn reset(&mut self) {
        self.started = false;
        self.saved = None;
        self.pending = None;
    }

    /// What "the background" is for an image: its transparent colour when it has one, otherwise the
    /// background colour of the global palette (transparent white when there is no global palette). This is
    /// how FFmpeg reads it; browsers always take transparent, which only differs for opaque images.
    fn background_for(&self, has_transparency: bool) -> [u8; 4] {
        if has_transparency { TRANSPARENT } else { self.background.unwrap_or(TRANSPARENT) }
    }

    /// Draws one image (a packet) and returns the canvas as it shows afterwards.
    pub(crate) fn decode(&mut self, packet: &[u8], pts: Option<i64>, sar: (i32, i32)) -> std::result::Result<RawVideoFrame, String> {
        if self.width == 0 || self.height == 0 {
            return Err("GIF canvas dimensions are invalid or oversized".into());
        }
        let mut file = Vec::with_capacity(self.preamble.len() + packet.len() + 1);
        file.extend_from_slice(&self.preamble);
        file.extend_from_slice(packet);
        file.push(0x3B);
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let mut dec = opts.read_info(std::io::Cursor::new(file)).map_err(|e| e.to_string())?;
        let frame = dec.read_next_frame().map_err(|e| e.to_string())?.ok_or("the packet holds no image")?;

        // 0. the first image starts from an empty canvas
        if !self.started {
            self.started = true;
            let color = self.background_for(frame.transparent.is_some());
            for px in self.canvas.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&color);
            }
        }

        // 1. what the previous image asked for
        if let Some(p) = self.pending.take() {
            match p.dispose {
                Dispose::Background => self.fill_rect(p.rect, p.background),
                Dispose::Previous => {
                    if let Some(saved) = self.saved.take() {
                        self.canvas = saved;
                    }
                }
                Dispose::Keep => {}
            }
        }
        self.saved = None;

        // 2. this image
        let dispose = match frame.dispose {
            gif::DisposalMethod::Background => Dispose::Background,
            gif::DisposalMethod::Previous => Dispose::Previous,
            _ => Dispose::Keep,
        };
        if dispose == Dispose::Previous {
            self.saved = Some(self.canvas.clone());
        }
        let (left, top) = (usize::from(frame.left), usize::from(frame.top));
        let (fw, fh) = (usize::from(frame.width), usize::from(frame.height));
        let expected = fw.checked_mul(fh).and_then(|n| n.checked_mul(4)).ok_or("GIF image dimensions overflow")?;
        if frame.buffer.len() < expected {
            return Err("the image data is shorter than the image".into());
        }
        for row in 0..fh {
            let y = top.saturating_add(row);
            if y >= self.height {
                break;
            }
            let w = fw.min(self.width.saturating_sub(left));
            for col in 0..w {
                let px = &frame.buffer[(row * fw + col) * 4..][..4];
                if px[3] != 0 {
                    let at = (y * self.width + left + col) * 4;
                    self.canvas[at..at + 4].copy_from_slice(px);
                }
            }
        }
        self.pending = Some(Pending { dispose, rect: (left, top, fw, fh), background: self.background_for(frame.transparent.is_some()) });

        let mut out = RawVideoFrame::new(Pixel::RGBA, self.width as u32, self.height as u32);
        out.set_pts(pts);
        out.set_aspect_ratio(sar);
        out.data_mut(0).copy_from_slice(&self.canvas);
        Ok(out)
    }

    fn fill_rect(&mut self, (left, top, w, h): (usize, usize, usize, usize), color: [u8; 4]) {
        for y in top..top.saturating_add(h).min(self.height) {
            for x in left..left.saturating_add(w).min(self.width) {
                let at = (y * self.width + x) * 4;
                self.canvas[at..at + 4].copy_from_slice(&color);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2-image GIF made by the `gif` encoder: a 4x2 canvas with a global palette (black, red, blue, white);
    /// image 1 fills it with red (delay 0), image 2 is 2x1 at (1,1) whose first pixel is transparent and
    /// whose second is blue (delay 5, area cleared afterwards).
    fn tiny() -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = gif::Encoder::new(&mut out, 4, 2, &[0, 0, 0, 255, 0, 0, 0, 0, 255, 255, 255, 255]).unwrap();
            let f1 = gif::Frame { width: 4, height: 2, buffer: std::borrow::Cow::Owned(vec![1; 8]), delay: 0, ..Default::default() };
            enc.write_frame(&f1).unwrap();
            let f2 = gif::Frame {
                left: 1,
                top: 1,
                width: 2,
                height: 1,
                buffer: std::borrow::Cow::Owned(vec![0, 2]),
                transparent: Some(0),
                delay: 5,
                dispose: gif::DisposalMethod::Background,
                ..Default::default()
            };
            enc.write_frame(&f2).unwrap();
        }
        out
    }

    #[test]
    fn blocks_are_walked_without_decoding() {
        let layout = walk(&MediaReader::from_vec(tiny())).unwrap();
        assert_eq!((layout.width, layout.height, layout.images.len()), (4, 2, 2));
        assert_eq!(layout.images[0].2, 0);
        assert_eq!(layout.images[1].2, 5);
        assert_eq!(layout.preamble.len(), 13 + 12);
    }

    #[test]
    fn delays_follow_ffmpeg_and_only_the_first_image_is_a_key_frame() {
        let c = parse(MediaReader::from_vec(tiny()), "x").unwrap();
        assert_eq!(c.streams[0].codec, "gif");
        assert_eq!(c.entries.iter().map(|e| e.duration).collect::<Vec<_>>(), vec![10, 5]);
        assert_eq!(c.entries.iter().map(|e| e.pts.unwrap()).collect::<Vec<_>>(), vec![0, 10]);
        assert_eq!(c.entries.iter().map(|e| e.is_key).collect::<Vec<_>>(), vec![true, false]);
        assert_eq!(c.duration, Some(0.15));
    }

    #[test]
    fn images_are_composited_on_the_canvas() {
        let g = tiny();
        let c = parse(MediaReader::from_vec(g.clone()), "x").unwrap();
        let mut dec = GifDecoder::new(&c.streams[0]);
        let layout = walk(&MediaReader::from_vec(g.clone())).unwrap();
        let slice = |i: usize| g[layout.images[i].0 as usize..layout.images[i].1 as usize].to_vec();
        let (red, blue, hole) = ([255, 0, 0, 255], [0, 0, 255, 255], [255, 255, 255, 0]);
        let px = |f: &RawVideoFrame, x: usize, y: usize| f.data(0)[(y * 4 + x) * 4..][..4].to_vec();
        let f1 = dec.decode(&slice(0), Some(0), (1, 1)).unwrap();
        assert!(f1.data(0).chunks(4).all(|p| p == red));
        // Image 2: its transparent pixel lets the red canvas show, its second pixel is blue.
        let f2 = dec.decode(&slice(1), Some(10), (1, 1)).unwrap();
        assert_eq!((px(&f2, 1, 1), px(&f2, 2, 1), px(&f2, 0, 0)), (red.to_vec(), blue.to_vec(), red.to_vec()));
        // Image 2 asked for its area to be cleared: drawn again, it starts from a hole.
        let f3 = dec.decode(&slice(1), Some(15), (1, 1)).unwrap();
        assert_eq!((px(&f3, 1, 1), px(&f3, 2, 1), px(&f3, 0, 0)), (hole.to_vec(), blue.to_vec(), red.to_vec()));
        // Back to the start: the next image draws on an empty canvas again, and nothing of the old one remains.
        dec.reset();
        let again = dec.decode(&slice(1), Some(0), (1, 1)).unwrap();
        assert_eq!((px(&again, 1, 1), px(&again, 2, 1), px(&again, 0, 0)), (hole.to_vec(), blue.to_vec(), [255, 255, 255, 0].to_vec()));
    }

    #[test]
    fn a_single_image_is_a_still_picture() {
        let layout = walk(&MediaReader::from_vec(tiny())).unwrap();
        assert_eq!(layout.images.len(), 2);
        let mut one = tiny();
        // cut the second image: header + image 1 + trailer
        let end = layout.images[0].1 as usize;
        one.truncate(end);
        one.push(0x3B);
        let l = walk(&MediaReader::from_vec(one)).unwrap();
        assert_eq!(l.images.len(), 1);
    }

    #[test]
    fn a_cut_last_image_is_dropped() {
        let mut g = tiny();
        g.truncate(g.len() - 4);
        let l = walk(&MediaReader::from_vec(g)).unwrap();
        assert_eq!(l.images.len(), 1);
    }

    #[test]
    fn oversized_gif_canvas_is_rejected_without_oom() {
        let mut bomb = tiny();
        // Patch logical screen width and height to 65535×65535 (would require 17 GB RGBA canvas).
        bomb[6..8].copy_from_slice(&u16::MAX.to_le_bytes());
        bomb[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(parse(MediaReader::from_vec(bomb), "bomb.gif").is_err());

        // Direct GifDecoder construction with oversized dimensions must also fail cleanly.
        let mut st = StreamDesc { width: 65_535, height: 65_535, ..Default::default() };
        let mut dec = GifDecoder::new(&st);
        assert!(dec.decode(&[], Some(0), (1, 1)).is_err());
        st.width = 0;
        let mut dec0 = GifDecoder::new(&st);
        assert!(dec0.decode(&[], Some(0), (1, 1)).is_err());
    }
}
