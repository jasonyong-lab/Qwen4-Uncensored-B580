# Pure VRAM budget planning for start-qwen4-sycl-server.ps1 (no file or service side effects).
function Get-ExpertCachePlan {
    [CmdletBinding()]
    param(
        [AllowNull()]
        [Nullable[int64]]$FreeMiB,
        [Parameter(Mandatory = $true)]
        [int]$Requested,
        [int]$ReserveMiB = 768,
        [int]$FixedMiB = 4600,
        [decimal]$SlotMiB = 1.63,
        [int]$MinCache = 2600
    )

    if ($SlotMiB -le 0) { throw "SlotMiB must be positive" }
    if ($ReserveMiB -lt 0 -or $FixedMiB -lt 0) { throw "ReserveMiB and FixedMiB must be non-negative" }
    if ($MinCache -le 0) { throw "MinCache must be positive" }

    if ($null -eq $FreeMiB) {
        return [pscustomobject]@{
            Status    = "unknown"
            Chosen    = $null
            Cap       = $null
            Requested = $Requested
            FreeMiB   = $null
            ReserveMiB = $ReserveMiB
            Reason    = "VRAM probe unavailable"
        }
    }

    $cap = [int64][Math]::Floor(
        ([decimal]$FreeMiB - [decimal]$ReserveMiB - [decimal]$FixedMiB) / $SlotMiB
    )

    if ($Requested -lt $MinCache) {
        return [pscustomobject]@{
            Status    = "unsupported"
            Chosen    = $null
            Cap       = $cap
            Requested = $Requested
            FreeMiB   = $FreeMiB
            ReserveMiB = $ReserveMiB
            Reason    = "requested expert-cache $Requested is below validated minimum $MinCache"
        }
    }

    if ($cap -lt $MinCache) {
        return [pscustomobject]@{
            Status    = "insufficient"
            Chosen    = $null
            Cap       = $cap
            Requested = $Requested
            FreeMiB   = $FreeMiB
            ReserveMiB = $ReserveMiB
            Reason    = "budget cap $cap is below validated minimum $MinCache"
        }
    }

    $chosen = if ($cap -lt $Requested) { $cap } else { [int64]$Requested }
    return [pscustomobject]@{
        Status    = "ok"
        Chosen    = $chosen
        Cap       = $cap
        Requested = $Requested
        FreeMiB   = $FreeMiB
        ReserveMiB = $ReserveMiB
        Reason    = ""
    }
}
