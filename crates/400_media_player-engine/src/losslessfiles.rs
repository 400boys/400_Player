//! Raw TTA (`.tta`) and WavPack (`.wv`) files.
//!
//! Both are lossless audio codecs stored as a plain sequence of independently decodable units, so the
//! demuxer only has to find where the units are and the decoder only has to hand one unit at a time to the
//! pure-Rust codec crate:
//!
//! * **TTA**: a 22-byte header, a seek table giving the size of every frame, then the frames. A frame holds
//!   `256 * rate / 245` samples (the last one fewer) and carries its own CRC. The stream's extra data is the
//!   header, from which the decoder rebuilds what the codec needs.
//! * **WavPack**: a chain of blocks, each with a 32-byte header giving its size, the index of its first
//!   sample and how many samples it holds. More than two channels are split over a *set* of consecutive
//!   blocks (first/last markers in the flags) with the same sample range; a packet is one whole set.
//!
//! Both may be preceded by an ID3v2 tag and followed by APEv2/ID3v1 tags, which are never part of the audio.
//! What the codec crates cannot decode is refused when the file is opened, by name: TTA with a password,
//! WavPack DSD, a damaged seek table (the frame boundaries would be guesses).

use crate::codecs::RawAudioFrame;
use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, StreamDesc, channel_layout_name, parse_id3v2_tags};
use crate::error::{EngineError, Result};

/// The two formats of this module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Tta,
    WavPack,
}

fn open_error(src: &str, reason: impl Into<String>) -> EngineError {
    EngineError::Open { input: src.to_owned(), reason: reason.into() }
}

/// Where the audio starts after an optional ID3v2 tag, and what the tag says.
struct Prefix {
    start: u64,
    metadata: Vec<(String, String)>,
    cover: Option<Vec<u8>>,
}

/// Length of the ID3v2 tag at the start of `head` (header, body and footer), 0 when there is none.
fn id3v2_len(head: &[u8]) -> u64 {
    if head.len() < 10 || !head.starts_with(b"ID3") || head[3] == 0xFF {
        return 0;
    }
    let size = (u64::from(head[6] & 0x7F) << 21) | (u64::from(head[7] & 0x7F) << 14) | (u64::from(head[8] & 0x7F) << 7) | u64::from(head[9] & 0x7F);
    10 + size + if head[5] & 0x10 != 0 { 10 } else { 0 }
}

/// Recognises a TTA or WavPack file, after an ID3v2 tag if there is one.
pub(crate) fn detect(reader: &MediaReader, probe: &[u8]) -> Option<Kind> {
    let start = id3v2_len(probe);
    let magic = if start == 0 { probe.get(..4).map(<[u8]>::to_vec) } else { Some(reader.read_vec_at(start, 4)) };
    match magic.as_deref() {
        Some(b"TTA1") => Some(Kind::Tta),
        Some(b"wvpk") => Some(Kind::WavPack),
        _ => None,
    }
}

pub(crate) fn parse(reader: MediaReader, src: &str, kind: Kind) -> Result<ContainerInput> {
    let head = reader.read_vec_at(0, 16);
    let len = id3v2_len(&head);
    let mut prefix = Prefix { start: 0, metadata: Vec::new(), cover: None };
    if len > 0 {
        let body = reader.read_vec_at(10, (len.min(reader.len()).saturating_sub(10)).min(8 << 20) as usize);
        let major = head.get(3).copied().unwrap_or(3);
        parse_id3v2_tags(&body, major, &mut prefix.metadata, &mut prefix.cover);
        prefix.start = len.min(reader.len());
    }
    match kind {
        Kind::Tta => parse_tta(reader, src, prefix),
        Kind::WavPack => parse_wavpack(reader, src, prefix),
    }
}

fn build(reader: MediaReader, format: &str, prefix: Prefix, stream: StreamDesc, entries: Vec<PacketEntry>, samples: u64) -> ContainerInput {
    let rate = f64::from(stream.sample_rate.max(1));
    let duration = samples as f64 / rate;
    let size = reader.len();
    ContainerInput {
        format_name: format.into(),
        duration: Some(duration),
        start_time: 0.0,
        bit_rate: (duration > 0.0).then(|| (size as f64 * 8.0 / duration) as u64),
        size_bytes: Some(size),
        seekable: true,
        metadata: prefix.metadata,
        chapters: Vec::new(),
        streams: vec![stream],
        cover_art_bytes: prefix.cover,
        program_stream_seek: false,
        reader,
        entries,
        cursor: 0,
        mkv_state: None,
    }
}

// ---- TTA --------------------------------------------------------------------------------------------------

const TTA_HEADER_LEN: usize = 22;

fn tta_header(bytes: &[u8]) -> Option<oxideav_tta::StreamHeader> {
    if bytes.len() < TTA_HEADER_LEN || &bytes[..4] != b"TTA1" {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    Some(oxideav_tta::StreamHeader { format: u16_at(4), channels: u16_at(6), bits_per_sample: u16_at(8), sample_rate: u32_at(10), total_samples: u32_at(14) })
}

fn parse_tta(reader: MediaReader, src: &str, prefix: Prefix) -> Result<ContainerInput> {
    let file_len = reader.len();
    let head = reader.read_vec_at(prefix.start, TTA_HEADER_LEN);
    let header = tta_header(&head).ok_or_else(|| open_error(src, "truncated TTA header"))?;
    if header.format == 2 {
        return Err(open_error(src, "password-protected TTA files are not supported"));
    }
    if header.sample_rate == 0 || header.sample_rate > 768_000 || header.channels == 0 || header.channels > 64 || header.bits_per_sample == 0 || header.bits_per_sample > 32 {
        return Err(open_error(src, "invalid TTA header"));
    }
    let (frame_count, _) = header.frame_geometry();
    let table_len = TTA_HEADER_LEN as u64 + u64::from(frame_count) * 4 + 4;
    if table_len > (32 << 20) || prefix.start.checked_add(table_len).is_none_or(|end| end > file_len) {
        return Err(open_error(src, "truncated TTA seek table"));
    }
    // The codec crate reads the header and the seek table; the frames themselves are read as they are played.
    let table = reader.read_vec_at(prefix.start, table_len as usize);
    let dec = oxideav_tta::Decoder::new(&table).map_err(|e| open_error(src, format!("invalid TTA file: {e}")))?;
    if !dec.seek_table_crc_ok {
        return Err(open_error(src, "the TTA seek table is damaged (frame boundaries cannot be trusted)"));
    }
    let mut entries = Vec::with_capacity(dec.frames.len());
    let mut done = 0u64;
    for f in &dec.frames {
        let Some(offset) = prefix.start.checked_add(f.file_offset) else { break };
        if offset.checked_add(u64::from(f.disk_size)).is_none_or(|end| end > file_len) {
            break; // a truncated file plays as far as it goes
        }
        entries.push(PacketEntry::slice(0, Some(done as i64), Some(done as i64), i64::from(f.sample_count), true, offset, f.disk_size));
        done = done.saturating_add(u64::from(f.sample_count));
    }
    if entries.is_empty() {
        return Err(open_error(src, "the TTA file holds no complete frame"));
    }
    let stream = StreamDesc {
        index: 0,
        kind: MediaKind::Audio,
        codec: "tta".into(),
        time_base: (1, header.sample_rate as i32),
        channels: header.channels,
        channel_layout: channel_layout_name(header.channels),
        sample_rate: header.sample_rate,
        sample_fmt: if header.bits_per_sample <= 16 { "s16" } else { "s32" }.into(),
        bits_per_sample: header.bits_per_sample,
        extra_data: head,
        ..Default::default()
    };
    Ok(build(reader, "tta", prefix, stream, entries, done))
}

/// Decodes one TTA frame (`samples` per channel) into engine samples.
pub(crate) fn decode_tta(stream: &StreamDesc, data: &[u8], samples: i64, pts: Option<i64>) -> Result<RawAudioFrame> {
    let fail = |reason: String| EngineError::Decoder { codec: "tta".into(), reason };
    let header = tta_header(&stream.extra_data).ok_or_else(|| fail("the stream header is missing".into()))?;
    if header.bits_per_sample == 0 || header.bits_per_sample > 32 || header.channels == 0 {
        return Err(fail("invalid TTA stream header".into()));
    }
    let samples = u32::try_from(samples).ok().filter(|n| *n > 0).ok_or_else(|| fail("a frame without a sample count".into()))?;
    let desc = oxideav_tta::FrameDescriptor { file_offset: 0, disk_size: data.len() as u32, sample_count: samples, is_last: false };
    let pcm = oxideav_tta::decode_frame(&header, &desc, data).map_err(|e| fail(e.to_string()))?;
    let scale = 1.0 / (1u64 << (header.bits_per_sample - 1)) as f32;
    Ok(RawAudioFrame { samples: pcm.into_iter().map(|s| s as f32 * scale).collect(), channels: header.channels, sample_rate: header.sample_rate, pts })
}

// ---- WavPack ----------------------------------------------------------------------------------------------

const WV_HEADER_LEN: usize = 32;
const WV_INITIAL_BLOCK: u32 = 0x0800;
const WV_FINAL_BLOCK: u32 = 0x1000;
const WV_FLOAT_DATA: u32 = 0x0080;
const WV_INT32_DATA: u32 = 0x0100;
const WV_DSD: u32 = 0x8000_0000;

/// One packet: the blocks that hold the same range of samples.
struct WvSet {
    offset: u64,
    end: u64,
    first_sample: u64,
    samples: u32,
    flags: u32,
}

fn parse_wavpack(reader: MediaReader, src: &str, prefix: Prefix) -> Result<ContainerInput> {
    let file_len = reader.len();
    let mut sets: Vec<WvSet> = Vec::new();
    let mut open: Option<WvSet> = None;
    let mut pos = prefix.start;
    const MAX_WV_SET_BYTES: u64 = 16 << 20;
    while pos + WV_HEADER_LEN as u64 <= file_len {
        let h = reader.read_vec_at(pos, WV_HEADER_LEN);
        if h.len() < WV_HEADER_LEN || &h[..4] != b"wvpk" {
            break; // a trailing tag, or damage: what was found is played
        }
        let u32_at = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
        let version = u16::from_le_bytes([h[8], h[9]]);
        let block_len = 8 + u64::from(u32_at(4));
        let Some(block_end) = pos.checked_add(block_len) else { break };
        if u32_at(4) < 24 || !(0x402..=0x410).contains(&version) || block_end > file_len {
            break;
        }
        let (index, samples, flags) = (u64::from(u32_at(16)), u32_at(20), u32_at(24));
        // Blocks without samples carry only metadata (a RIFF header, the MD5 sum…).
        if samples > 0 {
            match open.as_mut() {
                Some(set) if flags & WV_INITIAL_BLOCK == 0 && block_end.saturating_sub(set.offset) <= MAX_WV_SET_BYTES => set.end = block_end,
                _ => open = Some(WvSet { offset: pos, end: block_end, first_sample: index, samples, flags }),
            }
            if flags & WV_FINAL_BLOCK != 0
                && let Some(set) = open.take()
                && set.end.saturating_sub(set.offset) <= MAX_WV_SET_BYTES
            {
                sets.push(set);
            }
        }
        pos = block_end;
    }
    let first = sets.first().ok_or_else(|| open_error(src, "the WavPack file holds no complete block"))?;
    if first.flags & WV_DSD != 0 {
        return Err(open_error(src, "WavPack DSD files are not supported"));
    }
    let probe = reader.read_vec_at(first.offset, (first.end - first.offset) as usize);
    let sample_rate = oxideav_wavpack::stream_sample_rate(&probe)
        .map_err(|e| open_error(src, format!("invalid WavPack file: {e}")))?
        .ok_or_else(|| open_error(src, "the WavPack sampling rate is not given"))?;
    let channels = oxideav_wavpack::multichannel_layout(&probe).map_err(|e| open_error(src, format!("invalid WavPack file: {e}")))?.channels;
    if sample_rate == 0 || sample_rate > 768_000 || channels == 0 || channels > 255 {
        return Err(open_error(src, "invalid WavPack stream parameters"));
    }
    let origin = first.first_sample;
    let bits: u16 = if first.flags & (WV_FLOAT_DATA | WV_INT32_DATA) != 0 { 32 } else { 8 * ((first.flags & 3) as u16 + 1) };
    let mut entries = Vec::with_capacity(sets.len());
    let mut total = 0u64;
    for s in &sets {
        let at = s.first_sample.saturating_sub(origin) as i64;
        entries.push(PacketEntry::slice(0, Some(at), Some(at), i64::from(s.samples), true, s.offset, (s.end - s.offset) as u32));
        total = total.max(at as u64 + u64::from(s.samples));
    }
    let stream = StreamDesc {
        index: 0,
        kind: MediaKind::Audio,
        codec: "wavpack".into(),
        time_base: (1, sample_rate as i32),
        channels: channels as u16,
        channel_layout: channel_layout_name(channels as u16),
        sample_rate,
        sample_fmt: if first.flags & WV_FLOAT_DATA != 0 {
            "fltp"
        } else if bits <= 16 {
            "s16p"
        } else {
            "s32p"
        }
        .into(),
        bits_per_sample: bits,
        ..Default::default()
    };
    Ok(build(reader, "wv", prefix, stream, entries, total))
}

/// Number of history samples a decorrelation pass of `term` is seeded with, per channel.
fn seed_count(term: i32) -> usize {
    match term {
        17 | 18 => 2,
        -3..=-1 => 1,
        1..=8 => term as usize,
        _ => 0,
    }
}

/// Puts the seed history of the fixed-lag passes (terms 2 to 8) in the order the codec crate expects, in every
/// block of `data`.
///
/// The WavPack encoders write the history of such a pass oldest sample first, a sample of channel A and then
/// the one of channel B (that is how the reference decoder and FFmpeg read it); the codec crate expects the
/// newest first, all of channel A and then all of channel B. The two agree for the terms 1, 17 and 18, which
/// is what the reference encoder starts its passes with, and only the first passes carry a history. Encoders
/// that start with a fixed-lag pass of 2 or more (FFmpeg's at its highest effort, the reference encoder's
/// extra modes) make the crate start from the wrong history, and the CRC of the block then fails. The CRC
/// tells which reading is the right one, so this is only used when the plain reading failed it.
fn rearrange_fixed_lag_seeds(data: &mut [u8]) {
    let mut pos = 0usize;
    while pos + WV_HEADER_LEN <= data.len() && &data[pos..pos + 4] == b"wvpk" {
        let declared = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
        let block_end = pos.saturating_add(8).saturating_add(declared).min(data.len());
        if block_end < pos + WV_HEADER_LEN {
            break;
        }
        let flags = u32::from_le_bytes([data[pos + 24], data[pos + 25], data[pos + 26], data[pos + 27]]);
        let channels = if flags & 4 != 0 { 1 } else { 2 };
        // The metadata sub-blocks: an id, a length in words (one byte, or three when the id has bit 7), the data.
        let (mut terms, mut seeds): (Option<Vec<i32>>, Option<std::ops::Range<usize>>) = (None, None);
        let mut p = pos + WV_HEADER_LEN;
        while p + 2 <= block_end {
            let id = data[p];
            let (words, head) = if id & 0x80 != 0 {
                if p + 4 > block_end {
                    break;
                }
                (usize::from(data[p + 1]) | usize::from(data[p + 2]) << 8 | usize::from(data[p + 3]) << 16, 4)
            } else {
                (usize::from(data[p + 1]), 2)
            };
            let len = (words * 2).saturating_sub(usize::from(id & 0x40 != 0));
            let Some(sub_end) = p.checked_add(head).and_then(|v| v.checked_add(len)) else { break };
            if sub_end > block_end {
                break;
            }
            match id & 0x3F {
                0x02 => terms = Some(data[p + head..sub_end].iter().map(|b| i32::from(b & 0x1F) - 5).collect()),
                0x04 => seeds = Some(p + head..sub_end),
                _ => {}
            }
            let Some(next_p) = p.checked_add(head).and_then(|v| v.checked_add(words * 2)) else { break };
            p = next_p;
        }
        if let (Some(terms), Some(seeds)) = (terms, seeds) {
            // The seeds of the passes come in the order of the terms (the first one first); a payload may stop
            // before the last pass.
            let mut at = seeds.start;
            for term in terms {
                let n = seed_count(term);
                if at + channels * n * 2 > seeds.end {
                    break;
                }
                if (2..=8).contains(&term) {
                    let words: Vec<[u8; 2]> = data[at..at + channels * n * 2].as_chunks::<2>().0.iter().map(|w| [w[0], w[1]]).collect();
                    // `words` is A0 B0 A1 B1… (A0 only when mono); the crate wants A(n-1)…A0 B(n-1)…B0.
                    let out = (0..channels).flat_map(|c| (0..n).rev().map(move |j| (j, c))).map(|(j, c)| words[j * channels + c]);
                    for (dst, w) in data[at..at + channels * n * 2].as_chunks_mut::<2>().0.iter_mut().zip(out) {
                        dst.copy_from_slice(&w);
                    }
                }
                at += channels * n * 2;
            }
        }
        pos = block_end;
    }
}

/// Decodes one set of WavPack blocks into engine samples.
pub(crate) fn decode_wavpack(stream: &StreamDesc, data: &[u8], pts: Option<i64>) -> Result<RawAudioFrame> {
    let fail = |reason: String| EngineError::Decoder { codec: "wavpack".into(), reason };
    let block = oxideav_wavpack::first_audio_block(data).map_err(|e| fail(e.to_string()))?.ok_or_else(|| fail("no audio in the packet".into()))?;
    let flags = block.header.flags.raw;
    let (float, int32, bytes) = (flags & WV_FLOAT_DATA != 0, flags & WV_INT32_DATA != 0, (flags & 3) + 1);
    let rejected = |e: oxideav_wavpack::Error| fail(e.to_string());
    let (mut decoded, mut crc_ok) = oxideav_wavpack::decode_multichannel_stream_muted(data).map_err(rejected)?;
    if !crc_ok {
        // See `rearrange_fixed_lag_seeds`: the other reading of the seeds is tried before giving up on the block.
        let mut fixed = data.to_vec();
        rearrange_fixed_lag_seeds(&mut fixed);
        if let Ok((again, true)) = oxideav_wavpack::decode_multichannel_stream_muted(&fixed) {
            (decoded, crc_ok) = (again, true);
        }
    }
    if !crc_ok {
        tracing::warn!("WavPack block at {:?}: the CRC of the decoded samples does not match, the block is muted", pts);
    }
    let scale = if int32 { 1.0 / 2_147_483_648.0 } else { 1.0 / (1u64 << (8 * bytes - 1)) as f32 };
    let samples: Vec<f32> =
        if float { decoded.samples.into_iter().map(|s| f32::from_bits(s as u32)).collect() } else { decoded.samples.into_iter().map(|s| s as f32 * scale).collect() };
    Ok(RawAudioFrame { samples, channels: decoded.channels.max(1) as u16, sample_rate: stream.sample_rate, pts })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chirp with a different frequency on every channel, in `bits`-bit integers.
    fn tone(frames: usize, channels: usize, bits: u32) -> Vec<i32> {
        let peak = f64::from((1u32 << (bits - 1)) - 1) * 0.6;
        (0..frames * channels)
            .map(|i| {
                let (n, c) = ((i / channels) as f64, (i % channels) as f64);
                ((n * (0.02 + 0.013 * c) * (1.0 + n * 1e-5)).sin() * peak + ((i * 7919) % 31) as f64) as i32
            })
            .collect()
    }

    fn open(bytes: Vec<u8>) -> Result<ContainerInput> {
        let reader = MediaReader::Memory(std::sync::Arc::new(bytes));
        let probe = reader.read_vec_at(0, 65536);
        let kind = detect(&reader, &probe).expect("recognised");
        parse(reader, "test", kind)
    }

    /// Everything the demuxer yields, decoded and concatenated.
    fn decode_all(c: &mut ContainerInput) -> Vec<f32> {
        let stream = c.streams[0].clone();
        let mut out = Vec::new();
        while let Some(p) = c.read_packet() {
            let frame = match stream.codec.as_str() {
                "tta" => decode_tta(&stream, p.data(), p.duration(), p.pts()),
                _ => decode_wavpack(&stream, p.data(), p.pts()),
            }
            .expect("decodes");
            out.extend(frame.samples);
        }
        out
    }

    fn scaled(pcm: &[i32], bits: u32) -> Vec<f32> {
        pcm.iter().map(|s| *s as f32 / (1u64 << (bits - 1)) as f32).collect()
    }

    fn id3v2(payload_len: usize) -> Vec<u8> {
        let mut tag = b"ID3\x04\x00\x00".to_vec();
        tag.extend([0, 0, ((payload_len >> 7) & 0x7F) as u8, (payload_len & 0x7F) as u8]);
        tag.extend(std::iter::repeat_n(0u8, payload_len));
        tag
    }

    #[test]
    fn tta_frames_are_cut_from_the_seek_table_and_decode_exactly() {
        for (channels, bits, rate) in [(2usize, 16u32, 44_100u32), (1, 16, 8_000), (2, 24, 96_000), (6, 24, 48_000)] {
            let pcm = tone(rate as usize * 5 / 2, channels, bits);
            let file = oxideav_tta::encode(&pcm, channels as u16, bits as u16, rate).unwrap();
            let mut c = open(file).unwrap();
            let s = &c.streams[0];
            assert_eq!((s.codec.as_str(), usize::from(s.channels), u32::from(s.bits_per_sample), s.sample_rate), ("tta", channels, bits, rate));
            assert!(c.entries.len() >= 2, "a frame lasts about a second");
            assert!((c.duration.unwrap() - 2.5).abs() < 1e-9);
            // Frames follow each other without a gap, and a seek can start at any of them.
            let mut next = 0;
            for e in &c.entries {
                assert_eq!(e.pts, Some(next));
                assert!(e.is_key);
                next += e.duration;
            }
            assert_eq!(decode_all(&mut c), scaled(&pcm, bits), "{channels} channels {bits} bits {rate} Hz");
        }
    }

    #[test]
    fn tta_after_an_id3v2_tag_and_before_trailing_tags() {
        let pcm = tone(30_000, 2, 16);
        let body = oxideav_tta::encode(&pcm, 2, 16, 44_100).unwrap();
        let mut file = id3v2(300);
        file.extend(&body);
        file.extend(b"TAG".iter().chain(std::iter::repeat_n(&0u8, 125)));
        let mut c = open(file).unwrap();
        assert_eq!(decode_all(&mut c), scaled(&pcm, 16));
    }

    #[test]
    fn tta_files_that_cannot_be_played_are_refused_by_name() {
        let pcm = tone(100_000, 2, 16); // three frames
        let body = oxideav_tta::encode(&pcm, 2, 16, 44_100).unwrap();
        // A password (format 2).
        let mut protected = body.clone();
        protected[4] = 2;
        let crc = tta_crc(&protected[..18]);
        protected[18..22].copy_from_slice(&crc.to_le_bytes());
        let err = open(protected).unwrap_err().to_string();
        assert!(err.contains("password"), "{err}");
        // A seek table that does not match its checksum.
        let mut damaged = body.clone();
        damaged[22] ^= 0x5A;
        let err = open(damaged).unwrap_err().to_string();
        assert!(err.contains("seek table"), "{err}");
        // A file cut in the middle of its frames plays what is there.
        let cut = body[..body.len() - 500].to_vec();
        let c = open(cut).unwrap();
        let full = open(body).unwrap();
        assert_eq!(c.entries.len() + 1, full.entries.len());
    }

    /// IEEE 802.3 CRC-32, as the TTA header uses.
    fn tta_crc(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for b in bytes {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
        !crc
    }

    #[test]
    fn wavpack_blocks_are_the_packets_and_decode_exactly() {
        let pcm = tone(20_000, 2, 16);
        let stream = oxideav_wavpack::encode_stream_stereo(&pcm, 4_000, 2).unwrap();
        let file = oxideav_wavpack::set_stream_sample_rate(&stream, 44_100).unwrap();
        let mut c = open(file).unwrap();
        let s = &c.streams[0];
        assert_eq!((s.codec.as_str(), s.channels, s.bits_per_sample, s.sample_rate), ("wavpack", 2, 16, 44_100));
        assert_eq!(c.entries.len(), 5);
        assert_eq!(c.entries.iter().map(|e| e.pts.unwrap()).collect::<Vec<_>>(), vec![0, 4_000, 8_000, 12_000, 16_000]);
        assert_eq!(decode_all(&mut c), scaled(&pcm, 16));
    }

    #[test]
    fn wavpack_multichannel_sets_are_one_packet_and_trailing_tags_are_ignored() {
        let pcm = tone(9_000, 6, 24);
        let stream = oxideav_wavpack::encode_multichannel_stream(&pcm, 6, 3_000, 3).unwrap();
        let mut file = id3v2(40);
        file.extend(oxideav_wavpack::set_stream_sample_rate(&stream, 48_000).unwrap());
        file.extend(b"APETAGEX".iter().chain(std::iter::repeat_n(&0u8, 100)));
        let mut c = open(file).unwrap();
        assert_eq!(c.streams[0].channels, 6);
        assert_eq!(c.entries.len(), 3, "six channels are three blocks of a set, and a set is one packet");
        assert_eq!(decode_all(&mut c), scaled(&pcm, 24));
    }

    #[test]
    fn wavpack_without_a_complete_block_or_in_dsd_is_refused() {
        let pcm = tone(2_000, 1, 16);
        let stream = oxideav_wavpack::encode_stream_mono(&pcm, 0, 2).unwrap();
        let file = oxideav_wavpack::set_stream_sample_rate(&stream, 44_100).unwrap();
        assert!(open(file[..file.len() - 10].to_vec()).unwrap_err().to_string().contains("no complete block"));
        let mut dsd = file.clone();
        dsd[27] |= 0x80;
        assert!(open(dsd).unwrap_err().to_string().contains("DSD"));
    }

    #[test]
    fn seed_histories_of_fixed_lag_passes_are_rearranged_for_the_codec_crate() {
        // A stereo block with two passes, terms 3 then 17 (+5 and a delta of 2 in the top bits), and the seeds
        // of the first one only: A0 B0 A1 B1 A2 B2, oldest first.
        let terms = [(3 + 5) | (2 << 5), (17 + 5) | (2 << 5)];
        let mut block = b"wvpk".to_vec();
        block.extend(0u32.to_le_bytes()); // size, set below
        block.extend([0x10, 0x04, 0, 0]); // version 4.16, track 0
        block.extend([0u8; 12]); // total samples, block index, block samples
        block.extend(0x0000_1800u32.to_le_bytes()); // initial + final block, stereo
        block.extend(0u32.to_le_bytes()); // crc
        block.extend([0x02, 1]); // decorrelation terms, one word
        block.extend(terms);
        let seeds: Vec<u8> = [10u16, 20, 11, 21, 12, 22].iter().flat_map(|v| v.to_le_bytes()).collect();
        block.extend([0x04, (seeds.len() / 2) as u8]);
        block.extend(&seeds);
        let size = (block.len() - 8) as u32;
        block[4..8].copy_from_slice(&size.to_le_bytes());
        rearrange_fixed_lag_seeds(&mut block);
        let at = block.len() - seeds.len();
        let words: Vec<u16> = block[at..].as_chunks::<2>().0.iter().map(|w| u16::from_le_bytes([w[0], w[1]])).collect();
        assert_eq!(words, [12, 11, 10, 22, 21, 20], "newest first, channel A and then channel B");
    }

    #[test]
    fn other_formats_are_not_taken_for_these() {
        let reader = MediaReader::Memory(std::sync::Arc::new([0xFF, 0xFB, 0x90, 0x00].repeat(8)));
        assert_eq!(detect(&reader, &reader.read_vec_at(0, 64)), None);
        let mut id3_mp3 = id3v2(20);
        id3_mp3.extend([0xFF, 0xFB, 0x90, 0x00].repeat(8));
        let reader = MediaReader::Memory(std::sync::Arc::new(id3_mp3));
        assert_eq!(detect(&reader, &reader.read_vec_at(0, 64)), None);
    }
}
