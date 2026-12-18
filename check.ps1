#requires -Version 7
$ErrorActionPreference = 'Stop'
$checked = 0
foreach ($row in Get-Content -LiteralPath "$PSScriptRoot/MANIFEST-SHA256.txt") {
    if ($row -notmatch '^([a-f0-9]{64})  (.+)$') { throw 'Malformed manifest.' }
    $relative = $Matches[2]
    if ((Get-FileHash -LiteralPath (Join-Path $PSScriptRoot $relative)).Hash -ne $Matches[1]) { throw "Changed: $relative" }
    $checked++
}
if (!$checked) { throw 'Empty manifest.' }
$plan = & "$PSScriptRoot/strata/start-qwen4-sycl-server.ps1" -CheckOnly -AutoVram 0 -ExpertCache 3800
if ($plan.HostName -ne '127.0.0.1' -or $plan.Port -ne 18080 -or $plan.Context -ne 307200 -or $plan.Route -ne '0' -or $plan.QFuse -ne '0' -or $plan.Engine -ne (Join-Path $PSScriptRoot 'strata/strata.exe')) { throw 'Launch plan mismatch' }
Write-Host "OK: $checked files. Local launch plan only. No model, GPU or network tests."
