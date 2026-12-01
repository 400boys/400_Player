# 400_Player — Guide de Compilation (100 % Autonome, 0 FFmpeg)

## 1. Prérequis
- **Rust** : chaîne `stable` (`1.95.0` ou plus récent, requis par `oxideav-speex`, édition 2024 — configurée via `rust-toolchain.toml`).
- **Aucune dépendance à FFmpeg (`libav*`) ni `libclang`** : l'espace de travail (4 crates membres) compile en pur Rust. `#![forbid(unsafe_code)]` est actif sur `media_player_400-core`, `media_player_400-engine` et `media_player_400` ; seul `media_player_400-av1` isole l'appel à `rav1d` (sans assembleur ni toolchain C).

### Ubuntu / Debian
```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libasound2-dev \
  libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev \
  libvulkan1 mesa-vulkan-drivers
```

### Windows (MSVC)
- Chaîne Rust `stable` (`x86_64-pc-windows-msvc`) + Visual Studio Build Tools (« Développement Desktop en C++ » / MSVC linker).
- Script d'archive portable : `packaging\windows\build-windows.ps1`.

## 2. Compilation et Tests
```bash
cargo build --profile fast --locked     # optimisé sans LTO : rapide pour itérer
cargo build --release --locked          # optimisé (`opt-level = 3`), binaire target/release/media_player_400
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked -- --test-threads=1
```

> Les binaires `ffmpeg` et `ffprobe` ne sont utilisés que par les suites de tests du moteur (`playback.rs` et `real_media.rs`) pour générer des médias et des références : le binaire final n'en dépend pas, et ces tests s'ignorent si les outils manquent (`REAL_MEDIA_REQUIRED=1` pour exiger leur présence).
