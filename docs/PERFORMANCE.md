# Conception bas-latence et profil de performance (`PERFORMANCE.md`)

| Composant | Borne / Garantie | Implémentation |
|---|---|---|
| **Streaming disque 64 bits** | **0 chargement complet en RAM** | `MediaReader::File` + `PacketPayload::Slice { offset: u64, size: u32 }` (`container.rs`) pour fichiers > 4 Go / 100+ Go |
| **Streaming HTTP/1.1 pur Rust** | **Fenêtre de prélecture 256 Kio, annulation ≤ 500 ms** | `MediaReader::Http` (`http.rs`) par requêtes `Range`, 1 réessai sur coupure transitoire, redirections et `chunked` |
| **Callback audio temps réel** | **0 allocation tas, 0 mutex bloquant** | Anneaux SPSC `rtrb` (`audio_out.rs`), traitement par blocs dans `out_buf` pré-alloué, tap spectre sur pile `[f32; 512]` |
| **Horloge maître A/V** | **Lectures wait-free, écritures non bloquantes** | Seqlock atomique `PlaybackClock` (`util.rs`) ; dérive A/V < ±25 ms |
| **File de paquets démultiplexés** | **≤ 48 Mio et ≤ 240 paquets** | `MAX_QUEUE_BYTES = 48 << 20`, `MAX_QUEUE_PACKETS = 240` (`demux.rs`) |
| **File d'images décodées (`FrameQueue`)** | **6 à 36 images (≈ 192 Mio max)** | Capacité dynamique `(192 MiB / frame_bytes).clamp(6, 36)` (`video_dec.rs`) |
| **Désentrelacement (`bwdif`)** | **Coût nul sur vidéo progressive** | `bwdif` 5-tap pur Rust 8 et 10/12/16 bits instancié uniquement à la détection d'une trame entrelacée en mode `Auto` (`deinterlace.rs`) |
| **Pochettes & vignettes VRAM** | **Bornées en dimensions et cache LRU** | Pochettes ≤ 1024 px (`probe.rs`), aperçus bibliothèque ≤ 256 px (`thumbs.rs`) dans `LibraryThumbCache` (max 128 textures LRU) |
