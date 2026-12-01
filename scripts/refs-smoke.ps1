#requires -Version 5.1
<#
.SYNOPSIS
    End-to-end smoke test for online ReFS support.

.DESCRIPTION
    Runs fastsearch against a real ReFS volume:
      1. verifies the volume is ReFS and prints its format version
      2. creates the USN journal if the volume has none
      3. builds a full index over a scratch directory
      4. saves a snapshot, mutates files, then resumes from the snapshot
      5. asserts that full-build and incremental results agree

    Must run elevated: reading a volume handle requires Administrator.

.EXAMPLE
    .\scripts\refs-smoke.ps1 -Drive R
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$Drive,

    [string]$Exe = (Join-Path $PSScriptRoot '..\target\release\fastsearch.exe'),

    [string]$WorkDir = 'fastsearch_refs_smoke',

    [switch]$Keep
)

$ErrorActionPreference = 'Stop'

function Assert-Admin {
    $principal = [Security.Principal.WindowsPrincipal]::new(
        [Security.Principal.WindowsIdentity]::GetCurrent()
    )
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this script from an elevated PowerShell (Administrator).'
    }
}

function Invoke-Fsutil([string]$Arguments) {
    $out = & fsutil.exe $Arguments.Split(' ') 2>&1 | Out-String
    return $out
}

Assert-Admin

$Drive = $Drive.TrimEnd(':', '\').ToUpperInvariant()
if ($Drive.Length -ne 1 -or -not [char]::IsLetter($Drive[0])) {
    throw "Invalid drive letter: $Drive"
}
$root = "${Drive}:\"
$volumePath = "${Drive}:"

if (-not (Test-Path $Exe)) {
    throw "fastsearch.exe not found: $Exe (run: cargo build --release)"
}
$probe = Join-Path (Split-Path $Exe) 'refs_probe.exe'

Write-Host "== volume ==" -ForegroundColor Cyan
$volume = Get-Volume -DriveLetter $Drive -ErrorAction Stop
$volume | Format-List DriveLetter, FileSystem, FileSystemLabel, Size, SizeRemaining
if ($volume.FileSystem -ne 'ReFS') {
    throw "$root is not a ReFS volume (found: $($volume.FileSystem))."
}

$volumeInfo = Invoke-Fsutil "fsinfo volumeinfo $volumePath"
Write-Host $volumeInfo
$refsInfo = Invoke-Fsutil "fsinfo refsinfo $volumePath"
Write-Host $refsInfo

Write-Host "== USN journal ==" -ForegroundColor Cyan
$journalBefore = & fsutil.exe usn queryjournal $volumePath 2>&1 | Out-String
if ($LASTEXITCODE -ne 0) {
    Write-Host 'No active journal; creating one (32 MiB).'
    if (Test-Path $probe) {
        & $probe $Drive --create-journal | Out-Null
    }
    else {
        # fsutil can report a spurious error on ReFS; verify below instead.
        & fsutil.exe usn createjournal $volumePath 33554432 0 2>&1 | Out-Null
    }
    $journalBefore = & fsutil.exe usn queryjournal $volumePath 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw 'USN journal was not created.'
    }
}
Write-Host $journalBefore

$scratch = Join-Path $root $WorkDir
$snapshot = Join-Path $env:TEMP "fastsearch_refs_$Drive.idx"
if (Test-Path $scratch) {
    Remove-Item -Recurse -Force $scratch
}
New-Item -ItemType Directory -Path $scratch | Out-Null

try {
    Write-Host "== populate ==" -ForegroundColor Cyan
    $docs = Join-Path $scratch 'docs'
    New-Item -ItemType Directory -Path $docs | Out-Null
    for ($i = 0; $i -lt 100; $i++) {
        Set-Content -Path (Join-Path $docs ("report_{0:D3}.txt" -f $i)) -Value "refs smoke $i"
    }
    Set-Content -Path (Join-Path $scratch 'root_marker.log') -Value 'root'

    Write-Host "== full build + snapshot ==" -ForegroundColor Cyan
    $full = & $Exe $Drive --query 'report_099' --limit 5 --snapshot $snapshot 2>&1 | Out-String
    Write-Host $full
    if ($full -notmatch 'report_099\.txt') {
        throw 'Full build did not find report_099.txt'
    }

    Write-Host "== mutate ==" -ForegroundColor Cyan
    Rename-Item -Path (Join-Path $docs 'report_000.txt') -NewName 'renamed_000.txt'
    Remove-Item -Path (Join-Path $docs 'report_001.txt')
    for ($i = 100; $i -lt 110; $i++) {
        Set-Content -Path (Join-Path $docs ("report_{0:D3}.txt" -f $i)) -Value "refs smoke $i"
    }

    Write-Host "== incremental resume ==" -ForegroundColor Cyan
    $inc = & $Exe $Drive --query '.txt' --limit 200 --snapshot $snapshot 2>&1 | Out-String
    Write-Host $inc

    if ($inc -notmatch 'renamed_000\.txt') {
        throw 'Incremental resume lost the rename (renamed_000.txt)'
    }
    if ($inc -match 'report_000\.txt') {
        throw 'Incremental resume kept the old name after rename (report_000.txt)'
    }
    if ($inc -match 'report_001\.txt') {
        throw 'Incremental resume kept a deleted file (report_001.txt)'
    }
    if ($inc -notmatch 'report_109\.txt') {
        throw 'Incremental resume missed a new file (report_109.txt)'
    }

    Write-Host "== evidence ==" -ForegroundColor Cyan
    Write-Host (Invoke-Fsutil "usn queryjournal $volumePath")
    Write-Host (Invoke-Fsutil "fsinfo refsinfo $volumePath")

    Write-Host 'SMOKE PASS' -ForegroundColor Green
}
finally {
    if (-not $Keep) {
        Remove-Item -Recurse -Force $scratch -ErrorAction SilentlyContinue
        Remove-Item -Force $snapshot -ErrorAction SilentlyContinue
    }
}
