# Développer 400_media_player

Ce document décrit la façon de compiler, de tester et de vérifier visuellement le lecteur.

## Prérequis (Linux / Windows)

| Quoi | Pourquoi |
|---|---|
| Rust `stable` ≥ 1.95 (`rust-toolchain.toml`), édition 2024 | compilateur |
| `libasound2-dev` et `pkg-config` (Linux uniquement) | sortie audio (`cpal` / ALSA) |
| Bibliothèques X11 / Wayland (`libxkbcommon-dev`, `libwayland-dev`, `libx11-dev`, etc., Linux uniquement) | fenêtrage (`eframe` / `winit`) |
| Un pilote Vulkan, DirectX 12, Metal ou OpenGL | rendu `wgpu` (en CI : Mesa « lavapipe », rendu logiciel) |
| `ffmpeg` et `ffprobe` (binaires, optionnels) | les tests d'intégration (`playback.rs`) et d'intégrité (`real_media.rs`) fabriquent et comparent des médias avec eux ; ils sont **ignorés** s'ils manquent (`REAL_MEDIA_REQUIRED=1` pour forcer l'échec) |
| `dbus-daemon` (optionnel, Linux) | tests du bus de session MPRIS / instance unique, ignorés s'il manque |
| `xvfb`, `xdotool` (optionnel, Linux) | captures d'écran et scripts d'interface sans écran |

> Aucune dépendance à `libclang` ni aux bibliothèques de développement FFmpeg (`libav*-dev`) : le lecteur et ses décodeurs compilent à 100 % en Rust autonome.

## Commandes

```bash
cargo build -p media_player_400 --profile fast            # optimisé (`opt-level = 3`), incrémental : rapide à compiler
cargo build -p media_player_400 --release --locked        # binaire final (`target/release/media_player_400`)

cargo test --workspace --locked -- --test-threads=1       # suite complète (unitaires + playback + real_media)
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all -- --check                                # rustfmt.toml : largeur 180
```

Les tests du moteur (`crates/400_media_player-engine/tests/playback.rs` et `tests/real_media.rs`) jouent et comparent de vrais
fichiers générés à la demande dans `target/test-media/` et `target/test-media-real/` avec la sortie audio **virtuelle** (aucune
carte son requise). Ils utilisent un environnement sérialisé parce que plusieurs tests mesurent des durées réelles.

## Pilotage automatique de l'interface

`400_media_player --automation script.txt` exécute un script d'interface (captures d'écran, vérifications de bout en bout).
Un script est un fichier texte, une commande par ligne (`#` commence un commentaire) :

```text
wait 1.5                 # secondes
wait_play 3              # jusqu'à ce que la position de lecture atteigne 3 s
key ctrl+k               # une touche (modificateurs : ctrl, shift, alt)
text bonjour             # des caractères tapés
move 400 300             # également : click / rclick / dclick x y
scroll -1                # molette, en crans
action ToggleInfo        # n'importe quelle commande de la table d'actions
open /chemin/film.mp4    # remplace la file de lecture
tab playback             # ouvre les réglages sur un onglet
set theme light          # theme dark|oled|light|system, accent <nom>, lang fr|en
resize 1280 760
shot accueil.png         # capture de la fenêtre (à côté du script si le chemin est relatif)
expect state playing     # idle|opening|buffering|playing|paused|ended|failed
expect pos_ge 2.5
quit
```

Une ligne `expect` qui échoue est signalée sur `stderr` et le processus sort avec un code non nul.

### Recette : captures d'écran sans écran (Linux)

```bash
export WGPU_BACKEND=vulkan LIBGL_ALWAYS_SOFTWARE=1       # rendu logiciel (Mesa lavapipe)
xvfb-run -a -s "-screen 0 1600x1000x24" \
  target/fast/400_media_player --ephemeral --virtual-audio --automation mon_script.txt
```

`--ephemeral` ne lit ni n'écrit les réglages et l'historique de l'utilisateur ; `--virtual-audio`
ne touche jamais à la carte son.

## Bureau (MPRIS, fenêtre unique)

Les tests de `crates/400_media_player/src/desktop/linux.rs` lancent un `dbus-daemon` **privé** (jamais le
bus de session de l'utilisateur) et vérifient : les propriétés et méthodes MPRIS, les signaux
`PropertiesChanged` et `Seeked`, le transfert d'un second lancement vers la fenêtre ouverte
(`400_media_player.Control.Open`) et la protection du nom de bus contre le vol par un nouvel arrivant.
La liste des types MIME de `desktop::MIME_TYPES` doit être identique à la ligne `MimeType=` de
`packaging/400_media_player.desktop` (un test le vérifie dès que ce fichier existe).

## Conventions

* `unsafe` : interdit dans l'intégralité du dépôt (`#![forbid(unsafe_code)]` actif sur `400_media_player-core`, `400_media_player-engine` et `400_media_player`). Le moteur multimédia est 100 % pur Rust autonome, sans aucun appel FFI ni dépendance à FFmpeg (`docs/AUDIT.md`).
* Rien ne bloque le thread d'interface : tout ce qui peut attendre (D-Bus, disque, réseau, veille) vit sur un thread dédié.
* Chaque texte de l'interface existe en français **et** en anglais (macro `translations!` dans `i18n.rs`).
* Un comportement corrigé = un test qui échoue avant la correction.
