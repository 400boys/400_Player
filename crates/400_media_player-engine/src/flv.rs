//! FLV (Flash Video) demuxer.
//!
//! A FLV file is a header followed by tags: audio (8), video (9) and script data (18, the `onMetaData`
//! AMF0 object). What a tag holds is told by its own first byte, so the streams are described by what the
//! file contains and not by what a muxer usually writes:
//!
//! * the **codec** comes from the codec id of the first video tag (Sorenson H.263 `flv1`, Screen Video,
//!   VP6, H.264, the old HEVC id 12, or the FourCC of an *enhanced FLV* tag) and from the sound format of
//!   the first audio tag; a codec the engine cannot decode keeps its real name, so that it is refused by
//!   name instead of being fed to a decoder that does not know it;
//! * the **size** comes from `onMetaData`, then from the first picture itself (H.264/HEVC parameter sets,
//!   the H.263 picture header); a video stream whose size cannot be found is not given an invented one;
//! * the **sound** parameters come from the AAC `AudioSpecificConfig` or the first MPEG audio frame, not
//!   from the tag header, which always claims 44.1 kHz for those;
//! * a stream that has no tag does not exist.

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, StreamDesc};
use crate::error::{EngineError, Result};
use crate::util::Window;

fn u24(b: &[u8]) -> u32 {
    (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2])
}

fn i24(b: &[u8]) -> i64 {
    let v = u24(b) as i64;
    if v & 0x80_0000 != 0 { v - 0x100_0000 } else { v }
}

// -------------------------------------------------------------------------------------------------
// onMetaData (AMF0)
// -------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Amf {
    Num(f64),
    Bool(bool),
    Str(String),
    Obj(Vec<(String, Amf)>),
    Other,
}

fn amf_str(b: &mut &[u8], long: bool) -> Option<String> {
    let n = if long { 4 } else { 2 };
    let len = b.get(..n)?.iter().fold(0usize, |v, &x| (v << 8) | usize::from(x));
    let end = n.checked_add(len)?;
    let s = b.get(n..end)?;
    *b = &b[end..];
    Some(String::from_utf8_lossy(s).into_owned())
}

fn amf_value(b: &mut &[u8], depth: u32) -> Option<Amf> {
    if depth > 8 {
        return None;
    }
    let t = *b.first()?;
    *b = &b[1..];
    Some(match t {
        0 => {
            let n = f64::from_be_bytes(b.get(..8)?.try_into().ok()?);
            *b = &b[8..];
            Amf::Num(n)
        }
        1 => {
            let v = *b.first()? != 0;
            *b = &b[1..];
            Amf::Bool(v)
        }
        2 => Amf::Str(amf_str(b, false)?),
        12 => Amf::Str(amf_str(b, true)?),
        3 | 8 => {
            if t == 8 {
                *b = b.get(4..)?; // approximate count: the end marker is what counts
            }
            let mut props = Vec::new();
            for _ in 0..4096 {
                if b.len() >= 3 && b[0] == 0 && b[1] == 0 && b[2] == 9 {
                    *b = &b[3..];
                    break;
                }
                let key = amf_str(b, false)?;
                props.push((key, amf_value(b, depth + 1)?));
            }
            Amf::Obj(props)
        }
        10 => {
            let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?);
            *b = &b[4..];
            for _ in 0..n.min(65_536) {
                amf_value(b, depth + 1)?;
            }
            Amf::Other
        }
        11 => {
            *b = b.get(10..)?;
            Amf::Other
        }
        5 | 6 | 9 => Amf::Other,
        _ => return None,
    })
}

/// The properties of the `onMetaData` script tag, if `body` is one.
fn parse_metadata(body: &[u8]) -> Vec<(String, Amf)> {
    let mut b = body;
    if amf_value(&mut b, 0) != Some(Amf::Str("onMetaData".into())) {
        return Vec::new();
    }
    match amf_value(&mut b, 0) {
        Some(Amf::Obj(p)) => p,
        _ => Vec::new(),
    }
}

fn prop_num(props: &[(String, Amf)], key: &str) -> Option<f64> {
    props.iter().find_map(|(k, v)| match v {
        Amf::Num(n) if k == key && n.is_finite() && *n > 0.0 => Some(*n),
        _ => None,
    })
}

// -------------------------------------------------------------------------------------------------
// What the first pictures and sounds say about themselves
// -------------------------------------------------------------------------------------------------

/// Width and height from the picture header of a Sorenson H.263 (`flv1`) frame.
pub(crate) fn flv1_dimensions(frame: &[u8]) -> Option<(u32, u32)> {
    let mut bits = 0u64;
    let mut have = 0u32;
    let mut at = 0usize;
    let mut take = |n: u32| -> Option<u32> {
        while have < n {
            bits = (bits << 8) | u64::from(*frame.get(at)?);
            at += 1;
            have += 8;
        }
        have -= n;
        Some(((bits >> have) & ((1u64 << n) - 1)) as u32)
    };
    if take(17)? != 1 {
        return None;
    }
    let version = take(5)?;
    if version > 1 {
        return None;
    }
    take(8)?; // temporal reference
    let (w, h) = match take(3)? {
        0 => (take(8)?, take(8)?),
        1 => (take(16)?, take(16)?),
        2 => (352, 288),
        3 => (176, 144),
        4 => (128, 96),
        5 => (320, 240),
        6 => (160, 120),
        _ => return None,
    };
    (w > 0 && h > 0).then_some((w, h))
}

/// Channel count of an AAC `AudioSpecificConfig`; `None` when it is defined by an in-band program config.
fn asc_channels(asc: &[u8]) -> Option<u16> {
    let bit = |i: usize| -> Option<u32> { Some(u32::from(asc.get(i / 8)? >> (7 - i % 8) & 1)) };
    let read = |from: usize, n: usize| -> Option<u32> { (from..from + n).try_fold(0u32, |v, i| Some(v << 1 | bit(i)?)) };
    let mut pos = 5;
    if read(0, 5)? == 31 {
        pos += 6;
    }
    pos += if read(pos, 4)? == 15 { 28 } else { 4 };
    match read(pos, 4)? {
        0 => None,
        7 => Some(8),
        c @ 1..=6 => Some(c as u16),
        _ => None,
    }
}

fn video_size_from_config(codec: &str, extra: &[u8]) -> Option<(u32, u32)> {
    match codec {
        "h264" => {
            let cfg = rff_format::avc::parse_avcc(extra)?;
            rff_format::avc::find_sps_annexb(&cfg.headers_annexb).and_then(rff_format::avc::sps_dimensions)
        }
        "hevc" => {
            let cfg = rff_format::hvc::parse_hvcc(extra)?;
            rff_format::hvc::find_nal_annexb(&cfg.headers_annexb, 33).and_then(rff_format::hvc::sps_dimensions)
        }
        _ => None,
    }
}

fn snap_fps(fps: f64) -> (u32, u32) {
    let fps = if fps.is_finite() { fps.clamp(0.1, 1000.0) } else { 25.0 };
    for (n, d) in [(24_000, 1001), (30_000, 1001), (60_000, 1001), (120_000, 1001)] {
        if (fps - f64::from(n) / f64::from(d)).abs() < 0.005 {
            return (n, d);
        }
    }
    if (fps - fps.round()).abs() < 0.005 { (fps.round().max(1.0) as u32, 1) } else { ((fps * 1000.0).round().max(1.0) as u32, 1000) }
}

// -------------------------------------------------------------------------------------------------
// The demuxer
// -------------------------------------------------------------------------------------------------

struct Sound {
    codec: String,
    rate: u32,
    channels: u16,
    bits: u16,
}

/// What the sound format of an audio tag declares: codec, and the parameters the tag header is trusted for.
fn sound_format(b0: u8) -> Sound {
    let rate = 44_100u32 << ((b0 >> 2) & 3) >> 3;
    let bits = if b0 & 2 != 0 { 16 } else { 8 };
    let channels = if b0 & 1 != 0 { 2 } else { 1 };
    let (codec, rate, channels, bits) = match b0 >> 4 {
        0 => (if bits == 8 { "pcm_u8" } else { "pcm_s16be" }, rate, channels, bits),
        1 => ("adpcm_swf", rate, channels, 16),
        2 => ("mp3", rate, channels, 0),
        3 => (if bits == 8 { "pcm_u8" } else { "pcm_s16le" }, rate, channels, bits),
        4 => ("nellymoser", 16_000, 1, 0),
        5 => ("nellymoser", 8_000, 1, 0),
        6 => ("nellymoser", rate, channels, 0),
        7 => ("pcm_alaw", rate, channels, 8),
        8 => ("pcm_mulaw", rate, channels, 8),
        10 => ("aac", rate, channels, 0),
        11 => ("speex", 16_000, 1, 0),
        14 => ("mp3", 8_000, channels, 0),
        _ => ("unknown", rate, channels, 0),
    };
    Sound { codec: codec.into(), rate, channels, bits }
}

fn video_codec_name(id: u8) -> String {
    match id {
        2 => "flv1".into(),
        3 => "flashsv".into(),
        4 => "vp6f".into(),
        5 => "vp6a".into(),
        6 => "flashsv2".into(),
        7 => "h264".into(),
        12 => "hevc".into(),
        n => format!("flv-video-{n}"),
    }
}

fn ex_video_codec_name(fourcc: &[u8]) -> String {
    match fourcc {
        b"avc1" => "h264".into(),
        b"hvc1" => "hevc".into(),
        b"av01" => "av1".into(),
        b"vp09" => "vp9".into(),
        other => format!("flv-ex-{}", String::from_utf8_lossy(other).trim().to_ascii_lowercase()),
    }
}

#[derive(Default)]
struct VideoState {
    codec: String,
    extra: Vec<u8>,
    size: Option<(u32, u32)>,
}

#[derive(Default)]
struct AudioState {
    sound: Option<Sound>,
    extra: Vec<u8>,
}

pub(crate) fn detect(probe: &[u8]) -> bool {
    probe.len() >= 9 && probe.starts_with(b"FLV\x01")
}

/// Whether a tag header starting at `p` is plausible: a known type, a zero stream id and a consistent
/// `PreviousTagSize` after it.
fn plausible_tag(win: &mut Window, p: u64, len: u64) -> bool {
    let h = win.get(p, 11).to_vec();
    if h.len() < 11 || !matches!(h[0] & 0x1F, 8 | 9 | 18) || h[8..11] != [0, 0, 0] {
        return false;
    }
    let sz = u64::from(u24(&h[1..4]));
    let end = p + 11 + sz;
    if end + 4 > len {
        return end <= len;
    }
    let prev = win.get(end, 4);
    prev.len() == 4 && u64::from(u32::from_be_bytes([prev[0], prev[1], prev[2], prev[3]])) == 11 + sz
}

pub(crate) fn parse(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let len = reader.len();
    let mut win = Window::new(&reader);
    let head = win.get(0, 9).to_vec();
    if !detect(&head) {
        return Err(EngineError::Open { input: src.to_owned(), reason: "not a FLV file".into() });
    }
    let data_offset = u64::from(u32::from_be_bytes([head[5], head[6], head[7], head[8]])).max(9);

    let mut video = VideoState::default();
    let mut audio = AudioState::default();
    let mut meta: Vec<(String, Amf)> = Vec::new();
    // (stream kind: 0 video, 1 audio; entry)
    let mut entries: Vec<PacketEntry> = Vec::new();
    let mut ignored_codec_changes = 0u64;

    let mut pos = data_offset + 4;
    while pos + 11 <= len {
        let h = win.get(pos, 11).to_vec();
        let kind = h[0] & 0x1F;
        let known = matches!(kind, 8 | 9 | 18) && h[8..11] == [0, 0, 0];
        if !known {
            // Damaged or truncated recording: look for the next tag that is consistent with its neighbour.
            let mut found = None;
            let limit = (pos + (8 << 20)).min(len);
            let mut p = pos + 1;
            while p + 15 <= limit {
                if plausible_tag(&mut win, p, len) {
                    found = Some(p);
                    break;
                }
                p += 1;
            }
            match found {
                Some(p) => {
                    pos = p;
                    continue;
                }
                None => break,
            }
        }
        let size = u24(&h[1..4]);
        let dts = (i64::from(h[7]) << 24) | i64::from(u24(&h[4..7]));
        let body = pos + 11;
        let end = body + u64::from(size);
        if end > len {
            break; // the last tag was cut: its data is not all there
        }
        let next = end + 4;
        let encrypted = h[0] & 0x20 != 0;
        let head_len = size.min(32) as usize;

        match kind {
            18 if meta.is_empty() && size > 0 => {
                let b = win.get(body, size.min(1 << 20) as usize);
                meta = parse_metadata(b);
            }
            9 if size >= 1 && !encrypted => {
                let b = win.get(body, head_len).to_vec();
                let b0 = b[0];
                let ex = b0 & 0x80 != 0;
                let frame_type = if ex { (b0 >> 4) & 7 } else { b0 >> 4 };
                // (codec name, payload offset, composition offset, is a sequence header)
                let mut tag: Option<(String, usize, i64, bool)> = None;
                if ex {
                    let packet_type = b0 & 0x0F;
                    if b.len() >= 5 && frame_type != 5 {
                        let name = ex_video_codec_name(&b[1..5]);
                        let has_cts = matches!(name.as_str(), "h264" | "hevc");
                        match packet_type {
                            0 => tag = Some((name, 5, 0, true)),
                            1 if has_cts && b.len() >= 8 => tag = Some((name, 8, i24(&b[5..8]), false)),
                            1 | 3 => tag = Some((name, 5, 0, false)),
                            _ => {} // end of sequence, metadata, or multitrack: nothing to present
                        }
                    }
                } else if frame_type != 5 {
                    let id = b0 & 0x0F;
                    let name = video_codec_name(id);
                    match id {
                        7 | 12 if b.len() >= 5 => match b[1] {
                            0 => tag = Some((name, 5, 0, true)),
                            1 => tag = Some((name, 5, i24(&b[2..5]), false)),
                            _ => {}
                        },
                        7 | 12 => {}
                        4 => tag = Some((name, 2, 0, false)),
                        5 => tag = Some((name, 5, 0, false)),
                        _ => tag = Some((name, 1, 0, false)),
                    }
                }
                if let Some((name, off, cts, is_header)) = tag {
                    if video.codec.is_empty() {
                        video.codec = name.clone();
                    }
                    if name != video.codec {
                        ignored_codec_changes += 1;
                    } else if is_header {
                        if size as usize > off {
                            video.extra = win.get(body + off as u64, (size as usize - off).min(65_536)).to_vec();
                        }
                    } else if size as usize > off {
                        if video.size.is_none() && name == "flv1" {
                            video.size = flv1_dimensions(win.get(body + off as u64, (size as usize - off).min(64)));
                        }
                        let is_key = frame_type == 1;
                        entries.push(PacketEntry::slice(0, Some(dts + cts), Some(dts), 0, is_key, body + off as u64, size - off as u32));
                    }
                }
            }
            8 if size >= 1 && !encrypted => {
                let b = win.get(body, head_len).to_vec();
                let fmt = b[0] >> 4;
                if fmt == 9 {
                    // Enhanced audio (ExAudioTagHeader): its codecs are not decoded by the engine, and are not
                    // mistaken for anything else.
                    if audio.sound.is_none() {
                        audio.sound = Some(Sound { codec: "flv-ex-audio".into(), rate: 44_100, channels: 2, bits: 0 });
                    }
                } else {
                    let s = sound_format(b[0]);
                    if audio.sound.is_none() {
                        audio.sound = Some(s);
                    }
                    let first = audio.sound.as_ref().map(|s| s.codec.clone()).unwrap_or_default();
                    let this = sound_format(b[0]).codec;
                    if this != first {
                        ignored_codec_changes += 1;
                    } else if fmt == 10 {
                        if b.len() >= 2 {
                            if b[1] == 0 {
                                if size > 2 {
                                    audio.extra = win.get(body + 2, (size as usize - 2).min(4096)).to_vec();
                                }
                            } else if size > 2 {
                                entries.push(PacketEntry::slice(1, Some(dts), Some(dts), 0, true, body + 2, size - 2));
                            }
                        }
                    } else if size > 1 {
                        entries.push(PacketEntry::slice(1, Some(dts), Some(dts), 0, true, body + 1, size - 1));
                    }
                }
            }
            _ => {}
        }
        pos = next;
    }
    if ignored_codec_changes > 0 {
        tracing::warn!("FLV: {ignored_codec_changes} tags used another codec than the first of their stream and were skipped");
    }

    // ---- streams -------------------------------------------------------------------------------
    let mut streams: Vec<StreamDesc> = Vec::new();
    let has = |s: usize| entries.iter().any(|e| e.stream_index == s);
    let video_index = has(0).then_some(0usize);
    if let Some(i) = video_index {
        let size = video.size.or_else(|| video_size_from_config(&video.codec, &video.extra)).or_else(|| {
            let w = prop_num(&meta, "width").filter(|&v| v <= 65_536.0)? as u32;
            let h = prop_num(&meta, "height").filter(|&v| v <= 65_536.0)? as u32;
            (w > 0 && h > 0).then_some((w, h))
        });
        let (width, height) = size.unwrap_or((0, 0));
        let fps = prop_num(&meta, "framerate").filter(|&v| v <= 1000.0).map(snap_fps);
        streams.push(StreamDesc {
            index: i,
            kind: MediaKind::Video,
            codec: video.codec.clone(),
            time_base: (1, 1000),
            width,
            height,
            fps,
            bit_rate: prop_num(&meta, "videodatarate").filter(|&v| v <= 1e9).map(|k| (k * 1000.0) as u64),
            extra_data: video.extra.clone(),
            ..Default::default()
        });
    }
    let audio_index = has(1).then_some(streams.len());
    if let (Some(i), Some(sound)) = (audio_index, audio.sound.as_ref()) {
        let (mut rate, mut channels) = (sound.rate, sound.channels);
        match sound.codec.as_str() {
            "aac" => {
                if let Some(r) = rff_format::aac::asc_sample_rate(&audio.extra) {
                    rate = r;
                }
                if let Some(c) = asc_channels(&audio.extra) {
                    channels = c;
                }
            }
            "mp3" => {
                if let Some(first) = entries.iter().find(|e| e.stream_index == 1)
                    && let crate::container::PacketPayload::Slice { offset, .. } = first.payload
                    && let Some((r, c)) = crate::rawaudio::mpeg_audio_params(&reader.read_vec_at(offset, 4))
                {
                    rate = r;
                    channels = c;
                }
            }
            _ => {}
        }
        streams.push(StreamDesc {
            index: i,
            kind: MediaKind::Audio,
            codec: sound.codec.clone(),
            time_base: (1, 1000),
            channels,
            sample_rate: rate,
            bits_per_sample: sound.bits,
            bit_rate: prop_num(&meta, "audiodatarate").filter(|&v| v <= 1e9).map(|k| (k * 1000.0) as u64),
            extra_data: audio.extra.clone(),
            ..Default::default()
        });
    }
    if streams.is_empty() {
        return Err(EngineError::Open { input: src.to_owned(), reason: "FLV file without any audio or video tag".into() });
    }

    // ---- durations: the distance to the next packet of the same stream ---------------------------------
    let mut last_of: [Option<usize>; 2] = [None, None];
    let mut last_gap = [0i64; 2];
    for i in 0..entries.len() {
        let s = entries[i].stream_index.min(1);
        if let Some(p) = last_of[s] {
            let gap = (entries[i].dts.unwrap_or(0) - entries[p].dts.unwrap_or(0)).max(0);
            entries[p].duration = gap;
            last_gap[s] = gap;
        }
        last_of[s] = Some(i);
    }
    for s in 0..2 {
        if let Some(p) = last_of[s] {
            entries[p].duration = last_gap[s];
        }
    }
    // A video stream without a declared rate: the typical distance between its frames.
    if let Some(i) = video_index
        && streams[i].fps.is_none()
    {
        let mut gaps: Vec<i64> = entries.iter().filter(|e| e.stream_index == 0).map(|e| e.duration).filter(|&d| d > 0).collect();
        if !gaps.is_empty() {
            gaps.sort_unstable();
            streams[i].fps = Some(snap_fps(1000.0 / gaps[gaps.len() / 2] as f64));
        }
    }
    // Audio entries are indexed 1 in the file loop; renumber them if there is no video stream.
    if video_index.is_none() {
        for e in &mut entries {
            e.stream_index = 0;
        }
    }

    let end_ms = entries.iter().map(|e| e.dts.unwrap_or(0) + e.duration).max().unwrap_or(0);
    let duration = (end_ms > 0).then_some(end_ms as f64 / 1000.0).or_else(|| prop_num(&meta, "duration"));

    Ok(ContainerInput {
        format_name: "flv".into(),
        duration,
        start_time: 0.0, // the first packet's time is found by `infer_start_time`
        bit_rate: None,
        size_bytes: Some(len),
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

    fn tag(kind: u8, ts: u32, body: &[u8]) -> Vec<u8> {
        let mut t = vec![kind, (body.len() >> 16) as u8, (body.len() >> 8) as u8, body.len() as u8];
        t.extend([(ts >> 16) as u8, (ts >> 8) as u8, ts as u8, (ts >> 24) as u8, 0, 0, 0]);
        t.extend(body);
        t.extend(((11 + body.len()) as u32).to_be_bytes());
        t
    }

    fn file(tags: &[Vec<u8>]) -> Vec<u8> {
        let mut f = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        for t in tags {
            f.extend(t);
        }
        f
    }

    fn amf_meta(props: &[(&str, f64)]) -> Vec<u8> {
        let mut b = vec![2, 0, 10];
        b.extend(b"onMetaData");
        b.push(8);
        b.extend((props.len() as u32).to_be_bytes());
        for (k, v) in props {
            b.extend((k.len() as u16).to_be_bytes());
            b.extend(k.as_bytes());
            b.push(0);
            b.extend(v.to_be_bytes());
        }
        b.extend([0, 0, 9]);
        b
    }

    #[test]
    fn metadata_properties_are_read() {
        let p = parse_metadata(&amf_meta(&[("width", 320.0), ("height", 240.0), ("framerate", 25.0)]));
        assert_eq!(prop_num(&p, "width"), Some(320.0));
        assert_eq!(prop_num(&p, "framerate"), Some(25.0));
        assert_eq!(prop_num(&p, "duration"), None);
    }

    #[test]
    fn h263_picture_headers_give_the_size() {
        // start code 0x00001 (17 bits), version 0 (5), reference 0 (8), format 5 = 320x240 (3 bits).
        let mut bits = Vec::new();
        for (v, n) in [(1u32, 17), (0, 5), (0, 8), (5, 3)] {
            for i in (0..n).rev() {
                bits.push((v >> i) & 1);
            }
        }
        let bytes: Vec<u8> = bits.chunks(8).map(|c| c.iter().enumerate().fold(0u8, |a, (i, &b)| a | (b as u8) << (7 - i))).collect();
        assert_eq!(flv1_dimensions(&bytes), Some((320, 240)));
        assert_eq!(flv1_dimensions(&[0xFF; 8]), None);
    }

    #[test]
    fn aac_config_gives_channels() {
        assert_eq!(asc_channels(&[0x12, 0x10]), Some(2)); // LC, 44.1 kHz, stereo
        assert_eq!(asc_channels(&[0x11, 0x88]), Some(1)); // LC, 48 kHz, mono
    }

    #[test]
    fn streams_follow_the_tags_and_not_a_template() {
        // Video-only FLV1 file: no audio stream appears, and the size is the one in the metadata.
        let t = vec![
            tag(18, 0, &amf_meta(&[("width", 64.0), ("height", 48.0), ("framerate", 10.0)])),
            tag(9, 0, &[0x12, 1, 2, 3]),
            tag(9, 100, &[0x22, 4, 5]),
            tag(9, 200, &[0x22, 6]),
        ];
        let c = parse(MediaReader::from_vec(file(&t)), "x").unwrap();
        assert_eq!(c.streams.len(), 1);
        let s = &c.streams[0];
        assert_eq!((s.codec.as_str(), s.width, s.height, s.fps), ("flv1", 64, 48, Some((10, 1))));
        assert_eq!(c.entries.len(), 3);
        assert_eq!(c.entries.iter().map(|e| e.duration).collect::<Vec<_>>(), vec![100, 100, 100]);
        assert_eq!(c.entries.iter().map(|e| e.is_key).collect::<Vec<_>>(), vec![true, false, false]);
        assert_eq!(c.duration, Some(0.3));
    }

    #[test]
    fn audio_only_files_have_one_stream_numbered_zero() {
        let t = vec![tag(8, 0, &[0x2F, 0xFF, 0xFB, 0x90]), tag(8, 26, &[0x2F, 0xFF, 0xFB, 0x90])];
        let c = parse(MediaReader::from_vec(file(&t)), "x").unwrap();
        assert_eq!(c.streams.len(), 1);
        assert_eq!((c.streams[0].index, c.streams[0].kind), (0, MediaKind::Audio));
        assert!(c.entries.iter().all(|e| e.stream_index == 0));
    }

    #[test]
    fn more_than_two_hundred_thousand_tags_are_all_indexed() {
        let t: Vec<Vec<u8>> = (0..250_000u32).map(|i| tag(9, i, &[if i == 0 { 0x12 } else { 0x22 }, 0])).collect();
        let c = parse(MediaReader::from_vec(file(&t)), "x").unwrap();
        assert_eq!(c.entries.len(), 250_000);
    }

    #[test]
    fn a_damaged_stretch_is_skipped_and_the_tags_after_it_are_kept() {
        let mut f = file(&[tag(9, 0, &[0x12, 1]), tag(9, 40, &[0x22, 2])]);
        f.extend([0xAA; 37]); // garbage
        f.extend(tag(9, 80, &[0x22, 3]));
        f.extend(tag(9, 120, &[0x22, 4]));
        let c = parse(MediaReader::from_vec(f), "x").unwrap();
        assert_eq!(c.entries.iter().map(|e| e.dts.unwrap()).collect::<Vec<_>>(), vec![0, 40, 80, 120]);
    }

    #[test]
    fn a_cut_last_tag_is_dropped() {
        let mut f = file(&[tag(9, 0, &[0x12, 1]), tag(9, 40, &[0x22, 2, 3, 4, 5])]);
        f.truncate(f.len() - 7);
        let c = parse(MediaReader::from_vec(f), "x").unwrap();
        assert_eq!(c.entries.len(), 1);
    }

    #[test]
    fn extreme_metadata_numbers_and_corrupt_amf_lengths_are_guarded() {
        let t = vec![tag(18, 0, &amf_meta(&[("width", 1e30), ("height", 1e30), ("framerate", 1e12)])), tag(9, 0, &[0x12, 1, 2, 3])];
        let c = parse(MediaReader::from_vec(file(&t)), "x").unwrap();
        assert_eq!((c.streams[0].width, c.streams[0].height), (0, 0));
        assert!(c.streams[0].fps.is_none());
        // Long string with u32::MAX length must not panic.
        assert!(parse_metadata(&[12, 0xFF, 0xFF, 0xFF, 0xFF]).is_empty());
    }
}
