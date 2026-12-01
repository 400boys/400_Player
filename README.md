# 400_Player (400 Media Player)

[![CI](https://github.com/400boys/400_Player/actions/workflows/ci.yml/badge.svg)](https://github.com/400boys/400_Player/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange?logo=rust)](https://www.rust-lang.org/)
[![Pure Rust](https://img.shields.io/badge/FFmpeg-0%25%20(Pure%20Rust)-brightgreen)](https://github.com/400boys/400_Player)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](LICENSE-MIT)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux-lightgrey)](https://github.com/400boys/400_Player)

**Un lecteur multimédia moderne, écrit en 100% pur Rust, inspiré de VLC.**
Rendu GPU DirectX 12 / Vulkan, décodage multithreadé, pipeline à faible latence, interface soignée (thème « nocturne », sélecteur de skins et mode avancé), français et anglais.

> 400_Player (400 Media Player).

![Lecture avec sous-titres](docs/screenshots/02-lecture.png)

| | |
|---|---|
| **Version** | 0.1.0 — **non publiée**, pas encore empaquetée |
| **État** | Moteur 100 % pur Rust (démultiplexeurs + décodeurs vidéo/audio/sous-titres), rendu `wgpu`, interface, raccourcis (58), documentation (`docs/`), `NOTICE`, empaquetage et CI GitHub Actions : **faits** ; benchmarks comparatifs et portage macOS : **à faire** (voir §4 et §9) |
| **Dernière mise à jour de ce document** | 1er décembre 2026 |
| **Langage / pile** | Rust (édition 2024, `stable` ≥ 1.95) · Pur Rust (0 FFmpeg, 0 DLL multimédia) · `wgpu` 30 · `egui`/`eframe` 0.37 · `cpal` · `zbus` |
| **Taille** | **4 crates membres** (≈ 45 500 lignes propres + 3 crates codecs vendored dans `crates/`), **589 tests compilés sous Windows** (0 échec sur le poste de dev ; + suite D-Bus/MPRIS sous Linux) |
| **Licence** | MIT **ou** Apache‑2.0, au choix (valeur par défaut posée dans `Cargo.toml` — à confirmer par vous) |

> **Indépendance.** 400_Player est une **réécriture indépendante** : il ne reprend aucun code de VLC et n'est pas affilié à
> VideoLAN. Le dépôt de VLC n'a servi que de référence fonctionnelle (quelles fonctions un lecteur complet doit offrir).
> « VLC » est une marque de VideoLAN.

---

## Sommaire

1. [Aperçu](#1-aperçu)
2. [État d'avancement en un coup d'œil](#2-état-davancement-en-un-coup-dœil)
3. [Ce qui est fait](#3-ce-qui-est-fait)
4. [Ce qui reste à faire](#4-ce-qui-reste-à-faire)
5. [Compiler et lancer](#5-compiler-et-lancer)
6. [Raccourcis clavier](#6-raccourcis-clavier)
7. [Architecture](#7-architecture)
8. [Structure du dépôt](#8-structure-du-dépôt)
9. [Ce qui a été vérifié — et ce qui ne l'a pas été](#9-ce-qui-a-été-vérifié--et-ce-qui-ne-la-pas-été)
10. [400_Player face à VLC, honnêtement](#10-400_Player-face-à-vlc-honnêtement)
11. [Licences et mentions](#11-licences-et-mentions)

---

## 1. Aperçu

Toutes les captures ci‑dessous sont de **vraies** captures de la version actuelle, produites sans écran
(Xvfb + rendu Vulkan logiciel) par le pilotage automatique intégré (`--automation`, voir `docs/DEVELOPMENT.md`).

| | |
|---|---|
| ![Accueil](docs/screenshots/01-accueil.png) **Accueil** — ouvrir un fichier, un dossier, un lien ; glisser‑déposer | ![Aperçu sur la barre](docs/screenshots/03-apercu-barre.png) **Aperçu sur la barre de progression** + chapitres |
| ![Palette](docs/screenshots/06-palette.png) **Palette de commandes** (Ctrl+K) | ![Égaliseur](docs/screenshots/07-egaliseur.png) **Égaliseur 10 bandes** (Ctrl+E) |
| ![Réglages Lecture](docs/screenshots/04-reglages-lecture.png) **Réglages › Lecture** (décodage, désentrelacement) | ![Réglages Audio](docs/screenshots/05-reglages-audio.png) **Réglages › Audio** (mode nuit) |
| ![Mode audio](docs/screenshots/13-mode-audio.png) **Mode audio** : pochette + spectre (thème OLED, accent rose, interface en anglais) | ![Playlist](docs/screenshots/12-playlist-oled-rose.png) **Liste de lecture** (même thème) |
| ![Statistiques](docs/screenshots/09-desentrelacement-stats.png) **Statistiques** (I) : le désentrelaceur actif est affiché | ![Thème clair](docs/screenshots/11-clair-reglages.png) **Réglages › Apparence** en thème clair |

D'autres captures : `docs/screenshots/` (08 infos média, 10 lecture en thème clair).

---

## 2. État d'avancement en un coup d'œil

| Domaine | État | Remarque |
|---|---|---|
| Moteur de lecture (Pur Rust, synchro A/V, recherches) | ✅ fait | testé de bout en bout avec de vrais fichiers générés |
| Rendu GPU (`wgpu`, YUV→RGB, HDR→SDR) | ✅ fait | testé sur Vulkan **logiciel** (Mesa lavapipe) ; jamais sur un vrai GPU ici |
| Interface (thèmes, dock, menus, réglages, palette…) | ✅ fait | FR + EN, ≈ 400 textes |
| Audio (égaliseur, vitesse, mode nuit, spectre) | ✅ fait | testé avec la sortie **virtuelle** ; aucune carte son dans l'environnement de développement |
| Sous‑titres texte (SRT, VTT, ASS/SSA, intégrés + externes) | ✅ fait | |
| **Désentrelacement** (bwdif natif) | ✅ fait | moteur + réglage + statistiques + raccourci `D` + menu Image + palette + OSD |
| Intégration bureau Linux (MPRIS, fenêtre unique, veille) | ✅ fait | vérifié sur un bus D‑Bus **privé** (tests + bout en bout) |
| Décodage matériel (VAAPI, CUDA, VDPAU, D3D11VA, DXVA2, VideoToolbox) | ⚠️ désactivé par défaut | repli logiciel 100 % pur Rust testé (activable via `400_MEDIA_PLAYER_HWDEC` pour diagnostic) |
| Windows / macOS | ⚠️ Windows compilé & testé · macOS non testé | exécutable Windows vérifié (`packaging/windows/build-windows.ps1`) ; macOS à valider |
| Sous‑titres **image** (PGS, VobSub, DVB) | ✅ fait | décodage CLUT → RGBA8 (`subs.rs`), sélection auto/manuelle (`probe.rs`, `menu.rs`) et superposition GPU (`stage.rs`) |
| Documentation (`docs/`, `README.en.md`, `NOTICE`) | ✅ fait | `ARCHITECTURE.md`, `BUILD.md`, `SHORTCUTS.md`, `PERFORMANCE.md`, `DEVELOPMENT.md`, `AUDIT.md`, `README.en.md`, `NOTICE` |
| Empaquetage (AppImage / `.deb` / Flatpak / Windows / `install.sh`) | ✅ fait | `packaging/install.sh`, `debian/build-deb.sh`, `appimage/build-appimage.sh`, `flatpak/io.400_media_player.400_media_player.yml`, `windows/build-windows.ps1`, `400_media_player.svg` |
| Intégration continue (GitHub Actions) | ✅ fait | `.github/workflows/ci.yml` et `.github/workflows/release.yml` (chaîne `stable`) |
| Binaire « release » (`opt-level = 3`) et archive | ✅ automatisé | workflows CI/release et `packaging/windows/build-windows.ps1` ; profil `fast` + tests complets exécutés |
| Mesures de performance publiées | ❌ à faire | aucune comparaison chiffrée avec VLC n'a été faite |

---

## 3. Ce qui est fait

### 3.1 Choix de conception

* **Pourquoi Rust.** Pas de ramasse‑miettes, pas de course de données en Rust « sûr » (le compilateur les refuse), threads explicites : adapté à un
  chemin audio/vidéo où une pause de quelques millisecondes se voit ou s'entend.
* **Pourquoi 100% Pur Rust.** Aucun appel à FFmpeg ni dépendance C/C++ multimédia externe (0 FFmpeg, 0 DLL) : l'ensemble des conteneurs (MP4, MKV, WebM, AVI, FLV, Ogg, TS, PS, WAV/AIFF/FLAC/WavPack/TTA…) et des décodeurs (H.264, HEVC, AV1, VP9, VP8, MPEG-1/2/4, ProRes, FFV1, AAC, AC-3/E-AC-3, DTS, Opus, Vorbis, Speex, FLAC, ALAC…) est écrit en Rust (`#![forbid(unsafe_code)]` sur `core`, `engine` et `app` ; `media_player_400-av1` isole l'appel à `rav1d`).
* **Horloge maître = audio.** La vidéo est présentée d'après l'horloge de la sortie audio ; sans audio, une
  horloge système prend le relais.
* **Latence.** Callback audio **sans verrou** (anneaux `rtrb`), « époques » de recherche (tout ce qui date d'avant une recherche est
  jeté instantanément, sans attendre), décodage vidéo multi‑thread par images, files bornées en mémoire.
* **Un seul chemin de rendu.** Qu'une image vienne du décodage logiciel ou matériel, du désentrelacement ou non, elle arrive au GPU
  sous forme de plans YUV bruts ; le shader fait la conversion colorimétrique.

### 3.2 Moteur — crate `media_player_400-engine` (`crates/400_media_player-engine`)

* **Fils d'exécution** : contrôleur (machine d'états `PlayState`), démultiplexeur, décodeur vidéo, décodeur audio, callback audio.
* **Ouverture et analyse** : flux, codecs, chapitres, métadonnées, pochettes ; sélection automatique des pistes selon des préférences
  de langue (audio / sous‑titres) ; `media_player_400 --info` imprime tout cela en JSON.
* **Sources** : fichiers locaux, dossiers, listes (M3U/M3U8, PLS, XSPF) et **URL réseau** (HTTP/HTTPS, streaming de flux) ; détection des flux non « cherchables » (direct).
* **Recherche (seek)** : *précise* (image exacte) ou *rapide* (image clé) ; pendant une recherche précise, le décodeur peut sauter les images
  non référencées (codecs où c'est fiable) ; avance/retour **image par image**.
* **Recherche robuste dans les conteneurs sans index d'images clés** (MPEG‑PS / VOB / DVD…) — *corrigé en dernier* : le conteneur peut
  poser la recherche sur n'importe quelle image, le décodeur attend alors l'image clé suivante et l'affichage reprenait **après** la cible.
  Le démultiplexeur compare désormais la première image clé obtenue à la cible et **refait la recherche plus tôt** si besoin (4 essais au plus).
* **Vidéo** : décodage logiciel multi‑thread ; politique de formats de pixels (YUV 4:2:0/4:2:2/4:4:4, NV12, P010, 8/10/12/16 bits envoyés
  tels quels au GPU) ; file d'images bornée (≤ 36 images, ≈ 192 Mio quelle que soit la résolution).
* **Décodage matériel** (expérimental) : VAAPI, VDPAU, CUDA, D3D11VA, DXVA2, VideoToolbox, en mode « copie vers la mémoire système »
  (comme `--hwdec=*-copy` de mpv) ; abandon automatique et redémarrage en logiciel si le pilote échoue.
* **Désentrelacement** : filtre `bwdif` spatial-temporel natif 100% pur Rust. Le filtre n'est créé qu'à la première image
  déclarée entrelacée : **aucun coût sur la vidéo progressive**. Réglable à chaud : *Automatique* / *Désactivé* / *Toujours*.
  Gère les surfaces NV12/P010 issues d'un GPU, les bases de temps quelconques (90 kHz…), les images sans horodatage, les changements de taille.
* **Audio** : sortie `cpal` ; rééchantillonnage ; **vitesse 0,25× à 4× sans changer la hauteur** (WSOLA) ; **égaliseur 10 bandes** avec
  préréglages ; **mode nuit** (compresseur stéréo lié, coude doux, anticipation 1,5 ms, fondu de 80 ms à l'activation) ;
  analyseur de spectre ; décalage audio ±5 s ; volume jusqu'à 200 %.
* **Sous‑titres** : texte intégré (SubRip, ASS/SSA, WebVTT, mov_text) décodé **en avance** ; fichiers externes SRT / VTT / ASS / SSA avec
  **détection d'encodage** (UTF‑8/16, Windows‑125x, GBK, Shift‑JIS, EUC‑KR…) ; recherche automatique de fichiers voisins (`Subs/`…) ; style
  réglable (taille, couleur, contour, fond, gras, marge) ; décalage ±.
* **Aperçus de la barre de progression** : un fil dédié ouvre **son propre** démultiplexeur (la lecture n'est jamais perturbée) et
  remplit l'aperçu du « grossier au fin » (milieu du film, puis quarts, huitièmes…).
* **Divers** : boucle A‑B, chapitres, reprise de la position (historique), lecture sans carte son, métadonnées et pochettes audio.

### 3.3 Rendu — `crates/400_media_player/src/video`

* `wgpu` 30 + shader WGSL : conversion YUV→RGB (BT.601 / 709 / 2020, plage limitée ou pleine), textures 16 bits normalisées quand
  le GPU les accepte, **HDR10 (PQ) et HLG → SDR** (mappage tonal), gamut BT.2020.
* Géométrie : ajuster / remplir / étirer, formats forcés (16:9, 4:3, 21:9, 1:1, 5:4, 16:10), rotation, miroir, zoom.
* **Réglages d'image** (luminosité, contraste, saturation, gamma — dans le menu contextuel, remise à zéro par `Ctrl+Maj+R`) ; **mode ambiance**
  (halo de couleur dans les bandes autour de l'image, calculé depuis une miniature 32×18 de celle‑ci) ; capture d'écran PNG.
* Tests GPU **hors écran** (`gpu_tests.rs`) : des images synthétiques passent par le vrai pipeline et les pixels sont comparés à des calculs
  indépendants (YUV→RGB, plages, 10 bits, NV12/P010, rotation, HDR…) ; ils sont ignorés, avec un message, s'il n'y a aucun adaptateur graphique.

### 3.4 Interface — `crates/400_media_player/src/ui`, `theme.rs`, `widgets.rs`

* **Système de design « 400_Player »** : fond « nocturne » bleu‑noir, surcouches en verre dépoli *toujours sombres* (lisibles sur
  n'importe quelle vidéo), un seul accent saturé ; 4 thèmes (sombre, OLED, clair, système) et **8 accents** ; Inter, JetBrains Mono
  et icônes Phosphor embarqués.
* **Dock flottant** : barre de progression avec chapitres et aperçus, transport, volume, vitesse, sous‑titres, audio, égaliseur,
  liste, plein écran, menu « … ».
* Menu contextuel, informations sur l'image (OSD), notifications, liste de lecture (réorganisation par glisser‑déposer, enregistrement en M3U8 ou XSPF), panneau
  d'informations média, statistiques de lecture (I), égaliseur, **palette de commandes** (Ctrl+K, recherche floue), aide des
  raccourcis (F1), réglages en 6 onglets (Apparence, Lecture, Audio, Sous‑titres, Avancé, À propos), accueil avec **lecture récente
  et points de reprise**, mode audio (pochette + spectre), glisser‑déposer, barre de titre personnalisée (option).
* **Français et anglais** : chaque texte existe dans les deux langues (macro `translations!`, ≈ 400 entrées) ; langue automatique selon le système.
* 58 commandes dans une table unique (`actions.rs`) qui alimente à la fois les raccourcis, les menus, la palette et l'aide.

### 3.5 Intégration au bureau (Linux) — `crates/400_media_player/src/desktop`, `power.rs`

* **MPRIS** (`org.mpris.MediaPlayer2` et `.Player`) : touches multimédia, `playerctl`, widgets de GNOME/KDE ; titre, artiste, album,
  durée, **pochette**, position, volume, vitesse, répétition, aléatoire ; signaux `PropertiesChanged` et `Seeked` ; `OpenUri`, `Raise`, `Quit`.
* **Fenêtre unique** : relancer 400_Player pendant qu'il tourne envoie les fichiers à la fenêtre ouverte (`--enqueue` pour les ajouter à la
  file, `--new-instance` pour forcer une nouvelle fenêtre) ; réglable dans *Avancé*. Un nouvel arrivant ne peut pas « voler » le nom de bus.
* **Écran allumé pendant la lecture** (D‑Bus `ScreenSaver` / logind via `keepawake`) sur un fil dédié : un service absent ou lent ne bloque jamais la lecture.
* Fichier `packaging/400_media_player.desktop` (types MIME identiques à ceux annoncés sur D‑Bus — un test le vérifie).
* Windows et macOS : `desktop/other.rs` fournit les points d'entrée neutres (sans équivalent MPRIS / « Lecture en cours » natif) et le maintien de l'écran allumé (`power.rs`) passe par `keepawake` ; la compilation et la suite complète de tests sont validées sous Windows (`x86_64-pc-windows-msvc`), tandis que macOS reste à valider.

### 3.6 Outillage et qualité

* **Pilotage automatique de l'interface** (`--automation script.txt`) : scripts de captures et de vérifications de bout en bout.
* **Tests** : voir §9. `cargo clippy --workspace --all-targets --locked -- -D warnings` : **0 avertissement** ; `cargo fmt --all -- --check` : propre.
* Génération des icônes et des tables de glyphes : `tools/gen_icon.py`, `tools/gen_assets.py`.
* Exemples moteur sans interface : `cargo run -p media_player_400-engine --example headless -- fichier.mkv` et `--example decode_dump`.

### 3.7 Les grandes étapes (ordre approximatif, sauf la dernière)

1. Analyse de VLC (liste des fonctions à couvrir), choix du nom, de l'architecture et de la pile technique.
2. `media_player_400-core` : réglages, liste de lecture, sous‑titres, DSP (égaliseur, étirement temporel, spectre).
3. `media_player_400-engine` & `media_player_400-av1` : démultiplexeurs et décodeurs 100 % pur Rust (dont AV1 via `rav1d`, `rff-*`, `oxideav-*`, `rust_h264`, `rust_h265`), synchronisation A/V sur l'horloge audio, sortie audio sans verrou, recherches, aperçus.
4. Rendu `wgpu` et interface `egui` avec le système de design 400_Player.
5. Finitions : français/anglais, réglages, palette, égaliseur, historique, réseau, ligne de commande, pilotage automatique, captures.
6. Décodage matériel (repli logiciel) et maintien de l'écran allumé.
7. Intégration bureau : MPRIS et fenêtre unique.
8. Mode nuit (compresseur audio), désentrelacement (`bwdif`) et fiabilisation des recherches MPEG‑PS.
9. Banc de tests d'intégrité réel `real_media.rs` (207 tests face à la référence `ffmpeg`) et mise à niveau CI / documentation / validation Windows.

---

## 4. Ce qui reste à faire

Priorités : **P0** = nécessaire avant de publier une 0.1 ; **P1** = important ; **P2** = souhaitable. Tailles indicatives :
S (≈ une heure), M (≈ une demi‑journée), L (≈ une journée ou plus).

### P0 — état des tâches avant publication 0.1

| # | Tâche | État | Où |
|---|---|---|---|
| 1 | Raccourci **`D`** « cycle du désentrelacement » + entrée de menu + palette + message à l'écran | ✅ **Fait** | `actions.rs`, `control.rs`, `ui/menu.rs`, `ui/palette.rs`, `i18n.rs`, `settings.rs` |
| 2 | **Sous‑titres image** PGS / VobSub / DVB (Blu‑ray, DVD) : décoder en bitmaps, les superposer au rendu, les proposer dans le menu | ✅ **Fait** | `subtitle.rs`, `subs.rs`, `session.rs`, `probe.rs`, `menu.rs`, `control.rs`, `app.rs`, `stage.rs` |
| 3 | **Empaquetage** : icône SVG, installation des icônes PNG (`hicolor`), script d'installation, AppImage / `.deb` / Flatpak / Windows + AppStream | ✅ **Fait** | `assets/icon/400_media_player.svg`, `packaging/install.sh`, `packaging/debian/`, `packaging/appimage/`, `packaging/flatpak/`, `packaging/windows/` |
| 4 | **Intégration continue** : `fmt` + `clippy` + tests sur Linux, build « release », workflow de publication | ✅ **Fait** | `.github/workflows/ci.yml`, `.github/workflows/release.yml` (chaîne `stable`) |
| 5 | **Build « release »** (`opt-level = 3`) + archives Linux/Windows (`build-deb.sh`, `build-windows.ps1`) | ⏳ **Automatisé** (à lancer localement ou via GitHub Actions) | `Cargo.toml`, `.github/workflows/release.yml`, `packaging/windows/build-windows.ps1` |
| 6 | **Documentation** : `ARCHITECTURE.md`, `BUILD.md`, `SHORTCUTS.md`, `PERFORMANCE.md`, `DEVELOPMENT.md`, `README.en.md` | ✅ **Fait** | `docs/`, `README.en.md` |
| 7 | **`NOTICE`** : Polices SIL OFL, Phosphor (MIT), bibliothèques et décodeurs Rust (`rff-*`, `oxideav-*`, `rav1d`…), non-affiliation VideoLAN | ✅ **Fait** | `NOTICE` |
| 8 | **Revue indépendante** du code et de la doc par un tiers, puis correction des constats (`reset_settings` + `--paused --start`) | ✅ **Fait** | `docs/AUDIT.md`, `ui/settings.rs`, `desktop/glue.rs` |
| 9 | Initialiser **Git** et maintenir l'historique sur GitHub (`400boys/400_Player`) | ✅ **Fait** | `.git/`, dépôt distant |
| 10 | Hygiène : élimination d'`unsafe` dans les crates principaux (`#![forbid(unsafe_code)]`) et isolation stricte de `rav1d` dans `media_player_400-av1` | ✅ **Fait** | `crates/400_media_player{,-core,-engine,-av1}` |

### P1 — validation sur du vrai matériel et portage

* **Carte son réelle** (ALSA / PipeWire / PulseAudio / WASAPI) : latence de sortie, coupures (« underruns »), changement de périphérique à chaud.
* **GPU réel** (Vulkan / GL / DirectX 12), **Wayland natif**, écrans HiDPI, plusieurs écrans, fluidité à 60/120 Hz.
* **Décodage matériel** sur de vrais GPU (VAAPI Intel/AMD, NVDEC, D3D11VA) ; **HDR** sur un écran HDR.
* **macOS** : compilation, CoreAudio, VideoToolbox, intégration « Lecture en cours » (Now Playing), veille.
* **Vrais flux réseau** (HLS, DASH, radios web) : seul un serveur HTTP local à plages d'octets a servi aux tests.

### P1 — performance (le vœu « plus léger et plus rapide »)

* Mesurer et **publier** : démarrage à froid, latence de recherche, CPU / mémoire en lecture 1080p et 4K, avec méthode et machine ; comparer à VLC et mpv.
* Option de fond : **importer directement les surfaces matérielles** dans `wgpu` (zéro copie) au lieu de les recopier en mémoire système.

### P2 — pistes de fonctionnalités (rien de cela n'est commencé)

* Raccourcis **personnalisables** (la table est aujourd'hui statique).
* Disques DVD / Blu‑ray avec menus ; CD audio.
* Sortie réseau : Chromecast / UPnP ; transcodage / diffusion (comme le module « sortie » de VLC).
* Téléchargement de sous‑titres en ligne ; signets ; MPRIS `TrackList`.
* Système d'extensions.

### Pour reprendre le travail

```bash
cd 400_Player
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked -- --test-threads=1
```

* Le décodage AV1 (`media_player_400-av1`), l'ensemble des décodeurs `rff-*`/`oxideav-*` et les **207 tests d'intégrité `real_media.rs`** s'exécutent directement sans dépendance à `libclang` ni `ffmpeg-sys-next`.

---

## 5. Compiler et lancer

> Environnement de développement : Rust **`stable` ≥ 1.95** (édition 2024, configuré par `rust-toolchain.toml`), 100 % pur Rust (0 FFmpeg, 0 DLL multimédia externe).

**Dépendances de compilation (Debian / Ubuntu)** :

```bash
sudo apt install build-essential pkg-config libasound2-dev libxkbcommon-dev \
  libwayland-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev libvulkan1 mesa-vulkan-drivers
```

**Dépendances d'exécution** : `libasound2` (Linux), un pilote Vulkan, DirectX 12, Metal ou OpenGL, X11 ou Wayland ; un bus de session D‑Bus est optionnel sous Linux (MPRIS, fenêtre unique, veille). **Zéro DLL, zéro bibliothèque C/C++ multimédia externe requise.**

```bash
cargo build -p media_player_400 --profile fast --locked     # optimisé (`opt-level = 3`), incrémental : compile vite
cargo build -p media_player_400 --release --locked          # binaire final (`target/release/media_player_400`)
target/fast/media_player_400 film.mkv
```

```text
media_player_400 [OPTIONS] [FICHIER|URL]...

  media_player_400 film.mkv                       lire un fichier (un dossier est mis en file)
  media_player_400 --start 1h02m --volume 80 film.mkv
  media_player_400 -a *.mp3                       ajouter à la file de la fenêtre déjà ouverte
  media_player_400 --new-instance film.mkv        forcer une nouvelle fenêtre
  media_player_400 --theme oled --accent rose --lang fr
  media_player_400 --info film.mkv                décrire le média en JSON puis quitter
  media_player_400 --fullscreen --paused film.mkv
  media_player_400 --ephemeral                    ne lit ni n'écrit réglages et historique
```

Tests, pilotage automatique, captures sans écran et scripts de build Windows : **`docs/DEVELOPMENT.md`** et **`docs/BUILD.md`**.

---

## 6. Raccourcis clavier

Source de vérité : `crates/400_Player/src/actions.rs` ; dans le lecteur, **F1** affiche l'aide et **Ctrl+K** la palette.

| Lecture | | Navigation | |
|---|---|---|---|
| Lecture / pause | `Espace`, `K` | Saut court / moyen / long | `←→`, `Maj+←→`, `Ctrl+←→` |
| Arrêt | `S` | Chapitre précédent / suivant | `Ctrl+PgUp` / `Ctrl+PgDn` |
| Suivant / précédent | `N`, `PgDn` / `P`, `PgUp` | Aller à un instant | `Ctrl+T` |
| Image suivante / précédente | `.` / `,` | | |
| Vitesse + / − / normale | `]` / `[` / `Retour arrière` | **Audio** | |
| Répéter / aléatoire | `L` / `R` | Volume + / − | `↑` / `↓` |
| Boucle A‑B | `Maj+L` | Muet | `M` |
| | | Changer de piste audio | `B` |
| **Image** | | Décalage audio − / + | `Ctrl+Z` / `Ctrl+X` |
| Plein écran | `F`, `F11`, `Alt+Entrée` | Égaliseur | `Ctrl+E` |
| Format d'image / ajustement | `A` / `Maj+A` | Mode nuit | `Maj+N` |
| Rotation / miroir | `Maj+R` / `Maj+F` | | |
| Zoom + / − / 100 % | `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | **Sous‑titres** | |
| Réinitialiser l'image | `Ctrl+Maj+R` | Changer de piste | `V` |
| Capture d'écran | `Maj+S` | Charger un fichier | `Ctrl+Maj+S` |
| Mode ambiance | `Maj+G` | Décalage − / + | `Z` / `X` |
| | | | |
| **Fichiers** | | **Fenêtre** | |
| Ouvrir un fichier / un dossier | `Ctrl+O` / `Ctrl+Maj+O` | Liste de lecture | `Ctrl+L` |
| Ouvrir un lien | `Ctrl+N`, `Ctrl+U` | Réglages | `Ctrl+P`, `Ctrl+,` |
| Ajouter des fichiers | `Ctrl+Maj+A` | Informations média / statistiques | `Ctrl+I`, `Ctrl+J` / `I` |
| | | Aide / palette | `F1`, `?` / `Ctrl+K`, `Ctrl+Maj+P` |
| | | Toujours au premier plan / temps restant | `Maj+T` / `T` |
| | | Quitter | `Ctrl+Q` |

---

## 7. Architecture

```text
┌─ media_player_400-engine ─────────────────────────────────────────────────────┐
│                                                                             │
│                      ┌───────────────────────────────┐                      │
│     fichier / URL ─► │ démultiplexeur (Pur Rust)     │                      │
│                      │ paquets bornés (≤ 48 Mio)     │                      │
│                      └───────────────┬───────────────┘                      │
│             ┌────────────────────────┼────────────────────────┐             │
│             ▼                        ▼                        ▼             │
│  ┌─────────────────────┐  ┌─────────────────────┐  ┌─────────────────────┐  │
│  │ décodeur vidéo      │  │ décodeur audio      │  │ sous-titres         │  │
│  │ pur Rust (+ rav1d)  │  │ rééchantillonnage   │  │ texte + bitmap RLE  │  │
│  │ + bwdif             │  │ EQ + mode nuit      │  │ (PGS/VobSub/DVB)    │  │
│  └──────────┬──────────┘  └──────────┬──────────┘  └──────────┬──────────┘  │
│             │                        │ anneau sans verrou     │             │
│             │                        ▼                        │             │
│             │             ┌─────────────────────┐             │             │
│             │             │ callback audio      │             │             │
│             │             │ (temps réel)        │             │             │
│             │             └──────────┬──────────┘             │             │
│             │ images ≤ 12            │ horloge maître         │ sous-titres │
└─────────────┬────────────────────────┬────────────────────────┬─────────────┘
              ▼                        ▼                        ▼
┌─────────────────────────────────────────────────────────────────────────────┐
│ media_player_400 : rendu wgpu · interface egui · MPRIS (Linux) · CLI        │
└─────────────────────────────────────────────────────────────────────────────┘
```

Les images sont présentées d'après l'**horloge maître**, fournie par la sortie audio ; sans audio, une horloge système la remplace.
Les files entre les fils sont bornées (paquets ≤ 48 Mio, images ≤ 12) et le callback audio ne prend aucun verrou (anneau `rtrb`).

| Crate | Rôle | Dépend de |
|---|---|---|
| `media_player_400-core` | Briques en Rust pur (`#![forbid(unsafe_code)]`) : réglages, playlist, sous‑titres, DSP (EQ, WSOLA, compresseur, spectre), fichiers, langues | — |
| `media_player_400-av1` | Wrapper sûr autour de `rav1d` (pur Rust `default-features = false`) pour le décodage AV1 | `rav1d` |
| `media_player_400-engine` | Lecture (`#![forbid(unsafe_code)]`) : démultiplexage 64 bits, décodeurs (`rff-*`, `oxideav-*`, `rust_h264`, `rust_h265`, `vp8-decoder`, AV1), `bwdif`, synchro A/V, `cpal`, aperçus | `media_player_400-core`, `media_player_400-av1`, `cpal` |
| `media_player_400` | L'application (`#![forbid(unsafe_code)]`) : rendu `wgpu`, interface `egui`, commandes, bureau Linux/Windows, CLI, pilotage | `core`, `engine` |

*(Trois crates décodeurs sont également vendored et patchés localement dans `crates/` via `[patch.crates-io]` : `oxideav-aac`, `oxideav-speex` et `rust_h264`.)*

Principes : rien ne bloque le fil de l'interface (D‑Bus, disque, réseau et veille vivent sur des fils dédiés) ; les données périmées sont
rejetées par **époque** plutôt qu'attendues ; chaque comportement corrigé a un test.

---

## 8. Structure du dépôt

```text
400_Player/
├── Cargo.toml · Cargo.lock · rust-toolchain.toml · rustfmt.toml
├── LICENSE-MIT · LICENSE-APACHE
├── README.md                    ← ce document
├── assets/                      polices (Inter, JetBrains Mono, Phosphor + licences), icônes SVG/PNG/ICO
├── crates/
│   ├── 400_media_player-core/   réglages, playlist, sous-titres, dsp/, langues, temps
│   ├── 400_media_player-av1/    wrapper sûr pour rav1d (AV1)
│   ├── 400_media_player-engine/
│   │   ├── src/                 container, codecs, rff_dec, adpcm, animvideo, avi, flv, fmp4, gifanim, losslessfiles, mpeg12, mpegps, mpegts, rawaudio, rawvideo, reorder, streamsar, deinterlace, subs, audio_out, thumbs, player…
│   │   ├── tests/               playback.rs (37 tests E2E) · real_media.rs (207 tests d'intégrité vs ffmpeg)
│   │   └── examples/            headless.rs (lecteur sans UI) · decode_dump.rs (diagnostic flux)
│   ├── 400_media_player/        l'application (`src/main.rs`, ui/, video/, desktop/…)
│   └── oxideav-aac · oxideav-speex · rust_h264    overrides locaux ([patch.crates-io])
├── NOTICE                       mentions tierces (polices + crates Rust et décodeurs)
├── README.en.md                 version anglaise résumée
├── docs/
│   ├── ARCHITECTURE.md          détails des 4 crates, démultiplexeurs et décodeurs
│   ├── AUDIT.md                 rapport d'audit v0.2.0 et correctifs appliqués
│   ├── BUILD.md                 prérequis Linux / Windows et commandes de compilation
│   ├── DEVELOPMENT.md           compiler, tester, pilotage automatique, captures
│   ├── PERFORMANCE.md           bornes mémoire et temps réel
│   ├── SHORTCUTS.md             référence des 58 raccourcis, gestes et options CLI
│   └── screenshots/             13 captures de l'interface
├── packaging/
│   ├── 400_media_player.desktop
│   ├── io.400_media_player.400_media_player.metainfo.xml
│   ├── install.sh               script d'installation / désinstallation FHS
│   ├── debian/build-deb.sh      construction du paquet .deb
│   ├── appimage/build-appimage.sh
│   ├── flatpak/io.400_media_player.400_media_player.yml
│   └── windows/build-windows.ps1
├── tools/                       gen_icon.py, gen_assets.py
└── .github/workflows/           ci.yml, release.yml
```

---

## 9. Ce qui a été vérifié — et ce qui ne l'a pas été

### Vérifié (exécuté, résultats réels — dernière validation le 1er décembre 2026 sous Windows 11 `x86_64`)

| Contrôle | Résultat |
|---|---|
| `cargo test --workspace --locked -- --test-threads=1` | **589 tests, 0 échec** : application 97 · av1 3 · core 78 · moteur (unitaires) 166 · `playback.rs` 37 · `real_media.rs` 207 · doc‑test 1 *(les tests D‑Bus/MPRIS `desktop::linux` sont compilés uniquement sous Linux)* |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | **0 avertissement** |
| `cargo fmt --all -- --check` | propre |
| Intégrité codecs & conteneurs vs référence `ffmpeg` (H.264/HEVC/AV1/VP9/VP8/MPEG-1/2/4/ProRes/FFV1/HuffYUV/UtVideo/Cinepak/QTRLE/MSVC, AAC/AC-3/E-AC-3/DTS/Opus/Vorbis/Speex/FLAC/ALAC/WavPack/TTA/MP1-3/ADPCM/PCM, MP4/fMP4/MKV/WebM/AVI/FLV/Ogg/TS/PS/IVF/GIF/WAV/AIFF/CAF/AU) | **207 / 207 tests réussis** dans `real_media.rs` (200 décodés conformes + 6 formats non supportés refusés proprement + `every_case_has_a_test`) |
| Lecture complète bout en bout, synchro A/V, recherches précises/rapides, pause, vitesse WSOLA, image par image, tempête de recherches, reprise, sous‑titres, **désentrelacement `bwdif`** et recherches MPEG‑PS | **37 / 37 tests réussis** dans `playback.rs` (sortie audio virtuelle + générateur FFmpeg) |
| Rendu GPU `wgpu` hors écran (`gpu_tests.rs`) | vérifié dans la suite unitaire de `media_player_400` sur adaptateur GPU Windows |
| MPRIS, fenêtre unique, protection du nom de bus (`desktop::linux`) | tests D‑Bus privés prévus sous Linux (`cfg(target_os = "linux")`, non exécutés sous Windows) |
| Interface : 13 captures d'écrans (thèmes clair / sombre / OLED, FR / EN) | `docs/screenshots/` |

> Les tests d'intégration du moteur (`playback.rs`, `real_media.rs`) utilisent `ffmpeg` / `ffprobe` pour générer leurs médias et références de comparaison, et s'ignorent si ces outils sont absents (`REAL_MEDIA_REQUIRED=1` pour exiger leur présence).

### Non vérifié (à ne pas croire sur parole)

* **Aucune écoute réelle sur matériel audio** dans la suite automatisée (la suite utilise la sortie audio virtuelle).
* **Décodage matériel** : désactivé par défaut (`hwaccel.rs`, activable uniquement via `400_MEDIA_PLAYER_HWDEC`) ; **HDR sur écran HDR réel** non mesuré visuellement en CI.
* **macOS : jamais compilé.** Wayland natif, HiDPI et multi‑écrans : non testés.
* **Aucune mesure de performance comparative** : « plus léger / plus rapide que VLC » reste un objectif d'architecture, **pas un benchmark publié**.
* **CI distante GitHub Actions** : workflows mis à jour sur `stable`, mais exécution distante actuellement bloquée sur le compte GitHub par une restriction de facturation (*billing lock*).

### Limites connues

* En désentrelacement, la **toute dernière image** d'un flux est filtrée sans image suivante (qualité réduite sur cette seule image).
* Décodage matériel = copie vers la mémoire système (un passage mémoire par image), pas de zéro‑copie.
* Raccourcis non reconfigurables ; pas de menus interactifs DVD/Blu‑ray.

---

## 10. 400_Player face à VLC, honnêtement

| | VLC | 400_Player (aujourd'hui) |
|---|---|---|
| Maturité, plateformes | des décennies ; Windows, macOS, Linux, mobiles… | 0.1.0 ; Linux et Windows validés (macOS non testé) |
| Codecs et formats | très large (FFmpeg + modules propres) | décodeurs natifs pur Rust (H.264, HEVC, AV1, VP9, VP8, MPEG-1/2/4, ProRes, FFV1, AAC, AC-3/E-AC-3, DTS, Opus, Vorbis, Speex, FLAC, ALAC, WavPack, TTA…) |
| Interface | classique (Qt), très configurable | moderne (thème nocturne, verre dépoli, palette de commandes), **peu** configurable |
| Rendu | selon la plateforme | un seul chemin `wgpu` (YUV → RGB, HDR → SDR sur GPU) |
| Sous‑titres | texte **et** image | texte **et** image (SRT, VTT, ASS/SSA, `mov_text`, TTML, PGS, VobSub, DVB) |
| Disques, diffusion, transcodage, extensions | oui | **non** |
| Sûreté mémoire | C / C++ | Rust (`#![forbid(unsafe_code)]` sur `core`/`engine`/`app`, `rav1d` isolé dans `media_player_400-av1` ; 0 FFmpeg, 0 DLL) |
| Performances | à comparer sur votre machine | **non mesurées** (un objectif, pas un résultat) |

400_Player vise un lecteur **plus simple, plus beau et plus réactif** pour la lecture du quotidien, pas la parité fonctionnelle avec VLC.

---

## 11. Licences et mentions

* Code de 400_Player : **MIT ou Apache‑2.0**, au choix (`LICENSE-MIT`, `LICENSE-APACHE`). Choix posé par défaut dans `Cargo.toml` : **à confirmer**.
* Polices **Inter** et **JetBrains Mono** (SIL OFL 1.1), icônes **Phosphor** (MIT) : licences dans `assets/fonts/`.
* 400_Player n'est **pas** affilié à VideoLAN ; « VLC » est une marque de VideoLAN.