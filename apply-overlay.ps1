#requires -Version 7
$ErrorActionPreference = 'Stop'
$dst = Join-Path $PSScriptRoot 'strata/src/Strata-intel-sycl-windows'
$src = Join-Path $PSScriptRoot 'strata/overlay'
if (!(Test-Path -LiteralPath "$dst/.git")) { throw 'Use a fresh Git clone in strata/src first.' }
$dirty = git -C $dst status --porcelain
if ($LASTEXITCODE -ne 0 -or $dirty) { throw 'A clean checkout is required.' }
$paths = @(Get-ChildItem -LiteralPath $src -File -Recurse)
foreach ($file in $paths) {
    $name = [IO.Path]::GetRelativePath($src,$file.FullName)
    $target = Join-Path $dst $name
    if (!(Test-Path -LiteralPath $target -PathType Leaf)) { throw "Upstream layout mismatch: $name" }
}
foreach ($file in $paths) {
    $name = [IO.Path]::GetRelativePath($src,$file.FullName)
    Copy-Item -LiteralPath $file.FullName -Destination (Join-Path $dst $name)
}
git -C $dst rev-parse HEAD
Write-Host "Applied $($paths.Count) source files. Review git diff before building."
