#Requires -Version 5.1
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $Root

$Version = (Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
if (-not $Version) { $Version = "0.1.0" }
$HostTriple = ((rustc -vV | Select-String '^host:').ToString() -replace '^host:\s*', '').Trim()
if (-not $HostTriple) { $HostTriple = "x86_64-pc-windows" }

Write-Host "==> Compilation de 400_media_player v$Version ($HostTriple, 100% Pur Rust, 0 FFmpeg)..." -ForegroundColor Magenta
cargo build --release --locked -p media_player_400 --bin media_player_400
if ($LASTEXITCODE -ne 0) {
    throw "cargo build a echoue avec le code $LASTEXITCODE"
}

$Dist = Join-Path $Root "dist-windows"
New-Item -ItemType Directory -Force -Path $Dist | Out-Null
$BuiltExe = "target\release\media_player_400.exe"
Copy-Item $BuiltExe (Join-Path $Dist "400 Media Player.exe") -Force
Copy-Item "README.md" (Join-Path $Dist "README.md") -Force
Copy-Item "README.en.md" (Join-Path $Dist "README.en.md") -Force
Copy-Item "LICENSE-MIT" (Join-Path $Dist "LICENSE-MIT") -Force
Copy-Item "LICENSE-APACHE" (Join-Path $Dist "LICENSE-APACHE") -Force
Copy-Item "NOTICE" (Join-Path $Dist "NOTICE") -Force

$PortableFiles = @(
    (Join-Path $Dist "400 Media Player.exe"),
    (Join-Path $Dist "README.md"),
    (Join-Path $Dist "README.en.md"),
    (Join-Path $Dist "LICENSE-MIT"),
    (Join-Path $Dist "LICENSE-APACHE"),
    (Join-Path $Dist "NOTICE")
)
$ZipPath = Join-Path $Root "400_media_player-$Version-$HostTriple.zip"
if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
Compress-Archive -Path $PortableFiles -DestinationPath $ZipPath

Write-Host "==> Binaire autonome : $Dist\400 Media Player.exe" -ForegroundColor Green
Write-Host "==> Archive portable : $ZipPath" -ForegroundColor Green
