#Requires -Version 5.1
param(
    [switch]$Rebuild,
    [string]$OutputDir
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $Root

function Find-WixBinDir {
    $candleInPath = Get-Command candle.exe -ErrorAction SilentlyContinue
    if ($candleInPath) {
        return (Split-Path -Parent $candleInPath.Source)
    }

    $candidates = @(
        (Join-Path $env:LOCALAPPDATA "Programs\wix3"),
        $(if ($env:WIX) { Join-Path $env:WIX "bin" } else { $null })
    )

    foreach ($pf in @(${env:ProgramFiles(x86)}, $env:ProgramFiles)) {
        if ($pf -and (Test-Path $pf)) {
            $wixDirs = Get-ChildItem -Path $pf -Directory -Filter "WiX Toolset v3*" -ErrorAction SilentlyContinue |
                Sort-Object Name -Descending
            foreach ($dir in $wixDirs) {
                $candidates += (Join-Path $dir.FullName "bin")
            }
        }
    }

    foreach ($dir in $candidates) {
        if ($dir -and (Test-Path (Join-Path $dir "candle.exe")) -and (Test-Path (Join-Path $dir "light.exe"))) {
            return $dir
        }
    }

    throw "WiX Toolset v3 introuvable (candle.exe / light.exe). Installez WiX v3.11+ ou ajoutez son dossier au PATH."
}

function New-InstallerBitmaps {
    param(
        [string]$Logo256Path,
        [string]$Logo64Path,
        [string]$BannerPath,
        [string]$DialogPath,
        [string]$Version
    )

    Add-Type -AssemblyName System.Drawing

    # 1. Banner bitmap (493 x 58, 24-bit RGB) : fond clair a gauche pour texte noir MSI + icone a droite
    $banner = New-Object System.Drawing.Bitmap(493, 58, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $g = [System.Drawing.Graphics]::FromImage($banner)
    try {
        $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
        $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic

        $bgBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(250, 250, 252))
        $accentBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(109, 92, 231))
        $borderPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(224, 226, 236), 1)
        try {
            $g.FillRectangle($bgBrush, 0, 0, 493, 58)
            $g.FillRectangle($accentBrush, 0, 0, 493, 3)
            $g.DrawLine($borderPen, 0, 57, 493, 57)
        } finally {
            $bgBrush.Dispose()
            $accentBrush.Dispose()
            $borderPen.Dispose()
        }

        if (Test-Path $Logo64Path) {
            $logo = [System.Drawing.Image]::FromFile($Logo64Path)
            try {
                $g.DrawImage($logo, 441, 9, 40, 40)
            } finally {
                $logo.Dispose()
            }
        }
    } finally {
        $g.Dispose()
    }
    $banner.Save($BannerPath, [System.Drawing.Imaging.ImageFormat]::Bmp)
    $banner.Dispose()

    # 2. Dialog bitmap (493 x 312, 24-bit RGB) : panneau sombre marque a gauche (0..164), blanc pur a droite
    $dialog = New-Object System.Drawing.Bitmap(493, 312, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $g = [System.Drawing.Graphics]::FromImage($dialog)
    try {
        $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
        $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::ClearTypeGridFit

        $whiteBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::White)
        $panelRect = New-Object System.Drawing.Rectangle(0, 0, 164, 312)
        $panelBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
            $panelRect,
            [System.Drawing.Color]::FromArgb(17, 18, 28),
            [System.Drawing.Color]::FromArgb(30, 26, 54),
            [System.Drawing.Drawing2D.LinearGradientMode]::Vertical
        )
        $stripeBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(109, 92, 231))
        $titleBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(245, 246, 252))
        $subBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(176, 172, 214))
        $footBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(136, 142, 172))
        $titleFont = New-Object System.Drawing.Font("Segoe UI", 11, [System.Drawing.FontStyle]::Bold)
        $subFont = New-Object System.Drawing.Font("Segoe UI", 8.5, [System.Drawing.FontStyle]::Regular)
        $footFont = New-Object System.Drawing.Font("Segoe UI", 8, [System.Drawing.FontStyle]::Regular)
        $sf = New-Object System.Drawing.StringFormat
        $sf.Alignment = [System.Drawing.StringAlignment]::Center

        try {
            $g.FillRectangle($whiteBrush, 0, 0, 493, 312)
            $g.FillRectangle($panelBrush, $panelRect)
            $g.FillRectangle($stripeBrush, 162, 0, 2, 312)

            if (Test-Path $Logo256Path) {
                $logo = [System.Drawing.Image]::FromFile($Logo256Path)
                try {
                    $g.DrawImage($logo, 38, 46, 86, 86)
                } finally {
                    $logo.Dispose()
                }
            }

            $g.DrawString("400 Media Player", $titleFont, $titleBrush, (New-Object System.Drawing.RectangleF(4, 144, 154, 28)), $sf)
            $g.DrawString("v$Version  |  Windows x64", $subFont, $subBrush, (New-Object System.Drawing.RectangleF(6, 173, 150, 20)), $sf)
            $g.DrawString("100 % Pur Rust`nAutonome - Sans FFmpeg", $footFont, $footBrush, (New-Object System.Drawing.RectangleF(8, 258, 146, 36)), $sf)
        } finally {
            $whiteBrush.Dispose()
            $panelBrush.Dispose()
            $stripeBrush.Dispose()
            $titleBrush.Dispose()
            $subBrush.Dispose()
            $footBrush.Dispose()
            $titleFont.Dispose()
            $subFont.Dispose()
            $footFont.Dispose()
            $sf.Dispose()
        }
    } finally {
        $g.Dispose()
    }
    $dialog.Save($DialogPath, [System.Drawing.Imaging.ImageFormat]::Bmp)
    $dialog.Dispose()
}

$Version = (Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
if (-not $Version) { $Version = "0.1.0" }

$Dist = Join-Path $Root "dist-windows"
$ExePath = Join-Path $Dist "400 Media Player.exe"

if ($Rebuild -or -not (Test-Path $ExePath)) {
    Write-Host "==> Compilation du binaire Windows x64..." -ForegroundColor Magenta
    & (Join-Path $PSScriptRoot "build-windows.ps1")
    if ($LASTEXITCODE -ne 0) {
        throw "build-windows.ps1 a echoue avec le code $LASTEXITCODE"
    }
}

foreach ($doc in @("README.md", "README.en.md", "LICENSE-MIT", "LICENSE-APACHE", "NOTICE")) {
    $dest = Join-Path $Dist $doc
    Copy-Item (Join-Path $Root $doc) $dest -Force
}

$WixBin = Find-WixBinDir
$Candle = Join-Path $WixBin "candle.exe"
$Light = Join-Path $WixBin "light.exe"
Write-Host "==> WiX Toolset detecte : $WixBin" -ForegroundColor Cyan

$WorkDir = Join-Path $Root "target\wix"
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

$BannerBmp = Join-Path $WorkDir "banner.bmp"
$DialogBmp = Join-Path $WorkDir "dialog.bmp"
$Logo256 = Join-Path $Root "assets\icon\400player-256.png"
$Logo64 = Join-Path $Root "assets\icon\400player-64.png"
$IconPath = Join-Path $Root "assets\icon\400player.ico"
$LicenseRtf = Join-Path $PSScriptRoot "License.rtf"
$WxsPath = Join-Path $PSScriptRoot "400_Media_Player.wxs"
$WixObj = Join-Path $WorkDir "400_Media_Player.wixobj"

Write-Host "==> Generation des visuels de l'installateur (banner.bmp, dialog.bmp)..." -ForegroundColor Cyan
New-InstallerBitmaps -Logo256Path $Logo256 -Logo64Path $Logo64 -BannerPath $BannerBmp -DialogPath $DialogBmp -Version $Version

if (-not $OutputDir) {
    $OutputDir = $Dist
}
New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$MsiPath = Join-Path $OutputDir "400 Media Player-$Version-x64.msi"
if (Test-Path $MsiPath) {
    Remove-Item $MsiPath -Force
}

Write-Host "==> Compilation WiX (candle.exe) pour 400 Media Player v$Version (x64)..." -ForegroundColor Magenta
& $Candle -nologo -arch x64 `
    -ext WixUIExtension `
    -ext WixUtilExtension `
    "-dVersion=$Version" `
    "-dDistDir=$Dist" `
    "-dIconPath=$IconPath" `
    "-dLicenseRtfPath=$LicenseRtf" `
    "-dBannerBmpPath=$BannerBmp" `
    "-dDialogBmpPath=$DialogBmp" `
    -out $WixObj `
    $WxsPath
if ($LASTEXITCODE -ne 0) {
    throw "candle.exe a echoue avec le code $LASTEXITCODE"
}

$WixPdb = Join-Path $WorkDir "400_Media_Player.wixpdb"
Write-Host "==> Liaison MSI + validation ICE (light.exe, fr-fr)..." -ForegroundColor Magenta
& $Light -nologo `
    -ext WixUIExtension `
    -ext WixUtilExtension `
    -cultures:fr-fr `
    -pdbout $WixPdb `
    -out $MsiPath `
    $WixObj
if ($LASTEXITCODE -ne 0) {
    throw "light.exe a echoue avec le code $LASTEXITCODE"
}

$SizeMb = [math]::Round((Get-Item $MsiPath).Length / 1MB, 2)
$Hash = (Get-FileHash -Path $MsiPath -Algorithm SHA256).Hash
Write-Host "==> Installateur MSI x64 pret : $MsiPath ($SizeMb Mo)" -ForegroundColor Green
Write-Host "==> SHA-256 : $Hash" -ForegroundColor Green
