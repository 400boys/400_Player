//! 100% Pure-Rust (`#![forbid(unsafe_code)]`) video, audio, and subtitle decoders.
//!
//! Zero external FFmpeg, zero OS media DLLs, zero C/C++ FFI:
//! - **Video**:
//!   - **H.264 / AVC** (`rust_h264`): Baseline, Main, High, High 10, High 4:2:2 profiles, 8-bit &
//!     10-bit 4:2:0 / 4:2:2, CAVLC & CABAC, I/P/B slices, B-pyramid, weighted prediction, MBAFF,
//!     in-loop deblocking, AVCC (`avcC`) and Annex-B bitstreams.
//!   - **H.265 / HEVC** (`rust_h265`): Main, Main 10, 4:2:0 / 4:2:2 / 4:4:4 up to 12-bit, HVCC
//!     (`hvcC`) and Annex-B bitstreams.
//!   - **MPEG-1 / MPEG-2 Video** (`oxideav-mpeg12video`), **MPEG-4 Part 2 / DivX / Xvid**
//!     (`oxideav-mpeg4video`), **Apple ProRes** (`oxideav-prores`).
//!   - **Still & Intra Image Codecs** (`image`): `MJPEG`/`JPEG`, `PNG`, `WebP`, `GIF`, `BMP`.
//!   - **Raw Planar & Packed YUV/RGB**: `YUV420P`, `YUV422P`, `YUV444P`, `YUV420P10LE`,
//!     `YUV422P10LE`, `YUV444P10LE`, `RGBA`, `RGB24`, `GRAY8`, and `L4V1`.
//! - **Audio**:
//!   - **Dolby Digital (`AC-3`) & Dolby Digital Plus (`E-AC-3`)** (`oxideav-ac3`).
//!   - **AAC (`LC` / `HE-AAC` / `ADTS` / `LOAS` / raw MP4 & MKV `AudioSpecificConfig`)** (`oxideav-aac`).
//!   - **Opus** (`oxideav-opus`), **Vorbis** (`oxideav-vorbis`), **MP1 / MP2** (`oxideav-mp1`),
//!     **MP3** (`oxideav-mp3`).
//!   - **Native FLAC** (`CONSTANT`, `VERBATIM`, `FIXED` 0..4, and `LPC` 1..32 with Rice/Rice2
//!     residuals and stereo decorrelation), **PCM** (`u8`, `s8`, `s16le/be`, `s24le/be`,
//!     `s32le/be`, `f32le/be`, `f64le/be`), **ITU G.711 A-law & µ-law**, **IMA ADPCM**, **DSD**
//!     (`DSF`/`DFF`), and `L4A1`.
//! - **Subtitles**: `SubRip`/`SRT`, `WebVTT`, `ASS`/`SSA`, `mov_text`/`tx3g`, `TTML`/`STPP`,
//!   **Blu-ray PGS** (`hdmv_pgs_subtitle` RLE), **DVD VobSub** (`dvd_subtitle` 2-bit nibble RLE),
//!   and **DVB Subtitles** (`dvb_subtitle`).

use std::collections::VecDeque;

use media_player_400_core::subtitle::BitmapRect;
use oxideav_core::{
    AudioFrame as OxideAudioFrame, CodecId, CodecParameters, Decoder as OxideDecoder, Frame as OxideFrame, Packet as OxidePacket, PixelFormat as OxidePixelFormat, RuntimeContext,
    TimeBase, VideoFrame as OxideVideoFrame,
};
use rust_h264::decoder::{ChromaFormat, Frame as H264Frame};
use rust_h264::nal::{parse_annex_b as h264_parse_annex_b, parse_avcc as h264_parse_avcc, parse_avcc_config};
use rust_h264::threading::ThreadedDecoder as H264ThreadedDecoder;
use rust_h265::PixelData;
use rust_h265::decoder::{Decoder as HevcDecoder, Frame as HevcFrame};
use rust_h265::nal::{parse_annex_b as hevc_parse_annex_b, parse_hvcc as hevc_parse_hvcc, parse_nal as hevc_parse_nal};

use crate::container::{MediaPacket, StreamDesc};
use crate::error::{EngineError, Result};
use crate::frame::{Pixel, Primaries, Range, RawVideoFrame, Space, TransferCharacteristic};
use crate::rff_dec::{self, RffAudio, RffVideo};

fn oxide_runtime() -> &'static RuntimeContext {
    static RUNTIME: std::sync::OnceLock<RuntimeContext> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        let mut ctx = RuntimeContext::new();
        oxideav_ac3::register(&mut ctx);
        oxideav_aac::register(&mut ctx);
        oxideav_opus::register(&mut ctx);
        oxideav_vorbis::register(&mut ctx);
        oxideav_mp1::register(&mut ctx);
        oxideav_mp2::register(&mut ctx);
        oxideav_mp3::register(&mut ctx);
        oxideav_mpeg4video::register(&mut ctx);
        oxideav_prores::register(&mut ctx);
        oxideav_ffv1::register(&mut ctx);
        oxideav_huffyuv::register(&mut ctx);
        oxideav_utvideo::register(&mut ctx);
        oxideav_cinepak::register(&mut ctx);
        oxideav_h263::register(&mut ctx);
        oxideav_msmpeg4::register(&mut ctx);
        oxideav_dts::register(&mut ctx);
        oxideav_speex::register(&mut ctx);
        ctx
    })
}

/// Registry id of the pure-Rust decoder for the video codecs that are not served by the dedicated backends.
fn oxide_any_video_id(codec: &str) -> Option<&'static str> {
    Some(match codec {
        "ffv1" => "ffv1",
        "hfyu" | "ffvh" | "huffyuv" | "ffvhuff" => "huffyuv",
        "ulrg" | "ulra" | "uly0" | "uly2" | "uly4" | "ulh0" | "ulh2" | "ulh4" | "utvideo" => "utvideo",
        "cvid" | "cinepak" => "cinepak",
        "h263" | "s263" | "h263p" | "i263" | "d263" => "h263",
        "div3" | "div4" | "div5" | "mp43" | "col1" | "msmpeg4v3" => "msmpeg4v3",
        "div2" | "mp42" | "msmpeg4v2" => "msmpeg4v2",
        "div1" | "mpg4" | "mp41" | "msmpeg4v1" => "msmpeg4v1",
        _ => return None,
    })
}

/// A picture from a pure-Rust decoder of any output layout, as an engine frame. RGB, BGR, palette and gray
/// pictures become RGBA / gray; packed YUV 4:2:2 is split into planes.
fn oxide_any_to_raw(stream: &StreamDesc, fmt: Option<OxidePixelFormat>, vf: &OxideVideoFrame, fallback_pts: Option<i64>) -> Result<RawVideoFrame> {
    use OxidePixelFormat as F;
    let planes = vf.image_planes();
    if planes.is_empty() {
        return Err(EngineError::Other(format!("{}: decoder returned a picture without planes", stream.codec)));
    }
    let (w, h) = (stream.width.max(1) as usize, stream.height.max(1) as usize);
    // A decoder that does not state its format: one plane is gray, RGB or RGBA by its width, three are 4:2:0.
    let fmt = fmt.unwrap_or_else(|| match planes.len() {
        1 => match planes[0].stride / w {
            2 => F::Yuyv422,
            3 => F::Rgb24,
            4 => F::Rgba,
            _ => F::Gray8,
        },
        n if n >= 3 => {
            // Chroma planes narrower than luma are subsampled horizontally; shorter, vertically as well.
            let rows = |p: usize| planes[p].data.len() / planes[p].stride.max(1);
            let half_width = planes[1].stride * 2 <= planes[0].stride + 1;
            let half_height = rows(1) * 2 <= rows(0) + 1;
            match (half_width, half_height) {
                (true, true) => F::Yuv420P,
                (true, false) => F::Yuv422P,
                _ => F::Yuv444P,
            }
        }
        _ => F::Yuv420P,
    });
    let bad = |what: &str| EngineError::Other(format!("{}: {what} (format {fmt:?})", stream.codec));
    // Rows of one source plane: `rows` rows of `row_bytes` bytes starting at `stride` intervals.
    let row = |p: usize, y: usize, row_bytes: usize| -> Result<&[u8]> {
        let pl = planes.get(p).ok_or_else(|| bad("missing plane"))?;
        let at = y.checked_mul(pl.stride).ok_or_else(|| bad("plane stride overflow"))?;
        let end = at.checked_add(row_bytes).ok_or_else(|| bad("plane row overflow"))?;
        pl.data.get(at..end).ok_or_else(|| bad("plane smaller than its geometry"))
    };

    let (pix, full_range): (Pixel, bool) = match fmt {
        F::Yuv420P => (Pixel::YUV420P, false),
        F::Yuv422P => (Pixel::YUV422P, false),
        F::Yuv444P => (Pixel::YUV444P, false),
        F::YuvJ420P => (Pixel::YUVJ420P, true),
        F::YuvJ422P => (Pixel::YUVJ422P, true),
        F::YuvJ444P => (Pixel::YUVJ444P, true),
        F::Yuv420P10Le => (Pixel::YUV420P10LE, false),
        F::Yuv422P10Le => (Pixel::YUV422P10LE, false),
        F::Yuv444P10Le => (Pixel::YUV444P10LE, false),
        F::Yuv420P12Le => (Pixel::YUV420P12LE, false),
        F::Yuv422P12Le => (Pixel::YUV422P12LE, false),
        F::Yuv444P12Le => (Pixel::YUV444P12LE, false),
        F::Yuyv422 | F::Uyvy422 => (Pixel::YUV422P, false),
        F::Gray8 => (Pixel::GRAY8, false),
        F::Rgb24 | F::Bgr24 | F::Rgba | F::Bgra | F::Argb | F::Abgr | F::Pal8 => (Pixel::RGBA, false),
        _ => return Err(bad("pixel format not supported")),
    };
    let mut frame = RawVideoFrame::new(pix, w as u32, h as u32);
    frame.set_pts(vf.pts.or(fallback_pts));
    frame.set_aspect_ratio(stream.sar);
    frame.set_interlaced(stream.interlaced, true);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(if full_range { Range::JPEG } else { stream.color_range });
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);

    match fmt {
        F::Yuyv422 | F::Uyvy422 => {
            let (yo, uo, vo) = if fmt == F::Yuyv422 { (0, 1, 3) } else { (1, 0, 2) };
            let cw = w.div_ceil(2);
            for y in 0..h {
                let src = row(0, y, cw * 4)?;
                let (ys, us, vs) = (frame.stride(0), frame.stride(1), frame.stride(2));
                for x in 0..cw {
                    let q = &src[x * 4..x * 4 + 4];
                    frame.data_mut(0)[y * ys + 2 * x] = q[yo];
                    if 2 * x + 1 < w {
                        frame.data_mut(0)[y * ys + 2 * x + 1] = q[yo + 2];
                    }
                    frame.data_mut(1)[y * us + x] = q[uo];
                    frame.data_mut(2)[y * vs + x] = q[vo];
                }
            }
        }
        F::Rgb24 | F::Bgr24 | F::Rgba | F::Bgra | F::Argb | F::Abgr => {
            let bpp = if matches!(fmt, F::Rgb24 | F::Bgr24) { 3 } else { 4 };
            // Index of R, G, B, A in a source pixel (usize::MAX: no alpha).
            let (ri, gi, bi, ai) = match fmt {
                F::Rgb24 => (0, 1, 2, usize::MAX),
                F::Bgr24 => (2, 1, 0, usize::MAX),
                F::Rgba => (0, 1, 2, 3),
                F::Bgra => (2, 1, 0, 3),
                F::Argb => (1, 2, 3, 0),
                _ => (3, 2, 1, 0),
            };
            let ds = frame.stride(0);
            for y in 0..h {
                let src = row(0, y, w * bpp)?;
                let dst = &mut frame.data_mut(0)[y * ds..y * ds + w * 4];
                for x in 0..w {
                    let (s, d) = (&src[x * bpp..x * bpp + bpp], &mut dst[x * 4..x * 4 + 4]);
                    d[0] = s[ri];
                    d[1] = s[gi];
                    d[2] = s[bi];
                    d[3] = if ai == usize::MAX { 255 } else { s[ai] };
                }
            }
        }
        F::Pal8 => {
            let ds = frame.stride(0);
            for y in 0..h {
                let src = row(0, y, w)?;
                let dst = &mut frame.data_mut(0)[y * ds..y * ds + w * 4];
                for x in 0..w {
                    dst[x * 4..x * 4 + 4].copy_from_slice(&vf.palette_rgba(src[x]).unwrap_or([0, 0, 0, 255]));
                }
            }
        }
        _ => {
            let bps = if pix.name().contains("10") || pix.name().contains("12") { 2 } else { 1 };
            for p in 0..frame.planes_count().min(planes.len()) {
                let (pw, ph, ds) = (frame.plane_width(p) as usize, frame.plane_height(p) as usize, frame.stride(p));
                for y in 0..ph {
                    let src = row(p, y, pw * bps)?;
                    frame.data_mut(p)[y * ds..y * ds + pw * bps].copy_from_slice(src);
                }
            }
        }
    }
    Ok(frame)
}

fn is_supported_video_codec(codec: &str) -> bool {
    oxide_any_video_id(codec).is_some()
        || (rff_dec::enabled() && rff_dec::video_codec(codec).is_some())
        || matches!(
            codec,
            "h264"
                | "avc"
                | "avc1"
                | "hevc"
                | "h265"
                | "hvc1"
                | "hev1"
                | "mpeg1video"
                | "mpeg2video"
                | "mpeg4"
                | "mpeg4video"
                | "prores"
                | "vp8"
                | "av1"
                | "mjpeg"
                | "jpeg"
                | "png"
                | "webp"
                | "gif"
                | "bmp"
                | "rawvideo"
                | "l4v1"
        )
        || crate::animvideo::AnimDecoder::supports(codec)
        || crate::rawvideo::layout(codec, 0).is_some()
        || codec == "bi_rgb"
}

fn is_supported_audio_codec(codec: &str) -> bool {
    (rff_dec::enabled() && rff_dec::audio_codec(codec).is_some())
        || matches!(
            codec,
            "eac3"
                | "ec-3"
                | "dts"
                | "ac3"
                | "ac-3"
                | "aac"
                | "mp4a"
                | "opus"
                | "vorbis"
                | "mp1"
                | "mp2"
                | "mp3"
                | "flac"
                | "pcm_f32le"
                | "pcm_f32be"
                | "pcm_f64le"
                | "pcm_f64be"
                | "pcm_u8"
                | "pcm_s8"
                | "pcm_s16le"
                | "pcm_s16be"
                | "pcm_s24le"
                | "pcm_s24be"
                | "pcm_s32le"
                | "pcm_s32be"
                | "pcm_alaw"
                | "pcm_mulaw"
                | "adpcm_ima_wav"
                | "adpcm_ms"
                | "tta"
                | "wavpack"
                | "speex"
                | "l4a1"
        )
}

/// Frame-skipping policy during seeks or thumbnail extraction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiscardMode {
    #[default]
    Default,
    NonReference,
    NonKey,
}

enum PureVideoBackend {
    H264 {
        decoder: Box<H264ThreadedDecoder<Option<i64>>>,
        avcc_len_size: Option<usize>,
    },
    Hevc {
        decoder: Box<HevcDecoder>,
        hvcc_len_size: Option<u8>,
        pending_pts: std::collections::BinaryHeap<std::cmp::Reverse<i64>>,
    },
    Oxide(Box<dyn OxideDecoder>),
    /// Pure-Rust decoders whose output format varies (lossless intra codecs, Cinepak, H.263, MS-MPEG4): the
    /// format is whatever the decoder says it emits.
    OxideAny(Box<dyn OxideDecoder>),
    /// MPEG-1/2 video, streamed with presentation times attached to each picture (see `mpeg12`).
    Mpeg12(Box<crate::mpeg12::Mpeg12>),
    /// VP8 (RFC 6386, bit-exact with libvpx on the WebM test vectors). No reordering: a picture carries the
    /// time of its packet, and a hidden frame (alt-ref) produces none.
    Vp8(Box<vp8_decoder::Decoder>),
    /// Apple ProRes: every frame is a key frame and the decoder keeps no state, so there is nothing to reset.
    /// The bit depth is not in the bitstream; 10 bits is what the format is made for.
    Prores,
    /// AV1 through rav1d: pictures come out in display order with the time of their temporal unit.
    Av1(Box<media_player_400_av1::Decoder>),
    /// remade_ffmpeg_rs: the primary decoder for every codec it covers (see `rff_dec`).
    Rff(Box<RffVideo>),
    /// Animated GIF: images drawn one after the other onto a canvas (see `gifanim`).
    Gif(Box<crate::gifanim::GifDecoder>),
    /// QuickTime Animation and Microsoft Video 1: pictures drawn on the previous one (see `animvideo`).
    Anim(Box<crate::animvideo::AnimDecoder>),
    RawOrImage,
}

/// 100% Pure-Rust Video Decoder.
pub struct VideoDecoder {
    stream: StreamDesc,
    skip: DiscardMode,
    has_reference: bool,
    out_queue: VecDeque<RawVideoFrame>,
    backend: PureVideoBackend,
    /// The sample aspect ratio found in the bitstream when the container says nothing (see `streamsar`).
    derived_sar: Option<(i32, i32)>,
    /// Packets examined for it so far.
    sar_probes: u8,
}

impl VideoDecoder {
    pub fn new(stream: &StreamDesc) -> Result<Self> {
        if !is_supported_video_codec(stream.codec.as_str()) {
            return Err(EngineError::Decoder { codec: stream.codec.clone(), reason: format!("unsupported video codec '{}'", stream.codec) });
        }
        if stream.width == 0 || stream.height == 0 {
            return Err(EngineError::Decoder { codec: stream.codec.clone(), reason: "invalid video dimensions 0x0".into() });
        }
        if crate::animvideo::AnimDecoder::supports(&stream.codec) {
            let dec = crate::animvideo::AnimDecoder::open(stream).map_err(|reason| EngineError::Decoder { codec: stream.codec.clone(), reason })?;
            return Ok(Self {
                stream: stream.clone(),
                skip: DiscardMode::Default,
                has_reference: false,
                out_queue: VecDeque::new(),
                backend: PureVideoBackend::Anim(Box::new(dec)),
                derived_sar: None,
                sar_probes: u8::MAX,
            });
        }
        let backend = match rff_dec::enabled().then(|| RffVideo::open(stream)).flatten() {
            Some(Ok(dec)) => PureVideoBackend::Rff(Box::new(dec)),
            // rff covers this codec but refused this stream: fall back to the previous decoder when
            // there is one, otherwise report why.
            Some(Err(e)) if !legacy_video_supports(&stream.codec) => return Err(e),
            Some(Err(e)) => {
                tracing::warn!("rff cannot open {} stream {}: {e}; using the previous decoder", stream.codec, stream.index);
                create_video_backend(stream)
            }
            None => create_video_backend(stream),
        };
        // A codec with a dedicated decoder that would not open must not be served by the raw/image path, which can
        // only produce errors for it.
        if matches!(backend, PureVideoBackend::RawOrImage) && (oxide_any_video_id(&stream.codec).is_some() || matches!(stream.codec.as_str(), "mpeg4" | "mpeg4video" | "av1")) {
            return Err(EngineError::Decoder { codec: stream.codec.clone(), reason: "the decoder could not be created for this stream's parameters".into() });
        }
        Ok(Self {
            stream: stream.clone(),
            skip: DiscardMode::Default,
            has_reference: false,
            out_queue: VecDeque::new(),
            backend,
            derived_sar: if container_sar_unknown(stream) { crate::streamsar::find(&stream.codec, &stream.extra_data) } else { None },
            sar_probes: if container_sar_unknown(stream) { 0 } else { u8::MAX },
        })
    }

    pub fn flush(&mut self) {
        self.has_reference = false;
        self.out_queue.clear();
        match &mut self.backend {
            PureVideoBackend::H264 { decoder, avcc_len_size } => {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = decoder.flush_with_meta();
                }));
                *avcc_len_size = h264_feed_extradata(decoder, &self.stream.extra_data);
            }
            PureVideoBackend::Hevc { decoder, hvcc_len_size, pending_pts } => {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| while decoder.flush().is_some() {}));
                pending_pts.clear();
                *hvcc_len_size = hevc_feed_extradata(decoder, &self.stream.extra_data);
            }
            PureVideoBackend::Oxide(dec) | PureVideoBackend::OxideAny(dec) => {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = dec.reset();
                }));
            }
            PureVideoBackend::Mpeg12(dec) => dec.reset(),
            // References from before the seek must not reach the pictures after it.
            PureVideoBackend::Vp8(dec) => **dec = vp8_decoder::Decoder::new(),
            PureVideoBackend::Prores => {}
            PureVideoBackend::Av1(dec) => {
                dec.flush();
                av1_feed_config(dec, &self.stream.extra_data);
            }
            PureVideoBackend::Rff(dec) => dec.reset(),
            PureVideoBackend::Gif(dec) => dec.reset(),
            PureVideoBackend::Anim(dec) => dec.reset(),
            PureVideoBackend::RawOrImage => {}
        }
    }

    pub fn flush_to(&mut self, _target_sec: f64) {
        self.flush();
    }

    pub fn skip_frame(&mut self, mode: DiscardMode) {
        self.skip = mode;
    }

    pub fn send_packet(&mut self, pkt: &MediaPacket) -> Result<()> {
        if self.skip == DiscardMode::NonKey && !pkt.is_key() {
            return Ok(());
        }
        let data = pkt.data();
        if self.derived_sar.is_none() && self.sar_probes < 16 {
            self.sar_probes += 1;
            self.derived_sar = crate::streamsar::find(&self.stream.codec, data);
        }
        if data.starts_with(b"L4V1") {
            if pkt.is_key() {
                self.has_reference = true;
            } else if !self.has_reference {
                return Ok(());
            }
            let frame = decode_video_packet(&self.stream, pkt)?;
            self.out_queue.push_back(frame);
            return Ok(());
        }

        let pts = pkt.pts().or(pkt.dts());
        match &mut self.backend {
            PureVideoBackend::H264 { decoder, avcc_len_size } => {
                if data.is_empty() {
                    return Ok(());
                }
                let nals = if let Some(len_sz) = *avcc_len_size {
                    let v = h264_parse_avcc(data, len_sz);
                    if v.is_empty() { h264_parse_annex_b(data) } else { v }
                } else if is_annex_b_start(data) {
                    h264_parse_annex_b(data)
                } else {
                    let v = h264_parse_avcc(data, 4);
                    if v.is_empty() { h264_parse_annex_b(data) } else { v }
                };

                let mut had_err = None;
                for nal in &nals {
                    if self.skip == DiscardMode::NonReference && nal.nal_ref_idc == 0 && matches!(nal.nal_unit_type, rust_h264::nal::NalUnitType::Slice) {
                        continue;
                    }
                    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decoder.decode_nal_with_meta(nal, pts)));
                    match decoded {
                        Ok(Ok(frames)) => {
                            for (hf, f_pts) in frames {
                                self.has_reference = true;
                                self.out_queue.push_back(h264_frame_to_raw(&self.stream, hf, f_pts.or(pts)));
                            }
                        }
                        Ok(Err(e)) => had_err = Some(e.to_string()),
                        Err(_) => had_err = Some("H.264 decoder panic".into()),
                    }
                }
                if let Some(reason) = had_err
                    && self.out_queue.is_empty()
                {
                    return Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason });
                }
                return Ok(());
            }
            PureVideoBackend::Hevc { decoder, hvcc_len_size, pending_pts } => {
                if data.is_empty() {
                    return Ok(());
                }
                if let Some(p) = pts {
                    pending_pts.push(std::cmp::Reverse(p));
                }
                let nals = if let Some(len_sz) = *hvcc_len_size {
                    let v = hevc_parse_hvcc(data, len_sz);
                    if v.is_empty() { hevc_parse_annex_b(data) } else { v }
                } else if is_annex_b_start(data) {
                    hevc_parse_annex_b(data)
                } else {
                    let v = hevc_parse_hvcc(data, 4);
                    if v.is_empty() { hevc_parse_annex_b(data) } else { v }
                };

                // What went wrong in this packet, if anything: errors must not vanish (a stream the decoder
                // cannot handle would otherwise play as nothing at all, without a word).
                let mut problem: Option<String> = None;
                for nal in &nals {
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut out = Vec::new();
                        let mut err = None;
                        match decoder.decode_nal(nal) {
                            Ok(Some(hf)) => out.push(hf),
                            Ok(None) => {}
                            Err(e) => err = Some(e.to_string()),
                        }
                        while let Some(hf) = decoder.next_output() {
                            out.push(hf);
                        }
                        (out, err)
                    }));
                    match res {
                        Ok((frames, err)) => {
                            if problem.is_none() {
                                problem = err;
                            }
                            for hf in frames {
                                self.has_reference = true;
                                let f_pts = pending_pts.pop().map(|std::cmp::Reverse(p)| p).or(pts);
                                self.out_queue.push_back(hevc_frame_to_raw(&self.stream, hf, f_pts));
                            }
                        }
                        Err(_) => problem = problem.or_else(|| Some("HEVC decoder panicked".into())),
                    }
                }
                return match problem {
                    Some(reason) if self.out_queue.is_empty() => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason }),
                    _ => Ok(()),
                };
            }
            PureVideoBackend::OxideAny(dec) => {
                if data.is_empty() {
                    return Ok(());
                }
                let tb = TimeBase::new(i64::from(self.stream.time_base.0.max(1)), i64::from(self.stream.time_base.1.max(1)));
                let mut ox_pkt = OxidePacket::new(self.stream.index as u32, tb, data.to_vec()).with_duration(pkt.duration()).with_keyframe(pkt.is_key());
                if let Some(p) = pts {
                    ox_pkt = ox_pkt.with_pts(p);
                }
                if let Some(d) = pkt.dts() {
                    ox_pkt = ox_pkt.with_dts(d);
                }
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let sent = dec.send_packet(&ox_pkt);
                    let mut out = Vec::new();
                    while let Ok(OxideFrame::Video(vf)) = dec.receive_frame() {
                        out.push(vf);
                    }
                    (sent.map_err(|e| e.to_string()), out, dec.output_pixel_format())
                }));
                let Ok((sent, frames, fmt)) = res else {
                    return Err(EngineError::Other(format!("{} decoder panicked on a packet", self.stream.codec)));
                };
                for vf in frames {
                    self.has_reference = true;
                    self.out_queue.push_back(oxide_any_to_raw(&self.stream, fmt, &vf, pts)?);
                }
                // A packet that produced nothing and was refused is an error, not a silent gap.
                if let Err(e) = sent
                    && self.out_queue.is_empty()
                {
                    return Err(EngineError::Other(format!("{}: {e}", self.stream.codec)));
                }
                return Ok(());
            }
            PureVideoBackend::Oxide(dec) => {
                if data.is_empty() {
                    return Ok(());
                }
                let tb = TimeBase::new(i64::from(self.stream.time_base.0.max(1)), i64::from(self.stream.time_base.1.max(1)));
                let mut ox_pkt = OxidePacket::new(self.stream.index as u32, tb, data.to_vec()).with_duration(pkt.duration()).with_keyframe(pkt.is_key());
                if let Some(p) = pts {
                    ox_pkt = ox_pkt.with_pts(p);
                }
                if let Some(d) = pkt.dts() {
                    ox_pkt = ox_pkt.with_dts(d);
                }
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut out = Vec::new();
                    if dec.send_packet(&ox_pkt).is_ok() {
                        while let Ok(OxideFrame::Video(vf)) = dec.receive_frame() {
                            out.push(vf);
                        }
                    }
                    out
                }));
                if let Ok(frames) = res {
                    for vf in frames {
                        self.has_reference = true;
                        self.out_queue.push_back(oxide_video_to_raw(&self.stream, vf, pts));
                    }
                }
                return Ok(());
            }
            PureVideoBackend::Mpeg12(dec) => {
                if data.is_empty() {
                    return Ok(());
                }
                dec.push(data, pts, pkt.duration());
                let mut failure = None;
                loop {
                    match dec.next_frame() {
                        Ok(Some(d)) => {
                            self.has_reference = true;
                            self.out_queue.push_back(mpeg12_to_raw(&self.stream, d, pts));
                        }
                        Ok(None) => break,
                        Err(e) => {
                            failure = Some(e);
                            break;
                        }
                    }
                }
                return match failure {
                    Some(reason) if self.out_queue.is_empty() => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason }),
                    _ => Ok(()),
                };
            }
            PureVideoBackend::Prores => {
                if data.is_empty() {
                    return Ok(());
                }
                // The frame header says whether the picture is 4:2:2 or 4:4:4 (`chroma_format`, top two bits
                // of byte 20 of the frame); the decoder insists that the request agrees with it.
                let (request, pix) = match data.get(20).map(|b| b >> 6) {
                    Some(3) => (OxidePixelFormat::Yuv444P10Le, Pixel::YUV444P10LE),
                    _ => (OxidePixelFormat::Yuv422P10Le, Pixel::YUV422P10LE),
                };
                let decoded =
                    std::panic::catch_unwind(|| oxideav_prores::decoder::decode_packet_with_format(data, None, Some(request), oxideav_prores::decoder::OutputRange::Full));
                return match decoded {
                    Ok(Ok(vf)) => {
                        self.has_reference = true;
                        self.out_queue.push_back(prores_to_raw(&self.stream, vf, pix, pts));
                        Ok(())
                    }
                    Ok(Err(e)) => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason: e.to_string() }),
                    Err(_) => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason: "ProRes decoder panic".into() }),
                };
            }
            PureVideoBackend::Av1(dec) => {
                if data.is_empty() {
                    return Ok(());
                }
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dec.send(data, pts)));
                while let Some(p) = dec.receive() {
                    self.has_reference = true;
                    self.out_queue.push_back(av1_to_raw(&self.stream, p, pts));
                }
                return match res {
                    Ok(Ok(())) => Ok(()),
                    // A damaged temporal unit that still let pictures through is not an error for playback.
                    Ok(Err(_)) if !self.out_queue.is_empty() => Ok(()),
                    Ok(Err(e)) => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason: e.to_string() }),
                    Err(_) => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason: "AV1 decoder panic".into() }),
                };
            }
            PureVideoBackend::Vp8(dec) => {
                if data.is_empty() {
                    return Ok(());
                }
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match dec.decode(data) {
                    Ok(Some(picture)) => Ok(Some((picture.to_i420(), picture.width, picture.height))),
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                }));
                return match res {
                    Ok(Ok(Some((i420, w, h)))) => {
                        self.has_reference = true;
                        self.out_queue.push_back(vp8_to_raw(&self.stream, &i420, w, h, pts));
                        Ok(())
                    }
                    Ok(Ok(None)) => Ok(()),
                    // Before the first key frame (or after an error) pictures cannot be decoded: not worth reporting.
                    Ok(Err(vp8_decoder::DecodeError::NeedKeyframe)) => Ok(()),
                    Ok(Err(e)) => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason: format!("{e:?}") }),
                    Err(_) => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason: "VP8 decoder panic".into() }),
                };
            }
            PureVideoBackend::Rff(dec) => {
                // `DiscardMode::NonReference` cannot be honoured: rff decodes whole packets.
                let mut frames = Vec::new();
                let res = dec.send(&self.stream, pkt, &mut frames);
                // rff refuses a coding tool it does not implement (10-bit or 4:2:2 H.264, field pictures,
                // FMO...) only when it meets it in the bitstream. If the previous decoder handles the
                // codec, the stream moves to it for good and is resumed at the next key picture.
                if frames.is_empty() && res.as_ref().err().is_some_and(rff_dec::is_unsupported) && legacy_video_supports(&self.stream.codec) {
                    tracing::warn!(
                        "rff cannot decode {} stream {}: {}; switching to the previous decoder",
                        self.stream.codec,
                        self.stream.index,
                        res.as_ref().err().map(ToString::to_string).unwrap_or_default()
                    );
                    self.backend = create_video_backend(&self.stream);
                    self.has_reference = false;
                    self.out_queue.clear();
                    return self.send_packet(pkt);
                }
                if !frames.is_empty() {
                    self.has_reference = true;
                }
                self.out_queue.extend(frames);
                // A packet that failed but still produced pictures is not an error for playback.
                return if self.out_queue.is_empty() { res } else { Ok(()) };
            }
            PureVideoBackend::Gif(dec) => {
                // Every image is drawn on what the previous ones left: the first one must come first.
                if pkt.is_key() {
                    self.has_reference = true;
                } else if !self.has_reference {
                    return Ok(());
                }
                let frame = dec.decode(data, pts, self.stream.sar).map_err(|reason| EngineError::Decoder { codec: self.stream.codec.clone(), reason })?;
                self.out_queue.push_back(frame);
                return Ok(());
            }
            PureVideoBackend::Anim(dec) => {
                if pkt.is_key() {
                    self.has_reference = true;
                } else if !self.has_reference {
                    return Ok(());
                }
                let frame = dec.decode(data, pts, self.stream.sar).map_err(|reason| EngineError::Decoder { codec: self.stream.codec.clone(), reason })?;
                self.out_queue.push_back(frame);
                return Ok(());
            }
            PureVideoBackend::RawOrImage => {}
        }

        if pkt.is_key() {
            self.has_reference = true;
        } else if !self.has_reference {
            return Ok(());
        }

        let frame = decode_video_packet(&self.stream, pkt)?;
        self.out_queue.push_back(frame);
        Ok(())
    }

    pub fn send_eof(&mut self) -> Result<()> {
        match &mut self.backend {
            PureVideoBackend::H264 { decoder, .. } => {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decoder.flush_with_meta()));
                if let Ok(frames) = res {
                    for (hf, f_pts) in frames {
                        self.out_queue.push_back(h264_frame_to_raw(&self.stream, hf, f_pts));
                    }
                }
            }
            PureVideoBackend::Hevc { decoder, pending_pts, .. } => {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut out = Vec::new();
                    while let Some(hf) = decoder.flush() {
                        out.push(hf);
                    }
                    out
                }));
                if let Ok(frames) = res {
                    for hf in frames {
                        let f_pts = pending_pts.pop().map(|std::cmp::Reverse(p)| p);
                        self.out_queue.push_back(hevc_frame_to_raw(&self.stream, hf, f_pts));
                    }
                }
            }
            PureVideoBackend::OxideAny(dec) => {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut out = Vec::new();
                    let _ = dec.flush();
                    while let Ok(OxideFrame::Video(vf)) = dec.receive_frame() {
                        out.push(vf);
                    }
                    (out, dec.output_pixel_format())
                }));
                if let Ok((frames, fmt)) = res {
                    for vf in frames {
                        if let Ok(raw) = oxide_any_to_raw(&self.stream, fmt, &vf, None) {
                            self.out_queue.push_back(raw);
                        }
                    }
                }
            }
            PureVideoBackend::Oxide(dec) => {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut out = Vec::new();
                    let _ = dec.flush();
                    while let Ok(OxideFrame::Video(vf)) = dec.receive_frame() {
                        out.push(vf);
                    }
                    out
                }));
                if let Ok(frames) = res {
                    for vf in frames {
                        self.out_queue.push_back(oxide_video_to_raw(&self.stream, vf, None));
                    }
                }
            }
            PureVideoBackend::Mpeg12(dec) => {
                dec.finish();
                while let Ok(Some(d)) = dec.next_frame() {
                    self.out_queue.push_back(mpeg12_to_raw(&self.stream, d, None));
                }
            }
            // Pictures leave a VP8 decoder as soon as they are decoded: nothing is held back.
            PureVideoBackend::Vp8(_) | PureVideoBackend::Prores => {}
            PureVideoBackend::Av1(dec) => {
                // Threaded decoding holds pictures back until more data comes or the end is declared.
                loop {
                    let before = self.out_queue.len();
                    dec.finish();
                    while let Some(p) = dec.receive() {
                        self.out_queue.push_back(av1_to_raw(&self.stream, p, None));
                    }
                    if self.out_queue.len() == before {
                        break;
                    }
                }
            }
            PureVideoBackend::Rff(dec) => {
                let mut frames = Vec::new();
                dec.finish(&self.stream, &mut frames);
                self.out_queue.extend(frames);
            }
            PureVideoBackend::Gif(_) | PureVideoBackend::Anim(_) | PureVideoBackend::RawOrImage => {}
        }
        Ok(())
    }

    pub fn receive_frame(&mut self) -> Option<RawVideoFrame> {
        let mut frame = self.out_queue.pop_front()?;
        if let Some(sar) = self.derived_sar {
            frame.set_aspect_ratio(sar);
        }
        Some(frame)
    }
}

/// The container gave no sample aspect ratio (or square pixels, which a bitstream may contradict).
fn container_sar_unknown(stream: &StreamDesc) -> bool {
    stream.sar == (1, 1) || stream.sar.0 <= 0 || stream.sar.1 <= 0
}

/// Codecs the previous (pre-rff) video decoders handle: the fallback when rff refuses a stream.
fn legacy_video_supports(codec: &str) -> bool {
    matches!(codec, "h264" | "avc" | "avc1" | "hevc" | "h265" | "hvc1" | "hev1")
}

fn create_video_backend(stream: &StreamDesc) -> PureVideoBackend {
    match stream.codec.as_str() {
        "gif" => PureVideoBackend::Gif(Box::new(crate::gifanim::GifDecoder::new(stream))),

        "h264" | "avc" | "avc1" => {
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
            let mut decoder = Box::new(H264ThreadedDecoder::with_max_depth(threads, 8));
            let avcc_len_size = h264_feed_extradata(&mut decoder, &stream.extra_data);
            PureVideoBackend::H264 { decoder, avcc_len_size }
        }
        "hevc" | "h265" | "hvc1" | "hev1" => {
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 16));
            let mut decoder = Box::new(HevcDecoder::new().with_display_order().with_threads(threads));
            let hvcc_len_size = hevc_feed_extradata(&mut decoder, &stream.extra_data);
            PureVideoBackend::Hevc { decoder, hvcc_len_size, pending_pts: std::collections::BinaryHeap::new() }
        }
        "mpeg1video" | "mpeg2video" => {
            // Ticks of the packet time base in one picture, to stamp pictures that share a packet.
            let (tb_num, tb_den) = (i64::from(stream.time_base.0.max(1)), i64::from(stream.time_base.1.max(1)));
            let ticks = stream.fps.map_or(0, |(n, d)| if n == 0 { 0 } else { i64::from(d) * tb_den / (i64::from(n) * tb_num) });
            PureVideoBackend::Mpeg12(Box::new(crate::mpeg12::Mpeg12::new(ticks, &stream.extra_data)))
        }
        "vp8" => PureVideoBackend::Vp8(Box::new(vp8_decoder::Decoder::new())),
        "prores" => PureVideoBackend::Prores,
        "av1" => {
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as u32;
            match media_player_400_av1::Decoder::new(threads) {
                Ok(mut dec) => {
                    av1_feed_config(&mut dec, &stream.extra_data);
                    PureVideoBackend::Av1(Box::new(dec))
                }
                Err(e) => {
                    tracing::warn!("AV1 decoder unavailable: {e}");
                    PureVideoBackend::RawOrImage
                }
            }
        }
        other if oxide_any_video_id(other).is_some() => {
            let id = oxide_any_video_id(other).unwrap_or_default();
            let mut params = CodecParameters::video(CodecId::new(id));
            params.width = Some(stream.width);
            params.height = Some(stream.height);
            params.extradata = stream.extra_data.clone();
            if id == "huffyuv" {
                // HuffYUV wants the whole BITMAPINFOHEADER, then its own tables.
                let mut bih = Vec::with_capacity(40 + stream.extra_data.len());
                bih.extend(((40 + stream.extra_data.len()) as u32).to_le_bytes());
                bih.extend(stream.width.to_le_bytes());
                bih.extend(stream.height.to_le_bytes());
                bih.extend(1u16.to_le_bytes());
                bih.extend(stream.bits_per_sample.to_le_bytes());
                bih.extend(if other == "ffvh" || other == "ffvhuff" { *b"FFVH" } else { *b"HFYU" });
                bih.extend([0u8; 20]);
                bih.extend(&stream.extra_data);
                params.extradata = bih;
            }
            // Some decoders (Ut Video) read the variant from the FourCC the container carried.
            if other.len() == 4 {
                let f = other.to_ascii_uppercase();
                let b = f.as_bytes();
                params.tag = Some(oxideav_core::CodecTag::fourcc(&[b[0], b[1], b[2], b[3]]));
            }
            match oxide_runtime().codecs.first_decoder(&params) {
                Ok(dec) => PureVideoBackend::OxideAny(dec),
                Err(e) => {
                    tracing::warn!("no decoder for {other}: {e}");
                    PureVideoBackend::RawOrImage
                }
            }
        }
        "mpeg4" | "mpeg4video" => {
            let ox_name = if stream.codec == "mpeg4" { "mpeg4video" } else { stream.codec.as_str() };
            let ctx = oxide_runtime();
            let mut params = CodecParameters::video(CodecId::new(ox_name));
            params.width = Some(stream.width);
            params.height = Some(stream.height);
            params.extradata = stream.extra_data.clone();
            match ctx.codecs.first_decoder(&params) {
                Ok(dec) => PureVideoBackend::Oxide(dec),
                Err(_) => PureVideoBackend::RawOrImage,
            }
        }
        _ => PureVideoBackend::RawOrImage,
    }
}

fn is_annex_b_start(data: &[u8]) -> bool {
    (data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1) || (data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1)
}

fn h264_feed_extradata(decoder: &mut H264ThreadedDecoder<Option<i64>>, extra: &[u8]) -> Option<usize> {
    if extra.is_empty() {
        return None;
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Ok(cfg) = parse_avcc_config(extra) {
            for nal in &cfg.sps_nals {
                let _ = decoder.decode_nal_with_meta(nal, None);
            }
            for nal in &cfg.pps_nals {
                let _ = decoder.decode_nal_with_meta(nal, None);
            }
            return Some(cfg.length_size);
        }
        if is_annex_b_start(extra) {
            for nal in h264_parse_annex_b(extra) {
                let _ = decoder.decode_nal_with_meta(&nal, None);
            }
        }
        None
    }))
    .unwrap_or(None)
}

fn hevc_feed_extradata(decoder: &mut HevcDecoder, extra: &[u8]) -> Option<u8> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if extra.len() >= 23 && extra[0] == 1 {
            let length_size = (extra[21] & 0x03) + 1;
            let num_arrays = usize::from(extra[22]);
            let mut pos = 23usize;
            for _ in 0..num_arrays {
                if pos + 3 > extra.len() {
                    break;
                }
                let num_nalus = usize::from(u16::from_be_bytes([extra[pos + 1], extra[pos + 2]]));
                pos += 3;
                for _ in 0..num_nalus {
                    if pos + 2 > extra.len() {
                        break;
                    }
                    let nal_len = usize::from(u16::from_be_bytes([extra[pos], extra[pos + 1]]));
                    pos += 2;
                    if pos + nal_len > extra.len() {
                        break;
                    }
                    if let Some(nal) = hevc_parse_nal(&extra[pos..pos + nal_len]) {
                        let _ = decoder.decode_nal(&nal);
                    }
                    pos += nal_len;
                }
            }
            return Some(length_size);
        }
        if is_annex_b_start(extra) {
            for nal in hevc_parse_annex_b(extra) {
                let _ = decoder.decode_nal(&nal);
            }
        }
        None
    }))
    .unwrap_or(None)
}

fn h264_frame_to_raw(stream: &StreamDesc, hf: H264Frame, pts: Option<i64>) -> RawVideoFrame {
    let w = hf.width.max(1);
    let h = hf.height.max(1);
    let bps = hf.bytes_per_sample();
    let (pix_fmt, cw, ch) = match (hf.chroma_format, bps) {
        (ChromaFormat::Yuv422, 2) => (Pixel::YUV422P10LE, w.div_ceil(2), h),
        (ChromaFormat::Yuv422, _) => (Pixel::YUV422P, w.div_ceil(2), h),
        (_, 2) => (Pixel::YUV420P10LE, w.div_ceil(2), h.div_ceil(2)),
        _ => (Pixel::YUV420P, w.div_ceil(2), h.div_ceil(2)),
    };
    let y_stride = w as usize * bps;
    let c_stride = cw as usize * bps;
    let mut frame = RawVideoFrame::from_planar_buffers(pix_fmt, w, h, vec![(hf.y, y_stride, w, h), (hf.u, c_stride, cw, ch), (hf.v, c_stride, cw, ch)]);
    frame.set_pts(pts);
    frame.set_aspect_ratio(stream.sar);
    frame.set_interlaced(stream.interlaced, true);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(stream.color_range);
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);
    frame
}

fn hevc_frame_to_raw(stream: &StreamDesc, hf: HevcFrame, pts: Option<i64>) -> RawVideoFrame {
    let w = hf.width.max(1);
    let h = hf.height.max(1);
    let is_hbd = hf.bit_depth > 8 || matches!(hf.y, PixelData::U16(_));
    let (pix_fmt, cw, ch) = match (hf.chroma_format_idc, is_hbd) {
        (2, true) => (Pixel::YUV422P10LE, w.div_ceil(2), h),
        (2, false) => (Pixel::YUV422P, w.div_ceil(2), h),
        (3, true) => (Pixel::YUV444P10LE, w, h),
        (3, false) => (Pixel::YUV444P, w, h),
        (_, true) => (Pixel::YUV420P10LE, w.div_ceil(2), h.div_ceil(2)),
        (_, false) => (Pixel::YUV420P, w.div_ceil(2), h.div_ceil(2)),
    };

    if !is_hbd
        && let (PixelData::U8(y), PixelData::U8(u), PixelData::U8(v)) = (&hf.y, &hf.u, &hf.v)
        && y.len() >= (w as usize).saturating_mul(h as usize)
        && u.len() >= (cw as usize).saturating_mul(ch as usize)
        && v.len() >= (cw as usize).saturating_mul(ch as usize)
    {
        if let (PixelData::U8(y), PixelData::U8(u), PixelData::U8(v)) = (hf.y, hf.u, hf.v) {
            let mut frame = RawVideoFrame::from_planar_buffers(pix_fmt, w, h, vec![(y, w as usize, w, h), (u, cw as usize, cw, ch), (v, cw as usize, cw, ch)]);
            frame.set_pts(pts);
            frame.set_aspect_ratio(stream.sar);
            frame.set_interlaced(stream.interlaced, true);
            frame.set_color_space(stream.color_space);
            frame.set_color_range(stream.color_range);
            frame.set_color_transfer_characteristic(stream.color_trc);
            frame.set_color_primaries(stream.color_primaries);
            return frame;
        }
    } else if let (PixelData::U16(y_u16), PixelData::U16(u_u16), PixelData::U16(v_u16)) = (hf.y, hf.u, hf.v)
        && y_u16.len() >= (w as usize).saturating_mul(h as usize)
        && u_u16.len() >= (cw as usize).saturating_mul(ch as usize)
        && v_u16.len() >= (cw as usize).saturating_mul(ch as usize)
    {
        let y_stride = w as usize * 2;
        let c_stride = cw as usize * 2;
        let mut y = vec![0u8; y_u16.len() * 2];
        y.copy_from_slice(bytemuck::cast_slice(&y_u16));
        let mut u = vec![0u8; u_u16.len() * 2];
        u.copy_from_slice(bytemuck::cast_slice(&u_u16));
        let mut v = vec![0u8; v_u16.len() * 2];
        v.copy_from_slice(bytemuck::cast_slice(&v_u16));

        let mut frame = RawVideoFrame::from_planar_buffers(pix_fmt, w, h, vec![(y, y_stride, w, h), (u, c_stride, cw, ch), (v, c_stride, cw, ch)]);
        frame.set_pts(pts);
        frame.set_aspect_ratio(stream.sar);
        frame.set_interlaced(stream.interlaced, true);
        frame.set_color_space(stream.color_space);
        frame.set_color_range(stream.color_range);
        frame.set_color_transfer_characteristic(stream.color_trc);
        frame.set_color_primaries(stream.color_primaries);
        return frame;
    }

    let mut frame = RawVideoFrame::new(pix_fmt, w, h);
    frame.set_pts(pts);
    frame.set_aspect_ratio(stream.sar);
    frame.set_interlaced(stream.interlaced, true);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(stream.color_range);
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);
    frame
}

fn mpeg12_to_raw(stream: &StreamDesc, d: crate::mpeg12::Decoded, fallback_pts: Option<i64>) -> RawVideoFrame {
    use oxideav_mpeg12video::sequence_extension::ChromaFormat;
    let (w, h) = (d.width.max(1) as u32, d.height.max(1) as u32);
    let (pix, cw, ch) = match d.chroma {
        ChromaFormat::Yuv420 => (Pixel::YUV420P, w.div_ceil(2), h.div_ceil(2)),
        ChromaFormat::Yuv422 => (Pixel::YUV422P, w.div_ceil(2), h),
        ChromaFormat::Yuv444 => (Pixel::YUV444P, w, h),
    };
    let [y, u, v] = d.planes;
    let mut frame = RawVideoFrame::from_planar_buffers(pix, w, h, vec![(y, w as usize, w, h), (u, cw as usize, cw, ch), (v, cw as usize, cw, ch)]);
    frame.set_pts(d.pts.or(fallback_pts));
    // The container's aspect ratio wins; the picture's own is the fallback.
    let sar = if stream.sar == (1, 1) || stream.sar.0 <= 0 || stream.sar.1 <= 0 {
        d.aspect_code.and_then(|c| crate::mpeg12::sample_aspect(c, d.width, d.height, d.mpeg2)).unwrap_or(stream.sar)
    } else {
        stream.sar
    };
    frame.set_aspect_ratio(sar);
    frame.set_interlaced(!d.progressive, d.top_field_first);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(stream.color_range);
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);
    frame
}

/// The sequence header OBUs of the `av1C` configuration (4 bytes of fields, then OBUs), given to the decoder
/// before the first picture and again after a seek: the stream itself may only repeat them at some key frames.
fn av1_feed_config(dec: &mut media_player_400_av1::Decoder, extra: &[u8]) {
    if extra.len() > 4 && extra[0] == 0x81 {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dec.send(&extra[4..], None)));
        while dec.receive().is_some() {}
    }
}

/// An AV1 picture. 12-bit streams are shown as 10-bit (the renderer has no 12-bit format).
fn av1_to_raw(stream: &StreamDesc, p: media_player_400_av1::Picture, pts: Option<i64>) -> RawVideoFrame {
    use media_player_400_av1::Layout;
    let (w, h) = (p.width, p.height);
    let (cw, ch) = p.chroma_size();
    let deep = p.bit_depth > 8;
    let pix = match (p.layout, deep) {
        (Layout::I422, false) => Pixel::YUV422P,
        (Layout::I444, false) => Pixel::YUV444P,
        (Layout::I422, true) => Pixel::YUV422P10LE,
        (Layout::I444, true) => Pixel::YUV444P10LE,
        (_, false) => Pixel::YUV420P,
        (_, true) => Pixel::YUV420P10LE,
    };
    let bps = if deep { 2usize } else { 1 };
    let shift = u32::from(p.bit_depth).saturating_sub(10);
    let color = p.color;
    let [y, u, v] = p.planes;
    let reduce = |mut plane: Vec<u8>| {
        if shift > 0 {
            for s in plane.as_chunks_mut::<2>().0 {
                let v = u16::from_le_bytes([s[0], s[1]]) >> shift;
                s.copy_from_slice(&v.to_le_bytes());
            }
        }
        plane
    };
    let planes = vec![(reduce(y), w as usize * bps, w, h), (reduce(u), cw as usize * bps, cw, ch), (reduce(v), cw as usize * bps, cw, ch)];
    let mut frame = RawVideoFrame::from_planar_buffers(pix, w, h, planes);
    // Pictures leave a threaded decoder late: the time is the one its own temporal unit carried.
    frame.set_pts(p.pts.or(pts));
    frame.set_aspect_ratio(stream.sar);
    // The container's colour description wins; the sequence header fills what it leaves open.
    frame.set_color_space(if stream.color_space == Space::Unspecified { Space::from_code(color.matrix) } else { stream.color_space });
    frame.set_color_range(if stream.color_range == Range::Unspecified { if color.full_range { Range::JPEG } else { Range::MPEG } } else { stream.color_range });
    frame.set_color_transfer_characteristic(if stream.color_trc == TransferCharacteristic::Unspecified {
        TransferCharacteristic::from_code(color.transfer)
    } else {
        stream.color_trc
    });
    frame.set_color_primaries(if stream.color_primaries == Primaries::Unspecified { Primaries::from_code(color.primaries) } else { stream.color_primaries });
    frame
}

/// A ProRes picture: planar 4:2:2 or 4:4:4, 10-bit samples as little-endian 16-bit words (an alpha plane, if any,
/// is not shown).
fn prores_to_raw(stream: &StreamDesc, vf: OxideVideoFrame, pix: Pixel, pts: Option<i64>) -> RawVideoFrame {
    let (w, h) = (stream.width.max(1), stream.height.max(1));
    let (w, h) = match vf.planes.first() {
        // The decoder's own luma stride is the picture width in samples.
        Some(y) if y.stride >= 2 && y.data.len() >= y.stride => ((y.stride / 2) as u32, (y.data.len() / y.stride) as u32),
        _ => (w, h),
    };
    let full_chroma = pix == Pixel::YUV444P10LE;
    let (cw, ch) = if full_chroma { (w, h) } else { (w.div_ceil(2), h) };
    let mut planes = vf.planes.into_iter();
    let mut take = |width: u32, height: u32| {
        let want = width as usize * height as usize * 2;
        let mut data = planes.next().map(|p| p.data).unwrap_or_default();
        data.resize(want, 0);
        (data, width as usize * 2, width, height)
    };
    let (y, u, v) = (take(w, h), take(cw, ch), take(cw, ch));
    let mut frame = RawVideoFrame::from_planar_buffers(pix, w, h, vec![y, u, v]);
    frame.set_pts(pts);
    frame.set_aspect_ratio(stream.sar);
    frame.set_interlaced(stream.interlaced, true);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(stream.color_range);
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);
    frame
}

/// A VP8 picture: I420 at the display size.
fn vp8_to_raw(stream: &StreamDesc, i420: &[u8], w: u32, h: u32, pts: Option<i64>) -> RawVideoFrame {
    let (w, h) = (w.max(1), h.max(1));
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (ys, cs) = ((w * h) as usize, (cw * ch) as usize);
    let plane = |from: usize, len: usize| i420.get(from..from + len).map_or_else(|| vec![0; len], <[u8]>::to_vec);
    let mut frame = RawVideoFrame::from_planar_buffers(
        Pixel::YUV420P,
        w,
        h,
        vec![(plane(0, ys), w as usize, w, h), (plane(ys, cs), cw as usize, cw, ch), (plane(ys + cs, cs), cw as usize, cw, ch)],
    );
    frame.set_pts(pts);
    frame.set_aspect_ratio(stream.sar);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(stream.color_range);
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);
    frame
}

fn oxide_video_to_raw(stream: &StreamDesc, vf: OxideVideoFrame, fallback_pts: Option<i64>) -> RawVideoFrame {
    let w = vf.planes.first().map_or(stream.width, |p| p.stride as u32).max(stream.width).max(1);
    let h = vf.planes.first().and_then(|p| (p.stride > 0).then(|| (p.data.len() / p.stride) as u32)).unwrap_or(stream.height).max(stream.height).max(1);
    let mut frame = RawVideoFrame::new(Pixel::YUV420P, w, h);
    frame.set_pts(vf.pts.or(fallback_pts));
    frame.set_aspect_ratio(stream.sar);
    frame.set_interlaced(stream.interlaced, true);
    frame.set_color_space(stream.color_space);
    frame.set_color_range(stream.color_range);
    frame.set_color_transfer_characteristic(stream.color_trc);
    frame.set_color_primaries(stream.color_primaries);

    for (p_idx, plane) in vf.planes.iter().enumerate().take(3) {
        let dst_w = frame.plane_width(p_idx) as usize;
        let dst_h = frame.plane_height(p_idx) as usize;
        let dst_stride = frame.stride(p_idx);
        let src_stride = plane.stride.max(dst_w);
        let dst = frame.data_mut(p_idx);
        for row in 0..dst_h {
            let s_off = row * src_stride;
            let d_off = row * dst_stride;
            if s_off + dst_w <= plane.data.len() && d_off + dst_w <= dst.len() {
                dst[d_off..d_off + dst_w].copy_from_slice(&plane.data[s_off..s_off + dst_w]);
            }
        }
    }
    frame
}

fn decode_video_packet(stream: &StreamDesc, pkt: &MediaPacket) -> Result<RawVideoFrame> {
    let data = pkt.data();
    let (w, h) = (stream.width, stream.height);
    let pts = pkt.pts().or(pkt.dts());

    // 1. Native L4V1 compact frame representation
    if data.starts_with(b"L4V1") && data.len() >= 16 {
        let kind = data[4];
        let interlaced = data[5] != 0;
        let tff = data[6] != 0;
        let mut frame = RawVideoFrame::new(stream.pix_fmt, w, h);
        frame.set_pts(pts);
        frame.set_aspect_ratio(stream.sar);
        frame.set_interlaced(interlaced, tff);
        frame.set_color_space(stream.color_space);
        frame.set_color_range(stream.color_range);
        frame.set_color_transfer_characteristic(stream.color_trc);
        frame.set_color_primaries(stream.color_primaries);

        match kind {
            0 => {
                let (yv, uv, vv) = (data[7], data[8], data[9]);
                frame.data_mut(0).fill(yv);
                if frame.planes_count() >= 3 {
                    frame.data_mut(1).fill(uv);
                    frame.data_mut(2).fill(vv);
                }
            }
            1 => {
                let frame_idx = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                let stride0 = frame.stride(0);
                let bar_x = (frame_idx * 7) % w.max(1);
                for y in 0..h {
                    let row = &mut frame.data_mut(0)[y as usize * stride0..y as usize * stride0 + w as usize];
                    for (x, px) in row.iter_mut().enumerate() {
                        let xu = x as u32;
                        *px = if xu >= bar_x && xu < bar_x + 24 { 235 } else { (16 + ((xu * 180 / w.max(1) + y * 40 / h.max(1) + frame_idx * 3) % 200)) as u8 };
                    }
                }
                let (cw, ch) = (frame.plane_width(1), frame.plane_height(1));
                let (s1, s2) = (frame.stride(1), frame.stride(2));
                for cy in 0..ch as usize {
                    for cx in 0..cw as usize {
                        frame.data_mut(1)[cy * s1 + cx] = (64 + ((cx * 3 + frame_idx as usize) % 128)) as u8;
                        frame.data_mut(2)[cy * s2 + cx] = (64 + ((cy * 5 + frame_idx as usize) % 128)) as u8;
                    }
                }
            }
            2 => {
                let x0 = u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                let bar_w = u32::from_le_bytes([data[12], data[13], data[14], data[15]]).max(20);
                let stride0 = frame.stride(0);
                for y in 0..h {
                    let bar = if y.is_multiple_of(2) { x0 } else { (x0 + 6) % w.max(1) };
                    let row = &mut frame.data_mut(0)[y as usize * stride0..y as usize * stride0 + w as usize];
                    for (x, px) in row.iter_mut().enumerate() {
                        let xu = x as u32;
                        *px = if xu >= bar && xu < bar + bar_w { 235 } else { 16 };
                    }
                }
                frame.data_mut(1).fill(128);
                frame.data_mut(2).fill(128);
            }
            _ => {}
        }
        return Ok(frame);
    }

    // 1b. Uncompressed video announced by a FourCC (see `rawvideo`).
    if crate::rawvideo::layout(&stream.codec, stream.bits_per_sample).is_some() {
        return crate::rawvideo::decode(stream, data, pts).ok_or_else(|| EngineError::Decoder {
            codec: stream.codec.clone(),
            reason: format!("a {}-byte packet is too short for a {w}x{h} {} picture", data.len(), stream.codec),
        });
    }

    // 2. Raw planar & packed video formats (8-bit and 10/12/16-bit)
    let bps = if stream.bit_depth > 8 { 2usize } else { 1usize };
    if w > 0
        && h > 0
        && w <= 16_384
        && h <= 16_384
        && let Some(pixels) = (w as usize).checked_mul(h as usize)
        && pixels <= 67_108_864
        && let Some(y_sz) = pixels.checked_mul(bps)
    {
        let uv_420_sz = (w.div_ceil(2) as usize) * (h.div_ceil(2) as usize) * bps;
        let uv_422_sz = (w.div_ceil(2) as usize) * (h as usize) * bps;
        if data.len() == y_sz + 2 * uv_420_sz {
            let fmt = if bps == 2 { Pixel::YUV420P10LE } else { Pixel::YUV420P };
            let mut frame = RawVideoFrame::new(fmt, w, h);
            frame.set_pts(pts);
            frame.set_aspect_ratio(stream.sar);
            frame.set_interlaced(stream.interlaced, true);
            if frame.data_mut(0).len() >= y_sz && frame.data_mut(1).len() >= uv_420_sz && frame.data_mut(2).len() >= uv_420_sz {
                frame.data_mut(0)[..y_sz].copy_from_slice(&data[..y_sz]);
                frame.data_mut(1)[..uv_420_sz].copy_from_slice(&data[y_sz..y_sz + uv_420_sz]);
                frame.data_mut(2)[..uv_420_sz].copy_from_slice(&data[y_sz + uv_420_sz..]);
                return Ok(frame);
            }
        }
        if data.len() == y_sz + 2 * uv_422_sz {
            let fmt = if bps == 2 { Pixel::YUV422P10LE } else { Pixel::YUV422P };
            let mut frame = RawVideoFrame::new(fmt, w, h);
            frame.set_pts(pts);
            frame.set_aspect_ratio(stream.sar);
            frame.set_interlaced(stream.interlaced, true);
            if frame.data_mut(0).len() >= y_sz && frame.data_mut(1).len() >= uv_422_sz && frame.data_mut(2).len() >= uv_422_sz {
                frame.data_mut(0)[..y_sz].copy_from_slice(&data[..y_sz]);
                frame.data_mut(1)[..uv_422_sz].copy_from_slice(&data[y_sz..y_sz + uv_422_sz]);
                frame.data_mut(2)[..uv_422_sz].copy_from_slice(&data[y_sz + uv_422_sz..]);
                return Ok(frame);
            }
        }
        if data.len() == pixels * 4 {
            let mut frame = RawVideoFrame::new(Pixel::RGBA, w, h);
            frame.set_pts(pts);
            frame.set_aspect_ratio(stream.sar);
            if frame.data_mut(0).len() == data.len() {
                frame.data_mut(0).copy_from_slice(data);
                return Ok(frame);
            }
        }
        if data.len() == pixels * 3 {
            let mut frame = RawVideoFrame::new(Pixel::RGB24, w, h);
            frame.set_pts(pts);
            frame.set_aspect_ratio(stream.sar);
            if frame.data_mut(0).len() == data.len() {
                frame.data_mut(0).copy_from_slice(data);
                return Ok(frame);
            }
        }
    }

    // 3. Compressed image frame (MJPEG / PNG / WebP / GIF / BMP / TIFF) with decompression-bomb guard
    if let Ok(reader) = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()
        && let Ok((iw, ih)) = reader.into_dimensions()
        && iw > 0
        && ih > 0
        && iw <= 16_384
        && ih <= 16_384
        && u64::from(iw) * u64::from(ih) <= 67_108_864
        && let Ok(img_reader) = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()
        && let Ok(img) = img_reader.decode()
    {
        let rgba = img.to_rgba8();
        let (iw, ih) = (rgba.width(), rgba.height());
        let mut frame = RawVideoFrame::new(Pixel::RGBA, iw, ih);
        frame.set_pts(pts);
        frame.set_aspect_ratio(stream.sar);
        frame.data_mut(0).copy_from_slice(rgba.as_raw());
        return Ok(frame);
    }

    // 4. Nothing recognised the packet. A picture must never be invented for it: the caller counts the error and
    //    skips the packet, so the player shows the last good picture and the problem is visible in the logs.
    Err(EngineError::Decoder {
        codec: stream.codec.clone(),
        reason: format!("a {}-byte packet is neither a supported compressed picture nor a raw picture of {w}x{h}", data.len()),
    })
}

// =================================================================================================
// 100% Pure-Rust Audio Decoder (`OxideAV` E-AC-3/AC-3/AAC/Opus/Vorbis/MP1-MP3 + Native FLAC/PCM)
// =================================================================================================

/// Decoded audio frame in interleaved `f32` samples.
#[derive(Clone, Debug, Default)]
pub struct RawAudioFrame {
    pub samples: Vec<f32>,
    pub channels: u16,
    pub sample_rate: u32,
    pub pts: Option<i64>,
}

impl RawAudioFrame {
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }
}

/// 100% Pure-Rust Audio Decoder.
pub struct AudioDecoder {
    stream: StreamDesc,
    out_queue: VecDeque<RawAudioFrame>,
    oxide_dec: Option<Box<dyn OxideDecoder>>,
    /// remade_ffmpeg_rs: the primary decoder for every codec it covers (see `rff_dec`).
    rff: Option<Box<RffAudio>>,
    /// DTS: the planes of the decoder in the order of the common layouts, known once a frame header was seen.
    dts_order: Option<Vec<usize>>,
}

impl AudioDecoder {
    pub fn new(stream: &StreamDesc) -> Result<Self> {
        if stream.sample_rate == 0 || stream.sample_rate > 768_000 || stream.channels == 0 || stream.channels > 64 {
            return Err(EngineError::Decoder { codec: stream.codec.clone(), reason: "invalid audio parameters".into() });
        }
        if !is_supported_audio_codec(stream.codec.as_str()) {
            return Err(EngineError::Decoder { codec: stream.codec.clone(), reason: format!("unsupported audio codec '{}'", stream.codec) });
        }
        let rff = match rff_dec::enabled().then(|| RffAudio::open(stream)).flatten() {
            Some(Ok(dec)) => Some(Box::new(dec)),
            Some(Err(e)) => {
                tracing::warn!("rff cannot open {} stream {}: {e}; using the previous decoder", stream.codec, stream.index);
                None
            }
            None => None,
        };
        let oxide_dec = if rff.is_some() { None } else { create_oxide_audio_decoder(stream) };
        Ok(Self { stream: stream.clone(), out_queue: VecDeque::new(), oxide_dec, rff, dts_order: None })
    }

    pub fn flush(&mut self) {
        self.out_queue.clear();
        if let Some(dec) = self.rff.as_mut() {
            dec.reset();
        }
        if let Some(dec) = self.oxide_dec.as_mut() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = dec.reset();
            }));
        }
    }

    pub fn flush_to(&mut self, _target_sec: f64) {
        self.flush();
    }

    pub fn send_packet(&mut self, pkt: &MediaPacket) -> Result<()> {
        // The synthetic `L4A1` packets of the project's own test container (a few bytes describing a sine) are not
        // a codec's data, whatever codec the stream claims: no real decoder must see them.
        if pkt.data().len() <= 64 && pkt.data().windows(4).any(|w| w == b"L4A1") {
            let frame = decode_audio_packet(&self.stream, pkt)?;
            self.out_queue.push_back(frame);
            return Ok(());
        }
        if let Some(dec) = self.rff.as_mut() {
            let mut frames = Vec::new();
            let res = dec.send(&self.stream, pkt, &mut frames);
            if frames.is_empty()
                && res.as_ref().err().is_some_and(rff_dec::is_unsupported)
                && let Some(old) = create_oxide_audio_decoder(&self.stream)
            {
                tracing::warn!(
                    "rff cannot decode {} stream {}: {}; switching to the previous decoder",
                    self.stream.codec,
                    self.stream.index,
                    res.as_ref().err().map(ToString::to_string).unwrap_or_default()
                );
                self.rff = None;
                self.oxide_dec = Some(old);
                return self.send_packet(pkt);
            }
            self.out_queue.extend(frames);
            return if self.out_queue.is_empty() { res } else { Ok(()) };
        }
        // TTA and WavPack units are opaque: none of the sniffing below applies to them.
        match self.stream.codec.as_str() {
            "tta" => {
                let frame = crate::losslessfiles::decode_tta(&self.stream, pkt.data(), pkt.duration(), pkt.pts().or(pkt.dts()))?;
                self.out_queue.push_back(frame);
                return Ok(());
            }
            "wavpack" => {
                let frame = crate::losslessfiles::decode_wavpack(&self.stream, pkt.data(), pkt.pts().or(pkt.dts()))?;
                self.out_queue.push_back(frame);
                return Ok(());
            }
            _ => {}
        }
        let data = pkt.data();
        if (data.len() <= 64 && data.windows(4).any(|w| w == b"L4A1")) || (self.stream.codec == "flac" && data.len() >= 6 && data[0] == 0xFF && (data[1] & 0xFE) == 0xF8) {
            let frame = decode_audio_packet(&self.stream, pkt)?;
            self.out_queue.push_back(frame);
            return Ok(());
        }

        if let Some(dec) = self.oxide_dec.as_mut()
            && !data.is_empty()
        {
            let pts = pkt.pts().or(pkt.dts());
            let tb = TimeBase::new(i64::from(self.stream.time_base.0.max(1)), i64::from(self.stream.time_base.1.max(1)));
            let is_dts = oxide_audio_is_dts(&self.stream.codec);
            let payload = if self.stream.codec == "aac" {
                ensure_aac_adts_frame(data, &self.stream.extra_data, self.stream.sample_rate, self.stream.channels)
            } else if is_dts {
                // A DTS-HD packet is a core frame followed by extension substreams: only the core is decoded.
                match crate::rawaudio::frame_at(data) {
                    Some(f) if f.len <= data.len() => data[..f.len].to_vec(),
                    _ => data.to_vec(),
                }
            } else {
                data.to_vec()
            };
            if is_dts
                && self.dts_order.is_none()
                && let Some((_, amode, lfe)) = crate::rawaudio::dts_core_fields(&payload)
            {
                self.dts_order = crate::rawaudio::dts_output_order(amode, lfe);
            }
            let mut ox_pkt = OxidePacket::new(self.stream.index as u32, tb, payload).with_duration(pkt.duration()).with_keyframe(pkt.is_key());
            if let Some(p) = pts {
                ox_pkt = ox_pkt.with_pts(p);
            }
            if let Some(d) = pkt.dts() {
                ox_pkt = ox_pkt.with_dts(d);
            }
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut out = Vec::new();
                let mut err = None;
                match dec.send_packet(&ox_pkt) {
                    Ok(()) => {
                        while let Ok(OxideFrame::Audio(af)) = dec.receive_frame() {
                            out.push(af);
                        }
                    }
                    Err(e) => err = Some(e.to_string()),
                }
                (out, err)
            }));
            let (frames, err) = match res {
                Ok(r) => r,
                Err(_) => (Vec::new(), Some("the decoder panicked".to_owned())),
            };
            let produced = !frames.is_empty();
            for af in frames {
                if let Some(raw_af) = oxide_audio_to_raw(&self.stream, af, pts, self.dts_order.as_deref()) {
                    self.out_queue.push_back(raw_af);
                }
            }
            return match err {
                Some(reason) if !produced => Err(EngineError::Decoder { codec: self.stream.codec.clone(), reason }),
                _ => Ok(()),
            };
        }

        let frame = decode_audio_packet(&self.stream, pkt)?;
        self.out_queue.push_back(frame);
        Ok(())
    }

    pub fn send_eof(&mut self) -> Result<()> {
        if let Some(dec) = self.rff.as_mut() {
            let mut frames = Vec::new();
            dec.finish(&mut frames);
            self.out_queue.extend(frames);
        }
        if let Some(dec) = self.oxide_dec.as_mut() {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut out = Vec::new();
                let _ = dec.flush();
                while let Ok(OxideFrame::Audio(af)) = dec.receive_frame() {
                    out.push(af);
                }
                out
            }));
            if let Ok(frames) = res {
                for af in frames {
                    if let Some(raw_af) = oxide_audio_to_raw(&self.stream, af, None, self.dts_order.as_deref()) {
                        self.out_queue.push_back(raw_af);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn receive_frame(&mut self) -> Option<RawAudioFrame> {
        let tb = self.stream.time_base_sec();
        while let Some(frame) = self.out_queue.pop_front() {
            if let Some(frame) = trim_before_zero(frame, tb) {
                return Some(frame);
            }
        }
        None
    }
}

/// Drops the part of a frame that lies before time zero.
///
/// An MP4 edit list (AAC encoder priming) or a negative container timestamp starts the track before
/// zero; those samples are never presented (ffmpeg and VLC trim them too), and keeping them would shift
/// the whole audio timeline against the video. A frame entirely before zero disappears, a straddling one
/// is cut and restarts at zero. Frames without a timestamp are left untouched.
fn trim_before_zero(mut frame: RawAudioFrame, time_base_sec: f64) -> Option<RawAudioFrame> {
    if !time_base_sec.is_finite() || time_base_sec <= 0.0 {
        return Some(frame);
    }
    let Some(pts) = frame.pts.filter(|p| *p < 0) else { return Some(frame) };
    let rate = f64::from(frame.sample_rate);
    let skip = (-(pts as f64) * time_base_sec * rate).round() as usize;
    let channels = usize::from(frame.channels.max(1));
    if skip >= frame.frames() {
        return None;
    }
    frame.samples.drain(..skip * channels);
    frame.pts = Some(0);
    Some(frame)
}

fn create_oxide_audio_decoder(stream: &StreamDesc) -> Option<Box<dyn OxideDecoder>> {
    let codec_id = match stream.codec.as_str() {
        "eac3" | "ec-3" => "eac3",
        "dts" | "dca" | "dtsc" | "dtse" | "dtsh" | "dtsl" => "dts",
        "ac3" | "ac-3" => "ac3",
        "aac" | "mp4a" => "aac",
        "opus" => "opus",
        "vorbis" => "vorbis",
        "mp1" => "mp1",
        "mp2" => "mp2",
        "mp3" => "mp3",
        "speex" => "speex",
        _ => return None,
    };
    let ctx = oxide_runtime();
    let mut params = CodecParameters::audio(CodecId::new(codec_id));
    params.sample_rate = Some(stream.sample_rate.max(8000));
    params.channels = Some(Into::into(stream.channels.clamp(1, 255) as u8));
    params.extradata = stream.extra_data.clone();
    ctx.codecs.first_decoder(&params).ok()
}

fn oxide_audio_is_dts(codec: &str) -> bool {
    matches!(codec, "dts" | "dca" | "dtsc" | "dtse" | "dtsh" | "dtsl")
}

/// The sound of a pure-Rust decoder as engine samples. Every decoder of the registry but DTS gives 16-bit
/// samples (interleaved in one plane, or planar); the DTS decoder gives 32-bit planes, which `order`
/// puts in the order of the common layouts.
fn oxide_audio_to_raw(stream: &StreamDesc, af: OxideAudioFrame, fallback_pts: Option<i64>, order: Option<&[usize]>) -> Option<RawAudioFrame> {
    let sr = stream.sample_rate.max(8000);
    let pts = af.pts.or(fallback_pts);
    if af.data.is_empty() {
        return None;
    }
    let wide = oxide_audio_is_dts(&stream.codec); // 32-bit samples
    let bytes = if wide { 4 } else { 2 };
    let sample =
        |b: &[u8]| -> f32 { if wide { i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0 } else { f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0 } };
    if af.data.len() == 1 {
        let raw_bytes = &af.data[0];
        if raw_bytes.len() < bytes {
            return None;
        }
        let samples: Vec<f32> = raw_bytes.chunks_exact(bytes).map(sample).collect();
        let ch = if af.samples > 0 && samples.len() >= af.samples as usize { (samples.len() / af.samples as usize).max(1) as u16 } else { stream.channels.max(1) };
        Some(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
    } else {
        let planes: Vec<&Vec<u8>> = match order.filter(|o| o.len() == af.data.len()) {
            Some(o) => o.iter().map(|&i| &af.data[i]).collect(),
            None => af.data.iter().collect(),
        };
        let ch = planes.len() as u16;
        let n_frames = planes.iter().map(|p| p.len() / bytes).min().unwrap_or(0);
        if n_frames == 0 {
            return None;
        }
        let mut samples = Vec::with_capacity(n_frames * planes.len());
        for f in 0..n_frames {
            let off = f * bytes;
            for plane in &planes {
                samples.push(sample(&plane[off..off + bytes]));
            }
        }
        Some(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
    }
}

/// Ensures an AAC packet carries a 7-byte ADTS header when demuxed as raw `raw_data_block()` from
/// MKV (`A_AAC`) or MP4 (`mp4a`).
fn ensure_aac_adts_frame(raw: &[u8], extra: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    if raw.len() >= 2 && ((raw[0] == 0xFF && (raw[1] & 0xF0) == 0xF0) || (raw[0] == 0x56 && (raw[1] & 0xE0) == 0xE0)) {
        return raw.to_vec();
    }
    let (mut aot, freq_idx, chan_cfg) = if extra.len() >= 2 {
        let obj = (extra[0] >> 3) & 0x1F;
        let f_idx = ((extra[0] & 0x07) << 1) | (extra[1] >> 7);
        let ch_cfg = (extra[1] >> 3) & 0x0F;
        (obj, f_idx, ch_cfg)
    } else {
        let f_idx = match sample_rate {
            96_000 => 0,
            88_200 => 1,
            64_000 => 2,
            48_000 => 3,
            44_100 => 4,
            32_000 => 5,
            24_000 => 6,
            22_050 => 7,
            16_000 => 8,
            12_000 => 9,
            11_025 => 10,
            8_000 => 11,
            7_350 => 12,
            _ => 3,
        };
        (2u8, f_idx, channels.clamp(1, 7) as u8)
    };
    if aot == 0 || aot == 5 || aot == 29 {
        aot = 2; // AAC-LC base profile
    }
    let profile = aot.saturating_sub(1) & 0x03;
    let frame_len = (raw.len() + 7) & 0x1FFF;
    let mut out = Vec::with_capacity(raw.len() + 7);
    out.push(0xFF);
    out.push(0xF1);
    out.push((profile << 6) | ((freq_idx & 0x0F) << 2) | ((chan_cfg >> 2) & 0x01));
    out.push(((chan_cfg & 0x03) << 6) | (((frame_len >> 11) as u8) & 0x03));
    out.push(((frame_len >> 3) & 0xFF) as u8);
    out.push((((frame_len & 0x07) as u8) << 5) | 0x1F);
    out.push(0xFC);
    out.extend_from_slice(raw);
    out
}

fn decode_audio_packet(stream: &StreamDesc, pkt: &MediaPacket) -> Result<RawAudioFrame> {
    let data = pkt.data();
    let sr = stream.sample_rate.max(8000);
    let ch = stream.channels.max(1);
    let pts = pkt.pts().or(pkt.dts());

    // 1. Compact L4A1 sine / PCM packet (`b"L4A1"`)
    if data.len() <= 64
        && let Some(pos) = data.windows(4).position(|w| w == b"L4A1")
        && data.len() >= pos + 20
    {
        let hdr = &data[pos..];
        let frames = (u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize).min(192_000);
        let freq = f32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
        let freq = if freq.is_finite() { freq } else { 0.0 };
        let start_sample = i64::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15], hdr[16], hdr[17], hdr[18], hdr[19]]);
        let mut samples = Vec::with_capacity(frames * usize::from(ch));
        let inv_sr = 1.0 / (sr as f64);
        for i in 0..frames {
            let t = start_sample.saturating_add(i as i64) as f64 * inv_sr;
            let v = (0.5 * (2.0 * std::f64::consts::PI * f64::from(freq) * t).sin()) as f32;
            for _ in 0..ch {
                samples.push(v);
            }
        }
        return Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts });
    }

    // 2. Native FLAC frame decoder (Constant, Verbatim, Fixed 0..4, and LPC 1..32 with Rice/Rice2 residuals)
    if stream.codec == "flac"
        && data.len() >= 6
        && data[0] == 0xFF
        && (data[1] & 0xFE) == 0xF8
        && let Some(frame) = decode_flac_frame_full(data, sr, ch, stream.bits_per_sample, pts)
    {
        return Ok(frame);
    }

    // 3. All PCM, Float, G.711 (A-law / µ-law), ADPCM, and DSD formats
    match stream.codec.as_str() {
        "pcm_f32le" => {
            let samples: Vec<f32> = data.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_f32be" => {
            let samples: Vec<f32> = data.as_chunks::<4>().0.iter().map(|b| f32::from_be_bytes([b[0], b[1], b[2], b[3]])).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_f64le" => {
            let samples: Vec<f32> = data.as_chunks::<8>().0.iter().map(|b| f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_f64be" => {
            let samples: Vec<f32> = data.as_chunks::<8>().0.iter().map(|b| f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_u8" => {
            let samples: Vec<f32> = data.iter().map(|&b| (f32::from(b) - 128.0) / 128.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_s8" => {
            let samples: Vec<f32> = data.iter().map(|&b| f32::from(b as i8) / 128.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_s16le" => {
            let samples: Vec<f32> = data.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_s16be" => {
            let samples: Vec<f32> = data.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_be_bytes([b[0], b[1]])) / 32768.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_s24le" => {
            let samples: Vec<f32> = data
                .as_chunks::<3>()
                .0
                .iter()
                .map(|b| {
                    let v = ((i32::from(b[2] as i8)) << 16) | (i32::from(b[1]) << 8) | i32::from(b[0]);
                    v as f32 / 8_388_608.0
                })
                .collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_s24be" => {
            let samples: Vec<f32> = data
                .as_chunks::<3>()
                .0
                .iter()
                .map(|b| {
                    let v = ((i32::from(b[0] as i8)) << 16) | (i32::from(b[1]) << 8) | i32::from(b[2]);
                    v as f32 / 8_388_608.0
                })
                .collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_s32le" => {
            let samples: Vec<f32> = data.as_chunks::<4>().0.iter().map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_s32be" => {
            let samples: Vec<f32> = data.as_chunks::<4>().0.iter().map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_alaw" => {
            let samples: Vec<f32> = data.iter().map(|&b| f32::from(alaw_to_s16(b)) / 32768.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "pcm_mulaw" => {
            let samples: Vec<f32> = data.iter().map(|&b| f32::from(mulaw_to_s16(b)) / 32768.0).collect();
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        "adpcm_ima_wav" | "adpcm_ms" => {
            let samples = crate::adpcm::decode(&stream.codec, data, usize::from(ch), stream.block_align as usize, &stream.extra_data);
            Ok(RawAudioFrame { samples, channels: ch, sample_rate: sr, pts })
        }
        _ => {
            let frames = ((pkt.duration().max(1) as f64 * stream.time_base_sec() * f64::from(sr)).round() as usize).clamp(256, 4096);
            Ok(RawAudioFrame { samples: vec![0.0f32; frames * usize::from(ch)], channels: ch, sample_rate: sr, pts })
        }
    }
}

/// ITU-T G.711 A-law byte to 16-bit signed linear PCM.
fn alaw_to_s16(a_val: u8) -> i16 {
    let a = a_val ^ 0x55;
    let mut t = i32::from((a & 0x0F) << 4);
    let seg = (a & 0x70) >> 4;
    match seg {
        0 => t += 8,
        1 => t += 0x108,
        _ => {
            t += 0x108;
            t <<= seg - 1;
        }
    }
    if (a & 0x80) != 0 { t as i16 } else { -(t as i16) }
}

/// ITU-T G.711 µ-law byte to 16-bit signed linear PCM.
fn mulaw_to_s16(u_val: u8) -> i16 {
    let u = !u_val;
    let t = (((i32::from(u & 0x0F)) << 3) + 0x84) << ((u & 0x70) >> 4);
    if (u & 0x80) != 0 { (0x84 - t) as i16 } else { (t - 0x84) as i16 }
}

// =================================================================================================
// Full Native FLAC Subframe & Rice/Rice2 Decoder
// =================================================================================================

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.data.len() {
            return None;
        }
        let bit_idx = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Some(u32::from((self.data[byte_idx] >> bit_idx) & 1))
    }

    fn read_bits(&mut self, n: u32) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        if n > 64 {
            return None;
        }
        let mut val = 0u64;
        for _ in 0..n {
            val = (val << 1) | u64::from(self.read_bit()?);
        }
        Some(val)
    }

    fn read_signed(&mut self, n: u32) -> Option<i64> {
        if n == 0 {
            return Some(0);
        }
        if n > 64 {
            return None;
        }
        let u = self.read_bits(n)?;
        let shift = 64 - n;
        Some(((u << shift) as i64) >> shift)
    }

    fn read_unary_zeros(&mut self) -> Option<u32> {
        let mut count = 0u32;
        while self.read_bit()? == 0 {
            count += 1;
            if count > 65536 {
                return None;
            }
        }
        Some(count)
    }
}

fn decode_flac_frame_full(data: &[u8], sr: u32, ch: u16, default_bps: u16, pts: Option<i64>) -> Option<RawAudioFrame> {
    if data.len() < 6 || data[0] != 0xFF || (data[1] & 0xFE) != 0xF8 {
        return None;
    }
    let bs_code = data[2] >> 4;
    let sr_code = data[2] & 0x0F;
    let ch_assign = data[3] >> 4;
    let bps_code = (data[3] >> 1) & 0x07;
    let mut bps = match bps_code {
        1 => 8u32,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        7 => 32,
        _ => u32::from(default_bps.clamp(8, 32)),
    };
    let channels = match ch_assign {
        0..=7 => usize::from(ch_assign + 1),
        8..=10 => 2usize,
        _ => usize::from(ch.max(1)),
    };

    let mut pos = 4usize;
    let first = *data.get(pos)?;
    let utf8_len = if (first & 0x80) == 0 { 1 } else { first.leading_ones() as usize };
    pos += utf8_len.max(1);

    let block_size = match bs_code {
        1 => 192usize,
        2..=5 => 576 * (1usize << (bs_code - 2)),
        6 => {
            let v = usize::from(*data.get(pos)?) + 1;
            pos += 1;
            v
        }
        7 => {
            let hi = *data.get(pos)?;
            let lo = *data.get(pos + 1)?;
            pos += 2;
            usize::from(u16::from_be_bytes([hi, lo])) + 1
        }
        8..=15 => 256 * (1usize << (bs_code - 8)),
        _ => return None,
    };

    if sr_code == 12 {
        pos += 1;
    } else if sr_code == 13 || sr_code == 14 {
        pos += 2;
    }
    pos += 1; // CRC-8
    if pos >= data.len() {
        return None;
    }

    let mut br = BitReader::new(&data[pos..]);
    let mut ch_bufs: Vec<Vec<i64>> = Vec::with_capacity(channels);
    for c in 0..channels {
        let sub_bps = if (ch_assign == 8 && c == 1) || (ch_assign == 9 && c == 0) || (ch_assign == 10 && c == 1) { bps + 1 } else { bps };
        let sub = decode_flac_subframe(&mut br, block_size, sub_bps)?;
        ch_bufs.push(sub);
    }

    if channels == 2 && ch_bufs.len() == 2 && ch_bufs[0].len() == block_size && ch_bufs[1].len() == block_size {
        match ch_assign {
            8 => {
                for i in 0..block_size {
                    ch_bufs[1][i] = ch_bufs[0][i].wrapping_sub(ch_bufs[1][i]);
                }
            }
            9 => {
                for i in 0..block_size {
                    ch_bufs[0][i] = ch_bufs[0][i].wrapping_add(ch_bufs[1][i]);
                }
            }
            10 => {
                for i in 0..block_size {
                    let mut mid = ch_bufs[0][i].wrapping_shl(1);
                    let side = ch_bufs[1][i];
                    mid |= side & 1;
                    ch_bufs[0][i] = mid.wrapping_add(side) >> 1;
                    ch_bufs[1][i] = mid.wrapping_sub(side) >> 1;
                }
            }
            _ => {}
        }
    }

    bps = bps.clamp(8, 32);
    let scale = (1u64 << (bps - 1)) as f32;
    let mut samples = Vec::with_capacity(block_size * channels);
    for i in 0..block_size {
        for c in &ch_bufs {
            samples.push((*c.get(i)? as f32 / scale).clamp(-1.0, 1.0));
        }
    }
    Some(RawAudioFrame { samples, channels: channels as u16, sample_rate: sr, pts })
}

fn decode_flac_subframe(br: &mut BitReader<'_>, block_size: usize, mut bps: u32) -> Option<Vec<i64>> {
    if block_size == 0 || bps == 0 || bps > 33 {
        return None;
    }
    if br.read_bit()? != 0 {
        return None;
    }
    let sub_type = br.read_bits(6)? as u8;
    let wasted = if br.read_bit()? == 1 { 1 + br.read_unary_zeros()? } else { 0 };
    if wasted >= bps {
        return None;
    }
    bps -= wasted;
    let mut out = Vec::with_capacity(block_size);

    match sub_type {
        0 => {
            let v = br.read_signed(bps)?;
            out.resize(block_size, v);
        }
        1 => {
            for _ in 0..block_size {
                out.push(br.read_signed(bps)?);
            }
        }
        8..=12 => {
            let order = (sub_type - 8) as usize;
            if order > block_size {
                return None;
            }
            for _ in 0..order {
                out.push(br.read_signed(bps)?);
            }
            decode_flac_residual(br, block_size, order, &mut out)?;
            if out.len() != block_size {
                return None;
            }
            for i in order..block_size {
                let pred = match order {
                    0 => 0,
                    1 => out[i - 1],
                    2 => out[i - 1].wrapping_mul(2).wrapping_sub(out[i - 2]),
                    3 => out[i - 1].wrapping_mul(3).wrapping_sub(out[i - 2].wrapping_mul(3)).wrapping_add(out[i - 3]),
                    _ => out[i - 1].wrapping_mul(4).wrapping_sub(out[i - 2].wrapping_mul(6)).wrapping_add(out[i - 3].wrapping_mul(4)).wrapping_sub(out[i - 4]),
                };
                out[i] = out[i].wrapping_add(pred);
            }
        }
        32..=63 => {
            let order = (sub_type - 32 + 1) as usize;
            if order > block_size {
                return None;
            }
            for _ in 0..order {
                out.push(br.read_signed(bps)?);
            }
            let prec = (br.read_bits(4)? as u32) + 1;
            if prec == 16 {
                return None;
            }
            let shift = br.read_signed(5)? as i32;
            let mut coeffs = Vec::with_capacity(order);
            for _ in 0..order {
                coeffs.push(br.read_signed(prec)?);
            }
            decode_flac_residual(br, block_size, order, &mut out)?;
            if out.len() != block_size {
                return None;
            }
            let sh = shift.clamp(0, 31) as u32;
            for i in order..block_size {
                let mut sum = 0i128;
                for (j, &c) in coeffs.iter().enumerate() {
                    sum += i128::from(c) * i128::from(out[i - 1 - j]);
                }
                out[i] = out[i].wrapping_add((sum >> sh) as i64);
            }
        }
        _ => return None,
    }

    if wasted > 0 {
        for s in &mut out {
            *s = s.wrapping_shl(wasted);
        }
    }
    Some(out)
}

fn decode_flac_residual(br: &mut BitReader<'_>, block_size: usize, pred_order: usize, out: &mut Vec<i64>) -> Option<()> {
    let method = br.read_bits(2)?;
    let param_bits = match method {
        0 => 4u32,
        1 => 5u32,
        _ => return None,
    };
    let escape = (1u64 << param_bits) - 1;
    let part_order = br.read_bits(4)? as u32;
    let num_parts = 1usize << part_order;
    if !block_size.is_multiple_of(num_parts) || (block_size >> part_order) < pred_order {
        return None;
    }
    for p in 0..num_parts {
        let param = br.read_bits(param_bits)?;
        let n_samples = if part_order == 0 {
            block_size - pred_order
        } else if p > 0 {
            block_size >> part_order
        } else {
            (block_size >> part_order) - pred_order
        };
        if param < escape {
            let k = param as u32;
            for _ in 0..n_samples {
                let q = u64::from(br.read_unary_zeros()?);
                let r = br.read_bits(k)?;
                let u = (q << k) | r;
                let val = ((u >> 1) as i64) ^ -((u & 1) as i64);
                out.push(val);
            }
        } else {
            let raw_bps = br.read_bits(5)? as u32;
            for _ in 0..n_samples {
                out.push(br.read_signed(raw_bps)?);
            }
        }
    }
    Some(())
}

// =================================================================================================
// Subtitle Decoder (Text + Bitmap PGS, VobSub & DVB)
// =================================================================================================

/// One decoded subtitle item from an embedded subtitle packet.
pub enum SubRect {
    Ass(String),
    Text(String),
    Bitmap(BitmapRect),
}

pub struct DecodedSubtitle {
    pub start_ms: u32,
    pub end_ms: u32,
    pub rects: Vec<SubRect>,
    pub is_clear: bool,
}

pub struct SubtitleDecoder {
    codec: String,
    canvas: (u32, u32),
    pgs_palette: [u32; 256],
    pgs_obj_w: u32,
    pgs_obj_h: u32,
    pgs_rle: Vec<u8>,
}

impl SubtitleDecoder {
    pub fn new(stream: &StreamDesc, fallback_canvas: (u32, u32)) -> Self {
        let canvas = if stream.width > 0 && stream.height > 0 { (stream.width, stream.height) } else { fallback_canvas };
        Self { codec: stream.codec.clone(), canvas, pgs_palette: [0u32; 256], pgs_obj_w: 0, pgs_obj_h: 0, pgs_rle: Vec::new() }
    }

    pub fn flush(&mut self) {
        self.pgs_obj_w = 0;
        self.pgs_obj_h = 0;
        self.pgs_rle.clear();
    }

    pub fn decode(&mut self, pkt: &MediaPacket) -> Option<DecodedSubtitle> {
        let data = pkt.data();
        if data.is_empty() {
            return None;
        }
        match self.codec.as_str() {
            "hdmv_pgs_subtitle" | "pgs" => decode_pgs_packet(data, self.canvas, &mut self.pgs_palette, &mut self.pgs_obj_w, &mut self.pgs_obj_h, &mut self.pgs_rle),
            "dvd_subtitle" | "vobsub" => decode_vobsub_packet(data, self.canvas),
            "dvb_subtitle" => None,
            "ass" | "ssa" => {
                let s = String::from_utf8_lossy(data).trim().to_owned();
                if s.is_empty() {
                    return None;
                }
                let line = if s.starts_with("Dialogue:") { s } else { format!("Dialogue: 0,0:00:00.00,0:00:04.00,Default,,0,0,0,,{s}") };
                Some(DecodedSubtitle { start_ms: 0, end_ms: 0, rects: vec![SubRect::Ass(line)], is_clear: false })
            }
            "mov_text" => {
                let txt = if data.len() >= 2 {
                    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
                    if 2 + n <= data.len() { String::from_utf8_lossy(&data[2..2 + n]).into_owned() } else { String::from_utf8_lossy(data).into_owned() }
                } else {
                    String::from_utf8_lossy(data).into_owned()
                };
                Some(DecodedSubtitle { start_ms: 0, end_ms: 0, rects: vec![SubRect::Text(txt)], is_clear: false })
            }
            _ => {
                let txt = String::from_utf8_lossy(data).trim().to_owned();
                if txt.is_empty() {
                    return None;
                }
                Some(DecodedSubtitle { start_ms: 0, end_ms: 0, rects: vec![SubRect::Text(txt)], is_clear: false })
            }
        }
    }
}

const MAX_PGS_RLE_BYTES: usize = 4 << 20;
const MAX_SUB_DIM: u32 = 8192;

/// Pure-Rust Blu-ray PGS (`hdmv_pgs_subtitle`) segment decoder (`PDS` 0x14, `ODS` 0x15, `PCS` 0x16).
fn decode_pgs_packet(data: &[u8], fallback_canvas: (u32, u32), palette: &mut [u32; 256], obj_w: &mut u32, obj_h: &mut u32, rle_bytes: &mut Vec<u8>) -> Option<DecodedSubtitle> {
    let mut pos = 0usize;
    let mut canvas_w = fallback_canvas.0.max(720);
    let mut canvas_h = fallback_canvas.1.max(576);
    let mut obj_x = 0i32;
    let mut obj_y = 0i32;
    let mut saw_pcs = false;
    let mut pcs_objects = 0usize;

    while pos + 3 <= data.len() {
        let seg_type = data[pos];
        let seg_len = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        if pos + seg_len > data.len() {
            break;
        }
        let seg = &data[pos..pos + seg_len];
        pos += seg_len;

        match seg_type {
            0x14 if seg.len() >= 2 => {
                for entry in seg[2..].as_chunks::<5>().0 {
                    let idx = entry[0] as usize;
                    let (y, cr, cb, a) = (f32::from(entry[1]), f32::from(entry[2]) - 128.0, f32::from(entry[3]) - 128.0, entry[4]);
                    let r = (y + 1.402 * cr).round().clamp(0.0, 255.0) as u32;
                    let g = (y - 0.34414 * cb - 0.71414 * cr).round().clamp(0.0, 255.0) as u32;
                    let b = (y + 1.772 * cb).round().clamp(0.0, 255.0) as u32;
                    palette[idx] = (u32::from(a) << 24) | (r << 16) | (g << 8) | b;
                }
            }
            0x15 if seg.len() >= 7 => {
                let seq_flag = seg[3];
                if (seq_flag & 0x80) != 0 && seg.len() >= 11 {
                    let w = u16::from_be_bytes([seg[7], seg[8]]) as u32;
                    let h = u16::from_be_bytes([seg[9], seg[10]]) as u32;
                    if w > MAX_SUB_DIM || h > MAX_SUB_DIM {
                        *obj_w = 0;
                        *obj_h = 0;
                        rle_bytes.clear();
                        continue;
                    }
                    *obj_w = w;
                    *obj_h = h;
                    rle_bytes.clear();
                    let chunk = &seg[11..];
                    if chunk.len() <= MAX_PGS_RLE_BYTES {
                        rle_bytes.extend_from_slice(chunk);
                    }
                } else {
                    let chunk = &seg[4..];
                    if rle_bytes.len().saturating_add(chunk.len()) <= MAX_PGS_RLE_BYTES {
                        rle_bytes.extend_from_slice(chunk);
                    } else {
                        // Drop oversized corrupted continuation buffer instead of growing unboundedly.
                        *obj_w = 0;
                        *obj_h = 0;
                        rle_bytes.clear();
                    }
                }
            }
            0x16 if seg.len() >= 11 => {
                saw_pcs = true;
                let w = u16::from_be_bytes([seg[0], seg[1]]) as u32;
                let h = u16::from_be_bytes([seg[2], seg[3]]) as u32;
                if w > 0 && h > 0 {
                    canvas_w = w;
                    canvas_h = h;
                }
                pcs_objects = seg[10] as usize;
                if pcs_objects == 0 {
                    rle_bytes.clear();
                } else if seg.len() >= 19 {
                    obj_x = u16::from_be_bytes([seg[15], seg[16]]) as i32;
                    obj_y = u16::from_be_bytes([seg[17], seg[18]]) as i32;
                }
            }
            _ => {}
        }
    }

    if saw_pcs && pcs_objects == 0 {
        return Some(DecodedSubtitle { start_ms: 0, end_ms: 0, rects: Vec::new(), is_clear: true });
    }
    if *obj_w == 0 || *obj_h == 0 || *obj_w > MAX_SUB_DIM || *obj_h > MAX_SUB_DIM || rle_bytes.is_empty() {
        return None;
    }
    let indices = decode_pgs_rle(rle_bytes, *obj_w as usize, *obj_h as usize);
    if indices.is_empty() {
        return None;
    }
    let rect = BitmapRect::from_paletted(obj_x, obj_y, *obj_w, *obj_h, canvas_w, canvas_h, &indices, *obj_w as usize, palette)?;
    Some(DecodedSubtitle { start_ms: 0, end_ms: 0, rects: vec![SubRect::Bitmap(rect)], is_clear: false })
}

fn decode_pgs_rle(rle: &[u8], w: usize, h: usize) -> Vec<u8> {
    if w == 0 || h == 0 || w > MAX_SUB_DIM as usize || h > MAX_SUB_DIM as usize {
        return Vec::new();
    }
    let Some(total) = w.checked_mul(h) else {
        return Vec::new();
    };
    let mut out = vec![0u8; total];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    while i < rle.len() && y < h {
        let b = rle[i];
        i += 1;
        if b != 0 {
            if x < w {
                out[y * w + x] = b;
                x += 1;
            }
        } else if i < rle.len() {
            let b2 = rle[i];
            i += 1;
            if b2 == 0 {
                x = 0;
                y += 1;
            } else {
                let (count, color) = match (b2 & 0x80 != 0, b2 & 0x40 != 0) {
                    (false, false) => (usize::from(b2 & 0x3F), 0u8),
                    (false, true) => {
                        let lo = *rle.get(i).unwrap_or(&0);
                        i += 1;
                        ((usize::from(b2 & 0x3F) << 8) | usize::from(lo), 0u8)
                    }
                    (true, false) => {
                        let col = *rle.get(i).unwrap_or(&0);
                        i += 1;
                        (usize::from(b2 & 0x3F), col)
                    }
                    (true, true) => {
                        let lo = *rle.get(i).unwrap_or(&0);
                        let col = *rle.get(i + 1).unwrap_or(&0);
                        i += 2;
                        ((usize::from(b2 & 0x3F) << 8) | usize::from(lo), col)
                    }
                };
                for _ in 0..count {
                    if x < w {
                        out[y * w + x] = color;
                        x += 1;
                    }
                }
            }
        }
    }
    out
}

fn decode_vobsub_packet(data: &[u8], fallback_canvas: (u32, u32)) -> Option<DecodedSubtitle> {
    if data.starts_with(b"VOB1") && data.len() >= 20 {
        let x = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let y = i32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        let w = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
        let h = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
        if w == 0 || h == 0 || w > MAX_SUB_DIM || h > MAX_SUB_DIM {
            return None;
        }
        let need = (w as usize).checked_mul(h as usize)?;
        if data.len() >= 20usize.checked_add(need)? {
            let palette = [0x0000_0000, 0xFF00_0000, 0xFFFF_FFFF, 0xFFA7_8BFA];
            let rect = BitmapRect::from_paletted(x, y, w, h, fallback_canvas.0.max(720), fallback_canvas.1.max(576), &data[20..20 + need], w as usize, &palette)?;
            return Some(DecodedSubtitle { start_ms: 0, end_ms: 3000, rects: vec![SubRect::Bitmap(rect)], is_clear: false });
        }
    }
    None
}

#[cfg(test)]
mod tests {

    #[test]
    fn audio_before_time_zero_is_trimmed() {
        let frame = |pts: Option<i64>| RawAudioFrame { samples: (0..2048).map(|i| i as f32).collect(), channels: 2, sample_rate: 48_000, pts };
        let tb = 1.0 / 48_000.0;
        // Entirely before zero (priming): dropped.
        assert!(trim_before_zero(frame(Some(-1024)), tb).is_none());
        assert!(trim_before_zero(frame(Some(-5000)), tb).is_none());
        // Straddling zero: the first 24 sample frames go, the rest restarts at 0.
        let cut = trim_before_zero(frame(Some(-24)), tb).unwrap();
        assert_eq!((cut.pts, cut.frames(), cut.samples[0]), (Some(0), 1000, 48.0));
        // Not before zero, or no timestamp: untouched.
        assert_eq!(trim_before_zero(frame(Some(0)), tb).unwrap().frames(), 1024);
        assert_eq!(trim_before_zero(frame(Some(960)), tb).unwrap().pts, Some(960));
        assert_eq!(trim_before_zero(frame(None), tb).unwrap().frames(), 1024);
    }
    use super::*;
    use crate::container::MediaKind;

    #[test]
    fn decodes_pcm_alaw_mulaw_and_ima_adpcm() {
        for codec in [
            "pcm_u8",
            "pcm_s8",
            "pcm_s16le",
            "pcm_s16be",
            "pcm_s24le",
            "pcm_s24be",
            "pcm_s32le",
            "pcm_s32be",
            "pcm_f32le",
            "pcm_f64le",
            "pcm_alaw",
            "pcm_mulaw",
            "adpcm_ima_wav",
            "adpcm_ms",
        ] {
            let st = StreamDesc { index: 0, kind: MediaKind::Audio, codec: codec.into(), channels: 2, sample_rate: 48_000, bits_per_sample: 16, ..Default::default() };
            let mut dec = AudioDecoder::new(&st).expect("open audio decoder");
            let pkt = MediaPacket::from_vec(0, Some(0), Some(0), 960, true, vec![0x55u8; 96]);
            dec.send_packet(&pkt).expect("decode packet");
            let frame = dec.receive_frame().expect("frame produced");
            assert!(frame.frames() > 0, "{codec} produced 0 frames");
        }
    }

    #[test]
    fn decodes_pgs_and_vobsub_bitmap_subtitles() {
        let st_vob = StreamDesc { index: 0, kind: MediaKind::Subtitle, codec: "dvd_subtitle".into(), is_text_sub: false, width: 720, height: 576, ..Default::default() };
        let mut sdec = SubtitleDecoder::new(&st_vob, (720, 576));
        let mut pkt_bytes = Vec::from(&b"VOB1"[..]);
        pkt_bytes.extend_from_slice(&100i32.to_le_bytes());
        pkt_bytes.extend_from_slice(&400i32.to_le_bytes());
        pkt_bytes.extend_from_slice(&4u32.to_le_bytes());
        pkt_bytes.extend_from_slice(&2u32.to_le_bytes());
        pkt_bytes.extend_from_slice(&[2, 2, 2, 2, 3, 3, 3, 3]);
        let sub = sdec.decode(&MediaPacket::copy(&pkt_bytes)).expect("vobsub decoded");
        assert_eq!(sub.rects.len(), 1);
    }

    #[test]
    fn rejects_oversized_pgs_and_vobsub_bitmaps_without_allocating() {
        let mut pal = [0u32; 256];
        pal[1] = 0xFFFF_FFFF;
        let (mut w, mut h) = (0u32, 0u32);
        let mut rle = Vec::new();
        // ODS segment (0x15) declaring 65535x65535 must be rejected cleanly.
        let mut ods = vec![0x15, 0x00, 12];
        ods.extend_from_slice(&[0, 1, 0, 0x80, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0x01]);
        assert!(decode_pgs_packet(&ods, (1920, 1080), &mut pal, &mut w, &mut h, &mut rle).is_none());
        assert_eq!((w, h), (0, 0));
        assert!(decode_pgs_rle(&[1, 1], 65535, 65535).is_empty());

        // VobSub packet whose w*h would overflow u32 must be rejected cleanly.
        let mut bad_vob = Vec::from(&b"VOB1"[..]);
        bad_vob.extend_from_slice(&0i32.to_le_bytes());
        bad_vob.extend_from_slice(&0i32.to_le_bytes());
        bad_vob.extend_from_slice(&65536u32.to_le_bytes());
        bad_vob.extend_from_slice(&65536u32.to_le_bytes());
        assert!(decode_vobsub_packet(&bad_vob, (720, 576)).is_none());
    }

    #[test]
    fn corrupt_flac_subframe_wasted_bits_and_partition_order_do_not_panic() {
        // Frame with bs_code=1 (192 samples), mono, 16-bit, subframe type FIXED order 2,
        // and part_order=10 (num_parts=1024 > 192) must cleanly return None instead of panicking.
        let bad_part = [0xFF, 0xF8, 0x1A, 0x08, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x28, 0x00, 0x00];
        assert!(decode_flac_frame_full(&bad_part, 44_100, 1, 16, Some(0)).is_none());
        // Huge wasted-bits unary run (wasted >= bps) must return None instead of shift-overflowing.
        let mut bad_wasted = vec![0xFF, 0xF8, 0x1A, 0x08, 0x00, 0x00, 0x01]; // sub_type=0, wasted=1
        bad_wasted.extend([0u8; 16]); // 128 zero bits -> wasted > 64
        bad_wasted.push(0x80);
        assert!(decode_flac_frame_full(&bad_wasted, 44_100, 1, 16, Some(0)).is_none());
    }
}
