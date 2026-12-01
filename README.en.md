# 400_Player (English Documentation)

[![CI](https://github.com/400boys/400_Player/actions/workflows/ci.yml/badge.svg)](https://github.com/400boys/400_Player/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange?logo=rust)](https://www.rust-lang.org/)
[![Pure Rust](https://img.shields.io/badge/FFmpeg-0%25%20(Pure%20Rust)-brightgreen)](https://github.com/400boys/400_Player)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](LICENSE-MIT)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux-lightgrey)](https://github.com/400boys/400_Player)

**400_Player** is a modern, **100% standalone pure-Rust** GPU-accelerated media player (**zero FFmpeg dependency**; `#![forbid(unsafe_code)]` on the core, engine, and app crates, with `media_player_400-av1` confining `unsafe` solely to wrapping `rav1d`'s C-style API) featuring a dark glassmorphic **Violet-400 (`#A78BFA`)** aesthetic, built with `egui`/`eframe` 0.37, `wgpu` 30, and `cpal`.

## Key Features

- **100% Standalone Pure-Rust Engine (0 FFmpeg, 0 external C/C++ media DLLs)**:
  - 64-bit streaming demuxing and decoding (`MediaReader` + `PacketPayload::Slice`) for MP4/MOV/fMP4, MKV/WebM/MKA, AVI, MPEG-TS/PS, FLV, Ogg, IVF, Y4M, GIF, FLAC, WAV/RF64, AIFF, CAF, AU, WavPack, TTA, raw audio (MP3, ADTS AAC, AC-3/E-AC-3, DTS), still images, and `HTTP/1.1`.
  - Pure-Rust video (`H.264`, `HEVC`, `AV1` via `rav1d`, `VP9`, `VP8`, `MPEG-1/2/4`, `MSMPEG4`, `H.263`, `ProRes`, `FFV1`, `HuffYUV`, `Ut Video`, `Cinepak`, `QTRLE`, `MSVC`) and audio (`AAC`/`HE-AAC`, `AC-3`/`E-AC-3`, `DTS`, `Opus`, `Vorbis`, `Speex`, `FLAC`, `ALAC`, `WavPack`, `TTA`, `MP1/MP2/MP3`, `PCM`, `G.711`, `IMA/MS ADPCM`) decoders.
  - Native pure-Rust **5-tap `bwdif` motion-adaptive spatial-temporal deinterlacer** (`Auto`, `On`, `Off`, toggled with `D`).
- **GPU Video Pipeline (`wgpu` + WGSL)**:
  - Direct upload of 8-bit (`YUV420P`, `YUV422P`, `YUV444P`, `NV12`, `RGBA`) and 10/12/16-bit (`YUV420P10LE`, `P010LE`, `P016LE`) textures.
  - Single-pass WGSL shader supporting BT.601, BT.709, BT.2020, and SMPTE 240M matrices, HDR10 (SMPTE ST 2084 PQ) and HLG (ARIB STD-B67) tone-mapping to SDR (BT.2408), Catmull-Rom luma reconstruction, colour adjustments, rotation/mirror/zoom/pan, and triangular dithering.
- **Real-Time Lock-Free Audio & DSP**:
  - Audio-driven master clock (`PlaybackClock` seqlock) with hardware latency compensation.
  - Pitch-preserving WSOLA time-stretching (`0.25×` to `4.0×`), 10-band parametric equalizer, Night Mode compressor, and 48-band FFT spectrum visualizer.
- **Complete Subtitle Support**:
  - Text subtitles: **SRT**, **WebVTT**, **ASS/SSA**, `mov_text`, `TTML` with automatic character encoding detection (`chardetng`).
  - Bitmap subtitles: **Blu-ray PGS**, **DVD VobSub**, and **DVB** rendered as GPU textures scaled to the video viewport.

## Quick Build

Requires Rust **`stable` ≥ 1.95** (Edition 2024, configured by `rust-toolchain.toml`).

```bash
cargo build --release --locked
./target/release/media_player_400 path/to/media.mkv
```