# 400_media_player — Architecture Interne (100 % Rust Autonome, 0 FFmpeg)

400_media_player est organisé en un espace de travail Cargo composé de **quatre crates**, **sans aucune dépendance à FFmpeg (`libav*`) ni bibliothèque C/C++ multimédia externe**.
Les trois crates principaux (`core`, `engine`, `app`) imposent `#![forbid(unsafe_code)]` ; l'unique frontière `unsafe` du workspace est isolée dans `400_media_player-av1` pour encapsuler l'API C-style du décodeur Rust `rav1d`.

## 1. `400_media_player-core` (`#![forbid(unsafe_code)]`)
- **`dsp`** : Égaliseur 10 bandes biquad (`eq.rs`, `biquad.rs` avec protection NaN/Inf et dénormalisés), étirement temporel WSOLA 0.25×–4.0× (`tempo.rs`), compresseur Mode nuit avec `reset()` (`compressor.rs`), analyseur spectral FFT 48 bandes sans allocation par trame (`spectrum.rs`).
- **`subtitle`** : Analyseurs SRT, WebVTT (gestion des blocs `NOTE`/`STYLE`/`REGION` et horodatages inline) et ASS/SSA + support des sous-titres bitmap (`BitmapRect` RGBA8 pour PGS, VobSub et DVB).
- **`playlist` & `settings`** : File de lecture, tri naturel (`natord`), import/export M3U8/PLS/XSPF (commentaires XML, attributs et `CDATA`), persistance atomique (`DropGuard` + sauvegarde `.bak` en cas de fichier corrompu) et politique de désentrelacement (`Auto`, `On`, `Off`).

## 2. `400_media_player-engine` (`#![forbid(unsafe_code)]` — 0 FFmpeg)
- **`container.rs` & `http.rs`** : Démultiplexeurs 64 bits en streaming (`MediaReader::File`, `MediaReader::Http`, `MediaReader::Memory` + `PacketPayload::Slice { offset: u64, size: u32 }`) pour :
  - **Vidéo / conteneurs** : MP4/MOV/M4A/fMP4 (`co64`/`stsc`/`stts`/`ctts`/`stss`/`av1C`/`vpcC`), MKV/WebM (EBML 64 bits + streaming incrémental par clusters > 32 Mio), AVI/OpenDML, MPEG-TS/M2TS (188/192 octets), MPEG-PS/VOB, FLV, IVF, Y4M, GIF animé et images fixes (PNG/JPEG/WebP/BMP/TIFF).
  - **Audio** : Ogg (Opus/Vorbis/FLAC/Speex), FLAC, WAV/RF64 (`ds64` > 4 Go), AIFF/AIFC, CAF, AU, TTA, WavPack et flux bruts MP3 (ID3v2.3/2.4 UTF-8/UTF-16/Latin-1), AAC/ADTS, AC-3/E-AC-3, DTS.
  - **Réseau HTTP/1.1 (`http.rs`)** : streaming sur demande via requêtes `Range` + fenêtre de prélecture 256 Kio, suivi des redirections (`301/302/303/307/308`) et décodage `Transfer-Encoding: chunked`.
  - Les conteneurs non pris en charge (ASF/WMV, RealMedia, MXF, NUT, Wave64, Monkey's Audio, TAK, Musepack, DSD, AMR) sont détectés et refusés explicitement.
- **`rff_dec.rs` & `codecs.rs`** : Décodeurs 100 % Rust :
  - Décodeurs principaux (`rff-*`, sans copie des plans vidéo) : H.264, HEVC, VP9, AAC, MP3, Opus, Vorbis, FLAC, ALAC.
  - AV1 via `400_media_player-av1` (`rav1d`) et VP8 via `vp8-decoder`.
  - Décodeurs natifs / repli (`oxideav-*`, `rust_h264`, `rust_h265`) : AC-3/E-AC-3, DTS, MP1/MP2, TTA, WavPack, Speex, MPEG-1/2 Video, MPEG-4 Part 2, ProRes, FFV1, HuffYUV, UtVideo, Cinepak, H.263, MSMPEG4, PCM, G.711 A-law/µ-law, IMA ADPCM, MJPEG/PNG/WebP/GIF/BMP.
  - Sous-titres embarqués texte et bitmap RLE (Blu-ray PGS, DVD VobSub, DVB) avec bornes mémoire strictes.
- **`deinterlace.rs`** : Algorithme `bwdif` 5-tap spatial-temporel adaptatif au mouvement en pur Rust, 8 bits et 10/12/16 bits.
- **`audio_out.rs` & `util.rs`** : Callback temps réel `cpal` sans verrou (`rtrb`), vidage DSP sur changement d'époque (seek), horloge maître `PlaybackClock` (seqlock).

## 3. `400_media_player-av1` (frontière `unsafe` isolée)
- Wrapper sûr autour de `rav1d` (portage Rust de `dav1d`) prenant en charge AV1 8 bits et 10/12 bits (`bitdepth_8`, `bitdepth_16`).

## 4. `400_media_player` (`#![forbid(unsafe_code)]`, binaire `media_player_400`)
- **Pipeline GPU (`video/gpu.rs` & `shader.wgsl`)** : Rendu `wgpu` 8/10/12/16 bits avec tone-mapping HDR10 (PQ) / HLG → SDR en une passe, dither triangulaire et halo d'ambiance.
- **Interface & Sous-titres (`ui/`)** : Dock flottant, mode bibliothèque avancé avec cache de vignettes LRU (`LibraryThumbCache`) et scan de dossier asynchrone au démarrage, superposition vectorielle et bitmap GPU proportionnelle (`SubBitmapCache`).
- **Intégration Bureau (`desktop/`)** :
  - Linux (`desktop/linux.rs`) : serveur D-Bus MPRIS2 (`org.mpris.MediaPlayer2.media_player_400`) et fenêtre unique (`media_player_400.Control`).
  - Windows & macOS (`desktop/other.rs`) : relais fenêtre unique sur socket loopback local authentifié par jeton 128 bits (`instance.json`).
