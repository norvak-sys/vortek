# Offline-Release-Build von Hybrid-Gateway und Hybrid-JARVIS mit Hash-Manifest. Startet nichts.
[CmdletBinding()]
param(
    [string]$JarvisSource = (Resolve-Path "$PSScriptRoot\..\..\..\vortek-hybrid-jarvis").Path,
    [string]$Out = (Join-Path (Resolve-Path "$PSScriptRoot\..\..\..\..").Path 'target-vortek-unified'),
    [int]$Jobs = 6,
    [string]$Python = (Join-Path (Resolve-Path "$PSScriptRoot\..\..\..\..").Path '.venvs\ad04-i01\Scripts\python.exe')
)
$ErrorActionPreference = 'Stop'
# Ohne Zeitstempel und Zielpfad im PE, damit gleicher Stand gleiche Bytes ergibt.
$previousFlags, $previousJobs = $env:RUSTFLAGS, $env:CARGO_BUILD_JOBS
$env:RUSTFLAGS = "-C link-arg=/Brepro --remap-path-prefix=$Out=out"
$env:CARGO_BUILD_JOBS = "$Jobs"
try {
    Push-Location (Resolve-Path "$PSScriptRoot\..").Path
    try {
        cargo build --release --locked --offline --target-dir "$Out\gateway" | Out-Host
        if ($LASTEXITCODE -ne 0) { throw 'Build fehlgeschlagen: Gateway' }
    } finally { Pop-Location }
    # JARVIS: derselbe Build mit Manifest (Quellen-Hashes, Toolchain, Flags, Binary-Hash).
    & $Python "$PSScriptRoot\..\..\scripts\vortek_jarvis_manifest.py" $JarvisSource "$Out\jarvis" | Out-Host
    if ($LASTEXITCODE -ne 0) { throw 'Build fehlgeschlagen: JARVIS' }
} finally {
    $env:RUSTFLAGS, $env:CARGO_BUILD_JOBS = $previousFlags, $previousJobs
}
$manifest = @(
    foreach ($exe in "$Out\gateway\release\ferrum-gateway.exe", "$Out\jarvis\release\ferrum-jarvis.exe") {
        '{0} *{1}' -f (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower(), $exe
    }
)
$manifest += "# $(rustc --version); $(cargo --version)"
$manifest | Set-Content -Path "$Out\BINARY_SHA256SUMS.txt" -Encoding utf8NoBOM
$manifest
