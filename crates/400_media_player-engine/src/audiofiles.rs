//! Sun/NeXT `.au` and Apple `.caf` audio files carrying PCM or G.711.
//!
//! Both are a header followed by raw samples, so a file is cut into packets of about 20 ms and a seek is
//! exact. Any other payload (ALAC, IMA4, AAC, G.72x ADPCM…) is refused with the name of what was found, rather
//! than decoded as something it is not.

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, StreamDesc, channel_layout_name};
use crate::error::{EngineError, Result};

/// The samples of a file as the demuxer sees them.
struct Pcm {
    codec: &'static str,
    bits: u16,
    sample_rate: u32,
    channels: u16,
    /// Bytes of one sample frame (all channels).
    frame_bytes: u64,
    data_offset: u64,
    data_len: u64,
}

fn open_error(src: &str, reason: impl Into<String>) -> EngineError {
    EngineError::Open { input: src.to_owned(), reason: reason.into() }
}

fn build(reader: MediaReader, src: &str, format: &str, pcm: &Pcm) -> Result<ContainerInput> {
    let frames = pcm.data_len / pcm.frame_bytes;
    if frames == 0 {
        return Err(open_error(src, format!("{format} file contains no audio samples")));
    }
    let max_frames_per_pkt = ((16 << 20) / pcm.frame_bytes).max(1);
    let per_packet = u64::from(pcm.sample_rate / 50).max(256).min(max_frames_per_pkt);
    let mut entries = Vec::new();
    let mut done = 0u64;
    while done < frames {
        let n = per_packet.min(frames - done);
        entries.push(PacketEntry::slice(0, Some(done as i64), Some(done as i64), n as i64, true, pcm.data_offset + done * pcm.frame_bytes, (n * pcm.frame_bytes) as u32));
        done += n;
    }
    let stream = StreamDesc {
        index: 0,
        kind: MediaKind::Audio,
        codec: pcm.codec.into(),
        time_base: (1, pcm.sample_rate as i32),
        channels: pcm.channels,
        channel_layout: channel_layout_name(pcm.channels),
        sample_rate: pcm.sample_rate,
        sample_fmt: "s16".into(),
        bits_per_sample: pcm.bits,
        ..Default::default()
    };
    let size = reader.len();
    Ok(ContainerInput {
        format_name: format.into(),
        duration: Some(frames as f64 / f64::from(pcm.sample_rate)),
        start_time: 0.0,
        bit_rate: Some(u64::from(pcm.sample_rate) * pcm.frame_bytes * 8),
        size_bytes: Some(size),
        seekable: true,
        metadata: Vec::new(),
        chapters: Vec::new(),
        streams: vec![stream],
        cover_art_bytes: None,
        program_stream_seek: false,
        reader,
        entries,
        cursor: 0,
        mkv_state: None,
    })
}

// ---- Sun / NeXT .au ---------------------------------------------------------------------------------------

pub(crate) fn parse_au(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let h = reader.read_vec_at(0, 24);
    if h.len() < 24 || &h[..4] != b".snd" {
        return Err(open_error(src, "truncated AU header"));
    }
    let word = |i: usize| u32::from_be_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
    let (offset, size, encoding, sample_rate, channels) = (u64::from(word(4)), word(8), word(12), word(16), word(20));
    let (codec, bits): (&str, u16) = match encoding {
        1 => ("pcm_mulaw", 8),
        2 => ("pcm_s8", 8),
        3 => ("pcm_s16be", 16),
        4 => ("pcm_s24be", 24),
        5 => ("pcm_s32be", 32),
        6 => ("pcm_f32be", 32),
        7 => ("pcm_f64be", 64),
        27 => ("pcm_alaw", 8),
        other => return Err(open_error(src, format!("AU encoding {other} is not supported (only PCM and G.711)"))),
    };
    if !(1..=768_000).contains(&sample_rate) || !(1..=64).contains(&channels) || offset < 24 {
        return Err(open_error(src, "invalid AU header"));
    }
    let file_len = reader.len();
    let available = file_len.saturating_sub(offset);
    // 0xFFFFFFFF: the writer did not know the length (a stream).
    let data_len = if size == u32::MAX { available } else { u64::from(size).min(available) };
    let frame_bytes = u64::from(channels) * u64::from(bits / 8);
    build(reader, src, "au", &Pcm { codec, bits, sample_rate, channels: channels as u16, frame_bytes, data_offset: offset, data_len: data_len - data_len % frame_bytes })
}

// ---- Apple CAF --------------------------------------------------------------------------------------------

pub(crate) fn parse_caf(reader: MediaReader, src: &str) -> Result<ContainerInput> {
    let file_len = reader.len();
    let head = reader.read_vec_at(0, 8);
    if head.len() < 8 || &head[..4] != b"caff" || u16::from_be_bytes([head[4], head[5]]) != 1 {
        return Err(open_error(src, "not a CAF version 1 file"));
    }
    let mut pos = 8u64;
    let mut desc: Option<(f64, [u8; 4], u32, u32, u32, u32)> = None; // rate, id, flags, bytes/packet, channels, bits
    let mut data: Option<(u64, u64)> = None;
    while pos + 12 <= file_len {
        let h = reader.read_vec_at(pos, 12);
        if h.len() < 12 {
            break;
        }
        let kind = [h[0], h[1], h[2], h[3]];
        let size = i64::from_be_bytes([h[4], h[5], h[6], h[7], h[8], h[9], h[10], h[11]]);
        let body = pos + 12;
        let len = if size < 0 { file_len.saturating_sub(body) } else { (size as u64).min(file_len.saturating_sub(body)) };
        match &kind {
            b"desc" if len >= 32 => {
                let d = reader.read_vec_at(body, 32);
                if d.len() >= 32 {
                    let u = |i: usize| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
                    let rate = f64::from_be_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]);
                    desc = Some((rate, [d[8], d[9], d[10], d[11]], u(12), u(16), u(24), u(28)));
                }
            }
            // Four bytes of edit count, then the audio.
            b"data" if len >= 4 => data = Some((body + 4, len - 4)),
            _ => {}
        }
        if data.is_some() && desc.is_some() {
            break;
        }
        pos = body.saturating_add(len);
    }
    let (Some((rate, id, flags, bytes_per_packet, channels, bits)), Some((offset, len))) = (desc, data) else {
        return Err(open_error(src, "CAF without audio description or data"));
    };
    let name = String::from_utf8_lossy(&id).into_owned();
    let (little, float) = (flags & 2 != 0, flags & 1 != 0);
    let codec = match (name.as_str(), float, bits, little) {
        ("lpcm", true, 32, true) => "pcm_f32le",
        ("lpcm", true, 32, false) => "pcm_f32be",
        ("lpcm", true, 64, true) => "pcm_f64le",
        ("lpcm", true, 64, false) => "pcm_f64be",
        ("lpcm", false, 8, _) => "pcm_s8",
        ("lpcm", false, 16, true) => "pcm_s16le",
        ("lpcm", false, 16, false) => "pcm_s16be",
        ("lpcm", false, 24, true) => "pcm_s24le",
        ("lpcm", false, 24, false) => "pcm_s24be",
        ("lpcm", false, 32, true) => "pcm_s32le",
        ("lpcm", false, 32, false) => "pcm_s32be",
        ("ulaw", ..) => "pcm_mulaw",
        ("alaw", ..) => "pcm_alaw",
        _ => return Err(open_error(src, format!("CAF audio format '{}' ({bits} bits) is not supported (only PCM and G.711)", name.trim()))),
    };
    let sample_rate = rate.round();
    if !(1.0..=768_000.0).contains(&sample_rate) || !(1..=64).contains(&channels) {
        return Err(open_error(src, "invalid CAF audio description"));
    }
    let bits = if matches!(name.as_str(), "ulaw" | "alaw") { 8 } else { bits as u16 };
    // `bytes per packet` is the size of one sample frame for uncompressed audio.
    let min_frame_bytes = u64::from(channels) * u64::from(bits / 8);
    let frame_bytes = if bytes_per_packet > 0 { u64::from(bytes_per_packet) } else { min_frame_bytes };
    if frame_bytes < min_frame_bytes || frame_bytes == 0 || frame_bytes > 1024 {
        return Err(open_error(src, "invalid CAF audio description"));
    }
    build(reader, src, "caf", &Pcm { codec, bits, sample_rate: sample_rate as u32, channels: channels as u16, frame_bytes, data_offset: offset, data_len: len - len % frame_bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(encoding: u32, rate: u32, channels: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = b".snd".to_vec();
        for w in [24u32, payload.len() as u32, encoding, rate, channels] {
            v.extend(w.to_be_bytes());
        }
        v.extend_from_slice(payload);
        v
    }

    #[allow(clippy::too_many_arguments)]
    fn caf(format: &[u8; 4], flags: u32, bytes_per_packet: u32, channels: u32, bits: u32, rate: f64, payload: &[u8], data_size: i64) -> Vec<u8> {
        let mut v = b"caff".to_vec();
        v.extend([0, 1, 0, 0]);
        v.extend(b"desc");
        v.extend(32i64.to_be_bytes());
        v.extend(rate.to_be_bytes());
        v.extend(format);
        for w in [flags, bytes_per_packet, 1, channels, bits] {
            v.extend(w.to_be_bytes());
        }
        // A chunk the demuxer has to skip.
        v.extend(b"info");
        v.extend(5i64.to_be_bytes());
        v.extend([1, 2, 3, 4, 5]);
        v.extend(b"data");
        v.extend(data_size.to_be_bytes());
        v.extend(0u32.to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn au_is_cut_into_exact_packets() {
        let payload = vec![0u8; 48_000 * 4]; // one second of 16-bit stereo at 48 kHz
        let c = parse_au(MediaReader::from_vec(au(3, 48_000, 2, &payload)), "t.au").unwrap();
        assert_eq!(c.streams[0].codec, "pcm_s16be");
        assert_eq!((c.streams[0].sample_rate, c.streams[0].channels), (48_000, 2));
        assert_eq!(c.duration, Some(1.0));
        let total: i64 = c.entries.iter().map(|e| e.duration).sum();
        assert_eq!(total, 48_000);
        assert_eq!(c.entries[1].pts, Some(c.entries[0].duration));
    }

    #[test]
    fn au_of_unknown_length_and_unsupported_encodings() {
        let mut bytes = au(1, 8000, 1, &[0xFF; 4000]);
        bytes[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        let c = parse_au(MediaReader::from_vec(bytes), "t.au").unwrap();
        assert_eq!((c.streams[0].codec.as_str(), c.duration), ("pcm_mulaw", Some(0.5)));
        let e = parse_au(MediaReader::from_vec(au(23, 8000, 1, &[0; 100])), "t.au").unwrap_err();
        assert!(e.to_string().contains("encoding 23"), "{e}");
    }

    #[test]
    fn caf_pcm_formats_are_read_with_their_byte_order() {
        let payload = vec![0u8; 44_100 * 2 * 3];
        let c = parse_caf(MediaReader::from_vec(caf(b"lpcm", 2, 6, 2, 24, 44_100.0, &payload, payload.len() as i64 + 4)), "t.caf").unwrap();
        assert_eq!(c.streams[0].codec, "pcm_s24le");
        assert_eq!(c.duration, Some(1.0));
        let f = parse_caf(MediaReader::from_vec(caf(b"lpcm", 1, 8, 2, 32, 48_000.0, &[0; 4800 * 8], -1)), "t.caf").unwrap();
        assert_eq!(f.streams[0].codec, "pcm_f32be", "float, big-endian");
        assert_eq!(f.duration, Some(0.1), "an unknown data size runs to the end of the file");
    }

    #[test]
    fn caf_with_another_codec_is_refused_by_name() {
        let e = parse_caf(MediaReader::from_vec(caf(b"alac", 0, 0, 2, 0, 44_100.0, &[0; 100], 104)), "t.caf").unwrap_err();
        assert!(e.to_string().contains("'alac'"), "{e}");
    }

    #[test]
    fn invalid_rates_empty_payloads_and_huge_caf_frames_are_rejected() {
        assert!(parse_au(MediaReader::from_vec(au(3, u32::MAX, 2, &[0; 16])), "bad.au").is_err());
        assert!(parse_au(MediaReader::from_vec(au(3, 48_000, 2, &[])), "empty.au").is_err());
        assert!(parse_caf(MediaReader::from_vec(caf(b"lpcm", 2, u32::MAX, 2, 16, 48_000.0, &[0; 16], 20)), "bad.caf").is_err());
        assert!(parse_caf(MediaReader::from_vec(caf(b"lpcm", 2, 4, 2, 16, 48_000.0, &[], 4)), "empty.caf").is_err());
    }
}
