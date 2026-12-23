//! Primary decoders: [remade_ffmpeg_rs](https://github.com/Remade-With-Rust/remade_ffmpeg_rs).
//!
//! The engine's own [`VideoDecoder`](crate::codecs::VideoDecoder) / [`AudioDecoder`](crate::codecs::AudioDecoder)
//! stay the only public entry points. For every codec listed in [`video_codec`] / [`audio_codec`] they
//! delegate to an `rff` decoder through the adapters in this module; any other codec keeps using the
//! engine's previous decoders (AC-3, MPEG-1/2/4, ProRes, A-law, ADPCM...), which `rff` does not decode.
//!
//! The adapters translate between two conventions:
//!
//! * **packets**: the engine hands over container payloads as stored (MP4/MKV/FLV: length-prefixed
//!   NAL units + an `avcC`/`hvcC` record; Matroska Vorbis: Xiph-laced headers). `rff` decoders expect
//!   Annex B NAL units with in-band parameter sets, and `u32`-LE length-prefixed Vorbis headers.
//! * **frames**: `rff` returns [`rff_core::Frame`]; the engine works with
//!   [`RawVideoFrame`] / [`RawAudioFrame`] (interleaved `f32`).
//!
//! Timestamps are never rewritten: each packet is stamped with the engine's `pts` (or `dts`) in the
//! stream time base, `rff` decoders carry it to the frame, and the frame goes back out unchanged.

use std::sync::OnceLock;

use rff_codec::{CodecParams, CodecRegistry, Decoder};
use rff_core::{AudioFrame, CodecId, Error as RffError, Frame, Packet, PacketFlags, PixelFormat, Rational, SampleFormat, VideoFrame};

use crate::codecs::RawAudioFrame;
use crate::container::{MediaPacket, StreamDesc};
use crate::error::{EngineError, Result};
use crate::frame::{Pixel, RawVideoFrame};

/// Video codecs decoded by `rff`, keyed by the engine's codec name.
pub fn video_codec(name: &str) -> Option<CodecId> {
    match name {
        "h264" | "avc" | "avc1" => Some(CodecId::H264),
        "hevc" | "h265" | "hvc1" | "hev1" => Some(CodecId::Hevc),
        "vp9" => Some(CodecId::Vp9),
        _ => None,
    }
}

/// Audio codecs decoded by `rff`, keyed by the engine's codec name.
pub fn audio_codec(name: &str) -> Option<CodecId> {
    match name {
        "aac" | "mp4a" => Some(CodecId::Aac),
        "mp3" => Some(CodecId::Mp3),
        "opus" => Some(CodecId::Opus),
        "vorbis" => Some(CodecId::Vorbis),
        "flac" => Some(CodecId::Flac),
        "alac" => Some(CodecId::Alac),
        _ => None,
    }
}

/// `false` when `MEDIA_PLAYER_400_DECODER=legacy`: diagnostic switch that forces the previous decoders,
/// to tell a decoder problem from a demuxer or renderer one (and for A/B runs of the test matrix).
/// True when `err` says the bitstream uses a feature rff does not implement (as opposed to corrupt or
/// truncated data, which another decoder would not fix).
pub fn is_unsupported(err: &crate::EngineError) -> bool {
    err.to_string().to_ascii_lowercase().contains("unsupported")
}

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("MEDIA_PLAYER_400_DECODER").is_ok_and(|v| v.eq_ignore_ascii_case("legacy")))
}

fn registry() -> &'static CodecRegistry {
    static REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut r = CodecRegistry::new();
        rff_codec_h264::register(&mut r);
        rff_codec_hevc::register(&mut r);
        rff_codec_vp9::register(&mut r);
        rff_codec_aac::register(&mut r);
        rff_codec_mp3::register(&mut r);
        rff_codec_opus::register(&mut r);
        rff_codec_vorbis::register(&mut r);
        rff_codec_flac::register(&mut r);
        rff_codec_alac::register(&mut r);
        r
    })
}

fn fail(stream: &StreamDesc, reason: impl Into<String>) -> EngineError {
    EngineError::Decoder { codec: stream.codec.clone(), reason: reason.into() }
}

fn panic_text(e: &(dyn std::any::Any + Send)) -> String {
    e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned())).unwrap_or_else(|| "unknown panic".into())
}

fn is_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])
}

/// True when `data` is exactly a chain of `nal_len`-byte length-prefixed NAL units.
///
/// Looking for a start code is not enough to tell the two layouts apart: with 4-byte lengths, a NAL of
/// 256..=511 bytes starts with `00 00 01 xx`, which *is* a 3-byte start code.
fn is_length_prefixed(data: &[u8], nal_len: usize) -> bool {
    if data.is_empty() || !(1..=4).contains(&nal_len) {
        return false;
    }
    let mut i = 0;
    while i < data.len() {
        let Some(next_i) = i.checked_add(nal_len) else { return false };
        let Some(head) = data.get(i..next_i) else { return false };
        let len = head.iter().fold(0usize, |a, &b| (a << 8) | usize::from(b));
        i = next_i;
        let Some(end) = i.checked_add(len) else { return false };
        if len == 0 || end > data.len() {
            return false;
        }
        i = end;
    }
    true
}

/// Everything needed to (re)build one configured `rff` decoder from a stream description.
struct Setup {
    id: CodecId,
    params: CodecParams,
    time_base: Rational,
    /// `Some(n)`: samples are `n`-byte length-prefixed NAL units that must become Annex B.
    nal_len: Option<usize>,
}

impl Setup {
    fn new(stream: &StreamDesc, id: CodecId) -> Self {
        let mut params = CodecParams {
            codec_id: id,
            width: stream.width,
            height: stream.height,
            sample_rate: stream.sample_rate,
            channels: stream.channels,
            extradata: stream.extra_data.clone(),
            ..CodecParams::default()
        };
        let mut nal_len = None;
        match id {
            CodecId::H264 | CodecId::Hevc => {
                let config = match id {
                    CodecId::H264 => rff_format::avc::parse_avcc(&stream.extra_data),
                    _ => rff_format::hvc::parse_hvcc(&stream.extra_data),
                };
                // An `avcC`/`hvcC` record: parameter sets go in-band as Annex B, packets are converted.
                // No record (MPEG-TS, raw Annex B): the packets already carry their parameter sets.
                match config {
                    Some(c) => {
                        nal_len = Some(c.nal_len);
                        params.extradata = c.headers_annexb;
                    }
                    None => params.extradata.clear(),
                }
            }
            CodecId::Vorbis => params.extradata = vorbis_headers(&stream.extra_data),
            _ => {}
        }
        Self { id, params, time_base: Rational { num: stream.time_base.0.max(1), den: stream.time_base.1.max(1) }, nal_len }
    }

    fn build(&self) -> std::result::Result<Box<dyn Decoder>, String> {
        let mut dec = registry().find_decoder(self.id).map_err(|e| e.to_string())?;
        dec.configure(&self.params).map_err(|e| e.to_string())?;
        Ok(dec)
    }

    fn packet(&self, pkt: &MediaPacket) -> Packet {
        let src = pkt.data();
        let data = match self.nal_len {
            // The stream has an avcC/hvcC record, so its samples are length-prefixed. Only a sample that
            // is *not* a valid length chain but does start with a start code is passed through as is.
            Some(n) if !src.is_empty() && (is_length_prefixed(src, n) || !is_annex_b(src)) => {
                let mut out = Vec::with_capacity(src.len() + 16);
                rff_format::avc::avcc_to_annexb(src, n, &mut out);
                out
            }
            _ => src.to_vec(),
        };
        Packet {
            stream_index: pkt.stream(),
            pts: pkt.pts().or(pkt.dts()),
            dts: pkt.dts(),
            duration: pkt.duration(),
            time_base: self.time_base,
            data,
            flags: PacketFlags { keyframe: pkt.is_key(), ..PacketFlags::default() },
            ..Packet::default()
        }
    }
}

/// Vorbis headers → the `u32`-LE length-prefixed form `rff` expects.
///
/// Accepts what the engine's demuxers produce: Matroska `CodecPrivate` (Xiph lacing:
/// `[count-1] [len]... ident comment setup`), the same already length-prefixed, or the three raw
/// header packets (`01vorbis`, `03vorbis`, `05vorbis`) back to back is *not* recoverable and yields an
/// empty value, which makes the decoder refuse to open (and the engine fall back).
fn vorbis_headers(extra: &[u8]) -> Vec<u8> {
    fn pack(headers: [&[u8]; 3]) -> Vec<u8> {
        let mut out = Vec::new();
        for h in headers {
            out.extend_from_slice(&(h.len() as u32).to_le_bytes());
            out.extend_from_slice(h);
        }
        out
    }
    // Xiph lacing.
    if extra.first() == Some(&2) {
        let mut i = 1;
        let mut lens = [0usize; 2];
        for l in &mut lens {
            let mut n = 0usize;
            loop {
                let Some(&b) = extra.get(i) else { return Vec::new() };
                i += 1;
                n = n.saturating_add(usize::from(b));
                if b != 255 {
                    break;
                }
            }
            *l = n;
        }
        let (a, b) = (lens[0], lens[1]);
        let Some(end_a) = i.checked_add(a) else { return Vec::new() };
        let Some(end_b) = end_a.checked_add(b) else { return Vec::new() };
        if let (Some(ident), Some(comment), Some(setup)) = (extra.get(i..end_a), extra.get(end_a..end_b), extra.get(end_b..))
            && ident.starts_with(b"\x01vorbis")
            && comment.starts_with(b"\x03vorbis")
            && setup.starts_with(b"\x05vorbis")
        {
            return pack([ident, comment, setup]);
        }
        return Vec::new();
    }
    // Already `u32`-LE length-prefixed.
    if extra.len() > 12 {
        let n = u32::from_le_bytes([extra[0], extra[1], extra[2], extra[3]]) as usize;
        if let Some(end) = 4usize.checked_add(n)
            && extra.get(4..end).is_some_and(|h| h.starts_with(b"\x01vorbis"))
        {
            return extra.to_vec();
        }
    }
    Vec::new()
}

// =================================================================================================
// Video
// =================================================================================================

/// One configured `rff` video decoder.
pub struct RffVideo {
    setup: Setup,
    dec: Box<dyn Decoder>,
}

impl RffVideo {
    /// `None`: `rff` does not decode this codec. `Some(Err)`: it does, but this stream cannot be opened.
    pub fn open(stream: &StreamDesc) -> Option<Result<Self>> {
        let id = video_codec(&stream.codec)?;
        let setup = Setup::new(stream, id);
        Some(setup.build().map(|dec| Self { setup, dec }).map_err(|e| fail(stream, e)))
    }

    /// Drops all decoder state (used after a seek). A decoder that cannot be rebuilt is kept as is.
    pub fn reset(&mut self) {
        if let Ok(dec) = self.setup.build() {
            self.dec = dec;
        }
    }

    /// Feeds one packet and appends every frame it makes available to `out`.
    pub fn send(&mut self, stream: &StreamDesc, pkt: &MediaPacket, out: &mut Vec<RawVideoFrame>) -> Result<()> {
        let packet = self.setup.packet(pkt);
        let sent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dec.send_packet(&packet)));
        let err = match sent {
            Ok(Ok(())) => None,
            Ok(Err(RffError::Again)) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(p) => {
                self.reset();
                Some(format!("decoder panicked: {}", panic_text(&*p)))
            }
        };
        self.drain(stream, out);
        err.map_or(Ok(()), |e| Err(fail(stream, e)))
    }

    /// End of input: flushes buffered frames into `out`.
    pub fn finish(&mut self, stream: &StreamDesc, out: &mut Vec<RawVideoFrame>) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dec.flush()));
        self.drain(stream, out);
    }

    fn drain(&mut self, stream: &StreamDesc, out: &mut Vec<RawVideoFrame>) {
        loop {
            let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dec.receive_frame()));
            match got {
                Ok(Ok(Frame::Video(vf))) => {
                    if let Some(f) = video_to_raw(stream, vf) {
                        out.push(f);
                    }
                }
                // Not a video frame, nothing ready, or end: stop.
                Ok(Ok(Frame::Audio(_))) | Ok(Err(_)) => break,
                Err(_) => {
                    self.reset();
                    break;
                }
            }
        }
    }
}

/// `None` for a pixel format the engine cannot display (rff's enum is `#[non_exhaustive]`).
fn pixel(f: PixelFormat) -> Option<Pixel> {
    Some(match f {
        PixelFormat::Yuv420p => Pixel::YUV420P,
        PixelFormat::Yuv422p => Pixel::YUV422P,
        PixelFormat::Yuv444p => Pixel::YUV444P,
        PixelFormat::Yuv420p10 => Pixel::YUV420P10LE,
        PixelFormat::Yuv422p10 => Pixel::YUV422P10LE,
        PixelFormat::Yuv444p10 => Pixel::YUV444P10LE,
        PixelFormat::Yuv420p12 => Pixel::YUV420P12LE,
        PixelFormat::Yuv422p12 => Pixel::YUV422P12LE,
        PixelFormat::Yuv444p12 => Pixel::YUV444P12LE,
        PixelFormat::Rgb24 => Pixel::RGB24,
        PixelFormat::Rgba => Pixel::RGBA,
        _ => return None,
    })
}

/// `(plane width, plane height)` in samples of every plane of `f`.
fn plane_dims(f: PixelFormat, w: u32, h: u32) -> Option<Vec<(u32, u32)>> {
    let (cw, ch) = match f {
        PixelFormat::Yuv420p | PixelFormat::Yuv420p10 | PixelFormat::Yuv420p12 => (w.div_ceil(2), h.div_ceil(2)),
        PixelFormat::Yuv422p | PixelFormat::Yuv422p10 | PixelFormat::Yuv422p12 => (w.div_ceil(2), h),
        PixelFormat::Yuv444p | PixelFormat::Yuv444p10 | PixelFormat::Yuv444p12 => (w, h),
        PixelFormat::Rgb24 | PixelFormat::Rgba => return Some(vec![(w, h)]),
        _ => return None,
    };
    Some(vec![(w, h), (cw, ch), (cw, ch)])
}

fn video_to_raw(stream: &StreamDesc, vf: VideoFrame) -> Option<RawVideoFrame> {
    let dims = plane_dims(vf.format, vf.width, vf.height)?;
    let format = pixel(vf.format)?;
    if vf.planes.len() < dims.len() || vf.strides.len() < dims.len() || vf.width == 0 || vf.height == 0 {
        return None;
    }
    let mut buffers = Vec::with_capacity(dims.len());
    for ((plane, stride), (pw, ph)) in vf.planes.into_iter().zip(vf.strides).zip(dims) {
        // A plane shorter than its geometry would panic later in the renderer: refuse the frame.
        if plane.len() < stride.checked_mul(ph as usize)? {
            return None;
        }
        buffers.push((plane, stride, pw, ph));
    }
    let mut frame = RawVideoFrame::from_planar_buffers(format, vf.width, vf.height, buffers);
    frame.set_pts(vf.pts);
    frame.set_aspect_ratio(stream.sar);
    frame.set_interlaced(stream.interlaced, true);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(stream.color_range);
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);
    Some(frame)
}

// =================================================================================================
// Audio
// =================================================================================================

/// ADTS sampling-frequency table (ISO/IEC 14496-3, Table 1.18).
const ADTS_RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];

/// Splits a buffer holding several ADTS frames (an MPEG-TS PES payload does) into
/// `(frame, core sampling rate)` pairs, and returns the trailing bytes of an incomplete last frame.
fn split_adts(data: &[u8]) -> (Vec<(&[u8], u32)>, &[u8]) {
    let mut frames = Vec::new();
    let mut i = 0;
    while i + 7 <= data.len() {
        let h = &data[i..];
        if h[0] != 0xFF || h[1] & 0xF0 != 0xF0 {
            return (frames, &[]);
        }
        let len = (usize::from(h[3] & 3) << 11) | (usize::from(h[4]) << 3) | usize::from(h[5] >> 5);
        let Some(&rate) = ADTS_RATES.get(usize::from((h[2] >> 2) & 0x0F)) else { return (frames, &[]) };
        if len < 7 {
            return (frames, &[]);
        }
        if i + len > data.len() {
            return (frames, &data[i..]);
        }
        frames.push((&data[i..i + len], rate));
        i += len;
    }
    (frames, &data[i..])
}

/// Assigns a timestamp to every decoded frame: the decoder's own when it gives one, otherwise the last
/// anchor plus the samples produced since (counted, not accumulated per frame, so that rounding to the
/// stream time base never drifts).
#[derive(Default)]
struct AudioClock {
    anchor: Option<i64>,
    done: u64,
}

impl AudioClock {
    fn seed(&mut self, pts: Option<i64>) {
        if self.anchor.is_none() {
            self.anchor = pts;
            self.done = 0;
        }
    }

    fn stamp(&mut self, tb: Rational, frame: &mut RawAudioFrame) {
        match frame.pts {
            Some(p) => {
                self.anchor = Some(p);
                self.done = 0;
            }
            None => {
                frame.pts = self.anchor.map(|a| {
                    let ticks = (u128::from(self.done) * tb.den.max(1) as u128 + u128::from(frame.sample_rate.max(1)) * tb.num.max(1) as u128 / 2)
                        / (u128::from(frame.sample_rate.max(1)) * tb.num.max(1) as u128);
                    a.saturating_add(ticks.min(i64::MAX as u128) as i64)
                });
            }
        }
        self.done += frame.frames() as u64;
    }
}

/// One configured `rff` audio decoder.
pub struct RffAudio {
    setup: Setup,
    dec: Box<dyn Decoder>,
    clock: AudioClock,
    /// Bytes of an ADTS frame cut by a packet boundary, completed by the next packet.
    carry: Vec<u8>,
}

impl RffAudio {
    /// `None`: `rff` does not decode this codec. `Some(Err)`: it does, but this stream cannot be opened.
    pub fn open(stream: &StreamDesc) -> Option<Result<Self>> {
        let id = audio_codec(&stream.codec)?;
        let setup = Setup::new(stream, id);
        Some(setup.build().map(|dec| Self { setup, dec, clock: AudioClock::default(), carry: Vec::new() }).map_err(|e| fail(stream, e)))
    }

    pub fn reset(&mut self) {
        if let Ok(dec) = self.setup.build() {
            self.dec = dec;
        }
        self.clock = AudioClock::default();
        self.carry.clear();
    }

    pub fn send(&mut self, stream: &StreamDesc, pkt: &MediaPacket, out: &mut Vec<RawAudioFrame>) -> Result<()> {
        let base = self.setup.packet(pkt);
        self.clock.seed(base.pts);
        // AAC in ADTS (MPEG-TS, `.aac`) has no AudioSpecificConfig extradata and may carry several frames
        // per packet: rff decodes one frame per packet, so split them only when extradata is absent.
        let mut packets = Vec::new();
        let is_adts_stream = self.setup.id == CodecId::Aac && self.setup.params.extradata.is_empty();
        if is_adts_stream && (self.carry.len() > 1 || (base.data.first() == Some(&0xFF) && base.data.get(1).is_some_and(|b| b & 0xF0 == 0xF0))) {
            let mut data = std::mem::take(&mut self.carry);
            data.extend_from_slice(&base.data);
            let (frames, rest) = split_adts(&data);
            let mut elapsed = 0u64;
            for (frame, rate) in frames {
                let mut p = base.clone();
                p.data = frame.to_vec();
                p.pts = base.pts.map(|b| {
                    let tb = self.setup.time_base;
                    b + ((elapsed * tb.den.max(1) as u64) as f64 / (f64::from(rate) * f64::from(tb.num.max(1)))).round() as i64
                });
                elapsed += 1024;
                packets.push(p);
            }
            self.carry = if rest.len() <= (16 << 10) { rest.to_vec() } else { Vec::new() };
        }
        if packets.is_empty() {
            packets.push(base);
        }
        let mut err = None;
        for packet in &packets {
            let sent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dec.send_packet(packet)));
            match sent {
                Ok(Ok(())) | Ok(Err(RffError::Again)) => {}
                Ok(Err(e)) => err = Some(e.to_string()),
                Err(p) => {
                    self.reset();
                    err = Some(format!("decoder panicked: {}", panic_text(&*p)));
                }
            }
            self.drain(out);
        }
        err.map_or(Ok(()), |e| Err(fail(stream, e)))
    }

    pub fn finish(&mut self, out: &mut Vec<RawAudioFrame>) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dec.flush()));
        self.drain(out);
    }

    fn drain(&mut self, out: &mut Vec<RawAudioFrame>) {
        loop {
            let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.dec.receive_frame()));
            match got {
                Ok(Ok(Frame::Audio(af))) => {
                    if let Some(mut f) = audio_to_raw(&af) {
                        self.clock.stamp(self.setup.time_base, &mut f);
                        out.push(f);
                    }
                }
                Ok(Ok(Frame::Video(_))) | Ok(Err(_)) => break,
                Err(_) => {
                    self.reset();
                    break;
                }
            }
        }
    }
}

/// Interleaved `f32` samples of `af`, or `None` when its buffers do not match its own header.
fn audio_to_raw(af: &AudioFrame) -> Option<RawAudioFrame> {
    let ch = usize::from(af.channels.max(1));
    let n = af.samples;
    if n == 0 {
        return None;
    }
    let total = n.checked_mul(ch)?;
    let bps = af.format.bytes_per_sample();
    match af.format {
        SampleFormat::F32Planar => {
            let need = n.checked_mul(4)?;
            if af.planes.len() < ch || af.planes.iter().take(ch).any(|p| p.len() < need) {
                return None;
            }
            let mut samples = vec![0.0_f32; total];
            for (c, plane) in af.planes.iter().take(ch).enumerate() {
                for (i, b) in plane.as_chunks::<4>().0.iter().take(n).enumerate() {
                    samples[i * ch + c] = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
            }
            Some(RawAudioFrame { samples, channels: af.channels.max(1), sample_rate: af.sample_rate, pts: af.pts })
        }
        fmt => {
            let need = total.checked_mul(bps)?;
            let plane = af.planes.first()?;
            if bps == 0 || plane.len() < need {
                return None;
            }
            let mut samples = vec![0.0_f32; total];
            for (dst, b) in samples.iter_mut().zip(plane.chunks_exact(bps)) {
                *dst = match fmt {
                    SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    SampleFormat::S16 => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0,
                    SampleFormat::U8 => (f32::from(b[0]) - 128.0) / 128.0,
                    SampleFormat::S24 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
                    SampleFormat::S32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
                    SampleFormat::F64 => f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32,
                    // Planar is handled above; anything else is a layout this engine does not know.
                    _ => return None,
                };
            }
            Some(RawAudioFrame { samples, channels: af.channels.max(1), sample_rate: af.sample_rate, pts: af.pts })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vorbis_xiph_headers_become_length_prefixed() {
        let ident = [b"\x01vorbis".as_slice(), &[0; 23]].concat();
        let comment = [b"\x03vorbis".as_slice(), &[1; 10]].concat();
        let setup = [b"\x05vorbis".as_slice(), &[2; 300]].concat();
        let mut xiph = vec![2u8, ident.len() as u8, comment.len() as u8];
        xiph.extend_from_slice(&ident);
        xiph.extend_from_slice(&comment);
        xiph.extend_from_slice(&setup);
        let packed = vorbis_headers(&xiph);
        let mut expect = Vec::new();
        for h in [&ident, &comment, &setup] {
            expect.extend_from_slice(&(h.len() as u32).to_le_bytes());
            expect.extend_from_slice(h);
        }
        assert_eq!(packed, expect);
        // Already packed: unchanged. Garbage: refused.
        assert_eq!(vorbis_headers(&expect), expect);
        assert!(vorbis_headers(&[2, 200, 200, 1, 2, 3]).is_empty());
        assert!(vorbis_headers(&[]).is_empty());
    }

    #[test]
    fn audio_formats_convert_to_interleaved_f32() {
        let planar = AudioFrame {
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::F32Planar,
            planes: vec![[0.5_f32, 0.25].iter().flat_map(|v| v.to_le_bytes()).collect(), [-0.5_f32, -0.25].iter().flat_map(|v| v.to_le_bytes()).collect()],
            samples: 2,
            pts: Some(7),
        };
        let raw = audio_to_raw(&planar).unwrap();
        assert_eq!(raw.samples, vec![0.5, -0.5, 0.25, -0.25]);
        assert_eq!((raw.channels, raw.sample_rate, raw.pts), (2, 48_000, Some(7)));

        let s16 =
            AudioFrame { format: SampleFormat::S16, planes: vec![[16_384_i16, -32_768].iter().flat_map(|v| v.to_le_bytes()).collect()], samples: 1, channels: 2, ..planar.clone() };
        assert_eq!(audio_to_raw(&s16).unwrap().samples, vec![0.5, -1.0]);

        // A header that promises more samples than the buffer holds is refused, not read past the end.
        let short = AudioFrame { samples: 100, ..s16 };
        assert!(audio_to_raw(&short).is_none());
    }

    #[test]
    fn short_video_planes_are_refused() {
        let vf = VideoFrame { width: 4, height: 4, format: PixelFormat::Yuv420p, planes: vec![vec![0; 16], vec![0; 4], vec![0; 3]], strides: vec![4, 2, 2], pts: None };
        assert!(video_to_raw(&StreamDesc::default(), vf).is_none());
        let ok = VideoFrame { width: 4, height: 4, format: PixelFormat::Yuv420p, planes: vec![vec![1; 16], vec![2; 4], vec![3; 4]], strides: vec![4, 2, 2], pts: Some(9) };
        let raw = video_to_raw(&StreamDesc::default(), ok).unwrap();
        assert_eq!((raw.width(), raw.height(), raw.planes_count(), raw.pts()), (4, 4, 3, Some(9)));
    }

    #[test]
    fn length_prefixed_samples_are_not_mistaken_for_annex_b() {
        // 4-byte length 0x000001B6 (438): the bytes read `00 00 01 B6`, a valid 3-byte start code prefix.
        let mut sample = vec![0, 0, 0x01, 0xB6];
        sample.extend(std::iter::repeat_n(0x55, 0x1B6));
        assert!(is_annex_b(&sample), "premise: it does look like Annex B");
        assert!(is_length_prefixed(&sample, 4));
        // Two NAL units; a chain that overruns, is empty, or has a zero length is not length-prefixed.
        let two = [&[0, 0, 0, 2, 9, 9][..], &[0, 0, 0, 1, 7][..]].concat();
        assert!(is_length_prefixed(&two, 4));
        assert!(!is_length_prefixed(&two[..two.len() - 1], 4));
        assert!(!is_length_prefixed(&[], 4));
        assert!(!is_length_prefixed(&[0, 0, 0, 0], 4));
        // A real Annex B access unit is not a valid chain.
        assert!(!is_length_prefixed(&[0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 1, 0x68, 4], 4));
        assert!(is_length_prefixed(&[0, 3, 1, 2, 3], 2));
    }

    #[test]
    fn adts_buffers_split_into_frames() {
        // Header: sync, MPEG-4, layer 0, no CRC | profile LC, 48 kHz (index 3), stereo | frame length in bits 30..43.
        let frame = |len: usize| {
            let mut f = vec![0xFF, 0xF1, 0x4C, 0x80 | ((len >> 11) & 3) as u8, (len >> 3) as u8, ((len & 7) << 5) as u8 | 0x1F, 0xFC];
            f.resize(len, 0xAA);
            f
        };
        let data = [frame(300), frame(260), frame(9)].concat();
        let (frames, rest) = split_adts(&data);
        assert_eq!(frames.iter().map(|(f, r)| (f.len(), *r)).collect::<Vec<_>>(), vec![(300, 48_000), (260, 48_000), (9, 48_000)]);
        assert!(rest.is_empty());
        // A cut last frame is returned for the next packet; garbage yields nothing.
        let cut = [frame(300), frame(260)[..100].to_vec()].concat();
        let (frames, rest) = split_adts(&cut);
        assert_eq!((frames.len(), rest.len()), (1, 100));
        assert!(split_adts(&[1, 2, 3, 4, 5, 6, 7, 8]).0.is_empty());
    }

    #[test]
    fn audio_clock_counts_samples_without_drift() {
        let tb = Rational { num: 1, den: 1000 };
        let mut clock = AudioClock::default();
        clock.seed(Some(5_000));
        let mut last = 0;
        // 1000 MP3 frames at 44.1 kHz carry no timestamp: the 1000th must sit at 5 s + 1000*1152/44100 s.
        for _ in 0..1000 {
            let mut f = RawAudioFrame { samples: vec![0.0; 1152 * 2], channels: 2, sample_rate: 44_100, pts: None };
            clock.stamp(tb, &mut f);
            last = f.pts.unwrap();
        }
        let expect = 5_000.0 + 999.0 * 1152.0 / 44_100.0 * 1000.0;
        assert!((last as f64 - expect).abs() <= 1.0, "{last} vs {expect}");
        // An explicit timestamp re-anchors the clock.
        let mut f = RawAudioFrame { samples: vec![0.0; 2], channels: 2, sample_rate: 44_100, pts: Some(90_000) };
        clock.stamp(tb, &mut f);
        let mut g = RawAudioFrame { samples: vec![0.0; 2], channels: 2, sample_rate: 44_100, pts: None };
        clock.stamp(tb, &mut g);
        assert_eq!((f.pts, g.pts), (Some(90_000), Some(90_000)));
    }

    #[test]
    fn codec_routing_is_explicit() {
        assert_eq!(video_codec("avc1"), Some(CodecId::H264));
        assert_eq!(video_codec("hvc1"), Some(CodecId::Hevc));
        assert_eq!(video_codec("vp9"), Some(CodecId::Vp9));
        // Not decoded by rff: must stay on the previous decoders.
        for c in ["mpeg2video", "mpeg4", "prores", "vp8", "av1", "wmv3"] {
            assert_eq!(video_codec(c), None, "{c}");
        }
        for c in ["ac3", "eac3", "mp2", "pcm_s16le", "adpcm_ima_wav", "pcm_alaw"] {
            assert_eq!(audio_codec(c), None, "{c}");
        }
    }
}
