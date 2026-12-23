//! Movie fragments of fragmented MP4 (`moof` + `mdat`, as written for DASH, CMAF, MSE and live recordings).
//!
//! `moov` describes the tracks and carries the defaults of `mvex/trex`; every `moof` then lists samples with
//! `trun` boxes. A sample's time is the track's running decode time (`tfdt`, or the end of the previous
//! fragment when there is none) plus its composition offset; its place in the file is relative to the `moof`
//! (`default-base-is-moof`), to an explicit base offset, or, in the oldest files, to the end of the data of
//! the previous track fragment.

use crate::container::PacketEntry;

/// `mvex/trex` defaults of one track.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Defaults {
    pub duration: u32,
    pub size: u32,
    pub flags: u32,
}

/// What a fragment needs to know about a track of the `moov`.
#[derive(Clone, Debug)]
pub(crate) struct FragTrack {
    pub track_id: u32,
    pub stream: usize,
    pub video: bool,
    /// Edit-list shift of the track (the same one the `moov` samples got).
    pub shift: i64,
    /// Decode time, in track ticks and before the shift, of the next sample.
    pub next_dts: i64,
    pub defaults: Defaults,
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    b.get(at..at + 8).map(|s| u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

/// The child boxes of `b`: `(type, body)`.
fn boxes(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 8 <= b.len() {
        let size = be32(b, at).unwrap_or(0) as usize;
        let kind = [b[at + 4], b[at + 5], b[at + 6], b[at + 7]];
        let (head, len) = match size {
            0 => (8, b.len() - at),
            1 => (16, be64(b, at + 8).map_or(0, |v| v.min(usize::MAX as u64) as usize)),
            n => (8, n),
        };
        if len < head || len > b.len() - at {
            break;
        }
        out.push((kind, &b[at + head..at + len]));
        at += len;
    }
    out
}

/// The `trex` boxes of an `mvex` body, by track id.
pub(crate) fn parse_mvex(mvex: &[u8]) -> Vec<(u32, Defaults)> {
    boxes(mvex)
        .into_iter()
        .filter(|(k, b)| k == b"trex" && b.len() >= 24)
        .filter_map(|(_, b)| Some((be32(b, 4)?, Defaults { duration: be32(b, 12)?, size: be32(b, 16)?, flags: be32(b, 20)? })))
        .collect()
}

/// Appends the samples of one `moof` (`body`, whose box starts at `moof_pos` in the file) to `out`.
pub(crate) fn read_fragment(moof_pos: u64, body: &[u8], file_len: u64, tracks: &mut [FragTrack], out: &mut Vec<PacketEntry>) {
    const MAX_IMPLICIT_SAMPLES: usize = 1 << 20;
    let mut implicit_base = moof_pos;
    for (kind, traf) in boxes(body) {
        if &kind != b"traf" {
            continue;
        }
        let parts = boxes(traf);
        let Some((_, tfhd)) = parts.iter().find(|(k, _)| k == b"tfhd") else { continue };
        let flags = be32(tfhd, 0).unwrap_or(0) & 0x00FF_FFFF;
        let Some(track_id) = be32(tfhd, 4) else { continue };
        let mut at = 8usize;
        let mut field = |present: bool, wide: bool| -> Option<u64> {
            if !present {
                return None;
            }
            let v = if wide { be64(tfhd, at) } else { be32(tfhd, at).map(u64::from) };
            at += if wide { 8 } else { 4 };
            v
        };
        let base_data_offset = field(flags & 0x1 != 0, true);
        let _sample_description = field(flags & 0x2 != 0, false);
        let default_duration = field(flags & 0x8 != 0, false).map(|v| v as u32);
        let default_size = field(flags & 0x10 != 0, false).map(|v| v as u32);
        let default_flags = field(flags & 0x20 != 0, false).map(|v| v as u32);

        let Some(track) = tracks.iter_mut().find(|t| t.track_id == track_id) else { continue };
        let base = if let Some(b) = base_data_offset {
            b
        } else if flags & 0x20000 != 0 {
            moof_pos
        } else {
            implicit_base
        };
        let mut dts = parts
            .iter()
            .find(|(k, _)| k == b"tfdt")
            .and_then(|(_, b)| if b.first() == Some(&1) { be64(b, 4).map(|v| v as i64) } else { be32(b, 4).map(i64::from) })
            .unwrap_or(track.next_dts);
        let mut cursor = base;
        for (_, trun) in parts.iter().filter(|(k, _)| k == b"trun") {
            let Some(vf) = be32(trun, 0) else { continue };
            let (version, tflags) = ((vf >> 24) as u8, vf & 0x00FF_FFFF);
            let Some(count) = be32(trun, 4) else { continue };
            let mut at = 8usize;
            if tflags & 0x1 != 0 {
                let Some(off) = be32(trun, at) else { continue };
                cursor = base.wrapping_add_signed(i64::from(off as i32));
                at += 4;
            }
            let first_flags = if tflags & 0x4 != 0 {
                let v = be32(trun, at);
                at += 4;
                v
            } else {
                None
            };
            let per_sample = [0x100, 0x200, 0x400, 0x800].iter().filter(|&&f| tflags & f != 0).count() * 4;
            // A corrupt count cannot ask for more samples than the box (or remaining file) holds.
            let count = trun.len().saturating_sub(at).checked_div(per_sample).map_or_else(
                || {
                    let def_sz = default_size.unwrap_or(track.defaults.size);
                    let max_by_file = if def_sz > 0 { file_len.saturating_sub(cursor) / u64::from(def_sz) } else { 0 };
                    (count as usize).min(max_by_file.min(MAX_IMPLICIT_SAMPLES as u64) as usize)
                },
                |max| (count as usize).min(max),
            );
            for i in 0..count {
                let mut next = |present: bool| -> Option<u32> {
                    if !present {
                        return None;
                    }
                    let v = be32(trun, at);
                    at += 4;
                    v
                };
                let duration = next(tflags & 0x100 != 0).or(default_duration).unwrap_or(track.defaults.duration);
                let size = next(tflags & 0x200 != 0).or(default_size).unwrap_or(track.defaults.size);
                let sflags = next(tflags & 0x400 != 0);
                let cto = next(tflags & 0x800 != 0).map_or(0, |v| if version == 0 { i64::from(v) } else { i64::from(v as i32) });
                let sample_flags = if i == 0 { first_flags.or(sflags) } else { sflags }.or(default_flags).unwrap_or(track.defaults.flags);
                // A sample that depends on others is not a place to start from; audio is all key frames.
                let key = !track.video || sample_flags & 0x0001_0000 == 0;
                if size > 0 && cursor < file_len {
                    let pts = dts.saturating_add(cto).saturating_add(track.shift);
                    let dts_shifted = dts.saturating_add(track.shift);
                    out.push(PacketEntry::slice(track.stream, Some(pts), Some(dts_shifted), i64::from(duration), key, cursor, size));
                }
                cursor = cursor.saturating_add(u64::from(size));
                dts = dts.saturating_add(i64::from(duration));
            }
        }
        track.next_dts = dts;
        implicit_base = cursor;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend(kind);
        v.extend(body);
        v
    }

    fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut b = ((u32::from(version) << 24) | flags).to_be_bytes().to_vec();
        b.extend(body);
        bx(kind, &b)
    }

    fn track(id: u32, stream: usize, video: bool) -> FragTrack {
        FragTrack { track_id: id, stream, video, shift: 0, next_dts: 0, defaults: Defaults { duration: 40, size: 0, flags: 0 } }
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    #[test]
    fn samples_get_running_times_sizes_key_flags_and_file_positions() {
        // tfhd: default-base-is-moof; tfdt 1000; trun: data offset 100, per-sample duration/size/flags/cto.
        let tfhd = full(b"tfhd", 0, 0x20000, &words(&[1]));
        let tfdt = full(b"tfdt", 0, 0, &words(&[1000]));
        let trun_body = words(&[3, 100, 40, 10, 0, 2, 40, 20, 0x0001_0000, 4, 40, 30, 0x0001_0000, 0]);
        // flags: data offset (0x1) | duration (0x100) | size (0x200) | sample flags (0x400) | cto (0x800)
        let trun = full(b"trun", 1, 0x1 | 0x100 | 0x200 | 0x400 | 0x800, &trun_body);
        let traf = bx(b"traf", &[tfhd, tfdt, trun].concat());
        let moof = bx(b"moof", &[bx(b"mfhd", &[0; 8]), traf].concat());
        let mut tracks = [track(1, 0, true)];
        let mut out = Vec::new();
        read_fragment(5000, &moof[8..], 100_000, &mut tracks, &mut out);
        assert_eq!(out.len(), 3);
        let at = |i: usize| match out[i].payload {
            crate::container::PacketPayload::Slice { offset, size } => (offset, size),
            _ => unreachable!(),
        };
        // Offsets: moof position + data offset, then each size.
        assert_eq!((at(0), at(1), at(2)), ((5100, 10), (5110, 20), (5130, 30)));
        assert_eq!((out[0].dts, out[1].dts, out[2].dts), (Some(1000), Some(1040), Some(1080)));
        // Composition offsets 2, 4 and 0 on top of the decode times.
        assert_eq!((out[0].pts, out[1].pts, out[2].pts), (Some(1002), Some(1044), Some(1080)));
        assert_eq!((out[0].is_key, out[1].is_key, out[2].is_key), (true, false, false));
        assert_eq!(tracks[0].next_dts, 1120, "the next fragment continues where this one stopped");
    }

    #[test]
    fn defaults_come_from_tfhd_then_trex_and_first_sample_flags_override() {
        let tfhd = full(b"tfhd", 0, 0x20000 | 0x8 | 0x10, &words(&[7, 1024, 200]));
        // trun without any per-sample field but a first-sample flags word (key), four samples.
        let trun = full(b"trun", 0, 0x4, &words(&[4, 0]));
        let traf = bx(b"traf", &[tfhd, trun].concat());
        let mut t = track(7, 3, true);
        t.next_dts = 5;
        t.defaults.flags = 0x0001_0000; // non-sync by default
        let mut tracks = [t];
        let mut out = Vec::new();
        read_fragment(0, &bx(b"moof", &traf)[8..], 100_000, &mut tracks, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(out.iter().map(|e| e.dts.unwrap()).collect::<Vec<_>>(), [5, 1029, 2053, 3077]);
        assert_eq!(out.iter().map(|e| e.is_key).collect::<Vec<_>>(), [true, false, false, false]);
        assert!(out.iter().all(|e| e.stream_index == 3 && e.duration == 1024));
    }

    #[test]
    fn without_a_base_offset_a_track_fragment_starts_where_the_previous_one_ended() {
        let mk = |id: u32, n: u32| {
            let tfhd = full(b"tfhd", 0, 0x8 | 0x10, &words(&[id, 10, 100]));
            let trun = full(b"trun", 0, 0, &words(&[n]));
            bx(b"traf", &[tfhd, trun].concat())
        };
        let moof = bx(b"moof", &[mk(1, 2), mk(2, 3)].concat());
        let mut tracks = [track(1, 0, false), track(2, 1, false)];
        let mut out = Vec::new();
        read_fragment(1000, &moof[8..], 100_000, &mut tracks, &mut out);
        let offsets: Vec<u64> = out
            .iter()
            .map(|e| match e.payload {
                crate::container::PacketPayload::Slice { offset, .. } => offset,
                _ => 0,
            })
            .collect();
        assert_eq!(offsets, [1000, 1100, 1200, 1300, 1400]);
        assert!(out.iter().all(|e| e.is_key), "audio is always key");
    }

    #[test]
    fn a_corrupt_sample_count_cannot_run_past_the_box() {
        let tfhd = full(b"tfhd", 0, 0x20000, &words(&[1]));
        let trun = full(b"trun", 0, 0x100 | 0x200, &words(&[u32::MAX, 10, 4]));
        let moof = bx(b"moof", &bx(b"traf", &[tfhd, trun].concat()));
        let mut tracks = [track(1, 0, true)];
        let mut out = Vec::new();
        read_fragment(0, &moof[8..], 100_000, &mut tracks, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn oversized_64bit_box_and_implicit_trun_past_eof_do_not_panic_or_oom() {
        // 64-bit box header with u64::MAX size must terminate cleanly without `at + len` overflow.
        let mut huge_box = vec![0, 0, 0, 1, b't', b'r', b'a', b'f'];
        huge_box.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(boxes(&huge_box).is_empty());

        // Implicit trun (no per-sample fields) claiming u32::MAX samples on a 500-byte file must stay bounded.
        let tfhd = full(b"tfhd", 0, 0x20000 | 0x8 | 0x10, &words(&[1, 40, 100]));
        let trun = full(b"trun", 0, 0, &words(&[u32::MAX]));
        let moof = bx(b"moof", &bx(b"traf", &[tfhd, trun].concat()));
        let mut tracks = [track(1, 0, true)];
        let mut out = Vec::new();
        read_fragment(0, &moof[8..], 500, &mut tracks, &mut out);
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn trex_defaults_are_read_by_track() {
        let trex = |id: u32| full(b"trex", 0, 0, &words(&[id, 1, 1024, 0, 0x0200_0000]));
        let d = parse_mvex(&[trex(1), trex(2)].concat());
        assert_eq!(d.len(), 2);
        assert_eq!((d[1].0, d[1].1.duration, d[1].1.flags), (2, 1024, 0x0200_0000));
    }
}
