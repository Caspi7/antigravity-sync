$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$cargoToml = Get-Content -LiteralPath (Join-Path $root "Cargo.toml") -Raw
$versionMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
if (-not $versionMatch.Success) { throw "Could not read package version from Cargo.toml." }
$version = $versionMatch.Groups[1].Value

$cargo = "$env:USERPROFILE\.cargo\bin\cargo.exe"
if (-not (Test-Path -LiteralPath $cargo -PathType Leaf)) {
    $cargoCmd = Get-Command "cargo.exe" -ErrorAction SilentlyContinue
    if (-not $cargoCmd) { throw "cargo.exe not found." }
    $cargo = $cargoCmd.Source
}

$mingwBin = (Get-ChildItem "$env:USERPROFILE\.gemini\antigravity\bin\llvm-mingw" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1).FullName
if ($mingwBin) { $env:PATH = "$mingwBin\bin;$env:PATH" }
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

function Find-Iscc {
    $cmd = Get-Command "ISCC.exe" -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $candidates = @(
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Antigravity IDE\resources\app\node_modules\innosetup\bin\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    )
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return $candidate
        }
    }
    throw "ISCC.exe (Inno Setup 6) not found."
}

function Assert-WindowsGuiSubsystem([string]$path) {
    $bytes = [System.IO.File]::ReadAllBytes($path)
    $peOffset = [BitConverter]::ToInt32($bytes, 0x3C)
    $subsystem = [BitConverter]::ToUInt16($bytes, $peOffset + 24 + 68)
    if ($subsystem -ne 2) {
        throw "$path has PE Subsystem $subsystem (expected 2 = WINDOWS_GUI)"
    }
    Write-Host "Verified PE Subsystem 2 (WINDOWS_GUI): $(Split-Path $path -Leaf)" -ForegroundColor Green
}

$dist = Join-Path $root "dist"

$cargo = "$env:USERPROFILE\.cargo\bin\cargo.exe"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:LOCALAPPDATA\Microsoft\WinGet\Links;" + [Environment]::GetEnvironmentVariable("Path","User") + ";" + [Environment]::GetEnvironmentVariable("Path","Machine")
if ($mingwBin) { $env:PATH = "$mingwBin\bin;$env:PATH" }
if (-not $env:RUSTFLAGS) {
    $env:RUSTFLAGS = "-C link-self-contained=yes"
}
if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $env:LOCALAPPDATA "antigravity-sync-target"
}
$targetDir = $env:CARGO_TARGET_DIR

Write-Host "Building Antigravity Sync v$version (release)..." -ForegroundColor Cyan
& $cargo build --release
if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed with exit code $LASTEXITCODE" }

$payloadDir = Join-Path $targetDir "release"
$builtExe = Join-Path $payloadDir "AntigravitySync.exe"
Assert-WindowsGuiSubsystem $builtExe

if (Test-Path $dist) { Remove-Item $dist -Recurse -Force }
New-Item -ItemType Directory -Path $dist -Force | Out-Null

$appExe = Join-Path $dist "AntigravitySync.exe"
Copy-Item $builtExe $appExe -Force
Assert-WindowsGuiSubsystem $appExe

$iscc = Find-Iscc
$issPath = Join-Path $root "installer\AntigravitySync.iss"

Write-Host "Compiling Inno Setup installer v$version..." -ForegroundColor Cyan
& $iscc "/DMyAppVersion=$version" "/DPayloadDir=$payloadDir" $issPath
if ($LASTEXITCODE -ne 0) { throw "ISCC.exe failed with exit code $LASTEXITCODE" }

$setupName = "AntigravitySync_Setup_x64_$version.exe"
$setupExe = Join-Path $dist $setupName
if (-not (Test-Path -LiteralPath $setupExe -PathType Leaf)) {
    throw "Installer output was not created: $setupExe"
}

$hash = (Get-FileHash -LiteralPath $setupExe -Algorithm SHA256).Hash.ToLowerInvariant()
"$hash  $setupName" | Set-Content -LiteralPath (Join-Path $dist "SHA256SUMS.txt") -Encoding ASCII
Write-Host "Created $setupExe" -ForegroundColor Green
Write-Host "SHA-256: $hash" -ForegroundColor Green
