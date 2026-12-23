//! AVI demuxer (Microsoft RIFF `AVI `, OpenDML `AVIX` extensions).
//!
//! * `hdrl` gives the streams: `strh` (type, handler, `scale / rate`, start, sample size) and `strf`
//!   (`BITMAPINFOHEADER` or `WAVEFORMATEX`); the codec comes from the FourCC / format tag, and a codec the
//!   engine does not know keeps its own name so the player can refuse it by name.
//! * The chunk list comes from `idx1` when the file has a valid one (offsets relative to `movi` or absolute,
//!   told apart on the first entry); otherwise — damaged or live-recorded files, files made of several
//!   `RIFF AVIX` parts — `movi` is walked chunk by chunk.
//! * Video time is the chunk number (a zero-length chunk is a dropped frame and still takes its slot);
//!   audio time is the number of samples (constant-rate streams: bytes / block size; one chunk per
//!   `scale` units otherwise). MPEG audio, AC-3 and ADTS chunks are cut into frames with their own times,
//!   because muxers put several frames — or half of one — in a chunk.

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, PacketPayload, StreamDesc, channel_layout_name};
use crate::error::{EngineError, Result};
use crate::mpegps::Window;
use crate::rawaudio::{AudioFramer, TICKS_PER_SECOND};
use crate::reorder::{self, Key, Scheme, Tracker};

/// Whether `probe` starts like an AVI file.
pub(crate) fn detect(probe: &[u8]) -> bool {
    probe.len() >= 12 && &probe[..4] == b"RIFF" && matches!(&probe[8..12], b"AVI " | b"AVIX")
}

fn u16le(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32le(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// What `strh` and `strf` say about one stream.
#[derive(Default)]
struct Strl {
    kind: [u8; 4],
    handler: [u8; 4],
    scale: u32,
    rate: u32,
    start: u32,
    sample_size: u32,
    format: Vec<u8>,
    name: Option<String>,
}

/// Where the data chunks are and what the headers declared.
#[derive(Default)]
struct Layout {
    strls: Vec<Strl>,
    /// `(first chunk, end)` of every `movi` list.
    movi: Vec<(u64, u64)>,
    idx1: Option<(u64, u32)>,
    avih_micros_per_frame: u32,
    info: Vec<(String, String)>,
}

const MAX_WALK_DEPTH: usize = 16;
const MAX_IDX1_BYTES: u64 = 64 << 20;
const MAX_AUDIO_CHUNK_BYTES: u32 = 16 << 20;

fn walk(w: &mut Window, from: u64, to: u64, layout: &mut Layout, depth: usize) {
    if depth >= MAX_WALK_DEPTH {
        return;
    }
    let mut p = from;
    while p.saturating_add(8) <= to {
        let head = w.get(p, 12).to_vec();
        if head.len() < 8 {
            break;
        }
        let (id, size) = ([head[0], head[1], head[2], head[3]], u64::from(u32le(&head, 4)));
        let data = p.saturating_add(8);
        let end = data.saturating_add(size).min(to);
        let next = data.saturating_add(size).saturating_add(size & 1);
        if &id == b"LIST" && head.len() >= 12 {
            let list = [head[8], head[9], head[10], head[11]];
            match &list {
                b"hdrl" | b"odml" => walk(w, data.saturating_add(4), end, layout, depth + 1),
                b"strl" => {
                    let mut strl = Strl::default();
                    read_strl(w, data.saturating_add(4), end, &mut strl);
                    layout.strls.push(strl);
                }
                b"INFO" => read_info(w, data.saturating_add(4), end, &mut layout.info),
                b"movi" => layout.movi.push((data.saturating_add(4), end)),
                _ => {}
            }
        } else {
            match &id {
                b"avih" => layout.avih_micros_per_frame = u32le(w.get(data, 4), 0),
                b"idx1" => layout.idx1 = Some((data, size.min(u64::from(u32::MAX)) as u32)),
                _ => {}
            }
        }
        if next <= p {
            break;
        }
        p = next;
    }
}

fn read_strl(w: &mut Window, from: u64, to: u64, strl: &mut Strl) {
    let mut p = from;
    while p.saturating_add(8) <= to {
        let head = w.get(p, 8).to_vec();
        if head.len() < 8 {
            break;
        }
        let (id, size) = ([head[0], head[1], head[2], head[3]], u64::from(u32le(&head, 4)));
        let data = p.saturating_add(8);
        let len = size.min(to.saturating_sub(data)) as usize;
        match &id {
            b"strh" => {
                let b = w.get(data, len.min(56));
                strl.kind = [b.first().copied().unwrap_or(0), b.get(1).copied().unwrap_or(0), b.get(2).copied().unwrap_or(0), b.get(3).copied().unwrap_or(0)];
                strl.handler = [b.get(4).copied().unwrap_or(0), b.get(5).copied().unwrap_or(0), b.get(6).copied().unwrap_or(0), b.get(7).copied().unwrap_or(0)];
                strl.scale = u32le(b, 20);
                strl.rate = u32le(b, 24);
                strl.start = u32le(b, 28);
                strl.sample_size = u32le(b, 44);
            }
            b"strf" => strl.format = w.get(data, len.min(1 << 16)).to_vec(),
            b"strn" => {
                let b = w.get(data, len.min(256));
                strl.name = Some(String::from_utf8_lossy(b).trim_end_matches('\0').trim().to_owned()).filter(|s| !s.is_empty());
            }
            _ => {}
        }
        let next = data.saturating_add(size).saturating_add(size & 1);
        if next <= p {
            break;
        }
        p = next;
    }
}

fn read_info(w: &mut Window, from: u64, to: u64, out: &mut Vec<(String, String)>) {
    let mut p = from;
    while p.saturating_add(8) <= to {
        let head = w.get(p, 8).to_vec();
        if head.len() < 8 {
            break;
        }
        let size = u64::from(u32le(&head, 4));
        let key = match &head[..4] {
            b"INAM" => "title",
            b"IART" => "artist",
            b"IPRD" => "album",
            b"ICMT" => "comment",
            b"ICRD" => "date",
            b"IGNR" => "genre",
            b"ISFT" => "encoder",
            b"ICOP" => "copyright",
            _ => "",
        };
        if !key.is_empty() {
            let b = w.get(p.saturating_add(8), size.min(1024) as usize);
            let text = String::from_utf8_lossy(b).trim_end_matches('\0').trim().to_owned();
            if !text.is_empty() {
                out.push((key.to_owned(), text));
            }
        }
        let next = p.saturating_add(8).saturating_add(size).saturating_add(size & 1);
        if next <= p {
            break;
        }
        p = next;
    }
}

/// Engine codec name for a video FourCC; unknown ones keep their lower-cased FourCC.
pub(crate) fn video_codec(compression: [u8; 4], handler: [u8; 4]) -> String {
    let up = |f: [u8; 4]| String::from_utf8_lossy(&f).to_ascii_uppercase();
    let c = if compression == [0; 4] { up(handler) } else { up(compression) };
    match c.trim() {
        "XVID" | "DIVX" | "DX50" | "FMP4" | "MP4V" | "3IV2" | "DXGM" | "RMP4" | "SEDG" | "BLZ0" | "FVFW" | "M4S2" | "XVIX" | "DVX1" | "MP4S" | "EM4A" | "HDX4" | "UMP4"
        | "WV1F" => "mpeg4".into(),
        "H264" | "X264" | "AVC1" | "DAVC" | "VSSH" | "V264" | "H.264" | "AVC" => "h264".into(),
        "HEVC" | "H265" | "HVC1" | "X265" => "hevc".into(),
        "MJPG" | "JPEG" | "AVRN" | "LJPG" | "MJPA" | "MJPB" | "DMB1" => "mjpeg".into(),
        "MPG1" | "MPEG" | "PIM1" => "mpeg1video".into(),
        "MPG2" | "MP2V" | "MPEG2" | "HDV1" | "HDV2" => "mpeg2video".into(),
        "VP80" => "vp8".into(),
        "VP90" => "vp9".into(),
        "" | "\0\0\0\0" => "rawvideo".into(),
        other => other.to_ascii_lowercase(),
    }
}

/// Engine codec name for a WAVE format tag (and the sample width for PCM).
fn audio_codec(tag: u16, bits: u16) -> String {
    match tag {
        0x0001 => match bits {
            8 => "pcm_u8",
            24 => "pcm_s24le",
            32 => "pcm_s32le",
            _ => "pcm_s16le",
        }
        .into(),
        0x0003 => if bits == 64 { "pcm_f64le" } else { "pcm_f32le" }.into(),
        0x0002 => "adpcm_ms".into(),
        0x0006 => "pcm_alaw".into(),
        0x0007 => "pcm_mulaw".into(),
        0x0011 => "adpcm_ima_wav".into(),
        0x0050 => "mp2".into(),
        0x0055 => "mp3".into(),
        0x2000 => "ac3".into(),
        0x2001 => "dts".into(),
        0x00FF | 0x1600 | 0x706D | 0xA106 => "aac".into(),
        0x1602 => "aac_latm".into(),
        0x0160 => "wmav1".into(),
        0x0161 => "wmav2".into(),
        0x0162 => "wmapro".into(),
        0x0163 => "wmalossless".into(),
        0xF1AC => "flac".into(),
        0x566F => "vorbis".into(),
        other => format!("wav_{other:04x}"),
    }
}

/// Whether a video chunk starts a picture a decoder can begin from, judging by its first bytes.
fn video_chunk_is_key(codec: &str, head: &[u8]) -> bool {
    let nal = |hevc: bool| {
        let mut i = 0;
        while i + 3 < head.len() {
            if head[i..i + 3] == [0, 0, 1] {
                let t = if hevc { (head[i + 3] >> 1) & 0x3F } else { head[i + 3] & 0x1F };
                if (!hevc && t == 5) || (hevc && (16..=23).contains(&t)) {
                    return true;
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        false
    };
    match codec {
        "mpeg4" => head.windows(5).find(|w| w[..4] == [0, 0, 1, 0xB6]).is_none_or(|w| w[4] >> 6 == 0),
        "h264" => nal(false),
        "hevc" => nal(true),
        "mpeg1video" | "mpeg2video" => {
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
        "vp8" => head.first().is_some_and(|b| b & 1 == 0),
        _ => true,
    }
}

/// One stream while the chunk list is walked.
struct State {
    stream: usize,
    video: bool,
    codec: String,
    /// Units of the stream time base consumed so far (frames, or samples).
    units: i64,
    start: i64,
    sample_size: u32,
    framer: Option<AudioFramer>,
    first_push: bool,
    start_ticks: i64,
    idx_keys_seen: bool,
    /// ADPCM: chunks are made of whole blocks of `block_align` bytes, each holding a fixed number of samples.
    adpcm: Option<AdpcmBlocks>,
}

#[derive(Clone, Copy)]
struct AdpcmBlocks {
    block_align: usize,
    channels: usize,
    samples_per_block: usize,
}

struct Chunk {
    stream_no: usize,
    /// File position of the data (after the 8-byte chunk header) and its size.
    at: u64,
    size: u32,
    /// Key flag from `idx1`, when the chunk came from the index.
    key: Option<bool>,
}

/// Reads an AVI file.
pub(crate) fn parse(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let file_len = reader.len();
    let mut w = Window::new(&reader);
    let mut layout = Layout::default();
    let mut pos = 0u64;
    while pos.saturating_add(12) <= file_len {
        let head = w.get(pos, 12).to_vec();
        if head.len() < 12 || &head[..4] != b"RIFF" {
            break;
        }
        let size = u64::from(u32le(&head, 4));
        let end = pos.saturating_add(8).saturating_add(size).min(file_len);
        walk(&mut w, pos.saturating_add(12), end, &mut layout, 0);
        let next = pos.saturating_add(8).saturating_add(size).saturating_add(size & 1);
        if next <= pos {
            break;
        }
        pos = next;
    }
    let open_err = |reason: &str| EngineError::Open { input: src.to_owned(), reason: reason.into() };
    if layout.strls.is_empty() {
        return Err(open_err("AVI has no stream headers"));
    }
    if layout.movi.is_empty() {
        return Err(open_err("AVI has no movi list"));
    }

    // Streams.
    let mut streams: Vec<StreamDesc> = Vec::new();
    let mut states: Vec<Option<State>> = Vec::new();
    for strl in &layout.strls {
        let video = &strl.kind == b"vids";
        let audio = &strl.kind == b"auds";
        if !video && !audio {
            states.push(None);
            continue;
        }
        let index = streams.len();
        let (scale, rate) = (u64::from(strl.scale.max(1)), u64::from(strl.rate.max(1)));
        let g = gcd(scale, rate).max(1);
        let (mut s_red, mut r_red) = (scale / g, rate / g);
        while s_red > i32::MAX as u64 || r_red > i32::MAX as u64 {
            s_red = (s_red >> 1).max(1);
            r_red = (r_red >> 1).max(1);
        }
        let (scale, rate) = (s_red as i32, r_red as i32);
        let mut st = StreamDesc {
            index,
            kind: if video { MediaKind::Video } else { MediaKind::Audio },
            title: strl.name.clone(),
            is_default: !streams.iter().any(|s| s.kind == if video { MediaKind::Video } else { MediaKind::Audio }),
            ..Default::default()
        };
        let mut framer = None;
        let mut adpcm: Option<AdpcmBlocks> = None;
        let codec;
        if video {
            let f = &strl.format;
            let compression = [f.get(16).copied().unwrap_or(0), f.get(17).copied().unwrap_or(0), f.get(18).copied().unwrap_or(0), f.get(19).copied().unwrap_or(0)];
            let bits = u16le(f, 14);
            // BI_RGB: an uncompressed bitmap, whatever the handler says.
            codec = if compression == [0; 4] && matches!(bits, 15 | 16 | 24 | 32) { "bi_rgb".to_owned() } else { video_codec(compression, strl.handler) };
            st.codec = codec.clone();
            st.width = u32le(f, 4);
            st.height = (u32le(f, 8) as i32).unsigned_abs();
            st.bottom_up = (u32le(f, 8) as i32) > 0;
            st.time_base = (scale, rate);
            st.fps = Some((rate as u32, scale as u32));
            st.bit_depth = 8;
            // Everything after the 40-byte header is codec data (`biSize` may or may not count it).
            st.extra_data = f.get(40..).unwrap_or(&[]).to_vec();
            // biBitCount: some codecs (HuffYUV) tell their colour space by it.
            st.bits_per_sample = u16le(f, 14);
        } else {
            let f = &strl.format;
            let mut tag = u16le(f, 0);
            let (channels, rate_hz, avg, bits) = (u16le(f, 2), u32le(f, 4), u32le(f, 8), u16le(f, 14));
            let extra_len = usize::from(u16le(f, 16)).min(f.len().saturating_sub(18));
            let extra = f.get(18..18 + extra_len).unwrap_or(&[]);
            if tag == 0xFFFE && extra.len() >= 22 {
                tag = u16le(extra, 8); // WAVE_FORMAT_EXTENSIBLE: the real tag opens the sub-format GUID
            }
            codec = audio_codec(tag, bits);
            st.codec = codec.clone();
            st.channels = channels.max(1);
            st.channel_layout = channel_layout_name(st.channels);
            st.sample_rate = rate_hz;
            st.bits_per_sample = bits;
            st.bit_rate = (avg > 0).then(|| u64::from(avg) * 8);
            st.extra_data = if matches!(tag, 0x00FF | 0x706D | 0xA106) { extra.to_vec() } else { Vec::new() };
            st.time_base = (scale, rate);
            if matches!(codec.as_str(), "adpcm_ima_wav" | "adpcm_ms") {
                let block_align = usize::from(u16le(f, 12));
                let Some(samples_per_block) = crate::adpcm::samples_per_block(&codec, block_align, usize::from(st.channels)) else {
                    return Err(open_err(&format!("AVI ADPCM audio with an unusable block size ({block_align} bytes)")));
                };
                st.block_align = block_align as u32;
                st.bits_per_sample = 4;
                st.sample_fmt = "s16".into();
                st.extra_data = extra.to_vec();
                // Time runs in sample frames: the declared `scale / rate` is blocks per byte rate and only approximates it.
                st.time_base = (1, rate_hz.max(1) as i32);
                adpcm = Some(AdpcmBlocks { block_align, channels: usize::from(st.channels), samples_per_block });
            }
            if matches!(codec.as_str(), "mp3" | "mp2" | "ac3" | "dts") || (codec == "aac" && tag == 0x1600) {
                framer = Some(AudioFramer::new(None));
                st.time_base = (1, TICKS_PER_SECOND as i32);
            }
        }
        let start_ticks = (i128::from(strl.start) * i128::from(scale) * i128::from(TICKS_PER_SECOND) / i128::from(rate)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        // The stream start, in the units the stream counts in.
        let start_units = match adpcm {
            Some(_) => (i128::from(strl.start) * i128::from(scale) * i128::from(st.sample_rate) / i128::from(rate)) as i64,
            None => i64::from(strl.start),
        };
        streams.push(st);
        states.push(Some(State {
            stream: index,
            video,
            codec,
            units: 0,
            start: start_units,
            sample_size: if video { 0 } else { strl.sample_size },
            framer,
            first_push: true,
            start_ticks,
            idx_keys_seen: false,
            adpcm,
        }));
    }
    if streams.is_empty() {
        return Err(open_err("AVI has no audio or video stream"));
    }

    let chunks = match index_from_idx1(&mut w, &layout, file_len) {
        Some(c) => c,
        None => scan_movi(&mut w, &layout),
    };
    let from_index = chunks.first().is_some_and(|c| c.key.is_some());
    // An index whose video chunks are never flagged as key frames is not trusted for that: judge by content.
    if from_index {
        for c in &chunks {
            if c.key == Some(true)
                && let Some(Some(s)) = states.get_mut(c.stream_no)
            {
                s.idx_keys_seen = true;
            }
        }
    }

    let mut entries: Vec<PacketEntry> = Vec::with_capacity(chunks.len());
    for c in &chunks {
        let Some(Some(s)) = states.get_mut(c.stream_no) else { continue };
        if s.video {
            let pts = s.start + s.units;
            s.units += 1;
            if c.size == 0 {
                continue; // a dropped frame keeps its slot in time
            }
            let key = match c.key {
                Some(k) if s.idx_keys_seen => k,
                _ => video_chunk_is_key(&s.codec, w.get(c.at, 96)),
            };
            entries.push(PacketEntry::slice(s.stream, Some(pts), Some(pts), 1, key, c.at, c.size));
        } else if let Some(framer) = s.framer.as_mut() {
            let total = c.size.min(MAX_AUDIO_CHUNK_BYTES) as usize;
            let mut off = 0usize;
            while off < total {
                let take = (total - off).min(64 * 1024);
                let data = w.get(c.at.saturating_add(off as u64), take).to_vec();
                if data.is_empty() {
                    break;
                }
                let first = std::mem::take(&mut s.first_push).then_some(s.start_ticks);
                for f in framer.push(&data, first) {
                    if f.extends_previous {
                        continue;
                    }
                    entries.push(PacketEntry::inline(s.stream, f.time, f.time, f.ticks, true, f.data));
                }
                off += data.len();
            }
        } else if let Some(a) = s.adpcm {
            let whole = c.size as usize / a.block_align;
            let tail = c.size as usize % a.block_align;
            let mut frames = (whole * a.samples_per_block) as i64;
            let mut bytes = whole * a.block_align;
            if tail > 0
                && let Some(n) = crate::adpcm::samples_per_block(&s.codec, tail, a.channels)
            {
                frames += n as i64;
                bytes += tail;
            }
            if frames > 0 {
                let pts = s.start + s.units;
                s.units += frames;
                entries.push(PacketEntry::slice(s.stream, Some(pts), Some(pts), frames, true, c.at, bytes as u32));
            }
        } else {
            let pts = s.start + s.units;
            let n = if s.sample_size > 0 { i64::from(c.size / s.sample_size.max(1)) } else { 1 };
            s.units += n;
            if c.size > 0 {
                entries.push(PacketEntry::slice(s.stream, Some(pts), Some(pts), n.max(1), true, c.at, c.size));
            }
        }
    }
    if entries.is_empty() {
        return Err(open_err("AVI has no data chunks"));
    }
    for state in states.iter().flatten() {
        let Some(f) = &state.framer else { continue };
        let st = &mut streams[state.stream];
        if f.sample_rate > 0 {
            st.sample_rate = f.sample_rate;
            st.channels = f.channels;
            st.channel_layout = channel_layout_name(f.channels);
        }
        if let Some(k) = f.kind() {
            st.codec = k.codec_name().into();
        }
    }

    reorder_video(&mut entries, &streams, &reader);

    let mut earliest: Option<f64> = None;
    let mut latest: Option<f64> = None;
    for e in &entries {
        let tb = streams[e.stream_index].time_base_sec();
        if let Some(p) = e.pts {
            let (a, b) = (p as f64 * tb, (p + e.duration) as f64 * tb);
            earliest = Some(earliest.map_or(a, |x| x.min(a)));
            latest = Some(latest.map_or(b, |x| x.max(b)));
        }
    }
    let start = earliest.unwrap_or(0.0);
    let duration = latest.map(|l| l - start).filter(|d| *d > 0.0);
    Ok(ContainerInput {
        format_name: "avi".into(),
        duration,
        start_time: start,
        bit_rate: duration.map(|d| (file_len as f64 * 8.0 / d) as u64),
        size_bytes: Some(file_len),
        seekable: true,
        metadata: layout.info,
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

/// AVI numbers its video chunks in decoding order and stores no presentation times. For the codecs that
/// reorder pictures, gives each picture the slot at which it is shown (see [`reorder`]).
fn reorder_video(entries: &mut [PacketEntry], streams: &[StreamDesc], reader: &MediaReader) {
    for (stream, desc) in streams.iter().enumerate() {
        if desc.kind != MediaKind::Video {
            continue;
        }
        let Some(scheme) = Scheme::for_codec(&desc.codec) else { continue };
        let picture: Vec<usize> = entries.iter().enumerate().filter(|(_, e)| e.stream_index == stream).map(|(i, _)| i).collect();
        let mut tracker = Tracker::new(scheme);
        let keys: Vec<Option<Key>> = picture
            .iter()
            .map(|&i| match &entries[i].payload {
                PacketPayload::Slice { offset, size } => {
                    let offset = *offset;
                    tracker.push(*size as usize, &mut |n| reader.read_vec_at(offset, n))
                }
                _ => None,
            })
            .collect();
        let slots: Vec<i64> = picture.iter().map(|&i| entries[i].dts.unwrap_or(0)).collect();
        for (&i, pts) in picture.iter().zip(reorder::assign(&slots, &keys)) {
            entries[i].pts = Some(pts);
        }
    }
}

/// `NNdc`-style chunk id → stream number and whether it carries stream data.
fn chunk_stream(id: [u8; 4]) -> Option<usize> {
    let (a, b) = (id[0], id[1]);
    if !(a.is_ascii_digit() && b.is_ascii_digit()) {
        return None;
    }
    matches!(&id[2..], b"dc" | b"db" | b"wb" | b"tx").then(|| usize::from(a - b'0') * 10 + usize::from(b - b'0'))
}

/// The chunk list from `idx1`, if the file has one that matches the data (checked on its first entry).
fn index_from_idx1(w: &mut Window, layout: &Layout, file_len: u64) -> Option<Vec<Chunk>> {
    let (at, size) = layout.idx1?;
    // Several RIFF parts (OpenDML) are indexed by `indx`/`ix##` chunks, which are not read: walk them.
    if layout.movi.len() != 1 || size < 16 {
        return None;
    }
    let avail = u64::from(size).min(file_len.saturating_sub(at)).min(MAX_IDX1_BYTES) as usize;
    if avail < 16 {
        return None;
    }
    let raw = w.get(at, avail).to_vec();
    let entries: Vec<([u8; 4], u32, u32, u32)> = raw.as_chunks::<16>().0.iter().map(|e| ([e[0], e[1], e[2], e[3]], u32le(e, 4), u32le(e, 8), u32le(e, 12))).collect();
    let first = entries.iter().find(|e| chunk_stream(e.0).is_some())?;
    let (first_chunk, _) = layout.movi[0];
    // The first entry is the first chunk of `movi`: its offset tells where offsets start from.
    let base = first_chunk.checked_sub(u64::from(first.2))?;
    let ok = |w: &mut Window, e: &([u8; 4], u32, u32, u32)| base.checked_add(u64::from(e.2)).is_some_and(|p| w.get(p, 4) == e.0);
    if !ok(w, first) {
        return None;
    }
    let mut out = Vec::with_capacity(entries.len());
    for e in &entries {
        let Some(stream_no) = chunk_stream(e.0) else { continue };
        let Some(at) = base.checked_add(u64::from(e.2)).and_then(|p| p.checked_add(8)) else { continue };
        if at.saturating_add(u64::from(e.3)) > file_len {
            // A truncated file: keep what is there.
            if at >= file_len {
                break;
            }
            continue;
        }
        out.push(Chunk { stream_no, at, size: e.3, key: Some(e.1 & 0x10 != 0) });
    }
    // The last entry must also line up, otherwise the index belongs to something else.
    if let Some(last) = entries.iter().rev().find(|e| chunk_stream(e.0).is_some())
        && !ok(w, last)
        && base.saturating_add(u64::from(last.2)) < file_len
    {
        return None;
    }
    (!out.is_empty()).then_some(out)
}

/// The chunk list by walking every `movi` list.
fn scan_movi(w: &mut Window, layout: &Layout) -> Vec<Chunk> {
    let mut out = Vec::new();
    for &(from, to) in &layout.movi {
        let mut p = from;
        while p.saturating_add(8) <= to {
            let head = w.get(p, 12).to_vec();
            if head.len() < 8 {
                break;
            }
            let id = [head[0], head[1], head[2], head[3]];
            let size = u64::from(u32le(&head, 4));
            if &id == b"LIST" {
                p = p.saturating_add(12); // `rec ` lists: their chunks follow the list header
                continue;
            }
            if let Some(stream_no) = chunk_stream(id) {
                if p.saturating_add(8).saturating_add(size) > to {
                    break; // truncated last chunk
                }
                out.push(Chunk { stream_no, at: p + 8, size: size as u32, key: None });
            }
            let next = p.saturating_add(8).saturating_add(size).saturating_add(size & 1);
            if next <= p {
                break;
            }
            p = next;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
        if data.len() % 2 == 1 {
            v.push(0);
        }
        v
    }

    fn list(kind: &[u8; 4], parts: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = kind.iter().copied().chain(parts.concat()).collect();
        chunk(b"LIST", &body)
    }

    fn strh(kind: &[u8; 4], handler: &[u8; 4], scale: u32, rate: u32, sample_size: u32) -> Vec<u8> {
        let mut h = vec![0u8; 56];
        h[..4].copy_from_slice(kind);
        h[4..8].copy_from_slice(handler);
        h[20..24].copy_from_slice(&scale.to_le_bytes());
        h[24..28].copy_from_slice(&rate.to_le_bytes());
        h[44..48].copy_from_slice(&sample_size.to_le_bytes());
        chunk(b"strh", &h)
    }

    fn video_strf(fourcc: &[u8; 4], w: u32, h: u32) -> Vec<u8> {
        let mut f = vec![0u8; 40];
        f[..4].copy_from_slice(&40u32.to_le_bytes());
        f[4..8].copy_from_slice(&w.to_le_bytes());
        f[8..12].copy_from_slice(&h.to_le_bytes());
        f[16..20].copy_from_slice(fourcc);
        chunk(b"strf", &f)
    }

    fn audio_strf(tag: u16, channels: u16, rate: u32, bits: u16, block: u16) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&tag.to_le_bytes());
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
        f.extend_from_slice(&block.to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        f.extend_from_slice(&0u16.to_le_bytes());
        chunk(b"strf", &f)
    }

    /// An AVI with one 25 fps video stream (MPEG-4, 3 frames, the second dropped) and one PCM stream.
    fn small_avi(with_index: bool) -> Vec<u8> {
        let hdrl = list(
            b"hdrl",
            &[
                chunk(b"avih", &[0u8; 56]),
                list(b"strl", &[strh(b"vids", b"XVID", 1, 25, 0), video_strf(b"XVID", 64, 48)]),
                list(b"strl", &[strh(b"auds", &[0; 4], 1, 8000, 2), audio_strf(1, 1, 8000, 16, 2)]),
            ],
        );
        // Chunk contents: two real video frames (an I-VOP and a P-VOP), a dropped one, PCM in two chunks.
        let ivop = [0, 0, 1, 0xB6, 0x10, 1, 2, 3];
        let pvop = [0, 0, 1, 0xB6, 0x50, 4, 5];
        let chunks: Vec<(&[u8; 4], Vec<u8>, u32)> =
            vec![(b"00dc", ivop.to_vec(), 0x10), (b"01wb", vec![1; 640], 0x10), (b"00dc", pvop.to_vec(), 0), (b"00dc", Vec::new(), 0), (b"01wb", vec![2; 640], 0x10)];
        let mut movi_body = b"movi".to_vec();
        let mut idx = Vec::new();
        for (id, data, flags) in &chunks {
            idx.extend_from_slice(*id);
            idx.extend_from_slice(&flags.to_le_bytes());
            idx.extend_from_slice(&(movi_body.len() as u32).to_le_bytes());
            idx.extend_from_slice(&(data.len() as u32).to_le_bytes());
            movi_body.extend(chunk(id, data));
        }
        let movi = chunk(b"LIST", &movi_body);
        let mut body = b"AVI ".to_vec();
        body.extend(hdrl);
        body.extend(chunk(b"JUNK", &[0; 6]));
        body.extend(movi);
        if with_index {
            body.extend(chunk(b"idx1", &idx));
        }
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend(body);
        file
    }

    fn open(bytes: Vec<u8>) -> ContainerInput {
        parse(MediaReader::from_vec(bytes), "t.avi").expect("parses")
    }

    #[test]
    fn streams_codecs_and_times_come_from_the_headers() {
        let c = open(small_avi(true));
        assert_eq!(c.streams.len(), 2);
        assert_eq!((c.streams[0].kind, c.streams[0].codec.as_str(), c.streams[0].width, c.streams[0].height), (MediaKind::Video, "mpeg4", 64, 48));
        assert_eq!(c.streams[0].fps, Some((25, 1)));
        assert_eq!((c.streams[1].codec.as_str(), c.streams[1].sample_rate, c.streams[1].channels), ("pcm_s16le", 8000, 1));
        let video: Vec<_> = c.entries.iter().filter(|e| e.stream_index == 0).map(|e| (e.pts, e.is_key)).collect();
        // The dropped frame (third chunk of the video stream) takes its slot but has no packet.
        assert_eq!(video, vec![(Some(0), true), (Some(1), false)]);
        let audio: Vec<_> = c.entries.iter().filter(|e| e.stream_index == 1).map(|e| (e.pts, e.duration)).collect();
        assert_eq!(audio, vec![(Some(0), 320), (Some(320), 320)], "320 samples per 640-byte chunk of 16-bit mono");
        assert!((c.duration.unwrap() - 0.08).abs() < 1e-9, "two audio chunks of 40 ms");
    }

    #[test]
    fn without_an_index_the_movi_list_is_walked_and_keys_come_from_the_content() {
        let c = open(small_avi(false));
        let video: Vec<_> = c.entries.iter().filter(|e| e.stream_index == 0).map(|e| (e.pts, e.is_key)).collect();
        assert_eq!(video, vec![(Some(0), true), (Some(1), false)], "an I-VOP is a key frame, a P-VOP is not");
        assert_eq!(c.entries.len(), 4);
    }

    #[test]
    fn a_bad_index_is_ignored() {
        let mut bytes = small_avi(true);
        // Corrupt the offset of the first index entry.
        let at = bytes.windows(4).rposition(|w| w == b"idx1").unwrap() + 8 + 8;
        bytes[at..at + 4].copy_from_slice(&0x7fff_0000u32.to_le_bytes());
        let c = open(bytes);
        assert_eq!(c.entries.len(), 4, "falls back to walking the chunks");
    }

    #[test]
    fn codec_names() {
        assert_eq!(video_codec(*b"DX50", [0; 4]), "mpeg4");
        assert_eq!(video_codec(*b"x264", [0; 4]), "h264");
        assert_eq!(video_codec([0; 4], *b"MJPG"), "mjpeg");
        assert_eq!(video_codec(*b"WMV2", [0; 4]), "wmv2");
        assert_eq!(audio_codec(0x55, 0), "mp3");
        assert_eq!(audio_codec(1, 24), "pcm_s24le");
        assert_eq!(audio_codec(0x2000, 0), "ac3");
        assert_eq!(audio_codec(0x0161, 0), "wmav2");
    }

    #[test]
    fn key_frames_are_recognised_from_the_content() {
        assert!(video_chunk_is_key("mpeg4", &[0, 0, 1, 0xB6, 0x10]));
        assert!(!video_chunk_is_key("mpeg4", &[0, 0, 1, 0xB6, 0x50]));
        assert!(video_chunk_is_key("h264", &[0, 0, 0, 1, 0x65, 0x88]));
        assert!(!video_chunk_is_key("h264", &[0, 0, 0, 1, 0x41, 0x88]));
        assert!(video_chunk_is_key("mjpeg", &[0xFF, 0xD8]));
    }

    #[test]
    fn corrupt_nested_lists_and_huge_strh_values_do_not_overflow() {
        // Deeply nested `LIST hdrl` boxes must stop at MAX_WALK_DEPTH instead of blowing the stack.
        let mut nested = Vec::new();
        for _ in 0..64 {
            nested = list(b"hdrl", &[nested]);
        }
        let mut body = b"AVI ".to_vec();
        body.extend(nested);
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend(body);
        assert!(parse(MediaReader::from_vec(file), "nested.avi").is_err());

        // Huge scale / rate / start values in `strh` must produce positive time_base without overflowing.
        let mut h = vec![0u8; 56];
        h[..4].copy_from_slice(b"vids");
        h[4..8].copy_from_slice(b"XVID");
        h[20..24].copy_from_slice(&0x8000_0001u32.to_le_bytes());
        h[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        h[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        let hdrl = list(b"hdrl", &[list(b"strl", &[chunk(b"strh", &h), video_strf(b"XVID", 64, 48)])]);
        let movi = list(b"movi", &[chunk(b"00dc", &[0, 0, 1, 0xB6, 0x10])]);
        let mut body = b"AVI ".to_vec();
        body.extend(hdrl);
        body.extend(movi);
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend(body);
        let c = open(file);
        assert!(c.streams[0].time_base.0 > 0 && c.streams[0].time_base.1 > 0);
    }
}
