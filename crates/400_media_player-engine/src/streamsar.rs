//! The sample aspect ratio that a video bitstream carries itself: the VUI of an H.264 / HEVC sequence parameter
//! set and the aspect field of an MPEG-4 part 2 object layer. Containers that do not say anything about it (Matroska
//! without a display size, MPEG-TS, raw streams, AVI) leave the picture to be shown stretched without this.
//!
//! Nothing here decodes pictures: only the first bits of the parameter sets are read, up to the aspect ratio.

/// MSB-first bit reader over a byte slice whose reads fail instead of panicking at the end.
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
        let b = u32::from(byte >> (7 - self.pos % 8) & 1);
        self.pos += 1;
        Some(b)
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = v << 1 | self.bit()?;
        }
        Some(v)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos = self.pos.checked_add(n)?;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    /// Exp-Golomb, unsigned.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + u64::from(self.bits(zeros)?)) as u32)
    }

    /// Exp-Golomb, signed.
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 1 { k.div_ceil(2) as i32 } else { -((k / 2) as i32) })
    }
}

/// A NAL unit without its emulation-prevention bytes (`00 00 03` becomes `00 00`).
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

/// The NAL units of `data`: Annex B (start codes), else 4-byte length-prefixed (MP4/Matroska).
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let starts_annex_b = data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]);
    if starts_annex_b {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= data.len() {
            if data[i..i + 3] == [0, 0, 1] {
                starts.push(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        for (k, &s) in starts.iter().enumerate() {
            let mut e = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
            while e > s && data[e - 1] == 0 {
                e -= 1;
            }
            out.push(&data[s..e]);
        }
    } else {
        let mut p = 0;
        while p + 4 <= data.len() {
            let n = u32::from_be_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as usize;
            p += 4;
            if n == 0 || n > data.len() - p {
                break;
            }
            out.push(&data[p..p + n]);
            p += n;
        }
    }
    out
}

/// The sample aspect ratio announced by `aspect_ratio_idc` of an H.264 / HEVC VUI (ISO/IEC 14496-10 table E-1).
fn vui_aspect(b: &mut Bits) -> Option<(i32, i32)> {
    if b.bit()? == 0 {
        return None;
    }
    let idc = b.bits(8)?;
    const TABLE: [(i32, i32); 17] =
        [(0, 0), (1, 1), (12, 11), (10, 11), (16, 11), (40, 33), (24, 11), (20, 11), (32, 11), (80, 33), (18, 11), (15, 11), (64, 33), (160, 99), (4, 3), (3, 2), (2, 1)];
    let (n, d) = if idc == 255 { (b.bits(16)? as i32, b.bits(16)? as i32) } else { *TABLE.get(idc as usize)? };
    (n > 0 && d > 0).then_some((n, d))
}

fn scaling_list(b: &mut Bits, size: usize) -> Option<()> {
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

/// The aspect ratio in the VUI of an H.264 SPS (the NAL unit, header byte included).
fn h264_sps_sar(nal: &[u8]) -> Option<(i32, i32)> {
    let rbsp = unescape(nal.get(1..)?);
    let mut b = Bits::new(&rbsp);
    let profile = b.bits(8)?;
    b.skip(16)?; // constraint flags + level
    b.ue()?; // seq_parameter_set_id
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = b.ue()?;
        if chroma == 3 {
            b.bit()?;
        }
        b.ue()?;
        b.ue()?;
        b.bit()?;
        if b.bit()? == 1 {
            for i in 0..if chroma != 3 { 8 } else { 12 } {
                if b.bit()? == 1 {
                    scaling_list(&mut b, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.bit()?;
            b.se()?;
            b.se()?;
            let cycle = b.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.bit()?; // gaps_in_frame_num_value_allowed_flag
    b.ue()?;
    b.ue()?;
    if b.bit()? == 0 {
        b.bit()?; // mb_adaptive_frame_field_flag
    }
    b.bit()?; // direct_8x8_inference_flag
    if b.bit()? == 1 {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    if b.bit()? == 0 {
        return None; // no VUI
    }
    vui_aspect(&mut b)
}

fn hevc_profile_tier_level(b: &mut Bits, max_sub_layers_minus1: u32) -> Option<()> {
    b.skip(88 + 8)?; // general profile (88 bits) and level
    let mut profile_present = [false; 8];
    let mut level_present = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        profile_present[i] = b.bit()? == 1;
        level_present[i] = b.bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        b.skip(2 * (8 - max_sub_layers_minus1 as usize))?;
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if profile_present[i] {
            b.skip(88)?;
        }
        if level_present[i] {
            b.skip(8)?;
        }
    }
    Some(())
}

/// The aspect ratio in the VUI of an HEVC SPS (the NAL unit, two header bytes included).
fn hevc_sps_sar(nal: &[u8]) -> Option<(i32, i32)> {
    let rbsp = unescape(nal.get(2..)?);
    let mut b = Bits::new(&rbsp);
    b.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = b.bits(3)?;
    b.bit()?; // temporal id nesting
    hevc_profile_tier_level(&mut b, max_sub_layers_minus1)?;
    b.ue()?; // sps id
    if b.ue()? == 3 {
        b.bit()?;
    }
    b.ue()?;
    b.ue()?;
    if b.bit()? == 1 {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    b.ue()?;
    b.ue()?;
    let log2_max_poc_lsb = b.ue()?.checked_add(4)?;
    if log2_max_poc_lsb > 16 {
        return None;
    }
    let first = if b.bit()? == 1 { 0 } else { max_sub_layers_minus1 };
    for _ in first..=max_sub_layers_minus1 {
        b.ue()?;
        b.ue()?;
        b.ue()?;
    }
    for _ in 0..6 {
        b.ue()?; // block and transform sizes, transform hierarchy depths
    }
    if b.bit()? == 1 && b.bit()? == 1 {
        // scaling_list_data
        for size_id in 0..4 {
            for matrix_id in (0..6).step_by(if size_id == 3 { 3 } else { 1 }) {
                let _ = matrix_id;
                if b.bit()? == 0 {
                    b.ue()?; // scaling_list_pred_matrix_id_delta
                } else {
                    let coefs = (1usize << (4 + (size_id << 1))).min(64);
                    if size_id > 1 {
                        b.se()?; // dc coefficient
                    }
                    for _ in 0..coefs {
                        b.se()?;
                    }
                }
            }
        }
    }
    b.bit()?; // amp
    b.bit()?; // sao
    if b.bit()? == 1 {
        b.skip(8)?;
        b.ue()?;
        b.ue()?;
        b.bit()?;
    }
    let num_sets = b.ue()?;
    if num_sets > 64 {
        return None;
    }
    let mut delta_pocs: Vec<u32> = Vec::new();
    for idx in 0..num_sets {
        let inter = idx != 0 && b.bit()? == 1;
        if inter {
            if idx == num_sets {
                b.ue()?; // not reached in an SPS (idx < num_sets), kept for the slice-header form
            }
            b.bit()?;
            b.ue()?;
            let reference = *delta_pocs.get(idx as usize - 1)?;
            let mut count = 0;
            for _ in 0..=reference {
                let used = b.bit()? == 1;
                if used || b.bit()? == 1 {
                    count += 1;
                }
            }
            delta_pocs.push(count);
        } else {
            let (neg, pos) = (b.ue()?, b.ue()?);
            if neg > 16 || pos > 16 {
                return None;
            }
            for _ in 0..neg + pos {
                b.ue()?;
                b.bit()?;
            }
            delta_pocs.push(neg + pos);
        }
    }
    if b.bit()? == 1 {
        let lt_count = b.ue()?;
        if lt_count > 32 {
            return None;
        }
        for _ in 0..lt_count {
            b.skip(log2_max_poc_lsb as usize + 1)?;
        }
    }
    b.bit()?; // temporal mvp
    b.bit()?; // strong intra smoothing
    if b.bit()? == 0 {
        return None; // no VUI
    }
    vui_aspect(&mut b)
}

/// The aspect field of the first MPEG-4 part 2 video object layer in `data` (ISO/IEC 14496-2 6.2.3).
fn mpeg4_vol_sar(data: &[u8]) -> Option<(i32, i32)> {
    let at = data.windows(4).position(|w| w[..3] == [0, 0, 1] && (0x20..=0x2F).contains(&w[3]))?;
    let mut b = Bits::new(&data[at + 4..]);
    b.bit()?; // random_accessible_vol
    b.skip(8)?; // video_object_type_indication
    if b.bit()? == 1 {
        b.skip(7)?; // verid + priority
    }
    let (n, d) = match b.bits(4)? {
        1 => (1, 1),
        2 => (12, 11),
        3 => (10, 11),
        4 => (16, 11),
        5 => (40, 33),
        15 => (b.bits(8)? as i32, b.bits(8)? as i32),
        _ => return None,
    };
    (n > 0 && d > 0).then_some((n, d))
}

/// Looks for the aspect ratio of the video `codec` in `data`: codec private data of a container (avcC / hvcC / an
/// Annex B list / an MPEG-4 header) or the bytes of a packet.
pub(crate) fn find(codec: &str, data: &[u8]) -> Option<(i32, i32)> {
    match codec {
        "h264" | "avc" | "avc1" => {
            if data.first() == Some(&1) && data.len() > 8 {
                // avcC: 5 header bytes, a count of SPS, then 16-bit length-prefixed units.
                let mut p = 6;
                for _ in 0..data[5] & 0x1F {
                    let n = usize::from(u16::from_be_bytes([*data.get(p)?, *data.get(p + 1)?]));
                    p += 2;
                    let nal = data.get(p..p + n)?;
                    p += n;
                    if let Some(s) = h264_sps_sar(nal) {
                        return Some(s);
                    }
                }
                return None;
            }
            nal_units(data).into_iter().filter(|n| n.first().is_some_and(|h| h & 0x1F == 7)).find_map(h264_sps_sar)
        }
        "hevc" | "h265" | "hvc1" | "hev1" => {
            if data.first() == Some(&1) && data.len() > 23 {
                // hvcC: 22 header bytes, a count of arrays, each with a type, a count and 16-bit length-prefixed units.
                let mut p = 23;
                for _ in 0..data[22] {
                    let kind = data.get(p)? & 0x3F;
                    let count = usize::from(u16::from_be_bytes([*data.get(p + 1)?, *data.get(p + 2)?]));
                    p += 3;
                    for _ in 0..count {
                        let n = usize::from(u16::from_be_bytes([*data.get(p)?, *data.get(p + 1)?]));
                        p += 2;
                        let nal = data.get(p..p + n)?;
                        p += n;
                        if kind == 33
                            && let Some(s) = hevc_sps_sar(nal)
                        {
                            return Some(s);
                        }
                    }
                }
                return None;
            }
            nal_units(data).into_iter().filter(|n| n.first().is_some_and(|h| (h >> 1) & 0x3F == 33)).find_map(hevc_sps_sar)
        }
        "mpeg4" | "mpeg4video" | "mp4v" | "xvid" | "divx" | "dx50" | "fmp4" => mpeg4_vol_sar(data),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes bits MSB first, with Exp-Golomb helpers.
    #[derive(Default)]
    struct W(Vec<bool>);
    impl W {
        fn put(&mut self, v: u32, n: u32) -> &mut Self {
            for i in (0..n).rev() {
                self.0.push(v >> i & 1 == 1);
            }
            self
        }
        fn ue(&mut self, v: u32) -> &mut Self {
            let x = v + 1;
            let len = 32 - x.leading_zeros();
            self.put(0, len - 1).put(x, len)
        }
        fn bytes(&self) -> Vec<u8> {
            let mut out = vec![0u8; self.0.len().div_ceil(8)];
            for (i, &b) in self.0.iter().enumerate() {
                if b {
                    out[i / 8] |= 0x80 >> (i % 8);
                }
            }
            out
        }
    }

    fn h264_sps(idc: Option<(u32, u32, u32)>) -> Vec<u8> {
        let mut w = W::default();
        w.put(66, 8).put(0, 8).put(30, 8).ue(0); // baseline, no chroma format fields
        w.ue(0).ue(0).ue(0); // frame num bits, poc type 0 with its field
        w.ue(1).put(0, 1).ue(19).ue(14).put(1, 1).put(1, 1).put(0, 1); // refs, gaps, size, frame_mbs_only, direct8x8, no crop
        match idc {
            None => {
                w.put(0, 1);
            }
            Some((idc, sw, sh)) => {
                w.put(1, 1).put(1, 1).put(idc, 8);
                if idc == 255 {
                    w.put(sw, 16).put(sh, 16);
                }
            }
        }
        w.put(1, 1); // stop bit
        let mut nal = vec![0x67];
        nal.extend(w.bytes());
        nal
    }

    #[test]
    fn h264_vui_aspect_from_a_table_entry_and_an_explicit_ratio() {
        assert_eq!(h264_sps_sar(&h264_sps(Some((4, 0, 0)))), Some((16, 11)));
        assert_eq!(h264_sps_sar(&h264_sps(Some((255, 64, 45)))), Some((64, 45)));
        assert_eq!(h264_sps_sar(&h264_sps(Some((0, 0, 0)))), None, "unspecified");
        assert_eq!(h264_sps_sar(&h264_sps(None)), None, "no VUI");
    }

    #[test]
    fn units_are_found_in_annex_b_and_in_avcc() {
        let sps = h264_sps(Some((14, 0, 0)));
        let mut annex_b = vec![0, 0, 0, 1];
        annex_b.extend(&sps);
        annex_b.extend([0, 0, 1, 0x65, 0x88]);
        assert_eq!(find("h264", &annex_b), Some((4, 3)));
        let mut avcc = vec![1, 66, 0, 30, 0xFF, 0xE1];
        avcc.extend((sps.len() as u16).to_be_bytes());
        avcc.extend(&sps);
        avcc.extend([1, 0, 0]);
        assert_eq!(find("h264", &avcc), Some((4, 3)));
        let mut prefixed = (sps.len() as u32).to_be_bytes().to_vec();
        prefixed.extend(&sps);
        assert_eq!(find("h264", &prefixed), Some((4, 3)));
        assert_eq!(find("h264", &[0, 0, 1, 0x65, 0x88]), None);
    }

    #[test]
    fn emulation_prevention_bytes_are_removed() {
        assert_eq!(unescape(&[1, 0, 0, 3, 1, 0, 0, 3]), vec![1, 0, 0, 1, 0, 0]);
    }

    #[test]
    fn mpeg4_object_layer_aspect() {
        // Start code 0x120, random access 0, type 1, no layer id, aspect 4 (16:11).
        let mut w = W::default();
        w.put(0, 1).put(1, 8).put(0, 1).put(4, 4).put(0, 8);
        let mut data = vec![0, 0, 1, 0x20];
        data.extend(w.bytes());
        assert_eq!(mpeg4_vol_sar(&data), Some((16, 11)));
        let mut w = W::default();
        w.put(0, 1).put(1, 8).put(0, 1).put(15, 4).put(40, 8).put(33, 8).put(0, 8);
        let mut data = vec![0, 0, 1, 0x20];
        data.extend(w.bytes());
        assert_eq!(mpeg4_vol_sar(&data), Some((40, 33)));
        assert_eq!(mpeg4_vol_sar(&[0, 0, 1, 0xB0, 1]), None);
    }
}
