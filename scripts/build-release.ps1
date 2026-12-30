# Build ThumbARM release package for Windows 11 ARM64 (zero PII, reproducible, with SHA256SUMS)
param(
    [string]$Version = "v1.0.0"
)

$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot
$appDir = Join-Path $repoRoot "app"
$distDir = Join-Path $repoRoot "dist"

# 1. Build native ARM64 COM provider DLL
& (Join-Path $PSScriptRoot "build-provider.ps1")

# 2. Build native ARM64 Rust GUI app with remapped paths (no local username/paths in binary)
Write-Host "Building ThumbARM.exe (Rust ARM64 release, path-remapped, stripped)..." -ForegroundColor Cyan
$userProfile = $env:USERPROFILE
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $userProfile ".cargo" }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $userProfile ".rustup" }

$remapFlags = @(
    "--remap-path-prefix=$userProfile=/user",
    "--remap-path-prefix=$cargoHome=/cargo",
    "--remap-path-prefix=$rustupHome=/rustup",
    "--remap-path-prefix=$repoRoot=/src",
    "-C", "target-feature=+crt-static",
    "-C", "link-arg=/BREPRO",
    "-C", "link-arg=/DEBUG:NONE"
) -join " "

$prevRustFlags = $env:RUSTFLAGS
try {
    $env:RUSTFLAGS = $remapFlags
    Push-Location $appDir
    & cargo build --release --target aarch64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo build failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
    $env:RUSTFLAGS = $prevRustFlags
}

$exePath = Join-Path $appDir "target\aarch64-pc-windows-msvc\release\ThumbARM.exe"
$dllPath = Join-Path $appDir "embedded\ThumbARMProvider.dll"

# 3. Stage clean dist folder
if (Test-Path $distDir) { Remove-Item $distDir -Recurse -Force }
New-Item -ItemType Directory -Path $distDir -Force | Out-Null

$distExe = Join-Path $distDir "ThumbARM.exe"
Copy-Item -LiteralPath $exePath -Destination $distExe -Force

# Create portable ZIP containing ThumbARM.exe + LICENSE + README.md
$zipStage = Join-Path $distDir "stage"
New-Item -ItemType Directory -Path $zipStage -Force | Out-Null
Copy-Item -LiteralPath $distExe -Destination $zipStage -Force
Copy-Item -LiteralPath (Join-Path $repoRoot "LICENSE") -Destination $zipStage -Force
Copy-Item -LiteralPath (Join-Path $repoRoot "README.md") -Destination $zipStage -Force

$zipName = "ThumbARM-$Version-windows-arm64.zip"
$zipPath = Join-Path $distDir $zipName
Compress-Archive -Path (Join-Path $zipStage "*") -DestinationPath $zipPath -Force
Remove-Item $zipStage -Recurse -Force

# 4. Generate SHA256SUMS.txt
$hashes = @()
foreach ($f in @($distExe, $zipPath)) {
    $h = (Get-FileHash -LiteralPath $f -Algorithm SHA256).Hash.ToLower()
    $hashes += "$h  $([System.IO.Path]::GetFileName($f))"
}
$shaPath = Join-Path $distDir "SHA256SUMS.txt"
Set-Content -Path $shaPath -Value ($hashes -join "`n") -Encoding ASCII

Write-Host "`nRelease artifacts ready in $distDir :" -ForegroundColor Green
Get-ChildItem $distDir | Select-Object Name, Length | Format-Table -AutoSize
Get-Content $shaPath
