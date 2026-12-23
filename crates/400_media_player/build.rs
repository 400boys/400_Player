//! Embeds the Windows executable icon (`RT_GROUP_ICON` / `RT_ICON`) and `VS_VERSION_INFO`
//! metadata directly into the PE `.rsrc` section without requiring external build-dependency crates.

#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon_path = manifest_dir.join("../../assets/icon/400player.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());

    let canonical_icon = fs::canonicalize(&icon_path).unwrap_or(icon_path);
    // Strip the Windows extended-length prefix (`\\?\`) which `windres` / `rc.exe` reject, and
    // normalise separators to forward slashes so `.rc` string literals need no backslash escaping.
    let icon_str = canonical_icon.to_string_lossy();
    let icon_clean = icon_str.strip_prefix(r"\\?\").unwrap_or(&icon_str).replace('\\', "/");

    let (maj, min, patch) = parse_version(&env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into()));
    let ver_str = format!("{maj}.{min}.{patch}.0");
    let rc_content = format!(
        r#"1 ICON "{icon_clean}"

1 VERSIONINFO
FILEVERSION {maj},{min},{patch},0
PRODUCTVERSION {maj},{min},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "400 Media Player"
            VALUE "FileDescription", "400 Media Player - Standalone Pure-Rust GPU Media Player"
            VALUE "FileVersion", "{ver_str}"
            VALUE "InternalName", "media_player_400"
            VALUE "LegalCopyright", "MIT OR Apache-2.0"
            VALUE "OriginalFilename", "400 Media Player.exe"
            VALUE "ProductName", "400 Media Player"
            VALUE "ProductVersion", "{ver_str}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("app_icon.rc");
    fs::write(&rc_path, rc_content).expect("write app_icon.rc");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    let linked_artifact = if target_env == "msvc" { compile_with_msvc_rc(&rc_path, &out_dir, &target_arch) } else { compile_with_windres(&rc_path, &out_dir, &target_arch) };

    if let Some(artifact) = linked_artifact {
        println!("cargo:rustc-link-arg-bin=media_player_400={}", artifact.display());
    }
}

fn parse_version(v: &str) -> (u16, u16, u16) {
    let mut parts = v.split(['.', '-', '+']);
    let mut next = || parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    (next(), next(), next())
}

fn compile_with_windres(rc_path: &Path, out_dir: &Path, arch: &str) -> Option<PathBuf> {
    let out_obj = out_dir.join("app_icon.res.o");
    let target_fmt = match arch {
        "x86_64" => Some("pe-x86-64"),
        "x86" => Some("pe-i386"),
        _ => None,
    };
    for tool in ["windres", "x86_64-w64-mingw32-windres", "llvm-windres"] {
        let mut cmd = Command::new(tool);
        if let Some(fmt) = target_fmt {
            cmd.args(["-F", fmt]);
        }
        cmd.args(["-O", "coff", "-i"]).arg(rc_path).arg("-o").arg(&out_obj);
        if let Ok(status) = cmd.status()
            && status.success()
        {
            return Some(out_obj);
        }
    }
    println!("cargo:warning=windres not found in PATH; Windows executable icon was not embedded");
    None
}

fn compile_with_msvc_rc(rc_path: &Path, out_dir: &Path, arch: &str) -> Option<PathBuf> {
    let out_res = out_dir.join("app_icon.res");
    let rc_exe = find_msvc_rc(arch)?;
    let status = Command::new(rc_exe).args(["/nologo", "/fo"]).arg(&out_res).arg(rc_path).status().ok()?;
    if status.success() {
        Some(out_res)
    } else {
        println!("cargo:warning=rc.exe failed to compile app_icon.rc; Windows executable icon was not embedded");
        None
    }
}

fn find_msvc_rc(arch: &str) -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let sdk_arch = match arch {
        "x86" => "x86",
        "aarch64" => "arm64",
        _ => "x64",
    };
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits_bin).ok()?.filter_map(Result::ok).map(|e| e.path().join(sdk_arch).join("rc.exe")).filter(|p| p.is_file()).collect();
    versions.sort();
    versions.pop()
}
