//! Elementary audio streams: MPEG audio (Layer I/II/III), AAC in ADTS, AC-3, E-AC-3 and DTS.
//!
//! These files (`.mp3`, `.mp2`, `.aac`, `.ac3`, `.eac3`) are nothing but a chain of self-describing
//! frames, so the demuxer's job is to find that chain *reliably* and to give every frame its own
//! timestamp:
//!
//! * a sync pattern alone is not trusted (it occurs inside compressed data and in tags): a frame
//!   counts only when the next frame header follows exactly where its length says;
//! * ID3v2 is skipped and read for tags; ID3v1/APE trailers never chain, so they are never decoded;
//! * the Xing/Info/VBRI frame that starts most MP3 files is not audio and is dropped, and the encoder
//!   delay of its LAME tag is honoured (the first `delay + 529` samples are given negative
//!   timestamps, so that they are not played, as FFmpeg does).
//!
//! [`frame_at`] parses one header of any of these formats; the MPEG-TS and program-stream demuxers
//! use it to cut PES payloads, which carry several frames each, into decodable packets.

use crate::container::{ContainerInput, MediaKind, MediaReader, PacketEntry, StreamDesc, channel_layout_name, parse_id3v2_tags};
use crate::error::{EngineError, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AudioKind {
    Mp1,
    Mp2,
    Mp3,
    Aac,
    Ac3,
    Eac3,
    Dts,
}

impl AudioKind {
    pub(crate) fn codec_name(self) -> &'static str {
        match self {
            Self::Mp1 => "mp1",
            Self::Mp2 => "mp2",
            Self::Mp3 => "mp3",
            Self::Aac => "aac",
            Self::Ac3 => "ac3",
            Self::Eac3 => "eac3",
            Self::Dts => "dts",
        }
    }
}

/// One parsed frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameInfo {
    pub kind: AudioKind,
    /// Frame length in bytes, header included.
    pub len: usize,
    /// Samples per channel the frame decodes to.
    pub samples: i64,
    pub sample_rate: u32,
    pub channels: u16,
    /// E-AC-3 dependent substream (extends the previous access unit) or non-primary program.
    pub dependent: bool,
    pub secondary_program: bool,
}

const MPEG1_RATES: [u32; 3] = [44_100, 48_000, 32_000];
const BITRATES_MPEG1: [[u32; 15]; 3] = [
    [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448],
    [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],
    [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
];
const BITRATES_MPEG2: [[u32; 15]; 3] = [
    [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];
const AC3_BITRATES: [u32; 19] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];
const AC3_CHANNELS: [u16; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
const ADTS_RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];

/// Where the Xing/Info/VBRI marker of an MPEG audio frame sits, and its side-information size.
struct MpegHeader {
    info: FrameInfo,
    /// Offset of the side information (after the 4-byte header and the optional CRC).
    side_at: usize,
    side_len: usize,
}

fn mpeg_audio_header(h: &[u8]) -> Option<MpegHeader> {
    if h.len() < 4 || h[0] != 0xFF || h[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = (h[1] >> 3) & 3; // 0 = 2.5, 1 = reserved, 2 = MPEG-2, 3 = MPEG-1
    let layer_code = (h[1] >> 1) & 3; // 1 = III, 2 = II, 3 = I, 0 = reserved (ADTS)
    let (br_idx, sr_idx, padding) = (usize::from(h[2] >> 4), usize::from((h[2] >> 2) & 3), u32::from((h[2] >> 1) & 1));
    if version == 1 || layer_code == 0 || br_idx == 0 || br_idx == 15 || sr_idx == 3 {
        return None; // reserved values; free-format streams (index 0) cannot be framed from a header
    }
    let layer = 4 - layer_code as usize; // 1, 2 or 3
    let mpeg1 = version == 3;
    let sample_rate = MPEG1_RATES[sr_idx]
        >> (if mpeg1 {
            0
        } else if version == 2 {
            1
        } else {
            2
        });
    let bitrate = 1000 * if mpeg1 { BITRATES_MPEG1[layer - 1][br_idx] } else { BITRATES_MPEG2[layer - 1][br_idx] };
    let (kind, samples, len) = match layer {
        1 => (AudioKind::Mp1, 384, ((12 * bitrate / sample_rate + padding) * 4) as usize),
        2 => (AudioKind::Mp2, 1152, (144 * bitrate / sample_rate + padding) as usize),
        _ if mpeg1 => (AudioKind::Mp3, 1152, (144 * bitrate / sample_rate + padding) as usize),
        _ => (AudioKind::Mp3, 576, (72 * bitrate / sample_rate + padding) as usize),
    };
    let mono = (h[3] >> 6) == 3;
    let crc = usize::from(h[1] & 1 == 0) * 2;
    Some(MpegHeader {
        info: FrameInfo { kind, len, samples, sample_rate, channels: if mono { 1 } else { 2 }, dependent: false, secondary_program: false },
        side_at: 4 + crc,
        side_len: match (mpeg1, mono) {
            (true, true) => 17,
            (true, false) => 32,
            (false, true) => 9,
            (false, false) => 17,
        },
    })
}

/// Sample rate and channel count an MPEG audio frame header declares.
pub(crate) fn mpeg_audio_params(h: &[u8]) -> Option<(u32, u16)> {
    mpeg_audio_header(h).map(|m| (m.info.sample_rate, m.info.channels))
}

fn adts_header(h: &[u8]) -> Option<FrameInfo> {
    if h.len() < 7 || h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
        return None; // sync, layer 00
    }
    let rate = *ADTS_RATES.get(usize::from((h[2] >> 2) & 0x0F))?;
    let cfg = ((h[2] & 1) << 2) | (h[3] >> 6);
    let len = (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
    if len < 7 {
        return None;
    }
    let blocks = i64::from(h[6] & 3) + 1;
    Some(FrameInfo {
        kind: AudioKind::Aac,
        len,
        samples: 1024 * blocks,
        sample_rate: rate,
        channels: match cfg {
            0 => 2, // defined by an in-band program config element; the decoder knows
            7 => 8,
            c => u16::from(c),
        },
        dependent: false,
        secondary_program: false,
    })
}

/// Reads `n` bits (MSB first) starting at bit `at`.
/// Bytes that `frame_at` may need to read a header (the longest is the DTS core header in 14-bit words).
const HEADER_LOOKAHEAD: usize = 16;

const DTS_RATES: [u32; 16] = [0, 8_000, 16_000, 32_000, 0, 0, 11_025, 22_050, 44_100, 0, 0, 12_000, 24_000, 48_000, 0, 0];
/// Channels of the 16 standard `AMODE` arrangements of a DTS core frame (without the LFE).
const DTS_AMODE_CHANNELS: [u16; 16] = [1, 2, 2, 2, 2, 3, 3, 4, 4, 5, 6, 6, 6, 7, 8, 8];

/// Header of a DTS frame: a core substream in any of its four containers (16-bit or 14-bit words, big or little
/// endian), or an extension substream (`EXSS`, DTS-HD), which is reported as `dependent`: it carries what the
/// core does not and is not decoded here.
fn dts_header(h: &[u8]) -> Option<FrameInfo> {
    dts_core_fields(h).map(|(info, _, _)| info)
}

/// The header of a DTS frame, with the `AMODE` (arrangement of the primary channels) and whether there is a
/// separate low-frequency channel. `None` for an extension substream, which has neither.
pub(crate) fn dts_core_fields(h: &[u8]) -> Option<(FrameInfo, u8, bool)> {
    if h.starts_with(&[0x64, 0x58, 0x20, 0x25]) {
        // user bits(8), index(2), header size type(1), header size(8|12), frame size(16|20)
        let h = h.get(..12)?;
        let wide = be_bits(h, 42, 1) == 1;
        let header_bits = if wide { 12 } else { 8 };
        let size_bits = if wide { 20 } else { 16 };
        let len = be_bits(h, 43 + header_bits, size_bits) as usize + 1;
        return (len >= 16).then_some((FrameInfo { kind: AudioKind::Dts, len, samples: 0, sample_rate: 0, channels: 0, dependent: true, secondary_program: false }, 0, false));
    }
    let (packed14, swap) = match h.get(..6)? {
        [0x7F, 0xFE, 0x80, 0x01, ..] => (false, false),
        [0xFE, 0x7F, 0x01, 0x80, ..] => (false, true),
        [0x1F, 0xFF, 0xE8, 0x00, 0x07, b] if b & 0xF0 == 0xF0 => (true, false),
        [0xFF, 0x1F, 0x00, 0xE8, b, 0x07] if b & 0xF0 == 0xF0 => (true, true),
        _ => return None,
    };
    // The header as the bits of a 16-bit big-endian stream, whatever the container.
    let mut bits = 0u128;
    let mut n = 0u32;
    for c in h.get(..16)?.as_chunks::<2>().0 {
        let w = if swap { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) };
        let (v, width) = if packed14 { (u128::from(w & 0x3FFF), 14) } else { (u128::from(w), 16) };
        bits = (bits << width) | v;
        n += width;
    }
    let field = |at: u32, len: u32| ((bits >> (n - at - len)) & ((1u128 << len) - 1)) as u32;
    let blocks = field(39, 7) + 1;
    let frame_bytes = field(46, 14) as usize + 1;
    let amode = field(60, 6) as usize;
    let rate = DTS_RATES[field(66, 4) as usize];
    let lfe = field(85, 2);
    if blocks < 6 || frame_bytes < 96 || rate == 0 || amode > 15 || lfe == 3 {
        return None;
    }
    let len = if packed14 { (frame_bytes * 8).div_ceil(7).next_multiple_of(2) } else { frame_bytes };
    let info = FrameInfo {
        kind: AudioKind::Dts,
        len,
        samples: i64::from(blocks) * 32,
        sample_rate: rate,
        channels: DTS_AMODE_CHANNELS[amode] + u16::from(lfe != 0),
        dependent: false,
        secondary_program: false,
    };
    Some((info, amode as u8, lfe != 0))
}

/// For each channel of a DTS frame in the order of the common layouts (L R C LFE Ls/S Rs), the plane of the
/// decoder that carries it. The decoder gives the primary channels in the order of the `AMODE` table, then
/// the low-frequency channel. `None` for the arrangements with more than 5 primary channels, which are left
/// as they come.
pub(crate) fn dts_output_order(amode: u8, lfe: bool) -> Option<Vec<usize>> {
    // role ranks: L 0, R 1, C 2, LFE 3, S or Ls 4, Rs 5
    let roles: &[u8] = match amode {
        0 => &[2],
        1..=4 => &[0, 1],
        5 => &[2, 0, 1],
        6 => &[0, 1, 4],
        7 => &[2, 0, 1, 4],
        8 => &[0, 1, 4, 5],
        9 => &[2, 0, 1, 4, 5],
        _ => return None,
    };
    let mut planes: Vec<(u8, usize)> = roles.iter().copied().enumerate().map(|(i, r)| (r, i)).collect();
    if lfe {
        planes.push((3, roles.len()));
    }
    planes.sort_by_key(|&(rank, _)| rank);
    Some(planes.into_iter().map(|(_, i)| i).collect())
}

fn be_bits(d: &[u8], at: usize, n: usize) -> u32 {
    (0..n).fold(0, |acc, k| {
        let i = at + k;
        (acc << 1) | u32::from(d.get(i / 8).map_or(0, |b| (b >> (7 - i % 8)) & 1))
    })
}

fn ac3_header(h: &[u8]) -> Option<FrameInfo> {
    if h.len() < 8 || h[0] != 0x0B || h[1] != 0x77 {
        return None;
    }
    let bsid = h[5] >> 3;
    if bsid <= 10 {
        // AC-3: crc1(16) fscod(2) frmsizecod(6) bsid(5) bsmod(3) acmod(3) ...
        let (fscod, code) = (usize::from(h[4] >> 6), usize::from(h[4] & 0x3F));
        if fscod == 3 || code > 37 {
            return None;
        }
        let kbps = AC3_BITRATES[code / 2];
        let rate = [48_000u32, 44_100, 32_000][fscod];
        let words = match fscod {
            0 => kbps * 2,
            2 => kbps * 3,
            _ => kbps * 1_536_000 / (44_100 * 16) + (code as u32 & 1),
        };
        let acmod = be_bits(h, 48, 3) as usize;
        let mut at = 51;
        if acmod & 1 == 1 && acmod != 1 {
            at += 2; // cmixlev
        }
        if acmod & 4 != 0 {
            at += 2; // surmixlev
        }
        if acmod == 2 {
            at += 2; // dsurmod
        }
        let lfe = be_bits(h, at, 1) as u16;
        Some(FrameInfo {
            kind: AudioKind::Ac3,
            len: words as usize * 2,
            samples: 1536,
            sample_rate: rate,
            channels: AC3_CHANNELS[acmod] + lfe,
            dependent: false,
            secondary_program: false,
        })
    } else if (11..=16).contains(&bsid) {
        // E-AC-3: strmtyp(2) substreamid(3) frmsiz(11) fscod(2) numblkscod(2) acmod(3) lfeon(1) bsid(5)
        let (strmtyp, substream) = (be_bits(h, 16, 2), be_bits(h, 18, 3));
        let len = (be_bits(h, 21, 11) as usize + 1) * 2;
        let fscod = be_bits(h, 32, 2) as usize;
        let (rate, blocks) = if fscod == 3 {
            let r = [24_000u32, 22_050, 16_000].get(be_bits(h, 34, 2) as usize).copied()?;
            (r, 6)
        } else {
            ([48_000u32, 44_100, 32_000][fscod], [1, 2, 3, 6][be_bits(h, 34, 2) as usize])
        };
        let acmod = be_bits(h, 36, 3) as usize;
        let lfe = be_bits(h, 39, 1) as u16;
        if len < 8 {
            return None;
        }
        Some(FrameInfo {
            kind: AudioKind::Eac3,
            len,
            samples: 256 * blocks,
            sample_rate: rate,
            channels: AC3_CHANNELS[acmod] + lfe,
            dependent: strmtyp == 1,
            secondary_program: substream != 0,
        })
    } else {
        None
    }
}

/// Parses the frame header at the start of `data`, whatever its format.
pub(crate) fn frame_at(data: &[u8]) -> Option<FrameInfo> {
    match data {
        [0x0B, 0x77, ..] => ac3_header(data),
        [0x7F, 0xFE, 0x80, 0x01, ..] | [0xFE, 0x7F, 0x01, 0x80, ..] | [0x1F, 0xFF, 0xE8, 0x00, ..] | [0xFF, 0x1F, 0x00, 0xE8, ..] | [0x64, 0x58, 0x20, 0x25, ..] => {
            dts_header(data)
        }
        [0xFF, b, ..] if b & 0xF6 == 0xF0 => adts_header(data),
        [0xFF, b, ..] if b & 0xE0 == 0xE0 => mpeg_audio_header(data).map(|m| m.info),
        _ => None,
    }
}

/// Finds the frames of `kind` (of the family of the first frame found when `None`) in `data`, which may start
/// and end inside a frame: bytes that do not begin a frame are skipped, and a frame is accepted only if what
/// follows it is a frame of the same family too (or the buffer ends there).
///
/// Returns the frames as `(offset, header)` and the offset from which the bytes must be kept for the next
/// call: an incomplete trailing frame, or a tail too short to hold a header.
pub(crate) fn scan_frames(data: &[u8], mut kind: Option<AudioKind>) -> (Vec<(usize, FrameInfo)>, usize) {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let rest = &data[at..];
        match frame_at(rest).filter(|f| kind.is_none_or(|k| same_family(f.kind, k))) {
            Some(f) if at + f.len > data.len() => break,
            Some(f) => {
                let following = &data[at + f.len..];
                let chained = following.len() < HEADER_LOOKAHEAD || frame_at(following).is_some_and(|g| same_family(g.kind, f.kind));
                if chained {
                    kind = Some(f.kind);
                    out.push((at, f));
                    at += f.len;
                } else {
                    at += 1;
                }
            }
            None if rest.len() < HEADER_LOOKAHEAD => break,
            None => at += 1,
        }
    }
    (out, at)
}

/// Clock of the packetised audio of transport and program streams.
pub(crate) const TICKS_PER_SECOND: i64 = 90_000;

/// One frame (access unit) cut out of a PES payload.
pub(crate) struct Framed {
    /// Presentation time in 90 kHz ticks, when it can be known.
    pub time: Option<i64>,
    pub ticks: i64,
    pub data: Vec<u8>,
    /// E-AC-3 dependent substream: `data` belongs to the end of the previous frame.
    pub extends_previous: bool,
}

/// Cuts the audio PES payloads of one elementary stream into frames and stamps each of them.
///
/// The PES timestamp names the first frame that *begins* in that PES; a frame begun in the previous PES is
/// completed from the carried-over bytes and continues from where the previous PES left off.
pub(crate) struct AudioFramer {
    kind: Option<AudioKind>,
    leftover: Vec<u8>,
    next_pts: Option<i64>,
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioFramer {
    pub(crate) fn new(kind: Option<AudioKind>) -> Self {
        Self { kind, leftover: Vec::new(), next_pts: None, sample_rate: 0, channels: 0 }
    }

    pub(crate) fn kind(&self) -> Option<AudioKind> {
        self.kind
    }

    /// Frames found by appending `payload` (stamped by `pts`, the time of its first new frame).
    pub(crate) fn push(&mut self, payload: &[u8], pts: Option<i64>) -> Vec<Framed> {
        let carried = self.leftover.len();
        let mut data = std::mem::take(&mut self.leftover);
        data.extend_from_slice(payload);
        let (frames, keep_from) = scan_frames(&data, self.kind);
        self.leftover = data[keep_from..].to_vec();
        if self.leftover.len() > 32 << 10 {
            self.leftover.clear(); // not audio after all
        }
        let Some((_, first)) = frames.first() else { return Vec::new() };
        if self.kind.is_none() {
            self.kind = Some(first.kind);
        }
        if self.sample_rate == 0
            && let Some((_, core)) = frames.iter().find(|(_, f)| f.sample_rate > 0)
        {
            self.sample_rate = core.sample_rate;
            self.channels = core.channels;
        }
        let ticks = |samples: i64, rate: u32| (i128::from(samples) * i128::from(TICKS_PER_SECOND) / i128::from(rate.max(1))) as i64;
        let carried_total: i64 = frames.iter().filter(|(off, _)| *off < carried).map(|(_, f)| ticks(f.samples, f.sample_rate)).sum();
        let carried_start = self.next_pts.or_else(|| pts.map(|p| p - carried_total));
        let fresh_start = pts.or_else(|| self.next_pts.map(|p| p + carried_total));
        let (mut carried_samples, mut fresh_samples) = (0i64, 0i64);
        let mut end = None;
        let mut out = Vec::with_capacity(frames.len());
        for (off, f) in frames {
            let (base, elapsed) = if off < carried { (carried_start, &mut carried_samples) } else { (fresh_start, &mut fresh_samples) };
            let t = base.map(|b| b + ticks(*elapsed, f.sample_rate));
            *elapsed += f.samples;
            let duration = ticks(f.samples, f.sample_rate);
            end = t.map(|t| t + duration).or(end);
            if f.kind == AudioKind::Dts && f.dependent {
                continue; // DTS-HD extension substream: only the core is decoded
            }
            if f.kind == AudioKind::Eac3 && (f.dependent || f.secondary_program) {
                // A second program is not decoded; a dependent substream extends the access unit before it.
                if f.dependent && !f.secondary_program {
                    out.push(Framed { time: t, ticks: 0, data: data[off..off + f.len].to_vec(), extends_previous: true });
                }
                continue;
            }
            out.push(Framed { time: t, ticks: duration, data: data[off..off + f.len].to_vec(), extends_previous: false });
        }
        self.next_pts = end;
        out
    }
}

fn same_family(a: AudioKind, b: AudioKind) -> bool {
    a == b || matches!((a, b), (AudioKind::Mp1 | AudioKind::Mp2 | AudioKind::Mp3, AudioKind::Mp1 | AudioKind::Mp2 | AudioKind::Mp3))
}

/// The Xing/Info/VBRI frame at the head of a VBR or LAME-encoded MP3, and the encoder delay it announces.
struct InfoFrame {
    delay: Option<u32>,
}

fn info_frame(frame: &[u8]) -> Option<InfoFrame> {
    let m = mpeg_audio_header(frame)?;
    if m.info.kind != AudioKind::Mp3 {
        return None;
    }
    let at = m.side_at + m.side_len;
    let tag = frame.get(at..at + 4);
    if tag == Some(b"VBRI") {
        return Some(InfoFrame { delay: None });
    }
    if tag != Some(b"Xing") && tag != Some(b"Info") {
        return None;
    }
    let flags = u32::from_be_bytes(frame.get(at + 4..at + 8)?.try_into().ok()?);
    let mut p = at + 8;
    for (bit, size) in [(1u32, 4usize), (2, 4), (4, 100), (8, 4)] {
        if flags & bit != 0 {
            p += size;
        }
    }
    // The encoder string ("LAME3.100", "Lavf58.76.100"...) is 9 bytes; the 12-bit delay and 12-bit
    // padding sit 21 bytes after its start.
    let delay = match frame.get(p..p + 4) {
        Some(b"LAME") | Some(b"Lavf") | Some(b"Lavc") | Some(b"Gogo") => frame.get(p + 21..p + 24).map(|b| (u32::from(b[0]) << 4) | u32::from(b[1] >> 4)),
        _ => None,
    };
    Some(InfoFrame { delay })
}

/// Length of a trailing ID3v1 (128 bytes) tag, to keep out of the frame chain.
fn id3v1_len(reader: &MediaReader) -> u64 {
    let len = reader.len();
    if len >= 128 && reader.read_vec_at(len - 128, 3) == b"TAG" { 128 } else { 0 }
}

pub(crate) fn parse(reader: MediaReader, src: &str, probe: &[u8]) -> Result<ContainerInput> {
    let file_len = reader.len();
    let mut start = 0u64;
    let mut metadata = Vec::new();
    let mut cover = None;
    if probe.starts_with(b"ID3") && probe.len() >= 10 {
        let size = (u64::from(probe[6] & 0x7F) << 21) | (u64::from(probe[7] & 0x7F) << 14) | (u64::from(probe[8] & 0x7F) << 7) | u64::from(probe[9] & 0x7F);
        let total = size + 10 + if probe[5] & 0x10 != 0 { 10 } else { 0 };
        let body = reader.read_vec_at(10, size.min(8 << 20) as usize);
        parse_id3v2_tags(&body, probe[3], &mut metadata, &mut cover);
        start = total.min(file_len);
    }
    let end = file_len - id3v1_len(&reader);

    let err = |reason: &str| EngineError::Open { input: src.to_owned(), reason: reason.into() };
    let window = 1usize << 20;
    let mut buf = reader.read_vec_at(start, window);
    let mut buf_at = start;
    let mut pos = start;
    let mut frames: Vec<(u64, FrameInfo)> = Vec::new();
    let mut kind: Option<AudioKind> = None;
    let mut skip_samples = 0i64;
    let mut seen_first = false;

    while pos + 4 <= end {
        // Keep the whole next frame (the longest is under 16 KiB) inside the buffer.
        if pos < buf_at || (pos - buf_at) as usize + (16 << 10) > buf.len() && buf_at + (buf.len() as u64) < end {
            buf_at = pos;
            buf = reader.read_vec_at(pos, window);
        }
        let rel = (pos - buf_at) as usize;
        let here = &buf[rel..];
        let candidate = frame_at(here).filter(|f| kind.is_none_or(|k| same_family(f.kind, k)));
        let confirmed = candidate.filter(|f| {
            let next = pos + f.len as u64;
            if next > end {
                return false;
            }
            if next == end {
                return true; // the last frame of the file
            }
            let n = HEADER_LOOKAHEAD;
            let following = if rel + f.len + n <= buf.len() { buf[rel + f.len..rel + f.len + n].to_vec() } else { reader.read_vec_at(next, n) };
            match frame_at(&following) {
                Some(n) => same_family(n.kind, f.kind),
                None => next + n as u64 > end, // a truncated tail
            }
        });
        let Some(f) = confirmed else {
            pos += 1;
            continue;
        };
        kind = Some(f.kind);
        if !seen_first {
            seen_first = true;
            if let Some(info) = here.get(..f.len).and_then(info_frame) {
                if let Some(delay) = info.delay {
                    skip_samples = i64::from(delay) + 529;
                }
                pos += f.len as u64;
                continue; // not audio
            }
        }
        if f.kind == AudioKind::Dts && f.dependent {
            pos += f.len as u64; // DTS-HD extension substream: only the core is decoded
            continue;
        }
        if f.kind == AudioKind::Eac3 && (f.dependent || f.secondary_program) {
            if f.dependent && !f.secondary_program {
                // Dependent substreams extend the access unit of the preceding independent frame
                // (they follow it byte for byte, so the packet simply grows, up to a sane AU limit).
                if let Some(last) = frames.last_mut().filter(|l| l.0 + l.1.len as u64 == pos)
                    && last.1.len.saturating_add(f.len) <= (256 << 10)
                {
                    last.1.len += f.len;
                }
            }
            pos += f.len as u64;
            continue;
        }
        frames.push((pos, f));
        pos += f.len as u64;
    }

    let Some(kind) = kind else { return Err(err("no audio frame chain found")) };
    let first = frames.first().map(|(_, f)| *f).ok_or_else(|| err("no audio frames"))?;
    if first.sample_rate == 0 || first.channels == 0 {
        return Err(err("audio stream has invalid parameters"));
    }
    let mut entries = Vec::with_capacity(frames.len());
    let mut pts = -skip_samples;
    for (offset, f) in &frames {
        entries.push(PacketEntry::slice(0, Some(pts), Some(pts), f.samples, true, *offset, f.len as u32));
        pts = pts.saturating_add(f.samples);
    }
    // `pts` now is the end of the last frame on the playback timeline, i.e. the playable length.
    let duration = (pts > 0).then(|| pts as f64 / f64::from(first.sample_rate));
    let stream = StreamDesc {
        index: 0,
        kind: MediaKind::Audio,
        codec: kind.codec_name().into(),
        time_base: (1, first.sample_rate as i32),
        channels: first.channels,
        channel_layout: channel_layout_name(first.channels),
        sample_rate: first.sample_rate,
        ..Default::default()
    };
    Ok(ContainerInput {
        format_name: kind.codec_name().into(),
        duration,
        start_time: 0.0,
        bit_rate: duration.filter(|d| *d > 0.0).map(|d| (end.saturating_sub(start) as f64 * 8.0 / d) as u64),
        size_bytes: Some(file_len),
        seekable: true,
        metadata,
        chapters: Vec::new(),
        streams: vec![stream],
        cover_art_bytes: cover,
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

    fn mp3_frame(version_bits: u8, layer_bits: u8, br: u8, sr: u8, pad: u8, mode: u8) -> Vec<u8> {
        let h = [0xFF, 0xE0 | (version_bits << 3) | (layer_bits << 1) | 1, (br << 4) | (sr << 2) | (pad << 1), mode << 6];
        let info = mpeg_audio_header(&h).expect("valid header");
        let mut f = h.to_vec();
        f.resize(info.info.len, 0);
        f
    }

    #[test]
    fn mpeg_audio_headers() {
        // MPEG-1 Layer III, 128 kbps, 44.1 kHz, stereo: 417 bytes (418 padded), 1152 samples.
        let f = mp3_frame(3, 1, 9, 0, 0, 0);
        assert_eq!(frame_at(&f), Some(FrameInfo { kind: AudioKind::Mp3, len: 417, samples: 1152, sample_rate: 44_100, channels: 2, dependent: false, secondary_program: false }));
        assert_eq!(frame_at(&mp3_frame(3, 1, 9, 0, 1, 0)).unwrap().len, 418);
        // MPEG-2 Layer III, 64 kbps, 22.05 kHz, mono: 72*64000/22050 = 208 bytes, 576 samples.
        let f = frame_at(&mp3_frame(2, 1, 8, 0, 0, 3)).unwrap();
        assert_eq!((f.len, f.samples, f.sample_rate, f.channels), (208, 576, 22_050, 1));
        // MPEG-1 Layer II, 192 kbps, 48 kHz: 144*192000/48000 = 576 bytes.
        let f = frame_at(&mp3_frame(3, 2, 10, 1, 0, 0)).unwrap();
        assert_eq!((f.kind, f.len, f.samples), (AudioKind::Mp2, 576, 1152));
        // MPEG-1 Layer I, 128 kbps, 44.1 kHz: (12*128000/44100)*4 = 136 bytes, 384 samples.
        let f = frame_at(&mp3_frame(3, 3, 4, 0, 0, 0)).unwrap();
        assert_eq!((f.kind, f.len, f.samples), (AudioKind::Mp1, 136, 384));
        // MPEG 2.5 at 8 kHz.
        assert_eq!(frame_at(&mp3_frame(0, 1, 4, 2, 0, 0)).unwrap().sample_rate, 8_000);
        // Reserved values are not frames: bad version, bitrate index 15, sample-rate index 3.
        assert!(frame_at(&[0xFF, 0xE9, 0x90, 0x00]).is_none());
        assert!(frame_at(&[0xFF, 0xFB, 0xF0, 0x00]).is_none());
        assert!(frame_at(&[0xFF, 0xFB, 0x9C, 0x00]).is_none());
    }

    #[test]
    fn adts_ac3_and_eac3_headers() {
        // ADTS: AAC-LC, 48 kHz (index 3), stereo, 300 bytes, one raw data block.
        let len: usize = 300;
        let adts = [0xFF, 0xF1, 0x4C, 0x80 | ((len >> 11) & 3) as u8, (len >> 3) as u8, ((len & 7) << 5) as u8 | 0x1F, 0xFC];
        let f = frame_at(&adts).unwrap();
        assert_eq!((f.kind, f.len, f.samples, f.sample_rate, f.channels), (AudioKind::Aac, 300, 1024, 48_000, 2));
        // AC-3: 48 kHz, code 28 (384 kbps) = 768 words = 1536 bytes, bsid 8, acmod 7 (3/2) + LFE = 6 channels.
        let mut ac3 = vec![0x0B, 0x77, 0, 0, 28, 8 << 3, 0, 0];
        // acmod = 7 (bits 48..51), cmixlev(2) surmixlev(2), lfeon = 1 at bit 55.
        ac3[6] = 0b1110_0001;
        let f = frame_at(&ac3).unwrap();
        assert_eq!((f.kind, f.len, f.samples, f.sample_rate, f.channels), (AudioKind::Ac3, 1536, 1536, 48_000, 6));
        // 44.1 kHz, code 0: 69 words; code 1: 70 words.
        assert_eq!(frame_at(&[0x0B, 0x77, 0, 0, 0x40, 8 << 3, 0x40, 0]).unwrap().len, 138);
        assert_eq!(frame_at(&[0x0B, 0x77, 0, 0, 0x41, 8 << 3, 0x40, 0]).unwrap().len, 140);
        assert!(frame_at(&[0x0B, 0x77, 0, 0, 0xC0, 8 << 3, 0, 0]).is_none(), "fscod 3 is reserved");
        // E-AC-3: independent, substream 0, frmsiz 767 (1536 bytes), 48 kHz, 6 blocks, acmod 2, no LFE, bsid 16.
        let bits: u64 = (767 << 48) | (3 << 44) | (2 << 41) | (16 << 35);
        let mut e = vec![0x0B, 0x77];
        e.extend_from_slice(&bits.to_be_bytes()[..6]);
        let f = frame_at(&e).unwrap();
        assert_eq!((f.kind, f.len, f.samples, f.sample_rate, f.channels, f.dependent), (AudioKind::Eac3, 1536, 1536, 48_000, 2, false));
    }

    #[test]
    fn frames_are_scanned_resynchronised_and_a_cut_frame_is_kept() {
        let a = mp3_frame(3, 1, 9, 0, 0, 0);
        // Starts in the middle of a frame (garbage), then two whole frames, then a frame cut short.
        let data = [vec![0x12, 0x34, 0xFF, 0x00, 0x55], a.clone(), a.clone(), a[..100].to_vec()].concat();
        let (frames, keep_from) = scan_frames(&data, None);
        assert_eq!(frames.iter().map(|(o, _)| *o).collect::<Vec<_>>(), vec![5, 5 + 417]);
        assert_eq!(keep_from, 5 + 834, "the cut frame is kept for the next packet");
        // Completing it makes a third frame.
        let rest = [data[keep_from..].to_vec(), a[100..].to_vec()].concat();
        let (more, kept) = scan_frames(&rest, Some(AudioKind::Mp3));
        assert_eq!((more.len(), kept), (1, 417));
        // A different codec's frame does not continue the chain.
        assert_eq!(scan_frames(&data[5..], Some(AudioKind::Aac)).0.len(), 0);
        // A header-looking pair of bytes in the middle of garbage is not a frame: the chain must continue.
        let lone = [a.clone(), vec![0u8; 64]].concat();
        assert_eq!(scan_frames(&lone, None).0.len(), 0, "a frame followed by non-frame bytes is rejected");
    }

    #[test]
    fn the_info_frame_gives_the_encoder_delay() {
        let mut f = mp3_frame(3, 1, 9, 0, 0, 0);
        let at = 4 + 32; // MPEG-1 stereo: header + side information
        f[at..at + 4].copy_from_slice(b"Info");
        f[at + 4..at + 8].copy_from_slice(&1u32.to_be_bytes()); // frames field only
        f[at + 8..at + 12].copy_from_slice(&100u32.to_be_bytes());
        f[at + 12..at + 21].copy_from_slice(b"LAME3.100");
        f[at + 12 + 21..at + 12 + 24].copy_from_slice(&[0x24, 0x08, 0x70]); // delay 576 (0x240), padding 0x870
        assert_eq!(info_frame(&f).unwrap().delay, Some(576));
        // Without a LAME tag the frame is still recognised as non-audio.
        let mut g = mp3_frame(3, 1, 9, 0, 0, 0);
        g[at..at + 4].copy_from_slice(b"Xing");
        assert_eq!(info_frame(&g).unwrap().delay, None);
        assert!(info_frame(&mp3_frame(3, 1, 9, 0, 0, 0)).is_none());
    }

    #[test]
    fn the_chain_ignores_false_syncs_and_trailers() {
        let a = mp3_frame(3, 1, 9, 0, 0, 0);
        let mut file = vec![0x55; 37];
        file.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00, 1, 2, 3]); // lone sync pattern in junk
        file.extend_from_slice(&[0x55; 20]);
        for _ in 0..5 {
            file.extend_from_slice(&a);
        }
        let mut tag = b"TAG".to_vec();
        tag.resize(128, 0);
        file.extend_from_slice(&tag);
        let c = parse(MediaReader::Memory(std::sync::Arc::new(file)), "t", &[0, 0, 0, 0]).unwrap();
        assert_eq!(c.entries.len(), 5, "only the chained frames");
        assert_eq!(c.streams[0].codec, "mp3");
        assert_eq!(c.entries[4].pts, Some(4 * 1152));
    }

    /// A DTS core frame of `len` bytes (16-bit big-endian packing), header fields as given.
    fn dts_core(amode: u64, sfreq: u64, lfe: u64, nblks: u64, len: usize) -> Vec<u8> {
        let mut bits: u128 = 0x7FFE_8001; // sync
        let mut push = |v: u64, n: u32| bits = (bits << n) | u128::from(v);
        push(1, 1); // frame type: normal
        push(31, 5); // deficit samples
        push(0, 1); // CRC present
        push(nblks, 7);
        push(len as u64 - 1, 14);
        push(amode, 6);
        push(sfreq, 4);
        push(15, 5); // transmission rate
        push(0, 5); // fixed bit, dynamic range, timestamp, auxiliary data, HDCD
        push(0, 3); // extension audio id
        push(0, 2); // extension audio, ASPF
        push(lfe, 2);
        let used = 87;
        let mut f = (bits << (128 - used)).to_be_bytes().to_vec();
        f.resize(len, 0);
        f
    }

    /// The same frame as 14-bit words: each carries 14 bits of payload, sign-extended to 16.
    fn dts_pack14(frame: &[u8]) -> Vec<u8> {
        let bits: Vec<bool> = frame.iter().flat_map(|b| (0..8).rev().map(move |i| b >> i & 1 == 1)).collect();
        bits.chunks(14)
            .flat_map(|c| {
                let mut w = c.iter().enumerate().fold(0u16, |a, (i, &b)| a | u16::from(b) << (13 - i));
                if w & 0x2000 != 0 {
                    w |= 0xC000;
                }
                w.to_be_bytes()
            })
            .collect()
    }

    fn swap_pairs(d: &[u8]) -> Vec<u8> {
        d.chunks(2).flat_map(|c| c.iter().rev().copied().collect::<Vec<_>>()).collect()
    }

    #[test]
    fn dts_core_headers_in_the_four_packings() {
        // 5.1 (amode 9 = C L R Ls Rs + LFE), 48 kHz (code 13), 16 blocks of 32 samples, 1024 bytes.
        let be = dts_core(9, 13, 1, 15, 1024);
        let (f, amode, lfe) = dts_core_fields(&be).unwrap();
        assert_eq!((f.kind, f.len, f.samples, f.sample_rate, f.channels, f.dependent), (AudioKind::Dts, 1024, 512, 48_000, 6, false));
        assert_eq!((amode, lfe), (9, true));
        assert_eq!(frame_at(&be), Some(f));
        let le = swap_pairs(&be);
        assert_eq!(dts_core_fields(&le).map(|(i, a, l)| (i.len, i.samples, i.sample_rate, i.channels, a, l)), Some((1024, 512, 48_000, 6, 9, true)));
        // 14-bit packing stretches the frame by 8/7: 1024 bytes of payload take 1171 bytes, rounded to a word.
        let w14 = dts_pack14(&be);
        let (f14, a14, l14) = dts_core_fields(&w14).unwrap();
        assert_eq!((f14.len, f14.samples, f14.sample_rate, f14.channels, a14, l14), (1172, 512, 48_000, 6, 9, true));
        assert_eq!(w14.len(), 1172);
        let w14le = swap_pairs(&w14);
        assert_eq!(dts_core_fields(&w14le).map(|(i, a, l)| (i.len, i.samples, i.channels, a, l)), Some((1172, 512, 6, 9, true)));
    }

    #[test]
    fn dts_headers_that_are_not_frames_are_refused() {
        assert!(dts_core_fields(&dts_core(2, 13, 0, 15, 1024)).is_some());
        assert!(dts_core_fields(&dts_core(2, 0, 0, 15, 1024)).is_none(), "reserved sampling frequency");
        assert!(dts_core_fields(&dts_core(2, 13, 3, 15, 1024)).is_none(), "reserved LFE code");
        assert!(dts_core_fields(&dts_core(2, 13, 0, 3, 1024)).is_none(), "fewer than 6 blocks");
        assert!(dts_core_fields(&dts_core(2, 13, 0, 15, 64)).is_none(), "frame shorter than its header");
        assert!(dts_core_fields(&[0x7F, 0xFE, 0x80]).is_none());
    }

    #[test]
    fn dts_extension_substreams_are_dependent() {
        // Sync 0x64582025, user bits (8), substream index (2), narrow header (1), header size (8), frame size (16).
        let mut bits: u128 = 0x6458_2025;
        for (v, n) in [(0u64, 8u32), (0, 2), (0, 1), (11, 8), (2047, 16)] {
            bits = (bits << n) | u128::from(v);
        }
        let ext = (bits << (128 - 67)).to_be_bytes();
        let (info, _, _) = dts_core_fields(&ext).expect("an extension substream header");
        assert!(info.dependent, "it extends the core frame before it and is never decoded on its own");
        assert_eq!((info.kind, info.len), (AudioKind::Dts, 2048));
    }

    #[test]
    fn dts_channel_order_follows_the_common_layouts() {
        assert_eq!(dts_output_order(0, false), Some(vec![0]));
        assert_eq!(dts_output_order(2, false), Some(vec![0, 1]));
        // C L R Ls Rs + LFE -> L R C LFE Ls Rs
        assert_eq!(dts_output_order(9, true), Some(vec![1, 2, 0, 5, 3, 4]));
        // L R Ls Rs (quad) without LFE stays as it is.
        assert_eq!(dts_output_order(8, false), Some(vec![0, 1, 2, 3]));
        // C L R + LFE
        assert_eq!(dts_output_order(5, true), Some(vec![1, 2, 0, 3]));
        assert_eq!(dts_output_order(12, false), None, "more than five primary channels are left as they come");
    }

    #[test]
    fn dts_frames_are_chained_in_every_packing() {
        let be = dts_core(0, 13, 0, 15, 1024); // amode 0: one channel
        for (name, one) in [("16 BE", be.clone()), ("16 LE", swap_pairs(&be)), ("14 BE", dts_pack14(&be)), ("14 LE", swap_pairs(&dts_pack14(&be)))] {
            let stream = one.repeat(4);
            let (frames, keep) = scan_frames(&stream, Some(AudioKind::Dts));
            assert_eq!(frames.len(), 4, "{name}");
            assert_eq!(keep, stream.len(), "{name}");
            assert!(frames.iter().all(|(_, f)| f.samples == 512 && f.sample_rate == 48_000 && f.channels == 1), "{name}");
        }
    }
}
