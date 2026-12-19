param(
    [ValidateSet("4k", "64k", "128k", "200k", "256k", "300k", "512k", "1m")]
    [string]$Context = "300k",
    [ValidateSet("exact")]
    [string]$Mode = "exact",
    [double]$RoutePrior = -1,
    [int]$ExpertCache = -1,
    [int]$VramReserve = -1,
    [int]$PoolWorkers = -1,
    [int]$MtpWindow = -1,
    [int]$LookupChainMin = -1,
    [int]$AdaptEvery = -1,
    [int]$AdaptSwaps = -1,
    [int]$Spec = -1,
    [int]$Port = 18080,
    [ValidateSet("127.0.0.1")][string]$ListenHost = "127.0.0.1",
    [int]$IdleUnloadSec = 300,
    [int]$AutoVram = 1,
    [switch]$CheckOnly,
    [switch]$AlwaysResident
)

$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "vram-budget.ps1")

$Root     = Split-Path -Parent $PSScriptRoot
$py       = Join-Path $Root "strata\src\Strata-intel-sycl-windows\terminal\.venv\Scripts\python.exe"
$termDir  = Join-Path $Root "strata\src\Strata-intel-sycl-windows\terminal"
$baseCfg  = Join-Path $Root "strata\strata-qwen4-serve.json"
$runCfg   = Join-Path $Root "strata\strata-qwen4-serve.active.json"

$cfg = Get-Content $baseCfg -Raw -Encoding UTF8 | ConvertFrom-Json


function Resolve-LocalFile([string]$Value) {
    if ($Value.StartsWith('./')) { return Join-Path $Root $Value.Substring(2) }
    return $Value
}
$cfg.exe = Resolve-LocalFile $cfg.exe
$cfg.tokenizer = Resolve-LocalFile $cfg.tokenizer
$cfg.log = Resolve-LocalFile $cfg.log
$cfg.args = @($cfg.args | ForEach-Object { Resolve-LocalFile $_ })
$cfg.env.STRATA_QFUSE = '0'
$ctxMap = @{
    "4k"   = @{ MaxCtx = "4096";   Cache = "4200"; KvRes = $null }
    "64k"  = @{ MaxCtx = "65536";  Cache = "3000"; KvRes = $null }
    "128k" = @{ MaxCtx = "131072"; Cache = "3000"; KvRes = $null }
    "200k" = @{ MaxCtx = "204800"; Cache = "3000"; KvRes = "20480" }
    "256k" = @{ MaxCtx = "262144"; Cache = "3000"; KvRes = "20480" }
    "300k" = @{ MaxCtx = "307200"; Cache = "3600"; KvRes = "20480" }
    "512k" = @{ MaxCtx = "524288"; Cache = "3000"; KvRes = "20480" }
    "1m"   = @{ MaxCtx = "1048576"; Cache = "3000"; KvRes = "20480" }
}
$rpMap = @{
    "exact"    = "0"
}

$argsList = [System.Collections.ArrayList]@($cfg.args)
for ($i = $argsList.Count - 2; $i -ge 0; $i--) {
    if ($argsList[$i] -eq "--kv-resident") { $argsList.RemoveAt($i + 1); $argsList.RemoveAt($i) }
}
for ($i = 0; $i -lt $argsList.Count - 1; $i++) {
    if ($argsList[$i] -eq "--max-context")  { $argsList[$i + 1] = $ctxMap[$Context].MaxCtx }
    if ($argsList[$i] -eq "--expert-cache") { $argsList[$i + 1] = $ctxMap[$Context].Cache }
}
if ($ctxMap[$Context].KvRes) {
    $null = $argsList.Add("--kv-resident")
    $null = $argsList.Add($ctxMap[$Context].KvRes)
}
$cfg.args = @($argsList)
$cache = if ($ExpertCache -gt 0) { $ExpertCache } else { $ctxMap[$Context].Cache }
$reserve = if ($VramReserve -ge 0) { $VramReserve } else { 768 }
$vramNote = ""
if ($AutoVram -ne 0) {
    $requestedCache = $cache
    $free = $null
    $probeError = $null
    try {
        $total = [int64]0
        Get-ChildItem 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}' -ErrorAction SilentlyContinue | ForEach-Object {
            $p = Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue
            $m = $p.'HardwareInformation.qwMemorySize'
            if ($m -and [int64]$m -gt $total) { $total = [int64]$m }
        }
        if ($total -gt 0) {
            # 显存探测失败必须拒绝启动，不能把不可用的计数器当成已用 0 MB。
            $s = Get-Counter '\GPU Adapter Memory(*)\Dedicated Usage' -ErrorAction Stop
            $samples = @($s.CounterSamples)
            if ($samples.Count -eq 0) { throw 'Get-Counter returned no GPU adapter memory samples' }
            $used = ($samples | Measure-Object -Property CookedValue -Sum).Sum
            if ($null -eq $used -or $used -lt 0) { throw 'Get-Counter returned invalid GPU adapter memory usage' }
            $free = [int64][Math]::Floor(($total - $used) / 1MB)
        } else {
            throw 'GPU dedicated memory size unavailable'
        }
    } catch {
        $probeError = $_.Exception.Message
    }
    # engine fixed load ~4600 MiB, ~1.63 MiB per expert slot; keep reserve free
    $plan = Get-ExpertCachePlan -FreeMiB $free -Requested $cache -ReserveMiB $reserve
    if ($probeError) {
        $plan = [pscustomobject]@{ Status = "error"; Chosen = $null; Reason = "VRAM probe failed" }
    }
    if ($plan.Status -ne "ok") {
        $detail = if ($probeError) { "$($plan.Reason): $probeError" } else { $plan.Reason }
        Write-Host "ERROR: VRAM budget check failed: $detail; refusing to write $runCfg or start the service." -ForegroundColor Red
        exit 1
    }
    $cache = [int]$plan.Chosen
    if ($cache -lt $requestedCache) {
        $vramNote = "downgraded expert-cache $requestedCache -> $cache (free ${free} MiB, reserve ${reserve} MiB)"
    } else {
        $vramNote = "free ${free} MiB, reserve ${reserve} MiB (cache $cache kept)"
    }
}
for ($i = 0; $i -lt $argsList.Count - 1; $i++) {
    if ($argsList[$i] -eq "--expert-cache") { $argsList[$i + 1] = "$cache" }
    if ($argsList[$i] -eq "--vram-reserve-mib") { $argsList[$i + 1] = "$reserve" }
    if ($PoolWorkers -gt 0 -and $argsList[$i] -eq "--pool-workers") { $argsList[$i + 1] = "$PoolWorkers" }
    if ($MtpWindow -gt 0 -and $argsList[$i] -eq "--mtp-window") { $argsList[$i + 1] = "$MtpWindow" }
    if ($LookupChainMin -gt 0 -and $argsList[$i] -eq "--lookup-chain-min") { $argsList[$i + 1] = "$LookupChainMin" }
    if ($AdaptEvery -ge 0 -and $argsList[$i] -eq "--adapt-every") { $argsList[$i + 1] = "$AdaptEvery" }
    if ($AdaptSwaps -gt 0 -and $argsList[$i] -eq "--adapt-swaps") { $argsList[$i + 1] = "$AdaptSwaps" }
    if ($Spec -gt 0 -and $argsList[$i] -eq "--spec") { $argsList[$i + 1] = "$Spec" }
}
$cfg.args = @($argsList)
$rp = if ($RoutePrior -ge 0) { "$RoutePrior" } else { $rpMap[$Mode] }
if ($rp -ne "0") {
    Write-Host "ERROR: STRATA_ROUTE_PRIOR must be 0 (exact); refusing to write $runCfg or start the service." -ForegroundColor Red
    exit 1
}
$cfg.env.STRATA_ROUTE_PRIOR = $rp
if ($AlwaysResident) {
    $cfg.lazy_load = $false
    $cfg.idle_unload_s = 0
} else {
    $cfg.lazy_load = $true
    $cfg.idle_unload_s = $IdleUnloadSec
}


if ($CheckOnly) {
    [PSCustomObject]@{ Port=$Port; HostName=$ListenHost; Context=$ctxMap[$Context].MaxCtx; Cache=$cache; Route=$rp; QFuse=$cfg.env.STRATA_QFUSE; Engine=$cfg.exe }
    return
}
if (-not $env:QWEN4_LOCAL_KEY) {
    $entry = Get-Content -LiteralPath (Join-Path $Root 'qwen4ctl.conf') | Where-Object { $_ -match '^api_key=' } | Select-Object -First 1
    if ($entry) { $env:QWEN4_LOCAL_KEY = $entry.Substring(8) }
}
if (!$env:QWEN4_LOCAL_KEY) { throw 'Run setup.ps1 first.' }
$cfg.api_key = $env:QWEN4_LOCAL_KEY
foreach ($item in @($py,$cfg.exe,$cfg.tokenizer) + @($cfg.args | Where-Object { [IO.Path]::IsPathRooted($_) -and $_ -notlike '*conversation-spill' })) {
    if (!(Test-Path -LiteralPath $item)) { throw "Missing runtime file: $item" }
}
$cfg | ConvertTo-Json -Depth 6 | Set-Content -Path $runCfg -Encoding UTF8

Write-Host "Qwen4-35B-A3B (Strata SYCL bmg-g21 AOT)" -ForegroundColor Cyan
Write-Host "  context   : $Context ($($ctxMap[$Context].MaxCtx) tokens, expert-cache $cache)"
if ($vramNote) { Write-Host "  vram      : $vramNote" }
Write-Host "  mode      : $Mode (STRATA_ROUTE_PRIOR=$rp)"
Write-Host "  residency : $(if ($AlwaysResident) { 'always resident' } else { "on-demand (0 VRAM idle, auto-unload after ${IdleUnloadSec}s)" })"
Write-Host "  OpenAI    : http://$ListenHost`:$Port/v1"
Write-Host "  Web UI    : http://$ListenHost`:$Port/"
Write-Host ""

Push-Location $termDir
try {
    & $py -m serve.server --engine strata --config $runCfg --host $ListenHost --port $Port
} finally {
    Pop-Location
}
