# FERRUM gateway smoke test for Windows PowerShell.
# Run from ferrum-core:  powershell -ExecutionPolicy Bypass -File .\scripts\smoke.ps1
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$env:FERRUM_GATEWAY_TOKEN = "dev-only-token"
$exe = Join-Path $root "target\release\ferrum-gateway.exe"
if (-not (Test-Path $exe)) {
    cargo build --release
}

$process = Start-Process -FilePath $exe `
    -ArgumentList "--config", "config\ferrum-gateway.example.toml" `
    -PassThru -NoNewWindow
try {
    $ready = $false
    for ($i = 0; $i -lt 50; $i++) {
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:8787/health" `
                -Headers @{ Authorization = "Bearer $env:FERRUM_GATEWAY_TOKEN" } | Out-Null
            $ready = $true
            break
        } catch {
            Start-Sleep -Milliseconds 100
        }
    }
    if (-not $ready) { throw "gateway did not become ready" }

    Write-Host "`n1) Request without token (expect 401):"
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:8787/v1/chat/completions" `
            -Method Post -ContentType "application/json" `
            -Body '{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}'
    } catch {
        Write-Host "HTTP $([int]$_.Exception.Response.StatusCode)"
        $reader = New-Object System.IO.StreamReader($_.Exception.Response.GetResponseStream())
        Write-Host $reader.ReadToEnd()
    }

    Write-Host "`n2) Request with token, non-streaming (expect 200):"
    $body = '{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}]}'
    Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:8787/v1/chat/completions" `
        -Method Post -ContentType "application/json" `
        -Headers @{ Authorization = "Bearer $env:FERRUM_GATEWAY_TOKEN" } `
        -Body $body | Select-Object -ExpandProperty Content

    Write-Host "`n3) Request with token, streaming (expect SSE data lines):"
    $streamBody = '{"model":"ferrum-mock-1","messages":[{"role":"user","content":"Hallo"}],"stream":true}'
    Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:8787/v1/chat/completions" `
        -Method Post -ContentType "application/json" `
        -Headers @{ Authorization = "Bearer $env:FERRUM_GATEWAY_TOKEN" } `
        -Body $streamBody | Select-Object -ExpandProperty Content
} finally {
    if ($process -and -not $process.HasExited) {
        Stop-Process -Id $process.Id -Force
    }
}
