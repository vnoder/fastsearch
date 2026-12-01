#requires -Version 5.1
<#
.SYNOPSIS
    Proves that a ReFS full build does not depend on the USN journal window.

.DESCRIPTION
      1. deletes the volume's USN journal
      2. creates files while no journal exists
      3. full-builds and asserts those files are present (directory walk)
      4. creates a new journal, rebuilds, then adds a file
      5. resumes from the snapshot and asserts the incremental result

    Must run elevated. Operates on a scratch directory only.

.EXAMPLE
    .\scripts\refs-prejournal.ps1 -Drive R
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$Drive,

    [string]$Exe = (Join-Path $PSScriptRoot '..\target\release\fastsearch.exe'),

    [string]$WorkDir = 'fastsearch_prejournal',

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

function Invoke-Fastsearch([string]$Query) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $Exe $Drive --query $Query --limit 100 --snapshot $snapshot 2>&1 | Out-String
    }
    finally {
        $ErrorActionPreference = $previous
    }
    if ($LASTEXITCODE -ne 0) {
        throw "fastsearch failed (exit $LASTEXITCODE):`n$output"
    }
    return $output
}

Assert-Admin
Import-Module Storage -ErrorAction Stop

$Drive = $Drive.TrimEnd(':', '\').ToUpperInvariant()
$root = "${Drive}:\"
$volumePath = "${Drive}:"

if (-not (Test-Path $Exe)) {
    throw "fastsearch.exe not found: $Exe (run: cargo build --release)"
}
$probe = Join-Path (Split-Path $Exe) 'refs_probe.exe'
$volume = Get-Volume -DriveLetter $Drive -ErrorAction Stop
if ($volume.FileSystem -ne 'ReFS') {
    throw "$root is not a ReFS volume (found: $($volume.FileSystem))."
}

$scratch = Join-Path $root $WorkDir
$snapshot = Join-Path $env:TEMP "fastsearch_prejournal_$Drive.idx"
if (Test-Path $scratch) {
    Remove-Item -Recurse -Force $scratch
}
New-Item -ItemType Directory -Path $scratch | Out-Null
Remove-Item -Force $snapshot -ErrorAction SilentlyContinue

try {
    Write-Host "== delete journal ==" -ForegroundColor Cyan
    & fsutil.exe usn deletejournal /D $volumePath | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "fsutil usn deletejournal failed (exit $LASTEXITCODE)"
    }
    & fsutil.exe usn queryjournal $volumePath 2>&1 | Out-Null
    if ($LASTEXITCODE -eq 0) {
        throw 'USN journal is still active after deletejournal.'
    }
    Write-Host "  journal deleted and verified absent"

    Write-Host "== create files without a journal ==" -ForegroundColor Cyan
    for ($i = 0; $i -lt 5; $i++) {
        Set-Content -Path (Join-Path $scratch ("old_before_journal_{0:D2}.txt" -f $i)) -Value "old $i"
    }

    Write-Host "== full walk (no journal) ==" -ForegroundColor Cyan
    $out = Invoke-Fastsearch 'old_before_journal_04'
    Write-Host $out
    if ($out -notmatch 'old_before_journal_04\.txt') {
        throw 'Directory walk missed a file created before the journal.'
    }

    Write-Host "== create journal ==" -ForegroundColor Cyan
    if (Test-Path $probe) {
        & $probe $Drive --create-journal | Out-Null
    }
    else {
        # fsutil can report a spurious error on ReFS; verify below instead.
        & fsutil.exe usn createjournal $volumePath 33554432 0 2>&1 | Out-Null
    }
    & fsutil.exe usn queryjournal $volumePath 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw 'USN journal was not created.'
    }
    $out = Invoke-Fastsearch 'old_before_journal_04'
    if ($out -notmatch 'old_before_journal_04\.txt') {
        throw 'Rebuild after journal creation lost a pre-journal file.'
    }

    Write-Host "== rename pre-journal file + add file after journal ==" -ForegroundColor Cyan
    Rename-Item -Path (Join-Path $scratch 'old_before_journal_00.txt') -NewName 'renamed_prejournal_00.txt'
    Set-Content -Path (Join-Path $scratch 'new_after_journal.txt') -Value 'new'
    $out = Invoke-Fastsearch '.txt'
    Write-Host $out
    if ($out -notmatch 'old_before_journal_04\.txt') {
        throw 'Incremental resume lost a pre-journal file.'
    }
    if ($out -notmatch 'renamed_prejournal_00\.txt') {
        throw 'Incremental resume lost the rename of a pre-journal file.'
    }
    if ($out -match 'old_before_journal_00\.txt') {
        throw 'Incremental resume kept the old name of a pre-journal file.'
    }
    if ($out -notmatch 'new_after_journal\.txt') {
        throw 'Incremental resume missed a post-journal file.'
    }

    Write-Host 'PRE-JOURNAL PASS' -ForegroundColor Green
}
finally {
    if (-not $Keep) {
        Remove-Item -Recurse -Force $scratch -ErrorAction SilentlyContinue
        Remove-Item -Force $snapshot -ErrorAction SilentlyContinue
    }
}
