# 400_Player — Architecture Interne (100 % Rust Autonome)

400_Player (`media_player_400`) est organisé en un espace de travail Cargo composé de **quatre crates membres** en Rust pur, sans aucune dépendance à FFmpeg (`libav*`) ni bibliothèque C/C++ multimédia externe. `#![forbid(unsafe_code)]` est actif sur `media_player_400-core`, `media_player_400-engine` et `media_player_400` ; seul `media_player_400-av1` isole l'unique usage d'`unsafe` du dépôt pour exposer une API sûre par-dessus `rav1d`. Trois crates codecs sont également vendored localement dans `crates/` via `[patch.crates-io]` (`oxideav-aac`, `oxideav-speex` et `rust_h264`).

## 1. `media_player_400-core` (`crates/400_media_player-core`, `#![forbid(unsafe_code)]`)
- **`dsp`** : Égaliseur 10 bandes biquad (`eq.rs`), étirement temporel WSOLA 0.25×–4.0× (`tempo.rs`), compresseur Mode nuit (`compressor.rs`), analyseur spectral FFT 48 bandes (`spectrum.rs`).
- **`subtitle`** : Analyseurs SRT, WebVTT et ASS/SSA + support des sous-titres bitmap (`BitmapRect` RGBA8 pour PGS, VobSub et DVB).
- **`playlist` & `settings`** : File de lecture, tri naturel, import/export M3U/PLS/XSPF, persistance atomique et politique de désentrelacement (`Auto`, `On`, `Off`).

## 2. `media_player_400-av1` (`crates/400_media_player-av1`)
- Wrapper sûr autour de **`rav1d`** (`default-features = false`, bitdepths 8 et 16 bits, pur Rust sans assembleur) pour le décodage vidéo AV1 (« low overhead » OBU / `av1C`).

## 3. `media_player_400-engine` (`crates/400_media_player-engine`, `#![forbid(unsafe_code)]` — 0 FFmpeg)
- **Démultiplexeurs 64 bits en streaming** (`container.rs`, `avi.rs`, `flv.rs`, `fmp4.rs`, `mpegps.rs`, `mpegts.rs`, `audiofiles.rs`, `losslessfiles.rs`, `rawaudio.rs`, `gifanim.rs`) : `MediaReader` + `PacketPayload::Slice { offset: u64, size: u32 }` pour MP4/MOV/M4A/fMP4 (`co64`/`stsc`/`stts`/`ctts`/`stss` + `colr`/`pasp`), MKV/WebM/MKA (EBML 64 bits, `CodecDelay`), AVI/OpenDML, MPEG-TS/M2TS (188/192 octets), MPEG-PS/VOB, FLV, Ogg, IVF, Y4M, GIF animé, FLAC, WAV/RF64 (`ds64` > 4 Go), AIFF/AIFC, CAF, AU, WavPack, TTA, flux audio bruts (MP3/ID3v2, AAC ADTS, AC-3/E-AC-3, DTS), images fixes (`PNG`/`JPEG`/`WebP`/`BMP`/`TIFF`) et `HTTP/1.1`. Les conteneurs sans démultiplexeur complet (ASF/WMV, RealMedia, MXF, NUT, Wave64, Monkey's Audio, TAK, Musepack, DSD, AMR) sont détectés et refusés proprement.
- **Décodeurs 100 % pur Rust** (`codecs.rs`, `rff_dec.rs`, `mpeg12.rs`, `animvideo.rs`, `adpcm.rs`, `rawvideo.rs`, `subs.rs`, `reorder.rs`, `streamsar.rs`) :
  - **Vidéo** : H.264/AVC (`rff-codec-h264` + repli `rust_h264`), H.265/HEVC (`rff-codec-hevc` + repli `rust_h265`), VP9 (`rff-codec-vp9`), AV1 (`media_player_400-av1` / `rav1d`), VP8 (`vp8-decoder`), MPEG-1/2 (`mpeg12.rs` / `oxideav-mpeg12video`), MPEG-4 Part 2, MSMPEG4, H.263, Apple ProRes, FFV1, HuffYUV, Ut Video, Cinepak, QuickTime RLE / Microsoft Video 1 (`animvideo.rs`), GIF animé, images fixes et flux YUV/RGB bruts (8/10/12/16 bits).
  - **Audio** : AAC/HE-AAC (`rff-codec-aac` + `oxideav-aac`), MP3 (`rff-codec-mp3` + `oxideav-mp3`), Opus (`rff-codec-opus` + `oxideav-opus`), Vorbis (`rff-codec-vorbis` + `oxideav-vorbis`), FLAC (`rff-codec-flac` + natif), ALAC (`rff-codec-alac`), AC-3/E-AC-3 (`oxideav-ac3`), DTS (`oxideav-dts`), Speex (`oxideav-speex`), MP1/MP2, WavPack (`oxideav-wavpack`), TTA (`oxideav-tta`), PCM entier/flottant, G.711 A-law/µ-law et IMA/MS ADPCM.
  - **Sous-titres** : texte (SRT, WebVTT, ASS/SSA, `mov_text`, TTML) et bitmap RLE (Blu-ray PGS, DVD VobSub, DVB).
- **`deinterlace.rs`** : Algorithme `bwdif` 5-tap spatial-temporel adaptatif au mouvement en pur Rust.
- **`audio_out.rs` & `util.rs`** : Callback temps réel `cpal` sans verrou (`rtrb`) pilotant l'horloge maître `PlaybackClock` (seqlock).

## 4. `media_player_400` (`crates/400_media_player`, `#![forbid(unsafe_code)]`)
- **Pipeline GPU (`video/gpu.rs` & `video/shader.wgsl`)** : Rendu `wgpu` 8/10/12/16 bits avec tone-mapping HDR10 (PQ) / HLG → SDR en une passe et reconstruction bicubique Catmull-Rom anti-ringing.
- **Sous-titres (`ui/stage.rs`)** : Rendu vectoriel des sous-titres texte et projection GPU cachée (`SubBitmapCache`) des sous-titres bitmap.
- **Intégration Bureau (`desktop/linux.rs`)** : Serveur D-Bus MPRIS2 (`org.mpris.MediaPlayer2.400_media_player`).
