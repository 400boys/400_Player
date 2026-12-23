//! Ogg demuxer (RFC 3533): Vorbis, Opus, FLAC-in-Ogg, plus Theora/Speex streams listed so that the
//! player can refuse them by name instead of silently dropping them.
//!
//! Every logical stream (one per serial number) is followed on its own:
//!
//! * pages are cut into packets (lacing values, packets continued across pages);
//! * the header packets are collected into the decoder's `extra_data` (Vorbis and Theora: the three
//!   headers in Xiph lacing, as Matroska stores them; Opus: `OpusHead`; FLAC: `STREAMINFO`);
//! * every data packet gets a timestamp and duration computed from its own content (Vorbis block
//!   sizes, Opus TOC, FLAC frame header) and re-anchored on the granule position of each page, which
//!   is the container's authoritative clock.

use std::collections::HashMap;

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, StreamDesc, channel_layout_name, flac_frame_header};
use crate::error::{EngineError, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Codec {
    Vorbis,
    Opus,
    Flac,
    Theora,
    Speex,
}

/// Which codec a beginning-of-stream packet announces, and how many header packets it has.
fn identify(first: &[u8]) -> Option<(Codec, usize)> {
    if first.starts_with(b"\x01vorbis") && first.len() >= 30 {
        Some((Codec::Vorbis, 3))
    } else if first.starts_with(b"OpusHead") && first.len() >= 19 {
        Some((Codec::Opus, 2))
    } else if first.starts_with(b"\x7FFLAC") && first.len() >= 13 + 4 + 34 {
        // Mapped header: 0x7F "FLAC", version(2), number of following header packets(2), "fLaC", STREAMINFO block.
        let following = usize::from(u16::from_be_bytes([first[7], first[8]]));
        Some((Codec::Flac, 1 + following))
    } else if first.starts_with(b"\x80theora") && first.len() >= 42 {
        Some((Codec::Theora, 3))
    } else if first.starts_with(b"Speex   ") {
        Some((Codec::Speex, 2))
    } else {
        None
    }
}

/// Xiph lacing of `headers` (the layout of Matroska's `CodecPrivate` for Vorbis and Theora).
fn xiph_lace(headers: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![(headers.len() - 1) as u8];
    for h in &headers[..headers.len() - 1] {
        let mut n = h.len();
        while n >= 255 {
            out.push(255);
            n -= 255;
        }
        out.push(n as u8);
    }
    for h in headers {
        out.extend_from_slice(h);
    }
    out
}

/// Reads bit `i` of `data`, least significant bit first (the Vorbis bit packing).
fn bit(data: &[u8], i: usize) -> u8 {
    (data[i / 8] >> (i % 8)) & 1
}

fn bits(data: &[u8], from: usize, count: usize) -> u32 {
    (0..count).fold(0, |acc, k| acc | (u32::from(bit(data, from + k)) << k))
}

/// The block-size flag (`false` = short, `true` = long) of every mode of a Vorbis setup header.
///
/// The mode table is the tail of the header: a 6-bit count minus one, then per mode a block flag (1 bit),
/// a window type and a transform type (16 bits each, both 0) and a mapping (8 bits), then the framing
/// bit. It is located from the end (as FFmpeg does) rather than by decoding the codebooks before it.
fn vorbis_modes(setup: &[u8]) -> Option<Vec<bool>> {
    if !setup.starts_with(b"\x05vorbis") {
        return None;
    }
    let total = setup.len() * 8;
    let framing = (0..total).rev().find(|&i| bit(setup, i) == 1)?;
    // The largest table that checks out wins: a smaller one can also look valid, since the bits just
    // before a real table are zero-rich.
    (1..=64usize).rev().find_map(|n| {
        let first = framing.checked_sub(41 * n)?;
        if first < 6 * 8 + 6 || bits(setup, first - 6, 6) as usize != n - 1 {
            return None;
        }
        let ok = (0..n).all(|m| {
            let at = first + 41 * m;
            bits(setup, at + 1, 16) == 0 && bits(setup, at + 17, 16) == 0
        });
        ok.then(|| (0..n).map(|m| bit(setup, first + 41 * m) == 1).collect())
    })
}

/// Samples an Opus packet decodes to at 48 kHz, from its TOC byte (RFC 6716 §3.1).
fn opus_packet_samples(pkt: &[u8]) -> i64 {
    let Some(&toc) = pkt.first() else { return 0 };
    let config = usize::from(toc >> 3);
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][config % 4],
        12..=15 => [480, 960][config % 2],
        _ => [120, 240, 480, 960][config % 4],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => i64::from(pkt.get(1).map_or(0, |b| b & 0x3F)),
    };
    frame * frames
}

/// Vorbis comment block (Vorbis `\x03vorbis` headers, Opus `OpusTags`) as lowercase key/value pairs.
fn comments(packet: &[u8], skip: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let read_u32 = |at: usize| packet.get(at..at.checked_add(4)?).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let Some(vendor) = read_u32(skip) else { return out };
    let Some(mut at) = skip.checked_add(4).and_then(|v| v.checked_add(vendor)) else { return out };
    let Some(count) = read_u32(at) else { return out };
    let Some(next) = at.checked_add(4) else { return out };
    at = next;
    for _ in 0..count.min(256) {
        let Some(len) = read_u32(at) else { break };
        let Some(start) = at.checked_add(4) else { break };
        let Some(end) = start.checked_add(len) else { break };
        let Some(raw) = packet.get(start..end) else { break };
        if let Some((k, v)) = String::from_utf8_lossy(raw).split_once('=') {
            out.push((k.trim().to_lowercase(), v.trim().to_owned()));
        }
        at = end;
    }
    out
}

struct Track {
    codec: Codec,
    index: usize,
    /// Header packets still expected, and those collected.
    want: usize,
    headers: Vec<Vec<u8>>,
    /// Bytes of a packet that continues on the next page.
    partial: Vec<u8>,
    // Timing state.
    pos: i64,
    prev_blocksize: Option<i64>,
    blocksize: [i64; 2],
    modes: Vec<bool>,
    mode_bits: u32,
    pre_skip: i64,
    theora_fps: (u32, u32),
    sample_rate: u32,
    channels: u16,
    flac_info: Vec<u8>,
    data_packets: i64,
    /// Samples of one packet when it is the same for all of them (Speex: frame size times frames per packet).
    packet_samples: i64,
}

impl Track {
    fn new(codec: Codec, index: usize, want: usize, first: &[u8]) -> Self {
        let mut t = Self {
            codec,
            index,
            want,
            headers: Vec::new(),
            partial: Vec::new(),
            pos: 0,
            prev_blocksize: None,
            blocksize: [0, 0],
            modes: Vec::new(),
            mode_bits: 0,
            pre_skip: 0,
            theora_fps: (25, 1),
            sample_rate: 48_000,
            channels: 2,
            flac_info: Vec::new(),
            data_packets: 0,
            packet_samples: 0,
        };
        match codec {
            Codec::Vorbis => {
                t.channels = u16::from(first[11]).max(1);
                t.sample_rate = u32::from_le_bytes([first[12], first[13], first[14], first[15]]).clamp(1, 768_000);
                t.blocksize = [1i64 << (first[28] & 0x0F), 1i64 << (first[28] >> 4)];
            }
            Codec::Opus => {
                t.channels = u16::from(first[9]).max(1);
                t.pre_skip = i64::from(u16::from_le_bytes([first[10], first[11]]));
                t.sample_rate = 48_000;
            }
            Codec::Flac => {
                let info = &first[17..17 + 34];
                t.sample_rate = ((u32::from(info[10]) << 12) | (u32::from(info[11]) << 4) | (u32::from(info[12]) >> 4)).clamp(1, 768_000);
                t.channels = u16::from(((info[12] >> 1) & 7) + 1);
                t.flac_info = info.to_vec();
            }
            Codec::Theora => {
                let n = |at: usize| u32::from_be_bytes([first[at], first[at + 1], first[at + 2], first[at + 3]]).clamp(1, i32::MAX as u32);
                t.theora_fps = (n(22), n(26));
            }
            Codec::Speex => {
                t.sample_rate = first.get(36..40).map_or(16_000, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).clamp(1, 768_000);
                t.channels = first.get(48..52).map_or(1, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]).min(64) as u16).max(1);
                let word = |at: usize| first.get(at..at + 4).map_or(0, |b| i64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                // Frame size (samples) times frames per packet, both from the header; extra headers follow the comments.
                t.packet_samples = word(56).clamp(1, 65_536) * word(64).clamp(1, 256);
                t.want = 2 + word(68).clamp(0, 8) as usize;
            }
        }
        t
    }

    fn is_audio(&self) -> bool {
        self.codec != Codec::Theora
    }

    /// Whether `pkt` is one of the header packets of this stream (they are not decoded as media).
    fn is_header(&self, pkt: &[u8]) -> bool {
        if self.headers.len() < self.want {
            return true;
        }
        match self.codec {
            Codec::Vorbis => pkt.first().is_some_and(|b| b & 1 == 1),
            Codec::Theora => pkt.first().is_some_and(|b| b & 0x80 != 0),
            _ => false,
        }
    }

    fn header_done(&mut self) {
        if self.codec == Codec::Vorbis && self.headers.len() == 3 {
            self.modes = vorbis_modes(&self.headers[2]).unwrap_or_default();
            let n = self.modes.len().max(1) - 1;
            self.mode_bits = usize::BITS - n.leading_zeros();
        }
    }

    /// `(duration, is key frame)` of a data packet, advancing the per-stream state.
    fn data_packet(&mut self, pkt: &[u8]) -> (i64, bool) {
        self.data_packets += 1;
        match self.codec {
            Codec::Vorbis => {
                let mode = ((u32::from(pkt.first().copied().unwrap_or(0)) >> 1) & ((1u32 << self.mode_bits) - 1)) as usize;
                let long = self.modes.get(mode).copied().unwrap_or(false);
                let bs = self.blocksize[usize::from(long)];
                let dur = self.prev_blocksize.map_or(0, |p| p / 4 + bs / 4);
                self.prev_blocksize = Some(bs);
                (dur, true)
            }
            Codec::Opus => (opus_packet_samples(pkt), true),
            Codec::Flac => match flac_frame_header(pkt) {
                Some(h) => {
                    if let Some(n) = h.sample_number {
                        self.pos = n as i64;
                    }
                    (h.block_size, true)
                }
                None => (0, true),
            },
            Codec::Theora => (1, pkt.first().is_some_and(|b| b & 0x40 == 0)),
            Codec::Speex => (self.packet_samples, true),
        }
    }
}

struct Page {
    serial: u32,
    flags: u8,
    granule: i64,
    segments: Vec<u8>,
    body_offset: u64,
    body: Vec<u8>,
}

fn read_page(reader: &MediaReader, pos: u64) -> Option<Page> {
    let head = reader.read_vec_at(pos, 27 + 255);
    if head.len() < 27 || &head[0..4] != b"OggS" || head[4] != 0 {
        return None;
    }
    let nsegs = usize::from(head[26]);
    let segments = head.get(27..27 + nsegs)?.to_vec();
    let body_len: usize = segments.iter().map(|&s| usize::from(s)).sum();
    let body_offset = pos + 27 + nsegs as u64;
    let body = reader.read_vec_at(body_offset, body_len);
    (body.len() == body_len).then(|| Page {
        serial: u32::from_le_bytes([head[14], head[15], head[16], head[17]]),
        flags: head[5],
        granule: i64::from_le_bytes([head[6], head[7], head[8], head[9], head[10], head[11], head[12], head[13]]),
        segments,
        body_offset,
        body,
    })
}

pub(crate) fn parse(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let file_len = reader.len();
    let mut tracks: Vec<Track> = Vec::new();
    let mut by_serial: HashMap<u32, usize> = HashMap::new();
    let mut ignored: Vec<u32> = Vec::new();
    let mut entries: Vec<PacketEntry> = Vec::new();
    let mut metadata: Vec<(String, String)> = Vec::new();
    let mut pos = 0u64;

    while pos + 27 <= file_len {
        let Some(page) = read_page(&reader, pos) else {
            // Damaged data: resynchronise on the next capture pattern.
            let window = reader.read_vec_at(pos + 1, 1 << 16);
            match window.windows(4).position(|w| w == b"OggS") {
                Some(at) => {
                    pos += 1 + at as u64;
                    continue;
                }
                None => break,
            }
        };
        pos = page.body_offset.saturating_add(page.body.len() as u64);
        if ignored.contains(&page.serial) {
            continue;
        }
        let ti = match by_serial.get(&page.serial) {
            Some(&ti) => ti,
            None if page.flags & 0x02 != 0 => {
                // The first packet of a beginning-of-stream page is the whole identification header.
                let len = page.segments.iter().take_while(|&&s| s == 255).count() * 255 + page.segments.iter().find(|&&s| s < 255).map_or(0, |&s| usize::from(s));
                let first = &page.body[..len.min(page.body.len())];
                match identify(first) {
                    Some((codec, want)) => {
                        tracks.push(Track::new(codec, tracks.len(), want, first));
                        by_serial.insert(page.serial, tracks.len() - 1);
                        tracks.len() - 1
                    }
                    None => {
                        ignored.push(page.serial);
                        continue;
                    }
                }
            }
            None => continue,
        };
        let track = &mut tracks[ti];

        const MAX_OGG_PACKET: usize = 16 << 20;
        if page.flags & 0x01 == 0 {
            track.partial.clear(); // a packet that began on a page we never saw
        }
        let mut start = 0usize;
        let mut completed = 0usize;
        let mut len = 0usize;
        let mut spans_pages = !track.partial.is_empty();
        for &seg in &page.segments {
            len += usize::from(seg);
            if seg == 255 {
                continue;
            }
            // A packet ends here.
            let end = start + len;
            let (data, inline): (&[u8], bool) = if spans_pages {
                if track.partial.len().saturating_add(end - start) <= MAX_OGG_PACKET {
                    track.partial.extend_from_slice(&page.body[start..end]);
                    (&track.partial, true)
                } else {
                    track.partial.clear();
                    spans_pages = false;
                    start = end;
                    len = 0;
                    continue;
                }
            } else {
                (&page.body[start..end], false)
            };
            let data = data.to_vec();
            if len > 0 || spans_pages {
                if track.is_header(&data) {
                    if track.headers.len() < track.want {
                        track.headers.push(data);
                        if track.headers.len() == track.want {
                            track.header_done();
                        }
                    }
                } else {
                    completed += 1;
                    let (dur, key) = track.data_packet(&data);
                    let pts = if track.codec == Codec::Theora { track.data_packets - 1 } else { track.pos };
                    let entry = if inline {
                        PacketEntry::inline(track.index, Some(pts), Some(pts), dur, key, data)
                    } else {
                        PacketEntry::slice(track.index, Some(pts), Some(pts), dur, key, page.body_offset + start as u64, (end - start) as u32)
                    };
                    entries.push(entry);
                    if track.codec != Codec::Theora {
                        track.pos = track.pos.saturating_add(dur);
                    }
                }
            }
            track.partial.clear();
            spans_pages = false;
            start = end;
            len = 0;
        }
        if len > 0 {
            // The last packet of the page continues on the next one.
            if !spans_pages {
                track.partial.clear();
            }
            let tail = &page.body[start..];
            if track.partial.len().saturating_add(tail.len()) <= MAX_OGG_PACKET {
                track.partial.extend_from_slice(tail);
            } else {
                track.partial.clear();
            }
        }
        // The granule position is the end of the last packet completed on this page.
        if completed > 0 && page.granule >= 0 && track.is_audio() {
            track.pos = match track.codec {
                Codec::Opus => page.granule - track.pre_skip,
                // Every packet lasts the same: the count is exact, and the granule of a Speex stream also counts
                // the encoder delay, which would put the packets of the first page out of line with the others.
                Codec::Speex => track.pos,
                _ => page.granule,
            };
        }
    }

    let mut streams = Vec::new();
    let mut index_map = HashMap::new();
    let mut duration: Option<f64> = None;
    for track in &tracks {
        if track.headers.len() < track.want {
            continue; // truncated headers: nothing decodable
        }
        let (kind, codec, time_base, extra) = match track.codec {
            Codec::Vorbis => (MediaKind::Audio, "vorbis", (1, track.sample_rate as i32), xiph_lace(&track.headers)),
            Codec::Opus => (MediaKind::Audio, "opus", (1, 48_000), track.headers[0].clone()),
            Codec::Flac => (MediaKind::Audio, "flac", (1, track.sample_rate as i32), track.flac_info.clone()),
            Codec::Theora => (MediaKind::Video, "theora", (track.theora_fps.1 as i32, track.theora_fps.0 as i32), xiph_lace(&track.headers)),
            Codec::Speex => (MediaKind::Audio, "speex", (1, track.sample_rate as i32), track.headers[0].clone()),
        };
        let mut stream = StreamDesc { index: streams.len(), kind, codec: codec.into(), time_base, extra_data: extra, ..Default::default() };
        if kind == MediaKind::Audio {
            stream.channels = track.channels;
            stream.channel_layout = channel_layout_name(track.channels);
            stream.sample_rate = track.sample_rate;
            let secs = track.pos as f64 / f64::from(track.sample_rate.max(1));
            duration = Some(duration.map_or(secs, |d: f64| d.max(secs)));
        } else if track.codec == Codec::Theora {
            let first = &track.headers[0];
            stream.width = u32::from_be_bytes([0, first[14], first[15], first[16]]);
            stream.height = u32::from_be_bytes([0, first[17], first[18], first[19]]);
            stream.fps = Some(track.theora_fps);
            let secs = track.data_packets as f64 * f64::from(track.theora_fps.1) / f64::from(track.theora_fps.0);
            duration = Some(duration.map_or(secs, |d: f64| d.max(secs)));
        }
        match track.codec {
            Codec::Vorbis => metadata.extend(comments(&track.headers[1], 7)),
            Codec::Opus => metadata.extend(comments(&track.headers[1], 8)),
            _ => {}
        }
        index_map.insert(track.index, stream.index);
        streams.push(stream);
    }
    entries.retain_mut(|e| match index_map.get(&e.stream_index) {
        Some(&i) => {
            e.stream_index = i;
            true
        }
        None => false,
    });
    if streams.is_empty() || entries.is_empty() {
        return Err(EngineError::Open { input: src.to_owned(), reason: "Ogg stream has no decodable pages".into() });
    }
    Ok(ContainerInput {
        format_name: "ogg".into(),
        duration: duration.filter(|d| *d > 0.0),
        start_time: 0.0,
        bit_rate: None,
        size_bytes: Some(file_len),
        seekable: true,
        metadata,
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

    /// One Ogg page carrying `packets` (the last may be left open with `continued_out`).
    fn page(serial: u32, flags: u8, granule: i64, packets: &[&[u8]], open_last: bool) -> Vec<u8> {
        let mut segs = Vec::new();
        for (i, p) in packets.iter().enumerate() {
            let mut n = p.len();
            while n >= 255 {
                segs.push(255);
                n -= 255;
            }
            // An open packet (continued on the next page) must be a multiple of 255 bytes: its last lacing
            // value is the 255 pushed above, with no terminating value.
            if open_last && i == packets.len() - 1 {
                assert_eq!(n, 0, "an open packet is cut on a 255-byte boundary");
            } else {
                segs.push(n as u8);
            }
        }
        let mut out = b"OggS".to_vec();
        out.push(0);
        out.push(flags);
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.push(segs.len() as u8);
        out.extend_from_slice(&segs);
        for p in packets {
            out.extend_from_slice(p);
        }
        out
    }

    fn opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, channels]);
        h.extend_from_slice(&pre_skip.to_le_bytes());
        h.extend_from_slice(&48_000u32.to_le_bytes());
        h.extend_from_slice(&[0, 0, 0]);
        h
    }

    fn open(bytes: Vec<u8>) -> Result<ContainerInput> {
        parse(MediaReader::Memory(std::sync::Arc::new(bytes)), "test")
    }

    #[test]
    fn opus_packets_get_durations_and_granule_anchored_timestamps() {
        // TOC 0xFC = CELT 20 ms, one frame: 960 samples. Three packets; the last one is cut by a page.
        let a = [0xFC, 1, 2, 3];
        let big = {
            let mut v = vec![0xFC];
            v.extend(std::iter::repeat_n(7u8, 300)); // longer than 255: needs two lacing values
            v
        };
        let mut file = page(7, 0x02, 0, &[&opus_head(2, 312)], false);
        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&4u32.to_le_bytes());
        tags.extend_from_slice(b"test");
        tags.extend_from_slice(&1u32.to_le_bytes());
        tags.extend_from_slice(&11u32.to_le_bytes());
        tags.extend_from_slice(b"TITLE=Hello");
        file.extend(page(7, 0, 0, &[&tags], false));
        // Page of 2 packets completing at granule 312 + 2*960.
        file.extend(page(7, 0, 312 + 2 * 960, &[&a, &a], false));
        // A packet split over two pages (first part open, second part continued).
        let (head, tail) = big.split_at(255);
        file.extend(page(7, 0, -1, &[head], true));
        file.extend(page(7, 0x04 | 0x01, 312 + 3 * 960, &[tail], false));

        let c = open(file).expect("parses");
        assert_eq!(c.streams.len(), 1);
        assert_eq!((c.streams[0].codec.as_str(), c.streams[0].channels, c.streams[0].sample_rate), ("opus", 2, 48_000));
        assert_eq!(c.metadata, vec![("title".to_owned(), "Hello".to_owned())]);
        let pts: Vec<_> = c.entries.iter().map(|e| (e.pts, e.duration)).collect();
        assert_eq!(pts, vec![(Some(0), 960), (Some(960), 960), (Some(1920), 960)]);
        assert!(matches!(c.entries[2].payload, crate::container::PacketPayload::Inline(ref d) if *d == big), "reassembled across pages");
        assert!((c.duration.unwrap() - 3.0 * 960.0 / 48_000.0).abs() < 1e-9);
    }

    #[test]
    fn unknown_streams_are_ignored_and_theora_is_listed() {
        let mut theora = b"\x80theora".to_vec();
        theora.extend_from_slice(&[3, 2, 1, 0, 20, 0, 15]);
        theora.extend_from_slice(&[0, 1, 64, 0, 0, 240]); // PICW 320, PICH 240
        theora.extend_from_slice(&[0, 0]);
        theora.extend_from_slice(&25u32.to_be_bytes());
        theora.extend_from_slice(&1u32.to_be_bytes());
        theora.resize(60, 0);
        let mut file = page(1, 0x02, 0, &[b"fishead\0whatever-skeleton"], false);
        file.extend(page(2, 0x02, 0, &[&theora], false));
        file.extend(page(2, 0, 0, &[b"\x81theora", b"\x82theora"], false));
        file.extend(page(2, 0, 3, &[&[0x00, 1, 1], &[0x40, 2], &[0x40, 3]], false));
        let c = open(file).expect("parses");
        assert_eq!(c.streams.len(), 1, "the skeleton stream is not listed");
        let s = &c.streams[0];
        assert_eq!((s.kind, s.codec.as_str(), s.width, s.height), (MediaKind::Video, "theora", 320, 240));
        assert_eq!(s.time_base, (1, 25));
        let keys: Vec<_> = c.entries.iter().map(|e| (e.pts, e.is_key)).collect();
        assert_eq!(keys, vec![(Some(0), true), (Some(1), false), (Some(2), false)]);
    }

    #[test]
    fn opus_toc_durations() {
        assert_eq!(opus_packet_samples(&[0xFC]), 960); // CELT FB 20 ms, 1 frame
        assert_eq!(opus_packet_samples(&[0xFD]), 1920); // code 1: two frames
        // CELT FB 10 ms (config 30), code 3 with a frame-count byte of 3: 3 x 480.
        assert_eq!(opus_packet_samples(&[(30 << 3) | 3, 3]), 3 * 480);
        assert_eq!(opus_packet_samples(&[0x00]), 480); // SILK NB 10 ms
        assert_eq!(opus_packet_samples(&[]), 0);
    }

    #[test]
    fn xiph_lacing_matches_the_matroska_layout() {
        let h = vec![vec![1u8; 3], vec![2u8; 300], vec![3u8; 5]];
        let l = xiph_lace(&h);
        assert_eq!(&l[..4], &[2, 3, 255, 45]);
        assert_eq!(l.len(), 4 + 3 + 300 + 5);
    }

    #[test]
    fn vorbis_mode_table_is_found_from_the_end() {
        // Build a setup-header tail: junk bits, count-1 (6 bits), N modes, framing bit.
        let build = |flags: &[bool]| {
            let mut bitsv: Vec<u8> = Vec::new();
            let mut push = |v: u32, n: usize| (0..n).for_each(|k| bitsv.push(((v >> k) & 1) as u8));
            for &b in b"\x05vorbis" {
                push(u32::from(b), 8);
            }
            push(0b1011_0110_0101, 12); // stand-in for codebooks, floors, residues, mappings
            push(flags.len() as u32 - 1, 6);
            for &f in flags {
                push(u32::from(f), 1);
                push(0, 16);
                push(0, 16);
                push(0, 8);
            }
            push(1, 1);
            let mut out = vec![0u8; bitsv.len().div_ceil(8)];
            for (i, b) in bitsv.iter().enumerate() {
                out[i / 8] |= b << (i % 8);
            }
            out
        };
        for flags in [vec![false, true], vec![true], vec![false, true, true, false, true]] {
            assert_eq!(vorbis_modes(&build(&flags)), Some(flags.clone()), "{flags:?}");
        }
        assert_eq!(vorbis_modes(b"not a setup header"), None);
    }

    #[test]
    fn corrupt_comments_and_multi_page_continuations_are_guarded() {
        // Overflowing vendor / tag lengths in comments must not panic.
        let mut bad_tags = b"OpusTags".to_vec();
        bad_tags.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(comments(&bad_tags, 8).is_empty());

        let mut bad_entry = b"OpusTags".to_vec();
        bad_entry.extend_from_slice(&0u32.to_le_bytes());
        bad_entry.extend_from_slice(&1u32.to_le_bytes());
        bad_entry.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(comments(&bad_entry, 8).is_empty());

        // A 3-page continued packet must preserve page 1 + page 2 + page 3 bytes (not overwrite page 1!).
        let mut pkt = vec![0xFC];
        pkt.extend(std::iter::repeat_n(0x42u8, 600));
        let (p1, rest) = pkt.split_at(255);
        let (p2, p3) = rest.split_at(255);
        let mut file = page(9, 0x02, 0, &[&opus_head(2, 0)], false);
        file.extend(page(9, 0, 0, &[b"OpusTags\0\0\0\0\0\0\0\0"], false));
        file.extend(page(9, 0, -1, &[p1], true));
        file.extend(page(9, 0x01, -1, &[p2], true));
        file.extend(page(9, 0x04 | 0x01, 960, &[p3], false));
        let c = open(file).expect("3-page continued packet parses");
        assert!(matches!(c.entries[0].payload, crate::container::PacketPayload::Inline(ref d) if *d == pkt));
    }
}
