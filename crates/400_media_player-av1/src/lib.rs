//! A safe AV1 decoder on top of [rav1d](https://github.com/memorysafety/rav1d) (BSD-2-Clause), the Rust port
//! of dav1d.
//!
//! rav1d's public interface is dav1d's C API, so calling it takes `unsafe`. That is confined to this crate
//! (the engine forbids `unsafe` code); every call below states what it relies on.
//!
//! Input is AV1 in the "low overhead" form used by MP4 and Matroska: a temporal unit of OBUs per packet,
//! after the sequence header found in the codec configuration (`av1C`). Output is planar YUV in display order.
//!
//! The assembly kernels are not compiled in (`default-features = false`): the decoder is pure Rust, which is
//! slower than dav1d with SIMD but needs no C toolchain and no platform-specific code.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ptr::NonNull;

use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_flush, dav1d_get_picture, dav1d_open, dav1d_picture_unref, dav1d_send_data};

/// Chroma subsampling of a decoded picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Luma only: the chroma planes of a [`Picture`] hold the neutral value.
    I400,
    I420,
    I422,
    I444,
}

/// Colour description of the sequence (ITU-T H.273 code points).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Color {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub full_range: bool,
}

/// One decoded picture. Samples are bytes for 8-bit streams and little-endian 16-bit words otherwise; the
/// planes are tightly packed (`stride = width of the plane × bytes per sample`).
#[derive(Clone, Debug)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub layout: Layout,
    /// Y, U, V. For [`Layout::I400`] the chroma planes are those of 4:2:0, filled with the mid value.
    pub planes: [Vec<u8>; 3],
    pub pts: Option<i64>,
    pub color: Color,
}

impl Picture {
    /// Bytes per sample.
    pub fn bytes_per_sample(&self) -> usize {
        if self.bit_depth > 8 { 2 } else { 1 }
    }

    /// Width and height of the chroma planes.
    pub fn chroma_size(&self) -> (u32, u32) {
        let (w, h) = (self.width, self.height);
        match self.layout {
            Layout::I400 | Layout::I420 => (w.div_ceil(2), h.div_ceil(2)),
            Layout::I422 => (w.div_ceil(2), h),
            Layout::I444 => (w, h),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AV1: {}", self.0)
    }
}

impl std::error::Error for Error {}

/// `dav1d` results are `0` or a negated `errno`.
fn is_again(code: i32) -> bool {
    code == -libc::EAGAIN
}

/// An AV1 decoder.
pub struct Decoder {
    /// `Some` from `new` until `drop`.
    context: Option<Dav1dContext>,
    ready: VecDeque<Picture>,
}

// SAFETY: a dav1d context may be used from any one thread at a time (its internal threads are its own);
// every method of `Decoder` takes `&mut self`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// `threads == 0`: one per logical processor.
    pub fn new(threads: u32) -> Result<Self, Error> {
        let mut settings = std::mem::MaybeUninit::<Dav1dSettings>::uninit();
        // SAFETY: `settings` is valid for writes and `dav1d_default_settings` initialises all of it.
        let mut settings = unsafe {
            dav1d_default_settings(NonNull::new_unchecked(settings.as_mut_ptr()));
            settings.assume_init()
        };
        settings.n_threads = i32::try_from(threads.min(256)).unwrap_or(0);
        settings.apply_grain = 1;
        // Only the highest spatial layer of the operating point is shown.
        settings.all_layers = 0;
        let mut context: Option<Dav1dContext> = None;
        // SAFETY: both pointers are valid for the duration of the call and `settings` is initialised.
        let code = unsafe { dav1d_open(NonNull::new(&mut context), NonNull::new(&mut settings)) };
        match (code.0, context) {
            (0, Some(context)) => Ok(Self { context: Some(context), ready: VecDeque::new() }),
            (code, _) => Err(Error(format!("the decoder could not be created (code {code})"))),
        }
    }

    fn ctx(&self) -> Dav1dContext {
        self.context.expect("the context lives as long as the decoder")
    }

    /// Gives the decoder one temporal unit (or the configuration OBUs). Pictures that become available are
    /// kept for [`Decoder::receive`].
    pub fn send(&mut self, data: &[u8], pts: Option<i64>) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }
        let mut packet = Dav1dData::default();
        // SAFETY: `packet` is valid for writes; on success it owns a buffer of `data.len()` bytes that we fill
        // before handing it over.
        let buffer = unsafe { dav1d_data_create(NonNull::new(&mut packet), data.len()) };
        if buffer.is_null() {
            return Err(Error("out of memory".into()));
        }
        // SAFETY: `buffer` points to `data.len()` writable bytes that do not overlap `data`.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), buffer, data.len()) };
        packet.m.timestamp = pts.unwrap_or(i64::MIN);
        let mut failure = None;
        let mut stalled = 0;
        while packet.sz > 0 {
            // SAFETY: the context is open; `packet` is valid for reads and writes. The decoder consumes what
            // it takes and updates `packet.sz`.
            let code = unsafe { dav1d_send_data(Some(self.ctx()), NonNull::new(&mut packet)) }.0;
            if code < 0 && !is_again(code) {
                failure = Some(Error(format!("bad data (code {code})")));
                break;
            }
            let before = self.ready.len();
            if let Some(e) = self.collect() {
                failure = Some(e);
                break;
            }
            // No data taken and no picture out: do not spin.
            if is_again(code) && self.ready.len() == before {
                stalled += 1;
                if stalled > 4 {
                    failure = Some(Error("the decoder does not make progress".into()));
                    break;
                }
            } else {
                stalled = 0;
            }
        }
        // SAFETY: `packet` is valid; the call releases whatever the decoder did not consume.
        unsafe { dav1d_data_unref(NonNull::new(&mut packet)) };
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Takes every picture the decoder has ready.
    fn collect(&mut self) -> Option<Error> {
        loop {
            let mut picture = Dav1dPicture::default();
            // SAFETY: the context is open and `picture` is valid for writes.
            let code = unsafe { dav1d_get_picture(Some(self.ctx()), NonNull::new(&mut picture)) }.0;
            if code == 0 {
                let converted = copy_picture(&picture);
                // SAFETY: `picture` was filled by `dav1d_get_picture` and is released exactly once.
                unsafe { dav1d_picture_unref(NonNull::new(&mut picture)) };
                match converted {
                    Some(p) => self.ready.push_back(p),
                    None => return Some(Error("unsupported picture format".into())),
                }
            } else if is_again(code) {
                return None;
            } else {
                return Some(Error(format!("decoding failed (code {code})")));
            }
        }
    }

    /// Declares the end of the stream: pictures still held back for threading are released.
    pub fn finish(&mut self) {
        let _ = self.collect();
    }

    /// The next picture in display order.
    pub fn receive(&mut self) -> Option<Picture> {
        self.ready.pop_front()
    }

    /// Forgets everything in flight (after a seek). The next data must open with a sequence header.
    pub fn flush(&mut self) {
        self.ready.clear();
        // SAFETY: the context is open.
        unsafe { dav1d_flush(self.ctx()) };
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let mut context = self.context.take();
        // SAFETY: `context` came from `dav1d_open` and is closed once; `dav1d_close` clears it.
        unsafe { dav1d_close(NonNull::new(&mut context)) };
    }
}

/// Copies the planes of a picture into tightly packed buffers.
fn copy_picture(p: &Dav1dPicture) -> Option<Picture> {
    const MAX_AV1_DIM: u32 = 16_384;
    const MAX_AV1_PIXELS: u64 = 67_108_864;
    let (width, height) = (u32::try_from(p.p.w).ok()?, u32::try_from(p.p.h).ok()?);
    let bit_depth = u8::try_from(p.p.bpc).ok()?;
    if width == 0 || height == 0 || width > MAX_AV1_DIM || height > MAX_AV1_DIM || u64::from(width) * u64::from(height) > MAX_AV1_PIXELS || !matches!(bit_depth, 8 | 10 | 12) {
        return None;
    }
    let layout = match p.p.layout {
        0 => Layout::I400,
        1 => Layout::I420,
        2 => Layout::I422,
        3 => Layout::I444,
        _ => return None,
    };
    let bps = if bit_depth > 8 { 2usize } else { 1 };
    let mut out = Picture {
        width,
        height,
        bit_depth,
        layout,
        planes: [Vec::new(), Vec::new(), Vec::new()],
        pts: (p.m.timestamp != i64::MIN).then_some(p.m.timestamp),
        color: Color::default(),
    };
    let (cw, ch) = out.chroma_size();
    let sizes = [(width as usize, height as usize), (cw as usize, ch as usize), (cw as usize, ch as usize)];
    for (i, &(w, h)) in sizes.iter().enumerate() {
        let stride_index = usize::from(i > 0);
        let row_bytes = w.checked_mul(bps)?;
        let total_bytes = row_bytes.checked_mul(h)?;
        if i > 0 && layout == Layout::I400 {
            // The neutral chroma value: the middle of the range.
            let mid = 1u16 << (bit_depth - 1);
            out.planes[i] = if bps == 1 { vec![mid as u8; total_bytes] } else { std::iter::repeat_n(mid.to_le_bytes(), w * h).flatten().collect() };
            continue;
        }
        let base = p.data[i]?.as_ptr().cast::<u8>().cast_const();
        let stride = p.stride[stride_index];
        if stride.unsigned_abs() < row_bytes {
            return None;
        }
        let mut plane = Vec::with_capacity(total_bytes);
        for row in 0..h {
            let offset = isize::try_from(row).ok()?.checked_mul(stride)?;
            // SAFETY: dav1d allocates every plane with `|stride| >= row_bytes` bytes per row for `h` rows,
            // `offset` is verified not to overflow `isize`, and the picture stays alive until it is
            // unreferenced by the caller.
            let line = unsafe { std::slice::from_raw_parts(base.offset(offset), row_bytes) };
            plane.extend_from_slice(line);
        }
        out.planes[i] = plane;
    }
    if let Some(seq) = p.seq_hdr {
        // SAFETY: `seq_hdr` points to the sequence header referenced by the picture, valid while it is.
        let seq = unsafe { seq.as_ref() };
        out.color = Color { primaries: seq.pri as u8, transfer: seq.trc as u8, matrix: seq.mtrx as u8, full_range: seq.color_range != 0 };
    }
    Some(out)
}
