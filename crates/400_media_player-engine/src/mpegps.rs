//! MPEG program stream demuxer (ISO/IEC 13818-1 §2.5 and the ISO/IEC 11172-1 system stream): `.mpg`, `.vob`,
//! `.m2p`, VCD/SVCD/DVD-style files.
//!
//! * Pack headers, system headers and padding are skipped by their lengths; PES packets of both syntaxes
//!   (MPEG-2 with flags, MPEG-1 with stuffing and optional STD buffer field) give their timestamps.
//! * Video elementary streams are cut into *pictures* (access units) at `sequence_header`,
//!   `group_of_pictures_header` and `picture_start_code`, whatever the PES packetisation: PES packets of
//!   2 KB rarely line up with pictures, and the player needs one picture per packet. The two fields of an
//!   interlaced field-coded frame stay together. The bytes of a picture are not copied into the index: an
//!   entry lists the file ranges ([`PacketPayload::Segments`]) and the bytes are gathered when it is read.
//! * A PES timestamp names the first picture that begins in that PES. Pictures without one are timed from
//!   the nearest picture of the same GOP that has one, through `temporal_reference` (the display position
//!   inside the GOP) and the frame rate of the sequence header.
//! * MPEG audio and AC-3 (private stream 1, with the DVD sub-stream header) are cut into frames with their own
//!   timestamps ([`AudioFramer`]). DTS and DVD LPCM are listed so that the player refuses them by name.

use std::collections::HashMap;

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, PacketPayload, StreamDesc, channel_layout_name};
use crate::error::{EngineError, Result};
use crate::rawaudio::{AudioFramer, AudioKind};

const TICKS: i64 = 90_000;

/// Whether a stream starts like a program stream (a pack header, or the start of a PES packet).
pub(crate) fn detect(probe: &[u8]) -> bool {
    probe.starts_with(&[0, 0, 1, 0xBA])
}

/// Bytes of a read range, as one buffer: the concatenation of the file ranges `segments`.
pub(crate) fn gather(reader: &MediaReader, segments: &[(u64, u32)]) -> Vec<u8> {
    const MAX_GATHER_BYTES: usize = 64 << 20;
    let total = segments.iter().try_fold(0usize, |acc, &(_, n)| acc.checked_add(n as usize)).unwrap_or(MAX_GATHER_BYTES).min(MAX_GATHER_BYTES);
    let mut out = Vec::with_capacity(total);
    for &(offset, len) in segments {
        let remain = MAX_GATHER_BYTES.saturating_sub(out.len());
        if remain == 0 {
            break;
        }
        out.extend_from_slice(&reader.read_vec_at(offset, (len as usize).min(remain)));
    }
    out
}

/// A sliding view over the file, so that the parser can look a few bytes ahead cheaply.
pub(crate) struct Window<'a> {
    reader: &'a MediaReader,
    start: u64,
    buf: Vec<u8>,
    file_len: u64,
}

impl<'a> Window<'a> {
    pub(crate) fn new(reader: &'a MediaReader) -> Self {
        Self { reader, start: 0, buf: Vec::new(), file_len: reader.len() }
    }

    /// Up to `n` bytes at `pos` (fewer at the end of the file).
    pub(crate) fn get(&mut self, pos: u64, n: usize) -> &[u8] {
        let have_end = self.start.saturating_add(self.buf.len() as u64);
        if pos < self.start || (pos.saturating_add(n as u64) > have_end && have_end < self.file_len) {
            self.buf = self.reader.read_vec_at(pos, n.max(1 << 20));
            self.start = pos;
        }
        let off = (pos.saturating_sub(self.start) as usize).min(self.buf.len());
        &self.buf[off..off.saturating_add(n).min(self.buf.len())]
    }

    /// Position of the next `00 00 01 xx` at or after `from` for which `wanted(xx)`.
    fn next_start_code(&mut self, mut from: u64, wanted: impl Fn(u8) -> bool) -> Option<u64> {
        while from + 4 <= self.file_len {
            let chunk = self.get(from, 1 << 16).to_vec();
            if chunk.len() < 4 {
                return None;
            }
            if let Some(i) = chunk.windows(4).position(|w| w[..3] == [0, 0, 1] && wanted(w[3])) {
                return Some(from + i as u64);
            }
            from += (chunk.len() - 3) as u64;
        }
        None
    }
}

fn read_ts(b: &[u8]) -> Option<i64> {
    (b.len() >= 5).then(|| (i64::from(b[0] >> 1) & 7) << 30 | i64::from(b[1]) << 22 | (i64::from(b[2] >> 1) & 0x7F) << 15 | i64::from(b[3]) << 7 | (i64::from(b[4]) >> 1) & 0x7F)
}

/// `(pts, dts, header length)` of a PES packet body (the bytes after the 6-byte start code and length),
/// in either syntax. `None` when it is not a PES header this parser understands.
fn pes_header(body: &[u8]) -> Option<(Option<i64>, Option<i64>, usize)> {
    let first = *body.first()?;
    if first >> 6 == 2 {
        // MPEG-2: marker, flags, header data length.
        let (flags, len) = (*body.get(1)? >> 6, usize::from(*body.get(2)?));
        let pts = (flags & 2 != 0).then(|| body.get(3..8).and_then(read_ts)).flatten();
        let dts = (flags == 3).then(|| body.get(8..13).and_then(read_ts)).flatten();
        return Some((pts, dts, 3 + len));
    }
    // MPEG-1: stuffing, optional STD buffer size, then PTS, PTS+DTS or a lone 0x0F.
    let mut i = 0;
    while *body.get(i)? == 0xFF {
        i += 1;
    }
    if body[i] >> 6 == 1 {
        i += 2;
    }
    match *body.get(i)? >> 4 {
        2 => Some((body.get(i..i + 5).and_then(read_ts), None, i + 5)),
        3 => Some((body.get(i..i + 5).and_then(read_ts), body.get(i + 5..i + 10).and_then(read_ts), i + 10)),
        0 if body[i] == 0x0F => Some((None, None, i + 1)),
        _ => None,
    }
}

/// Frame rate of `frame_rate_code` in a sequence header (MPEG-1 and MPEG-2 share the table).
fn frame_rate(code: u8) -> Option<(u32, u32)> {
    Some(match code {
        1 => (24_000, 1001),
        2 => (24, 1),
        3 => (25, 1),
        4 => (30_000, 1001),
        5 => (30, 1),
        6 => (50, 1),
        7 => (60_000, 1001),
        8 => (60, 1),
        _ => return None,
    })
}

#[derive(Default)]
struct OpenAu {
    segments: Vec<(u64, u32)>,
    has_picture: bool,
    /// A sequence or GOP header begins this unit: `temporal_reference` restarts here.
    new_gop: bool,
    pts: Option<i64>,
    tref: Option<u16>,
    coding_type: u8,
    /// The picture is the first field of a frame coded as two field pictures, whose second field is still to come.
    first_field: bool,
    second_field_seen: bool,
}

struct Au {
    segments: Box<[(u64, u32)]>,
    pts: Option<i64>,
    tref: Option<u16>,
    coding_type: u8,
    new_gop: bool,
}

/// Bytes kept from the end of a payload to find start codes (and read what follows them) across PES packets.
const LOOKAHEAD: usize = 7;

#[derive(Default)]
struct VideoAsm {
    open: Option<OpenAu>,
    /// Last bytes of the previous payload (contiguous in the file at `tail_at`), with the timestamp of that PES
    /// and whether one of its pictures already claimed it.
    tail: Vec<u8>,
    tail_at: u64,
    tail_pts: Option<i64>,
    tail_claimed: bool,
    aus: Vec<Au>,
    saw_extension: bool,
    geometry: Option<(u32, u32)>,
    fps_code: Option<u8>,
    aspect_code: Option<u8>,
}

/// Removes the last `n` bytes from a list of file ranges, returning them.
fn take_tail(segments: &mut Vec<(u64, u32)>, mut n: u32) -> Vec<(u64, u32)> {
    let mut moved = Vec::new();
    while n > 0 {
        let Some(&(offset, len)) = segments.last() else { break };
        let cut = n.min(len);
        moved.push((offset + u64::from(len - cut), cut));
        n -= cut;
        if cut == len {
            segments.pop();
        } else if let Some(last) = segments.last_mut() {
            last.1 -= cut;
        }
    }
    moved.reverse();
    moved
}

/// Where a scan stands: the payload being scanned and the bytes kept from the previous one.
struct Scan {
    /// File offset of the payload.
    at: u64,
    /// Length of the carried-over bytes in front of the payload in the scan buffer.
    carried: usize,
    /// Payload bytes not yet in any unit start here.
    cursor: isize,
}

impl VideoAsm {
    fn close(&mut self) {
        if let Some(au) = self.open.take()
            && au.has_picture
        {
            self.aus.push(Au { segments: au.segments.into_boxed_slice(), pts: au.pts, tref: au.tref, coding_type: au.coding_type, new_gop: au.new_gop });
        }
    }

    /// Feeds the payload of one PES packet, which is the file range starting at `at`.
    fn push(&mut self, at: u64, payload: &[u8], pes_pts: Option<i64>) {
        self.scan(at, payload, pes_pts, false);
    }

    /// Ends the stream: the units begun in the last bytes are completed and the open unit is closed.
    fn finish(&mut self) {
        self.scan(0, &[], None, true);
        self.close();
    }

    fn scan(&mut self, at: u64, payload: &[u8], pes_pts: Option<i64>, last: bool) {
        let mut buf = std::mem::take(&mut self.tail);
        let mut sc = Scan { at, carried: buf.len(), cursor: 0 };
        buf.extend_from_slice(payload);
        // Start codes near the end wait for the next payload, so that the bytes that follow them are there.
        let limit = buf.len().saturating_sub(if last { 3 } else { LOOKAHEAD });
        let (mut claimed_tail, mut claimed_here) = (self.tail_claimed, false);
        for j in 0..limit {
            if buf[j..j + 3] != [0, 0, 1] {
                continue;
            }
            let code = buf[j + 3];
            let at_j = j as isize - sc.carried as isize;
            let after = &buf[j + 4..];
            // The timestamp of a picture is the one of the PES in which its start code begins.
            let (ev_pts, claimed) = if at_j < 0 { (self.tail_pts, &mut claimed_tail) } else { (pes_pts, &mut claimed_here) };
            match code {
                0xB3 | 0xB8 => {
                    if code == 0xB3 && after.len() >= 4 {
                        let (w, h) = (u32::from(after[0]) << 4 | u32::from(after[1] >> 4), u32::from(after[1] & 0x0F) << 8 | u32::from(after[2]));
                        if w > 0 && h > 0 {
                            self.geometry = Some((w, h));
                            self.aspect_code = Some(after[3] >> 4);
                            self.fps_code = Some(after[3] & 0x0F);
                        }
                    }
                    if self.open.as_ref().is_none_or(|o| o.has_picture) {
                        self.cut(&mut sc, at_j);
                    }
                    if let Some(o) = self.open.as_mut() {
                        o.new_gop = true;
                    }
                }
                0x00 => {
                    let second_field = self.open.as_ref().is_some_and(|o| o.has_picture && o.first_field);
                    if second_field {
                        // Second field of a frame coded as two field pictures: the same unit.
                        if let Some(o) = self.open.as_mut() {
                            o.first_field = false;
                            o.second_field_seen = true;
                        }
                    } else {
                        if self.open.as_ref().is_none_or(|o| o.has_picture) {
                            self.cut(&mut sc, at_j);
                        }
                        if let Some(o) = self.open.as_mut() {
                            o.has_picture = true;
                            if after.len() >= 2 {
                                o.tref = Some(u16::from(after[0]) << 2 | u16::from(after[1] >> 6));
                                o.coding_type = (after[1] >> 3) & 7;
                            }
                            if !*claimed {
                                o.pts = ev_pts;
                            }
                        }
                    }
                    *claimed = true;
                }
                0xB5 => match after.first().map(|b| b >> 4) {
                    Some(1) => self.saw_extension = true,
                    // Picture coding extension: `picture_structure` 1 or 2 is one field of a frame.
                    Some(8) if after.len() >= 3 => {
                        let structure = after[2] & 3;
                        if let Some(o) = self.open.as_mut().filter(|o| o.has_picture && !o.second_field_seen) {
                            o.first_field = structure == 1 || structure == 2;
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        // The rest of the payload belongs to the open unit (before the first header there is none).
        if let Some(o) = self.open.as_mut() {
            let from = sc.cursor.max(0) as usize;
            if from < payload.len() {
                o.segments.push((at + from as u64, (payload.len() - from) as u32));
            }
        }
        let keep = payload.len().min(LOOKAHEAD);
        self.tail = payload[payload.len() - keep..].to_vec();
        self.tail_at = at + (payload.len() - keep) as u64;
        self.tail_pts = pes_pts;
        self.tail_claimed = claimed_here;
    }

    /// Ends the open unit (if any) at payload index `at_j` (negative: the start code began in the carried
    /// bytes) and opens an empty one there.
    fn cut(&mut self, sc: &mut Scan, at_j: isize) {
        let mut moved = Vec::new();
        match self.open.as_mut() {
            Some(o) if at_j >= 0 => {
                let (from, to) = (sc.cursor.max(0) as usize, at_j as usize);
                if to > from {
                    o.segments.push((sc.at + from as u64, (to - from) as u32));
                }
            }
            Some(o) => moved = take_tail(&mut o.segments, (-at_j) as u32),
            // No unit yet: the bytes of the start code that lie in the previous payload come from its tail.
            None if at_j < 0 => moved.push((self.tail_at + (sc.carried as isize + at_j) as u64, (-at_j) as u32)),
            None => {}
        }
        self.close();
        sc.cursor = at_j.max(0);
        self.open = Some(OpenAu { segments: moved, ..Default::default() });
    }
}

struct AudioStream {
    framer: AudioFramer,
    /// Bytes of each PES payload to skip (the private-stream sub-stream header).
    skip: usize,
    /// Declared codec for streams that are listed but not decoded.
    other: Option<&'static str>,
}

enum Elementary {
    Video(Box<VideoAsm>),
    Audio(AudioStream),
}

struct Track {
    stream: usize,
    elementary: Elementary,
}

/// Reads a program stream.
pub(crate) fn parse(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let file_len = reader.len();
    let mut w = Window::new(&reader);
    let mut streams: Vec<StreamDesc> = Vec::new();
    let mut tracks: HashMap<u16, Track> = HashMap::new();
    // Audio frames and, once the pictures are timed, video units, each with the file position of its first
    // byte so that the index can be put in file order.
    let mut entries: Vec<(u64, PacketEntry)> = Vec::new();

    let mut pos = w.next_start_code(0, |c| c >= 0xB9).unwrap_or(0);
    while pos + 4 <= file_len {
        let mut h = [0u8; 6];
        let got = w.get(pos, 6);
        if got.len() < 4 {
            break;
        }
        h[..got.len()].copy_from_slice(got);
        if h[..3] != [0, 0, 1] {
            match w.next_start_code(pos + 1, |c| c >= 0xB9) {
                Some(p) => pos = p,
                None => break,
            }
            continue;
        }
        let sid = h[3];
        let len16 = u64::from(u16::from_be_bytes([h[4], h[5]]));
        match sid {
            0xBA => {
                let b = w.get(pos + 4, 10);
                if b.len() < 10 {
                    break;
                }
                pos += if b[0] >> 6 == 1 { 14 + u64::from(b[9] & 7) } else { 12 };
            }
            0xB9 => pos += 4,
            0xBB | 0xBC | 0xBE | 0xBF | 0xF0..=0xFF => pos += 6 + len16,
            0xBD | 0xC0..=0xEF => {
                // Packet end: by its length, or (unbounded video PES) by the next pack/PES start code.
                let end = if len16 > 0 { pos + 6 + len16 } else { w.next_start_code(pos + 6, |c| c >= 0xBA).unwrap_or(file_len) };
                let end = end.min(file_len);
                let body = w.get(pos + 6, 40.min((end - pos - 6.min(end - pos)) as usize)).to_vec();
                let next = end;
                if let Some((pts, _dts, hlen)) = pes_header(&body) {
                    let payload_at = pos + 6 + hlen as u64;
                    if payload_at < end {
                        const CHUNK: u64 = 256 * 1024;
                        if (0xE0..=0xEF).contains(&sid) && end - payload_at > CHUNK {
                            // Stream large unbounded video PES packets in chunks to keep RAM bounded.
                            let mut cur = payload_at;
                            let mut first_pts = pts;
                            while cur < end {
                                let take = (end - cur).min(CHUNK) as usize;
                                let payload = w.get(cur, take).to_vec();
                                if payload.is_empty() {
                                    break;
                                }
                                feed(&mut streams, &mut tracks, &mut entries, sid, cur, &payload, first_pts.take());
                                cur += payload.len() as u64;
                            }
                        } else {
                            let take = (end - payload_at).min(4 << 20) as usize;
                            let payload = w.get(payload_at, take).to_vec();
                            feed(&mut streams, &mut tracks, &mut entries, sid, payload_at, &payload, pts);
                        }
                    }
                }
                pos = next;
            }
            _ => pos += 4,
        }
    }
    for track in tracks.values_mut() {
        if let Elementary::Video(v) = &mut track.elementary {
            v.finish();
        }
    }
    if tracks.is_empty() {
        return Err(EngineError::Open { input: src.to_owned(), reason: "MPEG-PS stream has no valid PES packets".into() });
    }

    // Pictures: timestamps, then entries.
    let mut keys: Vec<u16> = tracks.keys().copied().collect();
    keys.sort_unstable();
    let mut dropped = Vec::new();
    for key in keys {
        let track = &tracks[&key];
        let Elementary::Video(v) = &track.elementary else { continue };
        if v.aus.is_empty() {
            dropped.push(track.stream);
            continue;
        }
        let frame = v.fps_code.and_then(frame_rate);
        let dur = frame.map_or(3600, |(n, d)| (TICKS * i64::from(d) / i64::from(n)).max(1));
        let st = &mut streams[track.stream];
        st.codec = if v.saw_extension { "mpeg2video" } else { "mpeg1video" }.into();
        if let Some((width, height)) = v.geometry {
            st.width = width;
            st.height = height;
        }
        st.fps = frame;
        let times = picture_times(&v.aus, dur);
        for (au, pts) in v.aus.iter().zip(times) {
            let first = au.segments.first().map_or(0, |s| s.0);
            entries.push((
                first,
                PacketEntry { stream_index: track.stream, pts, dts: pts, duration: dur, is_key: au.coding_type == 1, payload: PacketPayload::Segments(au.segments.clone()) },
            ));
        }
    }
    // Streams without any data (a non-MPEG video, an empty audio stream) disappear, the others are renumbered.
    let mut used: HashMap<usize, usize> = HashMap::new();
    for old in 0..streams.len() {
        let has_entries = entries.iter().any(|(_, e)| e.stream_index == old);
        let listed_only = tracks.values().any(|t| t.stream == old && matches!(&t.elementary, Elementary::Audio(a) if a.other.is_some()));
        if (has_entries || listed_only) && !dropped.contains(&old) {
            used.insert(old, used.len());
        }
    }
    let mut streams: Vec<StreamDesc> = streams
        .into_iter()
        .enumerate()
        .filter_map(|(old, mut st)| {
            used.get(&old).map(|&n| {
                st.index = n;
                st
            })
        })
        .collect();
    entries.retain_mut(|(_, e)| match used.get(&e.stream_index) {
        Some(&n) => {
            e.stream_index = n;
            true
        }
        None => false,
    });
    for track in tracks.values() {
        let (Some(&n), Elementary::Audio(a)) = (used.get(&track.stream), &track.elementary) else { continue };
        let st = &mut streams[n];
        if a.other.is_none() {
            st.channels = a.framer.channels;
            st.channel_layout = channel_layout_name(a.framer.channels);
            st.sample_rate = a.framer.sample_rate;
            if let Some(k) = a.framer.kind() {
                st.codec = k.codec_name().into();
            }
        }
    }
    if entries.is_empty() {
        return Err(EngineError::Open { input: src.to_owned(), reason: "MPEG-PS stream has no decodable data".into() });
    }
    entries.sort_by_key(|(first, _)| *first);
    let entries: Vec<PacketEntry> = entries.into_iter().map(|(_, e)| e).collect();

    let mut earliest: Option<i64> = None;
    let mut latest: Option<i64> = None;
    for e in &entries {
        if let Some(p) = e.pts {
            earliest = Some(earliest.map_or(p, |x| x.min(p)));
            latest = Some(latest.map_or(p + e.duration, |x| x.max(p + e.duration)));
        }
    }
    let start = earliest.unwrap_or(0);
    let duration = latest.map(|l| (l - start).max(0) as f64 / TICKS as f64).filter(|d| *d > 0.0);
    Ok(ContainerInput {
        format_name: "mpeg".into(),
        duration,
        start_time: start as f64 / TICKS as f64,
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

/// Hands the payload of a PES packet to the elementary stream it belongs to, creating the stream on first sight.
fn feed(streams: &mut Vec<StreamDesc>, tracks: &mut HashMap<u16, Track>, entries: &mut Vec<(u64, PacketEntry)>, sid: u8, at: u64, payload: &[u8], pts: Option<i64>) {
    let (key, skip, other): (u16, usize, Option<&'static str>) = match sid {
        0xE0..=0xEF => (u16::from(sid), 0, None),
        0xC0..=0xDF => (u16::from(sid), 0, None),
        0xBD => {
            let Some(&sub) = payload.first() else { return };
            match sub {
                0x80..=0x87 => (0xBD00 | u16::from(sub), 4, None),
                0x88..=0x8F => (0xBD00 | u16::from(sub), 4, Some("dts")),
                0xA0..=0xA7 => (0xBD00 | u16::from(sub), 7, Some("pcm_dvd")),
                _ => return, // DVD subtitles, TrueHD, ... are not carried
            }
        }
        _ => return,
    };
    let track = tracks.entry(key).or_insert_with(|| {
        let index = streams.len();
        let video = (0xE0..=0xEF).contains(&sid);
        let kind = if video { MediaKind::Video } else { MediaKind::Audio };
        let codec = match (video, key, other) {
            (true, _, _) => "mpeg2video",
            (_, _, Some(name)) => name,
            (_, k, _) if k & 0xFF00 == 0xBD00 => "ac3",
            _ => "mp2",
        };
        streams.push(StreamDesc { index, kind, codec: codec.into(), time_base: (1, 90_000), ..Default::default() });
        let elementary = if video {
            Elementary::Video(Box::default())
        } else {
            let kind = (key & 0xFF00 == 0xBD00 && other.is_none()).then_some(AudioKind::Ac3);
            Elementary::Audio(AudioStream { framer: AudioFramer::new(kind), skip, other })
        };
        Track { stream: index, elementary }
    });
    match &mut track.elementary {
        Elementary::Video(v) => v.push(at, payload, pts),
        Elementary::Audio(a) => {
            if a.other.is_some() || payload.len() <= a.skip {
                return;
            }
            let stream = track.stream;
            for f in a.framer.push(&payload[a.skip..], pts) {
                if f.extends_previous {
                    if let Some((_, last)) = entries.iter_mut().rev().find(|(_, e)| e.stream_index == stream)
                        && let PacketPayload::Inline(v) = &mut last.payload
                    {
                        v.extend_from_slice(&f.data);
                    }
                    continue;
                }
                entries.push((at, PacketEntry::inline(stream, f.time, f.time, f.ticks, true, f.data)));
            }
        }
    }
}

/// Presentation time of every picture, in coded order.
fn picture_times(aus: &[Au], dur: i64) -> Vec<Option<i64>> {
    let mut out = Vec::with_capacity(aus.len());
    // `(pts, temporal_reference)` of the last picture of the current GOP that carried a timestamp.
    let mut anchor: Option<(i64, i64)> = None;
    let mut end_of_known: Option<i64> = None;
    let mut last: Option<i64> = None;
    for au in aus {
        if au.new_gop {
            anchor = None;
        }
        let tref = au.tref.map(i64::from);
        let pts = match (au.pts, anchor, tref) {
            (Some(p), _, _) => {
                anchor = tref.map(|t| (p, t));
                Some(p)
            }
            (None, Some((ap, at)), Some(t)) => {
                // `temporal_reference` is 10 bits: a step of more than half the range is a wrap.
                let mut d = t - at;
                if d > 512 {
                    d -= 1024;
                } else if d < -512 {
                    d += 1024;
                }
                Some(ap + d * dur)
            }
            (None, None, Some(t)) => {
                // No timestamp in this GOP yet: it follows the previous one.
                let p = end_of_known.unwrap_or(0) + t * dur;
                anchor = Some((p, t));
                Some(p)
            }
            (None, _, None) => last.map(|l| l + dur),
        };
        if let Some(p) = pts {
            end_of_known = Some(end_of_known.map_or(p + dur, |e| e.max(p + dur)));
        }
        last = pts.or(last);
        out.push(pts);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts5(marker: u8, t: i64) -> [u8; 5] {
        [marker << 4 | (((t >> 30) & 7) as u8) << 1 | 1, (t >> 22) as u8, (((t >> 15) & 0x7F) as u8) << 1 | 1, (t >> 7) as u8, ((t & 0x7F) as u8) << 1 | 1]
    }

    #[test]
    fn pes_headers_of_both_syntaxes_give_their_timestamps() {
        // MPEG-2: flags 0x80 (PTS only), 5 bytes of header data.
        let mut m2 = vec![0x81, 0x80, 5];
        m2.extend_from_slice(&ts5(2, 123_456));
        assert_eq!(pes_header(&m2), Some((Some(123_456), None, 8)));
        // MPEG-2 with PTS and DTS.
        let mut both = vec![0x81, 0xC0, 10];
        both.extend_from_slice(&ts5(3, 9000));
        both.extend_from_slice(&ts5(1, 6000));
        assert_eq!(pes_header(&both), Some((Some(9000), Some(6000), 13)));
        // MPEG-1: stuffing, STD buffer, then PTS.
        let mut m1 = vec![0xFF, 0xFF, 0x40, 0x20];
        m1.extend_from_slice(&ts5(2, 90_000));
        assert_eq!(pes_header(&m1), Some((Some(90_000), None, 9)));
        // MPEG-1 without timestamps.
        assert_eq!(pes_header(&[0xFF, 0x0F, 0x12]), Some((None, None, 2)));
        // 33-bit values survive.
        let mut big = vec![0x81, 0x80, 5];
        big.extend_from_slice(&ts5(2, (1 << 33) - 5));
        assert_eq!(pes_header(&big).unwrap().0, Some((1 << 33) - 5));
    }

    fn picture(tref: u16, kind: u8, filler: usize) -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0x00, (tref >> 2) as u8, ((tref & 3) as u8) << 6 | kind << 3];
        v.extend(std::iter::repeat_n(0x55, filler));
        v
    }

    fn gop() -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0xB3, 0x14, 0x00, 0xF0, 0x18, 0xFF, 0xFF, 0xE0, 0x88];
        v.extend_from_slice(&[0, 0, 1, 0xB8, 0, 8, 0, 0x10]);
        v
    }

    fn sizes(v: &VideoAsm) -> Vec<u32> {
        v.aus.iter().map(|a| a.segments.iter().map(|s| s.1).sum()).collect()
    }

    #[test]
    fn pictures_are_cut_at_start_codes_across_pes_packets() {
        let mut stream = gop();
        stream.extend(picture(2, 1, 20));
        stream.extend(picture(0, 3, 10));
        stream.extend(picture(1, 3, 10));
        let total = stream.len() as u32;
        let mut v = VideoAsm::default();
        // Cut the stream in awkward places: inside a start code, inside a picture.
        let cuts = [0usize, 13, 33, 41, stream.len()];
        for pair in cuts.windows(2) {
            v.push(1000 + pair[0] as u64 * 3, &stream[pair[0]..pair[1]], (pair[0] == 13).then_some(900));
        }
        v.close();
        // Three pictures; the sequence and GOP headers belong to the first one; no byte is lost or duplicated.
        assert_eq!(v.aus.len(), 3);
        assert_eq!(sizes(&v).iter().sum::<u32>(), total);
        assert_eq!(sizes(&v), vec![20 + 12 + 8 + 6, 6 + 10, 6 + 10]);
        assert_eq!(v.aus[0].pts, Some(900));
        assert!(v.aus[0].new_gop && !v.aus[1].new_gop);
        assert_eq!((v.aus[0].tref, v.aus[0].coding_type), (Some(2), 1));
        assert_eq!(v.geometry, Some((320, 240)));
        assert_eq!(v.fps_code, Some(8));
    }

    #[test]
    fn a_start_code_cut_by_a_pes_boundary_belongs_to_the_pes_it_begins_in() {
        let mut stream = gop();
        let head = stream.len();
        stream.extend(picture(0, 1, 10));
        stream.extend(picture(1, 2, 10));
        let second = head + 16;
        let mut v = VideoAsm::default();
        // First PES: the headers and the first two bytes of the first picture's start code. The picture begins
        // there, so the timestamp of that PES (10) is the picture's, not the next PES's (20).
        v.push(0, &stream[..head + 2], Some(10));
        // Second PES: the rest of the first picture, and the second picture's start code cut after two bytes.
        v.push(5000, &stream[head + 2..second + 2], Some(20));
        v.push(9000, &stream[second + 2..], None);
        v.finish();
        assert_eq!(sizes(&v), vec![20 + 16, 16]);
        assert_eq!(v.aus[0].segments.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), vec![(0, 22), (5000, 14)]);
        assert_eq!(v.aus[1].segments.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), vec![(5014, 2), (9000, 14)]);
        assert_eq!(v.aus[0].pts, Some(10));
        // The second picture begins in the PES stamped 20, and is the first picture to begin there.
        assert_eq!(v.aus[1].pts, Some(20));
    }

    #[test]
    fn field_pictures_of_one_frame_stay_together() {
        let mut v = VideoAsm::default();
        let field = |tref: u16, structure: u8| {
            let mut p = picture(tref, 1, 4);
            // picture_coding_extension: id 8, f_codes, then picture_structure in the low 2 bits of byte 2.
            p.extend_from_slice(&[0, 0, 1, 0xB5, 0x80, 0xFF, 0xFC | structure]);
            p.extend_from_slice(&[0x11, 0x22]);
            p
        };
        let mut stream = gop();
        stream.extend(field(0, 1));
        stream.extend(field(0, 2));
        stream.extend(field(1, 1));
        stream.extend(field(1, 2));
        v.push(0, &stream, Some(0));
        v.close();
        assert_eq!(v.aus.len(), 2, "two frames, each made of two fields");
    }

    #[test]
    fn pictures_without_a_timestamp_are_timed_from_their_gop_through_temporal_reference() {
        let au = |pts: Option<i64>, tref: u16, new_gop: bool| Au { segments: Box::new([]), pts, tref: Some(tref), coding_type: 1, new_gop };
        // Coded order I(tref 2, pts 7200) P(5) B(3) B(4) then a new GOP without any timestamp.
        let aus = [au(Some(7200), 2, true), au(None, 5, false), au(None, 3, false), au(None, 4, false), au(None, 1, true), au(None, 0, false)];
        let t = picture_times(&aus, 3600);
        assert_eq!(&t[..4], &[Some(7200), Some(7200 + 3 * 3600), Some(7200 + 3600), Some(7200 + 2 * 3600)]);
        // The next GOP follows the end of the known times (the P picture at 7200 + 3 frames, plus one frame).
        let end = 7200 + 3 * 3600 + 3600;
        assert_eq!(&t[4..], &[Some(end + 3600), Some(end)]);
    }

    #[test]
    fn take_tail_removes_bytes_from_the_end_of_the_ranges() {
        let mut segs = vec![(100u64, 10u32), (500, 4)];
        assert_eq!(take_tail(&mut segs, 6), vec![(108, 2), (500, 4)]);
        assert_eq!(segs, vec![(100, 8)]);
    }

    #[test]
    fn a_small_program_stream_is_indexed_with_audio_frames_and_pictures() {
        let mp2 = |n: usize| -> Vec<u8> {
            let mut f = Vec::new();
            for _ in 0..n {
                f.extend_from_slice(&[0xFF, 0xFD, 0xA4, 0x00]);
                f.extend(std::iter::repeat_n(0u8, 572));
            }
            f
        };
        let pes = |sid: u8, pts: Option<i64>, data: &[u8]| -> Vec<u8> {
            let mut body = vec![0x81, if pts.is_some() { 0x80 } else { 0 }, if pts.is_some() { 5 } else { 0 }];
            if let Some(p) = pts {
                body.extend_from_slice(&ts5(2, p));
            }
            body.extend_from_slice(data);
            let mut v = vec![0, 0, 1, sid];
            v.extend_from_slice(&(body.len() as u16).to_be_bytes());
            v.extend(body);
            v
        };
        let pack = || vec![0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 0x89, 0xC3, 0xF8, 0];
        let mut file = Vec::new();
        let mut video = gop();
        video.extend(picture(0, 1, 30));
        video.extend(picture(1, 2, 30));
        file.extend(pack());
        file.extend(pes(0xE0, Some(90_000), &video));
        file.extend(pack());
        file.extend(pes(0xC0, Some(90_000), &mp2(3)));
        let reader = MediaReader::from_vec(file);
        let input = parse(reader, "t.mpg").unwrap();
        let kinds: Vec<_> = input.streams.iter().map(|s| (s.kind, s.codec.clone())).collect();
        assert_eq!(kinds, vec![(MediaKind::Video, "mpeg1video".into()), (MediaKind::Audio, "mp2".into())]);
        assert_eq!((input.streams[0].width, input.streams[0].height, input.streams[0].fps), (320, 240, Some((60, 1))));
        assert_eq!((input.streams[1].sample_rate, input.streams[1].channels), (48_000, 2));
        let video_pts: Vec<_> = input.entries.iter().filter(|e| e.stream_index == 0).map(|e| e.pts).collect();
        assert_eq!(video_pts, vec![Some(90_000), Some(91_500)], "the second picture follows by one frame period (60 fps)");
        let audio: Vec<_> = input.entries.iter().filter(|e| e.stream_index == 1).map(|e| (e.pts, e.duration)).collect();
        assert_eq!(audio, vec![(Some(90_000), 2160), (Some(92_160), 2160), (Some(94_320), 2160)]);
        assert!((input.start_time - 1.0).abs() < 1e-9);
    }
}
