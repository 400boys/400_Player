//! MPEG transport stream demuxer (ISO/IEC 13818-1): 188-byte, 192-byte (M2TS) and 204-byte packets.
//!
//! * The streams come from the PAT and PMT, not from guesses: stream types and descriptors name the codec
//!   (MPEG-1/2/4 video, H.264, HEVC, MPEG audio, AAC/ADTS, AC-3, E-AC-3...).
//! * One pass over the file reassembles the PES packets of every elementary stream.
//!   - Audio PES payloads are cut into codec frames ([`rawaudio::scan_frames`]); each frame gets its own
//!     timestamp (PES PTS plus the samples before it), and a frame cut by a PES boundary is completed by the
//!     next PES of the same stream.
//!   - Video PES payloads are *not* copied into the index: an entry records where the PES starts and how far
//!     it spans, and the payload is gathered from the file when the packet is read
//!     ([`PacketPayload::Ts`]). A 4 GB recording therefore costs a few MB of index, not 4 GB of RAM.
//! * 33-bit PTS/DTS wrap-arounds are unwrapped; durations come from the decode-order timestamp deltas.
//! * Lost synchronisation (damaged or spliced recordings) is recovered by searching for the next run of
//!   packets that line up; packets flagged as erroneous or scrambled are ignored.

use std::collections::HashMap;

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, PacketPayload, StreamDesc, channel_layout_name};
use crate::error::{EngineError, Result};
use crate::rawaudio::{AudioFramer, AudioKind};

const WRAP: i64 = 1 << 33;
/// How much of the start of each video PES is kept to recognise key pictures and read stream parameters.
const HEAD: usize = 4096;
/// Safety cap on a single accumulated audio PES payload (guards against missing PUSI in corrupt TS files).
const MAX_AUDIO_PES: usize = 4 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Codec {
    Mpeg1Video,
    Mpeg2Video,
    Mpeg4Video,
    H264,
    Hevc,
    Vc1,
    /// MPEG audio / AAC / AC-3 / E-AC-3; the kind is known from the PMT or learnt from the first frame.
    Audio(Option<AudioKind>),
    /// Listed so that the player can refuse it by name.
    OtherAudio(&'static str),
}

impl Codec {
    fn is_video(self) -> bool {
        matches!(self, Self::Mpeg1Video | Self::Mpeg2Video | Self::Mpeg4Video | Self::H264 | Self::Hevc | Self::Vc1)
    }
}

/// `(packet size, position of the first 0x47)` of the transport stream at the start of `probe`.
pub(crate) fn detect_layout(probe: &[u8]) -> Option<(usize, usize)> {
    for size in [188usize, 192, 204] {
        for first in 0..size.min(probe.len().saturating_sub(size * 4)) {
            if (0..5).all(|k| probe.get(first + k * size) == Some(&0x47)) {
                return Some((size, first));
            }
        }
    }
    None
}

/// Position of the next place at or after `from` where several consecutive packets line up on 0x47.
fn resync(reader: &MediaReader, mut from: u64, packet_size: usize, file_len: u64) -> Option<u64> {
    const WINDOW: usize = 1 << 20;
    while from < file_len {
        let buf = reader.read_vec_at(from, WINDOW);
        if buf.is_empty() {
            return None;
        }
        for i in 0..buf.len() {
            if buf[i] != 0x47 {
                continue;
            }
            // Packets that fall inside the buffer must line up; near its end the next window decides.
            let lined_up = (1..4).all(|k| buf.get(i + k * packet_size).is_none_or(|&b| b == 0x47));
            let at_end = i + 3 * packet_size >= buf.len() && from + (buf.len() as u64) < file_len;
            if lined_up && !at_end {
                return Some(from + i as u64);
            }
        }
        // Overlap the windows by what a run needs, so that a run cut by the window end is found.
        from += (buf.len().saturating_sub(3 * packet_size + 1)).max(1) as u64;
    }
    None
}

/// The elementary-stream bytes of a PES gathered from `span` (the TS packets from its first to its last).
pub(crate) fn pes_payload(span: &[u8], pid: u16, packet_size: usize) -> Vec<u8> {
    if packet_size == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(span.len());
    let mut first = true;
    // `span` starts on the 0x47 of the first packet, and so does every `packet_size` bytes after it.
    for ts in span.chunks(packet_size) {
        let Some(body) = payload_of(ts, pid) else { continue };
        if first {
            first = false;
            out.extend_from_slice(pes_body(body).unwrap_or(&[]));
        } else {
            out.extend_from_slice(body);
        }
    }
    out
}

/// Payload bytes of one TS packet if it belongs to `pid` and carries any.
fn payload_of(ts: &[u8], pid: u16) -> Option<&[u8]> {
    if ts.len() < 5 || ts[0] != 0x47 || ts[1] & 0x80 != 0 || ts[3] & 0xC0 != 0 || (u16::from(ts[1] & 0x1F) << 8 | u16::from(ts[2])) != pid {
        return None;
    }
    let start = match (ts[3] >> 4) & 3 {
        1 => 4,
        3 => 5 + usize::from(ts[4]),
        _ => return None,
    };
    ts.get(start..188.min(ts.len()))
}

/// Skips the PES header of `body` (which must begin with the start code), returning the payload.
fn pes_body(body: &[u8]) -> Option<&[u8]> {
    if body.len() < 9 || body[..3] != [0, 0, 1] {
        return None;
    }
    body.get(9 + usize::from(body[8])..)
}

fn read_ts(b: &[u8]) -> Option<i64> {
    (b.len() >= 5).then(|| (i64::from(b[0] >> 1) & 7) << 30 | i64::from(b[1]) << 22 | (i64::from(b[2] >> 1) & 0x7F) << 15 | i64::from(b[3]) << 7 | (i64::from(b[4]) >> 1) & 0x7F)
}

/// Raw 33-bit `(pts, dts)` of a PES header.
fn pes_times(body: &[u8]) -> (Option<i64>, Option<i64>) {
    if body.len() < 14 || body[..3] != [0, 0, 1] {
        return (None, None);
    }
    let flags = body[7] >> 6;
    let pts = (flags & 2 != 0).then(|| read_ts(&body[9..14])).flatten();
    let dts = (flags == 3).then(|| body.get(14..19).and_then(read_ts)).flatten();
    (pts, dts)
}

struct Pes {
    /// File position of the 0x47 of the first packet, and of the last packet of the PES seen so far.
    start: u64,
    end: u64,
    pts: Option<i64>,
    dts: Option<i64>,
    random_access: bool,
    /// Payload: complete for audio, the first [`HEAD`] bytes for video.
    data: Vec<u8>,
}

type VideoGeometry = (u32, u32, Option<(u32, u32)>);

struct Es {
    pid: u16,
    codec: Codec,
    stream: usize,
    pes: Option<Pes>,
    /// Cuts the audio PES payloads into stamped frames.
    framer: AudioFramer,
    wraps: i64,
    last_raw: Option<i64>,
    geometry: Option<VideoGeometry>,
}

impl Es {
    fn new(pid: u16, codec: Codec, stream: usize) -> Self {
        let kind = match codec {
            Codec::Audio(kind) => kind,
            _ => None,
        };
        Self { pid, codec, stream, pes: None, framer: AudioFramer::new(kind), wraps: 0, last_raw: None, geometry: None }
    }

    /// Extends a raw 33-bit timestamp to a monotonic 64-bit one (small backward steps — B-frames — are kept).
    fn unwrap_ts(&mut self, raw: i64) -> i64 {
        if let Some(last) = self.last_raw {
            if raw + WRAP / 2 < last {
                self.wraps += 1;
            } else if raw > last + WRAP / 2 && self.wraps > 0 {
                self.wraps -= 1;
            }
        }
        self.last_raw = Some(raw);
        raw + self.wraps * WRAP
    }
}

struct Psi {
    buf: Vec<u8>,
    started: bool,
}

fn stream_codec(stream_type: u8, descriptors: &[u8]) -> Option<Codec> {
    let has = |tag: u8| {
        let mut d = descriptors;
        while d.len() >= 2 {
            let len = usize::from(d[1]);
            if d[0] == tag {
                return true;
            }
            d = d.get(2 + len..).unwrap_or(&[]);
        }
        false
    };
    let registration = |id: &[u8; 4]| {
        let mut d = descriptors;
        while d.len() >= 6 {
            let len = usize::from(d[1]);
            if d[0] == 0x05 && &d[2..6] == id {
                return true;
            }
            d = d.get(2 + len..).unwrap_or(&[]);
        }
        false
    };
    Some(match stream_type {
        0x01 => Codec::Mpeg1Video,
        0x02 => Codec::Mpeg2Video,
        0x10 => Codec::Mpeg4Video,
        0x1B => Codec::H264,
        0x24 => Codec::Hevc,
        0xEA => Codec::Vc1,
        0x03 | 0x04 => Codec::Audio(None),
        0x0F => Codec::Audio(Some(AudioKind::Aac)),
        0x11 => Codec::OtherAudio("aac_latm"),
        0x81 => Codec::Audio(Some(AudioKind::Ac3)),
        0x87 => Codec::Audio(Some(AudioKind::Eac3)),
        0x82 | 0x85 | 0x8A => Codec::Audio(Some(AudioKind::Dts)),
        0x06 if has(0x6A) || registration(b"AC-3") => Codec::Audio(Some(AudioKind::Ac3)),
        0x06 if has(0x7A) || registration(b"EAC3") => Codec::Audio(Some(AudioKind::Eac3)),
        0x06 if registration(b"DTS1") || registration(b"DTS2") || registration(b"DTS3") => Codec::Audio(Some(AudioKind::Dts)),
        _ => return None,
    })
}

/// Elementary streams `(type, pid, descriptors)` of a PMT section.
fn parse_pmt(sec: &[u8]) -> Vec<(u8, u16, Vec<u8>)> {
    let mut out = Vec::new();
    if sec.len() < 16 || sec[0] != 0x02 {
        return out;
    }
    let end = (3 + (usize::from(sec[1] & 0x0F) << 8 | usize::from(sec[2]))).min(sec.len()).saturating_sub(4);
    let mut at = 12 + (usize::from(sec[10] & 0x0F) << 8 | usize::from(sec[11]));
    while at + 5 <= end {
        let (ty, pid) = (sec[at], u16::from(sec[at + 1] & 0x1F) << 8 | u16::from(sec[at + 2]));
        let info = usize::from(sec[at + 3] & 0x0F) << 8 | usize::from(sec[at + 4]);
        out.push((ty, pid, sec.get(at + 5..at + 5 + info).unwrap_or(&[]).to_vec()));
        at += 5 + info;
    }
    out
}

/// The first program of a PAT section: `(program number, PMT pid)`.
fn parse_pat(sec: &[u8]) -> Option<(u16, u16)> {
    if sec.len() < 12 || sec[0] != 0 {
        return None;
    }
    let end = (3 + (usize::from(sec[1] & 0x0F) << 8 | usize::from(sec[2]))).min(sec.len()).saturating_sub(4);
    let mut at = 8;
    while at + 4 <= end {
        let (prog, pid) = (u16::from_be_bytes([sec[at], sec[at + 1]]), u16::from(sec[at + 2] & 0x1F) << 8 | u16::from(sec[at + 3]));
        if prog != 0 {
            return Some((prog, pid));
        }
        at += 4;
    }
    None
}

/// Appends a TS payload to a PSI section buffer; returns a complete section when there is one.
fn psi_push(psi: &mut Psi, pusi: bool, payload: &[u8]) -> Option<Vec<u8>> {
    if pusi {
        let pointer = usize::from(*payload.first()?);
        psi.buf.clear();
        psi.buf.extend_from_slice(payload.get(1 + pointer..)?);
        psi.started = true;
    } else if psi.started {
        if psi.buf.len().saturating_add(payload.len()) > 8192 {
            psi.buf.clear();
            psi.started = false;
            return None;
        }
        psi.buf.extend_from_slice(payload);
    } else {
        return None;
    }
    if psi.buf.len() >= 3 {
        let total = 3 + (usize::from(psi.buf[1] & 0x0F) << 8 | usize::from(psi.buf[2]));
        if psi.buf.len() >= total {
            psi.started = false;
            return Some(psi.buf[..total].to_vec());
        }
    }
    None
}

/// NAL unit types found in an Annex-B buffer.
fn nal_types(head: &[u8], hevc: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < head.len() {
        if head[i..i + 3] == [0, 0, 1] {
            out.push(if hevc { (head[i + 3] >> 1) & 0x3F } else { head[i + 3] & 0x1F });
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

/// Whether the start of a video PES holds a picture a decoder can start from.
fn is_key(codec: Codec, head: &[u8], random_access: bool) -> bool {
    match codec {
        // IDR picture, or a stream that flags random access and repeats its parameter sets there.
        Codec::H264 => {
            let t = nal_types(head, false);
            t.contains(&5) || random_access && t.contains(&7)
        }
        // IRAP pictures: BLA, IDR, CRA (types 16..=21) and reserved IRAP (22, 23).
        Codec::Hevc => nal_types(head, true).iter().any(|t| (16..=23).contains(t)),
        Codec::Mpeg1Video | Codec::Mpeg2Video => {
            // A sequence header precedes every GOP; otherwise an I picture (picture_coding_type 1).
            let mut i = 0;
            while i + 6 < head.len() {
                if head[i..i + 3] == [0, 0, 1] {
                    match head[i + 3] {
                        0xB3 => return true,
                        0x00 if (head[i + 5] >> 3) & 7 == 1 => return true,
                        _ => {}
                    }
                    i += 3;
                } else {
                    i += 1;
                }
            }
            false
        }
        Codec::Mpeg4Video => {
            // VOP start code followed by vop_coding_type 0 (I).
            head.windows(5).any(|w| w[..4] == [0, 0, 1, 0xB6] && w[4] >> 6 == 0)
        }
        _ => random_access,
    }
}

fn video_geometry(codec: Codec, head: &[u8]) -> Option<VideoGeometry> {
    match codec {
        Codec::H264 => rff_format::avc::find_sps_annexb(head).and_then(rff_format::avc::sps_dimensions).map(|(w, h)| (w, h, None)),
        Codec::Hevc => rff_format::hvc::find_nal_annexb(head, 33).and_then(rff_format::hvc::sps_dimensions).map(|(w, h)| (w, h, None)),
        Codec::Mpeg1Video | Codec::Mpeg2Video => {
            let at = head.windows(4).position(|w| w == [0, 0, 1, 0xB3])?;
            let h = &head[at + 4..];
            if h.len() < 4 {
                return None;
            }
            let (w, ht) = (u32::from(h[0]) << 4 | u32::from(h[1] >> 4), u32::from(h[1] & 0x0F) << 8 | u32::from(h[2]));
            let fps = match h[3] & 0x0F {
                1 => Some((24_000, 1001)),
                2 => Some((24, 1)),
                3 => Some((25, 1)),
                4 => Some((30_000, 1001)),
                5 => Some((30, 1)),
                6 => Some((50, 1)),
                7 => Some((60_000, 1001)),
                8 => Some((60, 1)),
                _ => None,
            };
            (w > 0 && ht > 0).then_some((w, ht, fps))
        }
        _ => None,
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

struct Indexer {
    es: Vec<Es>,
    by_pid: HashMap<u16, usize>,
    entries: Vec<(usize, PacketEntry)>,
    packet_size: usize,
}

impl Indexer {
    /// Finishes the PES in progress on elementary stream `i` and turns it into index entries.
    fn flush(&mut self, i: usize) {
        let packet_size = self.packet_size;
        let es = &mut self.es[i];
        let Some(pes) = es.pes.take() else { return };
        let pts = pes.pts.map(|p| es.unwrap_ts(p));
        // The DTS never follows the PTS: it is the PTS minus a non-negative distance, modulo the wrap.
        let dts = match (pes.pts, pes.dts, pts) {
            (Some(rp), Some(rd), Some(p)) => Some(p - (rp - rd).rem_euclid(WRAP)),
            (None, Some(rd), _) => Some(es.unwrap_ts(rd)),
            _ => None,
        };
        if es.codec.is_video() {
            if es.geometry.is_none() {
                es.geometry = video_geometry(es.codec, &pes.data);
            }
            let span = (pes.end - pes.start + packet_size as u64).min(u64::from(u32::MAX)) as u32;
            let entry = PacketEntry {
                stream_index: es.stream,
                pts: pts.or(dts),
                dts: dts.or(pts),
                duration: 0,
                is_key: is_key(es.codec, &pes.data, pes.random_access),
                payload: PacketPayload::Ts { offset: pes.start, span, pid: es.pid, packet_size: packet_size as u16 },
            };
            self.entries.push((i, entry));
            return;
        }
        let Codec::Audio(_) = es.codec else { return };

        // Audio: cut into frames, each with its own time.
        for f in es.framer.push(&pes.data, pts) {
            if f.extends_previous {
                if let Some((_, last)) = self.entries.last_mut().filter(|(j, _)| *j == i)
                    && let PacketPayload::Inline(v) = &mut last.payload
                {
                    v.extend_from_slice(&f.data);
                }
                continue;
            }
            self.entries.push((i, PacketEntry::inline(es.stream, f.time, f.time, f.ticks, true, f.data)));
        }
    }
}

/// Reads a transport stream, indexing every packet of the first program.
pub(crate) fn parse(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let file_len = reader.len();
    let probe = reader.read_vec_at(0, 8192);
    let (packet_size, first_sync) = detect_layout(&probe).ok_or_else(|| EngineError::Open { input: src.to_owned(), reason: "no MPEG-TS packet sync".into() })?;

    let mut ix = Indexer { es: Vec::new(), by_pid: HashMap::new(), entries: Vec::new(), packet_size };
    let mut pat_psi = Psi { buf: Vec::new(), started: false };
    let mut pmt_psi = Psi { buf: Vec::new(), started: false };
    let mut pmt_pid: Option<u16> = None;
    let mut streams: Vec<StreamDesc> = Vec::new();

    let chunk_bytes = ((4 << 20) / packet_size) * packet_size;
    // Packets start at the 0x47 (an M2TS packet's 4-byte timestamp precedes it and is not needed).
    let mut pos = first_sync as u64;
    while pos + packet_size as u64 <= file_len {
        let buf = reader.read_vec_at(pos, chunk_bytes);
        if buf.len() < packet_size {
            break;
        }
        let mut lost_at = None;
        let mut used = 0u64;
        for (n, raw) in buf.chunks_exact(packet_size).enumerate() {
            let at = pos + (n * packet_size) as u64;
            if raw[0] != 0x47 {
                lost_at = Some(at);
                break;
            }
            used = ((n + 1) * packet_size) as u64;
            let ts = &raw[..188];
            if ts[1] & 0x80 != 0 || ts[3] & 0xC0 != 0 {
                continue; // transport error, or scrambled: nothing usable in the payload
            }
            let pusi = ts[1] & 0x40 != 0;
            let pid = u16::from(ts[1] & 0x1F) << 8 | u16::from(ts[2]);
            let afc = (ts[3] >> 4) & 3;
            let random_access = afc == 3 && ts[4] > 0 && ts[5] & 0x40 != 0;
            let payload = match afc {
                1 => Some(&ts[4..]),
                3 => ts.get(5 + usize::from(ts[4])..),
                _ => None,
            };
            let Some(payload) = payload.filter(|p| !p.is_empty()) else { continue };

            if pid == 0 && pmt_pid.is_none() {
                if let Some(sec) = psi_push(&mut pat_psi, pusi, payload) {
                    pmt_pid = parse_pat(&sec).map(|(_, pid)| pid);
                }
                continue;
            }
            if Some(pid) == pmt_pid && streams.is_empty() {
                if let Some(sec) = psi_push(&mut pmt_psi, pusi, payload) {
                    for (ty, es_pid, desc) in parse_pmt(&sec) {
                        let Some(codec) = stream_codec(ty, &desc) else { continue };
                        let index = streams.len();
                        let (kind, name) = match codec {
                            Codec::Mpeg1Video => (MediaKind::Video, "mpeg1video"),
                            Codec::Mpeg2Video => (MediaKind::Video, "mpeg2video"),
                            Codec::Mpeg4Video => (MediaKind::Video, "mpeg4"),
                            Codec::H264 => (MediaKind::Video, "h264"),
                            Codec::Hevc => (MediaKind::Video, "hevc"),
                            Codec::Vc1 => (MediaKind::Video, "vc1"),
                            Codec::Audio(k) => (MediaKind::Audio, k.map_or("mp2", AudioKind::codec_name)),
                            Codec::OtherAudio(n) => (MediaKind::Audio, n),
                        };
                        streams.push(StreamDesc { index, kind, codec: name.into(), time_base: (1, 90_000), ..Default::default() });
                        ix.by_pid.insert(es_pid, ix.es.len());
                        ix.es.push(Es::new(es_pid, codec, index));
                    }
                }
                continue;
            }
            let Some(&i) = ix.by_pid.get(&pid) else { continue };
            let video = ix.es[i].codec.is_video();
            if pusi {
                ix.flush(i);
                if payload.len() >= 9 && payload[..3] == [0, 0, 1] {
                    let (pts, dts) = pes_times(payload);
                    let body = pes_body(payload).unwrap_or(&[]);
                    let keep = if video { HEAD } else { MAX_AUDIO_PES };
                    ix.es[i].pes = Some(Pes { start: at, end: at, pts, dts, random_access, data: body[..body.len().min(keep)].to_vec() });
                }
            } else if let Some(p) = ix.es[i].pes.as_mut() {
                p.random_access |= random_access;
                p.end = at;
                let limit = if video { HEAD } else { MAX_AUDIO_PES };
                let room = limit.saturating_sub(p.data.len());
                p.data.extend_from_slice(&payload[..payload.len().min(room)]);
            }
        }
        match lost_at {
            Some(at) => match resync(&reader, at + 1, packet_size, file_len) {
                Some(next) => pos = next,
                None => break,
            },
            None => pos += used,
        }
    }
    for i in 0..ix.es.len() {
        ix.flush(i);
    }
    if streams.is_empty() {
        return Err(EngineError::Open { input: src.to_owned(), reason: "MPEG-TS has no program map with a known stream".into() });
    }
    if ix.entries.is_empty() {
        return Err(EngineError::Open { input: src.to_owned(), reason: "MPEG-TS stream has no decodable PES packets".into() });
    }

    let mut entries: Vec<PacketEntry> = Vec::with_capacity(ix.entries.len());
    let mut by_stream: HashMap<usize, Vec<usize>> = HashMap::new();
    for (k, (i, e)) in ix.entries.into_iter().enumerate() {
        by_stream.entry(i).or_default().push(k);
        entries.push(e);
    }
    // Duration of a video packet: the decode-order timestamp step to the next one.
    for (i, idxs) in &by_stream {
        if !ix.es[*i].codec.is_video() {
            continue;
        }
        let mut step = 0;
        let mut steps = Vec::new();
        for w in idxs.windows(2) {
            if let (Some(a), Some(b)) = (entries[w[0]].dts, entries[w[1]].dts)
                && b > a
            {
                step = b - a;
                steps.push(step);
            }
            entries[w[0]].duration = step;
        }
        let typical = if steps.is_empty() {
            3600
        } else {
            steps.sort_unstable();
            steps[steps.len() / 2]
        };
        for &k in idxs {
            if entries[k].duration == 0 {
                entries[k].duration = typical;
            }
        }
        if let Some(&l) = idxs.last() {
            entries[l].duration = typical;
        }
        let st = &mut streams[ix.es[*i].stream];
        if let Some((w, h, fps)) = ix.es[*i].geometry {
            st.width = w;
            st.height = h;
            st.fps = fps;
        }
        if st.fps.is_none() && typical > 0 {
            let g = gcd(90_000, typical as u64);
            st.fps = Some(((90_000 / g) as u32, (typical as u64 / g) as u32));
        }
    }
    for es in &ix.es {
        if matches!(es.codec, Codec::Audio(_)) {
            let st = &mut streams[es.stream];
            st.channels = es.framer.channels;
            st.channel_layout = channel_layout_name(es.framer.channels);
            st.sample_rate = es.framer.sample_rate;
            if let Some(k) = es.framer.kind() {
                st.codec = k.codec_name().into();
            }
        }
    }

    let (mut earliest, mut latest): (Option<i64>, Option<i64>) = (None, None);
    for e in &entries {
        if let Some(p) = e.pts {
            earliest = Some(earliest.map_or(p, |x| x.min(p)));
            let end = p + e.duration;
            latest = Some(latest.map_or(end, |x| x.max(end)));
        }
    }
    let start_ticks = earliest.unwrap_or(0);
    let duration = latest.map(|l| (l - start_ticks).max(0) as f64 / 90_000.0).filter(|d| *d > 0.0);
    Ok(ContainerInput {
        format_name: "mpegts".into(),
        duration,
        start_time: start_ticks as f64 / 90_000.0,
        bit_rate: duration.map(|d| (file_len as f64 * 8.0 / d) as u64),
        size_bytes: Some(file_len),
        seekable: true,
        metadata: Vec::new(),
        chapters: Vec::new(),
        streams,
        cover_art_bytes: None,
        program_stream_seek: false,
        reader,
        entries,
        cursor: 0,
        mkv_state: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_packet(pid: u16, pusi: bool, cc: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() <= 184);
        let mut p = vec![0x47, (u8::from(pusi) << 6) | (pid >> 8) as u8, pid as u8];
        if payload.len() == 184 {
            p.push(0x10 | cc);
        } else {
            // Stuff with an adaptation field.
            p.push(0x30 | cc);
            let stuff = 183 - payload.len();
            p.push(stuff as u8);
            if stuff > 0 {
                p.push(0);
                p.extend(std::iter::repeat_n(0xFF, stuff - 1));
            }
        }
        p.extend_from_slice(payload);
        assert_eq!(p.len(), 188);
        p
    }

    fn pts_field(prefix: u8, t: i64) -> [u8; 5] {
        [(prefix << 4) | (((t >> 30) as u8 & 7) << 1) | 1, (t >> 22) as u8, (((t >> 15) as u8 & 0x7F) << 1) | 1, (t >> 7) as u8, (((t as u8) & 0x7F) << 1) | 1]
    }

    fn pes(stream_id: u8, pts: i64, dts: Option<i64>, es: &[u8]) -> Vec<u8> {
        let mut h = vec![0, 0, 1, stream_id, 0, 0, 0x80, if dts.is_some() { 0xC0 } else { 0x80 }, if dts.is_some() { 10 } else { 5 }];
        h.extend_from_slice(&pts_field(if dts.is_some() { 3 } else { 2 }, pts));
        if let Some(d) = dts {
            h.extend_from_slice(&pts_field(1, d));
        }
        h.extend_from_slice(es);
        h
    }

    fn section(table_id: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![table_id, 0xB0 | ((body.len() + 4) >> 8) as u8, (body.len() + 4) as u8];
        s.extend_from_slice(body);
        s.extend_from_slice(&[0; 4]); // CRC is not checked
        let mut out = vec![0]; // pointer_field
        out.extend_from_slice(&s);
        out
    }

    fn packets(pid: u16, data: &[u8], cc: &mut u8) -> Vec<u8> {
        let mut out = Vec::new();
        for (k, chunk) in data.chunks(184).enumerate() {
            out.extend(ts_packet(pid, k == 0, *cc & 15, chunk));
            *cc += 1;
        }
        out
    }

    #[test]
    fn layout_is_detected_for_188_and_192_byte_packets() {
        let p = ts_packet(0, true, 0, &[0; 184]);
        let plain: Vec<u8> = (0..6).flat_map(|_| p.clone()).collect();
        assert_eq!(detect_layout(&plain), Some((188, 0)));
        let m2ts: Vec<u8> = (0..6).flat_map(|_| [vec![0u8; 4], p.clone()].concat()).collect();
        assert_eq!(detect_layout(&m2ts), Some((192, 4)));
        assert_eq!(detect_layout(&[0u8; 2000]), None);
        let shifted = [vec![1u8, 2, 3], plain].concat();
        assert_eq!(detect_layout(&shifted), Some((188, 3)));
    }

    #[test]
    fn pes_times_and_wraparound() {
        let p = pes(0xE0, 90_000 * 5 + 7, Some(90_000 * 5 - 3600), &[1, 2]);
        assert_eq!(pes_times(&p), (Some(450_007), Some(446_400)));
        assert_eq!(pes_times(&pes(0xC0, 33, None, &[9])), (Some(33), None));
        let mut es = Es::new(1, Codec::H264, 0);
        assert_eq!(es.unwrap_ts(WRAP - 10), WRAP - 10);
        assert_eq!(es.unwrap_ts(5), WRAP + 5, "the counter wrapped");
        assert_eq!(es.unwrap_ts(WRAP - 110), WRAP - 110, "a B-frame stamped just before the wrap stays before it");
        assert_eq!(es.unwrap_ts(20), WRAP + 20, "and the stream carries on after it");
    }

    #[test]
    fn a_ts_with_pat_pmt_video_and_audio_is_indexed() {
        let mut cc = [0u8; 4];
        let mut file = Vec::new();
        // PAT: program 1 -> PMT pid 0x100.
        file.extend(packets(0, &section(0, &[0, 1, 0xC1, 0, 0, 0, 1, 0xE1, 0x00]), &mut cc[0]));
        // PMT: H.264 on 0x101, ADTS AAC on 0x102.
        let pmt = [0, 1, 0xC1, 0, 0, 0xE1, 0x01, 0xF0, 0, 0x1B, 0xE1, 0x01, 0xF0, 0, 0x0F, 0xE1, 0x02, 0xF0, 0];
        file.extend(packets(0x100, &section(2, &pmt), &mut cc[1]));
        // Video PES 1: AUD + SPS-less IDR (type 5); PES 2: non-IDR slice (type 1).
        let idr = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 0];
        let p_frame = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x41, 0x9A, 0, 0];
        let mut cc_v = 0u8;
        let mut cc_a = 0u8;
        file.extend(packets(0x101, &pes(0xE0, 126_000, Some(122_400), &idr), &mut cc_v));
        // Two ADTS frames (AAC-LC 48 kHz stereo, 20 bytes each) in one audio PES.
        let adts = |len: usize| {
            let mut f = vec![0xFF, 0xF1, 0x4C, 0x80 | ((len >> 11) & 3) as u8, (len >> 3) as u8, ((len & 7) << 5) as u8 | 0x1F, 0xFC];
            f.resize(len, 0x11);
            f
        };
        file.extend(packets(0x102, &pes(0xC0, 126_000, None, &[adts(20), adts(20)].concat()), &mut cc_a));
        file.extend(packets(0x101, &pes(0xE0, 129_600, Some(126_000), &p_frame), &mut cc_v));
        let c = parse(MediaReader::Memory(std::sync::Arc::new(file)), "t").expect("parses");
        assert_eq!(c.streams.len(), 2);
        assert_eq!((c.streams[0].kind, c.streams[0].codec.as_str()), (MediaKind::Video, "h264"));
        assert_eq!((c.streams[1].codec.as_str(), c.streams[1].sample_rate, c.streams[1].channels), ("aac", 48_000, 2));
        let video: Vec<_> = c.entries.iter().filter(|e| e.stream_index == 0).collect();
        assert_eq!(video.len(), 2);
        assert_eq!((video[0].pts, video[0].dts, video[0].is_key), (Some(126_000), Some(122_400), true));
        assert_eq!((video[1].pts, video[1].is_key, video[0].duration), (Some(129_600), false, 3600));
        let audio: Vec<_> = c.entries.iter().filter(|e| e.stream_index == 1).collect();
        assert_eq!(audio.len(), 2, "one entry per ADTS frame");
        assert_eq!((audio[0].pts, audio[1].pts), (Some(126_000), Some(126_000 + 1024 * 90_000 / 48_000)));
        assert!((c.start_time - 126_000.0 / 90_000.0).abs() < 1e-9);
        // The video payload is gathered lazily from the file and matches the PES payload.
        let mut c = c;
        let mut first = None;
        while let Some(p) = c.read_packet() {
            if p.stream() == 0 && first.is_none() {
                first = Some(p.data().to_vec());
            }
        }
        assert_eq!(first.as_deref(), Some(&idr[..]));
    }
}
