# Builds ThumbARMProvider.dll natively for Windows ARM64 (zero PDB / reproducible / zero PII)
$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$providerDir = Join-Path $repoRoot "provider"
$embeddedDir = Join-Path $repoRoot "app\embedded"
New-Item -ItemType Directory -Path $embeddedDir -Force | Out-Null

# Locate Visual Studio vcvars for ARM64 (supports both native ARM64 hosts and x64 cross-compile runners)
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vsPath = $null
if (Test-Path $vswhere) {
    $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.ARM64 -property installationPath | Select-Object -First 1
}
if (-not $vsPath) {
    foreach ($candidate in @(
        "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools",
        "C:\Program Files\Microsoft Visual Studio\2022\Enterprise",
        "C:\Program Files\Microsoft Visual Studio\2022\Professional",
        "C:\Program Files\Microsoft Visual Studio\2022\Community"
    )) {
        if (Test-Path $candidate) { $vsPath = $candidate; break }
    }
}
if (-not $vsPath) {
    throw "Visual Studio with ARM64 C++ Build Tools not found."
}

$vcvars = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") {
    Join-Path $vsPath "VC\Auxiliary\Build\vcvarsarm64.bat"
} else {
    Join-Path $vsPath "VC\Auxiliary\Build\vcvarsamd64_arm64.bat"
}
if (-not (Test-Path $vcvars)) {
    $vcvars = Join-Path $vsPath "VC\Auxiliary\Build\vcvarsall.bat"
    $vcvarsCall = "`"$vcvars`" arm64"
} else {
    $vcvarsCall = "`"$vcvars`""
}

$cpp = Join-Path $providerDir "ThumbARMProvider.cpp"
$def = Join-Path $providerDir "ThumbARMProvider.def"
$outDll = Join-Path $embeddedDir "ThumbARMProvider.dll"
$outObj = Join-Path $providerDir "ThumbARMProvider.obj"

Write-Host "Compiling ThumbARMProvider.dll (ARM64, static CRT, /Brepro, no PDB)..." -ForegroundColor Cyan
$cmd = "$vcvarsCall && cl.exe /nologo /O2 /MT /EHsc /W4 /Brepro /LD `"$cpp`" /Fo:`"$outObj`" /Fe:`"$outDll`" /link /DEF:`"$def`" /MACHINE:ARM64 /BREPRO /DEBUG:NONE /OPT:REF /OPT:ICF"
& cmd.exe /c $cmd
if ($LASTEXITCODE -ne 0) {
    throw "Provider compilation failed with exit code $LASTEXITCODE"
}

# Remove intermediate files
Remove-Item (Join-Path $providerDir "ThumbARMProvider.obj"),
            (Join-Path $embeddedDir "ThumbARMProvider.lib"),
            (Join-Path $embeddedDir "ThumbARMProvider.exp") -Force -ErrorAction SilentlyContinue

Write-Host "Built: $outDll ($((Get-Item $outDll).Length) bytes)" -ForegroundColor Green
