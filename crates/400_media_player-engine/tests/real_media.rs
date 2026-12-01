//! Real-media integrity tests.
//!
//! Every file here is produced by an *independent* encoder (the system `ffmpeg`), then decoded twice:
//!
//! * by the engine, through the exact code path the player uses (`open_container` → `VideoDecoder` /
//!   `AudioDecoder`), and
//! * by `ffmpeg` itself, which gives the reference output (`-f rawvideo` / `-f f32le`).
//!
//! The two outputs are compared frame by frame (bytes, PSNR, timestamps) and sample by sample
//! (SNR, alignment offset). A decoder that fails must fail **loudly**: an engine that returns frames
//! which do not match the reference is a failure, never a pass, even if nothing panicked.
//!
//! `ffmpeg` and `ffprobe` are used as test tools only; nothing in the shipped engine depends on them.
//! Set `REAL_MEDIA_REQUIRED=1` to make a missing tool a failure instead of a skip, and
//! `REAL_MEDIA_REPORT=/path/report.tsv` to append one line per check to a report file.

#![allow(clippy::too_many_arguments, clippy::type_complexity)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use media_player_400_engine::codecs::{AudioDecoder, VideoDecoder};
use media_player_400_engine::container::{MediaKind, open_container};

// =================================================================================================
// The matrix
// =================================================================================================

/// How close the decoded pictures must be to the reference.
#[derive(Clone, Copy, Debug)]
enum VTol {
    /// Every byte identical (normative, bit-exact decoders: H.264, HEVC, VP9, AV1…).
    Exact,
    /// Minimum PSNR in dB over all frames (decoders whose IDCT is not normative bit-exact).
    Psnr(f64),
}

/// How close the decoded samples must be to the reference.
#[derive(Clone, Copy, Debug)]
enum ATol {
    /// Lossless codec: samples identical after alignment.
    Lossless,
    /// Minimum SNR in dB after alignment.
    Snr(f64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Expect {
    /// The engine must decode the file correctly.
    Pass,
    /// The engine does not support the file: it must say so with an error (no panic, no hang, and no
    /// silently wrong pictures).
    Unsupported,
}

struct Case {
    name: &'static str,
    file: &'static str,
    /// Encoder arguments of the video stream (empty: no video).
    v: &'static [&'static str],
    /// Encoder arguments of the audio stream (empty: no audio).
    a: &'static [&'static str],
    /// Muxer arguments.
    m: &'static [&'static str],
    vtol: VTol,
    atol: ATol,
    expect: Expect,
    /// Compare against the reference converted to this pixel format (for decoders that convert).
    rpix: Option<&'static str>,
    /// How far (ms) an audio timestamp may be from the content it labels after a seek. 40 ms normally; a file
    /// whose muxer left a hole in the audio (see `mp4_frag_delay_h264_aac`) needs more, as the reference decode
    /// is contiguous.
    ts_tol_ms: f64,
    /// Minimum audio SNR after a seek when it differs from the whole-file threshold: a CELP codec (Speex) restarts
    /// with an empty pitch/synthesis memory, so the decode that follows a seek cannot equal the continuous reference.
    seek_snr: Option<f64>,
}

const VSRC: &str = "testsrc2=size=320x240:rate=25:duration=3,noise=alls=10:allf=t:all_seed=1";
const ASRC: &str = "aevalsrc=0.5*sin(2*PI*(220+110*t)*t)|0.5*sin(2*PI*(330+90*t)*t):s=48000:d=3";

const X264: &[&str] = &["-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high", "-bf", "2", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-pix_fmt", "yuv420p"];
const X264_BASE: &[&str] = &["-c:v", "libx264", "-preset", "veryfast", "-profile:v", "baseline", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-pix_fmt", "yuv420p"];
const X264_HIGH10: &[&str] =
    &["-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high10", "-bf", "2", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-pix_fmt", "yuv420p10le"];
const X264_422: &[&str] =
    &["-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high422", "-bf", "2", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-pix_fmt", "yuv422p"];
const X264_INTERLACED: &[&str] = &[
    "-c:v",
    "libx264",
    "-preset",
    "veryfast",
    "-profile:v",
    "high",
    "-g",
    "25",
    "-keyint_min",
    "25",
    "-sc_threshold",
    "0",
    "-flags",
    "+ildct+ilme",
    "-x264-params",
    "tff=1",
    "-pix_fmt",
    "yuv420p",
];
const X264_SAR: &[&str] = &[
    "-c:v",
    "libx264",
    "-preset",
    "veryfast",
    "-profile:v",
    "high",
    "-bf",
    "2",
    "-g",
    "25",
    "-keyint_min",
    "25",
    "-sc_threshold",
    "0",
    "-pix_fmt",
    "yuv420p",
    "-vf",
    "setsar=16/11",
];
const X265_SAR: &[&str] = &[
    "-c:v",
    "libx265",
    "-preset",
    "ultrafast",
    "-x265-params",
    "keyint=25:min-keyint=25:bframes=2:scenecut=0:log-level=error",
    "-pix_fmt",
    "yuv420p",
    "-tag:v",
    "hvc1",
    "-vf",
    "setsar=16/11",
];
const MPEG4_SAR: &[&str] = &["-c:v", "mpeg4", "-vtag", "XVID", "-q:v", "4", "-g", "25", "-bf", "2", "-vf", "setsar=16/11"];
const MPEG4_SAR_MP4: &[&str] = &["-c:v", "mpeg4", "-q:v", "4", "-g", "25", "-bf", "2", "-vf", "setsar=16/11"];
const VP9_SAR: &[&str] = &["-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "32", "-g", "25", "-deadline", "realtime", "-cpu-used", "8", "-pix_fmt", "yuv420p", "-vf", "setsar=16/11"];
const X265: &[&str] =
    &["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "keyint=25:min-keyint=25:bframes=2:scenecut=0:log-level=error", "-pix_fmt", "yuv420p", "-tag:v", "hvc1"];
const X265_MKV: &[&str] = &["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "keyint=25:min-keyint=25:bframes=2:scenecut=0:log-level=error", "-pix_fmt", "yuv420p"];
const X265_10: &[&str] = &["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "keyint=25:min-keyint=25:bframes=2:scenecut=0:log-level=error", "-pix_fmt", "yuv420p10le"];
const VP9: &[&str] = &["-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "32", "-g", "25", "-deadline", "realtime", "-cpu-used", "8", "-pix_fmt", "yuv420p"];
const VP8: &[&str] = &["-c:v", "libvpx", "-b:v", "1M", "-g", "25", "-deadline", "realtime", "-cpu-used", "8", "-pix_fmt", "yuv420p"];
const VP8_ALTREF: &[&str] =
    &["-c:v", "libvpx", "-b:v", "800k", "-g", "50", "-deadline", "good", "-cpu-used", "4", "-auto-alt-ref", "1", "-lag-in-frames", "16", "-pix_fmt", "yuv420p"];
const AV1_10BIT: &[&str] = &["-c:v", "libaom-av1", "-b:v", "0", "-crf", "40", "-g", "25", "-cpu-used", "8", "-lag-in-frames", "0", "-pix_fmt", "yuv420p10le"];
const AV1_444: &[&str] = &["-c:v", "libaom-av1", "-b:v", "0", "-crf", "40", "-g", "25", "-cpu-used", "8", "-lag-in-frames", "0", "-pix_fmt", "yuv444p"];
const AV1_SVT: &[&str] = &["-c:v", "libsvtav1", "-crf", "40", "-g", "25", "-preset", "10", "-pix_fmt", "yuv420p"];
const AV1: &[&str] = &["-c:v", "libaom-av1", "-b:v", "0", "-crf", "40", "-g", "25", "-cpu-used", "8", "-lag-in-frames", "0", "-row-mt", "1", "-pix_fmt", "yuv420p"];
const MPEG4: &[&str] = &["-c:v", "mpeg4", "-vtag", "XVID", "-q:v", "4", "-g", "25", "-bf", "2"];
const MPEG2: &[&str] = &["-c:v", "mpeg2video", "-b:v", "2M", "-g", "12", "-bf", "2", "-pix_fmt", "yuv420p"];
const MPEG1_169: &[&str] = &["-c:v", "mpeg1video", "-b:v", "1500k", "-g", "12", "-bf", "2", "-pix_fmt", "yuv420p", "-aspect", "16:9"];
const MPEG2_169: &[&str] = &["-c:v", "mpeg2video", "-b:v", "2M", "-g", "12", "-pix_fmt", "yuv420p", "-aspect", "16:9"];
const MPEG1: &[&str] = &["-c:v", "mpeg1video", "-b:v", "1500k", "-g", "12", "-bf", "2", "-pix_fmt", "yuv420p"];
const PRORES: &[&str] = &["-c:v", "prores_ks", "-profile:v", "3", "-pix_fmt", "yuv422p10le"];
const THEORA: &[&str] = &["-c:v", "libtheora", "-q:v", "6", "-g", "25"];
const WMV2: &[&str] = &["-c:v", "wmv2", "-q:v", "4", "-g", "25"];

const AAC: &[&str] = &["-c:a", "aac", "-b:a", "128k"];
const MP3: &[&str] = &["-c:a", "libmp3lame", "-b:a", "192k"];
const MP2: &[&str] = &["-c:a", "mp2", "-b:a", "192k"];
const AC3: &[&str] = &["-c:a", "ac3", "-b:a", "192k"];
const EAC3: &[&str] = &["-c:a", "eac3", "-b:a", "192k"];
const OPUS: &[&str] = &["-c:a", "libopus", "-b:a", "96k"];
const VORBIS: &[&str] = &["-c:a", "libvorbis", "-q:a", "5"];
const FLAC: &[&str] = &["-c:a", "flac"];
const PCM16: &[&str] = &["-c:a", "pcm_s16le"];
const IMA: &[&str] = &["-c:a", "adpcm_ima_wav"];
const MSADPCM: &[&str] = &["-c:a", "adpcm_ms"];
const IMA_MONO: &[&str] = &["-c:a", "adpcm_ima_wav", "-ac", "1", "-ar", "22050"];
const MSADPCM_MONO: &[&str] = &["-c:a", "adpcm_ms", "-ac", "1", "-ar", "11025"];

const MPEG4_PLAIN: &[&str] = &["-c:v", "mpeg4", "-q:v", "4", "-g", "25", "-bf", "2"];
const MJPEG: &[&str] = &["-c:v", "mjpeg", "-q:v", "3", "-pix_fmt", "yuvj420p"];
const HUFFYUV: &[&str] = &["-c:v", "huffyuv", "-pix_fmt", "yuv422p"];
const FFV1: &[&str] = &["-c:v", "ffv1", "-level", "3", "-g", "10", "-pix_fmt", "yuv420p"];
const UTVIDEO: &[&str] = &["-c:v", "utvideo", "-pix_fmt", "yuv420p"];
const RAWVIDEO: &[&str] = &["-c:v", "rawvideo", "-pix_fmt", "yuv420p"];
const FLV1: &[&str] = &["-c:v", "flv", "-q:v", "4", "-g", "25"];
const MSMPEG4: &[&str] = &["-c:v", "msmpeg4", "-q:v", "4", "-g", "25"];
const H263_CIF: &[&str] = &["-c:v", "h263", "-s", "352x288", "-q:v", "4", "-g", "25"];
const RAW_YUYV: &[&str] = &["-c:v", "rawvideo", "-pix_fmt", "yuyv422"];
const RAW_UYVY: &[&str] = &["-c:v", "rawvideo", "-pix_fmt", "uyvy422"];
const RAW_NV12: &[&str] = &["-c:v", "rawvideo", "-pix_fmt", "nv12"];
const RAW_GRAY: &[&str] = &["-c:v", "rawvideo", "-pix_fmt", "gray"];
const RAW_BGR24: &[&str] = &["-c:v", "rawvideo", "-pix_fmt", "bgr24"];
const RAW_BGRA: &[&str] = &["-c:v", "rawvideo", "-pix_fmt", "bgra"];
const MSVIDEO1: &[&str] = &["-c:v", "msvideo1", "-pix_fmt", "rgb555le"];
const QTRLE: &[&str] = &["-c:v", "qtrle", "-pix_fmt", "rgb24"];
const QTRLE_ARGB: &[&str] = &["-c:v", "qtrle", "-pix_fmt", "argb"];
const QTRLE_555: &[&str] = &["-c:v", "qtrle", "-pix_fmt", "rgb555be"];
const CINEPAK: &[&str] = &["-c:v", "cinepak", "-g", "25"];
const VP9_10: &[&str] = &["-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "32", "-g", "25", "-deadline", "realtime", "-cpu-used", "8", "-pix_fmt", "yuv420p10le"];
const X265_422_10: &[&str] =
    &["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "keyint=25:min-keyint=25:bframes=2:scenecut=0:log-level=error", "-pix_fmt", "yuv422p10le"];
const X264_444: &[&str] = &["-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high444", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-pix_fmt", "yuv444p"];
const GIF: &[&str] = &["-c:v", "gif"];
/// Full images, no frame differencing: what simple encoders write.
const GIF_FULL: &[&str] = &["-c:v", "gif", "-gifflags", "0"];
/// One palette per image (local colour tables).
const GIF_LOCAL_PAL: &[&str] = &["-vf", "split[a][b];[a]palettegen=stats_mode=single[p];[b][p]paletteuse=new=1", "-c:v", "gif"];

const AAC_MONO48: &[&str] = &["-c:a", "aac", "-b:a", "96k", "-ac", "1", "-ar", "48000"];
const MP3_MONO22: &[&str] = &["-c:a", "libmp3lame", "-b:a", "64k", "-ac", "1", "-ar", "22050"];
const PCM8_MONO22: &[&str] = &["-c:a", "pcm_u8", "-ac", "1", "-ar", "22050"];
const ALAW_8K: &[&str] = &["-c:a", "pcm_alaw", "-ac", "1", "-ar", "8000"];
const MULAW_8K: &[&str] = &["-c:a", "pcm_mulaw", "-ac", "1", "-ar", "8000"];
const PCM16_44K: &[&str] = &["-c:a", "pcm_s16le", "-ar", "44100"];
const FLASHSV: &[&str] = &["-c:v", "flashsv"];

const DTS: &[&str] = &["-c:a", "dca", "-strict", "-2", "-b:a", "768k"];
const DTS_MONO_32K: &[&str] = &["-c:a", "dca", "-strict", "-2", "-b:a", "256k", "-ac", "1", "-ar", "32000"];
const DTS_44K: &[&str] = &["-c:a", "dca", "-strict", "-2", "-b:a", "768k", "-ar", "44100"];
const DTS_QUAD: &[&str] = &["-af", "pan=quad(side)|FL=c0|FR=c1|SL=0.7*c0|SR=0.5*c1", "-c:a", "dca", "-strict", "-2", "-b:a", "768k"];
const DTS_50: &[&str] = &["-af", "pan=5.0(side)|FL=c0|FR=c1|FC=0.5*c0+0.5*c1|SL=0.7*c0|SR=0.5*c1", "-c:a", "dca", "-strict", "-2", "-b:a", "1024k"];
const DTS_51: &[&str] = &["-af", "pan=5.1(side)|FL=c0|FR=c1|FC=0.5*c0+0.5*c1|LFE=0.3*c0|SL=0.7*c0|SR=0.5*c1", "-c:a", "dca", "-strict", "-2", "-b:a", "1024k"];

const PAN51: &str = "pan=5.1(side)|FL=c0|FR=c1|FC=0.5*c0+0.5*c1|LFE=0.3*c0|SL=0.7*c0|SR=0.5*c1";
const TTA_S16: &[&str] = &["-c:a", "tta", "-sample_fmt", "s16"];
const TTA_MONO_22K: &[&str] = &["-c:a", "tta", "-sample_fmt", "s16", "-ac", "1", "-ar", "22050"];
const TTA_8K: &[&str] = &["-c:a", "tta", "-sample_fmt", "s16", "-ar", "8000"];
const TTA_96K: &[&str] = &["-c:a", "tta", "-ar", "96000"];
const TTA_51: &[&str] = &["-af", PAN51, "-c:a", "tta"];
const TTA_ID3: &[&str] = &["-c:a", "tta", "-metadata", "title=Hello", "-metadata", "artist=Me", "-write_id3v2", "1"];
const WV_S16: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p"];
const WV_U8: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "u8p"];
const WV_S32: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s32p"];
const WV_MONO: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-ac", "1"];
const WV_51: &[&str] = &["-af", PAN51, "-c:a", "wavpack", "-sample_fmt", "s16p"];
const WV_96K_S32: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s32p", "-ar", "96000"];
const WV_LEVEL0: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-compression_level", "0"];
const WV_LEVEL8: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-compression_level", "8"];
const WV_LEVEL2: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-compression_level", "2"];
const WV_LEVEL4: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-compression_level", "4"];
const WV_LEVEL6: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-compression_level", "6"];
const WV_LEVEL8_MONO: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-compression_level", "8", "-ac", "1"];
const WV_LEVEL8_51: &[&str] = &["-af", PAN51, "-c:a", "wavpack", "-sample_fmt", "s16p", "-compression_level", "8"];
const WV_LEVEL8_S32: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s32p", "-compression_level", "8"];
const WV_LEVEL8_U8: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "u8p", "-compression_level", "8", "-ar", "22050"];
const WV_NOJOINT: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-joint_stereo", "0"];
const WV_TAGGED: &[&str] = &["-c:a", "wavpack", "-sample_fmt", "s16p", "-metadata", "title=Hello", "-write_id3v2", "1"];

const SPX_NB_MONO: &[&str] = &["-c:a", "libspeex", "-ar", "8000", "-ac", "1"];
const SPX_NB_STEREO: &[&str] = &["-c:a", "libspeex", "-ar", "8000"];
const SPX_WB_MONO: &[&str] = &["-c:a", "libspeex", "-ar", "16000", "-ac", "1"];
const SPX_UWB_MONO: &[&str] = &["-c:a", "libspeex", "-ar", "32000", "-ac", "1"];
const SPX_WB_Q10: &[&str] = &["-c:a", "libspeex", "-ar", "16000", "-ac", "1", "-compression_level", "10", "-cbr_quality", "10"];
const SPX_NB_Q2: &[&str] = &["-c:a", "libspeex", "-ar", "8000", "-ac", "1", "-compression_level", "2"];
const SPX_FPP4: &[&str] = &["-c:a", "libspeex", "-ar", "16000", "-ac", "1", "-frames_per_packet", "4"];
const SPX_VBR_DTX: &[&str] = &["-c:a", "libspeex", "-ar", "16000", "-ac", "1", "-vad", "1", "-dtx", "1", "-b:a", "16k"];

const NONE: &[&str] = &[];

fn case(name: &'static str, file: &'static str, v: &'static [&'static str], a: &'static [&'static str], vtol: VTol, atol: ATol, expect: Expect) -> Case {
    Case { name, file, v, a, m: NONE, vtol, atol, expect, rpix: None, ts_tol_ms: 40.0, seek_snr: None }
}

fn cases() -> Vec<Case> {
    use ATol::{Lossless, Snr};
    use Expect::{Pass, Unsupported};
    use VTol::{Exact, Psnr};
    let mut c = vec![
        // ---- H.264 ------------------------------------------------------------------------------
        case("mp4_h264_aac", "mp4_h264_aac.mp4", X264, AAC, Exact, Snr(55.0), Pass),
        case("mp4_h264_sar", "mp4_h264_sar.mp4", X264_SAR, AAC, Exact, Snr(55.0), Pass),
        case("mkv_h264_sar", "mkv_h264_sar.mkv", X264_SAR, AAC, Exact, Snr(55.0), Pass),
        case("ts_h264_sar", "ts_h264_sar.ts", X264_SAR, AAC, Exact, Snr(55.0), Pass),
        case("ts_hevc_sar", "ts_hevc_sar.ts", X265_SAR, AAC, Exact, Snr(55.0), Pass),
        case("mkv_hevc_sar", "mkv_hevc_sar.mkv", X265_SAR, AAC, Exact, Snr(55.0), Pass),
        case("mp4_hevc_sar", "mp4_hevc_sar.mp4", X265_SAR, AAC, Exact, Snr(55.0), Pass),
        case("avi_mpeg4_sar", "avi_mpeg4_sar.avi", MPEG4_SAR, PCM16, Psnr(45.0), Lossless, Pass),
        case("mp4_mpeg4_sar", "mp4_mpeg4_sar.mp4", MPEG4_SAR_MP4, AAC, Psnr(45.0), Snr(55.0), Pass),
        case("webm_vp9_sar", "webm_vp9_sar.webm", VP9_SAR, OPUS, Exact, Snr(45.0), Pass),
        case("mkv_h264_aac", "mkv_h264_aac.mkv", X264, AAC, Exact, Snr(55.0), Pass),
        case("mp4_h264_baseline_mp3", "mp4_h264_baseline_mp3.mp4", X264_BASE, MP3, Exact, Snr(55.0), Pass),
        case("mp4_h264_high10", "mp4_h264_high10.mp4", X264_HIGH10, AAC, Exact, Snr(55.0), Pass),
        case("mp4_h264_high422", "mp4_h264_high422.mp4", X264_422, AAC, Exact, Snr(55.0), Pass),
        case("mkv_h264_interlaced", "mkv_h264_interlaced.mkv", X264_INTERLACED, AAC, Exact, Snr(55.0), Pass),
        case("ts_h264_aac", "ts_h264_aac.ts", X264, AAC, Exact, Snr(55.0), Pass),
        case("flv_h264_aac", "flv_h264_aac.flv", X264, AAC, Exact, Snr(55.0), Pass),
        case("mov_h264_pcm", "mov_h264_pcm.mov", X264, PCM16, Exact, Lossless, Pass),
        // ---- HEVC -------------------------------------------------------------------------------
        case("mp4_hevc_aac", "mp4_hevc_aac.mp4", X265, AAC, Exact, Snr(55.0), Pass),
        case("mkv_hevc10_opus", "mkv_hevc10_opus.mkv", X265_10, OPUS, Exact, Snr(45.0), Pass),
        case("ts_hevc_aac", "ts_hevc_aac.ts", X265_MKV, AAC, Exact, Snr(55.0), Pass),
        // ---- VP9 / VP8 / AV1 --------------------------------------------------------------------
        case("webm_vp9_opus", "webm_vp9_opus.webm", VP9, OPUS, Exact, Snr(45.0), Pass),
        case("mkv_vp9_vorbis", "mkv_vp9_vorbis.mkv", VP9, VORBIS, Exact, Snr(55.0), Pass),
        case("webm_vp8_vorbis", "webm_vp8_vorbis.webm", VP8, VORBIS, Exact, Snr(55.0), Pass),
        case("webm_vp8_altref", "webm_vp8_altref.webm", VP8_ALTREF, OPUS, Exact, Snr(45.0), Pass),
        case("mkv_vp8_pcm", "mkv_vp8_pcm.mkv", VP8, PCM16, Exact, Lossless, Pass),
        case("mkv_av1_opus", "mkv_av1_opus.mkv", AV1, OPUS, Exact, Snr(45.0), Pass),
        case("mp4_av1_aac", "mp4_av1_aac.mp4", AV1, AAC, Exact, Snr(55.0), Pass),
        case("mkv_av1_10bit_opus", "mkv_av1_10bit_opus.mkv", AV1_10BIT, OPUS, Exact, Snr(45.0), Pass),
        case("mkv_av1_444_opus", "mkv_av1_444_opus.mkv", AV1_444, OPUS, Exact, Snr(45.0), Pass),
        case("mp4_av1_svt_aac", "mp4_av1_svt_aac.mp4", AV1_SVT, AAC, Exact, Snr(55.0), Pass),
        // ---- MPEG-1 / 2 / 4 and friends ---------------------------------------------------------
        case("avi_mpeg4_mp3", "avi_mpeg4_mp3.avi", MPEG4, MP3, Psnr(45.0), Snr(55.0), Pass),
        case("avi_mpeg4_pcm", "avi_mpeg4_pcm.avi", MPEG4, PCM16, Psnr(45.0), Lossless, Pass),
        case("avi_h264_ac3", "avi_h264_ac3.avi", X264, AC3, Exact, Snr(45.0), Pass),
        case("avi_h264_mp3", "avi_h264_mp3.avi", X264, MP3, Exact, Snr(55.0), Pass),
        case("ts_mpeg2_mp2", "ts_mpeg2_mp2.ts", MPEG2, MP2, Psnr(45.0), Snr(55.0), Pass),
        case("ts_mpeg2_ac3", "ts_mpeg2_ac3.ts", MPEG2, AC3, Psnr(45.0), Snr(45.0), Pass),
        case("ps_mpeg2_mp2", "ps_mpeg2_mp2.mpg", MPEG2, MP2, Psnr(45.0), Snr(55.0), Pass),
        case("ps_mpeg1_aspect", "ps_mpeg1_aspect.mpg", MPEG1_169, MP2, Psnr(45.0), Snr(55.0), Pass),
        case("ps_mpeg2_aspect", "ps_mpeg2_aspect.mpg", MPEG2_169, MP2, Psnr(45.0), Snr(55.0), Pass),
        case("ps_mpeg1_mp2", "ps_mpeg1_mp2.mpg", MPEG1, MP2, Psnr(45.0), Snr(55.0), Pass),
        case("mkv_mpeg2_ac3", "mkv_mpeg2_ac3.mkv", MPEG2, AC3, Psnr(45.0), Snr(45.0), Pass),
        case("mkv_h264_ac3", "mkv_h264_ac3.mkv", X264, AC3, Exact, Snr(45.0), Pass),
        case("mkv_h264_eac3", "mkv_h264_eac3.mkv", X264, EAC3, Exact, Snr(45.0), Pass),
        case("mp4_h264_ac3", "mp4_h264_ac3.mp4", X264, AC3, Exact, Snr(45.0), Pass),
        case("mov_prores_pcm", "mov_prores_pcm.mov", PRORES, PCM16, Psnr(60.0), Lossless, Pass),
        // ---- audio only -------------------------------------------------------------------------
        case("flac_16", "flac_16.flac", NONE, FLAC, Exact, Lossless, Pass),
        case("wav_s16", "wav_s16.wav", NONE, PCM16, Exact, Lossless, Pass),
        case("wav_f32", "wav_f32.wav", NONE, &["-c:a", "pcm_f32le"], Exact, Lossless, Pass),
        case("wav_s24", "wav_s24.wav", NONE, &["-c:a", "pcm_s24le"], Exact, Lossless, Pass),
        case("aiff_s16", "aiff_s16.aiff", NONE, &["-c:a", "pcm_s16be"], Exact, Lossless, Pass),
        case("mp3_cbr", "mp3_cbr.mp3", NONE, MP3, Exact, Snr(55.0), Pass),
        case("mp3_vbr", "mp3_vbr.mp3", NONE, &["-c:a", "libmp3lame", "-q:a", "2"], Exact, Snr(55.0), Pass),
        case("mp3_mono_22k", "mp3_mono_22k.mp3", NONE, &["-c:a", "libmp3lame", "-b:a", "64k", "-ar", "22050", "-ac", "1"], Exact, Snr(55.0), Pass),
        case("mp2_audio", "mp2_audio.mp2", NONE, MP2, Exact, Snr(55.0), Pass),
        case("ogg_vorbis", "ogg_vorbis.ogg", NONE, VORBIS, Exact, Snr(55.0), Pass),
        case("ogg_opus", "ogg_opus.opus", NONE, OPUS, Exact, Snr(45.0), Pass),
        case("m4a_aac", "m4a_aac.m4a", NONE, AAC, Exact, Snr(55.0), Pass),
        case("adts_aac", "adts_aac.aac", NONE, AAC, Exact, Snr(55.0), Pass),
        case("ac3_audio", "ac3_audio.ac3", NONE, AC3, Exact, Snr(45.0), Pass),
        case("eac3_audio", "eac3_audio.eac3", NONE, EAC3, Exact, Snr(45.0), Pass),
        case("mka_flac", "mka_flac.mka", NONE, FLAC, Exact, Lossless, Pass),
        // ---- second wave: more codecs and containers ---------------------------------------------
        case("alac_m4a", "alac_m4a.m4a", NONE, &["-c:a", "alac"], Exact, Lossless, Pass),
        case("mp4_h264_alac", "mp4_h264_alac.mp4", X264, &["-c:a", "alac"], Exact, Lossless, Pass),
        case("wav_mulaw", "wav_mulaw.wav", NONE, &["-c:a", "pcm_mulaw"], Exact, Lossless, Pass),
        case("wav_alaw", "wav_alaw.wav", NONE, &["-c:a", "pcm_alaw"], Exact, Lossless, Pass),
        case("wav_ima_adpcm", "wav_ima_adpcm.wav", NONE, &["-c:a", "adpcm_ima_wav"], Exact, Snr(60.0), Pass),
        case("wav_ms_adpcm", "wav_ms_adpcm.wav", NONE, &["-c:a", "adpcm_ms"], Exact, Snr(60.0), Pass),
        case("wav_u8", "wav_u8.wav", NONE, &["-c:a", "pcm_u8"], Exact, Lossless, Pass),
        case("wav_s32", "wav_s32.wav", NONE, &["-c:a", "pcm_s32le"], Exact, Lossless, Pass),
        case("wav_f64", "wav_f64.wav", NONE, &["-c:a", "pcm_f64le"], Exact, Lossless, Pass),
        case("au_s16", "au_s16.au", NONE, &["-c:a", "pcm_s16be"], Exact, Lossless, Pass),
        case("caf_pcm", "caf_pcm.caf", NONE, PCM16, Exact, Lossless, Pass),
        case("mov_pcm_s16be", "mov_pcm_s16be.mov", NONE, &["-c:a", "pcm_s16be"], Exact, Lossless, Pass),
        case("mov_pcm_s24le", "mov_pcm_s24le.mov", NONE, &["-c:a", "pcm_s24le"], Exact, Lossless, Pass),
        case("mov_pcm_s24be", "mov_pcm_s24be.mov", NONE, &["-c:a", "pcm_s24be"], Exact, Lossless, Pass),
        case("mov_pcm_f32le", "mov_pcm_f32le.mov", NONE, &["-c:a", "pcm_f32le"], Exact, Lossless, Pass),
        case("mov_pcm_f32be", "mov_pcm_f32be.mov", NONE, &["-c:a", "pcm_f32be"], Exact, Lossless, Pass),
        case("mov_pcm_s32le", "mov_pcm_s32le.mov", NONE, &["-c:a", "pcm_s32le"], Exact, Lossless, Pass),
        case("mov_pcm_s24le_96k", "mov_pcm_s24le_96k.mov", NONE, &["-c:a", "pcm_s24le", "-ar", "96000"], Exact, Lossless, Pass),
        case("mov_pcm_u8", "mov_pcm_u8.mov", NONE, &["-c:a", "pcm_u8"], Exact, Lossless, Pass),
        case("wav_ima_adpcm_mono", "wav_ima_adpcm_mono.wav", NONE, IMA_MONO, Exact, Snr(60.0), Pass),
        case("wav_ms_adpcm_mono", "wav_ms_adpcm_mono.wav", NONE, MSADPCM_MONO, Exact, Snr(60.0), Pass),
        case("avi_mpeg4_ima", "avi_mpeg4_ima.avi", MPEG4, IMA, Psnr(45.0), Snr(60.0), Pass),
        case("avi_mpeg4_msadpcm", "avi_mpeg4_msadpcm.avi", MPEG4, MSADPCM, Psnr(45.0), Snr(60.0), Pass),
        case("avi_mpeg4_ima_mono", "avi_mpeg4_ima_mono.avi", MPEG4, IMA_MONO, Psnr(45.0), Snr(60.0), Pass),
        case("tta_audio", "tta_audio.tta", NONE, &["-c:a", "tta"], Exact, Lossless, Pass),
        case("wv_audio", "wv_audio.wv", NONE, &["-c:a", "wavpack"], Exact, Lossless, Pass),
        case("tta_s16", "tta_s16.tta", NONE, TTA_S16, Exact, Lossless, Pass),
        case("tta_mono_22k", "tta_mono_22k.tta", NONE, TTA_MONO_22K, Exact, Lossless, Pass),
        case("tta_8k", "tta_8k.tta", NONE, TTA_8K, Exact, Lossless, Pass),
        case("tta_96k", "tta_96k.tta", NONE, TTA_96K, Exact, Lossless, Pass),
        case("tta_51", "tta_51.tta", NONE, TTA_51, Exact, Lossless, Pass),
        case("tta_id3", "tta_id3.tta", NONE, TTA_ID3, Exact, Lossless, Pass),
        case("wv_s16", "wv_s16.wv", NONE, WV_S16, Exact, Lossless, Pass),
        case("wv_u8", "wv_u8.wv", NONE, WV_U8, Exact, Lossless, Pass),
        case("wv_s32", "wv_s32.wv", NONE, WV_S32, Exact, Lossless, Pass),
        case("wv_mono", "wv_mono.wv", NONE, WV_MONO, Exact, Lossless, Pass),
        case("wv_51", "wv_51.wv", NONE, WV_51, Exact, Lossless, Pass),
        case("wv_96k_s32", "wv_96k_s32.wv", NONE, WV_96K_S32, Exact, Lossless, Pass),
        case("wv_level0", "wv_level0.wv", NONE, WV_LEVEL0, Exact, Lossless, Pass),
        case("wv_level8", "wv_level8.wv", NONE, WV_LEVEL8, Exact, Lossless, Pass),
        case("wv_level2", "wv_level2.wv", NONE, WV_LEVEL2, Exact, Lossless, Pass),
        case("wv_level4", "wv_level4.wv", NONE, WV_LEVEL4, Exact, Lossless, Pass),
        case("wv_level6", "wv_level6.wv", NONE, WV_LEVEL6, Exact, Lossless, Pass),
        case("wv_level8_mono", "wv_level8_mono.wv", NONE, WV_LEVEL8_MONO, Exact, Lossless, Pass),
        case("wv_level8_51", "wv_level8_51.wv", NONE, WV_LEVEL8_51, Exact, Lossless, Pass),
        case("wv_level8_s32", "wv_level8_s32.wv", NONE, WV_LEVEL8_S32, Exact, Lossless, Pass),
        case("wv_level8_u8", "wv_level8_u8.wv", NONE, WV_LEVEL8_U8, Exact, Lossless, Pass),
        case("wv_nojoint", "wv_nojoint.wv", NONE, WV_NOJOINT, Exact, Lossless, Pass),
        case("wv_tagged", "wv_tagged.wv", NONE, WV_TAGGED, Exact, Lossless, Pass),
        case("dts_audio", "dts_audio.dts", NONE, DTS, Exact, Snr(100.0), Pass),
        case("dts_mono_32k", "dts_mono_32k.dts", NONE, DTS_MONO_32K, Exact, Snr(100.0), Pass),
        case("dts_44k", "dts_44k.dts", NONE, DTS_44K, Exact, Snr(100.0), Pass),
        case("dts_quad", "dts_quad.dts", NONE, DTS_QUAD, Exact, Snr(100.0), Pass),
        case("dts_50", "dts_50.dts", NONE, DTS_50, Exact, Snr(100.0), Pass),
        case("dts_51", "dts_51.dts", NONE, DTS_51, Exact, Snr(100.0), Pass),
        case("mkv_h264_dts", "mkv_h264_dts.mkv", X264, DTS, Exact, Snr(100.0), Pass),
        case("avi_h264_dts", "avi_h264_dts.avi", X264, DTS, Exact, Snr(100.0), Pass),
        case("mp4_h264_dts", "mp4_h264_dts.mp4", X264, DTS, Exact, Snr(100.0), Pass),
        case("mov_h264_dts", "mov_h264_dts.mov", X264, DTS, Exact, Snr(100.0), Pass),
        case("ts_h264_dts", "ts_h264_dts.ts", X264, DTS, Exact, Snr(100.0), Pass),
        case("mkv_dts_51", "mkv_dts_51.mkv", X264, DTS_51, Exact, Snr(100.0), Pass),
        case("mka_opus", "mka_opus.mka", NONE, OPUS, Exact, Snr(45.0), Pass),
        case("mka_vorbis", "mka_vorbis.mka", NONE, VORBIS, Exact, Snr(55.0), Pass),
        case("mka_mp3", "mka_mp3.mka", NONE, MP3, Exact, Snr(55.0), Pass),
        case("oga_flac", "oga_flac.oga", NONE, FLAC, Exact, Lossless, Pass),
        // Speex: oxideav-speex is a pure-Rust re-implementation and not bit-exact with libspeex. Outside a few
        // short bursts (a low-frequency resonance of the synthesis filter, 2-4 % of full scale, in ~15 % of the
        // frames) it matches to 60-70 dB; the thresholds below are the measured whole-file SNR minus ~3 dB.
        case("ogg_speex", "ogg_speex.spx", NONE, &["-c:a", "libspeex", "-ar", "16000"], Exact, Snr(40.0), Pass),
        case("ogg_speex_nb_mono", "ogg_speex_nb_mono.spx", NONE, SPX_NB_MONO, Exact, Snr(37.0), Pass),
        case("ogg_speex_nb_stereo", "ogg_speex_nb_stereo.spx", NONE, SPX_NB_STEREO, Exact, Snr(37.0), Pass),
        case("ogg_speex_wb_mono", "ogg_speex_wb_mono.spx", NONE, SPX_WB_MONO, Exact, Snr(40.0), Pass),
        case("ogg_speex_uwb_mono", "ogg_speex_uwb_mono.spx", NONE, SPX_UWB_MONO, Exact, Snr(40.0), Pass),
        case("ogg_speex_wb_q10", "ogg_speex_wb_q10.spx", NONE, SPX_WB_Q10, Exact, Snr(38.0), Pass),
        case("ogg_speex_nb_q2", "ogg_speex_nb_q2.spx", NONE, SPX_NB_Q2, Exact, Snr(37.0), Pass),
        case("ogg_speex_fpp4", "ogg_speex_fpp4.spx", NONE, SPX_FPP4, Exact, Snr(40.0), Pass),
        // DTX (`nb=0`) emits libspeex-compatible comfort noise (~0.035 RMS), whereas FFmpeg's built-in
        // `speex` decoder outputs silence on `nb=0`; that alone caps whole-file SNR at ~27 dB here
        // (active segments match at 49-71 dB).
        case("ogg_speex_vbr_dtx", "ogg_speex_vbr_dtx.spx", NONE, SPX_VBR_DTX, Exact, Snr(24.0), Pass),
        case("mp4_h264_opus", "mp4_h264_opus.mp4", X264, OPUS, Exact, Snr(45.0), Pass),
        case("mp4_vp9_opus", "mp4_vp9_opus.mp4", VP9, OPUS, Exact, Snr(45.0), Pass),
        case("flv_h264_mp3", "flv_h264_mp3.flv", X264, MP3, Exact, Snr(55.0), Pass),
        // FLV: Sorenson Spark (FLV1) and Screen Video have no decoder in the engine: refused, never garbled.
        case("flv_flv1_mp3", "flv_flv1_mp3.flv", FLV1, MP3, Exact, Snr(55.0), Unsupported),
        case("flv_flashsv_aac", "flv_flashsv_aac.flv", FLASHSV, AAC, Exact, Snr(55.0), Unsupported),
        case("flv_h264_pcm16", "flv_h264_pcm16.flv", X264, PCM16_44K, Exact, Lossless, Pass),
        case("flv_h264_pcm8_mono22", "flv_h264_pcm8_mono22.flv", X264, PCM8_MONO22, Exact, Lossless, Pass),
        case("flv_h264_alaw", "flv_h264_alaw.flv", X264, ALAW_8K, Exact, Lossless, Pass),
        case("flv_h264_mulaw", "flv_h264_mulaw.flv", X264, MULAW_8K, Exact, Lossless, Pass),
        case("flv_h264_aac_mono48", "flv_h264_aac_mono48.flv", X264, AAC_MONO48, Exact, Snr(55.0), Pass),
        case("flv_h264_only", "flv_h264_only.flv", X264, NONE, Exact, Lossless, Pass),
        case("flv_aac_only", "flv_aac_only.flv", NONE, AAC, Exact, Snr(55.0), Pass),
        case("flv_mp3_mono22_only", "flv_mp3_mono22_only.flv", NONE, MP3_MONO22, Exact, Snr(55.0), Pass),
        case("flv_hevc_aac", "flv_hevc_aac.flv", X265_MKV, AAC, Exact, Snr(55.0), Pass),
        case("flv_vp9_aac", "flv_vp9_aac.flv", VP9, AAC, Exact, Snr(55.0), Pass),
        case("flv_av1_aac", "flv_av1_aac.flv", AV1_SVT, AAC, Exact, Snr(55.0), Pass),
        case("ts_h264_ac3", "ts_h264_ac3.ts", X264, AC3, Exact, Snr(45.0), Pass),
        case("ts_h264_mp2", "ts_h264_mp2.ts", X264, MP2, Exact, Snr(55.0), Pass),
        case("m2ts_h264_ac3", "m2ts_h264_ac3.m2ts", X264, AC3, Exact, Snr(45.0), Pass),
        case("mp4_mpeg4_aac", "mp4_mpeg4_aac.mp4", MPEG4_PLAIN, AAC, Psnr(45.0), Snr(55.0), Pass),
        case("mkv_mpeg4_mp3", "mkv_mpeg4_mp3.mkv", MPEG4_PLAIN, MP3, Psnr(45.0), Snr(55.0), Pass),
        case("avi_mjpeg_pcm", "avi_mjpeg_pcm.avi", MJPEG, PCM16, Psnr(26.0), Lossless, Pass),
        case("mov_mjpeg_pcm", "mov_mjpeg_pcm.mov", MJPEG, PCM16, Psnr(26.0), Lossless, Pass),
        case("mkv_mjpeg_flac", "mkv_mjpeg_flac.mkv", MJPEG, FLAC, Psnr(26.0), Lossless, Pass),
        case("avi_huffyuv_pcm", "avi_huffyuv_pcm.avi", HUFFYUV, PCM16, Exact, Lossless, Pass),
        case("mkv_ffv1_flac", "mkv_ffv1_flac.mkv", FFV1, FLAC, Exact, Lossless, Pass),
        case("avi_utvideo_pcm", "avi_utvideo_pcm.avi", UTVIDEO, PCM16, Exact, Lossless, Pass),
        case("avi_rawvideo_pcm", "avi_rawvideo_pcm.avi", RAWVIDEO, PCM16, Exact, Lossless, Pass),
        case("mkv_rawvideo_pcm", "mkv_rawvideo_pcm.mkv", RAWVIDEO, PCM16, Exact, Lossless, Pass),
        case("avi_rawyuyv_pcm", "avi_rawyuyv_pcm.avi", RAW_YUYV, PCM16, Exact, Lossless, Pass),
        case("avi_rawuyvy_pcm", "avi_rawuyvy_pcm.avi", RAW_UYVY, PCM16, Exact, Lossless, Pass),
        case("avi_rawnv12_pcm", "avi_rawnv12_pcm.avi", RAW_NV12, PCM16, Exact, Lossless, Pass),
        case("avi_rawgray_pcm", "avi_rawgray_pcm.avi", RAW_GRAY, PCM16, Exact, Lossless, Pass),
        case("avi_rawbgr24_pcm", "avi_rawbgr24_pcm.avi", RAW_BGR24, PCM16, Exact, Lossless, Pass),
        case("avi_rawbgra_pcm", "avi_rawbgra_pcm.avi", RAW_BGRA, PCM16, Exact, Lossless, Pass),
        case("mov_rawuyvy_pcm", "mov_rawuyvy_pcm.mov", RAW_UYVY, PCM16, Exact, Lossless, Pass),
        case("mov_rawyuyv_pcm", "mov_rawyuyv_pcm.mov", RAW_YUYV, PCM16, Exact, Lossless, Pass),
        case("avi_msmpeg4_mp3", "avi_msmpeg4_mp3.avi", MSMPEG4, MP3, Psnr(55.0), Snr(55.0), Pass),
        case("avi_msvideo1_pcm", "avi_msvideo1_pcm.avi", MSVIDEO1, PCM16, Exact, Lossless, Pass),
        case("ivf_vp8", "ivf_vp8.ivf", VP8, NONE, Exact, Lossless, Pass),
        case("ivf_vp9", "ivf_vp9.ivf", VP9, NONE, Exact, Lossless, Pass),
        case("ivf_av1", "ivf_av1.ivf", AV1, NONE, Exact, Lossless, Pass),
        case("mov_qtrle_pcm", "mov_qtrle_pcm.mov", QTRLE, PCM16, Exact, Lossless, Pass),
        case("mov_qtrle_argb_pcm", "mov_qtrle_argb_pcm.mov", QTRLE_ARGB, PCM16, Exact, Lossless, Pass),
        case("mov_qtrle_555_pcm", "mov_qtrle_555_pcm.mov", QTRLE_555, PCM16, Exact, Lossless, Pass),
        case("mov_cinepak_pcm", "mov_cinepak_pcm.mov", CINEPAK, PCM16, Exact, Lossless, Pass),
        case("gp3_h263_aac", "3gp_h263_aac.3gp", H263_CIF, AAC, Psnr(55.0), Snr(55.0), Pass),
        case("gif_anim", "gif_anim.gif", GIF, NONE, Exact, Lossless, Pass),
        case("gif_full_frames", "gif_full_frames.gif", GIF_FULL, NONE, Exact, Lossless, Pass),
        case("gif_local_palette_ff", "gif_local_palette_ff.gif", GIF_LOCAL_PAL, NONE, Exact, Lossless, Pass),
        // Built by tests/fixtures/make_gifs.py: sub-rectangles, transparency, every disposal method, local
        // palettes, no global palette, interlacing, delays of 0 and 1 (read as 10).
        case("gif_keep_small", "gif_keep_small.gif", GIF, NONE, Exact, Lossless, Pass),
        case("gif_dispose_bg", "gif_dispose_bg.gif", GIF, NONE, Exact, Lossless, Pass),
        case("gif_dispose_prev", "gif_dispose_prev.gif", GIF, NONE, Exact, Lossless, Pass),
        case("gif_local_palettes", "gif_local_palettes.gif", GIF, NONE, Exact, Lossless, Pass),
        case("gif_interlaced", "gif_interlaced.gif", GIF, NONE, Exact, Lossless, Pass),
        case("gif_no_gct", "gif_no_gct.gif", GIF, NONE, Exact, Lossless, Pass),
        case("webm_vp9_10bit_opus", "webm_vp9_10bit_opus.webm", VP9_10, OPUS, Exact, Snr(45.0), Pass),
        // Neither rff nor rust_h265 decode HEVC 4:2:2 and neither rff nor rust_h264 decode H.264 4:4:4: refused by name.
        case("mkv_hevc_422_10_opus", "mkv_hevc_422_10_opus.mkv", X265_422_10, OPUS, Exact, Snr(45.0), Unsupported),
        case("mp4_h264_444_aac", "mp4_h264_444_aac.mp4", X264_444, AAC, Exact, Snr(55.0), Unsupported),
        case("mp4_frag_h264_aac", "mp4_frag_h264_aac.mp4", X264, AAC, Exact, Snr(55.0), Pass),
        case("mp4_frag_delay_h264_aac", "mp4_frag_delay_h264_aac.mp4", X264, AAC, Exact, Snr(55.0), Pass),
        case("mp4_frag_sepmoof_h264_aac", "mp4_frag_sepmoof_h264_aac.mp4", X264, AAC, Exact, Snr(55.0), Pass),
        case("mp4_frag_oldbase_h264_aac", "mp4_frag_oldbase_h264_aac.mp4", X264, AAC, Exact, Snr(55.0), Pass),
        case("mp4_frag_hevc_opus", "mp4_frag_hevc_opus.mp4", X265, OPUS, Exact, Snr(45.0), Pass),
        case("mp4_frag_aac_only", "mp4_frag_aac_only.m4a", NONE, AAC, Exact, Snr(55.0), Pass),
        case("mp4_frag_vp9_opus", "mp4_frag_vp9_opus.mp4", VP9, OPUS, Exact, Snr(45.0), Pass),
        case("mp4_frag_av1_aac", "mp4_frag_av1_aac.mp4", AV1, AAC, Exact, Snr(55.0), Pass),
        case("mkv_live_h264_aac", "mkv_live_h264_aac.mkv", X264, AAC, Exact, Snr(55.0), Pass),
        // ---- files VLC plays and no pure-Rust decoder here does: must be refused cleanly ---------
        case("ogv_theora_vorbis", "ogv_theora_vorbis.ogv", THEORA, VORBIS, Exact, Snr(55.0), Unsupported),
        case("asf_wmv2_wmav2", "asf_wmv2_wmav2.wmv", WMV2, &["-c:a", "wmav2", "-b:a", "128k"], Exact, Snr(45.0), Unsupported),
    ];
    // The two cases above carry their own muxer arguments when needed.
    for x in &mut c {
        // RGB and palette codecs: the engine hands out RGBA, so the reference is converted to RGBA by ffmpeg.
        if matches!(
            x.name,
            "avi_mjpeg_pcm" | "mov_mjpeg_pcm" | "mkv_mjpeg_flac" | "avi_msvideo1_pcm" | "mov_qtrle_pcm" | "mov_qtrle_argb_pcm" | "mov_qtrle_555_pcm" | "mov_cinepak_pcm"
        ) || x.name.starts_with("gif_")
        {
            x.rpix = Some("rgba");
        }
        match x.name {
            // Packed and semi-planar YUV comes out as planes.
            "avi_rawyuyv_pcm" | "avi_rawuyvy_pcm" | "mov_rawuyvy_pcm" | "mov_rawyuyv_pcm" => x.rpix = Some("yuv422p"),
            "avi_rawnv12_pcm" => x.rpix = Some("yuv420p"),
            "avi_rawbgr24_pcm" => x.rpix = Some("rgb24"),
            "avi_rawbgra_pcm" => x.rpix = Some("rgba"),
            _ => {}
        }
        if x.file.ends_with(".mpg") && x.name.starts_with("ps_mpeg1") {
            x.m = &["-f", "mpeg"];
        } else if x.file.ends_with(".mpg") {
            x.m = &["-f", "vob"];
        } else if x.name.starts_with("ogg_speex") {
            // Cold start of the CELP memories after a seek (measured 15-42 dB over the 2.5 s that remain).
            x.seek_snr = Some(12.0);
        } else if x.name == "mp4_frag_h264_aac" || x.name == "mp4_frag_hevc_opus" || x.name == "mp4_frag_aac_only" || x.name == "mp4_frag_vp9_opus" || x.name == "mp4_frag_av1_aac"
        {
            // CMAF flavour: negative composition offsets, so video and audio both start at 0.
            x.m = &["-movflags", "frag_keyframe+empty_moov+default_base_moof+negative_cts_offsets"];
        } else if x.name == "mp4_frag_delay_h264_aac" {
            // FFmpeg's default flavour: the video is delayed by its B-frames and the first AAC packet is stretched
            // to cover the delay, so the audio has a hole of 2816 samples that a contiguous decode does not have.
            x.m = &["-movflags", "frag_keyframe+empty_moov+default_base_moof"];
            x.ts_tol_ms = 80.0;
        } else if x.name == "mp4_frag_sepmoof_h264_aac" {
            x.m = &["-movflags", "frag_keyframe+empty_moov+default_base_moof+negative_cts_offsets+separate_moof"];
        } else if x.name == "mp4_frag_oldbase_h264_aac" {
            // No default-base-is-moof: the track fragments carry an explicit base data offset.
            x.m = &["-movflags", "frag_keyframe+empty_moov+negative_cts_offsets"];
        } else if x.name == "mkv_live_h264_aac" {
            x.m = &["-live", "1"];
        } else if x.name == "m2ts_h264_ac3" {
            x.m = &["-f", "mpegts", "-mpegts_m2ts_mode", "1"];
        } else if x.name == "caf_pcm" {
            x.m = &["-f", "caf"];
        }
    }
    c
}

// =================================================================================================
// Tools: generation and reference decode
// =================================================================================================

fn media_dir() -> PathBuf {
    let d = match std::env::var_os("REAL_MEDIA_DIR") {
        Some(p) => PathBuf::from(p),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-media-real"),
    };
    std::fs::create_dir_all(&d).expect("create media dir");
    d
}

fn tool_ok(name: &str) -> bool {
    Command::new(name).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn tools_available() -> bool {
    tool_ok("ffmpeg") && tool_ok("ffprobe")
}

fn capture(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let out = cmd.stdin(Stdio::null()).output().map_err(|e| format!("cannot start {:?}: {e}", cmd.get_program()))?;
    if !out.status.success() {
        return Err(format!("{:?} failed: {}", cmd.get_program(), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

fn generate(c: &Case) -> Result<PathBuf, String> {
    let dir = media_dir();
    let out = dir.join(c.file);
    if out.metadata().is_ok_and(|m| m.len() > 0) {
        return Ok(out);
    }
    // Files ffmpeg cannot write are kept as small fixtures (see tests/fixtures/make_gifs.py).
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(c.file);
    if fixture.is_file() {
        std::fs::copy(&fixture, &out).map_err(|e| e.to_string())?;
        return Ok(out);
    }
    let tmp = dir.join(format!("tmp_{}", c.file));
    let _ = std::fs::remove_file(&tmp);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if !c.v.is_empty() {
        cmd.args(["-f", "lavfi", "-i", VSRC]);
    }
    if !c.a.is_empty() {
        cmd.args(["-f", "lavfi", "-i", ASRC]);
    }
    cmd.args(c.v).args(c.a).args(c.m);
    if matches!(c.file.rsplit('.').next(), Some("mp4" | "mov" | "m4a")) {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.arg(&tmp);
    capture(&mut cmd).map_err(|e| format!("generation of {} failed: {e}", c.file))?;
    std::fs::rename(&tmp, &out).map_err(|e| e.to_string())?;
    Ok(out)
}

struct RefVideo {
    pix: String,
    w: usize,
    h: usize,
    frames: Vec<Vec<u8>>,
    pts: Vec<f64>,
    /// Sample aspect ratio of the first decoded picture (`0:1`, unknown, is 1:1).
    sar: (i64, i64),
}

/// `(plane width, plane height, bytes per sample)` of every plane of a pixel format.
fn plane_layout(pix: &str, w: usize, h: usize) -> Result<Vec<(usize, usize, usize)>, String> {
    // Packed formats: one plane whose "sample" is a whole pixel.
    match pix {
        "rgba" | "bgra" | "argb" | "abgr" => return Ok(vec![(w, h, 4)]),
        "rgb24" | "bgr24" => return Ok(vec![(w, h, 3)]),
        "gray" | "gray8" => return Ok(vec![(w, h, 1)]),
        _ => {}
    }
    let bps = if pix.contains("10") || pix.contains("12") || pix.contains("16") { 2 } else { 1 };
    let base = pix.trim_start_matches("yuvj").trim_start_matches("yuv");
    let (cw, ch) = if base.starts_with("420") {
        (w.div_ceil(2), h.div_ceil(2))
    } else if base.starts_with("422") {
        (w.div_ceil(2), h)
    } else if base.starts_with("444") {
        (w, h)
    } else {
        return Err(format!("unsupported pixel format {pix} in the test harness"));
    };
    Ok(vec![(w, h, bps), (cw, ch, bps), (cw, ch, bps)])
}

/// `key=value` lines of an `ffprobe -show_entries` run (ffprobe prints fields in its own order, not
/// the requested one, so positional parsing is wrong).
fn probe_kv(path: &Path, select: &str, entries: &str) -> Result<std::collections::HashMap<String, String>, String> {
    let out = capture(Command::new("ffprobe").args(["-v", "error", "-select_streams", select, "-show_entries", entries, "-of", "default=noprint_wrappers=1"]).arg(path))?;
    Ok(String::from_utf8_lossy(&out).lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())).collect())
}

fn probe_video(path: &Path) -> Result<Option<(String, usize, usize)>, String> {
    let kv = probe_kv(path, "v:0", "stream=pix_fmt,width,height")?;
    if kv.is_empty() {
        return Ok(None);
    }
    let get = |k: &str| kv.get(k).cloned().ok_or_else(|| format!("ffprobe gave no {k}"));
    Ok(Some((get("pix_fmt")?, get("width")?.parse().map_err(|_| "bad width")?, get("height")?.parse().map_err(|_| "bad height")?)))
}

fn reference_video(path: &Path, force_pix: Option<&str>) -> Result<Option<RefVideo>, String> {
    let Some((native, w, h)) = probe_video(path)? else { return Ok(None) };
    let pix = force_pix.map_or(native, str::to_owned);
    let layout = plane_layout(&pix, w, h)?;
    let frame_bytes: usize = layout.iter().map(|(pw, ph, b)| pw * ph * b).sum();
    let raw = capture(Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-map", "0:v:0", "-fps_mode", "passthrough", "-pix_fmt", &pix, "-f", "rawvideo", "-"]))?;
    if raw.len() % frame_bytes != 0 {
        return Err(format!("reference rawvideo size {} is not a multiple of {frame_bytes}", raw.len()));
    }
    let frames: Vec<Vec<u8>> = raw.chunks(frame_bytes).map(<[u8]>::to_vec).collect();
    let md5 = capture(Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-map", "0:v:0", "-fps_mode", "passthrough", "-f", "framemd5", "-"]))?;
    let text = String::from_utf8_lossy(&md5).into_owned();
    let mut tb = 1.0_f64;
    let mut pts = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#tb 0:") {
            let (n, d) = rest.trim().split_once('/').ok_or("bad #tb")?;
            tb = n.trim().parse::<f64>().map_err(|_| "bad tb")? / d.trim().parse::<f64>().map_err(|_| "bad tb")?;
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            pts.push(f.get(2).ok_or("bad framemd5 line")?.parse::<f64>().map_err(|_| "bad pts")? * tb);
        }
    }
    if pts.len() != frames.len() {
        return Err(format!("reference: {} frames but {} timestamps", frames.len(), pts.len()));
    }
    let sar_text = capture(
        Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "frame=sample_aspect_ratio", "-read_intervals", "%+#1", "-of", "csv=p=0"])
            .arg(path),
    )
    .unwrap_or_default();
    let sar = String::from_utf8_lossy(&sar_text)
        .lines()
        .next()
        .and_then(|l| l.trim().trim_end_matches(',').split_once(':'))
        .and_then(|(n, d)| Some((n.parse::<i64>().ok()?, d.parse::<i64>().ok()?)))
        .filter(|&(n, d)| n > 0 && d > 0)
        .unwrap_or((1, 1));
    Ok(Some(RefVideo { pix, w, h, frames, pts, sar }))
}

struct RefAudio {
    rate: u32,
    ch: usize,
    samples: Vec<f32>,
    /// Time (seconds, ffmpeg's timeline: starts at 0, encoder delay already trimmed) of the first sample.
    first_pts: f64,
}

fn reference_audio(path: &Path) -> Result<Option<RefAudio>, String> {
    let kv = probe_kv(path, "a:0", "stream=codec_name,sample_rate,channels")?;
    if kv.is_empty() {
        return Ok(None);
    }
    let codec = kv.get("codec_name").map(String::as_str).unwrap_or("");
    let rate: u32 = kv.get("sample_rate").ok_or("ffprobe gave no sample_rate")?.parse().map_err(|_| "bad rate")?;
    let ch: usize = kv.get("channels").ok_or("ffprobe gave no channels")?.parse().map_err(|_| "bad channels")?;
    let raw = capture(Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-map", "0:a:0", "-f", "f32le", "-c:a", "pcm_f32le", "-"]))?;
    let mut samples: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
    if codec == "speex" {
        for s in &mut samples {
            *s = s.clamp(-1.0, 1.0);
        }
    }
    // Where ffmpeg puts the first sample on its timeline (frame timestamps of the decoded stream).
    let fm = capture(Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-map", "0:a:0", "-f", "framemd5", "-"]))?;
    let text = String::from_utf8_lossy(&fm).into_owned();
    let mut tb = 1.0 / f64::from(rate);
    let mut first_pts = 0.0;
    let mut got = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#tb 0:") {
            if let Some((n, d)) = rest.trim().split_once('/') {
                tb = n.trim().parse::<f64>().unwrap_or(1.0) / d.trim().parse::<f64>().unwrap_or(f64::from(rate));
            }
        } else if !got && !line.starts_with('#') && !line.trim().is_empty() {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            first_pts = f.get(2).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) * tb;
            got = true;
        }
    }
    Ok(Some(RefAudio { rate, ch, samples, first_pts }))
}

// =================================================================================================
// The engine side: the exact code path of the player
// =================================================================================================

struct EngVideo {
    pix: String,
    /// Sample aspect ratio of the first picture.
    sar: (i32, i32),
    /// `(timestamp in seconds, packed planes)` in the order the decoder returned them.
    frames: Vec<(Option<f64>, Vec<u8>)>,
}

struct EngAudio {
    rate: u32,
    ch: usize,
    samples: Vec<f32>,
    /// Timestamp (seconds) of the first frame, when the decoder gives one.
    first_pts: Option<f64>,
}

#[derive(Default)]
struct EngOut {
    video: Option<EngVideo>,
    audio: Option<EngAudio>,
    /// Errors the engine reported while opening or decoding a stream.
    errors: Vec<String>,
    /// Container start time (seconds): raw timestamps are `media time + start`.
    start: f64,
}

fn pack_frame(f: &media_player_400_engine::frame::RawVideoFrame) -> Vec<u8> {
    let name = f.format().name();
    let bps = match name {
        "rgba" => 4,
        "rgb24" => 3,
        _ if name.contains("10") || name.contains("12") || name.contains("16") => 2,
        _ => 1,
    };
    let mut out = Vec::new();
    for i in 0..f.planes_count() {
        let row = f.plane_width(i) as usize * bps;
        let stride = f.stride(i);
        let data = f.data(i);
        for y in 0..f.plane_height(i) as usize {
            out.extend_from_slice(&data[y * stride..y * stride + row]);
        }
    }
    out
}

/// Opens `path` and decodes the first video and the first audio stream to the end.
/// `seek_to`: seek first (container time, seconds) and decode from there.
fn engine_decode(path: &Path, seek_to: Option<f64>) -> Result<EngOut, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut input = open_container(path.to_str().ok_or("non UTF-8 path")?, stop).map_err(|e| format!("open: {e}"))?;
    let vi = input.streams.iter().find(|s| s.kind == MediaKind::Video && !s.is_cover_art).map(|s| s.index);
    let ai = input.streams.iter().find(|s| s.kind == MediaKind::Audio).map(|s| s.index);
    let mut out = EngOut::default();

    let mut vdec = None;
    let mut vtb = 0.0;
    if let Some(i) = vi {
        let s = input.stream(i).expect("stream").clone();
        vtb = s.time_base_sec();
        match VideoDecoder::new(&s) {
            Ok(d) => vdec = Some(d),
            Err(e) => out.errors.push(format!("video: {e}")),
        }
    }
    let mut adec = None;
    let mut atb = 0.0;
    if let Some(i) = ai {
        let s = input.stream(i).expect("stream").clone();
        atb = s.time_base_sec();
        match AudioDecoder::new(&s) {
            Ok(d) => adec = Some(d),
            Err(e) => out.errors.push(format!("audio: {e}")),
        }
    }
    if vdec.is_none() && adec.is_none() {
        return Err(format!("no decodable stream ({})", out.errors.join("; ")));
    }
    let keep: Vec<usize> = [vdec.as_ref().and(vi), adec.as_ref().and(ai)].into_iter().flatten().collect();
    input.discard_except(&keep);
    out.start = input.start_time;
    if let Some(t) = seek_to {
        // `seek_to` is media time; the container works in container time.
        input.seek_seconds(t + input.start_time).map_err(|e| format!("seek: {e}"))?;
    }

    let mut vout: Vec<(Option<f64>, Vec<u8>)> = Vec::new();
    let mut vpix = String::new();
    let vsar = std::cell::Cell::new(None::<(i32, i32)>);
    let mut aout: Vec<f32> = Vec::new();
    let (mut arate, mut ach, mut afirst) = (0_u32, 0_usize, None);

    let drain_v = |dec: &mut VideoDecoder, vout: &mut Vec<(Option<f64>, Vec<u8>)>, vpix: &mut String| {
        while let Some(f) = dec.receive_frame() {
            *vpix = f.format().name().to_owned();
            if vsar.get().is_none() {
                vsar.set(Some(f.aspect_ratio()));
            }
            vout.push((f.pts().map(|p| p as f64 * vtb), pack_frame(&f)));
        }
    };
    let drain_a = |dec: &mut AudioDecoder, aout: &mut Vec<f32>, arate: &mut u32, ach: &mut usize, afirst: &mut Option<f64>| {
        while let Some(f) = dec.receive_frame() {
            if aout.is_empty() {
                *afirst = f.pts.map(|p| p as f64 * atb);
            }
            *arate = f.sample_rate;
            *ach = usize::from(f.channels);
            aout.extend_from_slice(&f.samples);
        }
    };

    while let Some(pkt) = input.read_packet() {
        if Some(pkt.stream()) == vi {
            if let Some(d) = vdec.as_mut() {
                if let Err(e) = d.send_packet(&pkt) {
                    out.errors.push(format!("video packet: {e}"));
                }
                drain_v(d, &mut vout, &mut vpix);
            }
        } else if Some(pkt.stream()) == ai
            && let Some(d) = adec.as_mut()
        {
            if let Err(e) = d.send_packet(&pkt) {
                out.errors.push(format!("audio packet: {e}"));
            }
            drain_a(d, &mut aout, &mut arate, &mut ach, &mut afirst);
        }
    }
    if let Some(d) = vdec.as_mut() {
        let _ = d.send_eof();
        drain_v(d, &mut vout, &mut vpix);
    }
    if let Some(d) = adec.as_mut() {
        let _ = d.send_eof();
        drain_a(d, &mut aout, &mut arate, &mut ach, &mut afirst);
    }
    if vdec.is_some() {
        out.video = Some(EngVideo { pix: vpix, sar: vsar.get().unwrap_or((1, 1)), frames: vout });
    }
    if adec.is_some() {
        out.audio = Some(EngAudio { rate: arate, ch: ach, samples: aout, first_pts: afirst });
    }
    Ok(out)
}

/// Runs `engine_decode` on its own thread with a watchdog and turns panics into errors, so that a
/// hang or a crash is reported as a failure of that one file.
fn guarded_decode(path: &Path, seek_to: Option<f64>) -> Result<EngOut, String> {
    let (tx, rx) = mpsc::channel();
    let p = path.to_owned();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine_decode(&p, seek_to)));
        let _ = tx.send(match r {
            Ok(r) => r,
            Err(e) => Err(format!("PANIC: {}", e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned())).unwrap_or_default())),
        });
    });
    rx.recv_timeout(Duration::from_secs(120)).unwrap_or_else(|_| Err("HANG: no result after 120 s".into()))
}

// =================================================================================================
// Comparison
// =================================================================================================

struct VideoVerdict {
    frames_ref: usize,
    frames_eng: usize,
    exact: usize,
    min_psnr: f64,
    max_pts_err_ms: f64,
    /// Engine media time (raw timestamp minus the container start) of the first frame minus the
    /// reference's, in ms: how far the engine's timeline is from ffmpeg's.
    timeline_off_ms: f64,
    out_of_order: bool,
    problems: Vec<String>,
}

fn psnr(a: &[u8], b: &[u8], bps: usize, bits: u32) -> f64 {
    let n = a.len().min(b.len()) / bps;
    let mut se = 0.0_f64;
    for i in 0..n {
        let (x, y) = if bps == 2 {
            (f64::from(u16::from_le_bytes([a[2 * i], a[2 * i + 1]])), f64::from(u16::from_le_bytes([b[2 * i], b[2 * i + 1]])))
        } else {
            (f64::from(a[i]), f64::from(b[i]))
        };
        se += (x - y) * (x - y);
    }
    if se == 0.0 {
        return f64::INFINITY;
    }
    let peak = f64::from((1_u32 << bits) - 1);
    10.0 * (peak * peak / (se / n as f64)).log10()
}

fn canon(p: &str) -> String {
    p.replace("yuvj", "yuv")
}

/// `abs_limit_ms` bounds the offset of the first frame from ffmpeg's. ffmpeg's command line shifts every
/// stream by the earliest start time of the *file* (B-frame streams without DTS, FLV, MKV...), which is not a
/// property of the video stream: so when an audio stream exists the absolute limit is only a gross-error
/// guard and the real criterion is the audio/video skew relative to the reference's own.
fn compare_video(r: &RefVideo, e: &EngVideo, tol: VTol, only_from: Option<f64>, start: f64, abs_limit_ms: f64) -> VideoVerdict {
    let mut v = VideoVerdict {
        frames_ref: 0,
        frames_eng: e.frames.len(),
        exact: 0,
        min_psnr: f64::INFINITY,
        max_pts_err_ms: 0.0,
        timeline_off_ms: 0.0,
        out_of_order: false,
        problems: vec![],
    };
    // The sample aspect ratio is part of what the picture shows: a stretched picture is a wrong picture.
    let es = if e.sar.0 > 0 && e.sar.1 > 0 { (i64::from(e.sar.0), i64::from(e.sar.1)) } else { (1, 1) };
    if !e.frames.is_empty() && (es.0 * r.sar.1 - es.1 * r.sar.0).abs() * 1000 > es.1 * r.sar.0 {
        v.problems.push(format!("sample aspect ratio: engine {}:{} vs reference {}:{}", es.0, es.1, r.sar.0, r.sar.1));
    }
    if canon(&r.pix) != canon(&e.pix) && !e.frames.is_empty() {
        v.problems.push(format!("pixel format: engine {} vs reference {}", e.pix, r.pix));
        return v;
    }
    let (bps, bits) = if r.pix.contains("12") {
        (2, 12)
    } else if r.pix.contains("10") {
        (2, 10)
    } else {
        (1, 8)
    };
    let _ = (r.w, r.h);

    // Reference frames that must be reproduced: all of them, or those from a seek landing on.
    let mut refs: Vec<(f64, &Vec<u8>)> = r.pts.iter().copied().zip(r.frames.iter()).collect();
    refs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut engs: Vec<(Option<f64>, &Vec<u8>)> = e.frames.iter().map(|(p, d)| (p.map(|p| p - start), d)).collect();
    v.out_of_order = engs.windows(2).any(|w| matches!((w[0].0, w[1].0), (Some(a), Some(b)) if b < a));
    if engs.iter().all(|f| f.0.is_some()) {
        engs.sort_by(|a, b| a.0.unwrap().total_cmp(&b.0.unwrap()));
    }

    if let Some(from) = only_from {
        // After a seek: every frame the engine returns must equal the reference frame of the same
        // timestamp, and there must be at least one such frame. (`from` is on the media timeline.)
        // Only the engine's frames are cut at `from`; every reference frame stays a candidate, because the
        // engine's timeline and ffmpeg's differ by a constant (ffmpeg's start-time shift) and the engine
        // frame just after `from` may be the reference frame just before it.
        engs.retain(|(p, _)| p.is_none_or(|p| p >= from - 1e-4));
    }
    v.frames_ref = refs.len();

    if only_from.is_some() {
        // After a seek, content and time are judged separately: each frame the engine returns is
        // matched to the reference frame it reproduces best among the neighbours of its timestamp
        // (content check), then its timestamp must agree with that frame's (time check).
        let mut matched = 0;
        let mut offsets_ms: Vec<f64> = Vec::new();
        for (p, d) in &engs {
            let Some(p) = p else { continue };
            let mut best: Option<(f64, f64, &Vec<u8>)> = None;
            for (rp, rd) in refs.iter().filter(|(rp, rd)| (rp - p).abs() < 0.12 && rd.len() == d.len()) {
                let q = if *rd == *d { f64::INFINITY } else { psnr(d, rd, bps, bits) };
                if best.is_none_or(|b| q > b.0) {
                    best = Some((q, *rp, *rd));
                }
            }
            let Some((_, rp, rd)) = best else {
                v.problems.push(format!("frame at {p:.3}s has no reference frame near it"));
                continue;
            };
            matched += 1;
            offsets_ms.push((p - rp) * 1000.0);
            score(&mut v, d, rd, bps, bits, tol, rp);
        }
        // ffmpeg shifts the whole file by its earliest start time, so a constant offset is not an error
        // of the engine (the bound on it is `abs_limit_ms`); frames stamped *inconsistently* are.
        offsets_ms.sort_by(f64::total_cmp);
        let median = offsets_ms.get(offsets_ms.len() / 2).copied().unwrap_or(0.0);
        let worst_ms = offsets_ms.iter().map(|o| (o - median).abs()).fold(0.0, f64::max);
        v.max_pts_err_ms = worst_ms;
        if median.abs() > abs_limit_ms {
            v.problems.push(format!("after the seek, frames are stamped {median:+.1} ms away from the picture they show (limit {abs_limit_ms} ms)"));
        }
        if worst_ms > 20.0 {
            v.problems.push(format!("after the seek, frame stamps are inconsistent by up to {worst_ms:.1} ms"));
        }
        if matched == 0 {
            v.problems.push("no frame after the seek".into());
        }
        v.frames_ref = matched;
        return v;
    }

    if engs.len() != refs.len() {
        v.problems.push(format!("frame count: engine {} vs reference {}", engs.len(), refs.len()));
    }
    // Frame spacing must match exactly; a constant shift is reported as a timeline offset.
    if let (Some((rp0, _)), Some((Some(ep0), _))) = (refs.first(), engs.first()) {
        v.timeline_off_ms = (ep0 - rp0) * 1000.0;
        for ((rp, _), (ep, _)) in refs.iter().zip(engs.iter()) {
            if let Some(ep) = ep {
                v.max_pts_err_ms = v.max_pts_err_ms.max(((ep - ep0) - (rp - rp0)).abs() * 1000.0);
            }
        }
    }
    for (i, ((rp, rd), (_, ed))) in refs.iter().zip(engs.iter()).enumerate() {
        score(&mut v, ed, rd, bps, bits, tol, *rp);
        if v.problems.len() > 6 {
            v.problems.push(format!("… stopped at frame {i}"));
            break;
        }
    }
    if v.max_pts_err_ms > 0.5 {
        v.problems.push(format!("frame spacing differs from the reference by up to {:.2} ms", v.max_pts_err_ms));
    }
    if v.timeline_off_ms.abs() > abs_limit_ms {
        v.problems.push(format!("video timeline is {:+.1} ms from the reference (first frame; limit {abs_limit_ms} ms)", v.timeline_off_ms));
    }
    v
}

fn score(v: &mut VideoVerdict, got: &[u8], want: &[u8], bps: usize, bits: u32, tol: VTol, at: f64) {
    if got.len() != want.len() {
        v.problems.push(format!("frame at {at:.3}s: {} bytes vs reference {}", got.len(), want.len()));
        return;
    }
    if got == want {
        v.exact += 1;
        return;
    }
    let p = psnr(got, want, bps, bits);
    v.min_psnr = v.min_psnr.min(p);
    match tol {
        VTol::Exact => v.problems.push(format!("frame at {at:.3}s differs (PSNR {p:.1} dB, exact match required)")),
        VTol::Psnr(min) if p < min => v.problems.push(format!("frame at {at:.3}s PSNR {p:.1} dB < {min} dB")),
        VTol::Psnr(_) => {}
    }
}

struct AudioVerdict {
    /// Audio timeline error in ms (engine sample time minus reference sample time), when known.
    timeline_ms: Option<f64>,
    offset: i64,
    len_diff: i64,
    snr_db: f64,
    max_abs: f64,
    problems: Vec<String>,
}

fn mono(s: &[f32], ch: usize) -> Vec<f32> {
    s.chunks_exact(ch.max(1)).map(|f| f[0]).collect()
}

/// Correlation of `a[start..start+win]` with `b` shifted by `k` (`b[i + k]`).
fn corr(a: &[f32], b: &[f32], k: i64, start: usize, win: usize) -> f64 {
    let mut acc = 0.0_f64;
    for (i, &sa) in a.iter().enumerate().take((start + win).min(a.len())).skip(start) {
        let j = i as i64 + k;
        if j >= 0 && (j as usize) < b.len() {
            acc += f64::from(sa) * f64::from(b[j as usize]);
        }
    }
    acc
}

/// Lag `k` (`b[i + k]` lines up with `a[i]`) within `center ± range` that best aligns the two
/// signals: a coarse search on 8x decimated copies, then a sample-accurate refinement.
fn best_lag(a: &[f32], b: &[f32], center: i64, range: i64, start: usize, win: usize) -> i64 {
    const D: usize = 8;
    let dec = |s: &[f32]| -> Vec<f32> { s.as_chunks::<D>().0.iter().map(|c| c.iter().sum::<f32>() / D as f32).collect() };
    let (ad, bd) = (dec(a), dec(b));
    let (ds, dw) = (start / D, (win / D).max(64));
    let (dc, dr) = (center / D as i64, range / D as i64 + 1);
    let mut best = (f64::MIN, 0_i64);
    for k in (dc - dr)..=(dc + dr) {
        let c = corr(&ad, &bd, k, ds, dw);
        if c > best.0 {
            best = (c, k);
        }
    }
    let mut fine = (f64::MIN, best.1 * D as i64);
    for k in (best.1 * D as i64 - D as i64)..=(best.1 * D as i64 + D as i64) {
        let c = corr(a, b, k, start, win);
        if c > fine.0 {
            fine = (c, k);
        }
    }
    fine.1
}

fn compare_audio(r: &RefAudio, e: &EngAudio, tol: ATol, start: f64) -> AudioVerdict {
    let mut v = AudioVerdict { timeline_ms: None, offset: 0, len_diff: 0, snr_db: f64::INFINITY, max_abs: 0.0, problems: vec![] };
    if e.rate != r.rate || e.ch != r.ch {
        v.problems.push(format!("format: engine {} Hz x{} vs reference {} Hz x{}", e.rate, e.ch, r.rate, r.ch));
        return v;
    }
    let (rm, em) = (mono(&r.samples, r.ch), mono(&e.samples, e.ch));
    v.len_diff = em.len() as i64 - rm.len() as i64;
    if rm.len() < 20_000 || em.is_empty() {
        v.problems.push(format!("too little audio: engine {} vs reference {} frames", em.len(), rm.len()));
        return v;
    }
    // Zero lag is the hypothesis to beat: on a tonal signal the correlation has many equal peaks, and a
    // bit-exact decode must never be reported as "shifted" because a wrong peak won. A lag is only
    // searched when zero fails, and kept only if it really lowers the error.
    let measure = |k: i64| -> (f64, f64, f64) {
        let (mut sig, mut err, mut max_abs) = (0.0_f64, 0.0_f64, 0.0_f64);
        for i in 0..rm.len() {
            let j = i as i64 + k;
            if j < 0 || j as usize >= em.len() {
                continue;
            }
            // interleaved comparison over all channels
            for c in 0..r.ch {
                let a = f64::from(r.samples[i * r.ch + c]);
                let b = f64::from(e.samples[j as usize * e.ch + c]);
                sig += a * a;
                err += (a - b) * (a - b);
                max_abs = max_abs.max((a - b).abs());
            }
        }
        (sig, err, max_abs)
    };
    let mut best = (0_i64, measure(0));
    let snr_at_zero = if best.1.1 == 0.0 { f64::INFINITY } else { 10.0 * (best.1.0 / best.1.1).log10() };
    if snr_at_zero < 60.0 {
        let k = best_lag(&rm, &em, 0, 4096, 8192, 4096);
        if k != 0 {
            let alt = measure(k);
            if alt.1 < best.1.1 {
                best = (k, alt);
            }
        }
    }
    v.offset = best.0;
    let k = v.offset;
    let (sig, err, max_abs) = best.1;
    v.max_abs = max_abs;
    v.snr_db = if err == 0.0 { f64::INFINITY } else { 10.0 * (sig / err).log10() };
    match tol {
        ATol::Lossless if v.max_abs > 1e-6 => v.problems.push(format!("lossless codec but max |error| = {:.2e} (SNR {:.1} dB)", v.max_abs, v.snr_db)),
        ATol::Snr(min) if v.snr_db < min => v.problems.push(format!("SNR {:.1} dB < {min} dB", v.snr_db)),
        _ => {}
    }
    // Where does the engine place its samples in time, compared with ffmpeg? Engine sample `j+k` is
    // reference sample `j`; its time is the first timestamp plus its index.
    if let Some(p0) = e.first_pts {
        let t = ((p0 - start) + k as f64 / f64::from(r.rate) - r.first_pts) * 1000.0;
        v.timeline_ms = Some(t);
        if !(-40.0..=120.0).contains(&t) {
            v.problems.push(format!("audio timeline is {t:+.1} ms from the reference (limits: 40 ms early, 120 ms late)"));
        }
    }
    if v.offset.abs() > 4096 {
        v.problems.push(format!("audio shifted by {} frames", v.offset));
    }
    v
}

// =================================================================================================
// Reporting and the per-case driver
// =================================================================================================

static REPORT: Mutex<()> = Mutex::new(());

fn report(name: &str, check: &str, status: &str, detail: &str) {
    eprintln!("[real-media] {name:<24} {check:<8} {status:<12} {detail}");
    if let Some(p) = std::env::var_os("REAL_MEDIA_REPORT") {
        let _g = REPORT.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{name}\t{check}\t{status}\t{detail}");
        }
    }
}

fn summarize_video(v: &VideoVerdict) -> String {
    format!(
        "frames {}/{} exact {} minPSNR {:.1}dB spacingErr {:.2}ms timeline {:+.1}ms{}",
        v.frames_eng,
        v.frames_ref,
        v.exact,
        v.min_psnr,
        v.max_pts_err_ms,
        v.timeline_off_ms,
        if v.out_of_order { " OUT-OF-ORDER" } else { "" }
    )
}

fn summarize_audio(a: &AudioVerdict) -> String {
    let tl = a.timeline_ms.map_or_else(|| "n/a".to_owned(), |t| format!("{t:+.1}ms"));
    format!("lag {} lenDiff {} SNR {:.1}dB maxErr {:.1e} timeline {tl}", a.offset, a.len_diff, a.snr_db, a.max_abs)
}

/// A metrics summary followed by the first few reasons it failed.
fn with_problems(summary: String, problems: &[String]) -> String {
    if problems.is_empty() { summary } else { format!("{summary} !! {}", problems.iter().take(3).cloned().collect::<Vec<_>>().join("; ")) }
}

fn run(name: &str) {
    if !tools_available() {
        assert!(std::env::var_os("REAL_MEDIA_REQUIRED").is_none(), "ffmpeg/ffprobe are required (REAL_MEDIA_REQUIRED is set)");
        eprintln!("[real-media] SKIPPED {name}: ffmpeg/ffprobe not found");
        return;
    }
    let c = cases().into_iter().find(|c| c.name == name).unwrap_or_else(|| panic!("unknown case {name}"));
    let path = generate(&c).unwrap_or_else(|e| panic!("{e}"));
    let mut failures: Vec<String> = Vec::new();

    let rv = reference_video(&path, c.rpix).unwrap_or_else(|e| panic!("reference video: {e}"));
    let ra = reference_audio(&path).unwrap_or_else(|e| panic!("reference audio: {e}"));

    // ---- full decode -------------------------------------------------------------------------
    let res = guarded_decode(&path, None);
    match (c.expect, res) {
        (Expect::Unsupported, Err(e)) => {
            report(c.name, "decode", "REFUSED-OK", &e);
        }
        (Expect::Unsupported, Ok(o)) => {
            // The engine opened the file. The video stream must either be refused with an error, or
            // decoded correctly. Pictures that do not match the reference are the worst outcome, and so
            // is a video stream that disappears without a word.
            let video_frames = o.video.as_ref().is_some_and(|v| !v.frames.is_empty());
            if video_frames {
                let mut problems = Vec::new();
                let mut summary = String::new();
                if let (Some(rv), Some(ev)) = (&rv, &o.video) {
                    let v = compare_video(rv, ev, c.vtol, None, o.start, 20.0);
                    summary = summarize_video(&v);
                    problems = v.problems;
                }
                if problems.is_empty() {
                    report(c.name, "decode", "SUPPORTED!", &format!("engine decodes this correctly now: change the expectation to Pass | {summary}"));
                } else {
                    failures.push("engine returned pictures for an unsupported codec and they are WRONG (silent garbage)".into());
                    report(c.name, "decode", "SILENT-GARBAGE", &with_problems(summary, &problems));
                }
            } else if rv.is_some() && !o.errors.iter().any(|e| e.starts_with("video")) {
                failures.push("the video stream was dropped without any error".into());
                report(c.name, "decode", "DROPPED-SILENT", &o.errors.join("; "));
            } else {
                report(c.name, "decode", "REFUSED-OK", &o.errors.join("; "));
            }
        }
        (Expect::Pass, Err(e)) => {
            failures.push(format!("decode failed: {e}"));
            report(c.name, "decode", "FAIL", &e);
        }
        (Expect::Pass, Ok(o)) => {
            let mut detail = Vec::new();
            let mut bad = false;
            let (mut vtl, mut atl) = (None, None);
            for e in &o.errors {
                detail.push(format!("ERR {e}"));
                failures.push(e.clone());
                bad = true;
            }
            match (&rv, &o.video) {
                (Some(r), Some(ev)) => {
                    let v = compare_video(r, ev, c.vtol, None, o.start, if ra.is_some() { 100.0 } else { 20.0 });
                    vtl = Some(v.timeline_off_ms);
                    detail.push(with_problems(summarize_video(&v), &v.problems));
                    bad |= !v.problems.is_empty();
                    failures.extend(v.problems.iter().map(|p| format!("video: {p}")));
                }
                (Some(_), None) => {
                    detail.push("no video stream opened".into());
                    failures.push("video: engine did not open a video stream".into());
                    bad = true;
                }
                _ => {}
            }
            match (&ra, &o.audio) {
                (Some(r), Some(ea)) => {
                    let a = compare_audio(r, ea, c.atol, o.start);
                    atl = a.timeline_ms;
                    detail.push(with_problems(summarize_audio(&a), &a.problems));
                    bad |= !a.problems.is_empty();
                    failures.extend(a.problems.iter().map(|p| format!("audio: {p}")));
                }
                (Some(_), None) => {
                    detail.push("no audio stream opened".into());
                    failures.push("audio: engine did not open an audio stream".into());
                    bad = true;
                }
                _ => {}
            }
            // What the viewer perceives is the audio/video skew, not each absolute error: audio that
            // leads the picture by more than 45 ms or lags it by more than 125 ms is detectable (ITU-R BT.1359).
            if let (Some(vt), Some(at)) = (vtl, atl) {
                let skew = at - vt;
                detail.push(format!("A/V skew {skew:+.1}ms"));
                if !(-45.0..=125.0).contains(&skew) {
                    bad = true;
                    failures.push(format!("audio/video skew {skew:+.1} ms (limits: audio 45 ms early, 125 ms late)"));
                    detail.push("!! A/V out of sync".into());
                }
            }
            report(c.name, "decode", if bad { "FAIL" } else { "PASS" }, &detail.join(" | "));
        }
    }

    // ---- seeks -------------------------------------------------------------------------------
    if c.expect == Expect::Pass {
        for t in [0.0_f64, 0.9, 1.5, 2.4] {
            let label = format!("seek{t}");
            match guarded_decode(&path, Some(t)) {
                Err(e) => {
                    failures.push(format!("seek to {t}s: {e}"));
                    report(c.name, &label, "FAIL", &e);
                }
                Ok(o) => {
                    let mut detail = Vec::new();
                    let mut bad = false;
                    if let (Some(r), Some(ev)) = (&rv, &o.video) {
                        let v = compare_video(r, ev, c.vtol, Some(t + 0.5), o.start, if ra.is_some() { 100.0 } else { 20.0 });
                        // Frames before the target are allowed (the player drops them); frames from
                        // half a second after it must be right.
                        detail.push(with_problems(summarize_video(&v), &v.problems));
                        bad |= !v.problems.is_empty();
                        failures.extend(v.problems.iter().map(|p| format!("seek {t}s video: {p}")));
                    }
                    if let (Some(r), Some(ea)) = (&ra, &o.audio) {
                        let r_idx = (t * f64::from(r.rate)) as usize;
                        let tail = &r.samples[(r_idx * r.ch).min(r.samples.len())..];
                        if tail.len() < 20_000 {
                            detail.push("audio: the reference has too little left after this seek to compare".into());
                        } else if ea.samples.len() < 20_000 {
                            // The reference plays on, the engine is (nearly) silent: that is a failure,
                            // never a pass for lack of material.
                            bad = true;
                            detail.push(format!("audio: engine produced only {} samples after the seek", ea.samples.len()));
                            failures.push(format!("seek {t}s audio: only {} samples after the seek", ea.samples.len()));
                        } else {
                            // The engine's output after the seek must be a faithful continuation of the
                            // reference from (about) the seek position.
                            let rm = mono(&r.samples, r.ch);
                            let em = mono(&ea.samples, ea.ch);
                            let skip = 8192.min(em.len() / 2);
                            let measure = |lag: i64| -> (f64, f64) {
                                let (mut sig, mut err) = (0.0_f64, 0.0_f64);
                                for (i, &ev) in em.iter().enumerate().skip(skip) {
                                    let j = i as i64 + lag;
                                    if j < 0 || j as usize >= rm.len() {
                                        break;
                                    }
                                    let a = f64::from(rm[j as usize]);
                                    let b = f64::from(ev);
                                    sig += a * a;
                                    err += (a - b) * (a - b);
                                }
                                (sig, err)
                            };
                            // Two hypotheses: the engine's own timestamp says where its first sample sits on the
                            // reference timeline, and the correlation says where the content actually matches.
                            // A tonal signal has many equal correlation peaks, so the timestamp is tried first;
                            // the content has the last word on quality, the disagreement between the two is
                            // itself reported as a timestamp error.
                            let ts_lag = ea.first_pts.map(|p0| ((p0 - o.start - r.first_pts) * f64::from(r.rate)).round() as i64);
                            let corr_lag = best_lag(&em, &rm, r_idx as i64, i64::from(r.rate) * 3 / 2, skip, 4096);
                            let (mut lag, mut m) = (corr_lag, measure(corr_lag));
                            if let Some(l) = ts_lag {
                                // Containers with millisecond timestamps (FLV, ...) round them: the stamp can
                                // sit a few dozen samples away from the content it labels. Look around it at
                                // full resolution, which a coarse correlation cannot do on a pure tone.
                                for d in 0..=128_i64 {
                                    for l in [l + d, l - d] {
                                        let mt = measure(l);
                                        if mt.1 < m.1 || (mt.1 == m.1 && (l - ts_lag.unwrap_or(l)).abs() < (lag - ts_lag.unwrap_or(l)).abs()) {
                                            lag = l;
                                            m = mt;
                                        }
                                    }
                                }
                            }
                            let (sig, err) = m;
                            let snr = if err == 0.0 { f64::INFINITY } else { 10.0 * (sig / err).log10() };
                            if let Some(l) = ts_lag {
                                let off_ms = (lag - l) as f64 / f64::from(r.rate) * 1000.0;
                                if off_ms.abs() > c.ts_tol_ms {
                                    bad = true;
                                    failures.push(format!("seek {t}s audio: timestamps are {off_ms:+.1} ms away from the content they label"));
                                    detail.push(format!("!! audio timestamps off by {off_ms:+.1}ms"));
                                }
                            }
                            let min = c.seek_snr.unwrap_or(match c.atol {
                                ATol::Lossless => 90.0,
                                ATol::Snr(m) => m,
                            });
                            let landed = (lag - r_idx as i64) as f64 / f64::from(r.rate);
                            detail.push(format!("audio from {landed:+.3}s SNR {snr:.1}dB"));
                            if snr < min {
                                bad = true;
                                failures.push(format!("seek {t}s audio: SNR {snr:.1} dB < {min} dB after the seek"));
                            }
                            // Landing before the target is normal (keyframe / frame boundary), after it is not.
                            if landed > 0.05 {
                                bad = true;
                                failures.push(format!("seek {t}s audio: landed {landed:.3}s AFTER the target"));
                            }
                            let _ = ea.first_pts;
                        }
                    }
                    report(c.name, &label, if bad { "FAIL" } else { "PASS" }, &detail.join(" | "));
                }
            }
        }
    }

    assert!(failures.is_empty(), "{} failed:\n  - {}", c.name, failures.join("\n  - "));
}

macro_rules! real_media_tests {
    ($($n:ident),* $(,)?) => { $( #[test] fn $n() { run(stringify!($n)); } )* };
}

real_media_tests!(
    alac_m4a,
    mp4_h264_alac,
    wav_mulaw,
    wav_alaw,
    wav_ima_adpcm,
    wav_ms_adpcm,
    wav_ima_adpcm_mono,
    wav_ms_adpcm_mono,
    avi_mpeg4_ima,
    avi_mpeg4_msadpcm,
    avi_mpeg4_ima_mono,
    wav_u8,
    wav_s32,
    wav_f64,
    au_s16,
    caf_pcm,
    mov_pcm_s16be,
    mov_pcm_s24le,
    mov_pcm_s24be,
    mov_pcm_f32le,
    mov_pcm_f32be,
    mov_pcm_s32le,
    mov_pcm_s24le_96k,
    mov_pcm_u8,
    tta_audio,
    wv_audio,
    tta_s16,
    tta_mono_22k,
    tta_8k,
    tta_96k,
    tta_51,
    tta_id3,
    wv_s16,
    wv_u8,
    wv_s32,
    wv_mono,
    wv_51,
    wv_96k_s32,
    wv_level0,
    wv_level8,
    wv_level2,
    wv_level4,
    wv_level6,
    wv_level8_mono,
    wv_level8_51,
    wv_level8_s32,
    wv_level8_u8,
    wv_nojoint,
    wv_tagged,
    dts_audio,
    dts_mono_32k,
    dts_44k,
    dts_quad,
    dts_50,
    dts_51,
    mkv_h264_dts,
    avi_h264_dts,
    mp4_h264_dts,
    mov_h264_dts,
    ts_h264_dts,
    mkv_dts_51,
    mka_opus,
    mka_vorbis,
    mka_mp3,
    oga_flac,
    ogg_speex,
    ogg_speex_nb_mono,
    ogg_speex_nb_stereo,
    ogg_speex_wb_mono,
    ogg_speex_uwb_mono,
    ogg_speex_wb_q10,
    ogg_speex_nb_q2,
    ogg_speex_fpp4,
    ogg_speex_vbr_dtx,
    mp4_h264_opus,
    mp4_vp9_opus,
    flv_h264_mp3,
    flv_flv1_mp3,
    flv_flashsv_aac,
    flv_h264_pcm16,
    flv_h264_pcm8_mono22,
    flv_h264_alaw,
    flv_h264_mulaw,
    flv_h264_aac_mono48,
    flv_h264_only,
    flv_aac_only,
    flv_mp3_mono22_only,
    flv_hevc_aac,
    flv_vp9_aac,
    flv_av1_aac,
    ts_h264_ac3,
    ts_h264_mp2,
    m2ts_h264_ac3,
    mp4_mpeg4_aac,
    mkv_mpeg4_mp3,
    avi_mjpeg_pcm,
    mov_mjpeg_pcm,
    mkv_mjpeg_flac,
    avi_huffyuv_pcm,
    mkv_ffv1_flac,
    avi_utvideo_pcm,
    avi_rawvideo_pcm,
    avi_rawyuyv_pcm,
    avi_rawuyvy_pcm,
    avi_rawnv12_pcm,
    avi_rawgray_pcm,
    avi_rawbgr24_pcm,
    avi_rawbgra_pcm,
    mov_rawuyvy_pcm,
    mov_rawyuyv_pcm,
    mkv_rawvideo_pcm,
    avi_msmpeg4_mp3,
    avi_msvideo1_pcm,
    ivf_vp8,
    ivf_vp9,
    ivf_av1,
    mov_qtrle_pcm,
    mov_qtrle_argb_pcm,
    mov_qtrle_555_pcm,
    mov_cinepak_pcm,
    gp3_h263_aac,
    gif_anim,
    gif_full_frames,
    gif_local_palette_ff,
    gif_keep_small,
    gif_dispose_bg,
    gif_dispose_prev,
    gif_local_palettes,
    gif_interlaced,
    gif_no_gct,
    webm_vp9_10bit_opus,
    mkv_hevc_422_10_opus,
    mp4_h264_444_aac,
    mp4_frag_h264_aac,
    mp4_frag_delay_h264_aac,
    mp4_frag_sepmoof_h264_aac,
    mp4_frag_oldbase_h264_aac,
    mp4_frag_hevc_opus,
    mp4_frag_aac_only,
    mp4_frag_vp9_opus,
    mp4_frag_av1_aac,
    mkv_live_h264_aac,
    mp4_h264_aac,
    mp4_h264_sar,
    mkv_h264_sar,
    ts_h264_sar,
    ts_hevc_sar,
    mkv_hevc_sar,
    mp4_hevc_sar,
    avi_mpeg4_sar,
    mp4_mpeg4_sar,
    webm_vp9_sar,
    mkv_h264_aac,
    mp4_h264_baseline_mp3,
    mp4_h264_high10,
    mp4_h264_high422,
    mkv_h264_interlaced,
    ts_h264_aac,
    flv_h264_aac,
    mov_h264_pcm,
    mp4_hevc_aac,
    mkv_hevc10_opus,
    ts_hevc_aac,
    webm_vp9_opus,
    mkv_vp9_vorbis,
    webm_vp8_vorbis,
    webm_vp8_altref,
    mkv_vp8_pcm,
    mkv_av1_opus,
    mp4_av1_aac,
    mkv_av1_10bit_opus,
    mkv_av1_444_opus,
    mp4_av1_svt_aac,
    avi_mpeg4_mp3,
    avi_mpeg4_pcm,
    avi_h264_ac3,
    avi_h264_mp3,
    ts_mpeg2_mp2,
    ts_mpeg2_ac3,
    ps_mpeg2_mp2,
    ps_mpeg1_aspect,
    ps_mpeg2_aspect,
    ps_mpeg1_mp2,
    mkv_mpeg2_ac3,
    mkv_h264_ac3,
    mkv_h264_eac3,
    mp4_h264_ac3,
    mov_prores_pcm,
    flac_16,
    wav_s16,
    wav_f32,
    wav_s24,
    aiff_s16,
    mp3_cbr,
    mp3_vbr,
    mp3_mono_22k,
    mp2_audio,
    ogg_vorbis,
    ogg_opus,
    m4a_aac,
    adts_aac,
    ac3_audio,
    eac3_audio,
    mka_flac,
    ogv_theora_vorbis,
    asf_wmv2_wmav2,
);

/// The list above and the matrix must agree, so that no case silently goes untested.
#[test]
fn every_case_has_a_test() {
    let src = include_str!("real_media.rs");
    for c in cases() {
        assert!(src.contains(&format!("    {},\n", c.name)), "case {} is in the matrix but has no #[test]", c.name);
    }
}
