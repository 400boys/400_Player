# 400 Media Player — Guide de Compilation (100 % Autonome, 0 FFmpeg)

## 1. Prérequis
- **Rust** : `1.100.1` ou plus récent (`rust-toolchain.toml`, édition 2024).
- **Aucune dépendance à FFmpeg (`libav*`) ni `libclang`** : 400 Media Player compile 100 % en pur Rust (0 DLL multimédia externe).

### Ubuntu / Debian
```bash
sudo apt-get update
sudo apt-get install -y build-essential pkg-config libasound2-dev \
  libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev \
  libvulkan1 mesa-vulkan-drivers
```

### Windows
- Toolchain Rust `x86_64-pc-windows-msvc` (Visual Studio Build Tools, `rc.exe`) ou `x86_64-pc-windows-gnu` (MinGW64/WinLibs avec `windres.exe`, `dlltool.exe` et `nasm.exe` dans `PATH`).
- **Icône & métadonnées PE** : intégrées automatiquement par `crates/400_media_player/build.rs` sans crate externe.
- **Portable `.exe` + `.zip`** : `packaging/windows/build-windows.ps1` ou `build-windows.bat`.
- **Installateur Windows x64 `.msi`** (contrat de licence RTF, menu contextuel Explorateur sur fichiers et dossiers, associations « Ouvrir avec », raccourcis) : nécessite **WiX Toolset v3.11+** :
```powershell
powershell -ExecutionPolicy Bypass -File packaging\windows\build-msi.ps1 -Rebuild
```
Le package généré se trouve dans `dist-windows\400 Media Player-<version>-x64.msi`.

## 2. Compilation et Tests
```bash
cargo build --release --locked
cargo fmt --all -- --check
CARGO_BUILD_WARNINGS=deny cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked -- --test-threads=1
```

Le binaire produit se trouve dans `target/release/media_player_400` (`target\release\media_player_400.exe` sur Windows).
