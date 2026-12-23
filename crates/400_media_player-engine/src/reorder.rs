//! Display order of the pictures of a video stream whose container only numbers its packets (AVI).
//!
//! MP4 and Matroska give every packet a presentation time, so a B-frame arrives with the time at which it is
//! shown. AVI stores the chunks in decoding order and nothing else: the n-th chunk is the n-th slot of the
//! stream, whatever picture it holds. A decoder returns pictures in display order and stamps each with the
//! time of the packet that carried it, so without display times a stream with B-frames is shown out of order.
//!
//! The order is read from the bitstream itself:
//!
//! * MPEG-4 part 2: `vop_time_increment` of every VOP (ISO/IEC 14496-2 §6.3.5), counted as a decoder counts it;
//! * H.264: picture order count of the first slice (ISO/IEC 14496-10 §8.2.1, `pic_order_cnt_type` 0; the other
//!   types do not reorder in practice and keep the decoding order);
//! * MPEG-1/2: `temporal_reference` inside each group of pictures.
//!
//! Pictures are grouped in *runs* that are shown one after the other (a GOP, a coded video sequence, a stretch
//! of continuous time). Inside a run the pictures keep the set of slots they had and take them again in
//! display order: the first picture to be shown gets the first slot. So the timeline is the container's own
//! (the first picture is shown at the start of the stream, a dropped frame leaves its gap), and only the order
//! comes from the bitstream. A run whose pictures cannot all be read, or whose order looks absurd (a picture
//! displaced by more than a decoder could ever delay it), keeps the decoding order.

use std::collections::HashMap;

/// Which bitstream syntax to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scheme {
    Mpeg4,
    H264,
    Mpeg2,
}

impl Scheme {
    pub(crate) fn for_codec(codec: &str) -> Option<Self> {
        match codec {
            "mpeg4" => Some(Self::Mpeg4),
            "h264" => Some(Self::H264),
            "mpeg1video" | "mpeg2video" => Some(Self::Mpeg2),
            _ => None,
        }
    }
}

/// Position of a picture in display order: `(run, order inside the run)`.
pub(crate) type Key = (u32, i64);

/// No picture is ever shown more than this many places away from where it is decoded (H.264 allows 16 frames
/// in the DPB; MPEG-2 and MPEG-4 need 2).
const MAX_DISPLACEMENT: usize = 32;

/// Reads the display position of consecutive pictures, in decoding order.
pub(crate) struct Tracker {
    scheme: Scheme,
    run: u32,
    mpeg4: Mpeg4,
    h264: H264,
    mpeg2: Mpeg2,
}

impl Tracker {
    pub(crate) fn new(scheme: Scheme) -> Self {
        Self { scheme, run: 0, mpeg4: Mpeg4::default(), h264: H264::default(), mpeg2: Mpeg2::default() }
    }

    /// Key of the next picture. `size` is the length of its chunk; `read(n)` returns up to `n` bytes from the
    /// start of the chunk. `None`: the picture could not be read.
    pub(crate) fn push(&mut self, size: usize, read: &mut dyn FnMut(usize) -> Vec<u8>) -> Option<Key> {
        match self.scheme {
            Scheme::Mpeg4 => {
                let head = read(512.min(size));
                self.mpeg4.key(&head, &mut self.run).map(|k| (self.run, k))
            }
            Scheme::Mpeg2 => {
                let head = read(512.min(size));
                self.mpeg2.key(&head, &mut self.run).map(|k| (self.run, k))
            }
            Scheme::H264 => {
                // Parameter sets and SEI may precede the first slice: read more only when that is needed.
                for want in [160usize, 4096, 32768] {
                    let want = want.min(size);
                    let head = read(want);
                    let complete = want >= size || head.len() < want;
                    match self.h264.key(&head, complete, &mut self.run) {
                        H264Result::Key(k) => return Some((self.run, k)),
                        H264Result::Unreadable => return None,
                        H264Result::NeedMore if complete => return None,
                        H264Result::NeedMore => {}
                    }
                }
                None
            }
        }
    }
}

/// New presentation time of every picture, given the decoding-order slots and the keys of [`Tracker`].
pub(crate) fn assign(slots: &[i64], keys: &[Option<Key>]) -> Vec<i64> {
    debug_assert_eq!(slots.len(), keys.len());
    let n = slots.len().min(keys.len());
    let mut out = slots.to_vec();
    // (first, end, every picture readable)
    let mut runs: Vec<(usize, usize, bool)> = Vec::new();
    let mut current: Option<u32> = None;
    for (i, k) in keys.iter().take(n).enumerate() {
        match k {
            Some((run, _)) => match runs.last_mut() {
                Some(last) if current == Some(*run) => last.1 = i + 1,
                _ => {
                    runs.push((i, i + 1, true));
                    current = Some(*run);
                }
            },
            None => match runs.last_mut() {
                Some(last) => {
                    last.1 = i + 1;
                    last.2 = false;
                }
                None => runs.push((i, i + 1, false)),
            },
        }
    }
    for (first, end, readable) in runs {
        if !readable {
            continue;
        }
        let mut order: Vec<usize> = (first..end).collect();
        order.sort_by_key(|&i| keys[i].map_or(0, |k| k.1));
        if order.iter().enumerate().any(|(rank, &i)| rank.abs_diff(i - first) > MAX_DISPLACEMENT) {
            continue;
        }
        for (rank, &i) in order.iter().enumerate() {
            out[i] = slots[first + rank];
        }
    }
    out
}

// ---- bit reading ----------------------------------------------------------------------------------------

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let b = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(b))
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit()?);
        }
        Some(v as u32)
    }

    /// Exp-Golomb, unsigned.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        let tail = u64::from(self.u(zeros)?);
        Some((((1u64 << zeros) - 1) + tail).min(u64::from(u32::MAX)) as u32)
    }

    /// Exp-Golomb, signed.
    fn se(&mut self) -> Option<i32> {
        let k = i64::from(self.ue()?);
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }
}

/// Start code positions (`00 00 01`) in `data`.
fn start_codes(data: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            out.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

// ---- MPEG-4 part 2 -------------------------------------------------------------------------------------

#[derive(Default)]
struct Mpeg4 {
    /// `vop_time_increment_resolution` and the number of bits of `vop_time_increment`.
    resolution: u32,
    increment_bits: u32,
    time_base: i64,
    last_time_base: i64,
    last_reference: i64,
}

impl Mpeg4 {
    fn key(&mut self, head: &[u8], run: &mut u32) -> Option<i64> {
        for at in start_codes(head) {
            let code = *head.get(at + 3)?;
            let body = &head[(at + 4).min(head.len())..];
            match code {
                0x20..=0x2F => self.object_layer(body),
                0xB6 => return self.vop(body, run),
                _ => {}
            }
        }
        None
    }

    /// `VideoObjectLayer()`: only the time base is wanted.
    fn object_layer(&mut self, body: &[u8]) {
        let mut b = Bits::new(body);
        let parsed = (|| {
            b.u(1)?; // random_accessible_vol
            b.u(8)?; // video_object_type_indication
            if b.u(1)? == 1 {
                b.u(4 + 3)?; // video_object_layer_verid, priority
            }
            if b.u(4)? == 15 {
                b.u(16)?; // extended pixel aspect ratio
            }
            if b.u(1)? == 1 {
                b.u(2)?; // chroma_format
                b.u(1)?; // low_delay
                if b.u(1)? == 1 {
                    b.u(15 + 1 + 15 + 1 + 15 + 1 + 3 + 11 + 1 + 15 + 1)?; // vbv_parameters (79 bits)
                }
            }
            let shape = b.u(2)?;
            if shape != 0 {
                return None; // only rectangular layers carry whole pictures
            }
            b.u(1)?; // marker
            let resolution = b.u(16)?;
            Some(resolution)
        })();
        if let Some(res) = parsed.filter(|r| *r > 0)
            && res != self.resolution
        {
            self.resolution = res;
            self.increment_bits = (32 - (res - 1).leading_zeros()).max(1);
        }
    }

    fn vop(&mut self, body: &[u8], run: &mut u32) -> Option<i64> {
        if self.resolution == 0 {
            return None;
        }
        let mut b = Bits::new(body);
        let kind = b.u(2)?; // 0 I, 1 P, 2 B, 3 S
        let mut seconds = 0i64;
        while b.u(1)? == 1 {
            seconds += 1;
            if seconds > 1 << 20 {
                return None;
            }
        }
        b.u(1)?; // marker
        let increment = i64::from(b.u(self.increment_bits)?);
        let res = i64::from(self.resolution);
        if kind == 2 {
            Some(self.last_time_base.saturating_add(seconds).saturating_mul(res).saturating_add(increment))
        } else {
            self.last_time_base = self.time_base;
            self.time_base = self.time_base.saturating_add(seconds);
            let t = self.time_base.saturating_mul(res).saturating_add(increment);
            if t < self.last_reference {
                // A reference picture that goes back in time: the clock was restarted (a splice).
                *run = run.saturating_add(1);
            }
            self.last_reference = t;
            Some(t)
        }
    }
}

// ---- MPEG-1 / MPEG-2 -----------------------------------------------------------------------------------

#[derive(Default)]
struct Mpeg2 {
    last: Option<i64>,
    /// Multiples of 1024 added to `temporal_reference` after it wrapped.
    wraps: i64,
}

impl Mpeg2 {
    fn key(&mut self, head: &[u8], run: &mut u32) -> Option<i64> {
        let mut new_run = false;
        for at in start_codes(head) {
            match *head.get(at + 3)? {
                0xB3 | 0xB8 => new_run = true,
                0x00 => {
                    let (a, b) = (*head.get(at + 4)?, *head.get(at + 5)?);
                    if new_run {
                        *run += 1;
                        self.last = None;
                        self.wraps = 0;
                    }
                    let tr = (i64::from(a) << 2) | i64::from(b >> 6);
                    let wrapped = tr.saturating_add(self.wraps.saturating_mul(1024));
                    if let Some(last) = self.last
                        && wrapped.saturating_sub(last) < -512
                    {
                        self.wraps = self.wraps.saturating_add(1);
                    }
                    let key = tr.saturating_add(self.wraps.saturating_mul(1024));
                    self.last = Some(key);
                    return Some(key);
                }
                _ => {}
            }
        }
        None
    }
}

// ---- H.264 ----------------------------------------------------------------------------------------------

enum H264Result {
    Key(i64),
    /// The slice header is not in what was read so far.
    NeedMore,
    /// No slice header can be found or understood.
    Unreadable,
}

struct Sps {
    frame_num_bits: u32,
    poc_type: u32,
    poc_lsb_bits: u32,
    frame_mbs_only: bool,
    separate_planes: bool,
}

struct Pps {
    sps: u32,
    bottom_poc_present: bool,
}

#[derive(Default)]
struct H264 {
    sps: HashMap<u32, Sps>,
    pps: HashMap<u32, Pps>,
    prev_msb: i64,
    prev_lsb: i64,
    count: i64,
}

/// Removes the emulation prevention bytes (`00 00 03` → `00 00`).
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn skip_scaling_list(b: &mut Bits<'_>, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            next = (last + i64::from(b.se()?)).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn parse_sps(rbsp: &[u8]) -> Option<(u32, Sps)> {
    let mut b = Bits::new(rbsp);
    let profile = b.u(8)?;
    b.u(16)?; // constraint flags, level_idc
    let id = b.ue()?;
    if id > 31 {
        return None;
    }
    let mut separate_planes = false;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = b.ue()?;
        if chroma == 3 {
            separate_planes = b.u(1)? == 1;
        }
        b.ue()?; // bit_depth_luma_minus8
        b.ue()?; // bit_depth_chroma_minus8
        b.u(1)?; // qpprime_y_zero_transform_bypass_flag
        if b.u(1)? == 1 {
            for i in 0..(if chroma != 3 { 8 } else { 12 }) {
                if b.u(1)? == 1 {
                    skip_scaling_list(&mut b, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let frame_num_bits = b.ue()?.checked_add(4)?;
    let poc_type = b.ue()?;
    let mut poc_lsb_bits = 0;
    match poc_type {
        0 => poc_lsb_bits = b.ue()?.checked_add(4)?,
        1 => {
            b.u(1)?; // delta_pic_order_always_zero_flag
            b.se()?; // offset_for_non_ref_pic
            b.se()?; // offset_for_top_to_bottom_field
            for _ in 0..b.ue()?.min(255) {
                b.se()?;
            }
        }
        _ => {}
    }
    if frame_num_bits > 32 || poc_lsb_bits > 32 {
        return None;
    }
    b.ue()?; // max_num_ref_frames
    b.u(1)?; // gaps_in_frame_num_value_allowed_flag
    b.ue()?; // pic_width_in_mbs_minus1
    b.ue()?; // pic_height_in_map_units_minus1
    let frame_mbs_only = b.u(1)? == 1;
    Some((id, Sps { frame_num_bits, poc_type, poc_lsb_bits, frame_mbs_only, separate_planes }))
}

fn parse_pps(rbsp: &[u8]) -> Option<(u32, Pps)> {
    let mut b = Bits::new(rbsp);
    let id = b.ue()?;
    let sps = b.ue()?;
    if id > 255 || sps > 31 {
        return None;
    }
    b.u(1)?; // entropy_coding_mode_flag
    let bottom_poc_present = b.u(1)? == 1;
    Some((id, Pps { sps, bottom_poc_present }))
}

impl H264 {
    fn key(&mut self, head: &[u8], complete: bool, run: &mut u32) -> H264Result {
        let starts = start_codes(head);
        for (n, &at) in starts.iter().enumerate() {
            let begin = at + 3;
            let (end, closed) = match starts.get(n + 1) {
                Some(&next) => (next, true),
                None => (head.len(), complete),
            };
            let nal = &head[begin.min(end)..end];
            let Some(&header) = nal.first() else { continue };
            let (kind, ref_idc) = (header & 0x1F, (header >> 5) & 3);
            match kind {
                7 | 8 => {
                    if !closed {
                        return H264Result::NeedMore;
                    }
                    let rbsp = unescape(&nal[1..]);
                    if kind == 7 {
                        if let Some((id, sps)) = parse_sps(&rbsp) {
                            self.sps.insert(id, sps);
                        }
                    } else if let Some((id, pps)) = parse_pps(&rbsp) {
                        self.pps.insert(id, pps);
                    }
                }
                1 | 5 => {
                    let rbsp = unescape(&nal[1..nal.len().min(48)]);
                    return match self.slice(&rbsp, kind == 5, ref_idc != 0, run) {
                        Some(poc) => H264Result::Key(poc),
                        None if !closed || !complete => H264Result::NeedMore,
                        None => H264Result::Unreadable,
                    };
                }
                _ => {}
            }
        }
        if complete { H264Result::Unreadable } else { H264Result::NeedMore }
    }

    fn slice(&mut self, rbsp: &[u8], idr: bool, reference: bool, run: &mut u32) -> Option<i64> {
        let mut b = Bits::new(rbsp);
        b.ue()?; // first_mb_in_slice
        b.ue()?; // slice_type
        let pps = self.pps.get(&b.ue()?)?;
        let sps = self.sps.get(&pps.sps)?;
        if sps.separate_planes {
            b.u(2)?;
        }
        b.u(sps.frame_num_bits)?;
        let mut field = false;
        if !sps.frame_mbs_only {
            field = b.u(1)? == 1;
            if field {
                b.u(1)?; // bottom_field_flag
            }
        }
        if idr {
            b.ue()?; // idr_pic_id
        }
        if sps.poc_type != 0 {
            // No reordering to recover: decoding order is display order.
            let n = self.count;
            self.count += 1;
            if idr {
                *run += 1;
            }
            return Some(n);
        }
        let lsb = i64::from(b.u(sps.poc_lsb_bits)?);
        let delta_bottom = if pps.bottom_poc_present && !field { i64::from(b.se()?) } else { 0 };
        let max_lsb = 1i64 << sps.poc_lsb_bits;
        if idr {
            *run = run.saturating_add(1);
            self.prev_msb = 0;
            self.prev_lsb = 0;
        }
        let msb = if lsb < self.prev_lsb && self.prev_lsb - lsb >= max_lsb / 2 {
            self.prev_msb.saturating_add(max_lsb)
        } else if lsb > self.prev_lsb && lsb - self.prev_lsb > max_lsb / 2 {
            self.prev_msb.saturating_sub(max_lsb)
        } else {
            self.prev_msb
        };
        if reference {
            self.prev_msb = msb;
            self.prev_lsb = lsb;
        }
        // A frame is placed by its earlier field; a field pair split over two pictures by the first of them.
        let top = msb.saturating_add(lsb);
        Some(if field { top } else { top.min(top.saturating_add(delta_bottom)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MSB-first bit writer for building bitstreams.
    #[derive(Default)]
    struct W {
        bytes: Vec<u8>,
        used: u32,
    }

    impl W {
        fn bit(&mut self, v: u32) {
            if self.used.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if v & 1 == 1 {
                *self.bytes.last_mut().unwrap() |= 0x80 >> (self.used % 8);
            }
            self.used += 1;
        }
        fn u(&mut self, n: u32, v: u32) -> &mut Self {
            for i in (0..n).rev() {
                self.bit((v >> i) & 1);
            }
            self
        }
        fn ue(&mut self, v: u32) -> &mut Self {
            let x = u64::from(v) + 1;
            let len = 64 - x.leading_zeros();
            self.u(len - 1, 0);
            for i in (0..len).rev() {
                self.bit(((x >> i) & 1) as u32);
            }
            self
        }
        /// rbsp_trailing_bits, then the bytes.
        fn finish(&mut self) -> Vec<u8> {
            self.bit(1);
            while !self.used.is_multiple_of(8) {
                self.bit(0);
            }
            self.bytes.clone()
        }
        /// Raw bytes with no trailing bits (headers that continue with picture data).
        fn bytes(&mut self) -> Vec<u8> {
            self.bytes.clone()
        }
    }

    fn escape(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut zeros = 0;
        for &b in rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }

    fn nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, header];
        v.extend(escape(rbsp));
        v
    }

    // ---- MPEG-4 ----

    fn vol(resolution: u32) -> Vec<u8> {
        let mut w = W::default();
        w.u(1, 0).u(8, 1).u(1, 0).u(4, 1).u(1, 0).u(2, 0).u(1, 1).u(16, resolution).u(1, 1).u(1, 0).u(8, 0xFF);
        let mut v = vec![0, 0, 1, 0x20];
        v.extend(w.bytes());
        v
    }

    fn vop(kind: u32, seconds: u32, increment: u32, bits: u32) -> Vec<u8> {
        let mut w = W::default();
        w.u(2, kind);
        for _ in 0..seconds {
            w.u(1, 1);
        }
        w.u(1, 0).u(1, 1).u(bits, increment).u(1, 1).u(1, 1).u(8, 0xAA);
        let mut v = vec![0, 0, 1, 0xB6];
        v.extend(w.bytes());
        v
    }

    fn keys(scheme: Scheme, chunks: &[Vec<u8>]) -> Vec<Option<Key>> {
        let mut t = Tracker::new(scheme);
        chunks.iter().map(|c| t.push(c.len(), &mut |n| c[..n.min(c.len())].to_vec())).collect()
    }

    #[test]
    fn mpeg4_vop_times_give_the_display_order() {
        // Resolution 25 → 5 bits. Decoding order I0 P3 B1 B2 P6 B4 B5; the 26th tick opens a new second.
        let mut first = vol(25);
        first.extend(vop(0, 0, 0, 5));
        let chunks = vec![first, vop(1, 0, 3, 5), vop(2, 0, 1, 5), vop(2, 0, 2, 5), vop(1, 0, 6, 5), vop(2, 0, 4, 5), vop(2, 0, 5, 5)];
        let k = keys(Scheme::Mpeg4, &chunks);
        assert!(k.iter().all(Option::is_some));
        let slots: Vec<i64> = (0..7).collect();
        // Shown order: 0 1 2 3 4 5 6 → decoding indices 0 2 3 1 5 6 4.
        assert_eq!(assign(&slots, &k), vec![0, 3, 1, 2, 6, 4, 5]);
    }

    #[test]
    fn mpeg4_modulo_time_base_counts_seconds_for_references_and_b_alike() {
        let mut first = vol(25);
        first.extend(vop(0, 0, 20, 5));
        // P in the next second (+1 s, tick 2 → 27); the B before it still belongs to the first second's base.
        let chunks = vec![first, vop(1, 1, 2, 5), vop(2, 0, 23, 5)];
        let k = keys(Scheme::Mpeg4, &chunks);
        assert_eq!(k.iter().map(|k| k.unwrap().1).collect::<Vec<_>>(), vec![20, 27, 23]);
        assert_eq!(assign(&[0, 1, 2], &k), vec![0, 2, 1]);
    }

    #[test]
    fn a_vop_before_any_layer_header_is_unreadable_and_keeps_the_order() {
        let chunks = vec![vop(0, 0, 0, 5), vop(1, 0, 1, 5)];
        let k = keys(Scheme::Mpeg4, &chunks);
        assert!(k.iter().all(Option::is_none));
        assert_eq!(assign(&[5, 6], &k), vec![5, 6]);
    }

    #[test]
    fn a_reference_that_goes_back_in_time_starts_a_new_run() {
        let mut first = vol(25);
        first.extend(vop(0, 0, 10, 5));
        let chunks = vec![first, vop(1, 0, 12, 5), vop(0, 0, 1, 5), vop(1, 0, 3, 5)];
        let k = keys(Scheme::Mpeg4, &chunks);
        assert_eq!(k.iter().map(|k| k.unwrap().0).collect::<Vec<_>>(), vec![0, 0, 1, 1]);
        assert_eq!(assign(&[0, 1, 2, 3], &k), vec![0, 1, 2, 3]);
    }

    // ---- H.264 ----

    fn sps(poc_type: u32, lsb_bits: u32, frame_mbs_only: bool) -> Vec<u8> {
        let mut w = W::default();
        w.u(8, 66).u(8, 0).u(8, 30).ue(0).ue(0).ue(poc_type);
        if poc_type == 0 {
            w.ue(lsb_bits - 4);
        }
        w.ue(1).u(1, 0).ue(19).ue(14).u(1, u32::from(frame_mbs_only));
        nal(0x67, &w.finish())
    }

    fn pps(bottom_poc: bool) -> Vec<u8> {
        let mut w = W::default();
        w.ue(0).ue(0).u(1, 0).u(1, u32::from(bottom_poc));
        nal(0x68, &w.finish())
    }

    fn slice(idr: bool, reference: bool, lsb: u32, lsb_bits: u32) -> Vec<u8> {
        let mut w = W::default();
        w.ue(0).ue(if idr { 7 } else { 5 }).ue(0).u(4, 3); // first_mb, slice_type, pps, frame_num (4 bits)
        if idr {
            w.ue(0);
        }
        w.u(lsb_bits, lsb).u(8, 0xA5);
        nal(
            if idr {
                0x65
            } else if reference {
                0x41
            } else {
                0x01
            },
            &w.bytes(),
        )
    }

    #[test]
    fn h264_picture_order_count_gives_the_display_order() {
        let mut first = sps(0, 6, true);
        first.extend(pps(false));
        first.extend(slice(true, true, 0, 6));
        // Decoding order: IDR(poc 0) P(6) B(2) B(4) P(12) B(8) B(10); POC advances by two per frame.
        let chunks = vec![
            first,
            slice(false, true, 6, 6),
            slice(false, false, 2, 6),
            slice(false, false, 4, 6),
            slice(false, true, 12, 6),
            slice(false, false, 8, 6),
            slice(false, false, 10, 6),
        ];
        let k = keys(Scheme::H264, &chunks);
        assert!(k.iter().all(Option::is_some), "{k:?}");
        assert_eq!(assign(&(0..7).collect::<Vec<_>>(), &k), vec![0, 3, 1, 2, 6, 4, 5]);
    }

    #[test]
    fn h264_poc_lsb_wraps_and_an_idr_starts_a_new_run() {
        // 4 bits of lsb: 16 values, so a step must stay under 8. POC 0, 6, 12, then 20 (lsb 4 of the next
        // cycle), then a B at 14 (lsb 14, read against the reference at 20 it is the previous cycle's).
        let mut first = sps(0, 4, true);
        first.extend(pps(false));
        first.extend(slice(true, true, 0, 4));
        let chunks = vec![
            first,
            slice(false, true, 6, 4),
            slice(false, true, 12, 4),
            slice(false, true, 4, 4),
            slice(false, false, 14, 4),
            slice(true, true, 0, 4),
            slice(false, true, 2, 4),
        ];
        let k = keys(Scheme::H264, &chunks);
        let poc: Vec<i64> = k.iter().map(|k| k.unwrap().1).collect();
        assert_eq!(poc, vec![0, 6, 12, 20, 14, 0, 2]);
        assert_eq!(k.iter().map(|k| k.unwrap().0).collect::<Vec<_>>(), vec![1, 1, 1, 1, 1, 2, 2]);
        // Display: 0 6 12 14 20 | 0 2 → the 20 and the 14 swap their slots.
        assert_eq!(assign(&[0, 1, 2, 3, 4, 5, 6], &k), vec![0, 1, 2, 4, 3, 5, 6]);
    }

    #[test]
    fn h264_headers_beyond_the_first_read_are_found_with_a_second_one() {
        let mut first = sps(0, 6, true);
        first.extend(pps(false));
        // A big SEI between the parameter sets and the slice, as x264 writes.
        first.extend(nal(0x06, &[5; 1000]));
        first.extend(slice(true, true, 0, 6));
        let k = keys(Scheme::H264, &[first]);
        assert_eq!(k[0], Some((1, 0)));
    }

    #[test]
    fn h264_without_start_codes_or_with_unknown_parameter_sets_is_unreadable() {
        let k = keys(Scheme::H264, &[vec![0, 0, 0, 5, 0x65, 1, 2, 3, 4, 5, 6], slice(false, true, 2, 6)]);
        assert_eq!(k, vec![None, None]);
    }

    #[test]
    fn h264_other_order_count_types_keep_the_decoding_order() {
        let mut first = sps(2, 4, true);
        first.extend(pps(false));
        let mut w = W::default();
        w.ue(0).ue(7).ue(0).u(4, 0).ue(0);
        first.extend(nal(0x65, &w.bytes()));
        let mut w = W::default();
        w.ue(0).ue(5).ue(0).u(4, 1);
        let k = keys(Scheme::H264, &[first, nal(0x41, &w.bytes())]);
        assert_eq!(assign(&[0, 1], &k), vec![0, 1]);
    }

    // ---- MPEG-2 ----

    fn picture(tr: u32, kind: u32) -> Vec<u8> {
        let mut w = W::default();
        w.u(10, tr).u(3, kind).u(16, 0xFFFF);
        let mut v = vec![0, 0, 1, 0];
        v.extend(w.bytes());
        v
    }

    #[test]
    fn mpeg2_temporal_reference_orders_each_group_of_pictures() {
        let gop = |mut p: Vec<u8>| {
            let mut v = vec![0, 0, 1, 0xB8, 0, 8, 0, 0x40];
            v.append(&mut p);
            v
        };
        // I(2) B(0) B(1) P(5) B(3) B(4) | next GOP: I(2) B(0) B(1)
        let chunks = vec![gop(picture(2, 1)), picture(0, 3), picture(1, 3), picture(5, 2), picture(3, 3), picture(4, 3), gop(picture(2, 1)), picture(0, 3), picture(1, 3)];
        let k = keys(Scheme::Mpeg2, &chunks);
        assert!(k.iter().all(Option::is_some));
        let slots: Vec<i64> = (0..9).collect();
        assert_eq!(assign(&slots, &k), vec![2, 0, 1, 5, 3, 4, 8, 6, 7]);
    }

    #[test]
    fn mpeg2_temporal_reference_wraps_without_group_headers() {
        let chunks = vec![
            {
                let mut v = vec![0, 0, 1, 0xB3];
                v.extend(picture(1022, 1));
                v
            },
            picture(1023, 2),
            picture(1, 2),
            picture(0, 2),
        ];
        let k = keys(Scheme::Mpeg2, &chunks);
        assert_eq!(k.iter().map(|k| k.unwrap().1).collect::<Vec<_>>(), vec![1022, 1023, 1025, 1024]);
    }

    // ---- assignment ----

    #[test]
    fn slots_keep_their_gaps_and_runs_are_independent() {
        // A dropped frame left slot 2 empty.
        let keys = [Some((0, 0)), Some((0, 3)), Some((0, 1)), Some((1, 0)), Some((1, 1))];
        assert_eq!(assign(&[0, 1, 3, 4, 5], &keys), vec![0, 3, 1, 4, 5]);
    }

    #[test]
    fn a_run_with_an_unreadable_picture_and_an_absurd_order_keep_the_decoding_order() {
        let keys = [Some((0, 5)), None, Some((0, 1)), Some((1, 100)), Some((1, 0))];
        // Run 0 holds an unreadable picture: it stays as it was. Run 1 is readable and its two pictures trade places.
        assert_eq!(assign(&[0, 1, 2, 3, 4], &keys), vec![0, 1, 2, 4, 3]);
        let far: Vec<Option<Key>> = (0..40).map(|i| Some((0, 40 - i))).collect();
        let slots: Vec<i64> = (0..40).collect();
        assert_eq!(assign(&slots, &far), slots, "a picture displaced by 39 places cannot be real");
    }
}
