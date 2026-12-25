#requires -Version 7.0
[CmdletBinding()]
param(
    [string]$JarvisRoot='',
    [ValidateRange(1024,65535)][int]$Port=18787,
    [switch]$Personal,[switch]$MemoryEdits,
    [switch]$Build,[switch]$Acceptance,[switch]$ProviderFailure
)
$ErrorActionPreference='Stop'
if($MemoryEdits -and !$Personal){throw 'MemoryEdits erfordert Personal.'}
if($MemoryEdits -and $Acceptance){throw 'Die Abnahme läuft ohne FCC und ohne Schreibfreigabe.'}
if($ProviderFailure -and !$Acceptance){throw 'Fehlersimulation nur in der Abnahme.'}
if(!$JarvisRoot){
    foreach($candidate in @((Join-Path $PSScriptRoot '..\..\..\Worktrees\ferrum-e04\ferrum-jarvis'),(Join-Path $PSScriptRoot '..\..\..\ferrum-jarvis'))){
        if(Test-Path -LiteralPath $candidate){$JarvisRoot=$candidate;break}
    }
}
if(!$JarvisRoot){throw 'JARVIS-Projekt nicht gefunden. Bitte -JarvisRoot setzen.'}
$JarvisRoot=(Resolve-Path $JarvisRoot).Path
$core=(Resolve-Path (Join-Path $PSScriptRoot '..\ferrum-core')).Path
$gateway=Join-Path $core 'target\brain\release\ferrum-gateway.exe'
$jarvis=Join-Path $JarvisRoot 'target\brain\release\ferrum-jarvis.exe'
if($Build){
    $previous=$env:CARGO_TARGET_DIR
    foreach($path in $JarvisRoot,$core){
        Push-Location $path
        try{
            $env:CARGO_TARGET_DIR=Join-Path $path 'target\brain'
            & (Join-Path $JarvisRoot 'dev.cmd') build --release --locked --offline
            if($LASTEXITCODE){throw "Build fehlgeschlagen in $path"}
        }finally{Pop-Location; $env:CARGO_TARGET_DIR=$previous}
    }
}
foreach($file in $gateway,$jarvis){
    if(!(Test-Path -LiteralPath $file -PathType Leaf)){throw "Fehlender Build. Bitte mit -Build starten. $file"}
}
if(Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue){throw "Port $Port belegt."}
$origin="http://127.0.0.1:$Port"
function New-SessionSecret {
    $b=[byte[]]::new(32)
    [Security.Cryptography.RandomNumberGenerator]::Fill($b)
    [Convert]::ToHexString($b).ToLowerInvariant()
}
$entry=New-SessionSecret
$token=New-SessionSecret
$psi=[Diagnostics.ProcessStartInfo]::new($gateway)
$psi.UseShellExecute=$false
$psi.CreateNoWindow=$true
$psi.WorkingDirectory=$core
$psi.ArgumentList.Add('--config')
$psi.ArgumentList.Add('config\ferrum-gateway.example.toml')
$vars=$psi.Environment
$vars['FERRUM_GATEWAY_BIND']='127.0.0.1'
$vars['FERRUM_GATEWAY_PORT']="$Port"
$vars['FERRUM_GATEWAY_ALLOWED_ORIGIN']=$origin
$vars['FERRUM_GATEWAY_TOKEN']=$token
$vars['FERRUM_GATEWAY_USAGE_FILE']=Join-Path $core 'target/brain/usage.json'
$vars['FERRUM_GATEWAY_AUDIT_LOG']='target/brain/audit.jsonl'
$vars['FERRUM_BRAIN_ENTRY']=$entry
$vars['FERRUM_BRAIN_LAB']='3'
$vars['E04_POLICY']='balanced'
$vars['E03A_POLICY']='balanced'
$vars['E02_POLICY']='balanced'
$vars['FERRUM_JARVIS_BIN']=$jarvis
$vars['FERRUM_JARVIS_ENABLED']='1'
$vars['FERRUM_JARVIS_PERSONAL']=[string][int]$Personal.IsPresent
$vars['FERRUM_BRAIN_MEMORY_WRITE']=[string][int]$MemoryEdits.IsPresent
$vars['FERRUM_JARVIS_ALLOW_FCC']='0'
if($ProviderFailure){$vars['LOCALAPPDATA']=Join-Path $core 'target/brain/unavailable-profile'}
if($Acceptance){$vars['JARVIS_TOKENS']='80'}
$p=[Diagnostics.Process]::Start($psi)
try{
    $ready=$false
    for($i=0;$i -lt 50;$i++){
        if($p.HasExited){throw "Gateway beendet ($($p.ExitCode))."}
        if(Get-NetTCPConnection -LocalPort $Port -OwningProcess $p.Id -State Listen -ErrorAction SilentlyContinue){$ready=$true;break}
        Start-Sleep -Milliseconds 150
    }
    if(!$ready){throw 'Gateway nicht bereit.'}
    $opts=@{Headers=@{Authorization="Bearer $token"};TimeoutSec=10;NoProxy=$true;MaximumRedirection=0}
    $result=Invoke-RestMethod @opts -Uri "$origin/v1/jarvis/mode" -Method Post -ContentType 'application/json' -Body '{"mode":"LOCAL"}'
    if($result.data.fields.mode -ne 'LOCAL'){throw 'Brain antwortet nicht im Modus LOCAL.'}
    if($Personal -and !$result.data.fields.personalReady){Write-Warning 'Gedächtnis nicht verfügbar. Ist das Terminal noch offen?'}
    if($Acceptance){
        $test=[Diagnostics.ProcessStartInfo]::new((Get-Command node.exe).Source)
        $test.ArgumentList.Add((Join-Path $PSScriptRoot 'brain-browser.cjs'))
        $test.Environment['BRAIN_TEST_URL']="$origin/#$entry"
        $test.Environment['BRAIN_TEST_FAILURE']=[string][int]$ProviderFailure.IsPresent
        $test.Environment['BRAIN_TEST_PERSONAL']=[string][int]$Personal.IsPresent
        $test.Environment['BRAIN_TEST_GATEWAY']=[string]$p.Id
        $test.UseShellExecute=$false
        $test.CreateNoWindow=$true
        $test.RedirectStandardOutput=$true
        $test.RedirectStandardError=$true
        $proc=[Diagnostics.Process]::Start($test)
        $logs=$proc.StandardOutput.ReadToEndAsync()
        $errors=$proc.StandardError.ReadToEndAsync()
        if(!$proc.WaitForExit(260000)){$proc.Kill($true);throw 'UI-Test Timeout'}
        Write-Output $logs.Result
        if($proc.ExitCode){throw $errors.Result}
        $proc.Dispose()
    }else{
        Write-Host "Evolution mit JARVIS · LOCAL · $origin · Strg+C zum Beenden"
        Start-Process -FilePath "$origin/#$entry"
        while(!$p.HasExited){Start-Sleep -Seconds 2}
    }
}finally{
    if(!$p.HasExited){$p.Kill($true);$p.WaitForExit()}
    $p.Dispose()
}
