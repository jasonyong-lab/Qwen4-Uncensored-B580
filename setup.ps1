#requires -Version 7
$ErrorActionPreference = 'Stop'
$conf = Join-Path $PSScriptRoot 'qwen4ctl.conf'
foreach ($dir in 'logs','conversation-spill') {
    [IO.Directory]::CreateDirectory((Join-Path $PSScriptRoot $dir)) | Out-Null
}
if (!(Test-Path -LiteralPath $conf)) {
    $bytes = [byte[]]::new(32)
    [Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
    $key = [BitConverter]::ToString($bytes).Replace('-','').ToLowerInvariant()
    @("port=18080","api_key=$key","context=300k","mode=exact","expert_cache=3800","auto_vram=1","vram_reserve_mib=768","idle_unload_s=300") | Out-File -LiteralPath $conf -Encoding utf8NoBOM -NoClobber
}
$profile = Join-Path $PSScriptRoot 'strata/profile-local.bin'
if (!(Test-Path -LiteralPath $profile)) {
    $writer = [IO.BinaryWriter]::new([IO.File]::Open($profile, [IO.FileMode]::CreateNew))
    try {
        $writer.Write([Text.Encoding]::ASCII.GetBytes('STRP'))
        foreach ($n in 1,40,256,10240,10240) { $writer.Write([int]$n) }
        for ($e=0;$e -lt 256;$e++) {
            for ($layer=0;$layer -lt 40;$layer++) { $writer.Write([uint16]$layer); $writer.Write([uint16]$e) }
        }
        for ($layer=0;$layer -lt 40;$layer++) {
            for ($e=0;$e -lt 256;$e++) { $writer.Write([int]($e * 40 + $layer)) }
        }
    } finally { $writer.Dispose() }
}
if ((Get-Item -LiteralPath $profile).Length -ne 81944) { throw 'Unexpected profile size.' }
Write-Host 'Local files ready. Keep qwen4ctl.conf private.'
