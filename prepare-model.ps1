#requires -Version 7
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    $term = 'strata/src/Strata-intel-sycl-windows/terminal'
    $python = "$term/.venv/Scripts/python.exe"
    $cfg = Get-Content strata/strata-qwen4-serve.json -Raw | ConvertFrom-Json
    $parts = @($cfg.args | Where-Object { $_ -like '*-of-00002.gguf' } | Sort-Object -Unique)
    if ($parts.Count -ne 2) { throw 'Expecting two GGUF parts.' }
    foreach ($path in ($parts + @($python,"$term/tools/iq_pack.py","$term/data/draft_vocab.bin"))) {
        if (!(Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing $path" }
    }
    $dense = 'models/UD-IQ4_XS/qwen4-35b-a3b-split-dense.gguf'
    $base = 'strata-packs/qwen4-iq4xs-bin'
    $split = 'strata-packs/qwen4-iq4xs-split'
    $mtp = 'qwen4-mtp-rt-q5k'
    foreach ($out in $dense,$base,$split,$mtp) {
        if (Test-Path -LiteralPath $out) { throw "Refusing to overwrite $out" }
    }
    [IO.Directory]::CreateDirectory((Join-Path $PSScriptRoot 'models/UD-IQ4_XS')) | Out-Null
    function Invoke-PackStep([string[]]$Parameters) {
        & $python @Parameters
        if ($LASTEXITCODE -ne 0) { throw "Model preparation failed at $($Parameters[0])" }
    }
    $model = $parts[0]
    $tool = 'strata/scripts/qwen4_split_dense.py'
    Invoke-PackStep @("$term/tools/iq_pack.py",'--gguf',$model,'--out',$base,'--compat-bf16','--experts-bin')
    Invoke-PackStep @($tool,'gguf','--shard1',$model,'--out',$dense)
    Invoke-PackStep @($tool,'pack','--pack',$base,'--out',$split)
    Invoke-PackStep @($tool,'dense','--pack',$split,'--shard1',$model)
    Invoke-PackStep @('strata/scripts/qwen4_mtp_rt.py','--gguf',$model,'--out',$mtp,'--no-gemma-prefc','--native-experts')
} finally { Pop-Location }
