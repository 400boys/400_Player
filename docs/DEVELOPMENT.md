# Développer 400_media_player

Ce document décrit la façon de compiler, de tester et de vérifier visuellement le lecteur.
400_media_player est **100 % autonome en Rust pur** : aucune bibliothèque FFmpeg (`libav*`), aucun `libclang` et aucune DLL multimédia C/C++ externe ne sont requis.

## Prérequis

| Quoi | Pourquoi |
|---|---|
| Rust stable ≥ 1.100 (`rust-toolchain.toml`), édition 2024 | compilateur et Cargo (`min-publish-age`, `CARGO_BUILD_WARNINGS=deny`) |
| `libasound2-dev` + `pkg-config` *(Linux uniquement)* | sortie audio ALSA (`cpal`) |
| Un pilote DirectX 12, Vulkan, Metal ou OpenGL | rendu GPU `wgpu` (en CI Linux : Mesa « lavapipe » logiciel) |
| `ffmpeg` *(binaire, strictement optionnel)* | uniquement pour générer les médias de référence de `tests/real_media.rs` ; ces tests sont **ignorés** s'il manque et l'application ne dépend jamais de FFmpeg |
| `dbus-daemon` *(optionnel, Linux)* | 7 tests D-Bus / MPRIS sur bus privé, ignorés s'il manque |
| `xvfb`, `xdotool` *(optionnel, Linux)* | captures d'écran et scripts d'interface sans écran |

> Sur Windows avec la cible `x86_64-pc-windows-gnu`, `dlltool.exe` et `nasm.exe` (MinGW64 / WinLibs) doivent figurer dans le `PATH`.

## Commandes

```bash
cargo build -p media_player_400 --profile fast --locked     # optimisé, rapide à compiler
cargo build -p media_player_400 --release --locked          # binaire final (target/release/media_player_400)

cargo fmt --all -- --check                                  # rustfmt.toml : largeur 180
CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked -- --test-threads=1
```

Les tests d'intégration du moteur (`crates/400_media_player-engine/tests/playback.rs`) jouent de vrais
fichiers synthétiques générés en pur Rust dans `target/test-media/` avec la sortie audio **virtuelle**
(aucune carte son requise). Les tests de référence externes (`tests/real_media.rs`) s'ignorent
automatiquement lorsque le binaire `ffmpeg` n'est pas installé.

## Pilotage automatique de l'interface

`media_player_400 --automation script.txt` exécute un script d'interface (captures d'écran, vérifications de bout en bout).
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
  target/fast/media_player_400 --ephemeral --virtual-audio --automation mon_script.txt
```

`--ephemeral` ne lit ni n'écrit les réglages et l'historique de l'utilisateur ; `--virtual-audio`
ne touche jamais à la carte son.

## Bureau (MPRIS, fenêtre unique)

* **Linux (`crates/400_media_player/src/desktop/linux.rs`)** : les tests lancent un `dbus-daemon` **privé**
  et vérifient MPRIS2 (`org.mpris.MediaPlayer2.media_player_400`), les signaux `PropertiesChanged` et `Seeked`,
  le transfert d'un second lancement (`media_player_400.Control.Open`) et la protection contre le vol du nom de bus.
  La liste `desktop::MIME_TYPES` doit rester synchronisée avec `MimeType=` dans `packaging/400_media_player.desktop`.
* **Windows & macOS (`crates/400_media_player/src/desktop/other.rs`)** : le transfert de fenêtre unique passe
  par un socket TCP loopback local (`127.0.0.1`) protégé par un jeton aléatoire 128 bits écrit atomiquement dans
  `instance.json`. Des tests dédiés vérifient l'authentification, le relais d'arguments et le nettoyage à la fermeture.

## Conventions

* **Zéro FFmpeg** : aucune dépendance à `libav*`, `ffmpeg-sys-next` ou DLL multimédia externe.
* **`#![forbid(unsafe_code)]`** est actif sur `400_media_player-core`, `400_media_player-engine` et `400_media_player`.
  Le seul code `unsafe` du workspace est isolé dans le wrapper `400_media_player-av1` (interface C-style de `rav1d`, portage Rust de `dav1d`).
* Rien ne bloque le thread d'interface : tout ce qui peut attendre (D-Bus/IPC, disque, scan de dossier, réseau, veille) vit sur un thread dédié.
* Chaque texte de l'interface existe en français **et** en anglais (macro `translations!` dans `i18n.rs`).
* Un comportement corrigé = un test de régression qui échoue avant la correction.
