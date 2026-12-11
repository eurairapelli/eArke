<#
.SYNOPSIS
    Sincroniza (fetch) os portais upstream 'koimsurai' e 'arkeru' e lista melhorias ainda nao integradas na branch atual.
#>
[CmdletBinding()]
param(
    [int]$Limit = 30
)

$ErrorActionPreference = "Stop"

$remotes = git remote
foreach ($r in @("koimsurai", "arkeru")) {
    if ($remotes -contains $r) {
        Write-Host "Fetching $r..." -ForegroundColor Cyan
        git fetch $r --prune
    } else {
        Write-Warning "Remote '$r' nao configurado."
    }
}

$currentBranch = (git branch --show-current).Trim()
Write-Host "`nBranch local atual: $currentBranch" -ForegroundColor Yellow

function Show-PendingCommits {
    param([string]$RefName, [string]$Title)
    $exists = git rev-parse --verify --quiet $RefName 2>$null
    if (-not $exists) { return }

    $commits = @(git log --oneline --no-merges -n $Limit "$currentBranch..$RefName")
    Write-Host "`n=== $Title ($RefName) — $($commits.Count) commit(s) pendente(s) ===" -ForegroundColor Green
    if ($commits.Count -eq 0) {
        Write-Host "  (nenhum commit novo)" -ForegroundColor DarkGray
    } else {
        $commits | ForEach-Object { Write-Host "  $_" }
    }
}

Show-PendingCommits -RefName "koimsurai/main" -Title "Portal 1: Koimsurai/Arke"
Show-PendingCommits -RefName "arkeru/main" -Title "Portal 2: tichdog/ArkeRu (main)"

$arkeruBranches = @(git branch -r --list "arkeru/*" | ForEach-Object { $_.Trim() } | Where-Object { $_ -and $_ -notmatch "->|arkeru/main$" })
foreach ($br in $arkeruBranches) {
    Show-PendingCommits -RefName $br -Title "Portal 2 Branch: $br"
}
