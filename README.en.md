# 400 Media Player (English Documentation)

[![CI](https://github.com/400boys/400_Player/actions/workflows/ci.yml/badge.svg)](https://github.com/400boys/400_Player/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/rust-1.100%20%7C%20edition%202024-orange?logo=rust)](https://www.rust-lang.org/)
[![Pure Rust](https://img.shields.io/badge/FFmpeg-0%25%20(Pure%20Rust)-brightgreen)](https://github.com/400boys/400_Player)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](LICENSE-MIT)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux-lightgrey)](https://github.com/400boys/400_Player)

**400 Media Player** is a modern, **100% standalone pure-Rust** GPU-accelerated media player (**zero FFmpeg**, zero C/C++ multimedia DLLs) featuring a dark glassmorphic aesthetic, built with Rust 1.100 (edition 2024), `egui`/`eframe` 0.37, `wgpu` 30, and `cpal`.

## Key Features

- **100% Standalone Pure-Rust Engine (0 FFmpeg, 0 external media DLLs)**:
  - `#![forbid(unsafe_code)]` across `core`, `engine`, and `app`; the only workspace `unsafe` boundary is isolated inside `400_media_player-av1` (safe wrapper over `rav1d`).
  - 64-bit streaming demuxing (`MediaReader::File` / `MediaReader::Http` + `PacketPayload::Slice`) for MP4/MOV/fMP4, MKV/WebM (incremental cluster streaming), AVI, MPEG-TS/M2TS, MPEG-PS/VOB, FLV, IVF, Ogg, FLAC, WAV/RF64, AIFF, CAF, AU, TTA, WavPack, raw MP3/AAC/AC-3/DTS, GIF, Y4M, and HTTP/1.1 `Range` streaming with redirects and chunked transfer decoding.
  - Native pure-Rust codecs: H.264, HEVC, AV1 (`rav1d`), VP9, VP8, MPEG-1/2/4, ProRes, FFV1, AAC, MP3/MP2/MP1, Opus, Vorbis, FLAC, ALAC, AC-3/E-AC-3, DTS, TTA, WavPack, Speex, PCM, G.711, IMA ADPCM.
  - Native pure-Rust **5-tap `bwdif` motion-adaptive spatial-temporal deinterlacer** for both 8-bit and 10/12/16-bit video (`Auto`, `On`, `Off`, toggled with `D`).
- **GPU Video Pipeline (`wgpu` + WGSL)**:
  - Direct upload of 8-bit (`YUV420P`, `YUV422P`, `YUV444P`, `NV12`, `RGBA`) and 10/12/16-bit (`YUV420P10LE`, `P010LE`, `P016LE`) textures.
  - Single-pass WGSL shader supporting BT.601, BT.709, BT.2020, and SMPTE 240M matrices, HDR10 (SMPTE ST 2084 PQ) and HLG (ARIB STD-B67) tone-mapping to SDR (BT.2408), colour adjustments, rotation/mirror/zoom/pan, ambient glow, and triangular dithering.
- **Real-Time Lock-Free Audio & DSP**:
  - Audio-driven master clock (`PlaybackClock` seqlock) with hardware latency compensation.
  - Pitch-preserving WSOLA time-stretching (`0.25×` to `4.0×`), 10-band parametric equalizer, Night Mode compressor, and 48-band zero-allocation FFT spectrum visualizer.
- **Complete Subtitle & Desktop Support**:
  - Text subtitles: **SRT**, **WebVTT**, **ASS/SSA**, `mov_text` with automatic character encoding detection (`chardetng`).
  - Bitmap subtitles: **Blu-ray PGS**, **DVD VobSub**, and **DVB** rendered as aspect-preserving GPU textures.
  - Single-window handover on **Linux** (D-Bus + MPRIS2 `org.mpris.MediaPlayer2.media_player_400`) and **Windows / macOS** (authenticated loopback IPC).

## Quick Build

```bash
cargo build --release --locked
./target/release/media_player_400 path/to/media.mkv
```

### Windows x64 Installer (`.msi`)

Build the standalone binary and the WiX v3 x64 `.msi` installer (with License Agreement dialog, Start Menu/Desktop shortcuts, "Open with" media registration, and Windows Explorer right-click context menu on every file and folder):

```powershell
powershell -ExecutionPolicy Bypass -File packaging\windows\build-msi.ps1 -Rebuild
```
