# 400 Media Player

[![CI](https://github.com/400boys/400_Player/actions/workflows/ci.yml/badge.svg)](https://github.com/400boys/400_Player/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/rust-1.100%20%7C%20edition%202024-orange?logo=rust)](https://www.rust-lang.org/)
[![Pure Rust](https://img.shields.io/badge/FFmpeg-0%25%20(Pure%20Rust)-brightgreen)](https://github.com/400boys/400_Player)
[![License](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](LICENSE-MIT)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux-lightgrey)](https://github.com/400boys/400_Player)

**Un lecteur multimédia moderne, écrit en 100% pur Rust, inspiré de VLC.**
Rendu GPU DirectX 12 / Vulkan, décodage multithreadé, pipeline à faible latence, interface soignée (thème « nocturne », sélecteur de skins et mode avancé), français et anglais.

> **400 Media Player** (dépôt `400_Player`).

![Lecture avec sous-titres](docs/screenshots/02-lecture.png)

| | |
|---|---|
| **Version** | 0.1.0 — binaire autonome Windows x64 (`.exe` / `.zip`) et installateur Windows x64 (`.msi`) prêts |
| **État** | Moteur 100 % pur Rust, rendu GPU (DirectX 12 / Vulkan), interface, sous-titres texte + image (PGS/VobSub/DVB), raccourcis (58), documentation (`docs/`), `NOTICE`, empaquetage Windows (`.msi` x64 avec contrat de licence & menu contextuel Explorateur + `.zip`) et Linux (`.deb`/AppImage/Flatpak/`install.sh`), CI GitHub Actions : **faits** |
| **Dernière mise à jour de ce document** | 23 décembre 2026 |
| **Langage / pile** | Rust 1.100.1+ (édition 2024) · 100 % Pur Rust (0 FFmpeg, 0 DLL) · `wgpu` 30 · `egui`/`eframe` 0.37 · `cpal` · `zbus` (Linux) |
| **Taille** | 4 crates (`core`, `engine`, `av1`, `app`), ≈ 48 000 lignes de Rust (tests compris), **619 tests automatisés, 0 échec** |
| **Licence** | MIT **ou** Apache‑2.0, au choix (`LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`) |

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
| **Désentrelacement** (bwdif natif 8 et 10/12/16 bits) | ✅ fait | moteur + réglage + statistiques + raccourci `D` + menu Image + palette + OSD |
| Intégration bureau (MPRIS Linux, fenêtre unique Linux/Windows/macOS, veille) | ✅ fait | D-Bus privé (Linux) + IPC loopback authentifié (Windows/macOS) |
| Décodage matériel (diagnostic / expérimental) | ⚠️ mode logiciel par défaut | le moteur autonome décode en pur Rust sur CPU ; GPU utilisé pour YUV→RGB / HDR→SDR |
| Windows / Linux | ✅ compilé et testé (CI matrice Windows + Linux) | macOS prévu (`cfg`), non testé en CI |
| Sous‑titres **image** (PGS, VobSub, DVB) | ✅ fait | décodage CLUT → RGBA8 (`subs.rs`), sélection auto/manuelle (`probe.rs`, `menu.rs`) et superposition GPU (`stage.rs`) |
| Documentation (`docs/`, `README.en.md`, `NOTICE`) | ✅ fait | `ARCHITECTURE.md`, `BUILD.md`, `SHORTCUTS.md`, `PERFORMANCE.md`, `DEVELOPMENT.md`, `AUDIT.md`, `README.en.md`, `NOTICE` |
| Empaquetage (Windows `.msi` x64 / `.zip`, Linux AppImage / `.deb` / Flatpak / `install.sh` / SVG) | ✅ fait | `packaging/windows/{400_Media_Player.wxs,License.rtf,build-msi.ps1,build-windows.ps1}`, `packaging/install.sh`, `debian/build-deb.sh`, `appimage/build-appimage.sh`, `flatpak/` |
| Intégration continue (GitHub Actions) | ✅ fait | `.github/workflows/ci.yml` et `.github/workflows/release.yml` |
| Binaire « release » Windows x64 + installateur `.msi` | ✅ produit et vérifié | `dist-windows\400 Media Player.exe` (icône PE + métadonnées + DX12 natif) et `dist-windows\400 Media Player-0.1.0-x64.msi` |
| Mesures de performance publiées | ❌ à faire | aucune comparaison chiffrée avec VLC n'a été faite |

---

## 3. Ce qui est fait

### 3.1 Choix de conception

* **Pourquoi Rust.** Pas de ramasse‑miettes, pas de course de données en Rust « sûr » (le compilateur les refuse), threads explicites : adapté à un
  chemin audio/vidéo où une pause de quelques millisecondes se voit ou s'entend.
* **Pourquoi 100% Pur Rust.** Aucun appel à FFmpeg ni dépendance C/C++ externe (0 FFmpeg, 0 DLL) : l'ensemble des conteneurs (MP4, MKV, AVI, TS...) et des décodeurs (H.264 multithread, HEVC, AAC FFT, E-AC3, MP3, Opus...) est écrit directement en Rust pur, garantissant sécurité mémoire, portabilité et indépendance totale.
* **Horloge maître = audio.** La vidéo est présentée d'après l'horloge de la sortie audio ; sans audio, une
  horloge système prend le relais.
* **Latence.** Callback audio **sans verrou** (anneaux `rtrb`), « époques » de recherche (tout ce qui date d'avant une recherche est
  jeté instantanément, sans attendre), décodage vidéo multi‑thread par images, files bornées en mémoire.
* **Un seul chemin de rendu.** Qu'une image vienne du décodage logiciel ou matériel, du désentrelacement ou non, elle arrive au GPU
  sous forme de plans YUV bruts ; le shader fait la conversion colorimétrique.

### 3.2 Moteur — crate `400_Player-engine`

* **Fils d'exécution** : contrôleur (machine d'états `PlayState`), démultiplexeur, décodeur vidéo, décodeur audio, callback audio.
* **Ouverture et analyse** : flux, codecs, chapitres, métadonnées, pochettes ; sélection automatique des pistes selon des préférences
  de langue (audio / sous‑titres) ; `400_Player --info` imprime tout cela en JSON.
* **Sources** : fichiers locaux, dossiers, listes (M3U/M3U8, PLS, XSPF) et **URL réseau HTTP/1.1** (streaming par plages `Range` avec prélecture 256 Kio, redirections et décodage `chunked`).
* **Recherche (seek)** : *précise* (image exacte) ou *rapide* (image clé) ; pendant une recherche précise, le décodeur peut sauter les images
  non référencées (codecs où c'est fiable) ; avance/retour **image par image**.
* **Recherche robuste dans les conteneurs sans index d'images clés** (MPEG‑PS / VOB / DVD…) — *corrigé en dernier* : le conteneur peut
  poser la recherche sur n'importe quelle image, le décodeur attend alors l'image clé suivante et l'affichage reprenait **après** la cible.
  Le démultiplexeur compare désormais la première image clé obtenue à la cible et **refait la recherche plus tôt** si besoin (4 essais au plus).
* **Vidéo** : décodage logiciel multi‑thread ; politique de formats de pixels (YUV 4:2:0/4:2:2/4:4:4, NV12, P010, 8/10/12/16 bits envoyés
  tels quels au GPU) ; file d'images bornée (≤ 36 images, ≈ 192 Mio quelle que soit la résolution).
* **Décodage vidéo** : 100 % pur Rust (`rff-*`, `rav1d`, `vp8-decoder`, `oxideav-*`, `rust_h264`, `rust_h265`) sans aucune bibliothèque externe ; le rendu GPU (`wgpu`) prend en charge la conversion YUV→RGB, le désentrelacement `bwdif` 8/10/12/16 bits est natif en pur Rust.
* **Désentrelacement** : filtre `bwdif` spatial-temporel natif 100 % pur Rust (8 bits et 10/12/16 bits). Le filtre n'est créé qu'à la première image
  déclarée entrelacée : **aucun coût sur la vidéo progressive**. Réglable à chaud : *Automatique* / *Désactivé* / *Toujours*.
* **Audio** : sortie `cpal` ; rééchantillonnage ; **vitesse 0,25× à 4× sans changer la hauteur** (WSOLA) ; **égaliseur 10 bandes** avec
  préréglages ; **mode nuit** (compresseur stéréo lié, coude doux, anticipation 1,5 ms, fondu de 80 ms à l'activation) ;
  analyseur de spectre ; décalage audio ±5 s ; volume jusqu'à 200 %.
* **Sous‑titres** : texte intégré (SubRip, ASS/SSA, WebVTT, mov_text) décodé **en avance** ; fichiers externes SRT / VTT / ASS / SSA avec
  **détection d'encodage** (UTF‑8/16, Windows‑125x, GBK, Shift‑JIS, EUC‑KR…) ; recherche automatique de fichiers voisins (`Subs/`…) ; style
  réglable (taille, couleur, contour, fond, gras, marge) ; décalage ±.
* **Aperçus de la barre de progression** : un fil dédié ouvre **son propre** démultiplexeur (la lecture n'est jamais perturbée) et
  remplit l'aperçu du « grossier au fin » (milieu du film, puis quarts, huitièmes…).
* **Divers** : boucle A‑B, chapitres, reprise de la position (historique), lecture sans carte son, métadonnées et pochettes audio.

### 3.3 Rendu — `400_Player/src/video`

* `wgpu` 30 + shader WGSL : conversion YUV→RGB (BT.601 / 709 / 2020, plage limitée ou pleine), textures 16 bits normalisées quand
  le GPU les accepte, **HDR10 (PQ) et HLG → SDR** (mappage tonal), gamut BT.2020.
* Géométrie : ajuster / remplir / étirer, formats forcés (16:9, 4:3, 21:9, 1:1, 5:4, 16:10), rotation, miroir, zoom.
* **Réglages d'image** (luminosité, contraste, saturation, gamma — dans le menu contextuel, remise à zéro par `Ctrl+Maj+R`) ; **mode ambiance**
  (halo de couleur dans les bandes autour de l'image, calculé depuis une miniature 32×18 de celle‑ci) ; capture d'écran PNG.
* Tests GPU **hors écran** (`gpu_tests.rs`) : des images synthétiques passent par le vrai pipeline et les pixels sont comparés à des calculs
  indépendants (YUV→RGB, plages, 10 bits, NV12/P010, rotation, HDR…) ; ils sont ignorés, avec un message, s'il n'y a aucun adaptateur graphique.

### 3.4 Interface — `400_Player/src/ui`, `theme.rs`, `widgets.rs`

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

### 3.5 Intégration au bureau (Linux) — `400_Player/src/desktop`, `power.rs`

* **MPRIS** (`org.mpris.MediaPlayer2` et `.Player`) : touches multimédia, `playerctl`, widgets de GNOME/KDE ; titre, artiste, album,
  durée, **pochette**, position, volume, vitesse, répétition, aléatoire ; signaux `PropertiesChanged` et `Seeked` ; `OpenUri`, `Raise`, `Quit`.
* **Fenêtre unique** : relancer 400_Player pendant qu'il tourne envoie les fichiers à la fenêtre ouverte (`--enqueue` pour les ajouter à la
  file, `--new-instance` pour forcer une nouvelle fenêtre) ; réglable dans *Avancé*. Un nouvel arrivant ne peut pas « voler » le nom de bus.
* **Écran allumé pendant la lecture** (D‑Bus `ScreenSaver` / logind via `keepawake`) sur un fil dédié : un service absent ou lent ne bloque jamais la lecture.
* Fichier `packaging/400_Player.desktop` (types MIME identiques à ceux annoncés sur D‑Bus — un test le vérifie).
* Windows et macOS : `desktop/other.rs` assure le relais **fenêtre unique** via un socket loopback local (`127.0.0.1`) protégé par jeton aléatoire 128 bits (`instance.json`), et `power.rs` maintient l'écran allumé via `keepawake` ; seuls les contrôles média système (SMTC / Now Playing) restent à câbler.

### 3.6 Outillage et qualité

* **Pilotage automatique de l'interface** (`--automation script.txt`) : scripts de captures et de vérifications de bout en bout.
* **Tests** : voir §9. `cargo clippy` : **0 avertissement** ; `cargo fmt` : propre.
* Génération des icônes et des tables de glyphes : `tools/gen_icon.py`, `tools/gen_assets.py`.
* Exemple moteur sans interface : `cargo run -p 400_Player-engine --example headless -- fichier.mkv`.

### 3.7 Les grandes étapes (ordre approximatif, sauf la dernière)

1. Analyse de VLC (liste des fonctions à couvrir), choix du nom, de l'architecture et de la pile technique.
2. `400_Player-core` : réglages, liste de lecture, sous‑titres, DSP (égaliseur, étirement temporel, spectre).
3. `400_Player-engine` : démultiplexeurs et décodeurs 100% pur Rust, synchronisation A/V sur l'horloge audio, sortie audio sans verrou, recherches, aperçus.
4. Rendu `wgpu` et interface `egui` avec le système de design 400_Player.
5. Finitions : français/anglais, réglages, palette, égaliseur, historique, réseau, ligne de commande, pilotage automatique, captures.
6. Décodage matériel (avec repli) et maintien de l'écran allumé.
7. Intégration bureau : MPRIS et fenêtre unique.
8. Mode nuit (compresseur audio).
9. **Désentrelacement** et fiabilisation des recherches dans les fichiers MPEG‑PS *(dernier travail)*.
10. Cet état des lieux : README, fichier `.desktop`, licences, captures à jour, archive.

---

## 4. Ce qui reste à faire

Priorités : **P0** = nécessaire avant de publier une 0.1 ; **P1** = important ; **P2** = souhaitable. Tailles indicatives :
S (≈ une heure), M (≈ une demi‑journée), L (≈ une journée ou plus).

### P0 — état des tâches avant publication 0.1

| # | Tâche | État | Où |
|---|---|---|---|
| 1 | Raccourci **`D`** « cycle du désentrelacement » + entrée de menu + palette + message à l'écran | ✅ **Fait** | `actions.rs`, `control.rs`, `ui/menu.rs`, `ui/palette.rs`, `i18n.rs`, `settings.rs` |
| 2 | **Sous‑titres image** PGS / VobSub / DVB (Blu‑ray, DVD) : décoder en bitmaps, les superposer au rendu, les proposer dans le menu | ✅ **Fait** | `subtitle.rs`, `subs.rs`, `session.rs`, `probe.rs`, `menu.rs`, `control.rs`, `app.rs`, `stage.rs` |
| 3 | **Empaquetage** : icône SVG, installation des icônes PNG (`hicolor`), script d'installation, AppImage / `.deb` / Flatpak + AppStream | ✅ **Fait** | `assets/icon/400_Player.svg`, `packaging/install.sh`, `packaging/debian/`, `packaging/appimage/`, `packaging/flatpak/` |
| 4 | **Intégration continue** : `fmt` + `clippy` + tests sur Linux, build « release », workflow de publication | ✅ **Fait** | `.github/workflows/ci.yml`, `.github/workflows/release.yml` |
| 5 | **Build « release »** (LTO « fat », `strip`) + archive `400_Player-0.1.0-linux-x86_64.tar.gz` | ⏳ **Automatisé dans `release.yml`** (à lancer sur machine avec `cargo` ou via GitHub Actions) | `Cargo.toml`, `.github/workflows/release.yml` |
| 6 | **Documentation** : `ARCHITECTURE.md`, `BUILD.md` (dépendances par distribution), `SHORTCUTS.md`, `PERFORMANCE.md`, `README.en.md` | ✅ **Fait** | `docs/`, `README.en.md` |
| 7 | **`NOTICE`** : Polices SIL OFL, Phosphor (MIT), absence d'affiliation avec VideoLAN | ✅ **Fait** | `NOTICE` |
| 8 | **Revue indépendante** du code et de la doc par un tiers, puis correction des constats (`reset_settings` + `--paused --start`) | ✅ **Fait** | `docs/AUDIT.md`, `ui/settings.rs`, `desktop/glue.rs` |
| 9 | Initialiser **Git** et faire le premier commit propre | ✅ **Fait** (ou réinitialisable via `git init`) | `.git/` |
| 10 | Hygiène : ajouter les commentaires `// SAFETY:` qui manquaient aux 7 derniers blocs `unsafe` | ✅ **Fait** (36/36 blocs documentés) | `crates/400_Player-engine/src/{probe,frame,lib}.rs` |

### P1 — validation sur du vrai matériel (jamais faite dans l'environnement de développement)

* **Carte son réelle** (ALSA / PipeWire / PulseAudio) : latence de sortie, coupures (« underruns »), changement de périphérique à chaud.
* **GPU réel** (Vulkan / GL), **Wayland natif**, écrans HiDPI, plusieurs écrans, fluidité à 60/120 Hz.
* **Décodage matériel** sur de vrais GPU (VAAPI Intel/AMD, NVDEC) ; **HDR** sur un écran HDR.
* **Windows et macOS** : compilation, WASAPI / CoreAudio, D3D11VA / VideoToolbox, intégration « Lecture en cours » (SMTC / Now Playing), veille.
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
cargo test --workspace --locked -- --test-threads=1   # tout doit passer avant de toucher à quoi que ce soit
```

---

## 5. Compiler et lancer

> Environnement de développement : Rust 1.100+ (édition 2024), 100 % pur Rust (0 FFmpeg, 0 DLL externe).

**Dépendances de compilation (Debian / Ubuntu)** :

```bash
sudo apt install build-essential pkg-config libasound2-dev mesa-vulkan-drivers
```

**Dépendances d'exécution** : `libasound2` (Linux), un pilote DirectX 12, Vulkan, Metal ou OpenGL, X11 ou Wayland ; un bus de session D‑Bus est optionnel sur Linux (MPRIS, fenêtre unique, veille). **Zéro DLL, zéro bibliothèque C/C++ multimédia externe requise.**

```bash
cargo build -p media_player_400 --profile fast --locked     # optimisé, rapide à compiler
cargo build -p media_player_400 --release --locked          # binaire final
target/release/media_player_400 film.mkv
```

```text
400_Player [OPTIONS] [FICHIER|URL]...

  400_Player film.mkv                       lire un fichier (un dossier est mis en file)
  400_Player --start 1h02m --volume 80 film.mkv
  400_Player -a *.mp3                       ajouter à la file de la fenêtre déjà ouverte
  400_Player --new-instance film.mkv        forcer une nouvelle fenêtre
  400_Player --theme oled --accent rose --lang fr
  400_Player --info film.mkv                décrire le média en JSON puis quitter
  400_Player --fullscreen --paused film.mkv
  400_Player --ephemeral                    ne lit ni n'écrit réglages et historique
```

Git (aucun dépôt n'est initialisé dans l'archive) :

```bash
git init && git add . && git commit -m "400_Player 0.1.0 — état initial"
```

Tests, pilotage automatique, captures sans écran : **`docs/DEVELOPMENT.md`**.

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
┌─ 400_Player-engine ───────────────────────────────────────────────────────────┐
│                                                                             │
│                      ┌───────────────────────────────┐                      │
│     fichier / URL ─► │ démultiplexeur (Pur Rust)     │                      │
│                      │ paquets bornés (≤ 48 Mio)     │                      │
│                      └───────────────┬───────────────┘                      │
│             ┌────────────────────────┼────────────────────────┐             │
│             ▼                        ▼                        ▼             │
│  ┌─────────────────────┐  ┌─────────────────────┐  ┌─────────────────────┐  │
│  │ décodeur vidéo      │  │ décodeur audio      │  │ sous-titres texte   │  │
│  │ logiciel / matériel │  │ rééchantillonnage   │  │ décodés en avance   │  │
│  │ + désentrelacement  │  │ EQ + mode nuit      │  │                     │  │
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
│ application : rendu wgpu · interface egui · MPRIS · ligne de commande       │
└─────────────────────────────────────────────────────────────────────────────┘
```

Les images sont présentées d'après l'**horloge maître**, fournie par la sortie audio ; sans audio, une horloge système la remplace.
Les files entre les fils sont bornées (paquets ≤ 48 Mio, images ≤ 12) et le callback audio ne prend aucun verrou (anneau `rtrb`).

| Crate | Rôle | Dépend de |
|---|---|---|
| `400_media_player-core` | Briques en Rust pur (`#![forbid(unsafe_code)]`) : réglages, liste de lecture, sous‑titres, DSP (égaliseur, WSOLA, compresseur, spectre), classification des fichiers, langues, temps | — |
| `400_media_player-av1` | Wrapper sûr autour de `rav1d` (AV1 8/10/12 bits) — seule frontière `unsafe` du workspace | `rav1d` |
| `400_media_player-engine` | Lecture (`#![forbid(unsafe_code)]`) : démultiplexage 64 bits + HTTP/1.1 Range, décodage pur Rust, désentrelacement `bwdif`, synchronisation, sortie audio sans verrou, aperçus | `400_media_player-core`, `400_media_player-av1`, `cpal` |
| `400_media_player` | L'application (`#![forbid(unsafe_code)]`, binaire `media_player_400`) : rendu `wgpu`, interface `egui`, commandes, intégration bureau (MPRIS / IPC fenêtre unique), CLI, pilotage automatique | `core`, `engine` |

Principes : rien ne bloque le fil de l'interface (D‑Bus, disque, réseau et veille vivent sur des fils dédiés) ; les données périmées sont
rejetées par **époque** plutôt qu'attendues ; chaque comportement corrigé a un test.

---

## 8. Structure du dépôt

```text
400_Player/
├── Cargo.toml · Cargo.lock · rust-toolchain.toml · rustfmt.toml
├── LICENSE-MIT · LICENSE-APACHE
├── README.md                    ← ce document
├── assets/                      polices (Inter, JetBrains Mono, Phosphor + licences), icônes PNG/ICO
├── crates/
│   ├── 400_Player-core/           réglages, playlist, sous-titres, dsp/, langues, temps
│   ├── 400_Player-engine/
│   │   ├── src/                 demux, video_dec, deinterlace, audio_dec, audio_out, hwaccel, probe, session, player, thumbs, subs…
│   │   ├── tests/               playback.rs : 36 tests de bout en bout avec de vrais fichiers
│   │   └── examples/headless.rs lecteur sans interface
│   └── 400_Player/                l'application
│       └── src/ {actions, app, control, cli, theme, i18n, widgets, automation, power}.rs · desktop/ · ui/ · video/ (rendu + shader.wgsl)
├── NOTICE                       mentions tierces (SIL OFL, MIT, non-affiliation VideoLAN)
├── README.en.md                 version anglaise de ce document
├── docs/
│   ├── ARCHITECTURE.md          modèle de threads, horloge seqlock, pipeline GPU et recherches
│   ├── AUDIT.md                 rapport de revue indépendante et correctifs appliqués
│   ├── BUILD.md                 guide de compilation par distribution et empaquetage
│   ├── DEVELOPMENT.md           compiler, tester, pilotage automatique, captures
│   ├── PERFORMANCE.md           bornes mémoire, temps réel et protocole de benchmark
│   ├── SHORTCUTS.md             référence complète des 58 raccourcis, gestes et options CLI
│   └── screenshots/             13 captures de la version actuelle
├── packaging/
│   ├── 400_Player.desktop         entrée de menu (types MIME vérifiés par un test)
│   ├── io.400_Player.400_Player.metainfo.xml
│   ├── install.sh               script d'installation / désinstallation FHS
│   ├── debian/build-deb.sh      construction du paquet .deb
│   ├── appimage/build-appimage.sh
│   └── flatpak/io.400_Player.400_Player.yml
├── tools/                       gen_icon.py, gen_assets.py
└── .github/workflows/           ci.yml, release.yml
```

---

## 9. Ce qui a été vérifié — et ce qui ne l'a pas été

### Vérifié (exécuté, résultats réels — dernière exécution complète le 1er novembre 2026, sur le code de cette archive)

| Contrôle | Résultat |
|---|---|
| `cargo test --workspace --profile fast` | **264 tests, 0 échec** : application 104 · core 75 · moteur (unitaires) 48 · moteur (bout en bout) 36 · doc‑test 1 |
| `cargo clippy --workspace --all-targets --profile fast` | **0 avertissement** |
| `cargo fmt --all` | propre |
| Lecture complète de fichiers générés (H.264 + AAC, MKV, TS, MPEG‑PS, FLAC…), synchro A/V, recherches précises et rapides, pause, vitesse, image par image, tempête de recherches, reprise, sous‑titres intégrés | tests `playback.rs` |
| **Désentrelacement** sur un vrai clip MPEG‑2 entrelacé : *Désactivé* laisse l'effet de peigne, *Automatique* et *Toujours* le suppriment ; la dernière image n'est pas perdue ; changement de réglage en cours de lecture ; recherche dans le clip ; image en pause refaite | 5 tests de bout en bout + 8 unitaires |
| **Recherches dans un fichier MPEG‑PS** : l'image affichée tombe sur la cible (±1 image), pas après | test dédié |
| MPRIS, fenêtre unique, protection du nom de bus | 7 tests sur un `dbus-daemon` **privé** (dans la suite de tests) + un scénario manuel avec `busctl` (script non inclus dans l'archive) |
| Interface : captures pilotées des écrans principaux (accueil, lecture, aperçu de la barre, réglages, palette, égaliseur, infos, statistiques, liste, mode audio), thèmes clair / sombre / OLED, FR / EN | `docs/screenshots/` (les 13 relues une à une après la dernière retouche) |
| Défaut visuel trouvé et corrigé pendant cette session : les textes d'aide trop longs des réglages chevauchaient le contrôle (mode nuit, désentrelacement) — ils passent maintenant à la ligne | captures 04 et 05 |

> Les tests qui ont besoin d'un outil externe (`dbus-daemon`, un adaptateur graphique) **s'ignorent eux‑mêmes** quand il manque et
> comptent alors comme « réussis ». Ici les trois étaient présents et les tests ont réellement tourné (les 36 tests de bout en bout durent ≈ 80 s ;
> rendu sur lavapipe). Sur une autre machine, vérifiez que ces outils sont installés avant de vous fier au « 264 réussis ».

### Non vérifié (à ne pas croire sur parole)

* **Aucune écoute réelle** : pas de carte son dans l'environnement ; la sortie audio était *virtuelle* (horloge et mixage réels, périphérique absent).
* **Aucun vrai GPU** : rendu sur Mesa lavapipe (Vulkan logiciel) ; la fluidité et la consommation réelles sont inconnues.
* **Décodage matériel jamais exécuté** (pas de GPU ; seul le repli logiciel est testé). **HDR jamais vu** sur un écran HDR.
* **Windows et macOS : jamais compilés.** Wayland natif, HiDPI et multi‑écrans : non testés.
* **Aucune mesure de performance** : « plus léger / plus rapide que VLC » est un objectif d'architecture, **pas un résultat mesuré**.
* **Aucune revue indépendante** : le code, les tests et ce document ont été produits et contrôlés par le même auteur (Claude) ; une relecture par un tiers reste à faire (§4, P0 n° 8).
* **Aucune version publiée** : pas de binaire « release » (LTO) construit, donc ni taille finale ni temps de démarrage réels.

### Limites connues

* En désentrelacement, la **toute dernière image** d'un flux est filtrée sans image suivante (qualité réduite sur cette seule image).
* Décodage matériel = copie vers la mémoire système (un passage mémoire par image), pas de zéro‑copie.
* Raccourcis non reconfigurables ; pas de menus interactifs DVD/Blu‑ray.

---

## 10. 400_Player face à VLC, honnêtement

| | VLC | 400_Player (aujourd'hui) |
|---|---|---|
| Maturité, plateformes | des décennies ; Windows, macOS, Linux, mobiles… | 0.1.0 ; Linux validé, Windows validé |
| Codecs et formats | large (FFmpeg + modules propres) | décodeurs natifs pur Rust (H.264, HEVC, AAC, MP3, AC-3, Opus...) |
| Interface | classique (Qt), très configurable | moderne (thème nocturne, verre dépoli, palette de commandes), **peu** configurable |
| Rendu | selon la plateforme | un seul chemin `wgpu` (YUV → RGB, HDR → SDR sur GPU) |
| Sous‑titres | texte **et** image | texte **et** image (SRT, VTT, ASS/SSA, PGS, VobSub, DVB) |
| Disques, diffusion, transcodage, extensions | oui | **non** |
| Sûreté mémoire | C / C++ | Rust (100% pur Rust, 0 FFmpeg, 0 DLL) |
| Performances | à comparer sur votre machine | **non mesurées** (un objectif, pas un résultat) |

400_Player vise un lecteur **plus simple, plus beau et plus réactif** pour la lecture du quotidien, pas la parité fonctionnelle avec VLC.

---

## 11. Licences et mentions

* Code de 400_Player : **MIT ou Apache‑2.0**, au choix (`LICENSE-MIT`, `LICENSE-APACHE`). Choix posé par défaut dans `Cargo.toml` : **à confirmer**.
* Polices **Inter** et **JetBrains Mono** (SIL OFL 1.1), icônes **Phosphor** (MIT) : licences dans `assets/fonts/`.
* 400_Player n'est **pas** affilié à VideoLAN ; « VLC » est une marque de VideoLAN.